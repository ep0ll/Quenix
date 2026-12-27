//! Sandboxed `snix_eval::EvalIO` implementation backed exclusively by `EvalBridge` gRPC.
//!
//! Zero direct host filesystem, environment variable, or wall-clock calls occur here.
//! Session metadata (`store_dir`, `current_time_unix`, `current_dir`, `nix_path`,
//! `home_dir`, `capabilities`) is cached from `CreateSessionResponse` and read results
//! are cached per session to eliminate redundant gRPC round-trips during `nixpkgs` evaluation.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Cursor};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use quenix_proto::caps;
use quenix_proto::common::v1::{ApiCap, FileType as ProtoFileType, HashAlgo, HashDigest};
use quenix_proto::eval::v1::eval_bridge_client::EvalBridgeClient;
use quenix_proto::eval::v1::{
    CanonicalizePathResponse, CreateSessionResponse, GetEnvRequest, HashFileRequest,
    ImportPathRequest, OpenFileRequest, PathRequest,
};
use snix_eval::{EvalIO, FileType};
use tokio::runtime::Handle;
use tonic::transport::Channel;

const COREPKGS_DIR: &str = "/__corepkgs__";
const COREPKGS_FETCHURL: &str = "/__corepkgs__/fetchurl.nix";
const COREPKGS_FETCHURL_SRC: &[u8] = include_bytes!("../../../deps/snix/snix/glue/src/fetchurl.nix");
const MAX_CACHED_FILE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
struct IoCache {
    path_exists: HashMap<PathBuf, bool>,
    file_type: HashMap<PathBuf, Option<ProtoFileType>>,
    read_dir: HashMap<PathBuf, Vec<(Bytes, ProtoFileType)>>,
    canonicalize: HashMap<PathBuf, PathBuf>,
    files: HashMap<PathBuf, Bytes>,
}

/// Cached session state returned upfront by `EvalBridge.CreateSession`.
#[derive(Debug, Clone)]
pub struct SessionContext {
    pub session_id: String,
    pub store_dir: String,
    pub current_time_unix: i64,
    pub current_dir: PathBuf,
    pub nix_path: Option<String>,
    pub home_dir: Option<OsString>,
    pub capabilities: Vec<ApiCap>,
}

impl SessionContext {
    pub fn from_response(resp: CreateSessionResponse) -> Self {
        let current_dir = if resp.current_dir.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(OsString::from_vec(resp.current_dir.to_vec()))
        };
        let nix_path = (!resp.nix_path.is_empty()).then_some(resp.nix_path);
        let home_dir = (!resp.home_dir.is_empty())
            .then(|| OsString::from_vec(resp.home_dir.to_vec()));

        Self {
            session_id: resp.session_id,
            store_dir: resp.store_dir,
            current_time_unix: resp.current_time_unix,
            current_dir,
            nix_path,
            home_dir,
            capabilities: resp.capabilities,
        }
    }

    pub fn has_cap(&self, id: &str) -> bool {
        quenix_proto::has_cap(&self.capabilities, id)
    }
}

/// Pure gRPC-backed implementation of [`snix_eval::EvalIO`] with per-session read caching.
#[derive(Clone)]
pub struct GrpcEvalIO {
    client: Arc<Mutex<EvalBridgeClient<Channel>>>,
    rt: Handle,
    session: Arc<SessionContext>,
    cache: Arc<RwLock<IoCache>>,
}

impl GrpcEvalIO {
    pub fn new(
        client: EvalBridgeClient<Channel>,
        rt: Handle,
        session: SessionContext,
    ) -> Self {
        Self {
            client: Arc::new(Mutex::new(client)),
            rt,
            session: Arc::new(session),
            cache: Arc::new(RwLock::new(IoCache::default())),
        }
    }

    pub fn session(&self) -> &SessionContext {
        &self.session
    }

    pub fn session_id(&self) -> &str {
        &self.session.session_id
    }

    pub fn has_cap(&self, id: &str) -> bool {
        self.session.has_cap(id)
    }

    pub fn client_handle(&self) -> EvalBridgeClient<Channel> {
        self.client.lock().clone()
    }

    pub fn rt(&self) -> &Handle {
        &self.rt
    }

    /// Daemon-provided or pure-mode-pinned Unix timestamp (seals leak #1).
    pub fn current_time_unix(&self) -> i64 {
        self.session.current_time_unix
    }

    /// Logical working directory for relative path & NIX_PATH lookup (seals leaks #4, #7).
    pub fn session_current_dir(&self) -> &Path {
        &self.session.current_dir
    }

    /// Policy-filtered `NIX_PATH` returned in `CreateSessionResponse` (seals leak #8).
    pub fn nix_path(&self) -> Option<&str> {
        self.session.nix_path.as_deref()
    }

    /// Policy-filtered `HOME` returned in `CreateSessionResponse` (`Op::ResolveHomePath`).
    pub fn home_dir(&self) -> Option<&OsStr> {
        self.session.home_dir.as_deref()
    }

