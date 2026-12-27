//! `EvalBridge` and `Control` gRPC service implementations for `quenixd`.
//!
//! Backed by `snix-castore`, `snix-store`, `snix-build`, and `snix-build-glue`.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use futures::StreamExt;
use nix_compat::narinfo::Signature;
use nix_compat::nixbase32;
use nix_compat::nixhash::{CAHash, CAHashMode, NixHash};
use nix_compat::store_path::{
    STORE_DIR, StorePath, StorePathName, build_ca_path, build_text_path_from_content_digest,
};
use snix_castore::directoryservice::traversal::descend_to;
use snix_store::import::import_path_as_nar_ca;
use snix_store::nar::{Reader as NarReader, ingest_nar_and_hash};
use quenix_proto::caps;
use quenix_proto::common::v1::{
    ApiCap, FileMeta, FileType as ProtoFileType, HashAlgo, HashDigest, OperationEvent,
    OperationStage, PolicyKind, ServerInfo, StorePathInfo, hash_digest,
};
use quenix_proto::control::v1::control_server::Control;
use quenix_proto::control::v1::{
    AddToStoreNarRequest, AddToStoreNarResponse, BytesMessage, DiskUsageRequest,
    DiskUsageResponse, IndirectRootRequest, InfoRequest, InfoResponse, NarFromPathRequest,
    PruneRequest, QueryDerivationOutputMapRequest, QueryDerivationOutputMapResponse,
    QueryMissingRequest, QueryMissingResponse, QueryPathFromHashPartRequest,
    QueryPathInfoRequest, QueryPathInfoResponse, RootRequest, RootResponse, UsageRecord,
    ValidPathInfo, WatchStatusRequest, add_to_store_nar_request,
};
use quenix_proto::eval::v1::eval_bridge_server::EvalBridge;
use quenix_proto::eval::v1::{
    CanonicalizePathResponse, CloseSessionRequest, CloseSessionResponse, CreateSessionRequest,
    CreateSessionResponse, DirEntry, EmitWarningRequest, EmitWarningResponse, FetchSourceRequest,
    FetchSourceResponse, FileChunk, FilterQuery, FilteredIngestClientMessage,
    FilteredIngestServerMessage, GetEnvRequest, GetEnvResponse, HashFileRequest, HashFileResponse,
    ImportPathRequest, OpenFileRequest, PathExistsResponse, PathRequest, ReadDirResponse,
    RealizeStorePathsRequest, RealizeUpdate, RegisterDerivationRequest, RegisterDerivationResponse,
    StatFileResponse, WriteTextToStoreRequest, fetch_source_request,
    filtered_ingest_client_message, filtered_ingest_server_message, realize_update,
};
use sha2::{Digest, Sha256};
use snix_build_glue::fetchers::{Fetch, FetcherError};
use snix_build_glue::scheduler::BuildScheduler;
use snix_castore::Node;
use snix_castore::import::fs::{dir_entry_to_ingestion_entry, ingest_path};
use snix_castore::import::ingest_entries;
use snix_castore::refscan::ReferenceScanner;
use snix_store::path_info::PathInfo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use url::Url;
use walkdir::WalkDir;

use crate::policy::{PolicyDecision, check_allowed_roots, evaluate_policy, redact_url};
use crate::session::{DaemonServices, SessionManager};
use crate::store_helpers::{
    hash_async_reader, hash_file_bytes, nix_hash_to_proto, node_to_file_meta, proto_to_nix_hash,
    proto_to_sha256_bytes, std_to_proto_file_type,
};

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send + 'static>>;

const COREPKGS_FETCHURL_PATH: &str = "/__corepkgs__/fetchurl.nix";
const COREPKGS_FETCHURL_NIX: &[u8] =
    include_bytes!("../../../deps/snix/snix/glue/src/fetchurl.nix");

/// Core gRPC service implementing both `EvalBridge` and `Control`.
#[derive(Clone)]
pub struct QuenixService {
    sessions: SessionManager,
    store_dir: String,
    build_backend: String,
    version: String,
    events_tx: broadcast::Sender<OperationEvent>,
}

