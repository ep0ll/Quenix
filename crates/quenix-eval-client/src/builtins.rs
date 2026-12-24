//! Complete Nix expression language builtins wired exclusively over `EvalBridge` gRPC.
//!
//! Pure builtins (`placeholder`, `parseFlakeRef`) execute directly inside the evaluator.
//! Every non-sandboxed builtin routes through `GrpcEvalIO` or `GrpcGlueBackend` to `quenixd`.

use std::collections::{BTreeMap, BTreeSet, btree_map};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use bstr::ByteSlice;
use data_encoding::HEXLOWER;
use nix_compat::derivation::{DerivationBuilder, OutputHash, OutputName, OutputsBuilder};
use nix_compat::flakeref;
use nix_compat::nixhash::{HashAlgo, NixHash};
use nix_compat::store_path::{StorePath, StorePathName, StorePathNameBuf, StorePathRef, hash_placeholder};
use quenix_proto::common::v1::HashAlgo as ProtoHashAlgo;
use quenix_proto::eval::v1::GitFetch;
use snix_eval::builtin_macros::builtins;
use snix_eval::builtins::coerce_value_to_path;
use snix_eval::generators::{self, Gen, GenCo, emit_warning_kind};
use snix_eval::{
    AddContext, CatchableErrorKind, CoercionKind, ErrorKind, EvalIO, EvaluationBuilder, NixAttrs,
    NixContext, NixContextElement, NixString, Value, WarningKind, try_cek, try_cek_to_value,
};

use crate::glue::GrpcGlueBackend;
use crate::io::GrpcEvalIO;

/// Combined lightweight gRPC client state passed to stateful Nix builtins.
#[derive(Clone)]
pub struct SandboxedState {
    pub io: Rc<GrpcEvalIO>,
    pub backend: Rc<GrpcGlueBackend>,
}

const IGNORE_NULLS: &str = "__ignoreNulls";
const STRUCTURED_ATTRS_ENABLE_KEY: &str = "__structuredAttrs";
const STRUCTURED_ATTRS_JSON_KEY: &str = "__json";

/// Minimal `builtins.derivation` wrapper (matches C++ Nix / Snix semantics).
const DERIVATION_NIX: &str = r#"
drvAttrs @ { outputs ? [ "out" ], ... }:
let
  strict = derivationStrict drvAttrs;
  commonAttrs = drvAttrs // (builtins.listToAttrs outputsList) // {
    all = map (x: x.value) outputsList;
    inherit drvAttrs;
  };
  outputToAttrListElement = outputName: {
    name = outputName;
    value = commonAttrs // {
      outPath = builtins.getAttr outputName strict;
      drvPath = strict.drvPath;
      type = "derivation";
      inherit outputName;
    };
  };
  outputsList = map outputToAttrListElement outputs;
in
  (builtins.head outputsList).value
"#;

/// Registers all pure, I/O, fetcher, import, and derivation builtins onto a
/// sandboxed `snix_eval::EvaluationBuilder`.
pub fn add_sandboxed_builtins<'co, 'ro, 'env, IO>(
    builder: EvaluationBuilder<'co, 'ro, 'env, IO>,
    io: Rc<GrpcEvalIO>,
    backend: Rc<GrpcGlueBackend>,
) -> EvaluationBuilder<'co, 'ro, 'env, IO> {
    let current_time = io.current_time();
    let state = Rc::new(SandboxedState { io, backend });

    builder
        .add_builtins(vec![("currentTime", Value::Integer(current_time))])
        .add_builtins(pure_glue_builtins::builtins())
        .add_builtins(sandboxed_io_builtins::builtins(Rc::clone(&state)))
        .add_builtins(sandboxed_fetcher_builtins::builtins(Rc::clone(&state)))
        .add_builtins(sandboxed_import_builtins::builtins(Rc::clone(&state)))
        .add_builtins(sandboxed_derivation_builtins::builtins(state))
        .add_src_builtin("derivation", DERIVATION_NIX)
}

