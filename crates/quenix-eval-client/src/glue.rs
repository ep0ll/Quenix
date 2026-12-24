//! `GlueBackend` trait seam and `GrpcGlueBackend` implementation.
//!
//! Decouples Nix glue builtins (`path`, `filterSource`, `toFile`, `fetchurl`,
//! `fetchTarball`, `fetchGit`, `derivationStrict`, realization) from any concrete
//! store or network client. The evaluator only owns bytecode & filter closures;
//! `quenixd` owns `KnownPaths`, fetching, store ingestion, and builds.

use std::io;
use std::path::Path;

use bytes::Bytes;
use quenix_proto::caps;
use quenix_proto::common::v1::{
    FileType as ProtoFileType, HashDigest, OperationEvent, SourceSpan, StorePathInfo,
};
use quenix_proto::eval::v1::{
    EmitWarningRequest, ExecutableFetch, FetchSourceRequest, FetchSourceResponse,
    FilterDecision, FilteredIngestClientMessage, GitFetch, ImportPathRequest, MercurialFetch,
    NarFetch, RealizeStorePathsRequest, RegisterDerivationRequest, RegisterDerivationResponse,
    StartFilteredIngest, TarballFetch, UrlFetch, WriteTextToStoreRequest,
    fetch_source_request, filtered_ingest_client_message, filtered_ingest_server_message,
    realize_update,
};
use snix_eval::FileType;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::codec::Streaming;

use crate::io::{GrpcEvalIO, path_to_bytes, proto_to_eval_file_type, status_to_io_error};

/// Source fetch descriptors mirroring `quenix.eval.v1.FetchSourceRequest`.
#[derive(Debug, Clone)]
pub enum FetchSpec {
    Url {
        url: String,
        expected_hash: Option<HashDigest>,
    },
    Tarball {
        url: String,
        expected_nar_hash: Option<HashDigest>,
    },
    Nar {
        url: String,
        expected_nar_hash: Option<HashDigest>,
    },
    Executable {
        url: String,
        expected_nar_hash: Option<HashDigest>,
    },
    Git {
        url: String,
        rev: String,
        r#ref: String,
        submodules: bool,
        all_refs: bool,
        shallow: bool,
        expected_nar_hash: Option<HashDigest>,
    },
    Mercurial {
        url: String,
        rev: String,
        expected_nar_hash: Option<HashDigest>,
    },
}

/// Step result from a live bidirectional `IngestFilteredPath` stream.
pub enum FilteredIngestStep {
    Query {
        query_id: u64,
        path: Bytes,
        file_type: FileType,
    },
    Done(StorePathInfo),
}

/// Step-by-step driver for `EvalBridge.IngestFilteredPath`.
///
/// Allows the evaluator's `GenCo` coroutine to evaluate the Nix filter closure
/// natively on the VM thread between daemon directory-walk queries.
pub struct FilteredIngestSession {
    rt: Handle,
    tx: mpsc::Sender<FilteredIngestClientMessage>,
    stream: Streaming<quenix_proto::eval::v1::FilteredIngestServerMessage>,
}

impl FilteredIngestSession {
    /// Wait for the next directory entry query or final `StorePathInfo`.
    pub fn next_step(&mut self) -> io::Result<FilteredIngestStep> {
        let msg = self
            .rt
            .block_on(self.stream.message())
            .map_err(status_to_io_error)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "IngestFilteredPath ended without returning StorePathInfo",
                )
            })?;

        match msg.kind {
            Some(filtered_ingest_server_message::Kind::Query(q)) => {
                let ft = ProtoFileType::try_from(q.file_type).unwrap_or(ProtoFileType::Unknown);
                Ok(FilteredIngestStep::Query {
                    query_id: q.query_id,
                    path: q.path,
                    file_type: proto_to_eval_file_type(ft),
                })
            }
            Some(filtered_ingest_server_message::Kind::Result(info)) => {
                Ok(FilteredIngestStep::Done(info))
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty server message on IngestFilteredPath stream",
            )),
        }
    }

    /// Send the Nix filter closure's boolean verdict back to `quenixd`.
    pub fn send_decision(&self, query_id: u64, keep: bool) -> io::Result<()> {
        let reply = FilteredIngestClientMessage {
            kind: Some(filtered_ingest_client_message::Kind::Decision(
                FilterDecision { query_id, keep },
            )),
        };
        self.rt
            .block_on(self.tx.send(reply))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "filter stream closed"))
    }
}

/// Abstract backend for store ingestion, fetching, derivation registration, and realization.
pub trait GlueBackend {
    fn import_path(
        &self,
        path: &Path,
        name: Option<&[u8]>,
        recursive: bool,
        expected_hash: Option<HashDigest>,
    ) -> io::Result<StorePathInfo>;

