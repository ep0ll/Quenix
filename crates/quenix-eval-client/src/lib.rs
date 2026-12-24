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
    let nix_path = eval_io.nix_path().map(ToOwned::to_owned);
    // Pre-normalize `location` to an absolute directory via gRPC session state so
    // `snix-eval`'s `Compiler::new` never hits `std::env::current_dir()` (line 198).
    let resolved_location = resolve_eval_location(&eval_io, location);
    let backend = GrpcGlueBackend::new(eval_io.clone());
    let io_box: Box<dyn EvalIO> = Box::new(eval_io);

    let eval = Evaluation::builder(io_box)
        .enable_import()
        .nix_path(nix_path)
        .add_builtins(quenix_builtins(backend))
        // Reuse snix-glue's exact `builtins.derivation` Nix wrapper around `derivationStrict`.
        .add_src_builtin(
            "derivation",
            include_str!("../../../deps/snix/snix/glue/src/builtins/derivation.nix"),
        )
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