    /// Canonicalize a path via `EvalBridge.CanonicalizePath` (seals leaks #2, #3, #6).
    pub fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if path.starts_with(COREPKGS_DIR) {
            return Ok(path.to_path_buf());
        }
        if let Some(cached) = self.cache.read().canonicalize.get(path) {
            return Ok(cached.clone());
        }

        let mut client = self.client_handle();
        let req = PathRequest {
            session_id: self.session.session_id.clone(),
            path: path_to_bytes(path),
            realize_if_needed: false,
            handle: String::new(),
        };

        let resp: CanonicalizePathResponse = self
            .rt
            .block_on(client.canonicalize_path(req))
            .map_err(status_to_io_error)?
            .into_inner();

        let canon = PathBuf::from(OsString::from_vec(resp.canonical_path.to_vec()));
        self.cache
            .write()
            .canonicalize
            .insert(path.to_path_buf(), canon.clone());
        Ok(canon)
    }

    /// Hash a file server-side via `EvalBridge.HashFile` when `eval.hash_file` is enabled.
    pub fn hash_file(&self, path: &Path, algo: HashAlgo) -> io::Result<Option<HashDigest>> {
        if !self.has_cap(caps::EVAL_HASH_FILE) {
            return Ok(None);
        }

        let mut client = self.client_handle();
        let req = HashFileRequest {
            session_id: self.session.session_id.clone(),
            path: path_to_bytes(path),
            algo: algo as i32,
            realize_if_needed: self.has_cap(caps::EVAL_IFD),
        };

        let resp = self
            .rt
            .block_on(client.hash_file(req))
            .map_err(status_to_io_error)?
            .into_inner();

        Ok(resp.digest)
    }

    fn realize_if_needed(&self, path: &Path) -> bool {
        self.has_cap(caps::EVAL_IFD) && path.starts_with(&self.session.store_dir)
    }
}

impl EvalIO for GrpcEvalIO {
    fn path_exists(&self, path: &Path) -> io::Result<bool> {
        if path.starts_with(COREPKGS_DIR) {
            return Ok(true);
        }
        if let Some(&exists) = self.cache.read().path_exists.get(path) {
            return Ok(exists);
        }

        let mut client = self.client_handle();
        let req = PathRequest {
            session_id: self.session.session_id.clone(),
            path: path_to_bytes(path),
            realize_if_needed: self.realize_if_needed(path),
            handle: String::new(),
        };

        let exists = match self.rt.block_on(client.path_exists(req)) {
            Ok(resp) => resp.into_inner().exists,
            Err(status)
                if status.code() == tonic::Code::NotFound
                    || status.code() == tonic::Code::PermissionDenied =>
            {
                false
            }
            Err(status) => return Err(status_to_io_error(status)),
        };
        self.cache
            .write()
            .path_exists
            .insert(path.to_path_buf(), exists);
        Ok(exists)
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn io::Read>> {
        if path == Path::new(COREPKGS_FETCHURL) {
            return Ok(Box::new(Cursor::new(COREPKGS_FETCHURL_SRC)));
        }
        if let Some(cached) = self.cache.read().files.get(path) {
            return Ok(Box::new(Cursor::new(cached.clone())));
        }

        let mut client = self.client_handle();
        let req = OpenFileRequest {
            session_id: self.session.session_id.clone(),
            path: path_to_bytes(path),
            offset: 0,
            length: 0, // 0 = read to EOF
            realize_if_needed: self.realize_if_needed(path),
            handle: String::new(),
        };

        let bytes = self
            .rt
            .block_on(async move {
                let mut stream = client.open_file(req).await?.into_inner();
                let mut buf = Vec::new();
                while let Some(chunk) = stream.message().await? {
                    buf.extend_from_slice(&chunk.data);
                }
                Ok::<_, tonic::Status>(buf)
            })
            .map_err(status_to_io_error)?;

        let shared = Bytes::from(bytes);
        {
            let mut c = self.cache.write();
            c.path_exists.insert(path.to_path_buf(), true);
            if shared.len() <= MAX_CACHED_FILE_BYTES {
                c.files.insert(path.to_path_buf(), shared.clone());
            }
        }
        Ok(Box::new(Cursor::new(shared)))
    }

    fn file_type(&self, path: &Path) -> io::Result<FileType> {
        if path == Path::new(COREPKGS_FETCHURL) {
            return Ok(FileType::Regular);
        }
        if let Some(cached) = self.cache.read().file_type.get(path) {
            return match cached {
                Some(proto_ft) => Ok(proto_to_eval_file_type(*proto_ft)),
                None => Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("path does not exist: {}", path.display()),
                )),
            };
        }

        let mut client = self.client_handle();
        let req = PathRequest {
            session_id: self.session.session_id.clone(),
            path: path_to_bytes(path),
            realize_if_needed: self.realize_if_needed(path),
            handle: String::new(),
        };