async fn select_string(
    co: &GenCo,
    attrs: &NixAttrs,
    key: &str,
) -> Result<Result<Option<String>, CatchableErrorKind>, ErrorKind> {
    if let Some(attr) = attrs.select(key) {
        let s = generators::request_force(co, attr.clone()).await;
        if s.is_catchable() {
            return Ok(Err(s.try_into().expect("catchable")));
        }
        return Ok(Ok(Some(s.to_str()?.to_str()?.to_owned())));
    }
    Ok(Ok(None))
}

/// Pure builtins that require zero daemon communication.
#[builtins]
mod pure_glue_builtins {
    use super::*;

    #[builtin("placeholder")]
    async fn builtin_placeholder(co: GenCo, input: Value) -> Result<Value, ErrorKind> {
        if input.is_catchable() {
            return Ok(input);
        }
        let nix_string = input
            .to_str()
            .context("looking at output name in builtins.placeholder")?;
        let output_name = nix_string.to_str()?;
        Ok(hash_placeholder(output_name).into())
    }

    #[builtin("parseFlakeRef")]
    async fn builtin_parse_flake_ref(co: GenCo, value: Value) -> Result<Value, ErrorKind> {
        let flake_ref = value.to_str()?;
        let flake_ref_str = flake_ref.to_str()?;
        let parsed = flake_ref_str
            .parse()
            .map_err(|err| ErrorKind::SnixError(Arc::new(err)))?;

        let mut attrs = BTreeMap::new();
        match parsed {
            flakeref::FlakeRef::Git { url, .. } => {
                attrs.insert("type".into(), Value::from("git"));
                attrs.insert("url".into(), Value::from(url.to_string()));
            }
            flakeref::FlakeRef::GitHub {
                owner, repo, r#ref, ..
            } => {
                attrs.insert("type".into(), Value::from("github"));
                attrs.insert("owner".into(), Value::from(owner));
                attrs.insert("repo".into(), Value::from(repo));
                if let Some(ref_name) = r#ref {
                    attrs.insert("ref".into(), Value::from(ref_name));
                }
            }
            flakeref::FlakeRef::GitLab { owner, repo, .. } => {
                attrs.insert("type".into(), Value::from("gitlab"));
                attrs.insert("owner".into(), Value::from(owner));
                attrs.insert("repo".into(), Value::from(repo));
            }
            flakeref::FlakeRef::File { url, .. } => {
                attrs.insert("type".into(), Value::from("file"));
                attrs.insert("url".into(), Value::from(url.to_string()));
            }
            flakeref::FlakeRef::Tarball { url, .. } => {
                attrs.insert("type".into(), Value::from("tarball"));
                attrs.insert("url".into(), Value::from(url.to_string()));
            }
            flakeref::FlakeRef::Path { path, .. } => {
                attrs.insert("type".into(), Value::from("path"));
                attrs.insert(
                    "path".into(),
                    Value::from(path.to_string_lossy().into_owned()),
                );
            }
            _ => {
                attrs.insert("type".into(), Value::from("indirect"));
                attrs.insert("url".into(), Value::from(flake_ref_str));
            }
        }
        Ok(Value::Attrs(attrs.into()))
    }
}

/// Impure Nix language builtins routed exclusively via `GrpcEvalIO` (never `StdIO`).
#[builtins(state = "Rc<SandboxedState>")]
mod sandboxed_io_builtins {
    use super::*;

    fn hash_reader(algo: &str, mut r: impl Read) -> Result<String, ErrorKind> {
        use sha2::Digest;
        let mut buf = [0u8; 8192];
        match algo {
            "md5" => {
                use md5::Digest as _;
                let mut h = md5::Md5::new();
                loop {
                    let n = r.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                }
                Ok(HEXLOWER.encode(&h.finalize()))
            }
            "sha1" => {
                let mut h = sha1::Sha1::new();
                loop {
                    let n = r.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                }
                Ok(HEXLOWER.encode(&h.finalize()))
            }
            "sha256" => {
                let mut h = sha2::Sha256::new();
                loop {
                    let n = r.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                }
                Ok(HEXLOWER.encode(&h.finalize()))
            }
            "sha512" => {
                let mut h = sha2::Sha512::new();
                loop {
                    let n = r.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                }
                Ok(HEXLOWER.encode(&h.finalize()))
            }
            other => Err(ErrorKind::UnknownHashType(other.to_string())),
        }
    }