    fn write_text_to_store(
        &self,
        name: &[u8],
        content: &[u8],
        references: Vec<String>,
    ) -> io::Result<StorePathInfo>;

    /// Walk directory on daemon while executing Nix filter closure locally in the evaluator.
    fn ingest_filtered_path(
        &self,
        path: &Path,
        name: Option<&[u8]>,
        recursive: bool,
        expected_hash: Option<HashDigest>,
        predicate: &mut dyn FnMut(&[u8], FileType) -> io::Result<bool>,
    ) -> io::Result<StorePathInfo>;

    fn fetch_source(
        &self,
        name: Option<String>,
        allow_lazy: bool,
        spec: FetchSpec,
    ) -> io::Result<FetchSourceResponse>;

    fn register_derivation(
        &self,
        name: &str,
        aterm_bytes: Bytes,
    ) -> io::Result<RegisterDerivationResponse>;

    fn realize_store_paths(
        &self,
        store_paths: Vec<String>,
        keep_going: bool,
        on_event: &mut dyn FnMut(OperationEvent),
    ) -> io::Result<Vec<StorePathInfo>>;

    fn emit_warning(
        &self,
        kind: &str,
        message: &str,
        span: Option<SourceSpan>,
    ) -> io::Result<()>;
}

/// Concrete [`GlueBackend`] communicating exclusively over `EvalBridge` gRPC.
#[derive(Clone)]
pub struct GrpcGlueBackend {
    io: GrpcEvalIO,
}

impl GrpcGlueBackend {
    pub fn new(io: GrpcEvalIO) -> Self {
        Self { io }
    }

    pub fn eval_io(&self) -> &GrpcEvalIO {
        &self.io
    }

    /// Open a step-by-step bidirectional `IngestFilteredPath` stream.
    ///
    /// Used by `builtins.path { filter = ...; }` and `builtins.filterSource`
    /// so the VM coroutine can evaluate the Nix filter closure for every entry.
    pub fn start_filtered_ingest(
        &self,
        path: &Path,
        name: Option<&[u8]>,
        recursive: bool,
        expected_hash: Option<HashDigest>,
    ) -> io::Result<FilteredIngestSession> {
        if !self.io.has_cap(caps::INGEST_FILTERED_STREAM) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "daemon does not advertise ingest.filtered_stream capability",
            ));
        }

        let mut client = self.io.client_handle();
        let (tx, rx) = mpsc::channel::<FilteredIngestClientMessage>(32);

        let start = FilteredIngestClientMessage {
            kind: Some(filtered_ingest_client_message::Kind::Start(
                StartFilteredIngest {
                    session_id: self.io.session_id().to_string(),
                    path: path_to_bytes(path),
                    name: name.map(Bytes::copy_from_slice).unwrap_or_default(),
                    has_filter: true,
                    recursive,
                    expected_hash,
                },
            )),
        };

        let rt = self.io.rt().clone();
        let stream = rt.block_on(async move {
            tx.send(start)
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "filter stream closed"))?;

            let stream = client
                .ingest_filtered_path(ReceiverStream::new(rx))
                .await
                .map_err(status_to_io_error)?
                .into_inner();

            Ok::<_, io::Error>((tx, stream))
        })?;

        Ok(FilteredIngestSession {
            rt,
            tx: stream.0,
            stream: stream.1,
        })
    }
}

impl GlueBackend for GrpcGlueBackend {
    fn import_path(
        &self,
        path: &Path,
        name: Option<&[u8]>,
        recursive: bool,
        expected_hash: Option<HashDigest>,
    ) -> io::Result<StorePathInfo> {
        let mut client = self.io.client_handle();
        let req = ImportPathRequest {
            session_id: self.io.session_id().to_string(),
            path: path_to_bytes(path),
            name: name.map(Bytes::copy_from_slice).unwrap_or_default(),
            recursive,
            expected_hash,
        };

        self.io
            .rt()
            .block_on(client.import_path(req))
            .map(|r| r.into_inner())
            .map_err(status_to_io_error)
    }

    fn write_text_to_store(
        &self,
        name: &[u8],
        content: &[u8],
        references: Vec<String>,
    ) -> io::Result<StorePathInfo> {
        let mut client = self.io.client_handle();
        let req = WriteTextToStoreRequest {
            session_id: self.io.session_id().to_string(),
            name: Bytes::copy_from_slice(name),
            content: Bytes::copy_from_slice(content),
            references,
        };

        self.io
            .rt()
            .block_on(client.write_text_to_store(req))
            .map(|r| r.into_inner())
            .map_err(status_to_io_error)
    }

