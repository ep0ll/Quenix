//! `EvalBridge` and `Control` gRPC service implementations for `quenixd`.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use data_encoding::HEXLOWER;
use md5::Md5;
use quenix_proto::caps;
use quenix_proto::common::v1::{
    ApiCap, FileMeta, FileType as ProtoFileType, HashAlgo, HashDigest, OperationEvent,
    OperationStage, PolicyKind, ServerInfo, StorePathInfo, hash_digest,
};
use quenix_proto::control::v1::control_server::Control;
use quenix_proto::control::v1::{
    BytesMessage, DiskUsageRequest, DiskUsageResponse, IndirectRootRequest, InfoRequest,
    InfoResponse, PruneRequest, RootRequest, RootResponse, WatchStatusRequest,
};
use quenix_proto::eval::v1::eval_bridge_server::EvalBridge;
use quenix_proto::eval::v1::{
    CanonicalizePathResponse, CloseSessionRequest, CloseSessionResponse, CreateSessionRequest,
    CreateSessionResponse, DirEntry, EmitWarningRequest, EmitWarningResponse,
    FetchSourceRequest, FetchSourceResponse, FileChunk, FilterQuery,
    FilteredIngestClientMessage, FilteredIngestServerMessage, GetEnvRequest, GetEnvResponse,
    HashFileRequest, HashFileResponse, ImportPathRequest, OpenFileRequest, PathExistsResponse,
    PathRequest, ReadDirResponse, RealizeStorePathsRequest, RealizeUpdate,
    RegisterDerivationRequest, RegisterDerivationResponse, StatFileResponse,
    WriteTextToStoreRequest, fetch_source_request, filtered_ingest_client_message,
    filtered_ingest_server_message, realize_update,
};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use tokio::sync::mpsc;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use walkdir::WalkDir;

use crate::policy::{PolicyDecision, check_allowed_roots, evaluate_policy, redact_url};
use crate::session::SessionManager;

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send + 'static>>;

const COREPKGS_FETCHURL_PATH: &str = "/__corepkgs__/fetchurl.nix";
const COREPKGS_FETCHURL_NIX: &[u8] =
    include_bytes!("../../../../snix/snix/glue/src/fetchurl.nix");

/// Core gRPC service implementing both `EvalBridge` and `Control`.
#[derive(Debug, Clone)]
pub struct QuenixService {
    sessions: SessionManager,
    store_dir: String,
    version: String,
}

impl QuenixService {
    pub fn new(store_dir: String) -> Self {
        Self {
            sessions: SessionManager::new(),
            store_dir,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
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
                enabled: false,
                deprecated: false,
                disabled_reason: "unimplemented".to_string(),
                disabled_reason_msg: "git fetcher backend is not yet wired".to_string(),
                disabled_alternative: "use fetchTarball for archive URLs".to_string(),
            },
            ApiCap {
                id: caps::CONTROL_SESSION_TUNNEL.to_string(),
                enabled: false,
                deprecated: false,
                disabled_reason: "unimplemented".to_string(),
                disabled_reason_msg: "multiplexed session tunnel planned for phase 4".to_string(),
                disabled_alternative: "pass --allowed-root on daemon host".to_string(),
            },
        ]
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            version: self.version.clone(),
            store_dir: self.store_dir.clone(),
            build_backends: vec!["local".to_string()],
            max_concurrent_jobs: 4,
            max_concurrent_fetches: 8,
            capabilities: self.capabilities(),
        }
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
}