        let resp = self
            .rt
            .block_on(client.stat_file(req))
            .map_err(status_to_io_error)?
            .into_inner();

        if !resp.exists {
            let mut c = self.cache.write();
            c.path_exists.insert(path.to_path_buf(), false);
            c.file_type.insert(path.to_path_buf(), None);
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("path does not exist: {}", path.display()),
            ));
        }

        let proto_ft = resp
            .meta
            .map(|m| ProtoFileType::try_from(m.file_type).unwrap_or(ProtoFileType::Unknown))
            .unwrap_or(ProtoFileType::Unknown);

        let mut c = self.cache.write();
        c.path_exists.insert(path.to_path_buf(), true);
        c.file_type.insert(path.to_path_buf(), Some(proto_ft));
        Ok(proto_to_eval_file_type(proto_ft))
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<(Bytes, FileType)>> {
        if let Some(cached) = self.cache.read().read_dir.get(path) {
            return Ok(cached
                .iter()
                .map(|(name, proto_ft)| (name.clone(), proto_to_eval_file_type(*proto_ft)))
                .collect());
        }

        let mut client = self.client_handle();
        let req = PathRequest {
            session_id: self.session.session_id.clone(),
            path: path_to_bytes(path),
            realize_if_needed: self.realize_if_needed(path),
            handle: String::new(),
        };

        let resp = self
            .rt
            .block_on(client.read_dir(req))
            .map_err(status_to_io_error)?
            .into_inner();

        let cached_entries: Vec<(Bytes, ProtoFileType)> = resp
            .entries
            .into_iter()
            .map(|entry| {
                let ft = ProtoFileType::try_from(entry.file_type)
                    .unwrap_or(ProtoFileType::Unknown);
                (entry.name, ft)
            })
            .collect();

        let out = cached_entries
            .iter()
            .map(|(name, proto_ft)| (name.clone(), proto_to_eval_file_type(*proto_ft)))
            .collect();

        let mut c = self.cache.write();
        c.path_exists.insert(path.to_path_buf(), true);
        c.read_dir.insert(path.to_path_buf(), cached_entries);
        Ok(out)
    }

    fn import_path(&self, path: &Path) -> io::Result<PathBuf> {
        let mut client = self.client_handle();
        let req = ImportPathRequest {
            session_id: self.session.session_id.clone(),
            path: path_to_bytes(path),
            name: Bytes::new(),
            recursive: true,
            expected_hash: None,
        };

        let info = self
            .rt
            .block_on(client.import_path(req))
            .map_err(status_to_io_error)?
            .into_inner();

        Ok(PathBuf::from(info.store_path))
    }

    fn store_dir(&self) -> Option<String> {
        (!self.session.store_dir.is_empty()).then(|| self.session.store_dir.clone())
    }

    fn get_env(&self, key: &OsStr) -> Option<OsString> {
        if key == OsStr::new("HOME") && self.session.home_dir.is_some() {
            return self.session.home_dir.clone();
        }
        if key == OsStr::new("NIX_PATH") && self.session.nix_path.is_some() {
            return self.session.nix_path.as_ref().map(OsString::from);
        }

        let mut client = self.client_handle();
        let req = GetEnvRequest {
            session_id: self.session.session_id.clone(),
            key: Bytes::copy_from_slice(key.as_bytes()),
        };

        let resp = self
            .rt
            .block_on(client.get_env(req))
            .ok()?
            .into_inner();

        resp.found.then(|| OsString::from_vec(resp.value.to_vec()))
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        GrpcEvalIO::canonicalize(self, path)
    }
}

pub(crate) fn path_to_bytes(path: &Path) -> Bytes {
    Bytes::copy_from_slice(path.as_os_str().as_bytes())
}

pub(crate) fn proto_to_eval_file_type(ft: ProtoFileType) -> FileType {
    match ft {
        ProtoFileType::Regular => FileType::Regular,
        ProtoFileType::Directory => FileType::Directory,
        ProtoFileType::Symlink => FileType::Symlink,
        ProtoFileType::Unknown | ProtoFileType::Unspecified => FileType::Unknown,
    }
}

pub(crate) fn status_to_io_error(status: tonic::Status) -> io::Error {
    let kind = match status.code() {
        tonic::Code::NotFound => io::ErrorKind::NotFound,
        tonic::Code::PermissionDenied => io::ErrorKind::PermissionDenied,
        tonic::Code::InvalidArgument => io::ErrorKind::InvalidInput,
        tonic::Code::Unimplemented => io::ErrorKind::Unsupported,
        tonic::Code::FailedPrecondition => io::ErrorKind::InvalidData,
        tonic::Code::AlreadyExists => io::ErrorKind::AlreadyExists,
        tonic::Code::DeadlineExceeded => io::ErrorKind::TimedOut,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, status.message().to_string())
}