    #[builtin("getEnv")]
    async fn builtin_get_env(
        state: Rc<SandboxedState>,
        co: GenCo,
        var: Value,
    ) -> Result<Value, ErrorKind> {
        let key = std::ffi::OsStr::from_bytes(&var.to_str()?);
        let val = state.io.get_env(key).unwrap_or_default();
        Ok(Value::String(NixString::from(val.as_os_str().as_bytes())))
    }

    #[builtin("hashFile")]
    async fn builtin_hash_file(
        state: Rc<SandboxedState>,
        co: GenCo,
        algo: Value,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let algo_str = algo.to_str()?;
        let algo_s = algo_str.to_str()?;
        let path = try_cek_to_value!(coerce_value_to_path(&co, path).await?);

        // Prefer server-side hashing when `apicap: "eval.hash_file"` is enabled.
        let proto_algo = match algo_s {
            "md5" => Some(ProtoHashAlgo::Md5),
            "sha1" => Some(ProtoHashAlgo::Sha1),
            "sha256" => Some(ProtoHashAlgo::Sha256),
            "sha512" => Some(ProtoHashAlgo::Sha512),
            _ => None,
        };
        if let Some(pa) = proto_algo
            && let Some(raw) = state.io.hash_file_remote(&path, pa).map_err(|e| ErrorKind::IO {
                path: Some(path.clone()),
                error: Rc::new(e),
            })?
        {
            return Ok(Value::from(HEXLOWER.encode(&raw)));
        }

        // Transparent fallback: stream via `EvalBridge.OpenFile` and hash locally.
        let reader = state.io.open(&path).map_err(|e| ErrorKind::IO {
            path: Some(path),
            error: Rc::new(e),
        })?;
        hash_reader(algo_s, reader).map(Value::from)
    }

    #[builtin("pathExists")]
    async fn builtin_path_exists(
        state: Rc<SandboxedState>,
        co: GenCo,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let path = try_cek_to_value!(coerce_value_to_path(&co, path).await?);
        let exists = state.io.path_exists(&path).map_err(|e| ErrorKind::IO {
            path: Some(path),
            error: Rc::new(e),
        })?;
        Ok(Value::Bool(exists))
    }

    #[builtin("readDir")]
    async fn builtin_read_dir(
        state: Rc<SandboxedState>,
        co: GenCo,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let path = try_cek_to_value!(coerce_value_to_path(&co, path).await?);
        let dir = state.io.read_dir(&path).map_err(|e| ErrorKind::IO {
            path: Some(path),
            error: Rc::new(e),
        })?;
        let res = dir.into_iter().map(|(name, ftype)| {
            (
                NixString::from(
                    String::from_utf8(name.to_vec()).expect("parsing file name as string"),
                ),
                Value::from(ftype.to_string()),
            )
        });
        Ok(Value::attrs(NixAttrs::from_iter(res)))
    }

    #[builtin("readFile")]
    async fn builtin_read_file(
        state: Rc<SandboxedState>,
        co: GenCo,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let path = try_cek_to_value!(coerce_value_to_path(&co, path).await?);
        let mut buf = Vec::new();
        state
            .io
            .open(&path)
            .map_err(|e| ErrorKind::IO {
                path: Some(path.clone()),
                error: Rc::new(e),
            })?
            .read_to_end(&mut buf)?;
        Ok(Value::from(buf))
    }

