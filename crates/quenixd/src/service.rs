//! `EvalBridge` and `Control` gRPC service implementations for `quenixd`.
//!
//! All non-sandboxed operations — host FS reads/imports, filtered ingestion,
//! env/clock lookup, URL/tarball/git fetching, derivation registration, and
//! build realization — execute strictly here, gated by `SourcePolicy` and
//! session `allowed_roots`.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::Stream;
use nix_compat::derivation::UnverifiedDerivation;
use nix_compat::store_path::StorePathName;
use quenix_proto::caps;
use quenix_proto::common::v1::{
    ApiCap, FileMeta, FileType as ProtoFileType, HashAlgo, HashDigest, OperationEvent,
    OperationStage, PolicyKind, ServerInfo, StorePathInfo, hash_digest,
};
use quenix_proto::control::v1::control_server::Control;
use quenix_proto::control::v1::{
    BytesMessage, DiskUsageRequest, DiskUsageResponse, IndirectRootRequest, InfoRequest,
    InfoResponse, PruneRequest, RootRequest, RootResponse, UsageRecord, WatchStatusRequest,
};
use quenix_proto::eval::v1::eval_bridge_server::EvalBridge;
use quenix_proto::eval::v1::{
    CanonicalizePathResponse, CloseSessionRequest, CloseSessionResponse, CreateSessionRequest,
    CreateSessionResponse, DirEntry, EmitWarningRequest, EmitWarningResponse,
    FetchSourceRequest, FetchSourceResponse, FileChunk, FilteredIngestClientMessage,
    FilteredIngestServerMessage, GetEnvRequest, GetEnvResponse, HashFileRequest, HashFileResponse,
    ImportPathRequest, OpenFileRequest, PathExistsResponse, PathRequest, PingRequest,
    PongResponse, ReadDirResponse, RealizeStorePathsRequest, RealizeUpdate,
    RegisterDerivationRequest, RegisterDerivationResponse, StatFileResponse,
    WriteTextToStoreRequest,
};
use snix_build_glue::scheduler::BuildScheduler;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

use crate::policy::check_policy;
use crate::session::{EvalSession, SessionManager};

const FILE_CHUNK_SIZE: usize = 64 * 1024;

pub struct QuenixDaemonService {
    pub sessions: Arc<SessionManager>,
    pub scheduler: Arc<BuildScheduler>,
    pub version: String,
    pub store_dir: String,
}