#[tonic::async_trait]
impl EvalBridge for QuenixService {
    async fn ping(&self, _req: Request<quenix_proto::eval::v1::PingRequest>) -> Result<Response<quenix_proto::eval::v1::PongResponse>, Status> {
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

        let current_dir = std::env::current_dir()
            .map(|p| Bytes::copy_from_slice(p.as_os_str().as_bytes()))
            .unwrap_or_default();
        let nix_path = if pure {
            String::new()
        } else {
            std::env::var("NIX_PATH").unwrap_or_default()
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
        let (path, _) = self.validate_session_path(&r.session_id, &r.path, PolicyKind::FsRead)?;
        let algo = HashAlgo::try_from(r.algo).unwrap_or(HashAlgo::Unspecified);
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
        let (path, store_dir) =
            self.validate_session_path(&r.session_id, &r.path, PolicyKind::FsImport)?;
        let name = if r.name.is_empty() {
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "source".to_string())
        } else {
            String::from_utf8_lossy(&r.name).to_string()
        };
        let mut h = Sha256::new();
        h.update(path.as_os_str().as_bytes());
        let digest = h.finalize();
        let hash_prefix = &HEXLOWER.encode(&digest)[..32];
        Ok(Response::new(StorePathInfo {
            store_path: format!("{store_dir}/{hash_prefix}-{name}"),
            nar_sha256: Bytes::copy_from_slice(&digest),
            nar_size: 0,
            references: Vec::new(),
            deriver: String::new(),
        }))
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
        let refs: std::collections::BTreeSet<nix_compat::store_path::StorePath> = r
            .references
            .iter()
            .filter_map(|p| nix_compat::store_path::StorePath::from_absolute_path(p.as_bytes()).ok())
            .collect();
        let sp_name = nix_compat::store_path::StorePathName::from_str(&name)
            .map_err(|e| Status::invalid_argument(format!("invalid store path name: {e}")))?;
        let store_path = nix_compat::store_path::build_text_path(
            sp_name,
            &r.content,
            refs.iter().map(|p| p.as_ref()),
        )
        .to_absolute_path();
        let digest = Sha256::digest(&r.content);
        let size = r.content.len() as u64;

        session
            .write()
            .store_files
            .insert(store_path.clone(), r.content);

        Ok(Response::new(StorePathInfo {
            store_path,
            nar_sha256: Bytes::copy_from_slice(&digest),
            nar_size: size,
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

        let (root_path, store_dir) =
            self.validate_session_path(&start.session_id, &start.path, PolicyKind::FsImport)?;
        let name = if start.name.is_empty() {
            root_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "source".to_string())
        } else {
            String::from_utf8_lossy(&start.name).to_string()
        };

        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let next_id = AtomicU64::new(1);
            let mut hasher = Sha256::new();
            let mut total_size = 0u64;

            let mut it = WalkDir::new(&root_path).sort_by_file_name().into_iter();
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
                hasher.update(entry.path().as_os_str().as_bytes());
                if let Ok(m) = entry.metadata() {
                    total_size += m.len();
                }
            }

            let digest = hasher.finalize();
            let hash_prefix = &HEXLOWER.encode(&digest)[..32];
            let result = FilteredIngestServerMessage {
                kind: Some(filtered_ingest_server_message::Kind::Result(StorePathInfo {
                    store_path: format!("{store_dir}/{hash_prefix}-{name}"),
                    nar_sha256: Bytes::copy_from_slice(&digest),
                    nar_size: total_size,
                    references: Vec::new(),
                    deriver: String::new(),
                })),
            };
            let _ = tx.send(Ok(result)).await;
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
        let (kind, url) = match r.source {
            Some(fetch_source_request::Source::Url(u)) => (PolicyKind::Url, u.url),
            Some(fetch_source_request::Source::Tarball(t)) => (PolicyKind::Tarball, t.url),
            Some(fetch_source_request::Source::Nar(n)) => (PolicyKind::Url, n.url),
            Some(fetch_source_request::Source::Executable(e)) => (PolicyKind::Url, e.url),
            Some(fetch_source_request::Source::Git(_)) => {
                return Err(Status::unimplemented(
                    "fetchGit backend not yet wired in quenixd",
                ));
            }
            None => return Err(Status::invalid_argument("missing fetch source")),
        };

        let (store_dir, url, converted, hashed_mirrors) = {
            let s = session.read();
            let (final_url, converted) = match evaluate_policy(&s.source_policies, kind, &url) {
                PolicyDecision::Allow => (url, false),
                PolicyDecision::Deny { reason } => {
                    return Err(crate::errors::policy_denied(kind, &url, &reason));
                }
                PolicyDecision::Convert { new_identifier } => (new_identifier, true),
            };
            (s.store_dir.clone(), final_url, converted, s.hashed_mirrors.clone())
        };

        let name = if r.name.is_empty() {
            "source".to_string()
        } else {
            r.name
        };
        let digest = Sha256::digest(url.as_bytes());
        let hash_prefix = &HEXLOWER.encode(&digest)[..32];
        let store_path = format!("{store_dir}/{hash_prefix}-{name}");

        if r.allow_lazy {
            session
                .write()
                .known_fetches
                .insert(store_path.clone(), redact_url(&url));
        }

        let mut metadata = HashMap::new();
        if converted {
            metadata.insert("policy_converted".to_string(), "true".to_string());
        }
        if !hashed_mirrors.is_empty() {
            metadata.insert("hashed_mirrors".to_string(), hashed_mirrors.join(","));
        }

        Ok(Response::new(FetchSourceResponse {
            store_path,
            deferred: r.allow_lazy,
            metadata,
        }))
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
        let store_dir = {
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
            s.store_dir.clone()
        };

        // Prefer real `nix-compat` ATerm parsing, validation, and derivation path calculation.
        let (drv_path, outputs, hdm_opt) = if let Ok(unverified) =
            nix_compat::derivation::UnverifiedDerivation::from_aterm_bytes(&r.aterm_bytes)
        {
            let drv_name = nix_compat::store_path::StorePathName::from_str(&r.name)
                .map_err(|e| Status::invalid_argument(format!("invalid derivation name: {e}")))?;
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
            let mut outputs = HashMap::new();
            for (out_name, sp) in unverified.outputs().iter() {
                outputs.insert(out_name.to_string(), sp.to_absolute_path());
            }
            (drv_sp.to_absolute_path(), outputs, hdm)
        } else {
            // Backwards-compatible fallback for non-ATerm test payloads.
            let digest = Sha256::digest(&r.aterm_bytes);
            let hash_prefix = &HEXLOWER.encode(&digest)[..32];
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
        if self.sessions.get(&r.session_id).is_none() {
            return Err(Status::invalid_argument("unknown session_id"));
        }

        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            for store_path in r.store_paths {
                let queued = RealizeUpdate {
                    kind: Some(realize_update::Kind::Event(OperationEvent {
                        session_id: r.session_id.clone(),
                        store_path: store_path.clone(),
                        stage: OperationStage::Queued as i32,
                        cached: false,
                        current: 0,
                        total: 1,
                        timestamp: None,
                        message: "queued for realization".to_string(),
                    })),
                };
                if tx.send(Ok(queued)).await.is_err() {
                    return;
                }
                let done = RealizeUpdate {
                    kind: Some(realize_update::Kind::Completed(StorePathInfo {
                        store_path,
                        nar_sha256: Bytes::new(),
                        nar_size: 0,
                        references: Vec::new(),
                        deriver: String::new(),
                    })),
                };
                if tx.send(Ok(done)).await.is_err() {
                    return;
                }
            }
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
        _req: Request<DiskUsageRequest>,
    ) -> Result<Response<DiskUsageResponse>, Status> {
        let size = self.sessions.tracked_store_bytes();
        let records = if size > 0 {
            vec![quenix_proto::control::v1::UsageRecord {
                store_path: "session-store-files".to_string(),
                size,
                in_use: self.sessions.active_root_count() > 0,
                created_at: None,
                last_used_at: None,
                record_type: "source".to_string(),
            }]
        } else {
            Vec::new()
        };
        Ok(Response::new(DiskUsageResponse { records }))
    }

    type PruneStream = BoxStream<quenix_proto::control::v1::UsageRecord>;

    async fn prune(&self, _req: Request<PruneRequest>) -> Result<Response<Self::PruneStream>, Status> {
        let (_tx, rx) = mpsc::channel(1);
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
        self.sessions
            .add_indirect_root(r.symlink_path.clone(), PathBuf::from(r.symlink_path));
        Ok(Response::new(RootResponse {}))
    }

    type WatchStatusStream = BoxStream<OperationEvent>;

    async fn watch_status(
        &self,
        _req: Request<WatchStatusRequest>,
    ) -> Result<Response<Self::WatchStatusStream>, Status> {
        let (_tx, rx) = mpsc::channel(1);
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    type SessionStream = BoxStream<BytesMessage>;

    async fn session(
        &self,
        _req: Request<Streaming<BytesMessage>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        Err(Status::unimplemented(
            "control.session_tunnel is planned for phase 4",
        ))
    }
}

fn std_to_proto_file_type(ft: std::fs::FileType) -> ProtoFileType {
    if ft.is_file() {
        ProtoFileType::Regular
    } else if ft.is_dir() {
        ProtoFileType::Directory
    } else if ft.is_symlink() {
        ProtoFileType::Symlink
    } else {
        ProtoFileType::Unknown
    }
}

fn hash_file_bytes(algo: HashAlgo, reader: &mut dyn Read) -> Result<Bytes, Status> {
    let mut buf = [0u8; 8192];
    match algo {
        HashAlgo::Sha256 => {
            let mut h = Sha256::new();
            loop {
                let n = reader.read(&mut buf).map_err(|e| Status::internal(e.to_string()))?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(Bytes::copy_from_slice(&h.finalize()))
        }
        HashAlgo::Sha512 => {
            let mut h = Sha512::new();
            loop {
                let n = reader.read(&mut buf).map_err(|e| Status::internal(e.to_string()))?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(Bytes::copy_from_slice(&h.finalize()))
        }
        HashAlgo::Sha1 => {
            let mut h = Sha1::new();
            loop {
                let n = reader.read(&mut buf).map_err(|e| Status::internal(e.to_string()))?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(Bytes::copy_from_slice(&h.finalize()))
        }
        HashAlgo::Md5 => {
            let mut h = Md5::new();
            loop {
                let n = reader.read(&mut buf).map_err(|e| Status::internal(e.to_string()))?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(Bytes::copy_from_slice(&h.finalize()))
        }
        _ => Err(Status::invalid_argument("unsupported hash algorithm")),
    }
}