    #[builtin("readFileType")]
    async fn builtin_read_file_type(
        state: Rc<SandboxedState>,
        co: GenCo,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let path = try_cek_to_value!(coerce_value_to_path(&co, path).await?);
        let ftype = state.io.file_type(&path).map_err(|e| ErrorKind::IO {
            path: Some(path),
            error: Rc::new(e),
        })?;
        Ok(Value::from(ftype.to_string()))
    }
}

/// Network and repository fetcher builtins routed exclusively via `EvalBridge.FetchSource`.
#[builtins(state = "Rc<SandboxedState>")]
mod sandboxed_fetcher_builtins {
    use super::*;

    struct FetchArgs {
        url: String,
        name: Option<String>,
        sha256: Option<[u8; 32]>,
    }

    async fn extract_fetch_args(
        co: &GenCo,
        args: Value,
    ) -> Result<Result<FetchArgs, CatchableErrorKind>, ErrorKind> {
        if let Ok(url_str) = args.to_str() {
            let s = String::from_utf8(url_str.as_bytes().to_vec()).map_err(|_| ErrorKind::Utf8)?;
            return Ok(Ok(FetchArgs {
                url: s,
                name: None,
                sha256: None,
            }));
        }

        let attrs = args.to_attrs().map_err(|_| ErrorKind::TypeError {
            expected: "attribute set or contextless string",
            actual: args.type_of(),
        })?;

        const VALID_KEYS: [&[u8]; 3] = [b"url", b"name", b"sha256"];
        if let Some(first_invalid) = attrs.keys().find(|k| !VALID_KEYS.contains(&k.as_bytes())) {
            return Err(ErrorKind::UnexpectedArgumentBuiltin(first_invalid.clone()));
        }

        let url = try_cek!(select_string(co, &attrs, "url").await?)
            .ok_or_else(|| ErrorKind::AttributeNotFound { name: "url".into() })?;
        let name = try_cek!(select_string(co, &attrs, "name").await?);
        let sha256_str = try_cek!(select_string(co, &attrs, "sha256").await?);

        let sha256 = sha256_str
            .map(|s| match NixHash::from_str(&s, Some(HashAlgo::Sha256)) {
                Ok(NixHash::Sha256(d)) => Ok(d),
                _ => Err(ErrorKind::InvalidHash(s)),
            })
            .transpose()?;

        Ok(Ok(FetchArgs { url, name, sha256 }))
    }

    fn store_path_string_with_context(store_path: String) -> Value {
        let context = NixContext::new().append(NixContextElement::Plain(store_path.clone()));
        Value::String(NixString::new_context_from(context, store_path))
    }

    #[builtin("fetchurl")]
    async fn builtin_fetchurl(
        state: Rc<SandboxedState>,
        co: GenCo,
        args: Value,
    ) -> Result<Value, ErrorKind> {
        let args = try_cek_to_value!(extract_fetch_args(&co, args).await?);
        let resp = state
            .backend
            .fetch_url(args.url, args.name, args.sha256)
            .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;
        Ok(store_path_string_with_context(resp.store_path))
    }

    #[builtin("fetchTarball")]
    async fn builtin_fetch_tarball(
        state: Rc<SandboxedState>,
        co: GenCo,
        args: Value,
    ) -> Result<Value, ErrorKind> {
        let args = try_cek_to_value!(extract_fetch_args(&co, args).await?);
        let resp = state
            .backend
            .fetch_tarball(args.url, args.name, args.sha256)
            .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;
        Ok(store_path_string_with_context(resp.store_path))
    }

