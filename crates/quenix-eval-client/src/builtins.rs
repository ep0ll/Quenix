//! Purely sandboxed Nix builtins backed by `GrpcEvalIO` and `GrpcGlueBackend`.
//!
//! All API signatures match the exact public surface of `snix-eval` (`default-features = false`):
//! - Uses `genawaiter::rc::Gen` + `generators::pin_generator` for `Builtin::new`.
//! - Calls `GrpcEvalIO` directly (never `pub(crate)` generator helpers).
//! - Evaluates `builtins.filterSource` / `builtins.path { filter = ...; }` closures
//!   natively on the VM thread via `generators::request_call_with` + `request_force`.
//! - Uses `NixContext::from(NixContextElement::...)` with exact output names.

use std::ffi::OsStr;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;

use bstr::ByteSlice;
use bytes::Bytes;
use data_encoding::HEXLOWER;
use genawaiter::rc::Gen;
use md5::Md5;
use quenix_proto::common::v1::{HashAlgo, HashDigest, hash_digest};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use snix_eval::builtins::coerce_value_to_path;
use snix_eval::generators::{self, GenCo};
use snix_eval::{
    Builtin, CoercionKind, ErrorKind, EvalIO, NixAttrs, NixContext, NixContextElement, NixString,
    Value,
};

use crate::glue::{FetchSpec, FilteredIngestStep, GlueBackend, GrpcGlueBackend};

