mod errors;
mod policy;
mod service;
mod session;

use std::net::SocketAddr;

use clap::Parser;
use quenix_proto::control::v1::control_server::ControlServer;
use quenix_proto::eval::v1::eval_bridge_server::EvalBridgeServer;
use service::QuenixService;
use tonic::transport::Server;

#[derive(Parser, Debug)]
#[command(name = "quenixd", about = "Privileged Quenix daemon serving EvalBridge & Control over gRPC")]
struct Cli {
    /// TCP socket address to bind.
    #[arg(long, env = "QUENIXD_LISTEN", default_value = "127.0.0.1:8001")]
    listen: SocketAddr,

    /// Nix store directory path.
    #[arg(long, env = "QUENIXD_STORE_DIR", default_value = "/nix/store")]
    store_dir: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    let svc = QuenixService::new(cli.store_dir);

    tracing::info!(addr = %cli.listen, "starting quenixd gRPC server");

    Server::builder()
        .add_service(EvalBridgeServer::new(svc.clone()))
        .add_service(ControlServer::new(svc))
        .serve(cli.listen)
        .await?;

    Ok(())
}