    #[builtin("fetchGit")]
    async fn builtin_fetch_git(
        state: Rc<SandboxedState>,
        co: GenCo,
        args: Value,
    ) -> Result<Value, ErrorKind> {
        let (url, name, rev, r#ref, submodules, all_refs, shallow) = if let Ok(s) = args.to_str() {
            (
                s.to_str()?.to_owned(),
                None,
                String::new(),
                String::new(),
                false,
                false,
                true,
            )
        } else {
            let attrs = args.to_attrs()?;
            let url = try_cek_to_value!(select_string(&co, &attrs, "url").await?)
                .ok_or_else(|| ErrorKind::AttributeNotFound { name: "url".into() })?;
            let name = try_cek_to_value!(select_string(&co, &attrs, "name").await?);
            let rev = try_cek_to_value!(select_string(&co, &attrs, "rev").await?).unwrap_or_default();
            let r#ref = try_cek_to_value!(select_string(&co, &attrs, "ref").await?).unwrap_or_default();
            let submodules = attrs
                .select("submodules")
                .map(|v| v.as_bool())
                .transpose()?
                .unwrap_or(false);
            let all_refs = attrs
                .select("allRefs")
                .map(|v| v.as_bool())
                .transpose()?
                .unwrap_or(false);
            let shallow = attrs
                .select("shallow")
                .map(|v| v.as_bool())
                .transpose()?
                .unwrap_or(true);
            (url, name, rev, r#ref, submodules, all_refs, shallow)
        };

        let resp = state
            .backend
            .fetch_git(
                GitFetch {
                    url,
                    rev,
                    r#ref,
                    submodules,
                    all_refs,
                    shallow,
                    expected_nar_hash: None,
                },
                name,
            )
            .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;

        let mut out = BTreeMap::new();
        out.insert(
            "outPath".into(),
            store_path_string_with_context(resp.store_path),
        );
        for (k, v) in resp.metadata {
            out.insert(k.into(), Value::from(v));
        }
        Ok(Value::Attrs(out.into()))
    }
}

/// Store ingestion builtins routed exclusively via `EvalBridge` gRPC.
#[builtins(state = "Rc<SandboxedState>")]
mod sandboxed_import_builtins {
    use super::*;

    #[builtin("path")]
    async fn builtin_path(
        state: Rc<SandboxedState>,
        co: GenCo,
        args: Value,
    ) -> Result<Value, ErrorKind> {
        let args = args.to_attrs()?;
        let path = try_cek_to_value!(
            coerce_value_to_path(
                &co,
                generators::request_force(&co, args.select_required("path")?.clone()).await,
            )
            .await?
        );

        let name = match args.select("name") {
            Some(n) => Some(
                generators::request_force(&co, n.clone())
                    .await
                    .to_str()?
                    .as_bytes()
                    .to_vec(),
            ),
            None => None,
        };
        let recursive = args
            .select("recursive")
            .map(|r| r.as_bool())
            .transpose()?
            .unwrap_or(true);
        let expected_sha256 = args
            .select("sha256")
            .map(|h| {
                h.to_str().and_then(|s| match NixHash::from_str(s.to_str()?, Some(HashAlgo::Sha256)) {
                    Ok(NixHash::Sha256(d)) => Ok(d),
                    _ => Err(ErrorKind::InvalidHash(s.to_str_lossy().into_owned())),
                })
            })
            .transpose()?;

        let info = if let Some(filter) = args.select("filter") {
            let filter = filter.clone();
            let rt = tokio::runtime::Handle::current();
            rt.block_on(state.backend.ingest_filtered_path(
                &path,
                name.as_deref(),
                recursive,
                expected_sha256,
                async |entry_path, ftype| {
                    let keep = generators::request_force(
                        &co,
                        generators::request_call_with(
                            &co,
                            filter.clone(),
                            [
                                Value::String(entry_path.as_os_str().as_bytes().into()),
                                Value::String(ftype.to_string().into()),
                            ],
                        )
                        .await,
                    )
                    .await
                    .as_bool()
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                    Ok(keep)
                },
            ))
            .map_err(|e| ErrorKind::IO {
                path: Some(path.clone()),
                error: Rc::new(e),
            })?
        } else {
            state
                .backend
                .import_path(&path, name.as_deref(), recursive, expected_sha256)
                .map_err(|e| ErrorKind::IO {
                    path: Some(path.clone()),
                    error: Rc::new(e),
                })?
        };

        let out = info.store_path;
        Ok(NixString::new_context_from(NixContextElement::Plain(out.clone()).into(), out).into())
    }

