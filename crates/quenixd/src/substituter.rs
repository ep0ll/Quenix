//! HTTP binary-cache substituter and local store materialization for `quenixd`.
//!
//! Uses a shared pooled `reqwest::Client` with keep-alive, `nix_compat::narinfo::NarInfo`
//! parsing, retry/backoff on transient HTTP errors, per-digest single-flight deduplication,
//! bounded concurrency, live log progress reporting, and in-process streaming decompression
//! (`async-compression` + `tokio-util`) matching `snix-store`'s `NixHTTPPathInfoService`—no
//! `curl` or decompressor subprocesses.

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use futures::TryStreamExt;
use futures::future::join_all;
use futures::stream::BoxStream;
use nix_compat::narinfo::{NarInfo, Signature};
use nix_compat::nixbase32;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use parking_lot::RwLock;
use quenix_proto::common::v1::LogChunk;
use reqwest::StatusCode;
use snix_castore::Node;
use snix_castore::blob_engine::BlobEngine;
use snix_castore::directoryservice::DirectoryService;
use snix_store::nar::{NarCalculationService, ingest_nar_and_hash};
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::{Error as PathInfoError, PathInfoService};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, Semaphore, broadcast};
use tonic::async_trait;
use url::Url;

use crate::session::DaemonServices;

const MAX_HTTP_ATTEMPTS: usize = 3;
const MAX_CONCURRENT_SUBSTITUTIONS: usize = 16;

fn is_transient_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(concat!("quenixd/", env!("CARGO_PKG_VERSION")))
                .pool_max_idle_per_host(16)
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(300))
                .build()
                .map_err(|e| format!("failed to build reqwest client: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn sub_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_SUBSTITUTIONS)))
}

fn emit_sub_log(logs_tx: Option<&broadcast::Sender<LogChunk>>, store_path: &str, msg: &str) {
    if let Some(tx) = logs_tx {
        let mut line = msg.to_string();
        if !line.ends_with('\n') {
            line.push('\n');
        }
        let _ = tx.send(LogChunk {
            store_path: store_path.to_string(),
            stream: 2,
            data: Bytes::from(line),
        });
    }
}

/// Shared state preventing duplicate concurrent downloads of the same store path digest
/// across parallel `BuildScheduler` input resolutions and recursive reference walks.
#[derive(Clone, Default)]
pub struct SubstituterState {
    negative_cache: Arc<RwLock<HashSet<[u8; 20]>>>,
    in_flight: Arc<Mutex<HashMap<[u8; 20], Arc<Mutex<()>>>>>,
}

impl SubstituterState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_negative(&self, digest: &[u8; 20]) -> bool {
        self.negative_cache.read().contains(digest)
    }

    pub fn mark_negative(&self, digest: [u8; 20]) {
        self.negative_cache.write().insert(digest);
    }

    pub fn clear_negative(&self, digest: &[u8; 20]) {
        self.negative_cache.write().remove(digest);
    }

    async fn lock_digest(&self, digest: [u8; 20]) -> Arc<Mutex<()>> {
        let mut map = self.in_flight.lock().await;
        map.entry(digest)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn remove_lock_if_unused(&self, digest: [u8; 20], lock: &Arc<Mutex<()>>) {
        let mut map = self.in_flight.lock().await;
        if let Some(existing) = map.get(&digest)
            && Arc::ptr_eq(existing, lock)
            && Arc::strong_count(existing) <= 2
        {
            map.remove(&digest);
        }
    }
}

async fn fetch_narinfo_text(substituter: &str, hash_part: &str) -> Option<(Url, String)> {
    let client = http_client().ok()?;
    let mut base_url = Url::parse(substituter).ok()?;
    if !base_url.path().ends_with('/') {
        let with_slash = format!("{}/", base_url.path());
        base_url.set_path(&with_slash);
    }
    let narinfo_url = base_url.join(&format!("{hash_part}.narinfo")).ok()?;

    for attempt in 0..MAX_HTTP_ATTEMPTS {
        match client.get(narinfo_url.clone()).send().await {
            Ok(resp) => {
                let status = resp.status();
                // Match Nix/Snix behavior: treat 404 and 403 as cache miss.
                if status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN {
                    return None;
                }
                if is_transient_status(status) && attempt + 1 < MAX_HTTP_ATTEMPTS {
                    let backoff = Duration::from_millis(250 * (1 << attempt));
                    tracing::debug!(
                        url = %narinfo_url,
                        status = %status,
                        attempt = attempt + 1,
                        "retrying transient narinfo fetch error"
                    );
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                if !status.is_success() {
                    return None;
                }
                let text = resp.text().await.ok()?;
                return Some((base_url, text));
            }
            Err(e) if attempt + 1 < MAX_HTTP_ATTEMPTS => {
                let backoff = Duration::from_millis(250 * (1 << attempt));
                tracing::debug!(
                    url = %narinfo_url,
                    error = %e,
                    attempt = attempt + 1,
                    "retrying narinfo fetch after network error"
                );
                tokio::time::sleep(backoff).await;
            }
            Err(_) => return None,
        }
    }
    None
}

async fn get_nar_response_with_retry(nar_url: &Url) -> Result<reqwest::Response, String> {
    let client = http_client()?;
    let mut last_err = String::new();
    for attempt in 0..MAX_HTTP_ATTEMPTS {
        match client.get(nar_url.clone()).send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }
                last_err = format!("failed to request NAR {nar_url}: status {status}");
                if is_transient_status(status) && attempt + 1 < MAX_HTTP_ATTEMPTS {
                    let backoff = Duration::from_millis(300 * (1 << attempt));
                    tracing::debug!(
                        url = %nar_url,
                        status = %status,
                        attempt = attempt + 1,
                        "retrying transient NAR fetch error"
                    );
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                return Err(last_err);
            }
            Err(e) => {
                last_err = format!("failed to request NAR {nar_url}: {e}");
                if attempt + 1 < MAX_HTTP_ATTEMPTS {
                    let backoff = Duration::from_millis(300 * (1 << attempt));
                    tokio::time::sleep(backoff).await;
                    continue;
                }
            }
        }
    }
    Err(last_err)
}

