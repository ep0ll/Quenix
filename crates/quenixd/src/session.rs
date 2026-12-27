//! Per-session state owned exclusively by `quenixd` (`KnownPaths`, scheduler, policies, roots).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures::StreamExt;
use nix_compat::nixhash::Sha256 as NixSha256;
use parking_lot::RwLock;
use quenix_proto::common::v1::{LogChunk, SourcePolicy};
use quenix_proto::eval::v1::CreateSessionRequest;
use snix_build::buildservice::{BuildRequest, BuildService, BuildUpdate};
use snix_build_glue::scheduler::BuildScheduler;
use snix_castore::blob_engine::BlobEngine;
use snix_castore::directoryservice::DirectoryService;
use snix_store::nar::NarCalculationService;
use snix_store::pathinfoservice::PathInfoService;
use tokio::sync::broadcast;
use url::Url;
use uuid::Uuid;

/// Wraps an upstream [`BuildService`] to tee live `stdout`/`stderr` chunks into a
/// per-session broadcast channel without modifying read-only `snix-build-glue`.
struct LoggingBuildService {
    inner: Arc<dyn BuildService>,
    logs_tx: broadcast::Sender<LogChunk>,
}

impl BuildService for LoggingBuildService {
    fn do_build(&self, request: BuildRequest) -> futures::stream::BoxStream<'_, BuildUpdate> {
        let store_path = request
            .outputs
            .first()
            .map(|o| {
                if o.path.starts_with('/') {
                    o.path.clone()
                } else {
                    format!("/{}", o.path)
                }
            })
            .unwrap_or_default();
        let tx = self.logs_tx.clone();
        self.inner
            .do_build(request)
            .inspect(move |update| match update {
                BuildUpdate::ProducedStdout(data) => {
                    let _ = tx.send(LogChunk {
                        store_path: store_path.clone(),
                        stream: 1,
                        data: Bytes::copy_from_slice(data),
                    });
                }
                BuildUpdate::ProducedStderr(data) => {
                    let _ = tx.send(LogChunk {
                        store_path: store_path.clone(),
                        stream: 2,
                        data: Bytes::copy_from_slice(data),
                    });
                }
                _ => {}
            })
            .boxed()
    }
}

/// Shared daemon-level store and build services reused across all sessions.
#[derive(Clone)]
pub struct DaemonServices {
    pub blob_engine: Arc<dyn BlobEngine>,
    pub directory_service: Arc<dyn DirectoryService>,
    pub path_info_service: Arc<dyn PathInfoService>,
    pub nar_calculation_service: Arc<dyn NarCalculationService>,
    pub build_service: Arc<dyn BuildService>,
    pub max_concurrent_jobs: usize,
    pub max_concurrent_fetches: usize,
    pub substituters: Vec<String>,
    pub materialize_dir: Option<PathBuf>,
}

/// Isolated state for a single evaluation session.
pub struct EvalSession {
    pub session_id: String,
    pub pure: bool,
    pub store_dir: String,
    pub current_time_unix: i64,
    pub allowed_roots: Vec<PathBuf>,
    pub hashed_mirrors: Vec<String>,
    pub source_policies: Vec<SourcePolicy>,
    /// Per-session `BuildScheduler` owning isolated `KnownPaths` and `Fetcher`.
    pub scheduler: Arc<BuildScheduler>,
    /// Live build stdout/stderr broadcast channel captured from `LoggingBuildService`.
    pub logs_tx: broadcast::Sender<LogChunk>,
    /// Raw ATerm/JSON bytes for registered derivations (`drv_path` -> bytes).
    pub known_derivations: HashMap<String, Bytes>,
    /// Hash Derivation Modulo cache (`drv_path` -> HDM SHA-256).
    pub known_hdm: HashMap<String, NixSha256>,
    /// Registered lazy fetches (`store_path` -> redacted source URL).
    pub known_fetches: HashMap<String, String>,
    /// In-memory store file cache for `WriteTextToStore` (for fast `toFile` -> `readFile`).
    pub store_files: HashMap<String, Bytes>,
}

