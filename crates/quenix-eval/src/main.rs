mod sandbox;

use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::time::{Duration, Instant};

use bytes::Bytes;
use clap::{Parser, Subcommand};
use hyper_util::rt::TokioIo;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use quenix_eval_client::{EvalIO, GrpcEvalIO, SessionContext, evaluate_nix_with_source};
use quenix_flake::{
    Installable, OutputKind, ParsedFlakeRef, build_flake_eval_expr, local_metadata_json,
    read_local_flake,
};
use quenix_proto::common::v1::{
    FileType as ProtoFileType, HashAlgo, OperationStage, StorePathInfo, hash_digest,
};
use quenix_proto::control::v1::control_client::ControlClient;
use quenix_proto::control::v1::{
    DiskUsageRequest, IndirectRootRequest, InfoRequest, NarFromPathRequest, PruneRequest,
    QueryDerivationOutputMapRequest, QueryMissingRequest, QueryPathFromHashPartRequest,
    QueryPathInfoRequest, RootRequest,
};
use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use quenix_proto::eval::v1::{
    CloseSessionRequest, CreateSessionRequest, HashFileRequest, ImportPathRequest,
    OpenFileRequest, PathRequest, PingRequest, RealizeStorePathsRequest, realize_update,
};
use serde::{Deserialize, Serialize};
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

fn default_system() -> String {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-darwin".to_string()
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "x86_64-darwin".to_string()
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-linux".to_string()
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-linux".to_string()
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        "x86_64-linux".to_string()
    }
}

fn default_profile_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join(".local/state/quenix/profiles/default")
    } else {
        PathBuf::from("/tmp/quenix-profile-default")
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "quenix-eval",
    about = "Sandboxed Nix expression evaluator & package CLI over gRPC"
)]
struct Cli {
    /// gRPC endpoint of `quenixd` (`http://...`, `unix:///path.sock`, or `/path.sock`).
    #[arg(long, global = true, env = "QUENIX_DAEMON_ADDR")]
    daemon_addr: Option<String>,

    /// Nix expression string to evaluate (legacy flat invocation).
    #[arg(long, short = 'e', conflicts_with = "file")]
    expr: Option<String>,

    /// Path to a Nix file (read through `quenixd` via gRPC, never directly from disk).
    #[arg(long, short = 'f')]
    file: Option<PathBuf>,

    /// Enable pure evaluation mode (block env, pin time, enforce policies).
    #[arg(long, global = true)]
    pure: bool,

    /// Allowed host path prefixes for this session.
    #[arg(long = "allowed-root", global = true)]
    allowed_roots: Vec<String>,

    /// Enable strict OS sandbox posture hook.
    #[arg(long, global = true)]
    strict_sandbox: bool,

    /// Print evaluation warnings (formatted with source spans).
    #[arg(long, global = true)]
    show_warnings: bool,

    /// Disable interactive progress spinners and timers.
    #[arg(long, global = true, env = "QUENIX_NO_PROGRESS")]
    no_progress: bool,

    /// Realize evaluated store path(s) via `quenixd` (legacy flag).
    #[arg(long)]
    realize: bool,

    /// Realize and install evaluated package(s) into a profile (legacy flag).
    #[arg(long)]
    install: bool,

    /// Launch a shell with realized package(s) on `PATH` (legacy flag).
    #[arg(long)]
    shell: bool,

    /// Run a command with realized package(s) on `PATH` (legacy flag).
    #[arg(long)]
    run: Option<String>,

    /// Profile directory path for `--install` / `install` / `profile`.
    #[arg(long)]
    profile: Option<PathBuf>,

    /// Output symlink path (also registered as an indirect GC root).
    #[arg(long)]
    out_link: Option<PathBuf>,

    /// Continue realizing remaining paths if one fails.
    #[arg(long)]
    keep_going: bool,

