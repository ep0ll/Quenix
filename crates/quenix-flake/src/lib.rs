//! Full-featured, strictly sandboxed Nix Flakes implementation for Quenix.
//!
//! Compile-time guarantees:
//! - Depends only on `nix-compat` (with `flakeref`), `quenix-eval-client`, `serde`,
//!   `serde_json`, `thiserror`, and `url`.
//! - Zero direct host filesystem or network calls; all reads go through
//!   [`quenix_eval_client::GrpcEvalIO`] and all fetching goes through `quenixd` via gRPC.

pub mod eval;
pub mod lock;
pub mod ref_parser;
pub mod schema;

use thiserror::Error;

pub use eval::{
    FlakeSource, build_flake_eval_expr, local_metadata_json, read_local_flake, resolve_local_path,
};
pub use lock::{InputRef, LockFile, LockNode, LockedSpec, OriginalSpec, locked_spec_to_nix_expr};
pub use ref_parser::{
    Installable, ParsedFlakeKind, ParsedFlakeRef, looks_like_installable, nix_quote,
    parse_attr_path,
};
pub use schema::{OutputKind, attr_has_expr, attr_path_expr, build_output_selector_expr};

#[derive(Debug, Error)]
pub enum FlakeError {
    #[error("invalid flake reference: {0}")]
    InvalidRef(String),
    #[error("unsupported flake reference: {0}")]
    UnsupportedRef(String),
    #[error("flake.lock error: {0}")]
    LockParse(String),
    #[error("flake I/O error: {0}")]
    Io(String),
}