    #[builtin("filterSource")]
    async fn builtin_filter_source(
        state: Rc<SandboxedState>,
        co: GenCo,
        #[lazy] filter: Value,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let path = try_cek_to_value!(
            coerce_value_to_path(&co, generators::request_force(&co, path).await).await?
        );

        let rt = tokio::runtime::Handle::current();
        let info = rt
            .block_on(state.backend.ingest_filtered_path(
                &path,
                None,
                true,
                None,
                async |entry_path, ftype| {
                    let keep = generators::request_force(
                        &co,
                        generators::request_call_with(
                            &co,
                            filter.clone(),
                            [
                                Value::String(entry_path.as_os_str().as_bytes().into()),
                                Value::String(ftype.to_string().into()),
                            ],
                        )
                        .await,
                    )
                    .await
                    .as_bool()
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                    Ok(keep)
                },
            ))
            .map_err(|e| ErrorKind::IO {
                path: Some(path.clone()),
                error: Rc::new(e),
            })?;

        let out = info.store_path;
        Ok(NixString::new_context_from(NixContextElement::Plain(out.clone()).into(), out).into())
    }

    #[builtin("storePath")]
    async fn builtin_store_path(
        state: Rc<SandboxedState>,
        co: GenCo,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let p = match &path {
            Value::String(s) => Path::new(s.as_bytes().to_os_str()?),
            Value::Path(p) => p.as_path(),
            _ => {
                return Err(ErrorKind::TypeError {
                    expected: "string or path",
                    actual: path.type_of(),
                });
            }
        };

        let (store_path, _rest) = StorePathRef::from_absolute_path_full(p)
            .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;

        if state.io.path_exists(p).map_err(|e| ErrorKind::IO {
            path: Some(p.to_path_buf()),
            error: Rc::new(e),
        })? {
            Ok(Value::String(NixString::new_context_from(
                [NixContextElement::Plain(store_path.to_absolute_path())].into(),
                p.as_os_str().as_bytes(),
            )))
        } else {
            Err(ErrorKind::IO {
                path: Some(p.to_path_buf()),
                error: Rc::new(std::io::ErrorKind::NotFound.into()),
            })
        }
    }

    #[builtin("toFile")]
    async fn builtin_to_file(
        state: Rc<SandboxedState>,
        co: GenCo,
        name: Value,
        content: Value,
    ) -> Result<Value, ErrorKind> {
        if name.is_catchable() {
            return Ok(name);
        }
        if content.is_catchable() {
            return Ok(content);
        }

        let name = name
            .to_str()
            .context("evaluating the `name` parameter of builtins.toFile")?;
        let content = content
            .to_contextful_str()
            .context("evaluating the `content` parameter of builtins.toFile")?;

        if content.iter_ctx_derivation().count() > 0
            || content.iter_ctx_single_outputs().count() > 0
        {
            return Err(ErrorKind::UnexpectedContext);
        }

        let references: Vec<String> = content.iter_ctx_plain().map(|s| s.to_owned()).collect();
        let info = state
            .backend
            .write_text_to_store(name.as_bytes(), content.as_bytes(), references)
            .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;

        let out = info.store_path;
        Ok(Value::from(NixString::new_context_from(
            NixContextElement::Plain(out.clone()).into(),
            out,
        )))
    }
}

/// Derivation construction purely in evaluator; registration & realization in `quenixd`.
#[builtins(state = "Rc<SandboxedState>")]
mod sandboxed_derivation_builtins {
    use super::*;

    async fn strong_importing_coerce(
        co: &GenCo,
        val: Value,
    ) -> Result<NixString, CatchableErrorKind> {
        generators::request_string_coerce(
            co,
            val,
            CoercionKind {
                strong: true,
                import_paths: true,
            },
        )
        .await
    }