    fn ingest_filtered_path(
        &self,
        path: &Path,
        name: Option<&[u8]>,
        recursive: bool,
        expected_hash: Option<HashDigest>,
        predicate: &mut dyn FnMut(&[u8], FileType) -> io::Result<bool>,
    ) -> io::Result<StorePathInfo> {
        let mut session = self.start_filtered_ingest(path, name, recursive, expected_hash)?;
        loop {
            match session.next_step()? {
                FilteredIngestStep::Query {
                    query_id,
                    path,
                    file_type,
                } => {
                    let keep = predicate(&path, file_type)?;
                    session.send_decision(query_id, keep)?;
                }
                FilteredIngestStep::Done(info) => return Ok(info),
            }
        }
    }

    fn fetch_source(
        &self,
        name: Option<String>,
        allow_lazy: bool,
        spec: FetchSpec,
    ) -> io::Result<FetchSourceResponse> {
        let lazy = allow_lazy && self.io.has_cap(caps::FETCH_LAZY);
        let source = match spec {
            FetchSpec::Url { url, expected_hash } => {
                fetch_source_request::Source::Url(UrlFetch { url, expected_hash })
            }
            FetchSpec::Tarball {
                url,
                expected_nar_hash,
            } => fetch_source_request::Source::Tarball(TarballFetch {
                url,
                expected_nar_hash,
            }),
            FetchSpec::Nar {
                url,
                expected_nar_hash,
            } => fetch_source_request::Source::Nar(NarFetch {
                url,
                expected_nar_hash,
            }),
            FetchSpec::Executable {
                url,
                expected_nar_hash,
            } => fetch_source_request::Source::Executable(ExecutableFetch {
                url,
                expected_nar_hash,
            }),
            FetchSpec::Git {
                url,
                rev,
                r#ref,
                submodules,
                all_refs,
                shallow,
                expected_nar_hash,
            } => {
                if !self.io.has_cap(caps::FETCH_GIT) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "daemon does not advertise fetch.git capability",
                    ));
                }
                fetch_source_request::Source::Git(GitFetch {
                    url,
                    rev,
                    r#ref,
                    submodules,
                    all_refs,
                    shallow,
                    expected_nar_hash,
                })
            }
            FetchSpec::Mercurial {
                url,
                rev,
                expected_nar_hash,
            } => {
                if !self.io.has_cap(caps::FETCH_MERCURIAL) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "daemon does not advertise fetch.mercurial capability",
                    ));
                }
                fetch_source_request::Source::Mercurial(MercurialFetch {
                    url,
                    rev,
                    expected_nar_hash,
                })
            }
        };

        let mut client = self.io.client_handle();
        let req = FetchSourceRequest {
            session_id: self.io.session_id().to_string(),
            name: name.unwrap_or_default(),
            allow_lazy: lazy,
            source: Some(source),
        };

        self.io
            .rt()
            .block_on(client.fetch_source(req))
            .map(|r| r.into_inner())
            .map_err(status_to_io_error)
    }

    fn register_derivation(
        &self,
        name: &str,
        aterm_bytes: Bytes,
    ) -> io::Result<RegisterDerivationResponse> {
        let mut client = self.io.client_handle();
        let req = RegisterDerivationRequest {
            session_id: self.io.session_id().to_string(),
            name: name.to_string(),
            aterm_bytes,
        };

        self.io
            .rt()
            .block_on(client.register_derivation(req))
            .map(|r| r.into_inner())
            .map_err(status_to_io_error)
    }

    fn realize_store_paths(
        &self,
        store_paths: Vec<String>,
        keep_going: bool,
        on_event: &mut dyn FnMut(OperationEvent),
    ) -> io::Result<Vec<StorePathInfo>> {
        let mut client = self.io.client_handle();
        let req = RealizeStorePathsRequest {
            session_id: self.io.session_id().to_string(),
            store_paths,
            keep_going,
        };

        self.io.rt().block_on(async move {
            let mut stream = client
                .realize_store_paths(req)
                .await
                .map_err(status_to_io_error)?
                .into_inner();
            let mut completed = Vec::new();
            while let Some(update) = stream.message().await.map_err(status_to_io_error)? {
                match update.kind {
                    Some(realize_update::Kind::Event(ev)) => on_event(ev),
                    Some(realize_update::Kind::Log(_log)) => {}
                    Some(realize_update::Kind::Completed(info)) => completed.push(info),
                    None => {}
                }
            }
            Ok(completed)
        })
    }

    fn emit_warning(
        &self,
        kind: &str,
        message: &str,
        span: Option<SourceSpan>,
    ) -> io::Result<()> {
        let mut client = self.io.client_handle();
        let req = EmitWarningRequest {
            session_id: self.io.session_id().to_string(),
            kind: kind.to_string(),
            message: message.to_string(),
            span,
        };

        self.io
            .rt()
            .block_on(client.emit_warning(req))
            .map(|_| ())
            .map_err(status_to_io_error)
    }
}
