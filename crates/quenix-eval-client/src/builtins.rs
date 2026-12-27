//! Purely sandboxed Nix builtins backed by `GrpcEvalIO` and `GrpcGlueBackend`.
//!
//! All API signatures match the exact public surface of `snix-eval` (`default-features = false`):
//! - Uses `genawaiter::rc::Gen` + `generators::pin_generator` for `Builtin::new`.
//! - Calls `GrpcEvalIO` directly (never `pub(crate)` generator helpers).
//! - Evaluates `builtins.filterSource` / `builtins.path { filter = ...; }` closures
//!   natively on the VM thread via `generators::request_call_with` + `request_force`.
//! - Uses `NixContext::from(NixContextElement::...)` with exact output names.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, btree_map};
use std::ffi::OsStr;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;

use bstr::{BString, ByteSlice};
use bytes::Bytes;
use data_encoding::HEXLOWER;
use genawaiter::rc::Gen;
use md5::Md5;
use nix_compat::derivation::{
    DerivationBuilder, OutputHash, OutputName, OutputsBuilder, lookup_fn,
};
use nix_compat::nixhash::{HashAlgo as NixHashAlgo, NixHash, Sha256 as NixSha256};
use nix_compat::store_path::{StorePath, StorePathName};
use quenix_proto::common::v1::{HashAlgo, HashDigest, hash_digest};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use snix_eval::builtins::coerce_value_to_path;
use snix_eval::generators::{self, GenCo};
use snix_eval::{
    Builtin, CoercionKind, ErrorKind, EvalIO, NixAttrs, NixContext, NixContextElement, NixString,
    Value, WarningKind,
};

use crate::glue::{FetchSpec, FilteredIngestStep, GlueBackend, GrpcGlueBackend};

#[derive(Default)]
struct LocalDrvCache {
    hdm: HashMap<String, NixSha256>,
    outputs: HashMap<String, Vec<OutputName>>,
}

