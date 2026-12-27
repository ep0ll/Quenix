use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use console::style;
use hyper_util::rt::TokioIo;
use indicatif::{ProgressBar, ProgressStyle};
use quenix_eval_client::{GrpcEvalIO, SessionContext};
use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use quenix_proto::eval::v1::{CloseSessionRequest, CreateSessionRequest, PingRequest};
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;
use tracing_subscriber::EnvFilter;
use tyvix::{
    EvalOptions, ProgressCallback, TYVIX_DTS, TYVIX_TSCONFIG, eval_js_with_options,
    is_ts_extension,
};

#[derive(Parser, Debug)]
#[command(
    name = "velto",
    version,
    about = "Velto CLI — Tyvix (TypeScript/JavaScript) frontend for Quenix over gRPC / Unix socket"
)]
struct Cli {
    /// gRPC endpoint of `quenixd` (`http://...`, `unix:///path.sock`, or `/path.sock`).
    #[arg(long, env = "QUENIX_DAEMON_ADDR", default_value = "")]
    daemon_addr: String,

    /// Inline Tyvix (TypeScript/JavaScript) expression or script to execute.
    #[arg(long, short = 'e', conflicts_with = "file")]
    expr: Option<String>,

    /// Path to a `.ts`, `.mts`, `.js`, or `.mjs` file to execute.
    file: Option<PathBuf>,

    /// Strip TypeScript type annotations for inline `-e` expressions (automatic for `.ts` files).
    #[arg(long)]
    ts: bool,

    /// Print strict `tyvix.d.ts` definitions to stdout and exit.
    #[arg(long)]
    emit_types: bool,

    /// Write strict `tyvix.d.ts` and `tsconfig.json` into the current directory and exit.
    #[arg(long)]
    init_ts: bool,

    /// Enable pure Nix evaluation mode in the daemon session.
    #[arg(long)]
    pure: bool,

    /// Allowed host path prefixes for the Nix daemon session (repeatable).
    #[arg(long = "allowed-root")]
    allowed_roots: Vec<String>,

    /// Emit JSON output on stdout (disables spinner and timing footer).
    #[arg(long)]
    json: bool,

    /// Suppress progress spinner and timing summary on stderr.
    #[arg(long, short = 'q')]
    quiet: bool,

    /// Print each evaluation phase transition to stderr.
    #[arg(long, short = 'v')]
    verbose: bool,
}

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

fn make_spinner(enabled: bool, initial: &str) -> Option<ProgressBar> {
    if !enabled {
        return None;
    }
    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::with_template("{spinner:.cyan} [{elapsed_precise}] {msg}")
            .unwrap()
            .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]),
    );
    pb.set_message(initial.to_string());
    pb.enable_steady_tick(Duration::from_millis(80));
    Some(pb)
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    if cli.emit_types {
        print!("{TYVIX_DTS}");
        return;
    }
    if cli.init_ts {
        if let Err(e) = std::fs::write("tyvix.d.ts", TYVIX_DTS)
            .and_then(|()| std::fs::write("tsconfig.json", TYVIX_TSCONFIG))
        {
            eprintln!("error: failed to write TypeScript files: {e}");
            std::process::exit(1);
        }
        eprintln!(
            "{} wrote tyvix.d.ts and strict tsconfig.json",
            style("✓").green().bold()
        );
        return;
    }
    if cli.daemon_addr.is_empty() {
        eprintln!("error: set --daemon-addr or QUENIX_DAEMON_ADDR");
        std::process::exit(1);
    }

    let default_level = if cli.verbose { "debug" } else { "warn" };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .without_time()
        .init();

    let started = Instant::now();
    let show_ui = !cli.quiet && !cli.json && std::io::stderr().is_terminal();
    let spinner = make_spinner(show_ui, "connecting to quenixd...");

    if let Err(err) = run(cli, spinner.clone(), started).await {
        if let Some(pb) = spinner {
            pb.finish_and_clear();
        }
        if show_ui {
            eprintln!(
                "{} {} {}",
                style("✗").red().bold(),
                style(format!("failed in {:.2}s:", started.elapsed().as_secs_f64())).dim(),
                style(err).red()
            );
        } else {
            eprintln!("error: {err}");
        }
        std::process::exit(1);
    }
}

async fn run(
    cli: Cli,
    spinner: Option<ProgressBar>,
    started: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let (code, base_dir, typescript) = match (cli.expr, cli.file) {
        (Some(expr), None) => (expr, std::env::current_dir().ok(), cli.ts),
        (None, Some(path)) => {
            let abs = if path.is_absolute() {
                path
            } else {
                std::env::current_dir()?.join(path)
            };
            let canon = std::fs::canonicalize(&abs).unwrap_or(abs);
            let is_ts = cli.ts || is_ts_extension(&canon);
            let src = std::fs::read_to_string(&canon)?;
            let dir = canon.parent().map(PathBuf::from);
            (src, dir, is_ts)
        }
        (None, None) => return Err("provide either -e <EXPR> or a <FILE> path".into()),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with handles this"),
    };

    let mut allowed_roots = cli.allowed_roots;
    if let Some(ref dir) = base_dir {
        let s = dir.to_string_lossy().to_string();
        if !allowed_roots.contains(&s) {
            allowed_roots.push(s);
        }
    }

    let channel = connect_daemon(&cli.daemon_addr).await?;
    let mut eval_client = EvalBridgeClient::new(channel);
    let _ = eval_client.ping(PingRequest {}).await?;

    if let Some(ref pb) = spinner {
        pb.set_message("creating eval session...");
    }

    let session_resp = eval_client
        .create_session(CreateSessionRequest {
            pure: cli.pure,
            allowed_roots,
            hashed_mirrors: Vec::new(),
            source_policies: Vec::new(),
            pinned_time: None,
            store_dir: String::new(),
        })
        .await?
        .into_inner();
    let session_id = session_resp.session_id.clone();
    let session_ctx = SessionContext::from_response(session_resp);
    let eval_io = GrpcEvalIO::new(eval_client.clone(), tokio::runtime::Handle::current(), session_ctx);

    let verbose = cli.verbose;
    let pb_for_cb = spinner.clone();
    let on_progress: Option<ProgressCallback> = if pb_for_cb.is_some() || verbose {
        Some(Arc::new(move |msg: &str| {
            if let Some(ref pb) = pb_for_cb {
                pb.set_message(msg.to_string());
            } else if verbose {
                eprintln!("{} {}", style("›").cyan(), style(msg).dim());
            }
        }))
    } else {
        None
    };

    if let Some(ref pb) = spinner {
        pb.set_message("evaluating Tyvix...");
    }

    let json_output = cli.json;
    let out = tokio::task::spawn_blocking(move || {
        eval_js_with_options(
            eval_io,
            &code,
            EvalOptions {
                base_dir,
                json_output,
                typescript,
                on_progress,
            },
        )
    })
    .await?
    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }

    if !out.is_empty() {
        println!("{out}");
    }

    if !cli.quiet && !cli.json && std::io::stderr().is_terminal() {
        eprintln!(
            "{} {}",
            style("✓").green().bold(),
            style(format!("finished in {:.2}s", started.elapsed().as_secs_f64())).dim()
        );
    }

    let _ = eval_client
        .close_session(CloseSessionRequest { session_id })
        .await;

    Ok(())
}
