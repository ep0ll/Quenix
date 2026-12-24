mod sandbox;

use std::io::Read;
use std::path::PathBuf;

use clap::Parser;
use quenix_eval_client::{EvalIO, GrpcEvalIO, SessionContext, evaluate_nix};
use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use quenix_proto::eval::v1::{CloseSessionRequest, CreateSessionRequest, PingRequest};

#[derive(Parser, Debug)]
#[command(name = "quenix-eval", about = "Sandboxed Nix expression evaluator over gRPC")]
struct Cli {
    /// gRPC endpoint of `quenixd` (e.g. via QUENIX_DAEMON_ADDR).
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
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    sandbox::enforce_sandbox(cli.strict_sandbox, &cli.daemon_addr)?;

    let mut client = EvalBridgeClient::connect(cli.daemon_addr.clone()).await?;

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
    // `snix_eval::EvaluationResult` is `!Send` (uses `Rc`), so format the output
    // inside the blocking thread and return plain `Send` strings.
    let (rendered_value, errors, warnings) = tokio::task::spawn_blocking(move || {
        let eval_result = evaluate_nix(io_for_eval, code, location);
        let warnings: Vec<String> = eval_result
            .warnings
            .iter()
            .map(|w| format!("{w:?}"))
            .collect();
        let errors: Vec<String> = eval_result
            .errors
            .iter()
            .map(|e| e.to_string())
            .collect();
        let value = eval_result.value.map(|v| v.to_string());
        (value, errors, warnings)
    })
    .await?;

    for warning in &warnings {
        eprintln!("warning: {warning}");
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
