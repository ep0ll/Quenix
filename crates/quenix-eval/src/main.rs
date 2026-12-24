mod sandbox;

use std::error::Error;
use std::rc::Rc;

use clap::Parser;
use quenix_eval_client::{
    GrpcEvalIO, GrpcGlueBackend, SessionConfig, build_sandboxed_eval, close_session,
    create_session,
};
use quenix_proto::eval::v1::CreateSessionRequest;
use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use snix_eval::EvalMode;
use tonic::transport::Endpoint;

/// Sandboxed Nix expression evaluator communicating with `quenixd` over gRPC.
#[derive(Parser)]
struct Cli {
    /// gRPC endpoint of `quenixd` (passed via --daemon-addr or QUENIX_DAEMON_ADDR).
    #[arg(long, env = "QUENIX_DAEMON_ADDR")]
    daemon_addr: String,

    /// Nix expression to evaluate.
    #[arg(long, short = 'E')]
    expr: String,

    /// Run in pure mode (daemon blocks env, pins time, enforces source policy).
    #[arg(long, default_value_t = true)]
    pure: bool,

    /// Host path prefixes the daemon is permitted to read/import for this session.
    #[arg(long = "allow-root")]
    allowed_roots: Vec<String>,

    /// Strictly deep-force the evaluated value.
    #[arg(long, default_value_t = true)]
    strict: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();

    sandbox::apply_process_sandbox(&cli.daemon_addr);

    let channel = Endpoint::from_shared(cli.daemon_addr.clone())?
        .connect()
        .await?;
    let client = EvalBridgeClient::new(channel);

    let (client, session_resp) = create_session(
        client,
        CreateSessionRequest {
            pure: cli.pure,
            allowed_roots: cli.allowed_roots,
            hashed_mirrors: Vec::new(),
            source_policies: Vec::new(),
            pinned_time: None,
            store_dir: String::new(),
        },
    )
    .await?;

    let session = SessionConfig::from(session_resp);
    let session_id = session.session_id.clone();
    let handle = tokio::runtime::Handle::current();

    let io = Rc::new(GrpcEvalIO::new(client.clone(), session.clone(), handle.clone()));
    let backend = Rc::new(GrpcGlueBackend::new(client.clone(), session, handle));

    let eval = build_sandboxed_eval(io, backend)
        .mode(if cli.strict {
            EvalMode::Strict
        } else {
            EvalMode::Lazy
        })
        .build();

    let result = eval.evaluate(&cli.expr, None);

    // Always close the session cleanly on the daemon.
    let _ = close_session(client, session_id).await;

    for warning in &result.warnings {
        eprintln!("warning: {warning:?}");
    }

    if !result.errors.is_empty() {
        for err in &result.errors {
            eprintln!("error: {err}");
        }
        std::process::exit(1);
    }

    if let Some(value) = result.value {
        println!("{value}");
    }

    Ok(())
}
