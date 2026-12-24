//! `GrpcGlueBackend`: routes all store ingestion, network/repo fetching,
//! derivation registration, filtered ingestion, and realization through
//! `EvalBridge` gRPC.
//!
//! `quenixd` remains the single source of truth for `KnownPaths`, store state,
//! and build execution.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use parking_lot::RwLock;
use quenix_proto::common::v1::{
    ApiCap, HashAlgo, HashDigest, SourceSpan, StorePathInfo, hash_digest,
};
use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use quenix_proto::eval::v1::{
    CreateSessionResponse, EmitWarningRequest, FetchSourceRequest, FetchSourceResponse,
    FilterDecision, FilteredIngestClientMessage, GitFetch, ImportPathRequest,
    RealizeStorePathsRequest, RegisterDerivationRequest, StartFilteredIngest, TarballFetch,
    UrlFetch, WriteTextToStoreRequest, fetch_source_request, filtered_ingest_client_message,
    filtered_ingest_server_message,
};
use snix_eval::FileType;
use tokio::sync::mpsc;
use tonic::transport::Channel;

use crate::io::{proto_to_file_type, status_to_io_error};

/// Immutable session configuration received once from `CreateSessionResponse`.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub session_id: String,
    pub store_dir: String,
    pub current_time_unix: i64,
    pub current_dir: PathBuf,
    pub nix_path: String,
    pub home_dir: PathBuf,
    pub capabilities: Vec<ApiCap>,
}

impl From<CreateSessionResponse> for SessionConfig {
    fn from(r: CreateSessionResponse) -> Self {
        Self {
            session_id: r.session_id,
            store_dir: r.store_dir,
            current_time_unix: r.current_time_unix,
            current_dir: PathBuf::from(OsString::from_vec(r.current_dir)),
            nix_path: r.nix_path,
            home_dir: PathBuf::from(OsString::from_vec(r.home_dir)),
            capabilities: r.capabilities,
        }
    }
}

/// Thin gRPC client backing all stateful/non-sandboxed Nix builtins.
pub struct GrpcGlueBackend {
    client: EvalBridgeClient<Channel>,
    session: SessionConfig,
    handle: tokio::runtime::Handle,
    /// Lightweight cache of `drv_path -> output names` from `RegisterDerivation`.
    /// Avoids duplicating full `Derivation` structs or `KnownPaths` inside the evaluator.
    drv_outputs_cache: RwLock<HashMap<String, Vec<String>>>,
}