/// Returns all Quenix gRPC-backed builtins ready to register on `EvaluationBuilder`.
pub fn quenix_builtins(backend: GrpcGlueBackend) -> Vec<(&'static str, Value)> {
    let backend = Rc::new(backend);
    let drv_cache = Rc::new(RefCell::new(LocalDrvCache::default()));
    let current_time = backend.eval_io().current_time_unix();

    let mut out = Vec::with_capacity(25);
    out.push(("currentTime", Value::Integer(current_time)));

    // `builtins.nixPath`: list of `{ path; prefix; }` attrsets parsed from session NIX_PATH.
    out.push(("nixPath", parse_nix_path_value(backend.eval_io().nix_path())));

    // Override `snix_eval`'s placeholder `addErrorContext` so it does not emit
    // `WarningKind::NotImplemented("builtins.addErrorContext")`. Both arguments
    // are intentionally left lazy (not forced), matching Nix semantics.
    out.push((
        "addErrorContext",
        Value::Builtin(Builtin::new("addErrorContext", None, 2, |mut args| {
            Gen::new(move |_co| {
                generators::pin_generator(async move {
                    let val = args.pop().unwrap();
                    let _context = args.pop().unwrap();
                    Ok(val)
                })
            })
        })),
    ));

    // `builtins.traceVerbose`: lazy no-op returning the second argument.
    out.push((
        "traceVerbose",
        Value::Builtin(Builtin::new("traceVerbose", None, 2, |mut args| {
            Gen::new(move |_co| {
                generators::pin_generator(async move {
                    let val = args.pop().unwrap();
                    let _msg = args.pop().unwrap();
                    Ok(val)
                })
            })
        })),
    ));

    // `builtins.break`: identity function for debugger compatibility.
    out.push((
        "break",
        Value::Builtin(Builtin::new("break", None, 1, |mut args| {
            Gen::new(move |_co| generators::pin_generator(async move { Ok(args.pop().unwrap()) }))
        })),
    ));

    // `builtins.warn`: prints warning message to stderr and returns second arg lazily.
    out.push((
        "warn",
        Value::Builtin(Builtin::new("warn", None, 2, |mut args| {
            Gen::new(move |co| {
                generators::pin_generator(async move {
                    let val = args.pop().unwrap();
                    let msg = generators::request_force(&co, args.pop().unwrap()).await;
                    let msg_str = msg.to_str()?;
                    eprintln!("evaluation warning: {}", msg_str.to_str()?);
                    Ok(val)
                })
            })
        })),
    ));

    // `builtins.findFile`: resolves a search-path entry against a `nixPath` list via gRPC.
    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("findFile", 2, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let name_val = args.pop().unwrap();
                let nix_path_val = args.pop().unwrap();
                let name = name_val.to_str()?.to_str()?.to_string();
                let entries = nix_path_val.to_list()?;

                for entry in entries {
                    let entry = generators::request_force(&co, entry).await.to_attrs()?;
                    let prefix = match entry.select("prefix") {
                        Some(v) => generators::request_force(&co, v.clone())
                            .await
                            .to_str()?
                            .to_str()?
                            .to_string(),
                        None => String::new(),
                    };
                    let path_raw = match entry.select("path") {
                        Some(v) => generators::request_force(&co, v.clone()).await,
                        None => continue,
                    };
                    let base = coerce_path_arg(&co, path_raw).await?;

                    let candidate = if prefix.is_empty() {
                        Some(base.join(&name))
                    } else if name == prefix {
                        Some(base)
                    } else if let Some(rest) = name
                        .strip_prefix(&prefix)
                        .and_then(|s| s.strip_prefix('/'))
                    {
                        Some(base.join(rest))
                    } else {
                        None
                    };

                    if let Some(cand) = candidate
                        && b.eval_io().path_exists(&cand).unwrap_or(false)
                    {
                        return Ok(Value::Path(Box::new(cand)));
                    }
                }

                Err(ErrorKind::Abort(format!(
                    "file '{name}' was not found in the Nix search path"
                )))
            }
        }));
    }

    // `builtins.fetchMercurial`: routed through EvalBridge.FetchSource (`fetch.mercurial`).
    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("fetchMercurial", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let arg = args.pop().unwrap();
                let (url, name, rev, expected_nar_hash) = match arg {
                    Value::String(s) => (s.to_str()?.to_string(), None, String::new(), None),
                    Value::Attrs(attrs) => {
                        let url =
                            generators::request_force(&co, attrs.select_required("url")?.clone())
                                .await
                                .to_str()?
                                .to_str()?
                                .to_string();
                        let name = opt_string_attr_opt(&co, &attrs, "name").await?;
                        let rev = opt_string_attr_opt(&co, &attrs, "rev")
                            .await?
                            .unwrap_or_default();
                        let expected_nar_hash =
                            opt_string_attr_opt(&co, &attrs, "narHash").await?.map(|h| {
                                HashDigest {
                                    algo: HashAlgo::Sha256 as i32,
                                    format: Some(hash_digest::Format::Encoded(h)),
                                }
                            });
                        (url, name, rev, expected_nar_hash)
                    }
                    other => {
                        return Err(ErrorKind::TypeError {
                            expected: "string or set",
                            actual: other.type_of(),
                        });
                    }
                };

                let allow_lazy = expected_nar_hash.is_some();
                let resp = b
                    .fetch_source(
                        name,
                        allow_lazy,
                        FetchSpec::Mercurial {
                            url,
                            rev,
                            expected_nar_hash,
                        },
                    )
                    .map_err(io_err)?;

                let mut out_attrs: Vec<(NixString, Value)> = vec![(
                    NixString::from("outPath"),
                    store_path_string(resp.store_path),
                )];
                for (k, v) in resp.metadata {
                    out_attrs.push((NixString::from(k), Value::from(v)));
                }
                Ok(Value::attrs(NixAttrs::from_iter(out_attrs)))
            }
        }));
    }

    // --- Core I/O builtins (replacing snix_eval::builtins::impure_builtins) ---
    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("getEnv", 1, move |_co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let var = args.pop().unwrap().to_str()?;
                let key = OsStr::from_bytes(var.as_bytes());
                let val = b.eval_io().get_env(key).unwrap_or_default();
                Ok(Value::String(NixString::from(val.as_bytes())))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("pathExists", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let path = coerce_path_arg(&co, args.pop().unwrap()).await?;
                let exists = b.eval_io().path_exists(&path).map_err(|e| io_err_at(path, e))?;
                Ok(Value::Bool(exists))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("readFileType", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let path = coerce_path_arg(&co, args.pop().unwrap()).await?;
                let ft = b.eval_io().file_type(&path).map_err(|e| io_err_at(path, e))?;
                Ok(Value::from(ft.to_string()))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("readDir", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let path = coerce_path_arg(&co, args.pop().unwrap()).await?;
                let entries = b.eval_io().read_dir(&path).map_err(|e| io_err_at(path, e))?;
                let attrs = entries.into_iter().map(|(name, ftype)| {
                    (NixString::from(name.to_vec()), Value::from(ftype.to_string()))
                });
                Ok(Value::attrs(NixAttrs::from_iter(attrs)))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("readFile", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let path = coerce_path_arg(&co, args.pop().unwrap()).await?;
                let mut reader = b.eval_io().open(&path).map_err(|e| io_err_at(path.clone(), e))?;
                let mut buf = Vec::new();
                reader.read_to_end(&mut buf).map_err(|e| io_err_at(path, e))?;
                Ok(Value::from(buf))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("hashFile", 2, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                // `args` are pushed in call order: [algo, path].
                let path_val = args.pop().unwrap();
                let algo_val = args.pop().unwrap();
                let algo_str = algo_val.to_str()?;
                let proto_algo = parse_hash_algo(algo_str.as_bytes())?;
                let path = coerce_path_arg(&co, path_val).await?;

                // Prefer daemon-side HashFile when advertised (`eval.hash_file`).
                if let Ok(Some(digest)) = b.eval_io().hash_file(&path, proto_algo) {
                    if let Some(hex) = digest_to_hex(digest) {
                        return Ok(Value::from(hex));
                    }
                }

                // Fallback: stream via OpenFile and hash in the evaluator.
                let mut reader = b.eval_io().open(&path).map_err(|e| io_err_at(path.clone(), e))?;
                let hex = hash_reader(proto_algo, &mut reader).map_err(|e| io_err_at(path, e))?;
                Ok(Value::from(hex))
            }
        }));
    }

    // --- Pure glue builtins (reusing nix-compat for exact C++ Nix parity) ---
    out.push(make_builtin("placeholder", 1, |_co, mut args| async move {
        let output = args.pop().unwrap().to_str()?;
        let name = output.to_str()?;
        Ok(Value::from(nix_compat::store_path::hash_placeholder(name)))
    }));

    out.push(make_builtin("parseFlakeRef", 1, |_co, mut args| async move {
        let input = args.pop().unwrap().to_str()?;
        let s = input.to_str()?;
        let attrs = parse_flake_ref_pure(s)?;
        Ok(Value::attrs(attrs))
    }));

    // `builtins.flakeRefToString`: inverse of `parseFlakeRef`, reusing `nix_compat::flakeref::FlakeRef`.
    out.push(make_builtin("flakeRefToString", 1, |co, mut args| async move {
        let attrs = args.pop().unwrap().to_attrs()?;
        let out_str = flake_ref_attrs_to_string(&co, &attrs).await?;
        Ok(Value::from(out_str))
    }));

    // `builtins.convertHash`: converts hashes between base16, nix32/base32, base64, and sri.
    out.push(make_builtin("convertHash", 1, |co, mut args| async move {
        let attrs = args.pop().unwrap().to_attrs()?;
        let hash_str = generators::request_force(&co, attrs.select_required("hash")?.clone())
            .await
            .to_str()?
            .to_str()?
            .to_string();
        let want_algo: Option<NixHashAlgo> = opt_string_attr_opt(&co, &attrs, "hashAlgo")
            .await?
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().map_err(|err| ErrorKind::SnixError(std::sync::Arc::new(err))))
            .transpose()?;
        let to_fmt = generators::request_force(&co, attrs.select_required("toHashFormat")?.clone())
            .await
            .to_str()?
            .to_str()?
            .to_string();

        let hash = NixHash::from_str(&hash_str, want_algo)
            .map_err(|err| ErrorKind::SnixError(std::sync::Arc::new(err)))?;
        let rendered = match to_fmt.as_str() {
            "base16" => HEXLOWER.encode(hash.digest_as_bytes()),
            "nix32" | "base32" => nix_compat::nixbase32::encode(hash.digest_as_bytes()),
            "base64" => data_encoding::BASE64.encode(hash.digest_as_bytes()),
            "sri" => hash.to_sri_string(),
            other => {
                return Err(ErrorKind::Abort(format!(
                    "unsupported toHashFormat '{other}' in builtins.convertHash"
                )));
            }
        };
        Ok(Value::from(rendered))
    }));

    // `builtins.addDrvOutputDependencies`: rewrites single-output derivation context
    // entries into `Derivation` (all-outputs) context entries.
    out.push(make_builtin(
        "addDrvOutputDependencies",
        1,
        |_co, mut args| async move {
            let mut s = args.pop().unwrap().to_contextful_str()?;
            if let Some(ctx) = s.take_context() {
                let mut new_ctx = NixContext::new();
                new_ctx.extend(ctx.into_iter().map(|elem| match elem {
                    NixContextElement::Single { derivation, .. } => {
                        NixContextElement::Derivation(derivation.to_string())
                    }
                    other => other.clone(),
                }));
                Ok(Value::String(NixString::new_context_from(new_ctx, s)))
            } else {
                Ok(Value::String(s))
            }
        },
    ));

    // `builtins.fetchTree`: unified fetcher dispatching to quenixd FetchSource / ImportPath.
    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("fetchTree", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let arg = args.pop().unwrap();
                let attrs = match arg {
                    Value::String(s) => parse_flake_ref_pure(s.to_str()?)?,
                    Value::Attrs(a) => a,
                    other => {
                        return Err(ErrorKind::TypeError {
                            expected: "string or set",
                            actual: other.type_of(),
                        });
                    }
                };
                let tree_type = opt_string_attr_opt(&co, &attrs, "type")
                    .await?
                    .unwrap_or_else(|| "tarball".to_string());
                let name = opt_string_attr_opt(&co, &attrs, "name").await?;
                let expected_nar_hash =
                    opt_string_attr_opt(&co, &attrs, "narHash").await?.map(|h| HashDigest {
                        algo: HashAlgo::Sha256 as i32,
                        format: Some(hash_digest::Format::Encoded(h)),
                    });

                match tree_type.as_str() {
                    "path" => {
                        let raw_path = opt_string_attr_opt(&co, &attrs, "path")
                            .await?
                            .ok_or_else(|| ErrorKind::AttributeNotFound {
                                name: "path".to_string(),
                            })?;
                        let p = PathBuf::from(raw_path);
                        let info = b
                            .import_path(&p, name.as_deref().map(str::as_bytes), true, expected_nar_hash)
                            .map_err(|e| io_err_at(p, e))?;
                        Ok(Value::attrs(NixAttrs::from_iter([
                            (NixString::from("outPath"), store_path_string(info.store_path)),
                            (NixString::from("narHash"), Value::from(format!("sha256-{}", data_encoding::BASE64.encode(&info.nar_sha256)))),
                        ])))
                    }
                    "git" => {
                        let url = opt_string_attr_opt(&co, &attrs, "url")
                            .await?
                            .ok_or_else(|| ErrorKind::AttributeNotFound {
                                name: "url".to_string(),
                            })?;
                        let rev = opt_string_attr_opt(&co, &attrs, "rev").await?.unwrap_or_default();
                        let r#ref = opt_string_attr_opt(&co, &attrs, "ref").await?.unwrap_or_default();
                        let submodules = opt_bool_attr(&co, &attrs, "submodules").await?;
                        let all_refs = opt_bool_attr(&co, &attrs, "allRefs").await?;
                        let shallow = opt_bool_attr(&co, &attrs, "shallow").await?;
                        let allow_lazy = expected_nar_hash.is_some();
                        let resp = b
                            .fetch_source(
                                name,
                                allow_lazy,
                                FetchSpec::Git {
                                    url,
                                    rev,
                                    r#ref,
                                    submodules,
                                    all_refs,
                                    shallow,
                                    expected_nar_hash,
                                },
                            )
                            .map_err(io_err)?;
                        let mut out_attrs: Vec<(NixString, Value)> = vec![(
                            NixString::from("outPath"),
                            store_path_string(resp.store_path),
                        )];
                        for (k, v) in resp.metadata {
                            out_attrs.push((NixString::from(k), Value::from(v)));
                        }
                        Ok(Value::attrs(NixAttrs::from_iter(out_attrs)))
                    }
                    "hg" => {
                        let url = opt_string_attr_opt(&co, &attrs, "url")
                            .await?
                            .ok_or_else(|| ErrorKind::AttributeNotFound {
                                name: "url".to_string(),
                            })?;
                        let rev = opt_string_attr_opt(&co, &attrs, "rev").await?.unwrap_or_default();
                        let allow_lazy = expected_nar_hash.is_some();
                        let resp = b
                            .fetch_source(
                                name,
                                allow_lazy,
                                FetchSpec::Mercurial {
                                    url,
                                    rev,
                                    expected_nar_hash,
                                },
                            )
                            .map_err(io_err)?;
                        let mut out_attrs: Vec<(NixString, Value)> = vec![(
                            NixString::from("outPath"),
                            store_path_string(resp.store_path),
                        )];
                        for (k, v) in resp.metadata {
                            out_attrs.push((NixString::from(k), Value::from(v)));
                        }
                        Ok(Value::attrs(NixAttrs::from_iter(out_attrs)))
                    }
                    "github" | "gitlab" | "sourcehut" | "indirect" => {
                        let rev = opt_string_attr_opt(&co, &attrs, "rev").await?;
                        let r#ref = opt_string_attr_opt(&co, &attrs, "ref").await?;
                        let url = match tree_type.as_str() {
                            "github" => {
                                let owner = opt_string_attr_opt(&co, &attrs, "owner")
                                    .await?
                                    .ok_or_else(|| ErrorKind::AttributeNotFound {
                                        name: "owner".to_string(),
                                    })?;
                                let repo = opt_string_attr_opt(&co, &attrs, "repo")
                                    .await?
                                    .ok_or_else(|| ErrorKind::AttributeNotFound {
                                        name: "repo".to_string(),
                                    })?;
                                let host = opt_string_attr_opt(&co, &attrs, "host")
                                    .await?
                                    .unwrap_or_else(|| "github.com".to_string());
                                let target = rev
                                    .as_deref()
                                    .or(r#ref.as_deref())
                                    .unwrap_or("HEAD");
                                if host == "github.com" {
                                    format!("https://api.github.com/repos/{owner}/{repo}/tarball/{target}")
                                } else {
                                    format!("https://{host}/api/v3/repos/{owner}/{repo}/tarball/{target}")
                                }
                            }
                            "gitlab" => {
                                let owner = opt_string_attr_opt(&co, &attrs, "owner")
                                    .await?
                                    .ok_or_else(|| ErrorKind::AttributeNotFound {
                                        name: "owner".to_string(),
                                    })?;
                                let repo = opt_string_attr_opt(&co, &attrs, "repo")
                                    .await?
                                    .ok_or_else(|| ErrorKind::AttributeNotFound {
                                        name: "repo".to_string(),
                                    })?;
                                let host = opt_string_attr_opt(&co, &attrs, "host")
                                    .await?
                                    .unwrap_or_else(|| "gitlab.com".to_string());
                                let target = rev
                                    .as_deref()
                                    .or(r#ref.as_deref())
                                    .unwrap_or("HEAD");
                                format!(
                                    "https://{host}/api/v4/projects/{owner}%2F{repo}/repository/archive.tar.gz?sha={target}"
                                )
                            }
                            "sourcehut" => {
                                let owner = opt_string_attr_opt(&co, &attrs, "owner")
                                    .await?
                                    .ok_or_else(|| ErrorKind::AttributeNotFound {
                                        name: "owner".to_string(),
                                    })?;
                                let repo = opt_string_attr_opt(&co, &attrs, "repo")
                                    .await?
                                    .ok_or_else(|| ErrorKind::AttributeNotFound {
                                        name: "repo".to_string(),
                                    })?;
                                let host = opt_string_attr_opt(&co, &attrs, "host")
                                    .await?
                                    .unwrap_or_else(|| "git.sr.ht".to_string());
                                let target = rev
                                    .as_deref()
                                    .or(r#ref.as_deref())
                                    .unwrap_or("HEAD");
                                format!("https://{host}/{owner}/{repo}/archive/{target}.tar.gz")
                            }
                            _ => {
                                let id = opt_string_attr_opt(&co, &attrs, "id")
                                    .await?
                                    .ok_or_else(|| ErrorKind::AttributeNotFound {
                                        name: "id".to_string(),
                                    })?;
                                match id.as_str() {
                                    "nixpkgs" => {
                                        let target = rev
                                            .as_deref()
                                            .or(r#ref.as_deref())
                                            .unwrap_or("nixpkgs-unstable");
                                        format!("https://github.com/NixOS/nixpkgs/archive/{target}.tar.gz")
                                    }
                                    "home-manager" => {
                                        let target = rev
                                            .as_deref()
                                            .or(r#ref.as_deref())
                                            .unwrap_or("master");
                                        format!("https://github.com/nix-community/home-manager/archive/{target}.tar.gz")
                                    }
                                    "flake-utils" => {
                                        let target = rev
                                            .as_deref()
                                            .or(r#ref.as_deref())
                                            .unwrap_or("main");
                                        format!("https://github.com/numtide/flake-utils/archive/{target}.tar.gz")
                                    }
                                    other => {
                                        return Err(ErrorKind::Abort(format!(
                                            "unknown indirect flake registry id '{other}'"
                                        )));
                                    }
                                }
                            }
                        };
                        let allow_lazy = expected_nar_hash.is_some();
                        let resp = b
                            .fetch_source(
                                name,
                                allow_lazy,
                                FetchSpec::Tarball {
                                    url,
                                    expected_nar_hash,
                                },
                            )
                            .map_err(io_err)?;
                        let mut out_attrs: Vec<(NixString, Value)> = vec![(
                            NixString::from("outPath"),
                            store_path_string(resp.store_path),
                        )];
                        for (k, v) in resp.metadata {
                            out_attrs.push((NixString::from(k), Value::from(v)));
                        }
                        if let Some(ref r) = rev {
                            out_attrs.push((NixString::from("rev"), Value::from(r.as_str())));
                            out_attrs.push((
                                NixString::from("shortRev"),
                                Value::from(&r[..r.len().min(7)]),
                            ));
                        }
                        if let Some(lm) = opt_u64_attr(&co, &attrs, "lastModified").await? {
                            out_attrs.push((
                                NixString::from("lastModified"),
                                Value::Integer(lm as i64),
                            ));
                        }
                        if let Some(rc) = opt_u64_attr(&co, &attrs, "revCount").await? {
                            out_attrs.push((
                                NixString::from("revCount"),
                                Value::Integer(rc as i64),
                            ));
                        }
                        Ok(Value::attrs(NixAttrs::from_iter(out_attrs)))
                    }
                    "tarball" | "file" => {
                        let url = opt_string_attr_opt(&co, &attrs, "url")
                            .await?
                            .ok_or_else(|| ErrorKind::AttributeNotFound {
                                name: "url".to_string(),
                            })?;
                        let allow_lazy = expected_nar_hash.is_some();
                        let spec = if tree_type == "file" {
                            FetchSpec::Url {
                                url,
                                expected_hash: expected_nar_hash,
                            }
                        } else {
                            FetchSpec::Tarball {
                                url,
                                expected_nar_hash,
                            }
                        };
                        let resp = b.fetch_source(name, allow_lazy, spec).map_err(io_err)?;
                        let mut out_attrs: Vec<(NixString, Value)> = vec![(
                            NixString::from("outPath"),
                            store_path_string(resp.store_path),
                        )];
                        for (k, v) in resp.metadata {
                            out_attrs.push((NixString::from(k), Value::from(v)));
                        }
                        Ok(Value::attrs(NixAttrs::from_iter(out_attrs)))
                    }
                    other => Err(ErrorKind::Abort(format!(
                        "builtins.fetchTree type '{other}' is not supported yet"
                    ))),
                }
            }
        }));
    }

    // --- Store & ingestion builtins ---
    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("storePath", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let val = args.pop().unwrap();
                let path_str = generators::request_string_coerce(
                    &co,
                    val,
                    CoercionKind {
                        strong: false,
                        import_paths: false,
                    },
                )
                .await
                .map_err(ErrorKind::CatchableError)?;

                let p = PathBuf::from(path_str.to_str()?);
                let store_dir = b
                    .eval_io()
                    .store_dir()
                    .unwrap_or_else(|| "/nix/store".to_string());
                if !p.starts_with(&store_dir) {
                    return Err(ErrorKind::Abort(format!(
                        "storePath argument must be inside {store_dir}: {}",
                        p.display()
                    )));
                }
                let exists = b.eval_io().path_exists(&p).map_err(|e| io_err_at(p.clone(), e))?;
                if !exists {
                    return Err(io_err_at(
                        p,
                        std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "store path does not exist",
                        ),
                    ));
                }
                Ok(store_path_string(path_str.to_str()?.to_string()))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("toFile", 2, move |_co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let content_val = args.pop().unwrap().to_str()?;
                let name_val = args.pop().unwrap().to_str()?;
                let refs: Vec<String> = content_val
                    .iter_ctx_plain()
                    .map(|s| s.to_string())
                    .collect();

                let info = b
                    .write_text_to_store(name_val.as_bytes(), content_val.as_bytes(), refs)
                    .map_err(io_err)?;

                Ok(store_path_string(info.store_path))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("path", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let attrs = args.pop().unwrap().to_attrs()?;
                let path_val = attrs.select_required("path")?.clone();
                let path = coerce_path_arg(&co, path_val).await?;
                let name = match attrs.select("name") {
                    Some(v) => Some(
                        generators::request_force(&co, v.clone())
                            .await
                            .to_str()?
                            .as_bytes()
                            .to_vec(),
                    ),
                    None => None,
                };
                let recursive = match attrs.select("recursive") {
                    Some(v) => generators::request_force(&co, v.clone()).await.as_bool()?,
                    None => true,
                };
                let expected_hash = match attrs.select("sha256") {
                    Some(v) => Some(HashDigest {
                        algo: HashAlgo::Sha256 as i32,
                        format: Some(hash_digest::Format::Encoded(
                            generators::request_force(&co, v.clone())
                                .await
                                .to_str()?
                                .to_str()?
                                .to_string(),
                        )),
                    }),
                    None => None,
                };

                let info = if let Some(filter_fn) = attrs.select("filter").cloned() {
                    run_filtered_ingest(
                        &b,
                        &co,
                        &path,
                        name.as_deref(),
                        recursive,
                        expected_hash,
                        &filter_fn,
                    )
                    .await?
                } else {
                    b.import_path(&path, name.as_deref(), recursive, expected_hash)
                        .map_err(|e| io_err_at(path, e))?
                };

                Ok(store_path_string(info.store_path))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("filterSource", 2, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let path_val = args.pop().unwrap();
                let filter_fn = args.pop().unwrap();
                let path = coerce_path_arg(&co, path_val).await?;

                let info =
                    run_filtered_ingest(&b, &co, &path, None, true, None, &filter_fn).await?;
                Ok(store_path_string(info.store_path))
            }
        }));
    }

    // --- Fetcher builtins (all routed through EvalBridge.FetchSource) ---
    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("fetchurl", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let arg = args.pop().unwrap();
                let (url, name, expected_hash) = match arg {
                    Value::String(s) => (s.to_str()?.to_string(), None, None),
                    Value::Attrs(attrs) => {
                        let url = generators::request_force(&co, attrs.select_required("url")?.clone())
                            .await
                            .to_str()?
                            .to_str()?
                            .to_string();
                        let name = opt_string_attr_opt(&co, &attrs, "name").await?;
                        let expected_hash =
                            opt_string_attr_opt(&co, &attrs, "sha256").await?.map(|h| {
                                HashDigest {
                                    algo: HashAlgo::Sha256 as i32,
                                    format: Some(hash_digest::Format::Encoded(h)),
                                }
                            });
                        (url, name, expected_hash)
                    }
                    other => {
                        return Err(ErrorKind::TypeError {
                            expected: "string or set",
                            actual: other.type_of(),
                        });
                    }
                };

                let allow_lazy = expected_hash.is_some();
                let resp = b
                    .fetch_source(name, allow_lazy, FetchSpec::Url { url, expected_hash })
                    .map_err(io_err)?;
                Ok(store_path_string(resp.store_path))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("fetchTarball", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let arg = args.pop().unwrap();
                let (url, name, expected_nar_hash) = match arg {
                    Value::String(s) => (s.to_str()?.to_string(), None, None),
                    Value::Attrs(attrs) => {
                        let url = generators::request_force(&co, attrs.select_required("url")?.clone())
                            .await
                            .to_str()?
                            .to_str()?
                            .to_string();
                        let name = opt_string_attr_opt(&co, &attrs, "name").await?;
                        let expected =
                            opt_string_attr_opt(&co, &attrs, "sha256").await?.map(|h| HashDigest {
                                algo: HashAlgo::Sha256 as i32,
                                format: Some(hash_digest::Format::Encoded(h)),
                            });
                        (url, name, expected)
                    }
                    other => {
                        return Err(ErrorKind::TypeError {
                            expected: "string or set",
                            actual: other.type_of(),
                        });
                    }
                };

                let allow_lazy = expected_nar_hash.is_some();
                let resp = b
                    .fetch_source(
                        name,
                        allow_lazy,
                        FetchSpec::Tarball {
                            url,
                            expected_nar_hash,
                        },
                    )
                    .map_err(io_err)?;
                Ok(store_path_string(resp.store_path))
            }
        }));
    }

    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("fetchGit", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let arg = args.pop().unwrap();
                let (url, name, rev, r#ref, submodules, all_refs, shallow, expected_nar_hash) =
                    match arg {
                        Value::String(s) => (
                            s.to_str()?.to_string(),
                            None,
                            String::new(),
                            String::new(),
                            false,
                            false,
                            false,
                            None,
                        ),
                        Value::Attrs(attrs) => {
                            let url =
                                generators::request_force(&co, attrs.select_required("url")?.clone())
                                    .await
                                    .to_str()?
                                    .to_str()?
                                    .to_string();
                            let name = opt_string_attr_opt(&co, &attrs, "name").await?;
                            let rev = opt_string_attr_opt(&co, &attrs, "rev")
                                .await?
                                .unwrap_or_default();
                            let r#ref = opt_string_attr_opt(&co, &attrs, "ref")
                                .await?
                                .unwrap_or_default();
                            let submodules = opt_bool_attr(&co, &attrs, "submodules").await?;
                            let all_refs = opt_bool_attr(&co, &attrs, "allRefs").await?;
                            let shallow = opt_bool_attr(&co, &attrs, "shallow").await?;
                            let expected_nar_hash =
                                opt_string_attr_opt(&co, &attrs, "narHash").await?.map(|h| {
                                    HashDigest {
                                        algo: HashAlgo::Sha256 as i32,
                                        format: Some(hash_digest::Format::Encoded(h)),
                                    }
                                });
                            (
                                url,
                                name,
                                rev,
                                r#ref,
                                submodules,
                                all_refs,
                                shallow,
                                expected_nar_hash,
                            )
                        }
                        other => {
                            return Err(ErrorKind::TypeError {
                                expected: "string or set",
                                actual: other.type_of(),
                            });
                        }
                    };

                let allow_lazy = expected_nar_hash.is_some();
                let resp = b
                    .fetch_source(
                        name,
                        allow_lazy,
                        FetchSpec::Git {
                            url,
                            rev,
                            r#ref,
                            submodules,
                            all_refs,
                            shallow,
                            expected_nar_hash,
                        },
                    )
                    .map_err(io_err)?;

                let mut out_attrs: Vec<(NixString, Value)> = vec![(
                    NixString::from("outPath"),
                    store_path_string(resp.store_path),
                )];
                for (k, v) in resp.metadata {
                    out_attrs.push((NixString::from(k), Value::from(v)));
                }
                Ok(Value::attrs(NixAttrs::from_iter(out_attrs)))
            }
        }));
    }

    // --- Derivation registration (real ATerm built with nix-compat, registered in quenixd) ---
    {
        let b = Rc::clone(&backend);
        let cache = Rc::clone(&drv_cache);
        out.push(make_builtin("derivationStrict", 1, move |co, mut args| {
            let b = Rc::clone(&b);
            let cache = Rc::clone(&cache);
            async move {
                let input_val = args.pop().unwrap();
                if input_val.is_catchable() {
                    return Ok(input_val);
                }
                let input = input_val.to_attrs()?;

                let name_val =
                    generators::request_force(&co, input.select_required("name")?.clone()).await;
                if name_val.is_catchable() {
                    return Ok(name_val);
                }
                let name_str = name_val.to_str()?;
                let name = name_str.to_str()?.to_string();
                let drv_name = StorePathName::from_slice(name_str.as_bytes()).map_err(|err| {
                    ErrorKind::Abort(format!("invalid derivation name '{name}': {err}"))
                })?;

                let ignore_nulls = match input.select("__ignoreNulls") {
                    Some(v) => generators::request_force(&co, v.clone()).await.as_bool()?,
                    None => false,
                };

                let mut structured_attrs: Option<BTreeMap<String, serde_json::Value>> =
                    match input.select("__structuredAttrs") {
                        Some(v) => generators::request_force(&co, v.clone())
                            .await
                            .as_bool()?
                            .then_some(BTreeMap::new()),
                        None => None,
                    };

                let mut drv = DerivationBuilder::default();
                let mut input_context = NixContext::new();
                let strong_import = CoercionKind {
                    strong: true,
                    import_paths: true,
                };

                for (arg_name, arg_value) in input.iter_sorted() {
                    let arg_name = arg_name.to_str()?;
                    let value = generators::request_force(&co, arg_value.clone()).await;
                    if value.is_catchable() {
                        return Ok(value);
                    }
                    if ignore_nulls && matches!(value, Value::Null) {
                        continue;
                    }

                    match arg_name {
                        "args" => {
                            for arg in value.to_list()? {
                                let s = match generators::request_string_coerce(
                                    &co,
                                    arg,
                                    strong_import,
                                )
                                .await
                                {
                                    Ok(s) => s,
                                    Err(c) => return Err(ErrorKind::CatchableError(c)),
                                };
                                input_context.mimic(&s);
                                drv.arguments.push(s.to_str()?.to_owned());
                            }
                        }
                        "outputs" => {
                            let outputs = value.to_list()?;
                            let mut output_names = Vec::with_capacity(outputs.len());
                            for output in outputs {
                                let output_name_s = generators::request_force(&co, output)
                                    .await
                                    .to_str()?;
                                input_context.mimic(&output_name_s);
                                let output_name: OutputName = output_name_s
                                    .to_str()?
                                    .parse()
                                    .map_err(|err| ErrorKind::SnixError(std::sync::Arc::new(err)))?;
                                output_names.push(output_name);
                            }
                            let mut outputs_set: BTreeSet<_> =
                                output_names.iter().cloned().collect();
                            if outputs_set.len() != output_names.len() {
                                for output_name in &output_names {
                                    if !outputs_set.remove(output_name) {
                                        return Err(ErrorKind::Abort(format!(
                                            "duplicate output name '{output_name}' in derivation '{name}'"
                                        )));
                                    }
                                }
                            }
                            drv.outputs = OutputsBuilder::InputAddressed(outputs_set);

                            match structured_attrs.as_mut() {
                                Some(sa) => {
                                    let names: Vec<serde_json::Value> = output_names
                                        .iter()
                                        .map(|n| serde_json::Value::String(n.to_string()))
                                        .collect();
                                    sa.insert(
                                        arg_name.to_string(),
                                        serde_json::Value::Array(names),
                                    );
                                }
                                None => {
                                    let joined: String = output_names
                                        .iter()
                                        .map(|n| n.as_str())
                                        .collect::<Vec<_>>()
                                        .join(" ");
                                    if drv
                                        .environment
                                        .insert(arg_name.to_string(), BString::from(joined))
                                        .is_some()
                                    {
                                        return Err(ErrorKind::Abort(format!(
                                            "duplicate environment variable '{arg_name}' in derivation '{name}'"
                                        )));
                                    }
                                }
                            }
                        }
                        "builder" | "system" => {
                            let val_str = match generators::request_string_coerce(
                                &co,
                                value,
                                strong_import,
                            )
                            .await
                            {
                                Ok(s) => s,
                                Err(c) => return Err(ErrorKind::CatchableError(c)),
                            };
                            input_context.mimic(&val_str);
                            if arg_name == "builder" {
                                val_str.to_str()?.clone_into(&mut drv.command);
                            } else {
                                val_str.to_str()?.clone_into(&mut drv.system);
                            }
                            if let Some(ref mut sa) = structured_attrs {
                                sa.insert(
                                    arg_name.to_string(),
                                    serde_json::Value::String(val_str.to_str()?.to_owned()),
                                );
                            } else if drv
                                .environment
                                .insert(arg_name.to_string(), BString::from(val_str.as_bytes()))
                                .is_some()
                            {
                                return Err(ErrorKind::Abort(format!(
                                    "duplicate environment variable '{arg_name}' in derivation '{name}'"
                                )));
                            }
                        }
                        "__structuredAttrs" if structured_attrs.is_some() => continue,
                        "__ignoreNulls" => continue,
                        _ => {
                            if arg_name == "__json" {
                                return Err(ErrorKind::Abort(
                                    "derivation attribute '__json' is reserved when using __structuredAttrs"
                                        .to_string(),
                                ));
                            }
                            match structured_attrs.as_mut() {
                                Some(sa) => {
                                    let (val_json, context) =
                                        value.into_contextful_json(&co).await?;
                                    input_context.extend(context);
                                    sa.insert(arg_name.to_string(), val_json);
                                }
                                None => {
                                    let val_str = match generators::request_string_coerce(
                                        &co,
                                        value,
                                        strong_import,
                                    )
                                    .await
                                    {
                                        Ok(s) => s,
                                        Err(c) => return Err(ErrorKind::CatchableError(c)),
                                    };
                                    input_context.mimic(&val_str);
                                    if drv
                                        .environment
                                        .insert(
                                            arg_name.to_string(),
                                            BString::from(val_str.as_bytes()),
                                        )
                                        .is_some()
                                    {
                                        return Err(ErrorKind::Abort(format!(
                                            "duplicate environment variable '{arg_name}' in derivation '{name}'"
                                        )));
                                    }
                                }
                            }
                        }
                    }
                }

                // Fixed-output derivation fields. Force values because `input` still holds
                // the original unforced thunks from the Nix attrset.
                if let Some(hash_str) =
                    opt_string_attr_opt(&co, &input, "outputHash").await?.filter(|s| !s.is_empty())
                {
                    if !drv.outputs.is_single() && !drv.outputs.contains(&OutputName::out()) {
                        return Err(ErrorKind::Abort(
                            "fixed-output derivation must have a single 'out' output".to_string(),
                        ));
                    }
                    let mode = opt_string_attr_opt(&co, &input, "outputHashMode")
                        .await?
                        .filter(|s| !s.is_empty())
                        .map(|s| s.parse().map_err(|err| ErrorKind::SnixError(std::sync::Arc::new(err))))
                        .transpose()?
                        .unwrap_or_default();
                    let want_algo: Option<NixHashAlgo> = opt_string_attr_opt(&co, &input, "outputHashAlgo")
                        .await?
                        .filter(|s| !s.is_empty())
                        .map(|s| s.parse().map_err(|err| ErrorKind::SnixError(std::sync::Arc::new(err))))
                        .transpose()?;
                    let hash = NixHash::from_str(&hash_str, want_algo)
                        .map_err(|err| ErrorKind::SnixError(std::sync::Arc::new(err)))?;
                    if let Some(rest) = hash_str.strip_prefix(hash.algo().sri_prefix())
                        && data_encoding::BASE64.encode_len(hash.algo().digest_length())
                            != rest.len()
                    {
                        generators::emit_warning_kind(&co, WarningKind::SRIHashWrongPadding).await;
                    }
                    drv.outputs = OutputsBuilder::Fixed(OutputHash { mode, hash });
                }

                for output_name in drv.outputs.names() {
                    if drv.environment.remove(output_name.as_str()).is_some() {
                        generators::emit_warning_kind(
                            &co,
                            WarningKind::ShadowedOutput(output_name.to_string()),
                        )
                        .await;
                    }
                }

                if let Some(sa) = structured_attrs {
                    let json_str = serde_json::to_string(&sa).map_err(|e| {
                        io_err(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                    })?;
                    drv.environment
                        .insert("__json".to_string(), BString::from(json_str));
                }

                // Populate input sources & input derivations from NixContext.
                {
                    let c = cache.borrow();
                    for element in input_context.iter() {
                        match element {
                            NixContextElement::Plain(source) => {
                                let sp = StorePath::from_absolute_path(source.as_bytes())
                                    .map_err(|e| {
                                        ErrorKind::Abort(format!(
                                            "invalid input source store path '{source}': {e}"
                                        ))
                                    })?;
                                drv.input_sources.insert(sp);
                            }
                            NixContextElement::Single {
                                name: out_name,
                                derivation: drv_str,
                            } => {
                                let (derivation, _) = StorePath::from_absolute_path_full(drv_str)
                                    .map_err(|e| {
                                        ErrorKind::Abort(format!(
                                            "invalid input derivation path '{drv_str}': {e}"
                                        ))
                                    })?;
                                let out_name: OutputName = out_name
                                    .parse()
                                    .map_err(|e| ErrorKind::SnixError(std::sync::Arc::new(e)))?;
                                match drv.input_derivations.entry(derivation) {
                                    btree_map::Entry::Vacant(e) => {
                                        e.insert(BTreeSet::from([out_name]));
                                    }
                                    btree_map::Entry::Occupied(mut e) => {
                                        e.get_mut().insert(out_name);
                                    }
                                }
                            }
                            NixContextElement::Derivation(drv_path) => {
                                let (derivation, _) = StorePath::from_absolute_path_full(drv_path)
                                    .map_err(|e| {
                                        ErrorKind::Abort(format!(
                                            "invalid derivation context path '{drv_path}': {e}"
                                        ))
                                    })?;
                                let out_names = c
                                    .outputs
                                    .get(drv_path)
                                    .cloned()
                                    .unwrap_or_else(|| vec![OutputName::out()]);
                                match drv.input_derivations.entry(derivation.clone()) {
                                    btree_map::Entry::Vacant(e) => {
                                        e.insert(out_names.into_iter().collect());
                                    }
                                    btree_map::Entry::Occupied(mut e) => {
                                        e.get_mut().extend(out_names);
                                    }
                                }
                                drv.input_sources.insert(derivation);
                            }
                        }
                    }
                }

                // Compute verified Derivation (exact C++ Nix output paths & ATerm bytes).
                let verified = {
                    let c = cache.borrow();
                    drv.build(
                        drv_name,
                        lookup_fn(|p| c.hdm.get(&p.to_absolute_path()).copied()),
                    )
                    .map_err(|e| ErrorKind::SnixError(std::sync::Arc::new(e)))?
                };

                let drv_path_abs = verified.drv_path().to_absolute_path();
                let aterm_bytes = verified.to_aterm_bytes();

                // Compute and cache HDM + output names for downstream derivations.
                let hdm_opt = {
                    let c = cache.borrow();
                    verified
                        .hash_derivation_modulo(lookup_fn(|p| {
                            c.hdm.get(&p.to_absolute_path()).copied()
                        }))
                        .ok()
                };
                {
                    let mut c = cache.borrow_mut();
                    if let Some(hdm) = hdm_opt {
                        c.hdm.insert(drv_path_abs.clone(), hdm);
                    }
                    c.outputs.insert(
                        drv_path_abs.clone(),
                        verified.outputs().names().cloned().collect(),
                    );
                }

                // Register real ATerm bytes in `quenixd` (`BuildScheduler::known_paths`).
                let reg = b
                    .register_derivation(&name, Bytes::from(aterm_bytes))
                    .map_err(io_err)?;

                let mut result: Vec<(NixString, Value)> = vec![(
                    NixString::from("drvPath"),
                    drv_path_string(&reg.drv_path),
                )];
                for (out_name, out_path) in reg.outputs {
                    let val = output_path_string(&reg.drv_path, &out_name, out_path);
                    result.push((NixString::from(out_name), val));
                }
                Ok(Value::attrs(NixAttrs::from_iter(result)))
            }
        }));
    }

    out
}