impl QuenixService {
    pub fn new(store_dir: String, build_backend: String, services: DaemonServices) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            sessions: SessionManager::new(services),
            store_dir,
            build_backend,
            version: env!("CARGO_PKG_VERSION").to_string(),
            events_tx,
        }
    }

    fn emit_event(&self, event: OperationEvent) {
        let _ = self.events_tx.send(event);
    }

    fn capabilities(&self) -> Vec<ApiCap> {
        vec![
            ApiCap {
                id: caps::EVAL_HASH_FILE.to_string(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::EVAL_IFD.to_string(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::FETCH_LAZY.to_string(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::INGEST_FILTERED_STREAM.to_string(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::FETCH_GIT.to_string(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::FETCH_MERCURIAL.to_string(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::CONTROL_SESSION_TUNNEL.to_string(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
        ]
    }

    fn server_info(&self) -> ServerInfo {
        let s = self.sessions.services();
        ServerInfo {
            version: self.version.clone(),
            store_dir: self.store_dir.clone(),
            build_backends: vec![self.build_backend.clone()],
            max_concurrent_jobs: s.max_concurrent_jobs as u32,
            max_concurrent_fetches: s.max_concurrent_fetches as u32,
            capabilities: self.capabilities(),
        }
    }

    fn session_scheduler(&self, session_id: &str) -> Result<Arc<BuildScheduler>, Status> {
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| Status::invalid_argument(format!("unknown session_id: {session_id}")))?;
        let sched = session.read().scheduler.clone();
        Ok(sched)
    }

    fn validate_session_path(
        &self,
        session_id: &str,
        raw_path: &[u8],
        kind: PolicyKind,
    ) -> Result<(PathBuf, String), Status> {
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| Status::invalid_argument(format!("unknown session_id: {session_id}")))?;
        let s = session.read();
        let mut path = PathBuf::from(std::ffi::OsStr::from_bytes(raw_path));
        check_allowed_roots(&path, &s.allowed_roots, &s.store_dir)?;
        let path_str = path.to_string_lossy().to_string();
        match evaluate_policy(&s.source_policies, kind, &path_str) {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny { reason } => {
                return Err(crate::errors::policy_denied(kind, &path_str, &reason));
            }
            PolicyDecision::Convert { new_identifier } => {
                path = PathBuf::from(new_identifier);
                check_allowed_roots(&path, &s.allowed_roots, &s.store_dir)?;
            }
        }
        Ok((path, s.store_dir.clone()))
    }

    /// Parses an absolute store path respecting custom `self.store_dir`.
    fn parse_store_path<'a>(&self, raw_path: &'a str) -> Option<(StorePath, &'a Path)> {
        if self.store_dir.trim_end_matches('/') == STORE_DIR {
            StorePath::from_absolute_path_full(raw_path).ok()
        } else {
            let store_prefix = format!("{}/", self.store_dir.trim_end_matches('/'));
            let rest = raw_path.strip_prefix(&store_prefix)?;
            let (sp_part, tail) = match rest.split_once('/') {
                Some((head, tail)) => (head, tail),
                None => (rest, ""),
            };
            let sp = StorePath::from_bytes(sp_part.as_bytes()).ok()?;
            Some((sp, Path::new(tail)))
        }
    }

    /// Resolves a `/nix/store/<hash>-<name>[/subpath...]` path in `PathInfoService`,
    /// optionally triggering realization (IFD) if `realize_if_needed` is true.
    async fn resolve_store_node(
        &self,
        session_id: &str,
        raw_path: &str,
        realize_if_needed: bool,
    ) -> Result<Option<Node>, Status> {
        let Some((sp, subpath_std)) = self.parse_store_path(raw_path) else {
            return Ok(None);
        };

        let services = self.sessions.services();
        let mut path_info = services
            .path_info_service
            .get(*sp.digest())
            .await
            .map_err(|e| Status::internal(format!("path_info lookup failed: {e}")))?;

        if path_info.is_none() && realize_if_needed {
            let scheduler = self.session_scheduler(session_id)?;
            path_info = scheduler
                .realize_store_path(&sp.as_ref())
                .await
                .map_err(|e| Status::aborted(format!("IFD realization failed for {sp}: {e}")))?;
        }

        let Some(info) = path_info else {
            return Ok(None);
        };

        let trimmed = subpath_std.to_string_lossy();
        let trimmed = trimmed.trim_matches('/');
        if trimmed.is_empty() {
            return Ok(Some(info.node));
        }

        let castore_path: snix_castore::PathBuf = trimmed
            .parse()
            .map_err(|e| Status::invalid_argument(format!("invalid subpath '{trimmed}': {e}")))?;

        descend_to(&services.directory_service, info.node, castore_path)
            .await
            .map_err(|e| Status::internal(format!("directory traversal failed: {e}")))
    }

    async fn persist_node_as_ca(
        &self,
        name: &str,
        node: Node,
        expected_hash: Option<&HashDigest>,
    ) -> Result<StorePathInfo, Status> {
        let services = self.sessions.services();
        let (nar_size, nar_sha256) = services
            .nar_calculation_service
            .calculate_nar(&node)
            .await
            .map_err(|e| Status::internal(format!("failed to calculate NAR: {e}")))?;

        if let Some(exp_proto) = expected_hash {
            let exp_nix = proto_to_nix_hash(exp_proto)?;
            if !matches!(exp_nix, NixHash::Sha256(_)) {
                return Err(Status::invalid_argument(format!(
                    "expected NAR hash for CA path must be sha256, got {}",
                    exp_nix.algo()
                )));
            }
            let actual_nix = NixHash::Sha256(nar_sha256);
            if exp_nix != actual_nix {
                return Err(crate::errors::hash_mismatch(
                    name,
                    Some(exp_proto.clone()),
                    Some(nix_hash_to_proto(&actual_nix)),
                ));
            }
        }

        let sp_name = StorePathName::from_str(name)
            .map_err(|e| Status::invalid_argument(format!("invalid store path name '{name}': {e}")))?;
        let ca_hash = CAHash::Nar(NixHash::Sha256(nar_sha256));
        let store_path = build_ca_path(sp_name, ca_hash.mode() == CAHashMode::Nar, &ca_hash.hash(), [], false)
            .to_owned();

        let path_info = PathInfo {
            store_path: store_path.clone(),
            node,
            references: vec![],
            nar_size,
            nar_sha256,
            signatures: vec![],
            deriver: None,
            ca: Some(ca_hash),
        };

        services
            .path_info_service
            .put(path_info)
            .await
            .map_err(|e| Status::internal(format!("failed to persist PathInfo: {e}")))?;

        Ok(StorePathInfo {
            store_path: store_path.to_absolute_path(),
            nar_sha256: Bytes::copy_from_slice(&nar_sha256),
            nar_size,
            references: Vec::new(),
            deriver: String::new(),
        })
    }

    async fn persist_flat_file_as_ca(
        &self,
        name: &str,
        path: &Path,
        expected_hash: Option<&HashDigest>,
    ) -> Result<StorePathInfo, Status> {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| Status::not_found(format!("{}: {e}", path.display())))?;
        if !meta.file_type().is_file() {
            return Err(Status::invalid_argument(format!(
                "non-recursive import requires a regular file: {}",
                path.display()
            )));
        }

        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| Status::not_found(format!("{}: {e}", path.display())))?;
        let mut reader = tokio::io::BufReader::new(file);

        let exp_nix = expected_hash.map(proto_to_nix_hash).transpose()?;
        let algo = exp_nix
            .as_ref()
            .map(NixHash::algo)
            .unwrap_or(nix_compat::nixhash::HashAlgo::Sha256);

        let services = self.sessions.services();
        let mut writer = services.blob_engine.open_write().await;
        let (blob_size, actual_hash) =
            nix_compat::nixhash::copy_buf_hashed(&mut reader, &mut writer, algo)
                .await
                .map_err(|e| Status::internal(format!("failed to hash {}: {e}", path.display())))?;

        if let Some(exp_hash) = exp_nix
            && exp_hash != actual_hash
        {
            return Err(crate::errors::hash_mismatch(
                name,
                expected_hash.cloned(),
                Some(nix_hash_to_proto(&actual_hash)),
            ));
        }

        let sp_name = StorePathName::from_str(name)
            .map_err(|e| Status::invalid_argument(format!("invalid store path name '{name}': {e}")))?;
        let ca_hash = CAHash::Flat(actual_hash);
        let store_path = build_ca_path(sp_name, false, &ca_hash.hash(), [], false).to_owned();

        let digest = writer
            .close()
            .await
            .map_err(|e| Status::internal(format!("blob close failed: {e}")))?;
        let node = Node::File {
            digest,
            size: blob_size,
            executable: false,
        };
        let (nar_size, nar_sha256) = services
            .nar_calculation_service
            .calculate_nar(&node)
            .await
            .map_err(|e| Status::internal(format!("failed to calculate NAR: {e}")))?;

        let path_info = PathInfo {
            store_path: store_path.clone(),
            node,
            references: vec![],
            nar_size,
            nar_sha256,
            signatures: vec![],
            deriver: None,
            ca: Some(ca_hash),
        };
        services
            .path_info_service
            .put(path_info)
            .await
            .map_err(|e| Status::internal(format!("failed to persist PathInfo: {e}")))?;

        Ok(StorePathInfo {
            store_path: store_path.to_absolute_path(),
            nar_sha256: Bytes::copy_from_slice(&nar_sha256),
            nar_size,
            references: Vec::new(),
            deriver: String::new(),
        })
    }

    async fn fetch_git(
        &self,
        session_id: &str,
        name: &str,
        git: quenix_proto::eval::v1::GitFetch,
    ) -> Result<FetchSourceResponse, Status> {
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| Status::invalid_argument("unknown session_id"))?;
        let (final_url, converted) = {
            let s = session.read();
            match evaluate_policy(&s.source_policies, PolicyKind::Git, &git.url) {
                PolicyDecision::Allow => (git.url.clone(), false),
                PolicyDecision::Deny { reason } => {
                    return Err(crate::errors::policy_denied(
                        PolicyKind::Git,
                        &git.url,
                        &reason,
                    ));
                }
                PolicyDecision::Convert { new_identifier } => (new_identifier, true),
            }
        };

        self.emit_event(OperationEvent {
            session_id: session_id.to_string(),
            store_path: name.to_string(),
            stage: OperationStage::Fetching as i32,
            cached: false,
            current: 0,
            total: 1,
            timestamp: None,
            message: format!("fetching git {}", redact_url(&final_url)),
        });

        let tmp_dir = std::env::temp_dir().join(format!("quenix-git-{}", uuid::Uuid::new_v4()));
        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = CleanupDir(tmp_dir.clone());

        let mut clone_cmd = tokio::process::Command::new("git");
        clone_cmd.args(["-c", "core.autocrlf=false", "clone"]);
        if git.shallow {
            clone_cmd.args(["--depth", "1"]);
        }
        if !git.r#ref.is_empty() && git.rev.is_empty() {
            clone_cmd.args(["--branch", &git.r#ref]);
        }
        if git.submodules {
            clone_cmd.arg("--recurse-submodules");
        }
        if !git.rev.is_empty() {
            clone_cmd.arg("--no-checkout");
        }
        clone_cmd.arg("--").arg(&final_url).arg(&tmp_dir);

        let status = clone_cmd
            .status()
            .await
            .map_err(|e| Status::internal(format!("failed to invoke git: {e}")))?;
        if !status.success() {
            let msg = format!(
                "git clone failed with status {status} for {}",
                redact_url(&final_url)
            );
            self.emit_event(OperationEvent {
                session_id: session_id.to_string(),
                store_path: name.to_string(),
                stage: OperationStage::Failed as i32,
                cached: false,
                current: 0,
                total: 1,
                timestamp: None,
                message: msg.clone(),
            });
            return Err(Status::internal(msg));
        }

        if git.all_refs {
            let _ = tokio::process::Command::new("git")
                .args(["-C", &tmp_dir.to_string_lossy(), "fetch", "--all", "--tags"])
                .status()
                .await;
        }

        if !git.rev.is_empty() {
            let co_status = tokio::process::Command::new("git")
                .args(["-C", &tmp_dir.to_string_lossy(), "checkout", &git.rev])
                .status()
                .await
                .map_err(|e| Status::internal(format!("failed to invoke git checkout: {e}")))?;
            if !co_status.success() {
                let msg = format!(
                    "git checkout {} failed with status {co_status}",
                    git.rev
                );
                self.emit_event(OperationEvent {
                    session_id: session_id.to_string(),
                    store_path: name.to_string(),
                    stage: OperationStage::Failed as i32,
                    cached: false,
                    current: 0,
                    total: 1,
                    timestamp: None,
                    message: msg.clone(),
                });
                return Err(Status::internal(msg));
            }
            if git.submodules {
                let sub_status = tokio::process::Command::new("git")
                    .args([
                        "-C",
                        &tmp_dir.to_string_lossy(),
                        "submodule",
                        "update",
                        "--init",
                        "--recursive",
                    ])
                    .status()
                    .await
                    .map_err(|e| Status::internal(format!("failed to update submodules: {e}")))?;
                if !sub_status.success() {
                    let msg = format!(
                        "git submodule update failed with status {sub_status}"
                    );
                    self.emit_event(OperationEvent {
                        session_id: session_id.to_string(),
                        store_path: name.to_string(),
                        stage: OperationStage::Failed as i32,
                        cached: false,
                        current: 0,
                        total: 1,
                        timestamp: None,
                        message: msg.clone(),
                    });
                    return Err(Status::internal(msg));
                }
            }
        }

        let mut metadata = HashMap::new();
        if converted {
            metadata.insert("policy_converted".to_string(), "true".to_string());
        }
        if let Ok(out) = tokio::process::Command::new("git")
            .args([
                "-C",
                &tmp_dir.to_string_lossy(),
                "log",
                "-1",
                "--format=%H%n%ct%n%cI",
            ])
            .output()
            .await
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut lines = text.lines();
            if let Some(rev) = lines.next() {
                let rev = rev.trim();
                metadata.insert("rev".to_string(), rev.to_string());
                if rev.len() >= 7 {
                    metadata.insert("shortRev".to_string(), rev[..7].to_string());
                }
            }
            if let Some(ct) = lines.next() {
                metadata.insert("lastModified".to_string(), ct.trim().to_string());
            }
            if let Some(ci) = lines.next() {
                metadata.insert("lastModifiedDate".to_string(), ci.trim().to_string());
            }
        }

        // Remove `.git` before ingesting into castore (matches Nix fetchGit semantics).
        let dot_git = tmp_dir.join(".git");
        if dot_git.exists() {
            let _ = std::fs::remove_dir_all(&dot_git);
        }

        let services = self.sessions.services();
        let node = ingest_path(
            services.blob_engine.clone(),
            services.directory_service.clone(),
            &tmp_dir,
            None::<&ReferenceScanner<Vec<u8>>>,
        )
        .await
        .map_err(|e| Status::internal(format!("failed to ingest git tree: {e}")))?;

        let info = self
            .persist_node_as_ca(name, node, git.expected_nar_hash.as_ref())
            .await?;

        self.emit_event(OperationEvent {
            session_id: session_id.to_string(),
            store_path: info.store_path.clone(),
            stage: OperationStage::Completed as i32,
            cached: false,
            current: 1,
            total: 1,
            timestamp: None,
            message: "git fetch completed".to_string(),
        });

        Ok(FetchSourceResponse {
            store_path: info.store_path,
            deferred: false,
            metadata,
        })
    }

    async fn fetch_mercurial(
        &self,
        session_id: &str,
        name: &str,
        hg: quenix_proto::eval::v1::MercurialFetch,
    ) -> Result<FetchSourceResponse, Status> {
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| Status::invalid_argument("unknown session_id"))?;
        let (final_url, converted) = {
            let s = session.read();
            match evaluate_policy(&s.source_policies, PolicyKind::Url, &hg.url) {
                PolicyDecision::Allow => (hg.url.clone(), false),
                PolicyDecision::Deny { reason } => {
                    return Err(crate::errors::policy_denied(
                        PolicyKind::Url,
                        &hg.url,
                        &reason,
                    ));
                }
                PolicyDecision::Convert { new_identifier } => (new_identifier, true),
            }
        };

        self.emit_event(OperationEvent {
            session_id: session_id.to_string(),
            store_path: name.to_string(),
            stage: OperationStage::Fetching as i32,
            cached: false,
            current: 0,
            total: 1,
            timestamp: None,
            message: format!("fetching hg {}", redact_url(&final_url)),
        });

        let tmp_dir = std::env::temp_dir().join(format!("quenix-hg-{}", uuid::Uuid::new_v4()));
        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = CleanupDir(tmp_dir.clone());

        let mut clone_cmd = tokio::process::Command::new("hg");
        clone_cmd.arg("clone");
        if !hg.rev.is_empty() {
            clone_cmd.arg("--noupdate");
        }
        clone_cmd.arg("--").arg(&final_url).arg(&tmp_dir);

        let status = clone_cmd
            .status()
            .await
            .map_err(|e| Status::internal(format!("failed to invoke hg: {e}")))?;
        if !status.success() {
            let msg = format!(
                "hg clone failed with status {status} for {}",
                redact_url(&final_url)
            );
            self.emit_event(OperationEvent {
                session_id: session_id.to_string(),
                store_path: name.to_string(),
                stage: OperationStage::Failed as i32,
                cached: false,
                current: 0,
                total: 1,
                timestamp: None,
                message: msg.clone(),
            });
            return Err(Status::internal(msg));
        }

        if !hg.rev.is_empty() {
            let upd_status = tokio::process::Command::new("hg")
                .args(["-R", &tmp_dir.to_string_lossy(), "update", &hg.rev])
                .status()
                .await
                .map_err(|e| Status::internal(format!("failed to invoke hg update: {e}")))?;
            if !upd_status.success() {
                let msg = format!(
                    "hg update {} failed with status {upd_status}",
                    hg.rev
                );
                self.emit_event(OperationEvent {
                    session_id: session_id.to_string(),
                    store_path: name.to_string(),
                    stage: OperationStage::Failed as i32,
                    cached: false,
                    current: 0,
                    total: 1,
                    timestamp: None,
                    message: msg.clone(),
                });
                return Err(Status::internal(msg));
            }
        }

        let mut metadata = HashMap::new();
        if converted {
            metadata.insert("policy_converted".to_string(), "true".to_string());
        }
        if let Ok(out) = tokio::process::Command::new("hg")
            .args([
                "-R",
                &tmp_dir.to_string_lossy(),
                "log",
                "-r",
                ".",
                "--template",
                "{node}\\n{rev}\\n{branch}\\n",
            ])
            .output()
            .await
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut lines = text.lines();
            if let Some(rev) = lines.next() {
                let rev = rev.trim();
                metadata.insert("rev".to_string(), rev.to_string());
                if rev.len() >= 12 {
                    metadata.insert("shortRev".to_string(), rev[..12].to_string());
                }
            }
            if let Some(rev_count) = lines.next() {
                metadata.insert("revCount".to_string(), rev_count.trim().to_string());
            }
            if let Some(branch) = lines.next() {
                metadata.insert("branch".to_string(), branch.trim().to_string());
            }
        }

        // Remove `.hg` before ingesting into castore (matches Nix fetchMercurial semantics).
        let dot_hg = tmp_dir.join(".hg");
        if dot_hg.exists() {
            let _ = std::fs::remove_dir_all(&dot_hg);
        }

        let services = self.sessions.services();
        let node = ingest_path(
            services.blob_engine.clone(),
            services.directory_service.clone(),
            &tmp_dir,
            None::<&ReferenceScanner<Vec<u8>>>,
        )
        .await
        .map_err(|e| Status::internal(format!("failed to ingest mercurial tree: {e}")))?;

        let info = self
            .persist_node_as_ca(name, node, hg.expected_nar_hash.as_ref())
            .await?;

        self.emit_event(OperationEvent {
            session_id: session_id.to_string(),
            store_path: info.store_path.clone(),
            stage: OperationStage::Completed as i32,
            cached: false,
            current: 1,
            total: 1,
            timestamp: None,
            message: "mercurial fetch completed".to_string(),
        });

        Ok(FetchSourceResponse {
            store_path: info.store_path,
            deferred: false,
            metadata,
        })
    }
}