/// Scans `store_dir` for an existing entry matching the nixbase32 encoding of `digest`.
/// Returns the parsed `StorePath` if found on disk.
pub fn find_store_path_by_digest_on_disk(store_dir: &str, digest: &[u8; 20]) -> Option<StorePath> {
    let prefix = format!("{}-", nixbase32::encode(digest));
    let dir = std::fs::read_dir(store_dir.trim_end_matches('/')).ok()?;
    for entry in dir.flatten() {
        let name = entry.file_name();
        let name_bytes = name.as_bytes();
        if name_bytes.starts_with(prefix.as_bytes())
            && let Ok(sp) = StorePath::from_bytes(name_bytes)
            && sp.digest() == digest
        {
            return Some(sp);
        }
    }
    None
}

/// If `sp` exists on disk under `store_dir`, ingests it into castore and persists its
/// `PathInfo` without hitting any HTTP substituter.
pub async fn adopt_local_store_path(
    services: &DaemonServices,
    store_dir: &str,
    sp: &StorePath,
) -> Result<Option<PathInfo>, String> {
    let disk_path = Path::new(store_dir.trim_end_matches('/')).join(sp.to_string());
    if !disk_path.exists() {
        return Ok(None);
    }
    let sp_abs = sp.to_absolute_path();
    tracing::info!(store_path = %sp_abs, "adopting existing store path from disk");
    let node = snix_castore::import::fs::ingest_path(
        services.blob_engine.clone(),
        services.directory_service.clone(),
        &disk_path,
        None::<&snix_castore::refscan::ReferenceScanner<Vec<u8>>>,
    )
    .await
    .map_err(|e| {
        format!(
            "failed to ingest existing store path {}: {e}",
            disk_path.display()
        )
    })?;
    let (nar_size, nar_sha256) = services
        .nar_calculation_service
        .calculate_nar(&node)
        .await
        .map_err(|e| format!("failed to calculate NAR for {}: {e}", disk_path.display()))?;
    let info = PathInfo {
        store_path: sp.clone(),
        node,
        references: Vec::new(),
        nar_size,
        nar_sha256,
        signatures: Vec::new(),
        deriver: None,
        ca: None,
    };
    services
        .path_info_service
        .put(info.clone())
        .await
        .map_err(|e| format!("failed to store PathInfo: {e}"))?;
    Ok(Some(info))
}