fn make_builtin<F, Fut>(name: &'static str, arity: usize, f: F) -> (&'static str, Value)
where
    F: Fn(GenCo, Vec<Value>) -> Fut + 'static,
    Fut: std::future::Future<Output = Result<Value, ErrorKind>> + 'static,
{
    let f = Rc::new(f);
    let b = Builtin::new(name, None, arity, move |args| {
        let f = Rc::clone(&f);
        Gen::new(move |co| {
            generators::pin_generator(async move {
                // Match `#[builtin]` macro semantics: force all arguments before invoking,
                // since `Builtin::call` passes raw (possibly suspended) thunks.
                let mut forced = Vec::with_capacity(args.len());
                for arg in args {
                    forced.push(generators::request_force(&co, arg).await);
                }
                f(co, forced).await
            })
        })
    });
    (name, Value::Builtin(b))
}

async fn coerce_path_arg(co: &GenCo, val: Value) -> Result<PathBuf, ErrorKind> {
    match coerce_value_to_path(co, val).await? {
        Ok(path) => Ok(path),
        Err(catchable) => Err(ErrorKind::CatchableError(catchable)),
    }
}

/// Drive the bidirectional `IngestFilteredPath` gRPC stream natively inside `GenCo`,
/// invoking the real Nix `filter_fn` closure for every walked entry.
async fn run_filtered_ingest(
    backend: &GrpcGlueBackend,
    co: &GenCo,
    path: &PathBuf,
    name: Option<&[u8]>,
    recursive: bool,
    expected_hash: Option<HashDigest>,
    filter_fn: &Value,
) -> Result<quenix_proto::common::v1::StorePathInfo, ErrorKind> {
    let mut session = backend
        .start_filtered_ingest(path, name, recursive, expected_hash)
        .map_err(|e| io_err_at(path.clone(), e))?;

    loop {
        match session.next_step().map_err(|e| io_err_at(path.clone(), e))? {
            FilteredIngestStep::Query {
                query_id,
                path: entry_path,
                file_type,
            } => {
                let path_arg = Value::from(entry_path.to_vec());
                let type_arg = Value::from(file_type.to_string());
                let raw = generators::request_call_with(
                    co,
                    filter_fn.clone(),
                    [path_arg, type_arg],
                )
                .await;
                let verdict = generators::request_force(co, raw).await;
                if let Value::Catchable(c) = verdict {
                    return Err(ErrorKind::CatchableError(*c));
                }
                let keep = verdict.as_bool()?;
                session
                    .send_decision(query_id, keep)
                    .map_err(|e| io_err_at(path.clone(), e))?;
            }
            FilteredIngestStep::Done(info) => return Ok(info),
        }
    }
}