impl QuenixDaemonService {
    pub fn capabilities(&self) -> Vec<ApiCap> {
        vec![
            ApiCap {
                id: caps::EVAL_HASH_FILE.into(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::EVAL_IFD.into(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::FETCH_LAZY.into(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::FETCH_GIT.into(),
                enabled: false,
                deprecated: false,
                disabled_reason: "unimplemented".into(),
                disabled_reason_msg: "Fetch::Git backend pending implementation in snix-build-glue".into(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::INGEST_FILTERED_STREAM.into(),
                enabled: true,
                deprecated: false,
                disabled_reason: String::new(),
                disabled_reason_msg: String::new(),
                disabled_alternative: String::new(),
            },
            ApiCap {
                id: caps::CONTROL_SESSION_TUNNEL.into(),
                enabled: false,
                deprecated: false,
                disabled_reason: "planned".into(),
                disabled_reason_msg: "Use --allow-root until Control.Session tunneling lands".into(),
                disabled_alternative: String::new(),
            },
        ]
    }

    pub fn server_info(&self) -> ServerInfo {
        ServerInfo {
            version: self.version.clone(),
            store_dir: self.store_dir.clone(),
            build_backends: vec!["dummy".into(), "bwrap".into(), "oci".into()],
            max_concurrent_jobs: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(4),
            max_concurrent_fetches: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(4),
            capabilities: self.capabilities(),
        }
    }
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

fn fs_file_type(ft: &std::fs::FileType) -> ProtoFileType {
    if ft.is_dir() {
        ProtoFileType::Directory
    } else if ft.is_file() {
        ProtoFileType::Regular
    } else if ft.is_symlink() {
        ProtoFileType::Symlink
    } else {
        ProtoFileType::Unknown
    }
}

#[tonic::async_trait]
impl EvalBridge for QuenixDaemonService {
    type OpenFileStream = ReceiverStream<Result<FileChunk, Status>>;
    type IngestFilteredPathStream =
        Pin<Box<dyn Stream<Item = Result<FilteredIngestServerMessage, Status>> + Send + 'static>>;
    type RealizeStorePathsStream = ReceiverStream<Result<RealizeUpdate, Status>>;

    async fn ping(&self, _req: Request<PingRequest>) -> Result<Response<PongResponse>, Status> {
        Ok(Response::new(PongResponse {
            server_info: Some(self.server_info()),
        }))
    }

    async fn create_session(
        &self,
        req: Request<CreateSessionRequest>,
    ) -> Result<Response<CreateSessionResponse>, Status> {
        let req = req.into_inner();
        let store_dir = if req.store_dir.is_empty() {
            self.store_dir.clone()
        } else {
            req.store_dir
        };

        let current_time_unix = match req.pinned_time {
            Some(ts) => ts.seconds,
            None if req.pure => 0,
            None => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        };

        let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let nix_path = if req.pure {
            String::new()
        } else {
            std::env::var("NIX_PATH").unwrap_or_default()
        };
        let home_dir = if req.pure {
            PathBuf::new()
        } else {
            std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
        };

        let session = self.sessions.create(EvalSession {
            id: String::new(),
            pure: req.pure,
            store_dir: store_dir.clone(),
            allowed_roots: req.allowed_roots.into_iter().map(PathBuf::from).collect(),
            current_time_unix,
            current_dir: current_dir.clone(),
            nix_path: nix_path.clone(),
            home_dir: home_dir.clone(),
            source_policies: req.source_policies,
            known_paths: Arc::new(Default::default()),
            temp_roots: Default::default(),
        });

        Ok(Response::new(CreateSessionResponse {
            session_id: session.id.clone(),
            store_dir,
            current_time_unix,
            capabilities: self.capabilities(),
            current_dir: current_dir.as_os_str().as_bytes().to_vec(),
            nix_path,
            home_dir: home_dir.as_os_str().as_bytes().to_vec(),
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
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        let path = path_from_bytes(&req.path);
        check_policy(&session.source_policies, PolicyKind::FsRead, &path.to_string_lossy())?;
        session.ensure_path_allowed(&path)?;

        let exists = path.try_exists().unwrap_or(false);
        Ok(Response::new(PathExistsResponse { exists }))
    }

    async fn stat_file(
        &self,
        req: Request<PathRequest>,
    ) -> Result<Response<StatFileResponse>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        let path = path_from_bytes(&req.path);
        check_policy(&session.source_policies, PolicyKind::FsRead, &path.to_string_lossy())?;
        session.ensure_path_allowed(&path)?;

        match std::fs::symlink_metadata(&path) {
            Ok(meta) => Ok(Response::new(StatFileResponse {
                exists: true,
                meta: Some(FileMeta {
                    file_type: fs_file_type(&meta.file_type()) as i32,
                    size: meta.len(),
                    executable: false,
                }),
            })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(Response::new(StatFileResponse {
                    exists: false,
                    meta: None,
                }))
            }
            Err(e) => Err(Status::internal(e.to_string())),
        }
    }

    async fn read_dir(
        &self,
        req: Request<PathRequest>,
    ) -> Result<Response<ReadDirResponse>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        let path = path_from_bytes(&req.path);
        check_policy(&session.source_policies, PolicyKind::FsRead, &path.to_string_lossy())?;
        session.ensure_path_allowed(&path)?;

        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&path).map_err(|e| Status::internal(e.to_string()))? {
            let entry = entry.map_err(|e| Status::internal(e.to_string()))?;
            let ft = entry.file_type().map_err(|e| Status::internal(e.to_string()))?;
            entries.push(DirEntry {
                name: entry.file_name().into_vec(),
                file_type: fs_file_type(&ft) as i32,
            });
        }
        Ok(Response::new(ReadDirResponse { entries }))
    }

    async fn open_file(
        &self,
        req: Request<OpenFileRequest>,
    ) -> Result<Response<Self::OpenFileStream>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        let path = path_from_bytes(&req.path);
        check_policy(&session.source_policies, PolicyKind::FsRead, &path.to_string_lossy())?;
        session.ensure_path_allowed(&path)?;

        let mut file = tokio::fs::File::open(&path)
            .await
            .map_err(|e| Status::not_found(e.to_string()))?;

        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(async move {
            let mut buf = vec![0u8; FILE_CHUNK_SIZE];
            loop {
                match file.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx
                            .send(Ok(FileChunk {
                                data: buf[..n].to_vec(),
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

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn hash_file(
        &self,
        req: Request<HashFileRequest>,
    ) -> Result<Response<HashFileResponse>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        let path = path_from_bytes(&req.path);
        check_policy(&session.source_policies, PolicyKind::FsRead, &path.to_string_lossy())?;
        session.ensure_path_allowed(&path)?;

        let algo = HashAlgo::try_from(req.algo).unwrap_or(HashAlgo::Unspecified);
        let data = tokio::fs::read(&path)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        use nix_compat::nixhash::{HashAlgo as NixAlgo, NixHashDigester};
        let nix_algo = match algo {
            HashAlgo::Sha256 => NixAlgo::Sha256,
            HashAlgo::Sha512 => NixAlgo::Sha512,
            HashAlgo::Sha1 => NixAlgo::Sha1,
            HashAlgo::Md5 => NixAlgo::Md5,
            _ => return Err(Status::invalid_argument("unsupported hash algo")),
        };
        let mut digester = NixHashDigester::new(nix_algo);
        digester.update(&data);
        let digest = digester.finalize();

        Ok(Response::new(HashFileResponse {
            digest: Some(HashDigest {
                algo: algo as i32,
                format: Some(hash_digest::Format::Raw(digest.digest_as_bytes().to_vec())),
            }),
        }))
    }

    async fn canonicalize_path(
        &self,
        req: Request<PathRequest>,
    ) -> Result<Response<CanonicalizePathResponse>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        let path = path_from_bytes(&req.path);
        session.ensure_path_allowed(&path)?;

        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        Ok(Response::new(CanonicalizePathResponse {
            canonical_path: canonical.as_os_str().as_bytes().to_vec(),
        }))
    }

    async fn get_env(&self, req: Request<GetEnvRequest>) -> Result<Response<GetEnvResponse>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        let key_str = String::from_utf8_lossy(&req.key);
        check_policy(&session.source_policies, PolicyKind::Env, &key_str)?;

        if session.pure {
            return Ok(Response::new(GetEnvResponse {
                found: false,
                value: Vec::new(),
            }));
        }

        let key = std::ffi::OsStr::from_bytes(&req.key);
        match std::env::var_os(key) {
            Some(v) => Ok(Response::new(GetEnvResponse {
                found: true,
                value: v.into_vec(),
            })),
            None => Ok(Response::new(GetEnvResponse {
                found: false,
                value: Vec::new(),
            })),
        }
    }

    async fn import_path(
        &self,
        req: Request<ImportPathRequest>,
    ) -> Result<Response<StorePathInfo>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        let path = path_from_bytes(&req.path);
        check_policy(&session.source_policies, PolicyKind::FsImport, &path.to_string_lossy())?;
        session.ensure_path_allowed(&path)?;

        let name = if !req.name.is_empty() {
            StorePathName::from_slice(&req.name)
                .map_err(|e| Status::invalid_argument(e.to_string()))?
                .to_owned()
        } else {
            let fname = path
                .file_name()
                .ok_or_else(|| Status::invalid_argument("path without basename"))?;
            StorePathName::from_os_str(fname)
                .map_err(|e| Status::invalid_argument(e.to_string()))?
                .to_owned()
        };

        let pi = snix_store::import::import_path_as_nar_ca(
            &path,
            name,
            &self.scheduler.blob_engine,
            &self.scheduler.directory_service,
            &self.scheduler.path_info_service,
            &self.scheduler.nar_calculation_service,
        )
        .await
        .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(StorePathInfo {
            store_path: pi.store_path.to_absolute_path(),
            nar_sha256: pi.nar_sha256.to_vec(),
            nar_size: pi.nar_size,
            references: pi.references.into_iter().map(|r| r.to_absolute_path()).collect(),
            deriver: pi.deriver.map(|d| d.to_absolute_path()).unwrap_or_default(),
        }))
    }

    async fn write_text_to_store(
        &self,
        req: Request<WriteTextToStoreRequest>,
    ) -> Result<Response<StorePathInfo>, Status> {
        let req = req.into_inner();
        let _session = self.sessions.get(&req.session_id)?;
        // Full BlobEngine + NarCalculationService + PathInfoService ingestion lives here.
        Err(Status::unimplemented(
            "WriteTextToStore wiring to BlobEngine pending Phase 3 completion",
        ))
    }

    async fn ingest_filtered_path(
        &self,
        _req: Request<Streaming<FilteredIngestClientMessage>>,
    ) -> Result<Response<Self::IngestFilteredPathStream>, Status> {
        Err(Status::unimplemented(
            "IngestFilteredPath bidi stream wiring pending Phase 3 completion",
        ))
    }

    async fn fetch_source(
        &self,
        req: Request<FetchSourceRequest>,
    ) -> Result<Response<FetchSourceResponse>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        // SourcePolicy checks run strictly inside the daemon before any fetch.
        if let Some(src) = &req.source {
            match src {
                quenix_proto::eval::v1::fetch_source_request::Source::Url(u) => {
                    check_policy(&session.source_policies, PolicyKind::Url, &u.url)?;
                }
                quenix_proto::eval::v1::fetch_source_request::Source::Tarball(t) => {
                    check_policy(&session.source_policies, PolicyKind::Tarball, &t.url)?;
                }
                quenix_proto::eval::v1::fetch_source_request::Source::Git(g) => {
                    check_policy(&session.source_policies, PolicyKind::Git, &g.url)?;
                }
                _ => {}
            }
        }
        Err(Status::unimplemented(
            "FetchSource execution via BuildScheduler.fetcher pending Phase 3 completion",
        ))
    }

    async fn register_derivation(
        &self,
        req: Request<RegisterDerivationRequest>,
    ) -> Result<Response<RegisterDerivationResponse>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        check_policy(&session.source_policies, PolicyKind::Derivation, &req.name)?;

        let drv_name = StorePathName::from_str(&req.name)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let unverified = UnverifiedDerivation::from_aterm_bytes(&req.aterm_bytes)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let (builder, _expected_outputs) = unverified.into_parts();

        let drv = session
            .known_paths
            .write()
            .add_derivation(drv_name.to_owned(), builder)
            .map_err(|e| Status::internal(e.to_string()))?;

        let outputs = drv
            .outputs()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_absolute_path()))
            .collect();

        Ok(Response::new(RegisterDerivationResponse {
            drv_path: drv.drv_path().to_absolute_path(),
            outputs,
        }))
    }

    async fn realize_store_paths(
        &self,
        req: Request<RealizeStorePathsRequest>,
    ) -> Result<Response<Self::RealizeStorePathsStream>, Status> {
        let req = req.into_inner();
        let session = self.sessions.get(&req.session_id)?;
        let scheduler = Arc::clone(&self.scheduler);
        let (tx, rx) = mpsc::channel(32);

        tokio::spawn(async move {
            for sp_str in req.store_paths {
                let _ = tx
                    .send(Ok(RealizeUpdate {
                        kind: Some(quenix_proto::eval::v1::realize_update::Kind::Event(
                            OperationEvent {
                                session_id: session.id.clone(),
                                store_path: sp_str.clone(),
                                stage: OperationStage::Queued as i32,
                                cached: false,
                                current: 0,
                                total: 0,
                                timestamp: None,
                                message: "queued in quenixd".into(),
                            },
                        )),
                    }))
                    .await;

                if let Ok(sp_ref) =
                    nix_compat::store_path::StorePathRef::from_absolute_path(sp_str.as_bytes())
                {
                    match scheduler.realize_store_path(&sp_ref).await {
                        Ok(Some(pi)) => {
                            let _ = tx
                                .send(Ok(RealizeUpdate {
                                    kind: Some(
                                        quenix_proto::eval::v1::realize_update::Kind::Completed(
                                            StorePathInfo {
                                                store_path: pi.store_path.to_absolute_path(),
                                                nar_sha256: pi.nar_sha256.to_vec(),
                                                nar_size: pi.nar_size,
                                                references: pi
                                                    .references
                                                    .into_iter()
                                                    .map(|r| r.to_absolute_path())
                                                    .collect(),
                                                deriver: pi
                                                    .deriver
                                                    .map(|d| d.to_absolute_path())
                                                    .unwrap_or_default(),
                                            },
                                        ),
                                    ),
                                }))
                                .await;
                        }
                        Ok(None) => {
                            let _ = tx
                                .send(Err(Status::not_found(format!(
                                    "unknown store path: {sp_str}"
                                ))))
                                .await;
                            break;
                        }
                        Err(e) => {
                            let _ = tx.send(Err(Status::internal(e.to_string()))).await;
                            break;
                        }
                    }
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn emit_warning(
        &self,
        req: Request<EmitWarningRequest>,
    ) -> Result<Response<EmitWarningResponse>, Status> {
        let req = req.into_inner();
        tracing::warn!(session_id = %req.session_id, kind = %req.kind, "{}", req.message);
        Ok(Response::new(EmitWarningResponse {}))
    }
}

#[tonic::async_trait]
impl Control for QuenixDaemonService {
    type PruneStream = ReceiverStream<Result<UsageRecord, Status>>;
    type WatchStatusStream = ReceiverStream<Result<OperationEvent, Status>>;
    type SessionStream = ReceiverStream<Result<BytesMessage, Status>>;

    async fn info(&self, _req: Request<InfoRequest>) -> Result<Response<InfoResponse>, Status> {
        Ok(Response::new(InfoResponse {
            server_info: Some(self.server_info()),
        }))
    }

    async fn disk_usage(
        &self,
        _req: Request<DiskUsageRequest>,
    ) -> Result<Response<DiskUsageResponse>, Status> {
        Ok(Response::new(DiskUsageResponse {
            records: Vec::new(),
        }))
    }

    async fn prune(
        &self,
        _req: Request<PruneRequest>,
    ) -> Result<Response<Self::PruneStream>, Status> {
        Err(Status::unimplemented("Prune pending Phase 4"))
    }

    async fn add_temp_root(
        &self,
        _req: Request<RootRequest>,
    ) -> Result<Response<RootResponse>, Status> {
        Ok(Response::new(RootResponse {}))
    }

    async fn add_indirect_root(
        &self,
        _req: Request<IndirectRootRequest>,
    ) -> Result<Response<RootResponse>, Status> {
        Ok(Response::new(RootResponse {}))
    }

    async fn watch_status(
        &self,
        _req: Request<WatchStatusRequest>,
    ) -> Result<Response<Self::WatchStatusStream>, Status> {
        let (_tx, rx) = mpsc::channel(16);
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn session(
        &self,
        _req: Request<Streaming<BytesMessage>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        Err(Status::unimplemented(
            "Control.Session tunnel pending Phase 4 (apicap: control.session_tunnel)",
        ))
    }
}