impl GrpcGlueBackend {
    pub fn new(
        client: EvalBridgeClient<Channel>,
        session: SessionConfig,
        handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            client,
            session,
            handle,
            drv_outputs_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn session_config(&self) -> &SessionConfig {
        &self.session
    }

    pub fn get_drv_output_names(&self, drv_path: &str) -> Option<Vec<String>> {
        self.drv_outputs_cache.read().get(drv_path).cloned()
    }

    /// Registers a serialized Nix derivation ATerm inside `quenixd`'s session `KnownPaths`.
    pub fn register_derivation(
        &self,
        name: &str,
        aterm_bytes: Vec<u8>,
    ) -> io::Result<(String, BTreeMap<String, String>)> {
        let mut client = self.client.clone();
        let req = RegisterDerivationRequest {
            session_id: self.session.session_id.clone(),
            name: name.to_string(),
            aterm_bytes,
        };

        let resp = self
            .handle
            .block_on(client.register_derivation(req))
            .map_err(status_to_io_error)?
            .into_inner();

        let outputs: BTreeMap<String, String> = resp.outputs.into_iter().collect();
        let names: Vec<String> = outputs.keys().cloned().collect();
        self.drv_outputs_cache
            .write()
            .insert(resp.drv_path.clone(), names);

        Ok((resp.drv_path, outputs))
    }

    /// Explicitly triggers daemon-side realization of one or more store paths.
    pub fn realize_store_paths(&self, store_paths: Vec<String>) -> io::Result<Vec<StorePathInfo>> {
        let mut client = self.client.clone();
        let req = RealizeStorePathsRequest {
            session_id: self.session.session_id.clone(),
            store_paths,
            keep_going: false,
        };

        self.handle.block_on(async {
            let mut stream = client
                .realize_store_paths(req)
                .await
                .map_err(status_to_io_error)?
                .into_inner();
            let mut completed = Vec::new();
            while let Some(update) = stream.message().await.map_err(status_to_io_error)? {
                if let Some(quenix_proto::eval::v1::realize_update::Kind::Completed(info)) =
                    update.kind
                {
                    completed.push(info);
                }
            }
            Ok(completed)
        })
    }

    /// Calls `EvalBridge.FetchSource` for `builtins.fetchurl`.
    pub fn fetch_url(
        &self,
        url: String,
        name: Option<String>,
        expected_sha256: Option<[u8; 32]>,
    ) -> io::Result<FetchSourceResponse> {
        let allow_lazy = quenix_proto::has_cap(
            &self.session.capabilities,
            quenix_proto::caps::FETCH_LAZY,
        );
        self.fetch_source(FetchSourceRequest {
            session_id: self.session.session_id.clone(),
            name: name.unwrap_or_default(),
            allow_lazy,
            source: Some(fetch_source_request::Source::Url(UrlFetch {
                url,
                expected_hash: expected_sha256.map(|d| HashDigest {
                    algo: HashAlgo::Sha256 as i32,
                    format: Some(hash_digest::Format::Raw(d.to_vec())),
                }),
            })),
        })
    }

    /// Calls `EvalBridge.FetchSource` for `builtins.fetchTarball`.
    pub fn fetch_tarball(
        &self,
        url: String,
        name: Option<String>,
        expected_nar_sha256: Option<[u8; 32]>,
    ) -> io::Result<FetchSourceResponse> {
        let allow_lazy = quenix_proto::has_cap(
            &self.session.capabilities,
            quenix_proto::caps::FETCH_LAZY,
        );
        self.fetch_source(FetchSourceRequest {
            session_id: self.session.session_id.clone(),
            name: name.unwrap_or_default(),
            allow_lazy,
            source: Some(fetch_source_request::Source::Tarball(TarballFetch {
                url,
                expected_nar_hash: expected_nar_sha256.map(|d| HashDigest {
                    algo: HashAlgo::Sha256 as i32,
                    format: Some(hash_digest::Format::Raw(d.to_vec())),
                }),
            })),
        })
    }

    /// Calls `EvalBridge.FetchSource` for `builtins.fetchGit`.
    pub fn fetch_git(&self, req: GitFetch, name: Option<String>) -> io::Result<FetchSourceResponse> {
        self.fetch_source(FetchSourceRequest {
            session_id: self.session.session_id.clone(),
            name: name.unwrap_or_else(|| "source".to_string()),
            allow_lazy: false,
            source: Some(fetch_source_request::Source::Git(req)),
        })
    }

    fn fetch_source(&self, req: FetchSourceRequest) -> io::Result<FetchSourceResponse> {
        let mut client = self.client.clone();
        self.handle
            .block_on(client.fetch_source(req))
            .map_err(status_to_io_error)
            .map(|r| r.into_inner())
    }

    /// Unfiltered ingestion (`builtins.path` without filter / `EvalIO::import_path`).
    pub fn import_path(
        &self,
        path: &Path,
        name: Option<&[u8]>,
        recursive: bool,
        expected_sha256: Option<[u8; 32]>,
    ) -> io::Result<StorePathInfo> {
        let mut client = self.client.clone();
        let req = ImportPathRequest {
            session_id: self.session.session_id.clone(),
            path: path.as_os_str().as_bytes().to_vec(),
            name: name.map(|n| n.to_vec()).unwrap_or_default(),
            recursive,
            expected_hash: expected_sha256.map(|d| HashDigest {
                algo: HashAlgo::Sha256 as i32,
                format: Some(hash_digest::Format::Raw(d.to_vec())),
            }),
        };

        self.handle
            .block_on(client.import_path(req))
            .map_err(status_to_io_error)
            .map(|r| r.into_inner())
    }

    /// Writes literal text to the store (`builtins.toFile`).
    pub fn write_text_to_store(
        &self,
        name: &[u8],
        content: &[u8],
        references: Vec<String>,
    ) -> io::Result<StorePathInfo> {
        let mut client = self.client.clone();
        let req = WriteTextToStoreRequest {
            session_id: self.session.session_id.clone(),
            name: name.to_vec(),
            content: content.to_vec(),
            references,
        };

        self.handle
            .block_on(client.write_text_to_store(req))
            .map_err(status_to_io_error)
            .map(|r| r.into_inner())
    }

    /// Bidirectional streaming ingestion for `builtins.filterSource` and
    /// `builtins.path { filter = ...; }`.
    ///
    /// The daemon walks the filesystem; for each entry it sends a `FilterQuery`.
    /// This method invokes the caller-provided closure (which runs the Nix
    /// function inside the evaluator VM) and replies with `FilterDecision`.
    pub async fn ingest_filtered_path<F>(
        &self,
        path: &Path,
        name: Option<&[u8]>,
        recursive: bool,
        expected_sha256: Option<[u8; 32]>,
        mut should_keep: F,
    ) -> io::Result<StorePathInfo>
    where
        F: AsyncFnMut(PathBuf, FileType) -> io::Result<bool>,
    {
        if !quenix_proto::has_cap(
            &self.session.capabilities,
            quenix_proto::caps::INGEST_FILTERED_STREAM,
        ) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "daemon does not support ingest.filtered_stream",
            ));
        }

        let (tx, mut rx) = mpsc::channel::<FilteredIngestClientMessage>(32);
        let outbound = async_stream_from_mpsc(rx);

        tx.send(FilteredIngestClientMessage {
            kind: Some(filtered_ingest_client_message::Kind::Start(
                StartFilteredIngest {
                    session_id: self.session.session_id.clone(),
                    path: path.as_os_str().as_bytes().to_vec(),
                    name: name.map(|n| n.to_vec()).unwrap_or_default(),
                    has_filter: true,
                    recursive,
                    expected_hash: expected_sha256.map(|d| HashDigest {
                        algo: HashAlgo::Sha256 as i32,
                        format: Some(hash_digest::Format::Raw(d.to_vec())),
                    }),
                },
            )),
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "filter stream closed"))?;

        let mut client = self.client.clone();
        let mut inbound = client
            .ingest_filtered_path(outbound)
            .await
            .map_err(status_to_io_error)?
            .into_inner();

        while let Some(msg) = inbound.message().await.map_err(status_to_io_error)? {
            match msg.kind {
                Some(filtered_ingest_server_message::Kind::Query(q)) => {
                    let entry_path = PathBuf::from(OsString::from_vec(q.path));
                    let ftype = proto_to_file_type(q.file_type);
                    let keep = should_keep(entry_path, ftype).await?;
                    tx.send(FilteredIngestClientMessage {
                        kind: Some(filtered_ingest_client_message::Kind::Decision(
                            FilterDecision {
                                query_id: q.query_id,
                                keep,
                            },
                        )),
                    })
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "filter stream closed")
                    })?;
                }
                Some(filtered_ingest_server_message::Kind::Result(info)) => {
                    return Ok(info);
                }
                None => {}
            }
        }

        Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "daemon closed IngestFilteredPath stream without returning StorePathInfo",
        ))
    }

    pub fn emit_warning(&self, kind: &str, message: &str, span: Option<SourceSpan>) {
        let mut client = self.client.clone();
        let req = EmitWarningRequest {
            session_id: self.session.session_id.clone(),
            kind: kind.to_string(),
            message: message.to_string(),
            span,
        };
        let _ = self.handle.block_on(client.emit_warning(req));
    }
}

/// Minimal `futures::Stream` wrapper over `tokio::sync::mpsc::Receiver` so we
/// avoid pulling in `tokio-stream` in `quenix-eval-client`.
fn async_stream_from_mpsc(
    mut rx: mpsc::Receiver<FilteredIngestClientMessage>,
) -> impl futures_core::Stream<Item = FilteredIngestClientMessage> {
    struct ReceiverStream<T>(mpsc::Receiver<T>);
    impl<T> futures_core::Stream for ReceiverStream<T> {
        type Item = T;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.0.poll_recv(cx)
        }
    }
    ReceiverStream(rx)
}