fn store_path_string(store_path: String) -> Value {
    let ctx = NixContext::from(NixContextElement::Plain(store_path.clone()));
    Value::String(NixString::new_context_from(ctx, store_path))
}

fn drv_path_string(drv_path: &str) -> Value {
    let ctx = NixContext::from(NixContextElement::Derivation(drv_path.to_string()));
    Value::String(NixString::new_context_from(ctx, drv_path))
}

fn output_path_string(drv_path: &str, out_name: &str, out_path: String) -> Value {
    let ctx = NixContext::from(NixContextElement::Single {
        name: out_name.to_string(),
        derivation: drv_path.to_string(),
    });
    Value::String(NixString::new_context_from(ctx, out_path))
}

async fn opt_string_attr_opt(
    co: &GenCo,
    attrs: &NixAttrs,
    key: &str,
) -> Result<Option<String>, ErrorKind> {
    match attrs.select(key) {
        Some(v) => {
            let forced = generators::request_force(co, v.clone()).await;
            if matches!(forced, Value::Null) {
                return Ok(None);
            }
            Ok(Some(forced.to_str()?.to_str()?.to_string()))
        }
        None => Ok(None),
    }
}

async fn opt_bool_attr(co: &GenCo, attrs: &NixAttrs, key: &str) -> Result<bool, ErrorKind> {
    match attrs.select(key) {
        Some(v) => generators::request_force(co, v.clone()).await.as_bool(),
        None => Ok(false),
    }
}