/// Thread-safe registry of active [`EvalSession`]s and daemon-level GC roots.
#[derive(Clone)]
pub struct SessionManager {
    sessions: Arc<RwLock<HashMap<String, Arc<RwLock<EvalSession>>>>>,
    temp_roots: Arc<RwLock<HashSet<String>>>,
    indirect_roots: Arc<RwLock<HashMap<String, PathBuf>>>,
    sub_state: crate::substituter::SubstituterState,
    services: DaemonServices,
}

impl SessionManager {
    pub fn new(services: DaemonServices) -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            temp_roots: Arc::new(RwLock::new(HashSet::new())),
            indirect_roots: Arc::new(RwLock::new(HashMap::new())),
            sub_state: crate::substituter::SubstituterState::new(),
            services,
        }
    }

    pub fn services(&self) -> &DaemonServices {
        &self.services
    }

    pub fn create(&self, req: CreateSessionRequest) -> Arc<RwLock<EvalSession>> {
        let session_id = Uuid::new_v4().to_string();
        let store_dir = if req.store_dir.is_empty() {
            "/nix/store".to_string()
        } else {
            req.store_dir
        };

        let current_time_unix = req
            .pinned_time
            .map(|ts| ts.seconds)
            .unwrap_or_else(|| {
                if req.pure {
                    0
                } else {
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0)
                }
            });

        let allowed_roots = req
            .allowed_roots
            .into_iter()
            .map(PathBuf::from)
            .collect();

        let mirror_urls: Vec<Url> = req
            .hashed_mirrors
            .iter()
            .filter_map(|m| Url::parse(m).ok())
            .collect();

        let (logs_tx, _) = broadcast::channel(256);
        let logging_build_service: Arc<dyn BuildService> = Arc::new(LoggingBuildService {
            inner: self.services.build_service.clone(),
            logs_tx: logs_tx.clone(),
        });

        let scheduler_path_info_service: Arc<dyn PathInfoService> =
            if self.services.substituters.is_empty() {
                self.services.path_info_service.clone()
            } else {
                Arc::new(crate::substituter::SubstitutingPathInfoService::new(
                    self.services.path_info_service.clone(),
                    self.services.blob_engine.clone(),
                    self.services.directory_service.clone(),
                    self.services.substituters.clone(),
                    self.sub_state.clone(),
                    logs_tx.clone(),
                ))
            };

        let scheduler = Arc::new(BuildScheduler::new(
            self.services.blob_engine.clone(),
            self.services.directory_service.clone(),
            scheduler_path_info_service,
            self.services.nar_calculation_service.clone(),
            logging_build_service,
            mirror_urls,
            self.services.max_concurrent_jobs,
            self.services.max_concurrent_fetches,
        ));

        let session = Arc::new(RwLock::new(EvalSession {
            session_id: session_id.clone(),
            pure: req.pure,
            store_dir,
            current_time_unix,
            allowed_roots,
            hashed_mirrors: req.hashed_mirrors,
            source_policies: req.source_policies,
            scheduler,
            logs_tx,
            known_derivations: HashMap::new(),
            known_hdm: HashMap::new(),
            known_fetches: HashMap::new(),
            store_files: HashMap::new(),
        }));

        self.sessions
            .write()
            .insert(session_id, Arc::clone(&session));
        session
    }

    pub fn get(&self, session_id: &str) -> Option<Arc<RwLock<EvalSession>>> {
        self.sessions.read().get(session_id).cloned()
    }

    pub fn close(&self, session_id: &str) -> bool {
        self.sessions.write().remove(session_id).is_some()
    }

    pub fn add_temp_root(&self, store_path: String) {
        self.temp_roots.write().insert(store_path);
    }

    pub fn add_indirect_root(&self, store_path: String, link_path: PathBuf) {
        self.indirect_roots.write().insert(store_path, link_path);
    }

    pub fn is_rooted(&self, store_path: &str) -> bool {
        self.temp_roots.read().contains(store_path)
            || self.indirect_roots.read().contains_key(store_path)
    }

    pub fn find_store_file(&self, path: &str) -> Option<Bytes> {
        let sessions = self.sessions.read();
        for s in sessions.values() {
            if let Some(data) = s.read().store_files.get(path) {
                return Some(data.clone());
            }
        }
        None
    }
}