/// Attempts to satisfy `store_path` by checking:
/// 1. `services.path_info_service` (already cached in daemon)
/// 2. Already present on disk under `store_dir` (e.g. from C++ Nix)
/// 3. Configured HTTP binary cache `substituters` (recursively fetching references with single-flight dedup)
///
/// Returns `Ok(Some(PathInfo))` if the path was found/substituted, or `Ok(None)` otherwise.
pub async fn substitute_or_adopt(
    services: &DaemonServices,
    store_dir: &str,
    sp: &StorePath,
) -> Result<Option<PathInfo>, String> {
    let state = SubstituterState::new();
    let visited = Arc::new(Mutex::new(HashSet::new()));
    substitute_recursive_store_path(services, store_dir, sp, visited, state, None).await
}

/// Wraps an inner [`PathInfoService`] so that `BuildScheduler` automatically fetches
/// missing dependencies from configured HTTP binary cache `substituters` before falling
/// back to building them from source.
///
/// Uses per-digest single-flight deduplication and emits progress lines to `logs_tx`.
/// `has()` deliberately delegates only to `inner` so status queries (`query_missing`)
/// never trigger network requests.
pub struct SubstitutingPathInfoService {
    inner: Arc<dyn PathInfoService>,
    blob_engine: Arc<dyn BlobEngine>,
    directory_service: Arc<dyn DirectoryService>,
    substituters: Vec<String>,
    state: SubstituterState,
    logs_tx: broadcast::Sender<LogChunk>,
}

impl SubstitutingPathInfoService {
    pub fn new(
        inner: Arc<dyn PathInfoService>,
        blob_engine: Arc<dyn BlobEngine>,
        directory_service: Arc<dyn DirectoryService>,
        substituters: Vec<String>,
        state: SubstituterState,
        logs_tx: broadcast::Sender<LogChunk>,
    ) -> Self {
        Self {
            inner,
            blob_engine,
            directory_service,
            substituters,
            state,
            logs_tx,
        }
    }
}

#[async_trait]
impl PathInfoService for SubstitutingPathInfoService {
    async fn get(&self, digest: [u8; 20]) -> Result<Option<PathInfo>, PathInfoError> {
        if let Some(existing) = self.inner.get(digest).await? {
            return Ok(Some(existing));
        }
        if self.substituters.is_empty() || self.state.is_negative(&digest) {
            return Ok(None);
        }

        let visited = Arc::new(Mutex::new(HashSet::new()));
        match substitute_digest_recursive(
            &self.blob_engine,
            &self.directory_service,
            &self.inner,
            &self.substituters,
            digest,
            visited,
            self.state.clone(),
            Some(&self.logs_tx),
        )
        .await
        {
            Ok(Some(info)) => Ok(Some(info)),
            Ok(None) => Ok(None),
            Err(e) => {
                tracing::warn!(
                    hash_part = %nixbase32::encode(&digest),
                    error = %e,
                    "substituter lookup failed; falling back to build"
                );
                Ok(None)
            }
        }
    }

    async fn has(&self, digest: [u8; 20]) -> Result<bool, PathInfoError> {
        self.inner.has(digest).await
    }

    async fn put(&self, path_info: PathInfo) -> Result<PathInfo, PathInfoError> {
        self.state.clear_negative(path_info.store_path.digest());
        self.inner.put(path_info).await
    }

    fn list(&self) -> BoxStream<'static, Result<PathInfo, PathInfoError>> {
        self.inner.list()
    }

    fn nar_calculation_service(&self) -> Option<Arc<dyn NarCalculationService>> {
        self.inner.nar_calculation_service()
    }
}