fn io_err(err: std::io::Error) -> ErrorKind {
    ErrorKind::IO {
        path: None,
        error: Rc::new(err),
    }
}

fn io_err_at(path: PathBuf, err: std::io::Error) -> ErrorKind {
    ErrorKind::IO {
        path: Some(path),
        error: Rc::new(err),
    }
}

fn parse_hash_algo(algo: &[u8]) -> Result<HashAlgo, ErrorKind> {
    match algo {
        b"sha256" => Ok(HashAlgo::Sha256),
        b"sha512" => Ok(HashAlgo::Sha512),
        b"sha1" => Ok(HashAlgo::Sha1),
        b"md5" => Ok(HashAlgo::Md5),
        _ => Err(ErrorKind::Abort(format!(
            "unsupported hash algorithm: {}",
            String::from_utf8_lossy(algo)
        ))),
    }
}

fn digest_to_hex(digest: HashDigest) -> Option<String> {
    match digest.format? {
        hash_digest::Format::Raw(bytes) => Some(HEXLOWER.encode(&bytes)),
        hash_digest::Format::Encoded(s) => Some(s),
    }
}

fn hash_reader(algo: HashAlgo, reader: &mut dyn Read) -> std::io::Result<String> {
    let mut buf = [0u8; 8192];
    match algo {
        HashAlgo::Sha256 => {
            let mut h = Sha256::new();
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(HEXLOWER.encode(&h.finalize()))
        }
        HashAlgo::Sha512 => {
            let mut h = Sha512::new();
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(HEXLOWER.encode(&h.finalize()))
        }
        HashAlgo::Sha1 => {
            let mut h = Sha1::new();
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(HEXLOWER.encode(&h.finalize()))
        }
        HashAlgo::Md5 => {
            let mut h = Md5::new();
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(HEXLOWER.encode(&h.finalize()))
        }
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unsupported hash algorithm",
        )),
    }
}

