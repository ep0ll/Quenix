//! `GrpcEvalIO`: implements `snix_eval::EvalIO` strictly over `EvalBridge` gRPC.
//!
//! Zero direct host filesystem, environment, or clock access occurs here.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use bytes::Bytes;
use parking_lot::RwLock;
use quenix_proto::common::v1::{FileType as ProtoFileType, HashAlgo};
use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use quenix_proto::eval::v1::{
    FileChunk, GetEnvRequest, HashFileRequest, OpenFileRequest, PathRequest,
};
use snix_eval::{EvalIO, FileType};
use tonic::transport::Channel;

use crate::glue::SessionConfig;

/// Maps a protobuf `FileType` into `snix_eval::FileType`.
pub(crate) fn proto_to_file_type(ft: i32) -> FileType {
    match ProtoFileType::try_from(ft).unwrap_or(ProtoFileType::Unknown) {
        ProtoFileType::Directory => FileType::Directory,
        ProtoFileType::Regular => FileType::Regular,
        ProtoFileType::Symlink => FileType::Symlink,
        ProtoFileType::Unknown | ProtoFileType::Unspecified => FileType::Unknown,
    }
}

/// Converts a `tonic::Status` into an `std::io::Error` preserving standard kinds.
pub(crate) fn status_to_io_error(status: tonic::Status) -> io::Error {
    let kind = match status.code() {
        tonic::Code::NotFound => io::ErrorKind::NotFound,
        tonic::Code::PermissionDenied => io::ErrorKind::PermissionDenied,
        tonic::Code::InvalidArgument => io::ErrorKind::InvalidInput,
        tonic::Code::Unimplemented => io::ErrorKind::Unsupported,
        tonic::Code::DeadlineExceeded => io::ErrorKind::TimedOut,
        tonic::Code::FailedPrecondition => io::ErrorKind::InvalidData,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, status.message().to_string())
}

/// Streaming `std::io::Read` adapter over a `tonic::Streaming<FileChunk>`.
///
/// Avoids buffering entire files in memory when evaluating `builtins.readFile`
/// or streaming fallback `builtins.hashFile`.
struct GrpcFileReader {
    handle: tokio::runtime::Handle,
    stream: tonic::Streaming<FileChunk>,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl Read for GrpcFileReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }

        while self.pos >= self.buf.len() {
            if self.eof {
                return Ok(0);
            }
            let next = self.handle.block_on(self.stream.message());
            match next.map_err(status_to_io_error)? {
                Some(chunk) => {
                    self.buf = chunk.data;
                    self.pos = 0;
                }
                None => {
                    self.eof = true;
                    return Ok(0);
                }
            }
        }

        let remaining = &self.buf[self.pos..];
        let n = remaining.len().min(out.len());
        out[..n].copy_from_slice(&remaining[..n]);
        self.pos += n;
        Ok(n)
    }
}

/// Sandboxed `EvalIO` implementation backed exclusively by `EvalBridge`.
pub struct GrpcEvalIO {
    client: EvalBridgeClient<Channel>,
    session: SessionConfig,
    handle: tokio::runtime::Handle,
    /// Per-session cache for immutable store path existence checks.
    store_exists_cache: RwLock<HashMap<PathBuf, bool>>,
    /// Per-session cache for canonicalized paths (replaces host `std::fs::canonicalize`).
    canonicalize_cache: RwLock<HashMap<PathBuf, PathBuf>>,
}

impl GrpcEvalIO {
    pub fn new(
        client: EvalBridgeClient<Channel>,
        session: SessionConfig,
        handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            client,
            session,
            handle,
            store_exists_cache: RwLock::new(HashMap::new()),
            canonicalize_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn session_config(&self) -> &SessionConfig {
        &self.session
    }

    fn is_in_store(&self, path: &Path) -> bool {
        path.starts_with(&self.session.store_dir)
    }

    /// Daemon-provided evaluation timestamp (cached from `CreateSessionResponse`).
    /// Replaces direct `SystemTime::now()` in `builtins.currentTime`.
    pub fn current_time(&self) -> i64 {
        self.session.current_time_unix
    }

    /// Daemon-provided logical working directory (cached from `CreateSessionResponse`).
    /// Replaces direct `std::env::current_dir()` in compiler / `NIX_PATH`.
    pub fn current_dir(&self) -> PathBuf {
        self.session.current_dir.clone()
    }

    /// Daemon-side path canonicalization (replaces direct `std::fs::canonicalize`).
    pub fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if let Some(cached) = self.canonicalize_cache.read().get(path).cloned() {
            return Ok(cached);
        }

        let mut client = self.client.clone();
        let req = PathRequest {
            session_id: self.session.session_id.clone(),
            path: path.as_os_str().as_bytes().to_vec(),
            realize_if_needed: false,
            handle: String::new(),
        };

        let resp = self
            .handle
            .block_on(client.canonicalize_path(req))
            .map_err(status_to_io_error)?
            .into_inner();
        let canonical = PathBuf::from(OsString::from_vec(resp.canonical_path));
        self.canonicalize_cache
            .write()
            .insert(path.to_path_buf(), canonical.clone());
        Ok(canonical)
    }

