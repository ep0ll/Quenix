//! HTTP binary-cache substituter and local store materialization for `quenixd`.
//!
//! Uses a shared pooled `reqwest::Client` with keep-alive, `nix_compat::narinfo::NarInfo`
//! parsing, and in-process streaming decompression (`async-compression` + `tokio-util`)
//! matching `snix-store`'s `NixHTTPPathInfoService`—no `curl` or decompressor subprocesses.

use std::collections::HashSet;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::TryStreamExt;
use futures::future::join_all;
use nix_compat::narinfo::{NarInfo, Signature};
use nix_compat::nixbase32;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use reqwest::StatusCode;
use snix_castore::Node;
use snix_castore::blob_engine::BlobEngine;
use snix_castore::directoryservice::DirectoryService;
use snix_store::nar::ingest_nar_and_hash;
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::PathInfoService;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use url::Url;

use crate::session::DaemonServices;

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

async fn fetch_narinfo_text(substituter: &str, hash_part: &str) -> Option<(Url, String)> {
    let client = http_client().ok()?;
    let mut base_url = Url::parse(substituter).ok()?;
    if !base_url.path().ends_with('/') {
        let with_slash = format!("{}/", base_url.path());
        base_url.set_path(&with_slash);
    }
    let narinfo_url = base_url.join(&format!("{hash_part}.narinfo")).ok()?;
    let resp = client.get(narinfo_url).send().await.ok()?;
    // Match Nix/Snix behavior: treat 404 and 403 as cache miss.
    if resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::FORBIDDEN {
        return None;
    }
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    Some((base_url, text))
}

/// Attempts to satisfy `store_path` by checking:
/// 1. `services.path_info_service` (already cached in daemon)
/// 2. Already present on disk under `store_dir` (e.g. from C++ Nix)
/// 3. Configured HTTP binary cache `substituters` (recursively fetching references in parallel)
///
/// Returns `Ok(Some(PathInfo))` if the path was found/substituted, or `Ok(None)` otherwise.
pub async fn substitute_or_adopt(
    services: &DaemonServices,
    store_dir: &str,
    sp: &StorePath,
) -> Result<Option<PathInfo>, String> {
    let visited = Arc::new(Mutex::new(HashSet::new()));
    substitute_recursive(services, store_dir, sp, visited).await
}

fn substitute_recursive<'a>(
    services: &'a DaemonServices,
    store_dir: &'a str,
    sp: &'a StorePath,
    visited: Arc<Mutex<HashSet<String>>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<PathInfo>, String>> + Send + 'a>>
{
    Box::pin(async move {
        let sp_abs = sp.to_absolute_path();
        let inserted = {
            let mut v = visited.lock().await;
            v.insert(sp_abs.clone())
        };
        if !inserted {
            return services
                .path_info_service
                .get(*sp.digest())
                .await
                .map_err(|e| format!("path_info lookup failed: {e}"));
        }

        if let Some(existing) = services
            .path_info_service
            .get(*sp.digest())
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

        let hash_part = nixbase32::encode(sp.digest());
        let mut found: Option<(Url, String)> = None;
        for sub in &services.substituters {
            if let Some(res) = fetch_narinfo_text(sub, &hash_part).await {
                found = Some(res);
                break;
            }
        }

        let Some((base_url, narinfo_text)) = found else {
            return Ok(None);
        };

        let narinfo = NarInfo::parse(&narinfo_text)
            .map_err(|e| format!("failed to parse narinfo for {sp_abs}: {e}"))?;

        if narinfo.store_path.digest() != sp.digest() {
            return Err(format!(
                "narinfo store path digest mismatch for {sp_abs}: got {}",
                narinfo.store_path
            ));
        }

        tracing::info!(
            store_path = %narinfo.store_path,
            substituter = %base_url,
            compression = ?narinfo.compression,
            "substituting store path from binary cache"
        );

        // Fetch references concurrently (skipping self-references).
        let ref_paths: Vec<StorePath> = narinfo
            .references
            .iter()
            .filter(|r| r.digest() != narinfo.store_path.digest())
            .map(|r| r.to_owned())
            .collect();
        let ref_futs = ref_paths.iter().map(|ref_sp| {
            let visited = visited.clone();
            async move { substitute_recursive(services, store_dir, ref_sp, visited).await }
        });
        for res in join_all(ref_futs).await {
            let _ = res?;
        }

        let nar_url = base_url
            .join(narinfo.url)
            .map_err(|e| format!("invalid NAR URL '{}': {e}", narinfo.url))?;

        let client = http_client()?;
        let resp = client
            .get(nar_url.clone())
            .send()
            .await
            .map_err(|e| format!("failed to request NAR {nar_url}: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!(
                "failed to request NAR {nar_url}: status {}",
                resp.status()
            ));
        }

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
            services.blob_engine.clone(),
            &services.directory_service,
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
        services
            .path_info_service
            .put(info.clone())
            .await
            .map_err(|e| format!("failed to persist PathInfo: {e}"))?;

        Ok(Some(info))
    })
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
