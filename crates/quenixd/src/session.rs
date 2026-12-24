//! Per-session state owned exclusively by `quenixd` (`KnownPaths`, policies, roots).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use nix_compat::nixhash::Sha256 as NixSha256;
use parking_lot::RwLock;
use quenix_proto::common::v1::SourcePolicy;
use quenix_proto::eval::v1::CreateSessionRequest;
use uuid::Uuid;

/// Isolated state for a single evaluation session.
#[derive(Debug)]
pub struct EvalSession {
    pub session_id: String,
    pub pure: bool,
    pub store_dir: String,
    pub current_time_unix: i64,
    pub allowed_roots: Vec<PathBuf>,
    pub hashed_mirrors: Vec<String>,
    pub source_policies: Vec<SourcePolicy>,
    /// Registered derivations (`drv_path` -> raw ATerm/JSON bytes).
    pub known_derivations: HashMap<String, Bytes>,
    /// Hash Derivation Modulo cache (`drv_path` -> HDM SHA-256).
    pub known_hdm: HashMap<String, NixSha256>,
    /// Registered lazy fetches (`store_path` -> redacted source URL).
    pub known_fetches: HashMap<String, String>,
    /// In-memory store file contents written via `WriteTextToStore` (for `toFile` -> `readFile`).
    pub store_files: HashMap<String, Bytes>,
}

/// Thread-safe registry of active [`EvalSession`]s and daemon-level GC roots.
#[derive(Debug, Default, Clone)]
pub struct SessionManager {
    sessions: Arc<RwLock<HashMap<String, Arc<RwLock<EvalSession>>>>>,
    temp_roots: Arc<RwLock<HashSet<String>>>,
    indirect_roots: Arc<RwLock<HashMap<String, PathBuf>>>,
}

impl SessionManager {
    pub fn new() -> Self {
        Self::default()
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

        let session = Arc::new(RwLock::new(EvalSession {
            session_id: session_id.clone(),
            pure: req.pure,
            store_dir,
            current_time_unix,
            allowed_roots,
            hashed_mirrors: req.hashed_mirrors,
            source_policies: req.source_policies,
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

    pub fn find_store_file(&self, path: &str) -> Option<Bytes> {
        let sessions = self.sessions.read();
        for s in sessions.values() {
            if let Some(data) = s.read().store_files.get(path) {
                return Some(data.clone());
            }
        }
        None
    }

    pub fn tracked_store_bytes(&self) -> u64 {
        let sessions = self.sessions.read();
        sessions
            .values()
            .map(|s| s.read().store_files.values().map(|b| b.len() as u64).sum::<u64>())
            .sum()
    }

    pub fn active_root_count(&self) -> usize {
        self.temp_roots.read().len() + self.indirect_roots.read().len()
    }
}