#[tonic::async_trait]
impl EvalBridge for QuenixService {
    async fn ping(
        &self,
        _req: Request<quenix_proto::eval::v1::PingRequest>,
    ) -> Result<Response<quenix_proto::eval::v1::PongResponse>, Status> {
        Ok(Response::new(quenix_proto::eval::v1::PongResponse {
            server_info: Some(self.server_info()),
        }))
    }

    async fn create_session(
        &self,
        req: Request<CreateSessionRequest>,
    ) -> Result<Response<CreateSessionResponse>, Status> {
        let inner = req.into_inner();
        let pure = inner.pure;
        let session = self.sessions.create(inner);
        let s = session.read();

        let cwd_path = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let current_dir = Bytes::copy_from_slice(cwd_path.as_os_str().as_bytes());
        let nix_path = if pure {
            String::new()
        } else {
            let raw = std::env::var("NIX_PATH").unwrap_or_default();
            normalize_nix_path(&raw, &cwd_path)
        };
        let home_dir = if pure {
            Bytes::new()
        } else {
            std::env::var_os("HOME")
                .map(|h| Bytes::copy_from_slice(h.as_bytes()))
                .unwrap_or_default()
        };

        Ok(Response::new(CreateSessionResponse {
            session_id: s.session_id.clone(),
            store_dir: s.store_dir.clone(),
            current_time_unix: s.current_time_unix,
            capabilities: self.capabilities(),
            current_dir,
            nix_path,
            home_dir,
        }))
    }

    async fn close_session(
        &self,
        req: Request<CloseSessionRequest>,
    ) -> Result<Response<CloseSessionResponse>, Status> {
        self.sessions.close(&req.into_inner().session_id);
        Ok(Response::new(CloseSessionResponse {}))
    }

    async fn path_exists(
        &self,
        req: Request<PathRequest>,
    ) -> Result<Response<PathExistsResponse>, Status> {
        let r = req.into_inner();
        let raw_str = String::from_utf8_lossy(&r.path);
        if raw_str == COREPKGS_FETCHURL_PATH || self.sessions.find_store_file(&raw_str).is_some() {
            return Ok(Response::new(PathExistsResponse { exists: true }));
        }
        if let Some(_) = self
            .resolve_store_node(&r.session_id, &raw_str, r.realize_if_needed)
            .await?
        {
            return Ok(Response::new(PathExistsResponse { exists: true }));
        }
        let (path, _) = self.validate_session_path(&r.session_id, &r.path, PolicyKind::FsRead)?;
        Ok(Response::new(PathExistsResponse {
            exists: path.try_exists().unwrap_or(false),
        }))
    }

