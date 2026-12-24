mod sandbox;

use std::io::Read;
use std::path::PathBuf;

use clap::Parser;
use hyper_util::rt::TokioIo;
use quenix_eval_client::{EvalIO, GrpcEvalIO, SessionContext, evaluate_nix_with_source};
use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use quenix_proto::eval::v1::{CloseSessionRequest, CreateSessionRequest, PingRequest};
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

async fn connect_daemon(addr: &str) -> Result<Channel, Box<dyn std::error::Error>> {
    let unix_path = addr
        .strip_prefix("unix://")
        .or_else(|| addr.starts_with('/').then_some(addr));
    if let Some(sock_path) = unix_path {
        let sock = PathBuf::from(sock_path);
        let dummy_uri = Uri::builder()
            .scheme("http")
            .authority("localhost")
            .path_and_query("/")
            .build()?;
        let channel = Endpoint::from(dummy_uri)
            .connect_with_connector(service_fn(move |_: Uri| {
                let path = sock.clone();
                async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(path).await?)) }
            }))
            .await?;
        Ok(channel)
    } else {
        Ok(Endpoint::from_shared(addr.to_string())?.connect().await?)
    }
}

#[derive(Parser, Debug)]
#[command(name = "quenix-eval", about = "Sandboxed Nix expression evaluator over gRPC")]
struct Cli {
    /// gRPC endpoint of `quenixd` (`http://...`, `unix:///path.sock`, or `/path.sock`).
    #[arg(long, env = "QUENIX_DAEMON_ADDR")]
    daemon_addr: String,

    /// Nix expression string to evaluate.
    #[arg(long, short = 'e', conflicts_with = "file")]
    expr: Option<String>,

    /// Path to a Nix file (read through `quenixd` via gRPC, never directly from disk).
    #[arg(long, short = 'f')]
    file: Option<PathBuf>,

    /// Enable pure evaluation mode (block env, pin time, enforce policies).
    #[arg(long)]
    pure: bool,

    /// Allowed host path prefixes for this session.
    #[arg(long = "allowed-root")]
    allowed_roots: Vec<String>,

    /// Enable strict OS sandbox posture hook.
    #[arg(long)]
    strict_sandbox: bool,

    /// Print evaluation warnings (formatted with source spans).
    #[arg(long)]
    show_warnings: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    sandbox::enforce_sandbox(cli.strict_sandbox, &cli.daemon_addr)?;

    let channel = connect_daemon(&cli.daemon_addr).await?;
    let mut client = EvalBridgeClient::new(channel);

    // Negotiate server capabilities upfront via Ping.
    let pong = client.ping(PingRequest {}).await?.into_inner();
    if let Some(info) = pong.server_info {
        tracing::info!(
            version = %info.version,
            store_dir = %info.store_dir,
            caps = info.capabilities.len(),
            "connected to quenixd"
        );
    }

    let session_resp = client
        .create_session(CreateSessionRequest {
            pure: cli.pure,
            allowed_roots: cli.allowed_roots,
            hashed_mirrors: Vec::new(),
            source_policies: Vec::new(),
            pinned_time: None,
            store_dir: String::new(),
        })
        .await?
        .into_inner();

    let session_id = session_resp.session_id.clone();
    let session_ctx = SessionContext::from_response(session_resp);
    let eval_io = GrpcEvalIO::new(client.clone(), tokio::runtime::Handle::current(), session_ctx);

    let (code, location) = match (cli.expr, cli.file) {
        (Some(expr), None) => (expr, None),
        (None, Some(path)) => {
            // Even the entry file is read through `quenixd` (EvalBridge.OpenFile).
            let mut reader = eval_io.open(&path)?;
            let mut buf = String::new();
            reader.read_to_string(&mut buf)?;
            (buf, Some(path))
        }
        (None, None) => {
            return Err("provide either --expr <NIX> or --file <PATH>".into());
        }
        (Some(_), Some(_)) => unreachable!("clap conflicts_with handles this"),
    };

    let io_for_eval = eval_io.clone();
    let show_warnings = cli.show_warnings;
    // `snix_eval::EvaluationResult` is `!Send` (uses `Rc`), so format the output
    // inside the blocking thread and return plain `Send` strings.
    let (rendered_value, errors, warnings) = tokio::task::spawn_blocking(move || {
        let (eval_result, source_map) = evaluate_nix_with_source(io_for_eval, code, location);
        let warnings: Vec<String> = if show_warnings {
            eval_result
                .warnings
                .iter()
                .map(|w| w.fancy_format_str(&source_map))
                .collect()
        } else {
            Vec::new()
        };
        let errors: Vec<String> = eval_result
            .errors
            .iter()
            .map(|e| e.fancy_format_str())
            .collect();
        let value = eval_result.value.map(|v| v.to_string());
        (value, errors, warnings)
    })
    .await?;

    for warning in &warnings {
        eprint!("{warning}");
    }

    if !errors.is_empty() {
        for err in &errors {
            eprintln!("error: {err}");
        }
        let _ = client.close_session(CloseSessionRequest { session_id }).await;
        std::process::exit(1);
    }

    if let Some(value) = rendered_value {
        println!("{value}");
    }

    let _ = client.close_session(CloseSessionRequest { session_id }).await;
    Ok(())
}
