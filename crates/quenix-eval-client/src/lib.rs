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
    let backend = GrpcGlueBackend::new(eval_io.clone());
    let io_box: Box<dyn EvalIO> = Box::new(eval_io);

    let eval = Evaluation::builder(io_box)
        .enable_import()
        .nix_path(nix_path)
        .add_builtins(quenix_builtins(backend))
        // Reuse snix-glue's exact `builtins.derivation` Nix wrapper around `derivationStrict`.
        .add_src_builtin(
            "derivation",
            include_str!("../../../../snix/snix/glue/src/builtins/derivation.nix"),
        )
        .build();

    eval.evaluate(code, location)
}