fn substitute_recursive_store_path<'a>(
    services: &'a DaemonServices,
    store_dir: &'a str,
    sp: &'a StorePath,
    visited: Arc<Mutex<HashSet<[u8; 20]>>>,
    state: SubstituterState,
    logs_tx: Option<&'a broadcast::Sender<LogChunk>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<PathInfo>, String>> + Send + 'a>>
{
    Box::pin(async move {
        let digest = *sp.digest();
        let sp_abs = sp.to_absolute_path();
        if let Some(existing) = services
            .path_info_service
            .get(digest)
            .await
            .map_err(|e| format!("path_info lookup failed: {e}"))?
        {
            return Ok(Some(existing));
        }

        // If the path already exists on the host `/nix/store`, ingest into castore
        // without re-downloading.
        let disk_path = Path::new(store_dir.trim_end_matches('/')).join(sp.to_string());
        if disk_path.exists() {
            tracing::info!(store_path = %sp_abs, "found existing store path on disk");
            let node = snix_castore::import::fs::ingest_path(
                services.blob_engine.clone(),
                services.directory_service.clone(),
                &disk_path,
                None::<&snix_castore::refscan::ReferenceScanner<Vec<u8>>>,
            )
            .await
            .map_err(|e| {
                format!(
                    "failed to ingest existing store path {}: {e}",
                    disk_path.display()
                )
            })?;
            let (nar_size, nar_sha256) = services
                .nar_calculation_service
                .calculate_nar(&node)
                .await
                .map_err(|e| {
                    format!("failed to calculate NAR for {}: {e}", disk_path.display())
                })?;
            let info = PathInfo {
                store_path: sp.clone(),
                node,
                references: Vec::new(),
                nar_size,
                nar_sha256,
                signatures: Vec::new(),
                deriver: None,
                ca: None,
            };
            services
                .path_info_service
                .put(info.clone())
                .await
                .map_err(|e| format!("failed to store PathInfo: {e}"))?;
            return Ok(Some(info));
        }

        if services.substituters.is_empty() {
            return Ok(None);
        }

        substitute_digest_recursive(
            &services.blob_engine,
            &services.directory_service,
            &services.path_info_service,
            &services.substituters,
            digest,
            visited,
            state,
            logs_tx,
        )
        .await
    })
}

fn substitute_digest_recursive<'a>(
    blob_engine: &'a Arc<dyn BlobEngine>,
    directory_service: &'a Arc<dyn DirectoryService>,
    path_info_service: &'a Arc<dyn PathInfoService>,
    substituters: &'a [String],
    digest: [u8; 20],
    visited: Arc<Mutex<HashSet<[u8; 20]>>>,
    state: SubstituterState,
    logs_tx: Option<&'a broadcast::Sender<LogChunk>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<PathInfo>, String>> + Send + 'a>>
{
    Box::pin(async move {
        let inserted = {
            let mut v = visited.lock().await;
            v.insert(digest)
        };
        if !inserted {
            return path_info_service
                .get(digest)
                .await
                .map_err(|e| format!("path_info lookup failed: {e}"));
        }

        // Fast-path before taking the per-digest single-flight lock.
        if let Some(existing) = path_info_service
            .get(digest)
            .await
            .map_err(|e| format!("path_info lookup failed: {e}"))?
        {
            return Ok(Some(existing));
        }
        if substituters.is_empty() || state.is_negative(&digest) {
            return Ok(None);
        }

        // Single-flight lock: only one task downloads/ingests a given digest at a time.
        let digest_lock = state.lock_digest(digest).await;
        let _guard = digest_lock.lock().await;

        let res = substitute_digest_locked(
            blob_engine,
            directory_service,
            path_info_service,
            substituters,
            digest,
            visited,
            state.clone(),
            logs_tx,
        )
        .await;

        drop(_guard);
        state.remove_lock_if_unused(digest, &digest_lock).await;
        res
    })
}

