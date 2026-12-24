//! Per-session state management for `quenixd`.
//!
//! Each evaluation session owns its own `KnownPaths`, `allowed_roots`,
//! `SourcePolicy`, `pure` flag, and pinned clock so concurrent evaluators
//! never leak state into one another.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nix_compat::store_path::StorePath;
use parking_lot::RwLock;
use quenix_proto::common::v1::SourcePolicy;
use snix_build_glue::known_paths::KnownPaths;
use tonic::Status;
use uuid::Uuid;

pub struct EvalSession {
    pub id: String,
    pub pure: bool,
    pub store_dir: String,
    pub allowed_roots: Vec<PathBuf>,
    pub current_time_unix: i64,
    pub current_dir: PathBuf,
    pub nix_path: String,
    pub home_dir: PathBuf,
    pub source_policies: Vec<SourcePolicy>,
    pub known_paths: Arc<RwLock<KnownPaths>>,
    pub temp_roots: RwLock<HashSet<StorePath>>,
}

impl EvalSession {
    /// Checks that a non-store host path falls within the session's `allowed_roots`.
    pub fn ensure_path_allowed(&self, path: &Path) -> Result<(), Status> {
        if path.starts_with(&self.store_dir) {
            return Ok(());
        }
        if self.allowed_roots.iter().any(|root| path.starts_with(root)) {
            return Ok(());
        }
        Err(Status::permission_denied(format!(
            "path '{}' is outside session allowed_roots",
            path.display()
        )))
    }
}

#[derive(Default)]
pub struct SessionManager {
    sessions: RwLock<HashMap<String, Arc<EvalSession>>>,
}

impl SessionManager {
    pub fn create(&self, mut session: EvalSession) -> Arc<EvalSession> {
        let id = Uuid::new_v4().to_string();
        session.id = id.clone();
        let arc = Arc::new(session);
        self.sessions.write().insert(id, Arc::clone(&arc));
        arc
    }

    pub fn get(&self, session_id: &str) -> Result<Arc<EvalSession>, Status> {
        self.sessions
            .read()
            .get(session_id)
            .cloned()
            .ok_or_else(|| Status::invalid_argument(format!("unknown session_id: {session_id}")))
    }

    pub fn close(&self, session_id: &str) -> bool {
        self.sessions.write().remove(session_id).is_some()
    }
}