/// Returns all Quenix gRPC-backed builtins ready to register on `EvaluationBuilder`.
pub fn quenix_builtins(backend: GrpcGlueBackend) -> Vec<(&'static str, Value)> {
    let backend = Rc::new(backend);
    let current_time = backend.eval_io().current_time();

    let mut out = Vec::with_capacity(18);
    out.push(("currentTime", Value::Integer(current_time)));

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

    // --- Pure glue builtins (moved out of daemon/glue per matrix) ---
    out.push(make_builtin("placeholder", 1, |_co, mut args| async move {
        let output = args.pop().unwrap().to_str()?;
        let mut hasher = Sha256::new();
        hasher.update(b"nix-output:");
        hasher.update(output.as_bytes());
        let digest = hasher.finalize();
        Ok(Value::from(format!("/{}", encode_nix_base32(&digest[..20]))))
    }));

    out.push(make_builtin("parseFlakeRef", 1, |_co, mut args| async move {
        let input = args.pop().unwrap().to_str()?;
        let s = input.to_str()?;
        let attrs = parse_flake_ref_pure(s)?;
        Ok(Value::attrs(attrs))
    }));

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
                    Some(v) => Some(v.clone().to_str()?.as_bytes().to_vec()),
                    None => None,
                };
                let recursive = match attrs.select("recursive") {
                    Some(v) => v.clone().as_bool()?,
                    None => true,
                };
                let expected_hash = match attrs.select("sha256") {
                    Some(v) => Some(HashDigest {
                        algo: HashAlgo::Sha256 as i32,
                        format: Some(hash_digest::Format::Encoded(
                            v.clone().to_str()?.to_str()?.to_string(),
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
        out.push(make_builtin("fetchurl", 1, move |_co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let arg = args.pop().unwrap();
                let (url, name, expected_hash) = match arg {
                    Value::String(s) => (s.to_str()?.to_string(), None, None),
                    Value::Attrs(attrs) => {
                        let url = attrs
                            .select_required("url")?
                            .clone()
                            .to_str()?
                            .to_str()?
                            .to_string();
                        let name = opt_string_attr_opt(&attrs, "name")?;
                        let expected_hash = opt_string_attr_opt(&attrs, "sha256")?.map(|h| {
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
        out.push(make_builtin("fetchTarball", 1, move |_co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let arg = args.pop().unwrap();
                let (url, name, expected_nar_hash) = match arg {
                    Value::String(s) => (s.to_str()?.to_string(), None, None),
                    Value::Attrs(attrs) => {
                        let url = attrs
                            .select_required("url")?
                            .clone()
                            .to_str()?
                            .to_str()?
                            .to_string();
                        let name = opt_string_attr_opt(&attrs, "name")?;
                        let expected = opt_string_attr_opt(&attrs, "sha256")?.map(|h| HashDigest {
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
        out.push(make_builtin("fetchGit", 1, move |_co, mut args| {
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
                            let url = attrs
                                .select_required("url")?
                                .clone()
                                .to_str()?
                                .to_str()?
                                .to_string();
                            let name = opt_string_attr_opt(&attrs, "name")?;
                            let rev = opt_string_attr_opt(&attrs, "rev")?.unwrap_or_default();
                            let r#ref = opt_string_attr_opt(&attrs, "ref")?.unwrap_or_default();
                            let submodules = opt_bool_attr(&attrs, "submodules")?;
                            let all_refs = opt_bool_attr(&attrs, "allRefs")?;
                            let shallow = opt_bool_attr(&attrs, "shallow")?;
                            let expected_nar_hash =
                                opt_string_attr_opt(&attrs, "narHash")?.map(|h| HashDigest {
                                    algo: HashAlgo::Sha256 as i32,
                                    format: Some(hash_digest::Format::Encoded(h)),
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

    // --- Derivation registration (ATerm/envelope built locally, registered in quenixd) ---
    {
        let b = Rc::clone(&backend);
        out.push(make_builtin("derivationStrict", 1, move |_co, mut args| {
            let b = Rc::clone(&b);
            async move {
                let attrs = args.pop().unwrap().to_attrs()?;
                let name = attrs
                    .select_required("name")?
                    .clone()
                    .to_str()?
                    .to_str()?
                    .to_string();

                let mut env = serde_json::Map::new();
                for (k, v) in attrs.iter() {
                    let key = k.to_str()?.to_string();
                    match v {
                        Value::String(s) => {
                            env.insert(key, serde_json::Value::String(s.to_str()?.to_string()));
                        }
                        Value::Bool(flag) => {
                            env.insert(key, serde_json::Value::Bool(*flag));
                        }
                        Value::Integer(n) => {
                            env.insert(key, serde_json::Value::Number((*n).into()));
                        }
                        _ => {}
                    }
                }
                let payload = serde_json::to_vec(&env).map_err(|e| {
                    io_err(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                })?;

                let reg = b
                    .register_derivation(&name, Bytes::from(payload))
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
        Gen::new(move |co| generators::pin_generator(f(co, args)))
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

fn opt_string_attr_opt(attrs: &NixAttrs, key: &str) -> Result<Option<String>, ErrorKind> {
    match attrs.select(key) {
        Some(v) => Ok(Some(v.clone().to_str()?.to_str()?.to_string())),
        None => Ok(None),
    }
}

fn opt_bool_attr(attrs: &NixAttrs, key: &str) -> Result<bool, ErrorKind> {
    match attrs.select(key) {
        Some(v) => v.clone().as_bool(),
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

fn parse_flake_ref_pure(input: &str) -> Result<NixAttrs, ErrorKind> {
    let mut entries = Vec::new();
    if let Ok(parsed) = url::Url::parse(input) {
        let scheme = parsed.scheme();
        if scheme == "github" || scheme == "gitlab" || scheme == "sourcehut" {
            entries.push((NixString::from("type"), Value::from(scheme)));
            let mut segs = parsed.path().trim_matches('/').split('/');
            if let Some(owner) = segs.next().filter(|s| !s.is_empty()) {
                entries.push((NixString::from("owner"), Value::from(owner)));
            }
            if let Some(repo) = segs.next().filter(|s| !s.is_empty()) {
                entries.push((NixString::from("repo"), Value::from(repo)));
            }
            if let Some(r) = segs.next().filter(|s| !s.is_empty()) {
                entries.push((NixString::from("ref"), Value::from(r)));
            }
        } else if scheme == "path" {
            entries.push((NixString::from("type"), Value::from("path")));
            entries.push((NixString::from("path"), Value::from(parsed.path())));
        } else {
            entries.push((NixString::from("type"), Value::from(scheme)));
            entries.push((NixString::from("url"), Value::from(input)));
        }
        for (k, v) in parsed.query_pairs() {
            entries.push((NixString::from(k.as_ref()), Value::from(v.as_ref())));
        }
    } else if input.starts_with('/') || input.starts_with('.') {
        entries.push((NixString::from("type"), Value::from("path")));
        entries.push((NixString::from("path"), Value::from(input)));
    } else {
        entries.push((NixString::from("type"), Value::from("indirect")));
        entries.push((NixString::from("id"), Value::from(input)));
    }

    Ok(NixAttrs::from_iter(entries))
}

/// Minimal Nix base32 alphabet encoder used by pure `builtins.placeholder`.
fn encode_nix_base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let len = (bytes.len() * 8 - 1) / 5 + 1;
    let mut out = String::with_capacity(len);
    for n in (0..len).rev() {
        let b = n * 5;
        let i = b / 8;
        let j = b % 8;
        let c =
            (bytes[i] >> j) | if i + 1 < bytes.len() { bytes[i + 1] << (8 - j) } else { 0 };
        out.push(ALPHABET[(c & 0x1f) as usize] as char);
    }
    out
}