#[allow(clippy::too_many_arguments)]
async fn substitute_digest_locked(
    blob_engine: &Arc<dyn BlobEngine>,
    directory_service: &Arc<dyn DirectoryService>,
    path_info_service: &Arc<dyn PathInfoService>,
    substituters: &[String],
    digest: [u8; 20],
    visited: Arc<Mutex<HashSet<[u8; 20]>>>,
    state: SubstituterState,
    logs_tx: Option<&broadcast::Sender<LogChunk>>,
) -> Result<Option<PathInfo>, String> {
    if let Some(existing) = path_info_service
        .get(digest)
        .await
        .map_err(|e| format!("path_info lookup failed: {e}"))?
    {
        return Ok(Some(existing));
    }

    if substituters.is_empty() || state.is_negative(&digest) {
        return Ok(None);
    }

    let hash_part = nixbase32::encode(&digest);
    let mut found: Option<(Url, String)> = None;
    for sub in substituters {
        if let Some(res) = fetch_narinfo_text(sub, &hash_part).await {
            found = Some(res);
            break;
        }
    }

    let Some((base_url, narinfo_text)) = found else {
        state.mark_negative(digest);
        return Ok(None);
    };

    let narinfo = NarInfo::parse(&narinfo_text)
        .map_err(|e| format!("failed to parse narinfo for {hash_part}: {e}"))?;

    if narinfo.store_path.digest() != &digest {
        return Err(format!(
            "narinfo store path digest mismatch for {hash_part}: got {}",
            narinfo.store_path
        ));
    }

    let sp_abs = narinfo.store_path.to_absolute_path();
    let ref_paths: Vec<StorePath> = narinfo
        .references
        .iter()
        .filter(|r| r.digest() != narinfo.store_path.digest())
        .map(|r| r.to_owned())
        .collect();

    // Fetch references concurrently (deduplicated by `state` + `visited`, bounded by semaphore).
    let ref_futs = ref_paths.iter().map(|ref_sp| {
        let visited = visited.clone();
        let state = state.clone();
        async move {
            substitute_digest_recursive(
                blob_engine,
                directory_service,
                path_info_service,
                substituters,
                *ref_sp.digest(),
                visited,
                state,
                logs_tx,
            )
            .await
        }
    });
    for res in join_all(ref_futs).await {
        let _ = res?;
    }

    // Acquire download semaphore only around the actual NAR transfer/decompression so
    // awaiting references never deadlocks the semaphore.
    let _permit = sub_semaphore()
        .acquire()
        .await
        .map_err(|e| format!("substituter semaphore closed: {e}"))?;

    let nar_url = base_url
        .join(narinfo.url)
        .map_err(|e| format!("invalid NAR URL '{}': {e}", narinfo.url))?;

    tracing::info!(
        store_path = %narinfo.store_path,
        substituter = %base_url,
        compression = ?narinfo.compression,
        "substituting store path from binary cache"
    );
    emit_sub_log(
        logs_tx,
        &sp_abs,
        &format!("copying from {base_url}"),
    );

    let resp = get_nar_response_with_retry(&nar_url).await?;

    let body_reader = tokio_util::io::StreamReader::new(resp.bytes_stream().map_err(|e| {
        let e = e.without_url();
        io::Error::new(io::ErrorKind::BrokenPipe, e.to_string())
    }));

    // In-process streaming decompression matching `snix-store`'s `NixHTTPPathInfoService`.
    let mut reader: Box<dyn AsyncRead + Send + Unpin> = match narinfo.compression {
        None | Some("none") => Box::new(body_reader),
        Some("bzip2") | Some("bz2") => {
            Box::new(async_compression::tokio::bufread::BzDecoder::new(body_reader))
        }
        Some("gzip") | Some("gz") => {
            Box::new(async_compression::tokio::bufread::GzipDecoder::new(body_reader))
        }
        Some("xz") => {
            Box::new(async_compression::tokio::bufread::XzDecoder::new(body_reader))
        }
        Some("zstd") => {
            let mut decoder =
                async_compression::tokio::bufread::ZstdDecoder::new(body_reader);
            decoder.multiple_members(true);
            Box::new(decoder)
        }
        Some(other) => {
            return Err(format!(
                "unsupported NAR compression '{other}' for {nar_url}"
            ));
        }
    };

    let (root_node, actual_sha256, actual_size) = ingest_nar_and_hash(
        blob_engine.clone(),
        directory_service,
        &mut reader,
        &narinfo.ca,
    )
    .await
    .map_err(|e| format!("NAR ingestion failed for {nar_url}: {e}"))?;

    if actual_size != narinfo.nar_size || actual_sha256 != narinfo.nar_hash {
        return Err(format!(
            "NAR hash/size mismatch for {}: expected size={} hash={}, got size={} hash={}",
            narinfo.store_path,
            narinfo.nar_size,
            NixHash::Sha256(narinfo.nar_hash).to_nix_nixbase32(),
            actual_size,
            NixHash::Sha256(actual_sha256).to_nix_nixbase32(),
        ));
    }

    let info = PathInfo {
        store_path: narinfo.store_path.to_owned(),
        node: root_node,
        references: ref_paths,
        nar_size: actual_size,
        nar_sha256: actual_sha256,
        signatures: narinfo
            .signatures
            .into_iter()
            .map(|s| Signature::<String>::new(s.name().to_string(), s.bytes().to_owned()))
            .collect(),
        deriver: narinfo.deriver.as_ref().map(|d| d.to_owned()),
        ca: narinfo.ca,
    };
    path_info_service
        .put(info.clone())
        .await
        .map_err(|e| format!("failed to persist PathInfo: {e}"))?;

    Ok(Some(info))
}

