//! Sandboxed Nix evaluator client talking to `quenixd` exclusively via gRPC.
//!
//! This crate intentionally omits `StdIO`, `reqwest`, `walkdir`, `snix-store`,
//! `snix-build`, and `snix-build-glue`. Every non-sandboxed operation — host
//! filesystem reads, path imports, filtered ingestion, env/clock lookup,
//! URL/tarball/git fetching, derivation registration, and build realization —
//! crosses `quenix.eval.v1.EvalBridge`.

pub mod builtins;
pub mod glue;
pub mod io;

pub use glue::{GrpcGlueBackend, SessionConfig};
pub use io::GrpcEvalIO;

use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use quenix_proto::eval::v1::{CloseSessionRequest, CreateSessionRequest, CreateSessionResponse};
use std::rc::Rc;
use std::sync::Arc;
use tonic::transport::Channel;

/// Connects to `quenixd`, opens an isolated evaluation session, and constructs
/// a fully sandboxed `snix_eval::Evaluation` wired exclusively to gRPC.
pub async fn create_session(
    mut client: EvalBridgeClient<Channel>,
    request: CreateSessionRequest,
) -> Result<(EvalBridgeClient<Channel>, CreateSessionResponse), tonic::Status> {
    let resp = client.create_session(request).await?.into_inner();
    Ok((client, resp))
}

/// Cleanly closes an evaluation session on `quenixd`.
pub async fn close_session(
    mut client: EvalBridgeClient<Channel>,
    session_id: String,
) -> Result<(), tonic::Status> {
    client
        .close_session(CloseSessionRequest { session_id })
        .await?;
    Ok(())
}

/// Builds a pure/sandboxed `snix_eval::EvaluationBuilder` whose `EvalIO` and
/// every Nix language builtin operate strictly over `EvalBridge` gRPC.
pub fn build_sandboxed_eval(
    io: Rc<GrpcEvalIO>,
    backend: Rc<GrpcGlueBackend>,
) -> snix_eval::EvaluationBuilder<'static, 'static, 'static, Rc<dyn snix_eval::EvalIO>> {
    let nix_path = backend.session_config().nix_path.clone();
    let eval_io: Rc<dyn snix_eval::EvalIO> = Rc::clone(&io) as Rc<dyn snix_eval::EvalIO>;

    let mut builder = snix_eval::Evaluation::builder(eval_io)
        .enable_import()
        .nix_path(if nix_path.is_empty() {
            None
        } else {
            Some(nix_path)
        });

    builder = builtins::add_sandboxed_builtins(builder, Rc::clone(&io), backend);
    builder
}

/// Convenience helper for wrapping a shared Tokio handle.
pub type SharedRuntime = Arc<tokio::runtime::Handle>;
