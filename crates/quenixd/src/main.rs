mod errors;
mod local_builder;
mod policy;
mod service;
mod session;
mod store_helpers;
mod substituter;
#[cfg(test)]
mod e2e_tests;

use std::net::SocketAddr;

use clap::Parser;
use quenix_proto::control::v1::control_server::ControlServer;
use quenix_proto::eval::v1::eval_bridge_server::EvalBridgeServer;
use service::QuenixService;
use session::DaemonServices;
use snix_build::buildservice;
use snix_castore::utils as castore_utils;
use snix_store::utils as store_utils;
use tonic::transport::Server;
use url::Url;

#[derive(Parser, Debug)]
#[command(name = "quenixd", about = "Privileged Quenix daemon serving EvalBridge & Control over gRPC")]
struct Cli {
    /// TCP socket address to bind.
    #[arg(long, env = "QUENIXD_LISTEN", default_value = "127.0.0.1:8001")]
    listen: SocketAddr,

    /// Optional Unix domain socket path to bind instead of TCP.
    #[arg(long, env = "QUENIXD_LISTEN_UNIX")]
    listen_unix: Option<std::path::PathBuf>,

    /// Nix store directory path.
    #[arg(long, env = "QUENIXD_STORE_DIR", default_value = "/nix/store")]
    store_dir: String,

    /// snix-castore BlobStore address (e.g. `memory:`, `objectstore+file:/path`).
    #[arg(long, env = "QUENIXD_BLOB_STORE_ADDR", default_value = "memory:")]
    blob_store_addr: Url,

    /// snix-castore ChunkStore address (e.g. `memory:`, `objectstore+file:/path`).
    #[arg(long, env = "QUENIXD_CHUNK_STORE_ADDR", default_value = "memory:")]
    chunk_store_addr: Url,

    /// snix-castore DirectoryService address (e.g. `redb+memory:`, `redb:/path`).
    #[arg(long, env = "QUENIXD_DIRECTORY_SERVICE_ADDR", default_value = "redb+memory:")]
    directory_service_addr: Url,

    /// snix-store PathInfoService address (e.g. `redb+memory:`, `redb:/path`).
    #[arg(long, env = "QUENIXD_PATH_INFO_SERVICE_ADDR", default_value = "redb+memory:")]
    path_info_service_addr: Url,

    /// snix-build BuildService address (e.g. `local:/tmp/quenix-builds`, `dummy:`, `oci:/path`, `bwrap:/path`, `grpc+http://...`).
    #[arg(long, env = "QUENIXD_BUILD_SERVICE_ADDR", default_value = "dummy:")]
    build_service_addr: String,

    /// Maximum concurrent derivation builds.
    #[arg(long, env = "QUENIXD_MAX_CONCURRENT_JOBS", default_value_t = 4)]
    max_concurrent_jobs: usize,

    /// Maximum concurrent source fetches.
    #[arg(long, env = "QUENIXD_MAX_CONCURRENT_FETCHES", default_value_t = 4)]
    max_concurrent_fetches: usize,

    /// HTTP binary cache substituter URL(s) (repeatable, e.g. `https://cache.nixos.org`).
    #[arg(long = "substituter", env = "QUENIXD_SUBSTITUTERS", value_delimiter = ',')]
    substituters: Vec<String>,

    /// Optional local directory to materialize realized store paths into for shells/profiles.
    #[arg(long, env = "QUENIXD_MATERIALIZE_DIR")]
    materialize_dir: Option<std::path::PathBuf>,

    /// Optional HTTP listen address to serve this daemon's store as a Nix binary cache via `nar-bridge`.
    #[arg(long, env = "QUENIXD_NAR_BRIDGE_LISTEN")]
    nar_bridge_listen: Option<SocketAddr>,

    /// Priority advertised in `/nix-cache-info` when `--nar-bridge-listen` is enabled.
    #[arg(long, env = "QUENIXD_NAR_BRIDGE_PRIORITY", default_value_t = 40)]
    nar_bridge_priority: u64,

    /// Optional HTTP listen address to serve castore objects via `snix-castore-http`.
    #[arg(long, env = "QUENIXD_CASTORE_HTTP_LISTEN")]
    castore_http_listen: Option<SocketAddr>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut env_filter = tracing_subscriber::EnvFilter::from_default_env();
    // Silence upstream `nix_compat::derivation::builder` shadow warnings unless explicitly enabled.
    let raw_rust_log = std::env::var("RUST_LOG").unwrap_or_default();
    if !raw_rust_log.contains("nix_compat::derivation::builder") {
        env_filter = env_filter.add_directive("nix_compat::derivation::builder=error".parse()?);
    }
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .init();

    let cli = Cli::parse();

