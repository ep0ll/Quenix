//! Purely sandboxed Nix expression language client backed by `quenixd` gRPC.
//!
//! Compile-time guarantees:
//! - Depends on `snix-eval` with `default-features = false` (no `StdIO` / `impure`).
//! - Zero `reqwest`, `walkdir`, `snix-store`, `snix-build`, or `snix-build-glue` deps.
//! - All filesystem, environment, wall-clock, fetch, store, and realization calls
//!   traverse `EvalBridge` gRPC via [`GrpcEvalIO`] and [`GrpcGlueBackend`].

pub mod builtins;
pub mod glue;
pub mod io;

use std::cell::RefCell;
use std::io::Read;
use std::path::PathBuf;
use std::rc::Rc;

use bstr::ByteSlice;
use genawaiter::rc::Gen;
use rustc_hash::FxHashMap;
use smol_str::SmolStr;
use snix_eval::builtins::coerce_value_to_path;
use snix_eval::generators;
pub use snix_eval::{Builtin, ErrorKind, EvalIO, Evaluation, EvaluationResult, FileType, Value};

pub use builtins::quenix_builtins;
pub use glue::{FetchSpec, GlueBackend, GrpcGlueBackend};
pub use io::{GrpcEvalIO, SessionContext};

/// Evaluate a Nix expression inside a purely sandboxed VM backed by `quenixd`.
pub fn evaluate_nix(
    eval_io: GrpcEvalIO,
    code: impl AsRef<str>,
    location: Option<PathBuf>,
) -> EvaluationResult {
    evaluate_nix_with_source(eval_io, code, location).0
}

/// Evaluate a Nix expression and also return the `SourceCode` map for pretty-formatting
/// warnings via [`snix_eval::EvalWarning::fancy_format_str`].
pub fn evaluate_nix_with_source(
    eval_io: GrpcEvalIO,
    code: impl AsRef<str>,
    location: Option<PathBuf>,
) -> (EvaluationResult, snix_eval::SourceCode) {
    let nix_path = match eval_io.nix_path() {
        Some(p) if !p.is_empty() => Some(format!("{p}:nix=/__corepkgs__")),
        _ => Some("nix=/__corepkgs__".to_string()),
    };
    // Pre-normalize `location` to an absolute directory via gRPC session state so
    // `snix-eval`'s `Compiler::new` never hits `std::env::current_dir()` (line 198).
    let resolved_location = resolve_eval_location(&eval_io, location);
    let backend = GrpcGlueBackend::new(eval_io.clone());
    let io_box: Box<dyn EvalIO> = Box::new(eval_io.clone());

    let source = snix_eval::SourceCode::default();
    let quenix = quenix_builtins(backend);

    // Pre-evaluate `derivation.nix` with an explicit absolute `location` so we avoid
    // `snix-eval`'s `compile_src_builtin` helper, which passes `location: None` and
    // triggers `std::env::current_dir()` (EPERM under strict macOS Seatbelt).
    let mut drv_builtins = snix_eval::builtins::pure_builtins();
    drv_builtins.extend(snix_eval::builtins::placeholders());
    drv_builtins.extend(quenix.iter().cloned());
    if let Some(store_dir) = io_box.store_dir() {
        drv_builtins.push(("storeDir", store_dir.into()));
    }
    let drv_globals = snix_eval::prepare_globals(drv_builtins, vec![], source.clone(), false);
    let drv_res = Evaluation::builder(Box::new(snix_eval::DummyIO) as Box<dyn EvalIO>)
        .with_source_map(source.clone())
        .with_globals(drv_globals)
        .build()
        .evaluate(
            include_str!("../../../deps/snix/snix/glue/src/builtins/derivation.nix"),
            Some(resolved_location.clone()),
        );
    let derivation_val = drv_res
        .value
        .expect("bundled derivation.nix must evaluate to a closure");

    let globals_cell: Rc<RefCell<Option<Rc<snix_eval::GlobalsMap>>>> = Rc::new(RefCell::new(None));
    let scoped_import_val = make_scoped_import(
        eval_io.clone(),
        source.clone(),
        nix_path.clone(),
        Rc::clone(&globals_cell),
    );

    let eval = Evaluation::builder(io_box)
        .with_source_map(source.clone())
        .enable_import()
        .nix_path(nix_path)
        .add_builtins(quenix)
        .add_builtins([
            ("derivation", derivation_val),
            ("scopedImport", scoped_import_val),
        ])
        .build();
    *globals_cell.borrow_mut() = Some(eval.globals());

    (eval.evaluate(code, Some(resolved_location)), source)
}

fn make_scoped_import(
    eval_io: GrpcEvalIO,
    source: snix_eval::SourceCode,
    nix_path: Option<String>,
    globals_cell: Rc<RefCell<Option<Rc<snix_eval::GlobalsMap>>>>,
) -> Value {
    Value::Builtin(Builtin::new("scopedImport", None, 2, move |mut args| {
        let eval_io = eval_io.clone();
        let source = source.clone();
        let nix_path = nix_path.clone();
        let globals_cell = Rc::clone(&globals_cell);
        Gen::new(move |co| {
            generators::pin_generator(async move {
                let raw_path = generators::request_force(&co, args.pop().unwrap()).await;
                let raw_attrs = generators::request_force(&co, args.pop().unwrap()).await;
                let attrs = raw_attrs.to_attrs()?;
                let mut path = match coerce_value_to_path(&co, raw_path).await? {
                    Ok(p) => p,
                    Err(c) => return Err(ErrorKind::CatchableError(c)),
                };
                if matches!(eval_io.file_type(&path), Ok(FileType::Directory)) {
                    path.push("default.nix");
                }
                let mut file_src = String::new();
                eval_io
                    .open(&path)
                    .map_err(|e| ErrorKind::IO {
                        path: Some(path.clone()),
                        error: Rc::new(e),
                    })?
                    .read_to_string(&mut file_src)
                    .map_err(|e| ErrorKind::IO {
                        path: Some(path.clone()),
                        error: Rc::new(e),
                    })?;

                let mut env_map: FxHashMap<SmolStr, Value> = FxHashMap::default();
                for (k, v) in attrs.iter() {
                    env_map.insert(SmolStr::from(k.to_str()?), v.clone());
                }

                let globals = globals_cell
                    .borrow()
                    .clone()
                    .expect("globals initialized before evaluation");
                let res = Evaluation::builder(Box::new(eval_io) as Box<dyn EvalIO>)
                    .with_source_map(source)
                    .with_globals(globals)
                    .nix_path(nix_path)
                    .env(Some(&env_map))
                    .build()
                    .evaluate(file_src, Some(path));

                if let Some(val) = res.value {
                    Ok(val)
                } else if let Some(err) = res.errors.into_iter().next() {
                    Err(err.kind)
                } else {
                    Err(ErrorKind::Abort(
                        "scopedImport failed without producing a value".to_string(),
                    ))
                }
            })
        })
    }))
}

fn resolve_eval_location(eval_io: &GrpcEvalIO, location: Option<PathBuf>) -> PathBuf {
    let cwd = eval_io.session_current_dir();
    let abs = match location {
        Some(dir) if dir.is_absolute() => dir,
        Some(rel) => cwd.join(rel),
        None => cwd.to_path_buf(),
    };
    let mut resolved = eval_io.canonicalize(&abs).unwrap_or(abs);
    if matches!(eval_io.file_type(&resolved), Ok(snix_eval::FileType::Regular)) {
        resolved.pop();
    }
    resolved
}