    /// Fast-path server-side hashing when `apicap: "eval.hash_file"` is enabled.
    /// Returns `Ok(None)` if the daemon does not advertise the capability so the
    /// caller can transparently fall back to streaming `open()`.
    pub fn hash_file_remote(&self, path: &Path, algo: HashAlgo) -> io::Result<Option<Vec<u8>>> {
        if !quenix_proto::has_cap(
            &self.session.capabilities,
            quenix_proto::caps::EVAL_HASH_FILE,
        ) {
            return Ok(None);
        }

        let mut client = self.client.clone();
        let req = HashFileRequest {
            session_id: self.session.session_id.clone(),
            path: path.as_os_str().as_bytes().to_vec(),
            algo: algo as i32,
            realize_if_needed: true,
        };

        let resp = self
            .handle
            .block_on(client.hash_file(req))
            .map_err(status_to_io_error)?
            .into_inner();

        let digest = resp
            .digest
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing digest"))?;
        match digest.format {
            Some(quenix_proto::common::v1::hash_digest::Format::Raw(bytes)) => Ok(Some(bytes)),
            Some(quenix_proto::common::v1::hash_digest::Format::Encoded(s)) => {
                Ok(Some(s.into_bytes()))
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty HashDigest payload",
            )),
        }
    }
}

impl EvalIO for GrpcEvalIO {
    fn path_exists(&self, path: &Path) -> io::Result<bool> {
        if self.is_in_store(path)
            && let Some(&cached) = self.store_exists_cache.read().get(path)
        {
            return Ok(cached);
        }

        let mut client = self.client.clone();
        let req = PathRequest {
            session_id: self.session.session_id.clone(),
            path: path.as_os_str().as_bytes().to_vec(),
            realize_if_needed: true,
            handle: String::new(),
        };

        let exists = self
            .handle
            .block_on(client.path_exists(req))
            .map_err(status_to_io_error)?
            .into_inner()
            .exists;

        if self.is_in_store(path) && exists {
            self.store_exists_cache
                .write()
                .insert(path.to_path_buf(), true);
        }

        Ok(exists)
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn Read>> {
        let mut client = self.client.clone();
        let req = OpenFileRequest {
            session_id: self.session.session_id.clone(),
            path: path.as_os_str().as_bytes().to_vec(),
            offset: 0,
            length: 0,
            realize_if_needed: true,
            handle: String::new(),
        };

        let stream = self
            .handle
            .block_on(client.open_file(req))
            .map_err(status_to_io_error)?
            .into_inner();

        Ok(Box::new(GrpcFileReader {
            handle: self.handle.clone(),
            stream,
            buf: Vec::new(),
            pos: 0,
            eof: false,
        }))
    }

    fn file_type(&self, path: &Path) -> io::Result<FileType> {
        let mut client = self.client.clone();
        let req = PathRequest {
            session_id: self.session.session_id.clone(),
            path: path.as_os_str().as_bytes().to_vec(),
            realize_if_needed: true,
            handle: String::new(),
        };

        let resp = self
            .handle
            .block_on(client.stat_file(req))
            .map_err(status_to_io_error)?
            .into_inner();

        if !resp.exists {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("path does not exist: {}", path.display()),
            ));
        }

        let meta = resp
            .meta
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "missing FileMeta"))?;
        Ok(proto_to_file_type(meta.file_type))
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<(Bytes, FileType)>> {
        let mut client = self.client.clone();
        let req = PathRequest {
            session_id: self.session.session_id.clone(),
            path: path.as_os_str().as_bytes().to_vec(),
            realize_if_needed: true,
            handle: String::new(),
        };

        let resp = self
            .handle
            .block_on(client.read_dir(req))
            .map_err(status_to_io_error)?
            .into_inner();

        Ok(resp
            .entries
            .into_iter()
            .map(|e| (Bytes::from(e.name), proto_to_file_type(e.file_type)))
            .collect())
    }

    fn import_path(&self, path: &Path) -> io::Result<PathBuf> {
        let mut client = self.client.clone();
        let req = quenix_proto::eval::v1::ImportPathRequest {
            session_id: self.session.session_id.clone(),
            path: path.as_os_str().as_bytes().to_vec(),
            name: Vec::new(),
            recursive: true,
            expected_hash: None,
        };

        let info = self
            .handle
            .block_on(client.import_path(req))
            .map_err(status_to_io_error)?
            .into_inner();

        Ok(PathBuf::from(info.store_path))
    }

    fn store_dir(&self) -> Option<String> {
        Some(self.session.store_dir.clone())
    }

    fn get_env(&self, key: &OsStr) -> Option<OsString> {
        // Fast-path HOME cached from CreateSessionResponse (used by Op::ResolveHomePath).
        if key == OsStr::new("HOME") {
            return (!self.session.home_dir.as_os_str().is_empty())
                .then(|| self.session.home_dir.as_os_str().to_os_string());
        }

        let mut client = self.client.clone();
        let req = GetEnvRequest {
            session_id: self.session.session_id.clone(),
            key: key.as_bytes().to_vec(),
        };

        let resp = self.handle.block_on(client.get_env(req)).ok()?.into_inner();
        resp.found.then(|| OsString::from_vec(resp.value))
    }
}