    #[builtin("derivationStrict")]
    async fn builtin_derivation_strict(
        state: Rc<SandboxedState>,
        co: GenCo,
        input: Value,
    ) -> Result<Value, ErrorKind> {
        if input.is_catchable() {
            return Ok(input);
        }

        let input = input.to_attrs()?;
        let name = generators::request_force(&co, input.select_required("name")?.clone()).await;
        if name.is_catchable() {
            return Ok(name);
        }

        let name = name.to_str().context("determining derivation name")?;
        let drv_name = StorePathName::from_slice(&name)
            .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?
            .to_owned();

        let mut drv = DerivationBuilder::default();
        let mut input_context = NixContext::new();

        let ignore_nulls = match input.select(IGNORE_NULLS) {
            Some(b) => generators::request_force(&co, b.clone()).await.as_bool()?,
            None => false,
        };

        let mut structured_attrs: Option<BTreeMap<&str, serde_json::Value>> =
            match input.select(STRUCTURED_ATTRS_ENABLE_KEY) {
                Some(b) => generators::request_force(&co, b.clone())
                    .await
                    .as_bool()?
                    .then_some(Default::default()),
                None => None,
            };

        for (arg_name, arg_value) in input.iter_sorted() {
            let arg_name = arg_name.to_str()?;
            let value = generators::request_force(&co, arg_value.clone()).await;
            if ignore_nulls && matches!(value, Value::Null) {
                continue;
            }

            match arg_name {
                "args" => {
                    for arg in value.to_list()? {
                        let s = try_cek_to_value!(strong_importing_coerce(&co, arg).await);
                        input_context.mimic(&s);
                        drv.arguments.push(s.to_str()?.to_owned());
                    }
                }
                "outputs" => {
                    let outputs = value.to_list()?;
                    let mut names = Vec::with_capacity(outputs.len());
                    for output in outputs {
                        let out_str = generators::request_force(&co, output).await.to_str()?;
                        input_context.mimic(&out_str);
                        let out_name: OutputName = out_str
                            .to_str()?
                            .parse()
                            .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;
                        names.push(out_name);
                    }
                    let set: BTreeSet<_> = names.iter().cloned().collect();
                    drv.outputs = OutputsBuilder::InputAddressed(set);
                    match structured_attrs.as_mut() {
                        Some(sa) => {
                            sa.insert(arg_name, names.iter().map(ToString::to_string).collect());
                        }
                        None => {
                            drv.environment
                                .insert(arg_name.into(), names.join(" ").into());
                        }
                    }
                }
                "builder" | "system" => {
                    let s = try_cek_to_value!(strong_importing_coerce(&co, value).await);
                    input_context.mimic(&s);
                    if arg_name == "builder" {
                        s.to_str()?.clone_into(&mut drv.command);
                    } else {
                        s.to_str()?.clone_into(&mut drv.system);
                    }
                    match structured_attrs.as_mut() {
                        Some(sa) => {
                            sa.insert(arg_name, s.to_str()?.to_owned().into());
                        }
                        None => {
                            drv.environment
                                .insert(arg_name.into(), s.as_bytes().into());
                        }
                    }
                }
                STRUCTURED_ATTRS_ENABLE_KEY if structured_attrs.is_some() => continue,
                IGNORE_NULLS => continue,
                _ => match structured_attrs.as_mut() {
                    Some(sa) => {
                        let val = generators::request_force(&co, value).await;
                        if val.is_catchable() {
                            return Ok(val);
                        }
                        let (val_json, ctx) = val.into_contextful_json(&co).await?;
                        input_context.extend(ctx);
                        sa.insert(arg_name, val_json);
                    }
                    None => {
                        let s = try_cek_to_value!(strong_importing_coerce(&co, value).await);
                        input_context.mimic(&s);
                        drv.environment
                            .insert(arg_name.into(), s.as_bytes().into());
                    }
                },
            }
        }

        // Fixed-output derivation fields.
        let hash_str = try_cek_to_value!(select_string(&co, &input, "outputHash").await?)
            .filter(|s| !s.is_empty());
        let hash_algo = try_cek_to_value!(select_string(&co, &input, "outputHashAlgo").await?)
            .filter(|s| !s.is_empty());
        let hash_mode = try_cek_to_value!(select_string(&co, &input, "outputHashMode").await?)
            .filter(|s| !s.is_empty());

        if let Some(hash_str) = hash_str {
            let mode = hash_mode
                .map(|s| s.parse().map_err(|e| ErrorKind::SnixError(Arc::new(e))))
                .transpose()?
                .unwrap_or_default();
            let want_algo: Option<HashAlgo> = hash_algo
                .map(|s| s.parse())
                .transpose()
                .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;
            let hash = NixHash::from_str(&hash_str, want_algo)
                .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;
            drv.outputs = OutputsBuilder::Fixed(OutputHash { mode, hash });
        }

        for output_name in drv.outputs.names() {
            if drv.environment.remove(output_name.as_str()).is_some() {
                emit_warning_kind(&co, WarningKind::ShadowedOutput(output_name.to_string())).await;
            }
        }

        if let Some(sa) = structured_attrs {
            drv.environment.insert(
                STRUCTURED_ATTRS_JSON_KEY.to_string(),
                serde_json::to_string(&sa)?.into(),
            );
        }

        // Populate inputs using cached output names from prior RegisterDerivation responses.
        for element in input_context.iter() {
            match element {
                NixContextElement::Plain(source) => {
                    let sp = StorePathRef::from_absolute_path(source.as_bytes())
                        .expect("invalid store path")
                        .to_owned();
                    drv.input_sources.insert(sp);
                }
                NixContextElement::Single {
                    name,
                    derivation: derivation_str,
                } => {
                    let (derivation, _rest) = StorePath::from_absolute_path_full(derivation_str)
                        .expect("valid store path");
                    let name: OutputName = name.parse().expect("valid output name");
                    match drv.input_derivations.entry(derivation) {
                        btree_map::Entry::Vacant(e) => {
                            e.insert(BTreeSet::from([name]));
                        }
                        btree_map::Entry::Occupied(mut e) => {
                            e.get_mut().insert(name);
                        }
                    }
                }
                NixContextElement::Derivation(drv_path) => {
                    let (derivation, _rest) =
                        StorePath::from_absolute_path_full(drv_path).expect("valid store path");
                    let output_names = state
                        .backend
                        .get_drv_output_names(drv_path)
                        .ok_or_else(|| {
                            ErrorKind::SnixError(Arc::new(std::io::Error::other(format!(
                                "unknown derivation path in context: {drv_path}"
                            ))))
                        })?;
                    let parsed: BTreeSet<OutputName> = output_names
                        .into_iter()
                        .map(|n| n.parse().expect("valid output name"))
                        .collect();
                    match drv.input_derivations.entry(derivation.clone()) {
                        btree_map::Entry::Vacant(e) => {
                            e.insert(parsed);
                        }
                        btree_map::Entry::Occupied(mut e) => {
                            e.get_mut().extend(parsed);
                        }
                    }
                    drv.input_sources.insert(derivation);
                }
            }
        }

        // Build ATerm bytes purely in memory and register in `quenixd`.
        let built = drv
            .build(drv_name)
            .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;
        let aterm_bytes = built.to_aterm_bytes();

        let (drv_path, outputs) = state
            .backend
            .register_derivation(drv_name.as_ref(), aterm_bytes)
            .map_err(|e| ErrorKind::SnixError(Arc::new(e)))?;

        Ok(Value::Attrs(NixAttrs::from_iter(
            outputs
                .into_iter()
                .map(|(out_name, path)| {
                    (
                        out_name.clone(),
                        NixString::new_context_from(
                            NixContextElement::Single {
                                name: out_name,
                                derivation: drv_path.clone(),
                            }
                            .into(),
                            path,
                        ),
                    )
                })
                .chain(std::iter::once((
                    "drvPath".to_owned(),
                    NixString::new_context_from(
                        NixContextElement::Derivation(drv_path.clone()).into(),
                        drv_path,
                    ),
                ))),
        )))
    }
}
