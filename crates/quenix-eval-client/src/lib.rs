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

use std::path::PathBuf;

pub use builtins::quenix_builtins;
pub use glue::{FetchSpec, GlueBackend, GrpcGlueBackend};
pub use io::{GrpcEvalIO, SessionContext};
pub use snix_eval::{EvalIO, Evaluation, EvaluationResult, Value};

/// Evaluate a Nix expression inside a purely sandboxed VM backed by `quenixd`.
pub fn evaluate_nix(
    eval_io: GrpcEvalIO,
    code: impl AsRef<str>,
    location: Option<PathBuf>,
) -> EvaluationResult {
    let nix_path = match eval_io.nix_path() {
        Some(p) if !p.is_empty() => Some(format!("{p}:nix=/__corepkgs__")),
        _ => Some("nix=/__corepkgs__".to_string()),
    };
    // Pre-normalize `location` to an absolute directory via gRPC session state so
    // `snix-eval`'s `Compiler::new` never hits `std::env::current_dir()` (line 198).
    let resolved_location = resolve_eval_location(&eval_io, location);
    let backend = GrpcGlueBackend::new(eval_io.clone());
    let io_box: Box<dyn EvalIO> = Box::new(eval_io);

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

    let eval = Evaluation::builder(io_box)
        .with_source_map(source)
        .enable_import()
        .nix_path(nix_path)
        .add_builtins(quenix)
        .add_builtins([("derivation", derivation_val)])
        .build();

    eval.evaluate(code, Some(resolved_location))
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