    async fn stat_file(
        &self,
        req: Request<PathRequest>,
    ) -> Result<Response<StatFileResponse>, Status> {
        let r = req.into_inner();
        let raw_str = String::from_utf8_lossy(&r.path);
        if raw_str == COREPKGS_FETCHURL_PATH {
            return Ok(Response::new(StatFileResponse {
                exists: true,
                meta: Some(FileMeta {
                    file_type: ProtoFileType::Regular as i32,
                    size: COREPKGS_FETCHURL_NIX.len() as u64,
                    executable: false,
                }),
            }));
        }
        if let Some(data) = self.sessions.find_store_file(&raw_str) {
            return Ok(Response::new(StatFileResponse {
                exists: true,
                meta: Some(FileMeta {
                    file_type: ProtoFileType::Regular as i32,
                    size: data.len() as u64,
                    executable: false,
                }),
            }));
        }
        if let Some(node) = self
            .resolve_store_node(&r.session_id, &raw_str, r.realize_if_needed)
            .await?
        {
            let meta = node_to_file_meta(&node);
            return Ok(Response::new(StatFileResponse {
                exists: true,
                meta: Some(meta),
            }));
        }
        let (path, _) = self.validate_session_path(&r.session_id, &r.path, PolicyKind::FsRead)?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                let ft = std_to_proto_file_type(meta.file_type());
                #[cfg(unix)]
                let executable = {
                    use std::os::unix::fs::PermissionsExt;
                    meta.permissions().mode() & 0o111 != 0
                };
                #[cfg(not(unix))]
                let executable = false;
                Ok(Response::new(StatFileResponse {
                    exists: true,
                    meta: Some(FileMeta {
                        file_type: ft as i32,
                        size: meta.len(),
                        executable,
                    }),
                }))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Response::new(StatFileResponse {
                exists: false,
                meta: None,
            })),
            Err(e) => Err(Status::internal(e.to_string())),
        }
    }

    async fn read_dir(
        &self,
        req: Request<PathRequest>,
    ) -> Result<Response<ReadDirResponse>, Status> {
        let r = req.into_inner();
        let raw_str = String::from_utf8_lossy(&r.path);
        if let Some(node) = self
            .resolve_store_node(&r.session_id, &raw_str, r.realize_if_needed)
            .await?
        {
            let Node::Directory { digest, .. } = node else {
                return Err(Status::invalid_argument(format!("{raw_str} is not a directory")));
            };
            let dir = self
                .sessions
                .services()
                .directory_service
                .get(&digest)
                .await
                .map_err(|e| Status::internal(e.to_string()))?
                .ok_or_else(|| Status::not_found(format!("missing directory {digest}")))?;
            let entries = dir
                .nodes()
                .map(|(name, child)| DirEntry {
                    name: Bytes::copy_from_slice(name.as_ref()),
                    file_type: node_to_file_meta(child).file_type,
                })
                .collect();
            return Ok(Response::new(ReadDirResponse { entries }));
        }

        let (path, _) = self.validate_session_path(&r.session_id, &r.path, PolicyKind::FsRead)?;
        let iter = std::fs::read_dir(&path)
            .map_err(|e| Status::not_found(format!("{}: {e}", path.display())))?;
        let mut entries = Vec::new();
        for entry in iter {
            let entry = entry.map_err(|e| Status::internal(e.to_string()))?;
            let ft = entry
                .file_type()
                .map(std_to_proto_file_type)
                .unwrap_or(ProtoFileType::Unknown);
            entries.push(DirEntry {
                name: Bytes::copy_from_slice(entry.file_name().as_bytes()),
                file_type: ft as i32,
            });
        }
        Ok(Response::new(ReadDirResponse { entries }))
    }

    type OpenFileStream = BoxStream<FileChunk>;

    async fn open_file(
        &self,
        req: Request<OpenFileRequest>,
    ) -> Result<Response<Self::OpenFileStream>, Status> {
        let r = req.into_inner();
        let raw_str = String::from_utf8_lossy(&r.path);
        let mem_bytes = if raw_str == COREPKGS_FETCHURL_PATH {
            Some(Bytes::from_static(COREPKGS_FETCHURL_NIX))
        } else {
            self.sessions.find_store_file(&raw_str)
        };
        if let Some(data) = mem_bytes {
            let start = (r.offset as usize).min(data.len());
            let end = if r.length == 0 {
                data.len()
            } else {
                start.saturating_add(r.length as usize).min(data.len())
            };
            let slice = data.slice(start..end);
            let (tx, rx) = mpsc::channel(1);
            let _ = tx.send(Ok(FileChunk { data: slice })).await;
            return Ok(Response::new(Box::pin(ReceiverStream::new(rx))));
        }

        if let Some(node) = self
            .resolve_store_node(&r.session_id, &raw_str, r.realize_if_needed)
            .await?
        {
            let Node::File { digest, size, .. } = node else {
                return Err(Status::invalid_argument(format!("{raw_str} is not a regular file")));
            };
            let reader = self
                .sessions
                .services()
                .blob_engine
                .open_read(&digest, Some(size))
                .await
                .map_err(|e| Status::internal(e.to_string()))?
                .ok_or_else(|| Status::not_found(format!("missing blob {digest}")))?;
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                let mut reader = reader;
                let mut offset = r.offset;
                let mut remaining = if r.length == 0 { u64::MAX } else { r.length };
                let mut buf = vec![0u8; 64 * 1024];
                while offset > 0 {
                    let skip = buf.len().min(offset as usize);
                    match reader.read(&mut buf[..skip]).await {
                        Ok(0) => return,
                        Ok(n) => offset -= n as u64,
                        Err(e) => {
                            let _ = tx.send(Err(Status::internal(e.to_string()))).await;
                            return;
                        }
                    }
                }
                while remaining > 0 {
                    let to_read = buf.len().min(remaining as usize);
                    match reader.read(&mut buf[..to_read]).await {
                        Ok(0) => break,
                        Ok(n) => {
                            remaining -= n as u64;
                            if tx
                                .send(Ok(FileChunk {
                                    data: Bytes::copy_from_slice(&buf[..n]),
                                }))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(Status::internal(e.to_string()))).await;
                            break;
                        }
                    }
                }
            });
            return Ok(Response::new(Box::pin(ReceiverStream::new(rx))));
        }

        let (path, _) = self.validate_session_path(&r.session_id, &r.path, PolicyKind::FsRead)?;
        let mut file = std::fs::File::open(&path)
            .map_err(|e| Status::not_found(format!("{}: {e}", path.display())))?;

        let (tx, rx) = mpsc::channel(8);
        tokio::task::spawn_blocking(move || {
            use std::io::{Seek, SeekFrom};
            if r.offset > 0 {
                if let Err(e) = file.seek(SeekFrom::Start(r.offset)) {
                    let _ = tx.blocking_send(Err(Status::internal(e.to_string())));
                    return;
                }
            }
            let mut remaining = if r.length == 0 { u64::MAX } else { r.length };
            let mut buf = vec![0u8; 64 * 1024];
            while remaining > 0 {
                let to_read = buf.len().min(remaining as usize);
                match file.read(&mut buf[..to_read]) {
                    Ok(0) => break,
                    Ok(n) => {
                        remaining -= n as u64;
                        if tx
                            .blocking_send(Ok(FileChunk {
                                data: Bytes::copy_from_slice(&buf[..n]),
                            }))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.blocking_send(Err(Status::internal(e.to_string())));
                        break;
                    }
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn hash_file(
        &self,
        req: Request<HashFileRequest>,
    ) -> Result<Response<HashFileResponse>, Status> {
        let r = req.into_inner();
        let algo = HashAlgo::try_from(r.algo).unwrap_or(HashAlgo::Unspecified);
        let raw_str = String::from_utf8_lossy(&r.path);
        let mem_bytes = if raw_str == COREPKGS_FETCHURL_PATH {
            Some(Bytes::from_static(COREPKGS_FETCHURL_NIX))
        } else {
            self.sessions.find_store_file(&raw_str)
        };
        if let Some(data) = mem_bytes {
            let raw = hash_file_bytes(algo, &mut data.as_ref())?;
            return Ok(Response::new(HashFileResponse {
                digest: Some(HashDigest {
                    algo: algo as i32,
                    format: Some(hash_digest::Format::Raw(raw)),
                }),
            }));
        }
        if let Some(node) = self
            .resolve_store_node(&r.session_id, &raw_str, r.realize_if_needed)
            .await?
        {
            let Node::File { digest, size, .. } = node else {
                return Err(Status::invalid_argument(format!("{raw_str} is not a regular file")));
            };
            let mut reader = self
                .sessions
                .services()
                .blob_engine
                .open_read(&digest, Some(size))
                .await
                .map_err(|e| Status::internal(e.to_string()))?
                .ok_or_else(|| Status::not_found(format!("missing blob {digest}")))?;
            let raw = hash_async_reader(algo, &mut reader).await?;
            return Ok(Response::new(HashFileResponse {
                digest: Some(HashDigest {
                    algo: algo as i32,
                    format: Some(hash_digest::Format::Raw(raw)),
                }),
            }));
        }

        let (path, _) = self.validate_session_path(&r.session_id, &r.path, PolicyKind::FsRead)?;
        let mut file = std::fs::File::open(&path)
            .map_err(|e| Status::not_found(format!("{}: {e}", path.display())))?;
        let raw = hash_file_bytes(algo, &mut file)?;
        Ok(Response::new(HashFileResponse {
            digest: Some(HashDigest {
                algo: algo as i32,
                format: Some(hash_digest::Format::Raw(raw)),
            }),
        }))
    }

    async fn canonicalize_path(
        &self,
        req: Request<PathRequest>,
    ) -> Result<Response<CanonicalizePathResponse>, Status> {
        let r = req.into_inner();
        let raw_str = String::from_utf8_lossy(&r.path);
        if raw_str == COREPKGS_FETCHURL_PATH || self.sessions.find_store_file(&raw_str).is_some() {
            return Ok(Response::new(CanonicalizePathResponse {
                canonical_path: r.path,
            }));
        }
        if self
            .resolve_store_node(&r.session_id, &raw_str, r.realize_if_needed)
            .await?
            .is_some()
        {
            return Ok(Response::new(CanonicalizePathResponse {
                canonical_path: r.path,
            }));
        }
        let (path, _) = self.validate_session_path(&r.session_id, &r.path, PolicyKind::FsRead)?;
        let canon = std::fs::canonicalize(&path)
            .map_err(|e| Status::not_found(format!("{}: {e}", path.display())))?;
        Ok(Response::new(CanonicalizePathResponse {
            canonical_path: Bytes::copy_from_slice(canon.as_os_str().as_bytes()),
        }))
    }

    async fn get_env(
        &self,
        req: Request<GetEnvRequest>,
    ) -> Result<Response<GetEnvResponse>, Status> {
        let r = req.into_inner();
        let session = self
            .sessions
            .get(&r.session_id)
            .ok_or_else(|| Status::invalid_argument("unknown session_id"))?;
        let s = session.read();
        if s.pure {
            return Ok(Response::new(GetEnvResponse {
                found: false,
                value: Bytes::new(),
            }));
        }
        let key_str = String::from_utf8_lossy(&r.key);
        if let PolicyDecision::Deny { reason } =
            evaluate_policy(&s.source_policies, PolicyKind::Env, &key_str)
        {
            return Err(crate::errors::policy_denied(
                PolicyKind::Env,
                &key_str,
                &reason,
            ));
        }
        let key_os = std::ffi::OsStr::from_bytes(&r.key);
        match std::env::var_os(key_os) {
            Some(val) => Ok(Response::new(GetEnvResponse {
                found: true,
                value: Bytes::copy_from_slice(val.as_bytes()),
            })),
            None => Ok(Response::new(GetEnvResponse {
                found: false,
                value: Bytes::new(),
            })),
        }
    }

    async fn import_path(
        &self,
        req: Request<ImportPathRequest>,
    ) -> Result<Response<StorePathInfo>, Status> {
        let r = req.into_inner();
        let (path, _) = self.validate_session_path(&r.session_id, &r.path, PolicyKind::FsImport)?;
        let name = if r.name.is_empty() {
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "source".to_string())
        } else {
            String::from_utf8_lossy(&r.name).to_string()
        };

        let raw_str = path.to_string_lossy();
        if let Some(node) = self
            .resolve_store_node(&r.session_id, &raw_str, false)
            .await?
        {
            if r.recursive {
                let info = self
                    .persist_node_as_ca(&name, node, r.expected_hash.as_ref())
                    .await?;
                return Ok(Response::new(info));
            }
            if let Node::File { digest, size, .. } = node {
                let services = self.sessions.services();
                let reader = services
                    .blob_engine
                    .open_read(&digest, Some(size))
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?
                    .ok_or_else(|| Status::not_found(format!("missing blob {digest}")))?;
                let mut reader = tokio::io::BufReader::new(reader);
                let exp_nix = r.expected_hash.as_ref().map(proto_to_nix_hash).transpose()?;
                let algo = exp_nix
                    .as_ref()
                    .map(NixHash::algo)
                    .unwrap_or(nix_compat::nixhash::HashAlgo::Sha256);
                let mut sink = tokio::io::sink();
                let (_, actual_hash) =
                    nix_compat::nixhash::copy_buf_hashed(&mut reader, &mut sink, algo)
                        .await
                        .map_err(|e| {
                            Status::internal(format!("failed to hash {raw_str}: {e}"))
                        })?;
                if let Some(exp_hash) = exp_nix
                    && exp_hash != actual_hash
                {
                    return Err(crate::errors::hash_mismatch(
                        &name,
                        r.expected_hash.clone(),
                        Some(nix_hash_to_proto(&actual_hash)),
                    ));
                }
                let sp_name = StorePathName::from_str(&name).map_err(|e| {
                    Status::invalid_argument(format!("invalid store path name '{name}': {e}"))
                })?;
                let ca_hash = CAHash::Flat(actual_hash);
                let store_path =
                    build_ca_path(sp_name, false, &ca_hash.hash(), [], false).to_owned();
                let node = Node::File {
                    digest,
                    size,
                    executable: false,
                };
                let (nar_size, nar_sha256) = services
                    .nar_calculation_service
                    .calculate_nar(&node)
                    .await
                    .map_err(|e| Status::internal(format!("failed to calculate NAR: {e}")))?;
                let path_info = PathInfo {
                    store_path: store_path.clone(),
                    node,
                    references: vec![],
                    nar_size,
                    nar_sha256,
                    signatures: vec![],
                    deriver: None,
                    ca: Some(ca_hash),
                };
                services
                    .path_info_service
                    .put(path_info)
                    .await
                    .map_err(|e| Status::internal(format!("failed to persist PathInfo: {e}")))?;
                return Ok(Response::new(StorePathInfo {
                    store_path: store_path.to_absolute_path(),
                    nar_sha256: Bytes::copy_from_slice(&nar_sha256),
                    nar_size,
                    references: Vec::new(),
                    deriver: String::new(),
                }));
            }
        }

        if !r.recursive {
            let info = self
                .persist_flat_file_as_ca(&name, &path, r.expected_hash.as_ref())
                .await?;
            return Ok(Response::new(info));
        }

        let services = self.sessions.services();
        if r.expected_hash.is_none() {
            let sp_name = StorePathName::from_str(&name).map_err(|e| {
                Status::invalid_argument(format!("invalid store path name '{name}': {e}"))
            })?;
            let path_info = import_path_as_nar_ca(
                &path,
                sp_name,
                services.blob_engine.clone(),
                services.directory_service.clone(),
                services.path_info_service.clone(),
                services.nar_calculation_service.clone(),
            )
            .await
            .map_err(|e| Status::internal(format!("failed to ingest {}: {e}", path.display())))?;
            return Ok(Response::new(StorePathInfo {
                store_path: path_info.store_path.to_absolute_path(),
                nar_sha256: Bytes::copy_from_slice(&path_info.nar_sha256),
                nar_size: path_info.nar_size,
                references: Vec::new(),
                deriver: String::new(),
            }));
        }

        let node = ingest_path(
            services.blob_engine.clone(),
            services.directory_service.clone(),
            &path,
            None::<&ReferenceScanner<Vec<u8>>>,
        )
        .await
        .map_err(|e| Status::internal(format!("failed to ingest {}: {e}", path.display())))?;

        let info = self
            .persist_node_as_ca(&name, node, r.expected_hash.as_ref())
            .await?;
        Ok(Response::new(info))
    }

    async fn write_text_to_store(
        &self,
        req: Request<WriteTextToStoreRequest>,
    ) -> Result<Response<StorePathInfo>, Status> {
        let r = req.into_inner();
        let session = self
            .sessions
            .get(&r.session_id)
            .ok_or_else(|| Status::invalid_argument("unknown session_id"))?;
        let name = String::from_utf8_lossy(&r.name).to_string();
        let refs: BTreeSet<StorePath> = r
            .references
            .iter()
            .filter_map(|p| StorePath::from_absolute_path(p.as_bytes()).ok())
            .collect();
        let sp_name = StorePathName::from_str(&name)
            .map_err(|e| Status::invalid_argument(format!("invalid store path name: {e}")))?;
        let content_digest: [u8; 32] = Sha256::digest(&r.content).into();
        let store_path = build_text_path_from_content_digest(
            sp_name,
            content_digest,
            refs.iter().map(|p| p.as_ref()),
        )
        .to_owned();
        let store_path_abs = store_path.to_absolute_path();

        let services = self.sessions.services();
        let mut writer = services.blob_engine.open_write().await;
        writer
            .write_all(&r.content)
            .await
            .map_err(|e| Status::internal(format!("blob write failed: {e}")))?;
        let digest = writer
            .close()
            .await
            .map_err(|e| Status::internal(format!("blob close failed: {e}")))?;
        let node = Node::File {
            digest,
            size: r.content.len() as u64,
            executable: false,
        };
        let (nar_size, nar_sha256) = services
            .nar_calculation_service
            .calculate_nar(&node)
            .await
            .map_err(|e| Status::internal(format!("NAR calculation failed: {e}")))?;

        let path_info = PathInfo {
            store_path,
            node,
            references: refs.into_iter().collect(),
            nar_size,
            nar_sha256,
            signatures: vec![],
            deriver: None,
            ca: Some(CAHash::Text(content_digest)),
        };
        services
            .path_info_service
            .put(path_info)
            .await
            .map_err(|e| Status::internal(format!("failed to persist PathInfo: {e}")))?;

        session
            .write()
            .store_files
            .insert(store_path_abs.clone(), r.content);

        Ok(Response::new(StorePathInfo {
            store_path: store_path_abs,
            nar_sha256: Bytes::copy_from_slice(&nar_sha256),
            nar_size,
            references: r.references,
            deriver: String::new(),
        }))
    }

    type IngestFilteredPathStream = BoxStream<FilteredIngestServerMessage>;

    async fn ingest_filtered_path(
        &self,
        req: Request<Streaming<FilteredIngestClientMessage>>,
    ) -> Result<Response<Self::IngestFilteredPathStream>, Status> {
        let mut in_stream = req.into_inner();
        let first = in_stream
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("expected StartFilteredIngest"))?;
        let start = match first.kind {
            Some(filtered_ingest_client_message::Kind::Start(s)) => s,
            _ => return Err(Status::invalid_argument("first message must be Start")),
        };

        let (root_path, _) =
            self.validate_session_path(&start.session_id, &start.path, PolicyKind::FsImport)?;
        let name = if start.name.is_empty() {
            root_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "source".to_string())
        } else {
            String::from_utf8_lossy(&start.name).to_string()
        };

        if !start.recursive {
            let info = self
                .persist_flat_file_as_ca(&name, &root_path, start.expected_hash.as_ref())
                .await?;
            let (tx, rx) = mpsc::channel(1);
            let _ = tx
                .send(Ok(FilteredIngestServerMessage {
                    kind: Some(filtered_ingest_server_message::Kind::Result(info)),
                }))
                .await;
            return Ok(Response::new(Box::pin(ReceiverStream::new(rx))));
        }

        let svc = self.clone();
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let next_id = AtomicU64::new(1);
            let services = svc.sessions.services();
            let prefix = root_path.parent().unwrap_or_else(|| Path::new(""));
            let mut entries = Vec::new();

            let mut it = WalkDir::new(&root_path)
                .follow_links(false)
                .follow_root_links(false)
                .contents_first(false)
                .sort_by_file_name()
                .into_iter();

            while let Some(entry_res) = it.next() {
                let entry = match entry_res {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                if start.has_filter && entry.path() != root_path {
                    let qid = next_id.fetch_add(1, Ordering::Relaxed);
                    let ft = std_to_proto_file_type(entry.file_type());
                    let query = FilteredIngestServerMessage {
                        kind: Some(filtered_ingest_server_message::Kind::Query(FilterQuery {
                            query_id: qid,
                            path: Bytes::copy_from_slice(entry.path().as_os_str().as_bytes()),
                            file_type: ft as i32,
                        })),
                    };
                    if tx.send(Ok(query)).await.is_err() {
                        return;
                    }
                    match in_stream.message().await {
                        Ok(Some(msg)) => match msg.kind {
                            Some(filtered_ingest_client_message::Kind::Decision(d)) if !d.keep => {
                                if entry.file_type().is_dir() {
                                    it.skip_current_dir();
                                }
                                continue;
                            }
                            Some(filtered_ingest_client_message::Kind::Decision(_)) => {}
                            _ => {
                                let _ = tx
                                    .send(Err(Status::invalid_argument("expected FilterDecision")))
                                    .await;
                                return;
                            }
                        },
                        Ok(None) => return,
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                    }
                }
                entries.push(entry);
            }

            // `ingest_entries` expects entries in contents-first order.
            entries.reverse();
            let blob_engine = services.blob_engine.clone();
            let ing_stream = futures::stream::iter(entries)
                .then(move |de| {
                    let be = blob_engine.clone();
                    async move {
                        dir_entry_to_ingestion_entry(
                            be,
                            &de,
                            prefix,
                            None::<&ReferenceScanner<Vec<u8>>>,
                        )
                        .await
                    }
                })
                .boxed();

            let root_node = match ingest_entries(services.directory_service.clone(), ing_stream).await
            {
                Ok(n) => n,
                Err(e) => {
                    let _ = tx
                        .send(Err(Status::internal(format!(
                            "filtered ingestion failed: {e}"
                        ))))
                        .await;
                    return;
                }
            };

            match svc
                .persist_node_as_ca(&name, root_node, start.expected_hash.as_ref())
                .await
            {
                Ok(info) => {
                    let _ = tx
                        .send(Ok(FilteredIngestServerMessage {
                            kind: Some(filtered_ingest_server_message::Kind::Result(info)),
                        }))
                        .await;
                }
                Err(status) => {
                    let _ = tx.send(Err(status)).await;
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn fetch_source(
        &self,
        req: Request<FetchSourceRequest>,
    ) -> Result<Response<FetchSourceResponse>, Status> {
        let r = req.into_inner();
        let session = self
            .sessions
            .get(&r.session_id)
            .ok_or_else(|| Status::invalid_argument("unknown session_id"))?;
        let name_str = if r.name.is_empty() {
            "source".to_string()
        } else {
            r.name
        };
        let sp_name = StorePathName::from_str(&name_str)
            .map_err(|e| Status::invalid_argument(format!("invalid store path name: {e}")))?;

        let (kind, raw_url, fetch_builder) = match r.source {
            Some(fetch_source_request::Source::Url(u)) => {
                let exp_hash = u.expected_hash.as_ref().map(proto_to_nix_hash).transpose()?;
                (PolicyKind::Url, u.url, FetchSpec::Url(exp_hash))
            }
            Some(fetch_source_request::Source::Tarball(t)) => {
                let exp_sha256 = t
                    .expected_nar_hash
                    .as_ref()
                    .map(proto_to_sha256_bytes)
                    .transpose()?;
                (PolicyKind::Tarball, t.url, FetchSpec::Tarball(exp_sha256))
            }
            Some(fetch_source_request::Source::Nar(n)) => {
                let hash = n
                    .expected_nar_hash
                    .as_ref()
                    .ok_or_else(|| Status::invalid_argument("NarFetch requires expected_nar_hash"))?;
                let nix_hash = proto_to_nix_hash(hash)?;
                (PolicyKind::Url, n.url, FetchSpec::Nar(nix_hash))
            }
            Some(fetch_source_request::Source::Executable(e)) => {
                let hash = e.expected_nar_hash.as_ref().ok_or_else(|| {
                    Status::invalid_argument("ExecutableFetch requires expected_nar_hash")
                })?;
                let nix_hash = proto_to_nix_hash(hash)?;
                (PolicyKind::Url, e.url, FetchSpec::Executable(nix_hash))
            }
            Some(fetch_source_request::Source::Git(g)) => {
                return Ok(Response::new(
                    self.fetch_git(&r.session_id, &name_str, g).await?,
                ));
            }
            Some(fetch_source_request::Source::Mercurial(hg)) => {
                return Ok(Response::new(
                    self.fetch_mercurial(&r.session_id, &name_str, hg).await?,
                ));
            }
            None => return Err(Status::invalid_argument("missing fetch source")),
        };

        let (final_url_str, converted, hashed_mirrors, scheduler) = {
            let s = session.read();
            let (final_url, converted) = match evaluate_policy(&s.source_policies, kind, &raw_url) {
                PolicyDecision::Allow => (raw_url, false),
                PolicyDecision::Deny { reason } => {
                    return Err(crate::errors::policy_denied(kind, &raw_url, &reason));
                }
                PolicyDecision::Convert { new_identifier } => (new_identifier, true),
            };
            (final_url, converted, s.hashed_mirrors.clone(), s.scheduler.clone())
        };

        let parsed_url = Url::parse(&final_url_str)
            .map_err(|e| Status::invalid_argument(format!("invalid URL: {e}")))?;

        let fetch = match fetch_builder {
            FetchSpec::Url(exp_hash) => Fetch::URL {
                url: parsed_url,
                exp_hash,
            },
            FetchSpec::Tarball(exp_nar_sha256) => Fetch::Tarball {
                url: parsed_url,
                exp_nar_sha256,
            },
            FetchSpec::Nar(hash) => Fetch::NAR {
                url: parsed_url,
                hash,
            },
            FetchSpec::Executable(hash) => Fetch::Executable {
                url: parsed_url,
                hash,
            },
        };

        let mut metadata = HashMap::new();
        if converted {
            metadata.insert("policy_converted".to_string(), "true".to_string());
        }
        if !hashed_mirrors.is_empty() {
            metadata.insert("hashed_mirrors".to_string(), hashed_mirrors.join(","));
        }

        // Lazy registration when expected hash is known upfront.
        if r.allow_lazy {
            if let Some(sp) = fetch.store_path(sp_name) {
                let sp_abs = sp.to_absolute_path();
                scheduler.known_paths.write().add_fetch(fetch, sp_name);
                session
                    .write()
                    .known_fetches
                    .insert(sp_abs.clone(), redact_url(&final_url_str));
                return Ok(Response::new(FetchSourceResponse {
                    store_path: sp_abs,
                    deferred: true,
                    metadata,
                }));
            }
        }

        // Eager fetch and persist via `snix-build-glue`'s `Fetcher`.
        self.emit_event(OperationEvent {
            session_id: r.session_id.clone(),
            store_path: name_str.clone(),
            stage: OperationStage::Fetching as i32,
            cached: false,
            current: 0,
            total: 1,
            timestamp: None,
            message: format!("fetching {}", redact_url(&final_url_str)),
        });

        match scheduler.fetcher.ingest_and_persist(sp_name, fetch).await {
            Ok((sp, _path_info)) => {
                let sp_abs = sp.to_absolute_path();
                self.emit_event(OperationEvent {
                    session_id: r.session_id,
                    store_path: sp_abs.clone(),
                    stage: OperationStage::Completed as i32,
                    cached: false,
                    current: 1,
                    total: 1,
                    timestamp: None,
                    message: "fetch completed".to_string(),
                });
                Ok(Response::new(FetchSourceResponse {
                    store_path: sp_abs,
                    deferred: false,
                    metadata,
                }))
            }
            Err(FetcherError::HashMismatch(boxed)) => {
                let (url, expected, actual) = *boxed;
                Err(crate::errors::hash_mismatch(
                    url.as_str(),
                    Some(nix_hash_to_proto(&expected)),
                    Some(nix_hash_to_proto(&actual)),
                ))
            }
            Err(e) => Err(Status::internal(format!("fetch failed: {e}"))),
        }
    }

    async fn register_derivation(
        &self,
        req: Request<RegisterDerivationRequest>,
    ) -> Result<Response<RegisterDerivationResponse>, Status> {
        let r = req.into_inner();
        let session = self
            .sessions
            .get(&r.session_id)
            .ok_or_else(|| Status::invalid_argument("unknown session_id"))?;
        let (store_dir, scheduler) = {
            let s = session.read();
            if let PolicyDecision::Deny { reason } =
                evaluate_policy(&s.source_policies, PolicyKind::Derivation, &r.name)
            {
                return Err(crate::errors::policy_denied(
                    PolicyKind::Derivation,
                    &r.name,
                    &reason,
                ));
            }
            (s.store_dir.clone(), s.scheduler.clone())
        };

        // Parse and register real ATerm derivation into `BuildScheduler::known_paths`.
        let (drv_path, outputs, hdm_opt) = if let Ok(unverified) =
            nix_compat::derivation::UnverifiedDerivation::from_aterm_bytes(&r.aterm_bytes)
        {
            let drv_name = StorePathName::from_str(&r.name)
                .map_err(|e| Status::invalid_argument(format!("invalid derivation name: {e}")))?;

            let mut outputs = HashMap::new();
            for (out_name, sp) in unverified.outputs().iter() {
                outputs.insert(out_name.to_string(), sp.to_absolute_path());
            }

            let drv_sp = unverified
                .calculate_derivation_path(drv_name)
                .map_err(|e| Status::invalid_argument(format!("invalid derivation: {e}")))?;

            let hdm = {
                let s = session.read();
                unverified
                    .hash_derivation_modulo(nix_compat::derivation::lookup_fn(|p| {
                        s.known_hdm.get(&p.to_absolute_path()).copied()
                    }))
                    .ok()
            };

            if let Err(e) = scheduler
                .known_paths
                .write()
                .add_derivation(drv_name, unverified.into_parts().0)
            {
                tracing::warn!(drv = %r.name, error = %e, "could not verify derivation in KnownPaths yet");
            }

            (drv_sp.to_absolute_path(), outputs, hdm)
        } else {
            // Backwards-compatible fallback for non-ATerm test payloads.
            let digest = Sha256::digest(&r.aterm_bytes);
            let hash_prefix = &data_encoding::HEXLOWER.encode(&digest)[..32];
            let drv_path = format!("{store_dir}/{hash_prefix}-{}.drv", r.name);
            let out_path = format!("{store_dir}/{hash_prefix}-{}", r.name);
            let mut outputs = HashMap::new();
            outputs.insert("out".to_string(), out_path);
            (drv_path, outputs, None)
        };

        {
            let mut s = session.write();
            s.known_derivations.insert(drv_path.clone(), r.aterm_bytes);
            if let Some(hdm) = hdm_opt {
                s.known_hdm.insert(drv_path.clone(), hdm);
            }
        }

        Ok(Response::new(RegisterDerivationResponse { drv_path, outputs }))
    }

    type RealizeStorePathsStream = BoxStream<RealizeUpdate>;

    async fn realize_store_paths(
        &self,
        req: Request<RealizeStorePathsRequest>,
    ) -> Result<Response<Self::RealizeStorePathsStream>, Status> {
        let r = req.into_inner();
        let (scheduler, mut logs_rx) = {
            let session = self.sessions.get(&r.session_id).ok_or_else(|| {
                Status::invalid_argument(format!("unknown session_id: {}", r.session_id))
            })?;
            let s = session.read();
            (s.scheduler.clone(), s.logs_tx.subscribe())
        };
        let svc = self.clone();
        let concurrency = svc.sessions.services().max_concurrent_fetches.max(1);

        let (tx, rx) = mpsc::channel(64);
        let log_tx = tx.clone();
        let log_forwarder = tokio::spawn(async move {
            loop {
                match logs_rx.recv().await {
                    Ok(chunk) => {
                        if log_tx
                            .send(Ok(RealizeUpdate {
                                kind: Some(realize_update::Kind::Log(chunk)),
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        tokio::spawn(async move {
            struct AbortGuard(tokio::task::JoinHandle<()>);
            impl Drop for AbortGuard {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let _log_guard = AbortGuard(log_forwarder);

            let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let session_id = r.session_id.clone();
            let keep_going = r.keep_going;

            futures::stream::iter(r.store_paths)
                .map(|store_path_str| {
                    let svc = svc.clone();
                    let scheduler = scheduler.clone();
                    let tx = tx.clone();
                    let aborted = aborted.clone();
                    let session_id = session_id.clone();
                    async move {
                        if aborted.load(Ordering::Relaxed) {
                            return;
                        }
                        let queued = OperationEvent {
                            session_id: session_id.clone(),
                            store_path: store_path_str.clone(),
                            stage: OperationStage::Queued as i32,
                            cached: false,
                            current: 0,
                            total: 1,
                            timestamp: None,
                            message: "queued for realization".to_string(),
                        };
                        svc.emit_event(queued.clone());
                        if tx
                            .send(Ok(RealizeUpdate {
                                kind: Some(realize_update::Kind::Event(queued)),
                            }))
                            .await
                            .is_err()
                        {
                            aborted.store(true, Ordering::Relaxed);
                            return;
                        }

                        let sp = match svc.parse_store_path(&store_path_str) {
                            Some((p, _)) => p,
                            None => {
                                let _ = tx
                                    .send(Err(Status::invalid_argument(format!(
                                        "invalid store path '{store_path_str}'"
                                    ))))
                                    .await;
                                if !keep_going {
                                    aborted.store(true, Ordering::Relaxed);
                                }
                                return;
                            }
                        };

                        // Zero-copy fast path: if materializing directly into `store_dir` and the
                        // store path is already on disk, skip build/ingest/hashing/materialization.
                        let services = svc.sessions.services();
                        if let Some(dest_root) = &services.materialize_dir
                            && dest_root == Path::new(svc.store_dir.trim_end_matches('/'))
                        {
                            let disk_path = dest_root.join(sp.to_string());
                            if disk_path.exists() {
                                let cached_info = services
                                    .path_info_service
                                    .get(*sp.digest())
                                    .await
                                    .ok()
                                    .flatten();
                                let ev = OperationEvent {
                                    session_id: session_id.clone(),
                                    store_path: store_path_str.clone(),
                                    stage: OperationStage::Cached as i32,
                                    cached: true,
                                    current: 1,
                                    total: 1,
                                    timestamp: None,
                                    message: format!(
                                        "cache hit (on disk); materialized={}",
                                        disk_path.display()
                                    ),
                                };
                                svc.emit_event(ev.clone());
                                let _ = tx
                                    .send(Ok(RealizeUpdate {
                                        kind: Some(realize_update::Kind::Event(ev)),
                                    }))
                                    .await;
                                let completed = match cached_info {
                                    Some(info) => StorePathInfo {
                                        store_path: info.store_path.to_absolute_path(),
                                        nar_sha256: Bytes::copy_from_slice(&info.nar_sha256),
                                        nar_size: info.nar_size,
                                        references: info
                                            .references
                                            .iter()
                                            .map(|p| p.to_absolute_path())
                                            .collect(),
                                        deriver: info
                                            .deriver
                                            .map(|d| d.to_absolute_path())
                                            .unwrap_or_default(),
                                    },
                                    None => StorePathInfo {
                                        store_path: sp.to_absolute_path(),
                                        nar_sha256: Bytes::new(),
                                        nar_size: 0,
                                        references: Vec::new(),
                                        deriver: String::new(),
                                    },
                                };
                                if tx
                                    .send(Ok(RealizeUpdate {
                                        kind: Some(realize_update::Kind::Completed(completed)),
                                    }))
                                    .await
                                    .is_err()
                                {
                                    aborted.store(true, Ordering::Relaxed);
                                }
                                return;
                            }
                        }

                        let mut was_cached = scheduler
                            .path_info_service
                            .has(*sp.digest())
                            .await
                            .unwrap_or(false);

                        // Check existing `/nix/store` paths and configured binary caches BEFORE
                        // triggering local derivation builds.
                        let realize_res = if was_cached {
                            match scheduler.realize_store_path(&sp.as_ref()).await {
                                Ok(opt) => Ok(opt),
                                Err(e) => Err(e.to_string()),
                            }
                        } else {
                            match crate::substituter::substitute_or_adopt(
                                services,
                                &svc.store_dir,
                                &sp,
                            )
                            .await
                            {
                                Ok(Some(info)) => {
                                    was_cached = true;
                                    Ok(Some(info))
                                }
                                Ok(None) => scheduler
                                    .realize_store_path(&sp.as_ref())
                                    .await
                                    .map_err(|e| e.to_string()),
                                Err(sub_err) => {
                                    tracing::warn!(
                                        store_path = %store_path_str,
                                        error = %sub_err,
                                        "substituter failed; falling back to local build"
                                    );
                                    scheduler
                                        .realize_store_path(&sp.as_ref())
                                        .await
                                        .map_err(|build_err| {
                                            format!("{build_err}; substituter: {sub_err}")
                                        })
                                }
                            }
                        };

                        match realize_res {
                            Ok(Some(info)) => {
                                let mut message = if was_cached {
                                    "cache hit".to_string()
                                } else {
                                    "realized".to_string()
                                };
                                if let Some(dest_root) = &services.materialize_dir {
                                    match crate::substituter::materialize_closure(
                                        services, &info, dest_root,
                                    )
                                    .await
                                    {
                                        Ok(mat_path) => {
                                            message = format!(
                                                "{message}; materialized={}",
                                                mat_path.display()
                                            );
                                        }
                                        Err(e) => {
                                            tracing::warn!(
                                                store_path = %store_path_str,
                                                error = %e,
                                                "failed to materialize store path"
                                            );
                                        }
                                    }
                                }
                                let ev = OperationEvent {
                                    session_id: session_id.clone(),
                                    store_path: store_path_str.clone(),
                                    stage: if was_cached {
                                        OperationStage::Cached as i32
                                    } else {
                                        OperationStage::Completed as i32
                                    },
                                    cached: was_cached,
                                    current: 1,
                                    total: 1,
                                    timestamp: None,
                                    message,
                                };
                                svc.emit_event(ev.clone());
                                let _ = tx
                                    .send(Ok(RealizeUpdate {
                                        kind: Some(realize_update::Kind::Event(ev)),
                                    }))
                                    .await;
                                let done = RealizeUpdate {
                                    kind: Some(realize_update::Kind::Completed(StorePathInfo {
                                        store_path: info.store_path.to_absolute_path(),
                                        nar_sha256: Bytes::copy_from_slice(&info.nar_sha256),
                                        nar_size: info.nar_size,
                                        references: info
                                            .references
                                            .iter()
                                            .map(|p| p.to_absolute_path())
                                            .collect(),
                                        deriver: info
                                            .deriver
                                            .map(|d| d.to_absolute_path())
                                            .unwrap_or_default(),
                                    })),
                                };
                                if tx.send(Ok(done)).await.is_err() {
                                    aborted.store(true, Ordering::Relaxed);
                                }
                            }
                            Ok(None) => {
                                let ev = OperationEvent {
                                    session_id: session_id.clone(),
                                    store_path: store_path_str.clone(),
                                    stage: OperationStage::Failed as i32,
                                    cached: false,
                                    current: 0,
                                    total: 1,
                                    timestamp: None,
                                    message: "unknown store path".to_string(),
                                };
                                svc.emit_event(ev.clone());
                                let _ = tx
                                    .send(Ok(RealizeUpdate {
                                        kind: Some(realize_update::Kind::Event(ev)),
                                    }))
                                    .await;
                                if !keep_going {
                                    let _ = tx
                                        .send(Err(Status::not_found(format!(
                                            "unknown store path: {store_path_str}"
                                        ))))
                                        .await;
                                    aborted.store(true, Ordering::Relaxed);
                                }
                            }
                            Err(e) => {
                                let ev = OperationEvent {
                                    session_id: session_id.clone(),
                                    store_path: store_path_str.clone(),
                                    stage: OperationStage::Failed as i32,
                                    cached: false,
                                    current: 0,
                                    total: 1,
                                    timestamp: None,
                                    message: e.clone(),
                                };
                                svc.emit_event(ev.clone());
                                let _ = tx
                                    .send(Ok(RealizeUpdate {
                                        kind: Some(realize_update::Kind::Event(ev)),
                                    }))
                                    .await;
                                if !keep_going {
                                    let _ = tx
                                        .send(Err(crate::errors::build_failed(
                                            &store_path_str,
                                            quenix_proto::common::v1::build_failed_error::Cause::Other(e),
                                        )))
                                        .await;
                                    aborted.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                })
                .buffer_unordered(concurrency)
                .for_each(|()| async {})
                .await;
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn emit_warning(
        &self,
        req: Request<EmitWarningRequest>,
    ) -> Result<Response<EmitWarningResponse>, Status> {
        let r = req.into_inner();
        tracing::warn!(session_id = %r.session_id, kind = %r.kind, "{}", r.message);
        Ok(Response::new(EmitWarningResponse {}))
    }
}

#[tonic::async_trait]
impl Control for QuenixService {
    async fn info(&self, _req: Request<InfoRequest>) -> Result<Response<InfoResponse>, Status> {
        Ok(Response::new(InfoResponse {
            server_info: Some(self.server_info()),
        }))
    }

    async fn disk_usage(
        &self,
        req: Request<DiskUsageRequest>,
    ) -> Result<Response<DiskUsageResponse>, Status> {
        let filters = req.into_inner().filters;
        let mut stream = self.sessions.services().path_info_service.list();
        let mut records = Vec::new();
        while let Some(item) = stream.next().await {
            if let Ok(info) = item {
                let sp = info.store_path.to_absolute_path();
                let in_use = self.sessions.is_rooted(&sp);
                let record_type = if info.deriver.is_some() {
                    "derivation-output".to_string()
                } else {
                    "source".to_string()
                };
                if !filters.is_empty()
                    && !filters.iter().any(|f| {
                        if let Some(v) = f.strip_prefix("in_use=") {
                            (v == "true" && in_use) || (v == "false" && !in_use)
                        } else if let Some(v) = f.strip_prefix("record_type=") {
                            record_type == v
                        } else {
                            sp.contains(f) || record_type.contains(f)
                        }
                    })
                {
                    continue;
                }
                records.push(UsageRecord {
                    in_use,
                    record_type,
                    store_path: sp,
                    size: info.nar_size,
                    created_at: None,
                    last_used_at: None,
                });
            }
        }
        Ok(Response::new(DiskUsageResponse { records }))
    }

    type PruneStream = BoxStream<UsageRecord>;

    async fn prune(
        &self,
        _req: Request<PruneRequest>,
    ) -> Result<Response<Self::PruneStream>, Status> {
        let svc = self.clone();
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let mut stream = svc.sessions.services().path_info_service.list();
            while let Some(item) = stream.next().await {
                if let Ok(info) = item {
                    let sp = info.store_path.to_absolute_path();
                    if !svc.sessions.is_rooted(&sp) {
                        let rec = UsageRecord {
                            store_path: sp,
                            size: info.nar_size,
                            in_use: false,
                            created_at: None,
                            last_used_at: None,
                            record_type: "prunable".to_string(),
                        };
                        if tx.send(Ok(rec)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn add_temp_root(
        &self,
        req: Request<RootRequest>,
    ) -> Result<Response<RootResponse>, Status> {
        self.sessions.add_temp_root(req.into_inner().store_path);
        Ok(Response::new(RootResponse {}))
    }

    async fn add_indirect_root(
        &self,
        req: Request<IndirectRootRequest>,
    ) -> Result<Response<RootResponse>, Status> {
        let r = req.into_inner();
        let link_path = PathBuf::from(&r.symlink_path);
        let rooted_key = std::fs::read_link(&link_path)
            .or_else(|_| std::fs::canonicalize(&link_path))
            .map(|target| target.to_string_lossy().to_string())
            .unwrap_or_else(|_| r.symlink_path.clone());
        self.sessions.add_indirect_root(rooted_key, link_path);
        Ok(Response::new(RootResponse {}))
    }

    type WatchStatusStream = BoxStream<OperationEvent>;

    async fn watch_status(
        &self,
        req: Request<WatchStatusRequest>,
    ) -> Result<Response<Self::WatchStatusStream>, Status> {
        let filter_session = req.into_inner().session_id;
        let mut rx_broadcast = self.events_tx.subscribe();
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(async move {
            loop {
                match rx_broadcast.recv().await {
                    Ok(ev) => {
                        if !filter_session.is_empty() && ev.session_id != filter_session {
                            continue;
                        }
                        if tx.send(Ok(ev)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn query_path_info(
        &self,
        req: Request<QueryPathInfoRequest>,
    ) -> Result<Response<QueryPathInfoResponse>, Status> {
        let raw_path = req.into_inner().store_path;
        let Some((sp, tail)) = self.parse_store_path(&raw_path) else {
            return Err(Status::invalid_argument(format!(
                "invalid store path '{raw_path}'"
            )));
        };
        if !tail.as_os_str().is_empty() {
            return Err(Status::invalid_argument(format!(
                "store path must not include a subpath: '{raw_path}'"
            )));
        }

        let services = self.sessions.services();
        let mut path_info = services
            .path_info_service
            .get(*sp.digest())
            .await
            .map_err(|e| Status::internal(format!("path_info lookup failed: {e}")))?;

        if path_info.is_none() {
            path_info = crate::substituter::adopt_local_store_path(services, &self.store_dir, &sp)
                .await
                .map_err(|e| Status::internal(format!("on-disk adoption failed: {e}")))?;
        }

        match path_info {
            Some(info) if info.store_path.name() == sp.name() => {
                Ok(Response::new(QueryPathInfoResponse {
                    found: true,
                    info: Some(path_info_to_valid_proto(info)),
                }))
            }
            _ => Ok(Response::new(QueryPathInfoResponse {
                found: false,
                info: None,
            })),
        }
    }

    async fn query_path_from_hash_part(
        &self,
        req: Request<QueryPathFromHashPartRequest>,
    ) -> Result<Response<QueryPathInfoResponse>, Status> {
        let r = req.into_inner();
        let digest: [u8; 20] = if !r.raw_digest.is_empty() {
            r.raw_digest
                .as_ref()
                .try_into()
                .map_err(|_| Status::invalid_argument("raw_digest must be 20 bytes"))?
        } else if !r.hash_part.is_empty() {
            nixbase32::decode_fixed(&r.hash_part).map_err(|e| {
                Status::invalid_argument(format!("invalid nixbase32 hash_part: {e}"))
            })?
        } else {
            return Err(Status::invalid_argument(
                "either hash_part or raw_digest must be provided",
            ));
        };

        let services = self.sessions.services();
        let mut path_info = services
            .path_info_service
            .get(digest)
            .await
            .map_err(|e| Status::internal(format!("path_info lookup failed: {e}")))?;

        if path_info.is_none()
            && let Some(sp) =
                crate::substituter::find_store_path_by_digest_on_disk(&self.store_dir, &digest)
        {
            path_info = crate::substituter::adopt_local_store_path(services, &self.store_dir, &sp)
                .await
                .map_err(|e| Status::internal(format!("on-disk adoption failed: {e}")))?;
        }

        match path_info {
            Some(info) => Ok(Response::new(QueryPathInfoResponse {
                found: true,
                info: Some(path_info_to_valid_proto(info)),
            })),
            None => Ok(Response::new(QueryPathInfoResponse {
                found: false,
                info: None,
            })),
        }
    }

    async fn add_to_store_nar(
        &self,
        req: Request<Streaming<AddToStoreNarRequest>>,
    ) -> Result<Response<AddToStoreNarResponse>, Status> {
        let mut in_stream = req.into_inner();
        let first = in_stream
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("expected AddToStoreNarHeader"))?;
        let header = match first.kind {
            Some(add_to_store_nar_request::Kind::Header(h)) => h,
            _ => {
                return Err(Status::invalid_argument(
                    "first message must be AddToStoreNarHeader",
                ));
            }
        };
        let info = header
            .info
            .ok_or_else(|| Status::invalid_argument("AddToStoreNarHeader missing info"))?;

        let (store_path, tail) = self
            .parse_store_path(&info.store_path)
            .ok_or_else(|| {
                Status::invalid_argument(format!("invalid store path '{}'", info.store_path))
            })?;
        if !tail.as_os_str().is_empty() {
            return Err(Status::invalid_argument(format!(
                "store path must not include a subpath: '{}'",
                info.store_path
            )));
        }

        let expected_nar_sha256: [u8; 32] = info
            .nar_sha256
            .as_ref()
            .try_into()
            .map_err(|_| Status::invalid_argument("nar_sha256 must be 32 bytes"))?;

        let mut references = Vec::with_capacity(info.references.len());
        for ref_str in &info.references {
            let (ref_sp, ref_tail) = self.parse_store_path(ref_str).ok_or_else(|| {
                Status::invalid_argument(format!("invalid reference store path '{ref_str}'"))
            })?;
            if !ref_tail.as_os_str().is_empty() {
                return Err(Status::invalid_argument(format!(
                    "reference store path must not include a subpath: '{ref_str}'"
                )));
            }
            references.push(ref_sp);
        }

        let deriver = if info.deriver.is_empty() {
            None
        } else {
            let (drv_sp, drv_tail) = self.parse_store_path(&info.deriver).ok_or_else(|| {
                Status::invalid_argument(format!("invalid deriver store path '{}'", info.deriver))
            })?;
            if !drv_tail.as_os_str().is_empty() {
                return Err(Status::invalid_argument(format!(
                    "deriver store path must not include a subpath: '{}'",
                    info.deriver
                )));
            }
            Some(drv_sp)
        };

        let mut signatures = Vec::with_capacity(info.signatures.len());
        for sig_str in &info.signatures {
            let sig = Signature::<String>::parse(sig_str).map_err(|e| {
                Status::invalid_argument(format!("invalid signature '{sig_str}': {e}"))
            })?;
            signatures.push(sig);
        }

        let ca = if info.ca.is_empty() {
            None
        } else {
            Some(CAHash::from_nix_hex_str(&info.ca).ok_or_else(|| {
                Status::invalid_argument(format!("invalid CA hash '{}'", info.ca))
            })?)
        };

        // Stream incoming NAR chunks directly into `ingest_nar_and_hash` via a duplex pipe.
        let (mut pipe_writer, mut pipe_reader) = tokio::io::duplex(64 * 1024);
        let pump_handle = tokio::spawn(async move {
            while let Some(msg) = in_stream.message().await? {
                match msg.kind {
                    Some(add_to_store_nar_request::Kind::Chunk(data)) => {
                        pipe_writer
                            .write_all(&data)
                            .await
                            .map_err(|e| Status::internal(format!("NAR pipe write failed: {e}")))?;
                    }
                    Some(add_to_store_nar_request::Kind::Header(_)) => {
                        return Err(Status::invalid_argument(
                            "unexpected duplicate AddToStoreNarHeader in stream",
                        ));
                    }
                    None => {}
                }
            }
            pipe_writer
                .shutdown()
                .await
                .map_err(|e| Status::internal(format!("NAR pipe close failed: {e}")))?;
            Ok::<(), Status>(())
        });

        let services = self.sessions.services();
        let ingest_res = ingest_nar_and_hash(
            services.blob_engine.clone(),
            &services.directory_service,
            &mut pipe_reader,
            &ca,
        )
        .await;

        let pump_res = pump_handle
            .await
            .map_err(|e| Status::internal(format!("NAR stream task panicked: {e}")))?;
        pump_res?;

        let (root_node, nar_sha256, nar_size) = ingest_res
            .map_err(|e| Status::invalid_argument(format!("NAR ingestion failed: {e}")))?;

        if nar_size != info.nar_size || nar_sha256 != expected_nar_sha256 {
            tracing::warn!(
                store_path = %store_path,
                nar_size.expected = info.nar_size,
                nar_size.actual = nar_size,
                nar_hash.expected = %nixbase32::encode(&expected_nar_sha256),
                nar_hash.actual = %nixbase32::encode(&nar_sha256),
                "add_to_store_nar hash/size mismatch"
            );
            return Err(crate::errors::hash_mismatch(
                &store_path.to_absolute_path(),
                Some(nix_hash_to_proto(&NixHash::Sha256(expected_nar_sha256))),
                Some(nix_hash_to_proto(&NixHash::Sha256(nar_sha256))),
            ));
        }

        if let Some(cahash) = &ca {
            let actual_path = match cahash {
                CAHash::Text(content_digest) => build_text_path_from_content_digest(
                    store_path.name(),
                    *content_digest,
                    references.iter().map(|p| p.as_ref()),
                ),
                other => build_ca_path(
                    store_path.name(),
                    other.mode() == CAHashMode::Nar,
                    &other.hash(),
                    references.iter().map(|p| p.as_ref()),
                    false,
                ),
            };
            if actual_path != store_path.as_ref() {
                return Err(Status::invalid_argument(format!(
                    "CA store path mismatch: expected {}, computed {}",
                    store_path, actual_path
                )));
            }
        }

        let store_path_abs = store_path.to_absolute_path();
        let path_info = PathInfo {
            store_path,
            node: root_node,
            references,
            nar_size,
            nar_sha256,
            signatures,
            deriver,
            ca,
        };
        services
            .path_info_service
            .put(path_info)
            .await
            .map_err(|e| Status::internal(format!("failed to persist PathInfo: {e}")))?;

        Ok(Response::new(AddToStoreNarResponse {
            store_path: store_path_abs,
            nar_sha256: Bytes::copy_from_slice(&nar_sha256),
            nar_size,
        }))
    }

    type NarFromPathStream = BoxStream<BytesMessage>;

    async fn nar_from_path(
        &self,
        req: Request<NarFromPathRequest>,
    ) -> Result<Response<Self::NarFromPathStream>, Status> {
        let raw_path = req.into_inner().store_path;
        let Some((sp, tail)) = self.parse_store_path(&raw_path) else {
            return Err(Status::invalid_argument(format!(
                "invalid store path '{raw_path}'"
            )));
        };
        if !tail.as_os_str().is_empty() {
            return Err(Status::invalid_argument(format!(
                "store path must not include a subpath: '{raw_path}'"
            )));
        }

        let services = self.sessions.services();
        let mut path_info = services
            .path_info_service
            .get(*sp.digest())
            .await
            .map_err(|e| Status::internal(format!("path_info lookup failed: {e}")))?;

        if path_info.is_none() {
            path_info = crate::substituter::adopt_local_store_path(services, &self.store_dir, &sp)
                .await
                .map_err(|e| Status::internal(format!("on-disk adoption failed: {e}")))?;
        }

        let path_info = path_info
            .filter(|info| info.store_path.name() == sp.name())
            .ok_or_else(|| Status::not_found(format!("unknown store path: {raw_path}")))?;

        let blob_engine = services.blob_engine.clone();
        let directory_service = services.directory_service.clone();
        let (tx, rx) = mpsc::channel(8);

        tokio::spawn(async move {
            let mut reader = match NarReader::new(&path_info.node, blob_engine, directory_service)
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx
                        .send(Err(Status::internal(format!("failed to open NAR reader: {e}"))))
                        .await;
                    return;
                }
            };
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx
                            .send(Ok(BytesMessage {
                                data: Bytes::copy_from_slice(&buf[..n]),
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx
                            .send(Err(Status::internal(format!("NAR read failed: {e}"))))
                            .await;
                        break;
                    }
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn query_missing(
        &self,
        req: Request<QueryMissingRequest>,
    ) -> Result<Response<QueryMissingResponse>, Status> {
        let r = req.into_inner();
        let scheduler = self.session_scheduler(&r.session_id)?;
        let services = self.sessions.services();

        let mut will_build = Vec::new();
        let will_substitute = Vec::new();
        let mut unknown = Vec::new();

        for raw_path in r.store_paths {
            let Some((sp, _)) = self.parse_store_path(&raw_path) else {
                unknown.push(raw_path);
                continue;
            };

            let exists = services
                .path_info_service
                .has(*sp.digest())
                .await
                .map_err(|e| Status::internal(format!("path_info lookup failed: {e}")))?;
            if exists {
                continue;
            }

            let known = {
                let kp = scheduler.known_paths.read();
                kp.get_drv_by_drvpath(&sp.as_ref()).is_some()
                    || kp.get_drv_path_for_output_path(&sp.as_ref()).is_some()
                    || kp.get_fetch_for_output_path(&sp.as_ref()).is_some()
            };
            if known {
                will_build.push(sp.to_absolute_path());
            } else {
                unknown.push(raw_path);
            }
        }

        Ok(Response::new(QueryMissingResponse {
            will_build,
            will_substitute,
            unknown,
            download_size: 0,
            nar_size: 0,
        }))
    }

    async fn query_derivation_output_map(
        &self,
        req: Request<QueryDerivationOutputMapRequest>,
    ) -> Result<Response<QueryDerivationOutputMapResponse>, Status> {
        let r = req.into_inner();
        let session = self
            .sessions
            .get(&r.session_id)
            .ok_or_else(|| Status::invalid_argument(format!("unknown session_id: {}", r.session_id)))?;
        let Some((sp, tail)) = self.parse_store_path(&r.drv_path) else {
            return Err(Status::invalid_argument(format!(
                "invalid derivation path '{}'",
                r.drv_path
            )));
        };
        if !tail.as_os_str().is_empty() {
            return Err(Status::invalid_argument(format!(
                "derivation path must not include a subpath: '{}'",
                r.drv_path
            )));
        }

        let (scheduler, raw_drv) = {
            let s = session.read();
            (
                s.scheduler.clone(),
                s.known_derivations.get(&r.drv_path).cloned(),
            )
        };

        let mut outputs = HashMap::new();
        {
            let kp = scheduler.known_paths.read();
            if let Some(drv) = kp.get_drv_by_drvpath(&sp.as_ref()) {
                for (name, out_sp) in drv.outputs().iter() {
                    outputs.insert(name.to_string(), out_sp.to_absolute_path());
                }
                return Ok(Response::new(QueryDerivationOutputMapResponse { outputs }));
            }
        }

        if let Some(bytes) = raw_drv
            && let Ok(unverified) =
                nix_compat::derivation::UnverifiedDerivation::from_aterm_bytes(&bytes)
        {
            for (name, out_sp) in unverified.outputs().iter() {
                outputs.insert(name.to_string(), out_sp.to_absolute_path());
            }
            return Ok(Response::new(QueryDerivationOutputMapResponse { outputs }));
        }

        Err(Status::not_found(format!(
            "unknown derivation path: {}",
            r.drv_path
        )))
    }

    type SessionStream = BoxStream<BytesMessage>;

    async fn session(
        &self,
        req: Request<Streaming<BytesMessage>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let mut in_stream = req.into_inner();
        let svc = self.clone();
        let (tx, rx) = mpsc::channel(32);

        tokio::spawn(async move {
            let mut active_session_id: Option<String> = None;

            let send_frame = |tx: &mpsc::Sender<Result<BytesMessage, Status>>,
                              frame: &SessionFrame| {
                let bytes = serde_json::to_vec(frame).map(Bytes::from);
                let tx = tx.clone();
                async move {
                    match bytes {
                        Ok(data) => tx.send(Ok(BytesMessage { data })).await.is_ok(),
                        Err(e) => {
                            let _ = tx
                                .send(Err(Status::internal(format!(
                                    "session frame serialize failed: {e}"
                                ))))
                                .await;
                            false
                        }
                    }
                }
            };

            while let Some(msg_res) = in_stream.next().await {
                let msg = match msg_res {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                };

                let frame: SessionFrame = match serde_json::from_slice(&msg.data) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = tx
                            .send(Err(Status::invalid_argument(format!(
                                "invalid session tunnel frame JSON: {e}"
                            ))))
                            .await;
                        break;
                    }
                };

                match frame {
                    SessionFrame::Hello { session_id } => {
                        if svc.sessions.get(&session_id).is_none() {
                            if !send_frame(
                                &tx,
                                &SessionFrame::Ack {
                                    ok: false,
                                    message: format!("unknown session_id: {session_id}"),
                                },
                            )
                            .await
                            {
                                break;
                            }
                            continue;
                        }
                        active_session_id = Some(session_id.clone());
                        if !send_frame(
                            &tx,
                            &SessionFrame::Ack {
                                ok: true,
                                message: format!("session bound: {session_id}"),
                            },
                        )
                        .await
                        {
                            break;
                        }
                    }
                    SessionFrame::Ping { seq } => {
                        if !send_frame(&tx, &SessionFrame::Pong { seq }).await {
                            break;
                        }
                    }
                    SessionFrame::RegisterRoot { store_path } => {
                        if active_session_id.is_none() {
                            if !send_frame(
                                &tx,
                                &SessionFrame::Ack {
                                    ok: false,
                                    message: "send Hello before RegisterRoot".to_string(),
                                },
                            )
                            .await
                            {
                                break;
                            }
                            continue;
                        }
                        svc.sessions.add_temp_root(store_path.clone());
                        if !send_frame(
                            &tx,
                            &SessionFrame::Ack {
                                ok: true,
                                message: format!("registered temp root: {store_path}"),
                            },
                        )
                        .await
                        {
                            break;
                        }
                    }
                    SessionFrame::Close { reason } => {
                        tracing::debug!(
                            session_id = ?active_session_id,
                            reason = %reason,
                            "control session tunnel closed by client"
                        );
                        break;
                    }
                    SessionFrame::Pong { .. } | SessionFrame::Ack { .. } => {}
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SessionFrame {
    Hello { session_id: String },
    Ping { seq: u64 },
    Pong { seq: u64 },
    RegisterRoot { store_path: String },
    Ack { ok: bool, message: String },
    Close { reason: String },
}

fn path_info_to_valid_proto(info: PathInfo) -> ValidPathInfo {
    ValidPathInfo {
        store_path: info.store_path.to_absolute_path(),
        nar_sha256: Bytes::copy_from_slice(&info.nar_sha256),
        nar_size: info.nar_size,
        references: info
            .references
            .iter()
            .map(|p| p.to_absolute_path())
            .collect(),
        deriver: info
            .deriver
            .map(|d| d.to_absolute_path())
            .unwrap_or_default(),
        signatures: info.signatures.iter().map(ToString::to_string).collect(),
        ca: info.ca.map(|c| c.to_string()).unwrap_or_default(),
    }
}

enum FetchSpec {
    Url(Option<NixHash>),
    Tarball(Option<[u8; 32]>),
    Nar(NixHash),
    Executable(NixHash),
}

/// Normalize every local relative entry in `NIX_PATH` to an absolute path on the daemon side
/// so `snix-eval`'s `nix_search_path.rs:51` never calls `std::env::current_dir()`.
fn normalize_nix_path(raw: &str, cwd: &Path) -> String {
    if raw.is_empty() {
        return String::new();
    }
    raw.split(':')
        .map(|entry| {
            let (prefix, value) = match entry.split_once('=') {
                Some((p, v)) => (Some(p), v),
                None => (None, entry),
            };
            if value.is_empty() || value.contains("://") || Path::new(value).is_absolute() {
                return entry.to_string();
            }
            let abs = cwd.join(value);
            match prefix {
                Some(p) => format!("{p}={}", abs.to_string_lossy()),
                None => abs.to_string_lossy().into_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join(":")
}
