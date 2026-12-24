mod policy;
mod service;
mod session;

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;

use clap::Parser;
use quenix_proto::control::v1::control_server::ControlServer;
use quenix_proto::eval::v1::eval_bridge_server::EvalBridgeServer;
use snix_build::buildservice::DummyBuildService;
use snix_build_glue::scheduler::BuildScheduler;
use snix_store::utils::{ServiceUrlsMemory, construct_services};
use tonic::transport::Server;

use crate::service::QuenixDaemonService;
use crate::session::SessionManager;

/// Quenix daemon (`quenixd`): executes all non-sandboxed Nix operations
/// (filesystem access, fetching, store ingestion, and derivation realization)
/// over gRPC (`EvalBridge` + `Control`).
#[derive(Parser)]
struct Cli {
    /// TCP socket address for gRPC (`EvalBridge` + `Control`).
    #[arg(long, env = "QUENIXD_LISTEN_ADDR", default_value = "127.0.0.1:8001")]
    listen_addr: SocketAddr,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();

    let (
        _blob_store,
        _chunk_store,
        blob_engine,
        directory_service,
        path_info_service,
        nar_calculation_service,
    ) = construct_services(ServiceUrlsMemory::parse_from(std::iter::empty::<&str>())).await?;

    let max_jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let scheduler = Arc::new(BuildScheduler::new(
        blob_engine,
        directory_service,
        path_info_service,
        nar_calculation_service,
        Arc::<DummyBuildService>::default(),
        Vec::new(),
        max_jobs,
        max_jobs,
    ));

    let svc = Arc::new(QuenixDaemonService {
        sessions: Arc::new(SessionManager::default()),
        scheduler,
        version: env!("CARGO_PKG_VERSION").to_string(),
        store_dir: "/nix/store".to_string(),
    });

    tracing::info!(addr = %cli.listen_addr, "starting quenixd gRPC server");

    Server::builder()
        .add_service(EvalBridgeServer::from_arc(Arc::clone(&svc)))
        .add_service(ControlServer::from_arc(svc))
        .serve(cli.listen_addr)
        .await?;

    Ok(())
}
