//! Per-session state owned exclusively by `quenixd` (`KnownPaths`, policies, roots).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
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
    /// Registered lazy fetches (`store_path` -> source URL).
    pub known_fetches: HashMap<String, String>,
}

/// Thread-safe registry of active [`EvalSession`]s.
#[derive(Debug, Default, Clone)]
pub struct SessionManager {
    sessions: Arc<RwLock<HashMap<String, Arc<RwLock<EvalSession>>>>>,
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
            known_fetches: HashMap::new(),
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
}