/// Materializes a [`PathInfo`] and all of its recursive `references` from castore
/// into `dest_root`. Returns the materialized path of the root `info`.
pub async fn materialize_closure(
    services: &DaemonServices,
    info: &PathInfo,
    dest_root: &Path,
) -> Result<PathBuf, String> {
    let mut visited = HashSet::new();
    let mut queue = vec![info.clone()];
    let mut root_dest = None;

    while let Some(cur) = queue.pop() {
        let key = cur.store_path.to_absolute_path();
        if !visited.insert(key) {
            continue;
        }
        let dest = materialize_path_info(services, &cur, dest_root).await?;
        if root_dest.is_none() {
            root_dest = Some(dest);
        }
        for ref_sp in &cur.references {
            if let Ok(Some(ref_info)) = services.path_info_service.get(*ref_sp.digest()).await {
                queue.push(ref_info);
            }
        }
    }

    Ok(root_dest.unwrap_or_else(|| dest_root.join(info.store_path.to_string())))
}

/// Materializes a [`PathInfo`] from castore to a real directory/file on disk at `dest`.
/// Skips if `dest` already exists.
pub async fn materialize_path_info(
    services: &DaemonServices,
    info: &PathInfo,
    dest_root: &Path,
) -> Result<PathBuf, String> {
    let dest = dest_root.join(info.store_path.to_string());
    if dest.exists() {
        return Ok(dest);
    }
    std::fs::create_dir_all(dest_root)
        .map_err(|e| format!("failed to create {}: {e}", dest_root.display()))?;

    let tmp_dest = dest_root.join(format!(".{}.tmp-{}", info.store_path, uuid::Uuid::new_v4()));
    write_node(
        &services.blob_engine,
        &services.directory_service,
        &info.node,
        &tmp_dest,
    )
    .await?;

    if let Err(e) = std::fs::rename(&tmp_dest, &dest) {
        let _ = std::fs::remove_dir_all(&tmp_dest);
        let _ = std::fs::remove_file(&tmp_dest);
        if !dest.exists() {
            return Err(format!(
                "failed to finalize materialized path {}: {e}",
                dest.display()
            ));
        }
    }
    Ok(dest)
}

fn write_node<'a>(
    blob_engine: &'a std::sync::Arc<dyn BlobEngine>,
    directory_service: &'a std::sync::Arc<dyn DirectoryService>,
    node: &'a Node,
    dest: &'a Path,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        match node {
            Node::Directory { digest, .. } => {
                std::fs::create_dir_all(dest)
                    .map_err(|e| format!("mkdir {}: {e}", dest.display()))?;
                let dir = directory_service
                    .get(digest)
                    .await
                    .map_err(|e| format!("directory lookup failed: {e}"))?
                    .ok_or_else(|| format!("missing directory digest {digest}"))?;
                for (name, child) in dir.nodes() {
                    let name_os = std::ffi::OsStr::from_bytes(name.as_ref());
                    write_node(blob_engine, directory_service, child, &dest.join(name_os)).await?;
                }
            }
            Node::File {
                digest,
                size,
                executable,
            } => {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
                }
                let mut reader = blob_engine
                    .open_read(digest, Some(*size))
                    .await
                    .map_err(|e| format!("blob open failed: {e}"))?
                    .ok_or_else(|| format!("missing blob digest {digest}"))?;
                let mut file = tokio::fs::File::create(dest)
                    .await
                    .map_err(|e| format!("create {}: {e}", dest.display()))?;
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = reader
                        .read(&mut buf)
                        .await
                        .map_err(|e| format!("blob read failed: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    file.write_all(&buf[..n])
                        .await
                        .map_err(|e| format!("write {}: {e}", dest.display()))?;
                }
                file.flush()
                    .await
                    .map_err(|e| format!("flush {}: {e}", dest.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = if *executable { 0o755 } else { 0o644 };
                    std::fs::set_permissions(dest, std::fs::Permissions::from_mode(mode))
                        .map_err(|e| format!("chmod {}: {e}", dest.display()))?;
                }
            }
            Node::Symlink { target } => {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStrExt;
                    let target_os = std::ffi::OsStr::from_bytes(target.as_ref());
                    std::os::unix::fs::symlink(target_os, dest)
                        .map_err(|e| format!("symlink {}: {e}", dest.display()))?;
                }
            }
        }
        Ok(())
    })
}