    /// Format output as JSON where supported.
    #[arg(long)]
    json: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Evaluate a Nix expression or file and print the result.
    Eval {
        #[arg(long, short = 'e', conflicts_with = "file")]
        expr: Option<String>,
        #[arg(long, short = 'f')]
        file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Evaluate and realize store paths, derivations, or flake installables via `quenixd`.
    Build {
        /// Optional flake installable (e.g. `.#hello`, `github:owner/repo#pkg`).
        installable: Option<String>,
        #[arg(long, short = 'e', conflicts_with = "file")]
        expr: Option<String>,
        #[arg(long, short = 'f')]
        file: Option<PathBuf>,
        /// Realize one or more explicit `/nix/store/...` paths without evaluating.
        #[arg(long = "store-path")]
        store_paths: Vec<String>,
        /// Package attribute names from `--nixpkgs`.
        #[arg(long = "package", short = 'p', num_args = 1..)]
        packages: Vec<String>,
        /// Path to a local `nixpkgs` checkout.
        #[arg(long, env = "NIXPKGS")]
        nixpkgs: Option<PathBuf>,
        /// Target system (defaults to host).
        #[arg(long)]
        system: Option<String>,
        /// Create a GC-root symlink pointing to the realized output.
        #[arg(long)]
        out_link: Option<PathBuf>,
        #[arg(long)]
        keep_going: bool,
        #[arg(long)]
        json: bool,
    },
    /// Evaluate, realize, and spawn a shell with packages or a flake devShell on `PATH`.
    Shell {
        /// Optional flake installable (e.g. `.`, `.#dev`, `github:owner/repo#devShells...`).
        installable: Option<String>,
        #[arg(long = "package", short = 'p', num_args = 1..)]
        packages: Vec<String>,
        #[arg(long, env = "NIXPKGS")]
        nixpkgs: Option<PathBuf>,
        #[arg(long)]
        system: Option<String>,
        #[arg(long, short = 'e', conflicts_with = "file")]
        expr: Option<String>,
        #[arg(long, short = 'f')]
        file: Option<PathBuf>,
        /// Run a command inside the shell environment and exit.
        #[arg(long, short = 'c')]
        command: Option<String>,
        #[arg(long)]
        keep_going: bool,
    },
    /// Evaluate, realize, and run a package or flake app executable.
    Run {
        /// Optional flake installable (e.g. `.#default`, `github:owner/repo#app`).
        installable: Option<String>,
        #[arg(long = "package", short = 'p')]
        package: Option<String>,
        #[arg(long, env = "NIXPKGS")]
        nixpkgs: Option<PathBuf>,
        #[arg(long)]
        system: Option<String>,
        #[arg(long, short = 'e', conflicts_with = "file")]
        expr: Option<String>,
        #[arg(long, short = 'f')]
        file: Option<PathBuf>,
        /// Arguments forwarded to the executable.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Evaluate, realize, and install one or more packages or a flake output into a profile.
    Install {
        /// Optional flake installable (e.g. `.#hello`, `github:owner/repo#pkg`).
        installable: Option<String>,
        #[arg(long = "package", short = 'p', num_args = 1..)]
        packages: Vec<String>,
        #[arg(long, env = "NIXPKGS")]
        nixpkgs: Option<PathBuf>,
        #[arg(long)]
        system: Option<String>,
        #[arg(long, short = 'e', conflicts_with = "file")]
        expr: Option<String>,
        #[arg(long, short = 'f')]
        file: Option<PathBuf>,
        #[arg(long)]
        profile: Option<PathBuf>,
        #[arg(long)]
        keep_going: bool,
    },
    /// Inspect, evaluate, lock, and check Nix flakes.
    Flake {
        #[command(subcommand)]
        action: FlakeAction,
    },
    /// Manage Quenix profiles (list, remove, rollback, history).
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Inspect and manage the `quenixd` store.
    Store {
        #[command(subcommand)]
        action: StoreAction,
    },
    /// Inspect castore / store trees, files, and hashes via `quenixd`.
    Castore {
        #[command(subcommand)]
        action: CastoreAction,
    },
    /// Inspect derivations registered with `quenixd`.
    Derivation {
        #[command(subcommand)]
        action: DerivationAction,
    },
}

#[derive(Subcommand, Debug)]
enum FlakeAction {
    /// Show metadata and locked input graph for a flake.
    Metadata {
        /// Flake reference (defaults to `.`).
        installable: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show the outputs exposed by a flake.
    Show {
        /// Flake reference (defaults to `.`).
        installable: Option<String>,
        #[arg(long)]
        system: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Evaluate a flake output attribute (e.g. `.#packages.aarch64-darwin.default.name`).
    Eval {
        installable: String,
        #[arg(long)]
        system: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Validate and display a flake's `flake.lock` JSON.
    Lock {
        /// Flake reference (defaults to `.`).
        installable: Option<String>,
    },
    /// Evaluate and realize `checks.<system>.*` for a flake.
    Check {
        /// Flake reference (defaults to `.`).
        installable: Option<String>,
        #[arg(long)]
        system: Option<String>,
        #[arg(long)]
        keep_going: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ProfileAction {
    /// List installed packages in a profile.
    List {
        #[arg(long)]
        profile: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Remove one or more named packages by creating a new generation.
    Remove {
        names: Vec<String>,
        #[arg(long)]
        profile: Option<PathBuf>,
    },
    /// Roll the profile symlink back to the previous generation.
    Rollback {
        #[arg(long)]
        profile: Option<PathBuf>,
    },
    /// Show available generations for a profile.
    History {
        #[arg(long)]
        profile: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum StoreAction {
    /// Ping `quenixd` over gRPC / Unix socket.
    Ping,
    /// Show daemon version, store directory, backends, and capabilities.
    Info,
    /// Query metadata for a store path.
    PathInfo { store_path: String },
    /// Look up a full store path from its 32-char nixbase32 hash part.
    PathFromHash { hash_part: String },
    /// List directory entries inside a store or allowed path via `quenixd`.
    Ls { path: String },
    /// Stream file contents from a store or allowed path to stdout via `quenixd`.
    Cat { path: String },
    /// Show file type, size, and executable flag via `quenixd`.
    Stat { path: String },
    /// Import a local file or directory into the `quenixd` store.
    Add {
        path: PathBuf,
        /// Optional store path name override.
        #[arg(long)]
        name: Option<String>,
        /// Import as a flat file instead of a recursive NAR.
        #[arg(long)]
        flat: bool,
    },
    /// Stream a store path's NAR archive from `quenixd` to stdout or a file.
    Nar {
        store_path: String,
        /// Write NAR bytes to this file instead of stdout.
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,
    },
    /// Check which store paths are missing vs. cached/buildable.
    Missing { store_paths: Vec<String> },
    /// Show store disk usage records.
    DiskUsage {
        #[arg(long = "filter")]
        filters: Vec<String>,
    },
    /// List/prune unrooted store paths.
    Gc,
    /// Register a temporary GC root for a store path.
    AddRoot { store_path: String },
}

#[derive(Subcommand, Debug)]
enum CastoreAction {
    /// List directory entries via `quenixd`.
    Ls { path: String },
    /// Stream file contents to stdout via `quenixd`.
    Cat { path: String },
    /// Show file metadata via `quenixd`.
    Stat { path: String },
    /// Compute a cryptographic hash of a file on `quenixd`.
    Hash {
        path: String,
        /// Hash algorithm (sha256, sha512, sha1, md5, blake3).
        #[arg(long, default_value = "sha256")]
        algo: String,
    },
}

#[derive(Subcommand, Debug)]
enum DerivationAction {
    /// Evaluate a derivation expression and display its output map.
    Show {
        #[arg(long, short = 'e', conflicts_with = "file")]
        expr: Option<String>,
        #[arg(long, short = 'f')]
        file: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PackageSpec {
    name: String,
    out_path: String,
    #[serde(default)]
    drv_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ProfileManifest {
    generation: u64,
    packages: BTreeMap<String, PackageSpec>,
}

struct SessionGuard {
    eval_client: EvalBridgeClient<Channel>,
    ctrl_client: ControlClient<Channel>,
    session_id: String,
    eval_io: GrpcEvalIO,
}

static SHOW_PROGRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn progress_enabled() -> bool {
    SHOW_PROGRESS.load(std::sync::atomic::Ordering::Relaxed)
}

impl SessionGuard {
    async fn open(
        daemon_addr: &str,
        pure: bool,
        allowed_roots: Vec<String>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let channel = connect_daemon(daemon_addr).await?;
        let mut eval_client = EvalBridgeClient::new(channel.clone());
        let ctrl_client = ControlClient::new(channel);

        let pong = eval_client.ping(PingRequest {}).await?.into_inner();
        if let Some(info) = pong.server_info {
            tracing::info!(
                version = %info.version,
                store_dir = %info.store_dir,
                caps = info.capabilities.len(),
                "connected to quenixd"
            );
        }

        let session_resp = eval_client
            .create_session(CreateSessionRequest {
                pure,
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

        Ok(Self {
            eval_client,
            ctrl_client,
            session_id,
            eval_io,
        })
    }

    async fn eval(
        &self,
        code: String,
        location: Option<PathBuf>,
        show_warnings: bool,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let show_progress = progress_enabled();
        let start = Instant::now();
        let spinner = if show_progress {
            let pb = ProgressBar::new_spinner();
            pb.set_style(
                ProgressStyle::with_template("{spinner:.cyan} [{elapsed_precise}] {msg}")
                    .unwrap_or_else(|_| ProgressStyle::default_spinner()),
            );
            pb.set_message("Evaluating Nix expression...");
            pb.enable_steady_tick(Duration::from_millis(100));
            Some(pb)
        } else {
            None
        };

        let io_for_eval = self.eval_io.clone();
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

        if let Some(pb) = spinner {
            pb.finish_and_clear();
        }
        let elapsed = start.elapsed();

        for warning in &warnings {
            eprint!("{warning}");
        }
        if !errors.is_empty() {
            for err in &errors {
                eprintln!("error: {err}");
            }
            return Err("evaluation failed".into());
        }
        if show_progress {
            eprintln!("✓ evaluated in {:.2}s", elapsed.as_secs_f64());
        }
        Ok(rendered_value.unwrap_or_default())
    }

    async fn realize(
        &mut self,
        store_paths: Vec<String>,
        keep_going: bool,
    ) -> Result<(Vec<StorePathInfo>, Vec<PathBuf>), Box<dyn std::error::Error>> {
        let show_progress = progress_enabled();
        let start = Instant::now();
        let total_paths = store_paths.len();
        let multi = if show_progress {
            Some(MultiProgress::new())
        } else {
            None
        };
        let mut bars: BTreeMap<String, ProgressBar> = BTreeMap::new();
        let style = ProgressStyle::with_template("{spinner:.cyan} [{elapsed_precise}] {msg}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner());

        let mut stream = self
            .eval_client
            .realize_store_paths(RealizeStorePathsRequest {
                session_id: self.session_id.clone(),
                store_paths,
                keep_going,
            })
            .await?
            .into_inner();

        let mut completed = Vec::new();
        let mut materialized_paths = Vec::new();
        let mut cached_count = 0usize;
        let mut realized_count = 0usize;
        let mut failed_count = 0usize;

        while let Some(update) = stream.message().await? {
            match update.kind {
                Some(realize_update::Kind::Event(ev)) => {
                    let stage = OperationStage::try_from(ev.stage)
                        .unwrap_or(OperationStage::Unspecified);
                    if let Some(mat) = ev
                        .message
                        .split("materialized=")
                        .nth(1)
                        .map(|s| s.split(';').next().unwrap_or(s).trim())
                        .filter(|s| !s.is_empty())
                    {
                        materialized_paths.push(PathBuf::from(mat));
                    }
                    let short_name = derive_pkg_name(&ev.store_path);
                    if let Some(ref mp) = multi {
                        match stage {
                            OperationStage::Queued => {
                                let pb = mp.add(ProgressBar::new_spinner());
                                pb.set_style(style.clone());
                                pb.set_message(format!("realizing {short_name}..."));
                                pb.enable_steady_tick(Duration::from_millis(100));
                                bars.insert(ev.store_path, pb);
                            }
                            OperationStage::Cached => {
                                cached_count += 1;
                                if let Some(pb) = bars.remove(&ev.store_path) {
                                    pb.finish_with_message(format!("⊘ {short_name} (cached)"));
                                } else {
                                    let _ = mp.println(format!("⊘ {short_name} (cached)"));
                                }
                            }
                            OperationStage::Completed => {
                                realized_count += 1;
                                if let Some(pb) = bars.remove(&ev.store_path) {
                                    pb.finish_with_message(format!("✓ {short_name} (realized)"));
                                } else {
                                    let _ = mp.println(format!("✓ {short_name} (realized)"));
                                }
                            }
                            OperationStage::Failed => {
                                failed_count += 1;
                                if let Some(pb) = bars.remove(&ev.store_path) {
                                    pb.finish_with_message(format!("✗ {short_name}: {}", ev.message));
                                } else {
                                    let _ = mp.println(format!("✗ {short_name}: {}", ev.message));
                                }
                            }
                            _ => {
                                if let Some(pb) = bars.get(&ev.store_path) {
                                    pb.set_message(format!("{short_name}: {}", ev.message));
                                }
                            }
                        }
                    } else {
                        match stage {
                            OperationStage::Cached => cached_count += 1,
                            OperationStage::Completed => realized_count += 1,
                            OperationStage::Failed => failed_count += 1,
                            _ => {}
                        }
                        eprintln!("[{:?}] {} — {}", stage, ev.store_path, ev.message);
                    }
                }
                Some(realize_update::Kind::Log(log)) => {
                    let text = String::from_utf8_lossy(&log.data);
                    let prefix = if log.store_path.is_empty() {
                        String::new()
                    } else {
                        format!("[{}] ", derive_pkg_name(&log.store_path))
                    };
                    if let Some(ref mp) = multi {
                        for line in text.lines() {
                            if !line.trim().is_empty() {
                                let _ = mp.println(format!("{prefix}{line}"));
                            }
                        }
                    } else if prefix.is_empty() {
                        eprint!("{text}");
                    } else {
                        for line in text.lines() {
                            eprintln!("{prefix}{line}");
                        }
                    }
                }
                Some(realize_update::Kind::Completed(info)) => {
                    completed.push(info);
                }
                None => {}
            }
        }
        for (_k, pb) in bars {
            pb.finish_and_clear();
        }
        if show_progress {
            let elapsed = start.elapsed().as_secs_f64();
            let mut summary = format!(
                "Realized {}/{} path(s) ({cached_count} cached, {realized_count} realized",
                completed.len(),
                total_paths
            );
            if failed_count > 0 {
                summary.push_str(&format!(", {failed_count} failed"));
            }
            summary.push_str(&format!(") in {elapsed:.2}s"));
            if let Some(ref mp) = multi {
                let _ = mp.println(&summary);
            } else {
                eprintln!("{summary}");
            }
        }
        Ok((completed, materialized_paths))
    }

    async fn register_indirect_root(&mut self, symlink_path: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let abs = std::fs::canonicalize(symlink_path.parent().unwrap_or_else(|| Path::new(".")))
            .map(|p| p.join(symlink_path.file_name().unwrap_or_default()))
            .unwrap_or_else(|_| symlink_path.to_path_buf());
        self.ctrl_client
            .add_indirect_root(IndirectRootRequest {
                session_id: self.session_id.clone(),
                symlink_path: abs.to_string_lossy().to_string(),
            })
            .await?;
        Ok(())
    }

    async fn close(mut self) {
        let _ = self
            .eval_client
            .close_session(CloseSessionRequest {
                session_id: self.session_id,
            })
            .await;
    }
}

fn build_packages_expr(nixpkgs: &Path, system: &str, packages: &[String]) -> String {
    let list_items = packages
        .iter()
        .map(|p| format!("\"{}\"", p.replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"let pkgs = import {} {{ system = "{}"; config = {{}}; overlays = []; }};
in builtins.toJSON (map (p: let drv = pkgs.${{p}}; in {{ name = p; out_path = drv.outPath; drv_path = drv.drvPath; }}) [ {} ])"#,
        nixpkgs.display(),
        system,
        list_items
    )
}

fn load_source(
    eval_io: &GrpcEvalIO,
    expr: Option<String>,
    file: Option<PathBuf>,
) -> Result<(String, Option<PathBuf>), Box<dyn std::error::Error>> {
    match (expr, file) {
        (Some(e), None) => Ok((e, None)),
        (None, Some(path)) => {
            let mut reader = eval_io.open(&path)?;
            let mut buf = String::new();
            reader.read_to_string(&mut buf)?;
            Ok((buf, Some(path)))
        }
        (None, None) => Err("provide either --expr <NIX> or --file <PATH>".into()),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with handles this"),
    }
}

fn parse_eval_to_packages(rendered: &str) -> Result<Vec<PackageSpec>, Box<dyn std::error::Error>> {
    let trimmed = rendered.trim();
    // `snix_eval` prints string values wrapped in double quotes with escapes.
    let unwrapped = if trimmed.starts_with('"') && trimmed.ends_with('"') {
        serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| trimmed.to_string())
    } else {
        trimmed.to_string()
    };

    if let Ok(specs) = serde_json::from_str::<Vec<PackageSpec>>(&unwrapped) {
        return Ok(specs);
    }
    if let Ok(spec) = serde_json::from_str::<PackageSpec>(&unwrapped) {
        return Ok(vec![spec]);
    }
    if let Ok(paths) = serde_json::from_str::<Vec<String>>(&unwrapped) {
        return Ok(paths
            .into_iter()
            .map(|p| PackageSpec {
                name: derive_pkg_name(&p),
                out_path: p,
                drv_path: None,
            })
            .collect());
    }
    if unwrapped.starts_with('/') {
        return Ok(vec![PackageSpec {
            name: derive_pkg_name(&unwrapped),
            out_path: unwrapped,
            drv_path: None,
        }]);
    }
    Err(format!("expected store path(s) or JSON package spec(s), got: {trimmed}").into())
}

fn derive_pkg_name(store_path: &str) -> String {
    let base = Path::new(store_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(store_path);
    if base.len() > 33 && base.as_bytes()[32] == b'-' {
        base[33..].to_string()
    } else {
        base.to_string()
    }
}

fn resolve_usable_dir(store_path: &str, materialized: &[PathBuf]) -> Option<PathBuf> {
    let sp_name = Path::new(store_path).file_name()?;
    for mat in materialized {
        if mat.file_name() == Some(sp_name) && mat.exists() {
            return Some(mat.clone());
        }
    }
    let p = PathBuf::from(store_path);
    p.exists().then_some(p)
}

fn link_tree_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let ft = entry.file_type()?;
        if ft.is_dir() && !dst_path.is_symlink() {
            link_tree_recursive(&src_path, &dst_path)?;
        } else if !dst_path.exists() && !dst_path.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn profile_generations_dir(profile: &Path) -> PathBuf {
    profile.with_file_name(format!(
        "{}-generations",
        profile
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("default")
    ))
}

fn read_manifest(profile: &Path) -> ProfileManifest {
    let path = profile.join("manifest.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn list_generations(profile: &Path) -> Vec<u64> {
    let gens_dir = profile_generations_dir(profile);
    let Ok(entries) = std::fs::read_dir(gens_dir) else {
        return Vec::new();
    };
    let mut gens: Vec<u64> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str()?.parse::<u64>().ok())
        .collect();
    gens.sort();
    gens
}

fn write_profile_generation(
    profile: &Path,
    packages: BTreeMap<String, PackageSpec>,
    materialized: &[PathBuf],
) -> Result<(u64, PathBuf), Box<dyn std::error::Error>> {
    let gens_dir = profile_generations_dir(profile);
    std::fs::create_dir_all(&gens_dir)?;
    if let Some(parent) = profile.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let next_gen = list_generations(profile).last().copied().unwrap_or(0) + 1;
    let gen_dir = gens_dir.join(next_gen.to_string());
    std::fs::create_dir_all(&gen_dir)?;

    for spec in packages.values() {
        if let Some(usable) = resolve_usable_dir(&spec.out_path, materialized) {
            if usable.is_dir() {
                link_tree_recursive(&usable, &gen_dir)?;
            }
        }
    }

    let manifest = ProfileManifest {
        generation: next_gen,
        packages,
    };
    std::fs::write(
        gen_dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest)?,
    )?;

    let tmp_link = profile.with_extension("tmp-link");
    let _ = std::fs::remove_file(&tmp_link);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&gen_dir, &tmp_link)?;
    std::fs::rename(&tmp_link, profile)?;

    Ok((next_gen, gen_dir))
}

fn build_env_path(usable_dirs: &[PathBuf]) -> String {
    let mut parts: Vec<String> = usable_dirs
        .iter()
        .map(|d| d.join("bin"))
        .filter(|b| b.exists())
        .map(|b| b.to_string_lossy().to_string())
        .collect();
    if let Ok(existing) = std::env::var("PATH") {
        parts.push(existing);
    }
    parts.join(":")
}

fn launch_shell(usable_dirs: &[PathBuf], command: Option<&str>) -> Result<i32, Box<dyn std::error::Error>> {
    let new_path = build_env_path(usable_dirs);
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
    let mut cmd = StdCommand::new(&shell);
    cmd.env("PATH", new_path);
    cmd.env("IN_QUENIX_SHELL", "1");
    if let Some(c) = command {
        cmd.args(["-c", c]);
    }
    let status = cmd.status()?;
    Ok(status.code().unwrap_or(1))
}

fn run_package_binary(
    spec: &PackageSpec,
    usable_dir: &Path,
    args: &[String],
) -> Result<i32, Box<dyn std::error::Error>> {
    let bin_dir = usable_dir.join("bin");
    let candidate = bin_dir.join(&spec.name);
    let exe = if candidate.exists() {
        candidate
    } else if bin_dir.exists() {
        let mut bins: Vec<PathBuf> = std::fs::read_dir(&bin_dir)?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.is_file() || p.is_symlink())
            .collect();
        bins.sort();
        bins.into_iter()
            .next()
            .ok_or_else(|| format!("no executables found in {}", bin_dir.display()))?
    } else {
        return Err(format!("package output has no bin/ directory: {}", usable_dir.display()).into());
    };
    let status = StdCommand::new(exe).args(args).status()?;
    Ok(status.code().unwrap_or(1))
}

fn ensure_allowed_root(roots: &mut Vec<String>, path: &Path) {
    let s = path.to_string_lossy().to_string();
    if !roots.contains(&s) {
        roots.push(s);
    }
}

fn ensure_flake_allowed_root(roots: &mut Vec<String>, flake_ref: &ParsedFlakeRef) {
    if let Some(root) = flake_ref.local_root() {
        let abs = if root.is_absolute() {
            root
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(root)
        } else {
            root
        };
        let canon = std::fs::canonicalize(&abs).unwrap_or(abs);
        ensure_allowed_root(roots, &canon);
    }
}

async fn read_local_flake_async(
    eval_io: &GrpcEvalIO,
    flake_ref: &ParsedFlakeRef,
) -> Result<quenix_flake::FlakeSource, Box<dyn std::error::Error>> {
    let io = eval_io.clone();
    let fref = flake_ref.clone();
    let src = tokio::task::spawn_blocking(move || read_local_flake(&io, &fref)).await??;
    Ok(src)
}

async fn eval_flake_installable(
    sess: &SessionGuard,
    inst: &Installable,
    kind: OutputKind,
    system: &str,
    show_warnings: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    let local_src = if inst.flake_ref.local_root().is_some() {
        Some(read_local_flake_async(&sess.eval_io, &inst.flake_ref).await?)
    } else {
        None
    };
    let code = build_flake_eval_expr(
        &inst.flake_ref,
        local_src.as_ref(),
        kind,
        system,
        &inst.attr_path,
    )?;
    sess.eval(code, None, show_warnings).await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    let enable_progress = !cli.no_progress && std::io::stderr().is_terminal();
    SHOW_PROGRESS.store(enable_progress, std::sync::atomic::Ordering::Relaxed);
    let daemon_addr = match &cli.command {
        Some(Commands::Profile { .. }) => cli.daemon_addr.as_deref().unwrap_or(""),
        _ => cli
            .daemon_addr
            .as_deref()
            .ok_or("missing required --daemon-addr (or QUENIX_DAEMON_ADDR env var)")?,
    };
    sandbox::enforce_sandbox(cli.strict_sandbox, daemon_addr)?;

    let mut allowed_roots = cli.allowed_roots.clone();

    match cli.command {
        None => {
            let mut sess = SessionGuard::open(daemon_addr, cli.pure, allowed_roots).await?;
            let (code, loc) = load_source(&sess.eval_io, cli.expr, cli.file)?;
            let rendered = match sess.eval(code, loc, cli.show_warnings).await {
                Ok(v) => v,
                Err(e) => {
                    sess.close().await;
                    return Err(e);
                }
            };

            let wants_realize =
                cli.realize || cli.install || cli.shell || cli.run.is_some() || cli.out_link.is_some();
            if !wants_realize {
                println!("{rendered}");
                sess.close().await;
                return Ok(());
            }

            let specs = parse_eval_to_packages(&rendered)?;
            let paths: Vec<String> = specs.iter().map(|s| s.out_path.clone()).collect();
            let (completed, materialized) = sess.realize(paths, cli.keep_going).await?;

            if let Some(out_link) = &cli.out_link {
                if let Some(first) = specs.first() {
                    if let Some(usable) = resolve_usable_dir(&first.out_path, &materialized) {
                        let _ = std::fs::remove_file(out_link);
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(&usable, out_link)?;
                        sess.register_indirect_root(out_link).await?;
                        eprintln!("linked {} -> {}", out_link.display(), usable.display());
                    }
                }
            }

            if cli.install {
                let profile = cli.profile.unwrap_or_else(default_profile_path);
                let mut current = read_manifest(&profile).packages;
                for spec in &specs {
                    current.insert(spec.name.clone(), spec.clone());
                }
                let (generation, gen_dir) = write_profile_generation(&profile, current, &materialized)?;
                sess.register_indirect_root(&profile).await?;
                println!(
                    "installed {} package(s) into {} (generation {generation}: {})",
                    specs.len(),
                    profile.display(),
                    gen_dir.display()
                );
            } else if cli.shell || cli.run.is_some() {
                let usable_dirs: Vec<PathBuf> = specs
                    .iter()
                    .filter_map(|s| resolve_usable_dir(&s.out_path, &materialized))
                    .collect();
                sess.close().await;
                let code = launch_shell(&usable_dirs, cli.run.as_deref())?;
                std::process::exit(code);
            } else if cli.json {
                let out: Vec<String> = completed.into_iter().map(|c| c.store_path).collect();
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                for info in completed {
                    println!("{}", info.store_path);
                }
            }

            sess.close().await;
        }
        Some(Commands::Eval { expr, file, json }) => {
            let sess = SessionGuard::open(daemon_addr, cli.pure, allowed_roots).await?;
            let (code, loc) = load_source(&sess.eval_io, expr, file)?;
            let rendered = match sess.eval(code, loc, cli.show_warnings).await {
                Ok(v) => v,
                Err(e) => {
                    sess.close().await;
                    return Err(e);
                }
            };
            if json {
                let val: serde_json::Value =
                    serde_json::from_str(&rendered).unwrap_or(serde_json::Value::String(rendered));
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else {
                println!("{rendered}");
            }
            sess.close().await;
        }
        Some(Commands::Build {
            installable,
            expr,
            file,
            store_paths,
            packages,
            nixpkgs,
            system,
            out_link,
            keep_going,
            json,
        }) => {
            if let Some(ref np) = nixpkgs {
                ensure_allowed_root(&mut allowed_roots, np);
            }
            let parsed_inst = installable
                .as_deref()
                .map(Installable::parse)
                .transpose()?;
            if let Some(ref inst) = parsed_inst {
                ensure_flake_allowed_root(&mut allowed_roots, &inst.flake_ref);
            }
            let pure = cli.pure || parsed_inst.is_some();
            let mut sess = SessionGuard::open(daemon_addr, pure, allowed_roots).await?;
            let specs = if let Some(ref inst) = parsed_inst {
                let sys = system.unwrap_or_else(default_system);
                let rendered = eval_flake_installable(
                    &sess,
                    inst,
                    OutputKind::Package,
                    &sys,
                    cli.show_warnings,
                )
                .await?;
                parse_eval_to_packages(&rendered)?
            } else if !store_paths.is_empty() {
                store_paths
                    .into_iter()
                    .map(|p| PackageSpec {
                        name: derive_pkg_name(&p),
                        out_path: p,
                        drv_path: None,
                    })
                    .collect()
            } else if !packages.is_empty() {
                let np = nixpkgs.ok_or("--nixpkgs (or NIXPKGS env) is required with --package")?;
                let sys = system.unwrap_or_else(default_system);
                let code = build_packages_expr(&np, &sys, &packages);
                let rendered = sess.eval(code, None, cli.show_warnings).await?;
                parse_eval_to_packages(&rendered)?
            } else {
                let (code, loc) = load_source(&sess.eval_io, expr, file)?;
                let rendered = sess.eval(code, loc, cli.show_warnings).await?;
                parse_eval_to_packages(&rendered)?
            };

            let paths: Vec<String> = specs.iter().map(|s| s.out_path.clone()).collect();
            let (completed, materialized) = sess.realize(paths, keep_going).await?;

            if let Some(out_link) = out_link {
                if let Some(first) = specs.first() {
                    if let Some(usable) = resolve_usable_dir(&first.out_path, &materialized) {
                        let _ = std::fs::remove_file(&out_link);
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(&usable, &out_link)?;
                        sess.register_indirect_root(&out_link).await?;
                        eprintln!("linked {} -> {}", out_link.display(), usable.display());
                    }
                }
            }

            if json {
                let out: Vec<String> = completed.into_iter().map(|c| c.store_path).collect();
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                for info in completed {
                    println!("{}", info.store_path);
                }
            }
            sess.close().await;
        }
        Some(Commands::Shell {
            installable,
            packages,
            nixpkgs,
            system,
            expr,
            file,
            command,
            keep_going,
        }) => {
            if let Some(ref np) = nixpkgs {
                ensure_allowed_root(&mut allowed_roots, np);
            }
            let parsed_inst = installable
                .as_deref()
                .map(Installable::parse)
                .transpose()?;
            if let Some(ref inst) = parsed_inst {
                ensure_flake_allowed_root(&mut allowed_roots, &inst.flake_ref);
            }
            let pure = cli.pure || parsed_inst.is_some();
            let mut sess = SessionGuard::open(daemon_addr, pure, allowed_roots).await?;
            let specs = if let Some(ref inst) = parsed_inst {
                let sys = system.unwrap_or_else(default_system);
                let kind = match inst.attr_path.first().map(|s| s.as_str()) {
                    Some("packages") | Some("legacyPackages") => OutputKind::Package,
                    _ => OutputKind::DevShell,
                };
                let rendered =
                    eval_flake_installable(&sess, inst, kind, &sys, cli.show_warnings).await?;
                parse_eval_to_packages(&rendered)?
            } else if !packages.is_empty() {
                let np = nixpkgs.ok_or("--nixpkgs (or NIXPKGS env) is required with --package")?;
                let sys = system.unwrap_or_else(default_system);
                let code = build_packages_expr(&np, &sys, &packages);
                let rendered = sess.eval(code, None, cli.show_warnings).await?;
                parse_eval_to_packages(&rendered)?
            } else {
                let (code, loc) = load_source(&sess.eval_io, expr, file)?;
                let rendered = sess.eval(code, loc, cli.show_warnings).await?;
                parse_eval_to_packages(&rendered)?
            };

            let paths: Vec<String> = specs.iter().map(|s| s.out_path.clone()).collect();
            let (_completed, materialized) = sess.realize(paths, keep_going).await?;
            let usable_dirs: Vec<PathBuf> = specs
                .iter()
                .filter_map(|s| resolve_usable_dir(&s.out_path, &materialized))
                .collect();
            sess.close().await;

            if usable_dirs.is_empty() {
                return Err(
                    "no realized store paths are present on disk; start quenixd with --materialize-dir or --substituter"
                        .into(),
                );
            }
            let code = launch_shell(&usable_dirs, command.as_deref())?;
            std::process::exit(code);
        }
        Some(Commands::Run {
            installable,
            package,
            nixpkgs,
            system,
            expr,
            file,
            args,
        }) => {
            if let Some(ref np) = nixpkgs {
                ensure_allowed_root(&mut allowed_roots, np);
            }
            let parsed_inst = installable
                .as_deref()
                .map(Installable::parse)
                .transpose()?;
            if let Some(ref inst) = parsed_inst {
                ensure_flake_allowed_root(&mut allowed_roots, &inst.flake_ref);
            }
            let pure = cli.pure || parsed_inst.is_some();
            let mut sess = SessionGuard::open(daemon_addr, pure, allowed_roots).await?;
            let specs = if let Some(ref inst) = parsed_inst {
                let sys = system.unwrap_or_else(default_system);
                let rendered = eval_flake_installable(
                    &sess,
                    inst,
                    OutputKind::App,
                    &sys,
                    cli.show_warnings,
                )
                .await?;
                parse_eval_to_packages(&rendered)?
            } else if let Some(pkg) = package {
                let np = nixpkgs.ok_or("--nixpkgs (or NIXPKGS env) is required with --package")?;
                let sys = system.unwrap_or_else(default_system);
                let code = build_packages_expr(&np, &sys, &[pkg]);
                let rendered = sess.eval(code, None, cli.show_warnings).await?;
                parse_eval_to_packages(&rendered)?
            } else {
                let (code, loc) = load_source(&sess.eval_io, expr, file)?;
                let rendered = sess.eval(code, loc, cli.show_warnings).await?;
                parse_eval_to_packages(&rendered)?
            };
            let first = specs.first().ok_or("evaluation returned no package")?;
            let (_completed, materialized) = sess.realize(vec![first.out_path.clone()], false).await?;
            let usable = resolve_usable_dir(&first.out_path, &materialized).ok_or(
                "realized store path is not materialized on disk; start quenixd with --materialize-dir or --substituter",
            )?;
            sess.close().await;

            let code = run_package_binary(first, &usable, &args)?;
            std::process::exit(code);
        }
        Some(Commands::Install {
            installable,
            packages,
            nixpkgs,
            system,
            expr,
            file,
            profile,
            keep_going,
        }) => {
            if let Some(ref np) = nixpkgs {
                ensure_allowed_root(&mut allowed_roots, np);
            }
            let parsed_inst = installable
                .as_deref()
                .map(Installable::parse)
                .transpose()?;
            if let Some(ref inst) = parsed_inst {
                ensure_flake_allowed_root(&mut allowed_roots, &inst.flake_ref);
            }
            let pure = cli.pure || parsed_inst.is_some();
            let mut sess = SessionGuard::open(daemon_addr, pure, allowed_roots).await?;
            let specs = if let Some(ref inst) = parsed_inst {
                let sys = system.unwrap_or_else(default_system);
                let rendered = eval_flake_installable(
                    &sess,
                    inst,
                    OutputKind::Package,
                    &sys,
                    cli.show_warnings,
                )
                .await?;
                parse_eval_to_packages(&rendered)?
            } else if !packages.is_empty() {
                let np = nixpkgs.ok_or("--nixpkgs (or NIXPKGS env) is required with --package")?;
                let sys = system.unwrap_or_else(default_system);
                let code = build_packages_expr(&np, &sys, &packages);
                let rendered = sess.eval(code, None, cli.show_warnings).await?;
                parse_eval_to_packages(&rendered)?
            } else {
                let (code, loc) = load_source(&sess.eval_io, expr, file)?;
                let rendered = sess.eval(code, loc, cli.show_warnings).await?;
                parse_eval_to_packages(&rendered)?
            };

            let paths: Vec<String> = specs.iter().map(|s| s.out_path.clone()).collect();
            let (_completed, materialized) = sess.realize(paths, keep_going).await?;
            let profile = profile.unwrap_or_else(default_profile_path);
            let mut current = read_manifest(&profile).packages;
            for spec in &specs {
                current.insert(spec.name.clone(), spec.clone());
            }
            let (generation, gen_dir) = write_profile_generation(&profile, current, &materialized)?;
            sess.register_indirect_root(&profile).await?;
            println!(
                "installed {} package(s) into {} (generation {generation}: {})",
                specs.len(),
                profile.display(),
                gen_dir.display()
            );
            sess.close().await;
        }
        Some(Commands::Flake { action }) => match action {
            FlakeAction::Metadata { installable, json } => {
                let raw = installable.unwrap_or_else(|| ".".to_string());
                let inst = Installable::parse(&raw)?;
                ensure_flake_allowed_root(&mut allowed_roots, &inst.flake_ref);
                let sess = SessionGuard::open(daemon_addr, true, allowed_roots).await?;
                if inst.flake_ref.local_root().is_some() {
                    let src = read_local_flake_async(&sess.eval_io, &inst.flake_ref).await?;
                    let meta = local_metadata_json(&src);
                    if json {
                        println!("{}", serde_json::to_string_pretty(&meta)?);
                    } else {
                        println!(
                            "flake: {}",
                            meta["root"].as_str().unwrap_or(&raw)
                        );
                        if let Some(dir) = meta["dir"].as_str() {
                            println!("dir: {dir}");
                        }
                        if let Some(lock) = meta.get("lock").and_then(|v| v.as_object()) {
                            println!(
                                "lock: version {} ({} node(s))",
                                lock["version"], lock["nodeCount"]
                            );
                            if let Some(inputs) = lock.get("inputs").and_then(|v| v.as_object()) {
                                for (k, v) in inputs {
                                    let kind = v["locked"]["type"].as_str().unwrap_or("unknown");
                                    let rev = v["locked"]["rev"]
                                        .as_str()
                                        .map(|r| &r[..r.len().min(7)])
                                        .unwrap_or("-");
                                    println!("  input {k}: {kind} ({rev})");
                                }
                            }
                        } else {
                            println!("lock: none");
                        }
                    }
                } else {
                    let rendered = eval_flake_installable(
                        &sess,
                        &inst,
                        OutputKind::Show,
                        &default_system(),
                        cli.show_warnings,
                    )
                    .await?;
                    let trimmed = rendered.trim();
                    let unwrapped = if trimmed.starts_with('"') && trimmed.ends_with('"') {
                        serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| trimmed.to_string())
                    } else {
                        trimmed.to_string()
                    };
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&unwrapped) {
                        println!("{}", serde_json::to_string_pretty(&val)?);
                    } else {
                        println!("{unwrapped}");
                    }
                }
                sess.close().await;
            }
            FlakeAction::Show {
                installable,
                system,
                json,
            } => {
                let raw = installable.unwrap_or_else(|| ".".to_string());
                let inst = Installable::parse(&raw)?;
                ensure_flake_allowed_root(&mut allowed_roots, &inst.flake_ref);
                let sess = SessionGuard::open(daemon_addr, true, allowed_roots).await?;
                let sys = system.unwrap_or_else(default_system);
                let rendered = eval_flake_installable(
                    &sess,
                    &inst,
                    OutputKind::Show,
                    &sys,
                    cli.show_warnings,
                )
                .await?;
                let trimmed = rendered.trim();
                let unwrapped = if trimmed.starts_with('"') && trimmed.ends_with('"') {
                    serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| trimmed.to_string())
                } else {
                    trimmed.to_string()
                };
                if json {
                    let val: serde_json::Value = serde_json::from_str(&unwrapped)
                        .unwrap_or(serde_json::Value::String(unwrapped));
                    println!("{}", serde_json::to_string_pretty(&val)?);
                } else if let Ok(val) = serde_json::from_str::<serde_json::Value>(&unwrapped) {
                    if let Some(desc) = val.get("description").and_then(|v| v.as_str()) {
                        println!("description: {desc}");
                    }
                    println!("{}", serde_json::to_string_pretty(&val["outputs"])?);
                } else {
                    println!("{unwrapped}");
                }
                sess.close().await;
            }
            FlakeAction::Eval {
                installable,
                system,
                json,
            } => {
                let inst = Installable::parse(&installable)?;
                ensure_flake_allowed_root(&mut allowed_roots, &inst.flake_ref);
                let sess = SessionGuard::open(daemon_addr, true, allowed_roots).await?;
                let sys = system.unwrap_or_else(default_system);
                let rendered = eval_flake_installable(
                    &sess,
                    &inst,
                    OutputKind::Eval,
                    &sys,
                    cli.show_warnings,
                )
                .await?;
                if json {
                    let val: serde_json::Value = serde_json::from_str(&rendered)
                        .unwrap_or(serde_json::Value::String(rendered));
                    println!("{}", serde_json::to_string_pretty(&val)?);
                } else {
                    println!("{rendered}");
                }
                sess.close().await;
            }
            FlakeAction::Lock { installable } => {
                let raw = installable.unwrap_or_else(|| ".".to_string());
                let inst = Installable::parse(&raw)?;
                ensure_flake_allowed_root(&mut allowed_roots, &inst.flake_ref);
                let sess = SessionGuard::open(daemon_addr, true, allowed_roots).await?;
                let src = read_local_flake_async(&sess.eval_io, &inst.flake_ref).await?;
                match src.lock {
                    Some(lock) => println!("{}", lock.to_pretty_json()?),
                    None => {
                        return Err(
                            "no flake.lock found; generate or fetch a lockfile first".into(),
                        );
                    }
                }
                sess.close().await;
            }
            FlakeAction::Check {
                installable,
                system,
                keep_going,
            } => {
                let raw = installable.unwrap_or_else(|| ".".to_string());
                let inst = Installable::parse(&raw)?;
                ensure_flake_allowed_root(&mut allowed_roots, &inst.flake_ref);
                let mut sess = SessionGuard::open(daemon_addr, true, allowed_roots).await?;
                let sys = system.unwrap_or_else(default_system);
                let rendered = eval_flake_installable(
                    &sess,
                    &inst,
                    OutputKind::Check,
                    &sys,
                    cli.show_warnings,
                )
                .await?;
                let specs = parse_eval_to_packages(&rendered)?;
                if specs.is_empty() {
                    println!("no checks defined for {sys}");
                } else {
                    let paths: Vec<String> = specs.iter().map(|s| s.out_path.clone()).collect();
                    let (completed, _) = sess.realize(paths, keep_going).await?;
                    println!(
                        "passed {}/{} check(s) for {sys}",
                        completed.len(),
                        specs.len()
                    );
                }
                sess.close().await;
            }
        },
        Some(Commands::Profile { action }) => match action {
            ProfileAction::List { profile, json } => {
                let profile = profile.unwrap_or_else(default_profile_path);
                let manifest = read_manifest(&profile);
                if json {
                    println!("{}", serde_json::to_string_pretty(&manifest)?);
                } else if manifest.packages.is_empty() {
                    println!("profile {} is empty", profile.display());
                } else {
                    println!(
                        "profile {} (generation {}):",
                        profile.display(),
                        manifest.generation
                    );
                    for (name, spec) in manifest.packages {
                        println!("  {name}\t{}", spec.out_path);
                    }
                }
            }
            ProfileAction::Remove { names, profile } => {
                let profile = profile.unwrap_or_else(default_profile_path);
                let mut current = read_manifest(&profile).packages;
                let mut removed = 0usize;
                for name in &names {
                    if current.remove(name).is_some() {
                        removed += 1;
                    }
                }
                let (generation, gen_dir) = write_profile_generation(&profile, current, &[])?;
                println!(
                    "removed {removed} package(s) from {} (generation {generation}: {})",
                    profile.display(),
                    gen_dir.display()
                );
            }
            ProfileAction::Rollback { profile } => {
                let profile = profile.unwrap_or_else(default_profile_path);
                let gens = list_generations(&profile);
                if gens.len() < 2 {
                    return Err("no previous generation to roll back to".into());
                }
                let prev = gens[gens.len() - 2];
                let prev_dir = profile_generations_dir(&profile).join(prev.to_string());
                let tmp_link = profile.with_extension("tmp-link");
                let _ = std::fs::remove_file(&tmp_link);
                #[cfg(unix)]
                std::os::unix::fs::symlink(&prev_dir, &tmp_link)?;
                std::fs::rename(&tmp_link, &profile)?;
                println!("rolled back {} to generation {prev}", profile.display());
            }
            ProfileAction::History { profile } => {
                let profile = profile.unwrap_or_else(default_profile_path);
                let current_gen = read_manifest(&profile).generation;
                for g in list_generations(&profile) {
                    let marker = if g == current_gen { " (current)" } else { "" };
                    println!("generation {g}{marker}");
                }
            }
        },
        Some(Commands::Store { action }) => {
            if let StoreAction::Add { ref path, .. } = action {
                let abs = if path.is_absolute() {
                    path.clone()
                } else if let Ok(cwd) = std::env::current_dir() {
                    cwd.join(path)
                } else {
                    path.clone()
                };
                let canon = std::fs::canonicalize(&abs).unwrap_or(abs);
                ensure_allowed_root(&mut allowed_roots, &canon);
            }
            let mut sess = SessionGuard::open(daemon_addr, cli.pure, allowed_roots).await?;
            match action {
                StoreAction::Ping => {
                    let pong = sess.eval_client.ping(PingRequest {}).await?.into_inner();
                    if let Some(info) = pong.server_info {
                        println!(
                            "pong (quenixd {}, store_dir={})",
                            info.version, info.store_dir
                        );
                    } else {
                        println!("pong");
                    }
                }
                StoreAction::Info => {
                    let resp = sess.ctrl_client.info(InfoRequest {}).await?.into_inner();
                    if let Some(info) = resp.server_info {
                        println!("version: {}", info.version);
                        println!("store_dir: {}", info.store_dir);
                        println!("build_backends: {}", info.build_backends.join(", "));
                        println!("max_concurrent_jobs: {}", info.max_concurrent_jobs);
                        println!("max_concurrent_fetches: {}", info.max_concurrent_fetches);
                        println!("capabilities:");
                        for cap in info.capabilities {
                            println!("  {} (enabled={})", cap.id, cap.enabled);
                        }
                    }
                }
                StoreAction::PathInfo { store_path } => {
                    let resp = sess
                        .ctrl_client
                        .query_path_info(QueryPathInfoRequest { store_path })
                        .await?
                        .into_inner();
                    if !resp.found {
                        println!("not found");
                    } else if let Some(info) = resp.info {
                        println!("store_path: {}", info.store_path);
                        println!("nar_size: {}", info.nar_size);
                        println!("deriver: {}", info.deriver);
                        println!("ca: {}", info.ca);
                        println!("references: {}", info.references.join(" "));
                    }
                }
                StoreAction::PathFromHash { hash_part } => {
                    let resp = sess
                        .ctrl_client
                        .query_path_from_hash_part(QueryPathFromHashPartRequest {
                            hash_part,
                            raw_digest: Bytes::new(),
                        })
                        .await?
                        .into_inner();
                    if !resp.found {
                        println!("not found");
                    } else if let Some(info) = resp.info {
                        println!("{}", info.store_path);
                    }
                }
                StoreAction::Ls { path } => {
                    remote_ls(&mut sess, &path).await?;
                }
                StoreAction::Cat { path } => {
                    remote_cat(&mut sess, &path).await?;
                }
                StoreAction::Stat { path } => {
                    remote_stat(&mut sess, &path).await?;
                }
                StoreAction::Add { path, name, flat } => {
                    let abs = if path.is_absolute() {
                        path
                    } else if let Ok(cwd) = std::env::current_dir() {
                        cwd.join(path)
                    } else {
                        path
                    };
                    let canon = std::fs::canonicalize(&abs).unwrap_or(abs);
                    let info = sess
                        .eval_client
                        .import_path(ImportPathRequest {
                            session_id: sess.session_id.clone(),
                            path: Bytes::copy_from_slice(canon.to_string_lossy().as_bytes()),
                            name: name
                                .map(|n| Bytes::copy_from_slice(n.as_bytes()))
                                .unwrap_or_default(),
                            recursive: !flat,
                            expected_hash: None,
                        })
                        .await?
                        .into_inner();
                    println!("{}", info.store_path);
                }
                StoreAction::Nar { store_path, out } => {
                    let mut stream = sess
                        .ctrl_client
                        .nar_from_path(NarFromPathRequest { store_path })
                        .await?
                        .into_inner();
                    let mut writer: Box<dyn Write> = match out {
                        Some(p) => Box::new(std::fs::File::create(p)?),
                        None => Box::new(std::io::stdout().lock()),
                    };
                    while let Some(msg) = stream.message().await? {
                        writer.write_all(&msg.data)?;
                    }
                    writer.flush()?;
                }
                StoreAction::Missing { store_paths } => {
                    let resp = sess
                        .ctrl_client
                        .query_missing(QueryMissingRequest {
                            session_id: sess.session_id.clone(),
                            store_paths,
                        })
                        .await?
                        .into_inner();
                    println!("will_build: {}", resp.will_build.join(" "));
                    println!("will_substitute: {}", resp.will_substitute.join(" "));
                    println!("unknown: {}", resp.unknown.join(" "));
                }
                StoreAction::DiskUsage { filters } => {
                    let resp = sess
                        .ctrl_client
                        .disk_usage(DiskUsageRequest { filters })
                        .await?
                        .into_inner();
                    for rec in resp.records {
                        println!(
                            "{}\t{}\tin_use={}\t{}",
                            rec.size, rec.record_type, rec.in_use, rec.store_path
                        );
                    }
                }
                StoreAction::Gc => {
                    let mut stream = sess
                        .ctrl_client
                        .prune(PruneRequest::default())
                        .await?
                        .into_inner();
                    let mut count = 0u64;
                    let mut bytes = 0u64;
                    while let Some(rec) = stream.message().await? {
                        count += 1;
                        bytes += rec.size;
                        println!("prunable\t{}\t{}", rec.size, rec.store_path);
                    }
                    println!("{count} prunable path(s), {bytes} bytes");
                }
                StoreAction::AddRoot { store_path } => {
                    sess.ctrl_client
                        .add_temp_root(RootRequest {
                            session_id: sess.session_id.clone(),
                            store_path: store_path.clone(),
                        })
                        .await?;
                    println!("registered temp root: {store_path}");
                }
            }
            sess.close().await;
        }
        Some(Commands::Castore { action }) => {
            let mut sess = SessionGuard::open(daemon_addr, cli.pure, allowed_roots).await?;
            match action {
                CastoreAction::Ls { path } => remote_ls(&mut sess, &path).await?,
                CastoreAction::Cat { path } => remote_cat(&mut sess, &path).await?,
                CastoreAction::Stat { path } => remote_stat(&mut sess, &path).await?,
                CastoreAction::Hash { path, algo } => {
                    remote_hash(&mut sess, &path, &algo).await?;
                }
            }
            sess.close().await;
        }
        Some(Commands::Derivation { action }) => match action {
            DerivationAction::Show { expr, file } => {
                let mut sess = SessionGuard::open(daemon_addr, cli.pure, allowed_roots).await?;
                let (code, loc) = load_source(&sess.eval_io, expr, file)?;
                let rendered = sess.eval(code, loc, cli.show_warnings).await?;
                let drv_path = rendered.trim().trim_matches('"').to_string();
                let resp = sess
                    .ctrl_client
                    .query_derivation_output_map(QueryDerivationOutputMapRequest {
                        session_id: sess.session_id.clone(),
                        drv_path: drv_path.clone(),
                    })
                    .await?
                    .into_inner();
                println!("derivation: {drv_path}");
                for (name, out) in resp.outputs {
                    println!("  {name}: {out}");
                }
                sess.close().await;
            }
        },
    }

    Ok(())
}

fn format_proto_file_type(ft: i32) -> &'static str {
    match ProtoFileType::try_from(ft).unwrap_or(ProtoFileType::Unknown) {
        ProtoFileType::Regular => "regular",
        ProtoFileType::Directory => "directory",
        ProtoFileType::Symlink => "symlink",
        ProtoFileType::Unknown | ProtoFileType::Unspecified => "unknown",
    }
}

fn parse_hash_algo(s: &str) -> Result<HashAlgo, Box<dyn std::error::Error>> {
    match s.to_ascii_lowercase().as_str() {
        "sha256" => Ok(HashAlgo::Sha256),
        "sha512" => Ok(HashAlgo::Sha512),
        "sha1" => Ok(HashAlgo::Sha1),
        "md5" => Ok(HashAlgo::Md5),
        "blake3" => Ok(HashAlgo::Blake3),
        other => Err(format!(
            "unsupported hash algorithm '{other}' (expected sha256, sha512, sha1, md5, or blake3)"
        )
        .into()),
    }
}

async fn remote_ls(sess: &mut SessionGuard, path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let resp = sess
        .eval_client
        .read_dir(PathRequest {
            session_id: sess.session_id.clone(),
            path: Bytes::copy_from_slice(path.as_bytes()),
            realize_if_needed: false,
            handle: String::new(),
        })
        .await?
        .into_inner();
    let mut entries = resp.entries;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    for entry in entries {
        let name = String::from_utf8_lossy(&entry.name);
        println!("{}\t{name}", format_proto_file_type(entry.file_type));
    }
    Ok(())
}

async fn remote_cat(sess: &mut SessionGuard, path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = sess
        .eval_client
        .open_file(OpenFileRequest {
            session_id: sess.session_id.clone(),
            path: Bytes::copy_from_slice(path.as_bytes()),
            offset: 0,
            length: 0,
            realize_if_needed: false,
            handle: String::new(),
        })
        .await?
        .into_inner();
    let mut stdout = std::io::stdout().lock();
    while let Some(chunk) = stream.message().await? {
        stdout.write_all(&chunk.data)?;
    }
    stdout.flush()?;
    Ok(())
}

async fn remote_stat(sess: &mut SessionGuard, path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let resp = sess
        .eval_client
        .stat_file(PathRequest {
            session_id: sess.session_id.clone(),
            path: Bytes::copy_from_slice(path.as_bytes()),
            realize_if_needed: false,
            handle: String::new(),
        })
        .await?
        .into_inner();
    if !resp.exists {
        println!("not found");
    } else if let Some(meta) = resp.meta {
        println!("path: {path}");
        println!("type: {}", format_proto_file_type(meta.file_type));
        println!("size: {}", meta.size);
        println!("executable: {}", meta.executable);
    }
    Ok(())
}

async fn remote_hash(
    sess: &mut SessionGuard,
    path: &str,
    algo_str: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let algo = parse_hash_algo(algo_str)?;
    let resp = sess
        .eval_client
        .hash_file(HashFileRequest {
            session_id: sess.session_id.clone(),
            path: Bytes::copy_from_slice(path.as_bytes()),
            algo: algo as i32,
            realize_if_needed: false,
        })
        .await?
        .into_inner();
    match resp.digest.and_then(|d| d.format) {
        Some(hash_digest::Format::Raw(raw)) => {
            println!("{}:{}", algo_str.to_ascii_lowercase(), data_encoding::HEXLOWER.encode(&raw));
        }
        Some(hash_digest::Format::Encoded(encoded)) => {
            println!("{encoded}");
        }
        None => return Err("daemon returned empty hash digest".into()),
    }
    Ok(())
}