    let store_urls = store_utils::ServiceUrls {
        castore_service_addrs: castore_utils::ServiceUrls {
            blob_store_addr: cli.blob_store_addr,
            chunk_store_addr: cli.chunk_store_addr,
            directory_service_addr: cli.directory_service_addr,
        },
        path_info_service_addr: cli.path_info_service_addr,
    };

    let (_blob_store, _chunk_store, blob_engine, directory_service, path_info_service, nar_calculation_service) =
        store_utils::construct_services(store_urls)
            .await
            .map_err(|e| format!("failed to construct store services: {e}"))?;

    let build_service: std::sync::Arc<dyn buildservice::BuildService> =
        if let Some(rest) = cli.build_service_addr.strip_prefix("local:") {
            let build_root = if rest.is_empty() {
                std::env::temp_dir().join("quenix-builds")
            } else {
                std::path::PathBuf::from(rest)
            };
            let store_dir = cli
                .materialize_dir
                .clone()
                .unwrap_or_else(|| std::path::PathBuf::from(&cli.store_dir));
            tracing::info!(
                build_root = %build_root.display(),
                store_dir = %store_dir.display(),
                "using LocalBuildService"
            );
            std::sync::Arc::new(local_builder::LocalBuildService::new(
                build_root,
                store_dir,
                blob_engine.clone(),
                directory_service.clone(),
                cli.max_concurrent_jobs,
            ))
        } else {
            buildservice::from_addr(
                &cli.build_service_addr,
                blob_engine.clone(),
                directory_service.clone(),
            )
            .await
            .map_err(|e| {
                format!(
                    "failed to construct build service '{}': {e}",
                    cli.build_service_addr
                )
            })?
        };

    let services = DaemonServices {
        blob_engine,
        directory_service,
        path_info_service,
        nar_calculation_service,
        build_service,
        max_concurrent_jobs: cli.max_concurrent_jobs.max(1),
        max_concurrent_fetches: cli.max_concurrent_fetches.max(1),
        substituters: cli.substituters,
        materialize_dir: cli.materialize_dir,
    };

    if let Some(nb_addr) = cli.nar_bridge_listen {
        let nb_state = nar_bridge::AppState::new(
            services.blob_engine.clone(),
            services.directory_service.clone(),
            services.path_info_service.clone(),
            std::num::NonZeroUsize::new(1000).expect("nonzero capacity"),
        );
        let nb_router = nar_bridge::gen_router(cli.nar_bridge_priority).with_state(nb_state);
        let nb_listener = tokio::net::TcpListener::bind(nb_addr).await?;
        tracing::info!(addr = %nb_addr, "starting nar-bridge HTTP binary cache server");
        tokio::spawn(async move {
            if let Err(e) = axum::serve(nb_listener, nb_router).await {
                tracing::error!(error = %e, "nar-bridge server exited with error");
            }
        });
    }

    if let Some(http_addr) = cli.castore_http_listen {
        let empty_dir = snix_castore::Directory::default();
        let digest = empty_dir.digest();
        let size = empty_dir.size();
        services.directory_service.put(empty_dir).await?;
        let root_node = snix_castore::Node::Directory { digest, size };
        let app_state = std::sync::Arc::new(snix_castore_http::app_state::AppConfig {
            blob_engine: services.blob_engine.clone(),
            directory_service: services.directory_service.clone(),
            root_node,
            index_names: vec!["index.html".to_string()],
            auto_index: true,
        });
        let http_router = snix_castore_http::router::gen_router(app_state);
        let http_listener = tokio::net::TcpListener::bind(http_addr).await?;
        tracing::info!(addr = %http_addr, "starting snix-castore-http server");
        tokio::spawn(async move {
            if let Err(e) = axum::serve(http_listener, http_router).await {
                tracing::error!(error = %e, "snix-castore-http server exited with error");
            }
        });
    }

    let svc = QuenixService::new(cli.store_dir, cli.build_service_addr, services);

    if let Some(sock_path) = cli.listen_unix {
        if sock_path.exists() {
            let _ = std::fs::remove_file(&sock_path);
        }
        if let Some(parent) = sock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let uds = tokio::net::UnixListener::bind(&sock_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o666));
        }
        let uds_stream = tokio_stream::wrappers::UnixListenerStream::new(uds);
        tracing::info!(socket = %sock_path.display(), "starting quenixd gRPC server on Unix socket");
        Server::builder()
            .add_service(EvalBridgeServer::new(svc.clone()))
            .add_service(ControlServer::new(svc))
            .serve_with_incoming(uds_stream)
            .await?;
    } else {
        tracing::info!(addr = %cli.listen, "starting quenixd gRPC server");
        Server::builder()
            .add_service(EvalBridgeServer::new(svc.clone()))
            .add_service(ControlServer::new(svc))
            .serve(cli.listen)
            .await?;
    }

    Ok(())
}