async fn flake_ref_attrs_to_string(co: &GenCo, attrs: &NixAttrs) -> Result<String, ErrorKind> {
    use nix_compat::flakeref::FlakeRef;

    let ref_type = opt_string_attr_opt(co, attrs, "type")
        .await?
        .ok_or_else(|| ErrorKind::AttributeNotFound {
            name: "type".to_string(),
        })?;
    let r#ref = opt_string_attr_opt(co, attrs, "ref").await?;
    let rev = opt_string_attr_opt(co, attrs, "rev").await?;
    let nar_hash = opt_string_attr_opt(co, attrs, "narHash").await?;
    let last_modified = opt_u64_attr(co, attrs, "lastModified").await?;
    let rev_count = opt_u64_attr(co, attrs, "revCount").await?;

    let fref = match ref_type.as_str() {
        "github" => FlakeRef::GitHub {
            owner: opt_string_attr_opt(co, attrs, "owner").await?.unwrap_or_default(),
            repo: opt_string_attr_opt(co, attrs, "repo").await?.unwrap_or_default(),
            host: opt_string_attr_opt(co, attrs, "host").await?,
            keytype: None,
            public_key: None,
            public_keys: None,
            r#ref,
            rev,
        },
        "gitlab" => FlakeRef::GitLab {
            owner: opt_string_attr_opt(co, attrs, "owner").await?.unwrap_or_default(),
            repo: opt_string_attr_opt(co, attrs, "repo").await?.unwrap_or_default(),
            host: opt_string_attr_opt(co, attrs, "host").await?,
            keytype: None,
            public_key: None,
            public_keys: None,
            r#ref,
            rev,
        },
        "sourcehut" => FlakeRef::SourceHut {
            owner: opt_string_attr_opt(co, attrs, "owner").await?.unwrap_or_default(),
            repo: opt_string_attr_opt(co, attrs, "repo").await?.unwrap_or_default(),
            host: opt_string_attr_opt(co, attrs, "host").await?,
            keytype: None,
            public_key: None,
            public_keys: None,
            r#ref,
            rev,
        },
        "path" => FlakeRef::Path {
            path: PathBuf::from(opt_string_attr_opt(co, attrs, "path").await?.unwrap_or_default()),
            rev,
            nar_hash,
            rev_count,
            last_modified,
        },
        "indirect" => FlakeRef::Indirect {
            id: opt_string_attr_opt(co, attrs, "id").await?.unwrap_or_default(),
            r#ref,
            rev,
        },
        "git" => {
            let url_s = opt_string_attr_opt(co, attrs, "url").await?.unwrap_or_default();
            let url = url::Url::parse(&url_s)
                .map_err(|e| ErrorKind::Abort(format!("invalid git URL '{url_s}': {e}")))?;
            FlakeRef::Git {
                url,
                r#ref,
                rev,
                keytype: None,
                public_key: None,
                public_keys: None,
                shallow: opt_bool_attr(co, attrs, "shallow").await?,
                submodules: opt_bool_attr(co, attrs, "submodules").await?,
                export_ignore: opt_bool_attr(co, attrs, "exportIgnore").await?,
                all_refs: opt_bool_attr(co, attrs, "allRefs").await?,
                verify_commit: opt_bool_attr(co, attrs, "verifyCommit").await?,
            }
        }
        "tarball" => {
            let url_s = opt_string_attr_opt(co, attrs, "url").await?.unwrap_or_default();
            let url = url::Url::parse(&url_s)
                .map_err(|e| ErrorKind::Abort(format!("invalid tarball URL '{url_s}': {e}")))?;
            FlakeRef::Tarball {
                url,
                nar_hash,
                rev,
                rev_count,
                last_modified,
            }
        }
        "file" => {
            let url_s = opt_string_attr_opt(co, attrs, "url").await?.unwrap_or_default();
            let url = url::Url::parse(&url_s)
                .map_err(|e| ErrorKind::Abort(format!("invalid file URL '{url_s}': {e}")))?;
            FlakeRef::File {
                url,
                nar_hash,
                rev,
                rev_count,
                last_modified,
            }
        }
        "hg" => FlakeRef::Mercurial { r#ref, rev },
        _ => {
            return Ok(opt_string_attr_opt(co, attrs, "url")
                .await?
                .unwrap_or_else(|| format!("{ref_type}:")));
        }
    };

    let uri = fref.to_uri().to_string();
    let normalized = uri
        .strip_prefix("github://")
        .map(|s| format!("github:{s}"))
        .or_else(|| uri.strip_prefix("gitlab://").map(|s| format!("gitlab:{s}")))
        .or_else(|| uri.strip_prefix("sourcehut://").map(|s| format!("sourcehut:{s}")))
        .or_else(|| uri.strip_prefix("path://").map(|s| format!("path:{s}")))
        .or_else(|| uri.strip_prefix("indirect://").map(ToString::to_string))
        .unwrap_or(uri);
    Ok(normalized)
}

async fn opt_u64_attr(co: &GenCo, attrs: &NixAttrs, key: &str) -> Result<Option<u64>, ErrorKind> {
    match attrs.select(key) {
        Some(v) => {
            let forced = generators::request_force(co, v.clone()).await;
            if matches!(forced, Value::Null) {
                return Ok(None);
            }
            let i = forced.as_int()?;
            Ok((i >= 0).then_some(i as u64))
        }
        None => Ok(None),
    }
}

fn parse_flake_ref_pure(input: &str) -> Result<NixAttrs, ErrorKind> {
    use nix_compat::flakeref::FlakeRef;
    use std::str::FromStr;

    // Handle bare local paths directly before calling `FlakeRef::from_str`.
    if input.starts_with('/') || input.starts_with('.') {
        return Ok(NixAttrs::from_iter([
            (NixString::from("type"), Value::from("path")),
            (NixString::from("path"), Value::from(input)),
        ]));
    }

    // Handle bare registry IDs (e.g. `nixpkgs` or `nixpkgs/nixos-unstable`).
    if !input.contains(':') {
        let mut iter = input.splitn(2, '/');
        let id = iter.next().unwrap_or(input);
        let mut entries = vec![
            (NixString::from("type"), Value::from("indirect")),
            (NixString::from("id"), Value::from(id)),
        ];
        if let Some(r) = iter.next().filter(|s| !s.is_empty()) {
            entries.push((NixString::from("ref"), Value::from(r)));
        }
        return Ok(NixAttrs::from_iter(entries));
    }

    let parsed = FlakeRef::from_str(input)
        .map_err(|e| ErrorKind::Abort(format!("invalid flake reference '{input}': {e}")))?;

    let mut entries = Vec::new();
    match parsed {
        FlakeRef::GitHub {
            owner,
            repo,
            host,
            r#ref,
            rev,
            ..
        } => {
            entries.push((NixString::from("type"), Value::from("github")));
            entries.push((NixString::from("owner"), Value::from(owner)));
            entries.push((NixString::from("repo"), Value::from(repo)));
            if let Some(h) = host {
                entries.push((NixString::from("host"), Value::from(h)));
            }
            if let Some(r) = r#ref {
                entries.push((NixString::from("ref"), Value::from(r)));
            }
            if let Some(r) = rev {
                entries.push((NixString::from("rev"), Value::from(r)));
            }
        }
        FlakeRef::GitLab {
            owner,
            repo,
            host,
            r#ref,
            rev,
            ..
        } => {
            entries.push((NixString::from("type"), Value::from("gitlab")));
            entries.push((NixString::from("owner"), Value::from(owner)));
            entries.push((NixString::from("repo"), Value::from(repo)));
            if let Some(h) = host {
                entries.push((NixString::from("host"), Value::from(h)));
            }
            if let Some(r) = r#ref {
                entries.push((NixString::from("ref"), Value::from(r)));
            }
            if let Some(r) = rev {
                entries.push((NixString::from("rev"), Value::from(r)));
            }
        }
        FlakeRef::SourceHut {
            owner,
            repo,
            host,
            r#ref,
            rev,
            ..
        } => {
            entries.push((NixString::from("type"), Value::from("sourcehut")));
            entries.push((NixString::from("owner"), Value::from(owner)));
            entries.push((NixString::from("repo"), Value::from(repo)));
            if let Some(h) = host {
                entries.push((NixString::from("host"), Value::from(h)));
            }
            if let Some(r) = r#ref {
                entries.push((NixString::from("ref"), Value::from(r)));
            }
            if let Some(r) = rev {
                entries.push((NixString::from("rev"), Value::from(r)));
            }
        }
        FlakeRef::Path {
            path,
            rev,
            nar_hash,
            rev_count,
            last_modified,
        } => {
            entries.push((NixString::from("type"), Value::from("path")));
            entries.push((
                NixString::from("path"),
                Value::from(path.to_string_lossy().to_string()),
            ));
            if let Some(r) = rev {
                entries.push((NixString::from("rev"), Value::from(r)));
            }
            if let Some(h) = nar_hash {
                entries.push((NixString::from("narHash"), Value::from(h)));
            }
            if let Some(rc) = rev_count {
                entries.push((NixString::from("revCount"), Value::Integer(rc as i64)));
            }
            if let Some(lm) = last_modified {
                entries.push((NixString::from("lastModified"), Value::Integer(lm as i64)));
            }
        }
        FlakeRef::Git {
            url,
            r#ref,
            rev,
            shallow,
            submodules,
            export_ignore,
            all_refs,
            verify_commit,
            ..
        } => {
            let mut clean = url.clone();
            clean.set_query(None);
            entries.push((NixString::from("type"), Value::from("git")));
            entries.push((NixString::from("url"), Value::from(clean.to_string())));
            if let Some(r) = r#ref {
                entries.push((NixString::from("ref"), Value::from(r)));
            }
            if let Some(r) = rev {
                entries.push((NixString::from("rev"), Value::from(r)));
            }
            if shallow {
                entries.push((NixString::from("shallow"), Value::Bool(true)));
            }
            if submodules {
                entries.push((NixString::from("submodules"), Value::Bool(true)));
            }
            if export_ignore {
                entries.push((NixString::from("exportIgnore"), Value::Bool(true)));
            }
            if all_refs {
                entries.push((NixString::from("allRefs"), Value::Bool(true)));
            }
            if verify_commit {
                entries.push((NixString::from("verifyCommit"), Value::Bool(true)));
            }
        }
        FlakeRef::Tarball {
            url,
            nar_hash,
            rev,
            rev_count,
            last_modified,
        } => {
            let mut clean = url.clone();
            clean.set_query(None);
            entries.push((NixString::from("type"), Value::from("tarball")));
            entries.push((NixString::from("url"), Value::from(clean.to_string())));
            if let Some(r) = rev {
                entries.push((NixString::from("rev"), Value::from(r)));
            }
            if let Some(h) = nar_hash {
                entries.push((NixString::from("narHash"), Value::from(h)));
            }
            if let Some(rc) = rev_count {
                entries.push((NixString::from("revCount"), Value::Integer(rc as i64)));
            }
            if let Some(lm) = last_modified {
                entries.push((NixString::from("lastModified"), Value::Integer(lm as i64)));
            }
        }
        FlakeRef::File {
            url,
            nar_hash,
            rev,
            rev_count,
            last_modified,
        } => {
            let mut clean = url.clone();
            clean.set_query(None);
            entries.push((NixString::from("type"), Value::from("file")));
            entries.push((NixString::from("url"), Value::from(clean.to_string())));
            if let Some(r) = rev {
                entries.push((NixString::from("rev"), Value::from(r)));
            }
            if let Some(h) = nar_hash {
                entries.push((NixString::from("narHash"), Value::from(h)));
            }
            if let Some(rc) = rev_count {
                entries.push((NixString::from("revCount"), Value::Integer(rc as i64)));
            }
            if let Some(lm) = last_modified {
                entries.push((NixString::from("lastModified"), Value::Integer(lm as i64)));
            }
        }
        FlakeRef::Indirect { id, r#ref, rev } => {
            entries.push((NixString::from("type"), Value::from("indirect")));
            entries.push((NixString::from("id"), Value::from(id)));
            if let Some(r) = r#ref {
                entries.push((NixString::from("ref"), Value::from(r)));
            }
            if let Some(r) = rev {
                entries.push((NixString::from("rev"), Value::from(r)));
            }
        }
        FlakeRef::Mercurial { r#ref, rev } => {
            entries.push((NixString::from("type"), Value::from("hg")));
            if let Some(r) = r#ref {
                entries.push((NixString::from("ref"), Value::from(r)));
            }
            if let Some(r) = rev {
                entries.push((NixString::from("rev"), Value::from(r)));
            }
        }
        other => {
            return Err(ErrorKind::Abort(format!(
                "unsupported flake reference variant: {other:?}"
            )));
        }
    }

    Ok(NixAttrs::from_iter(entries))
}

fn parse_nix_path_value(nix_path: Option<&str>) -> Value {
    let mut items = Vec::new();
    if let Some(raw) = nix_path {
        for entry in raw.split(':').filter(|s| !s.is_empty()) {
            let (prefix, path) = match entry.split_once('=') {
                Some((p, path)) => (p, path),
                None => ("", entry),
            };
            items.push(Value::attrs(NixAttrs::from_iter([
                ("prefix", Value::from(prefix)),
                ("path", Value::from(path)),
            ])));
        }
    }
    Value::List(snix_eval::NixList::from(items))
}


