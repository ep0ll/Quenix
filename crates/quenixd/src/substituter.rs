//! HTTP binary-cache substituter and local store materialization for `quenixd`.
//!
//! Uses system `curl` and standard decompressors (`xz`, `zstd`, `gzip`, `bzip2`) so
//! `quenixd` requires no extra HTTP/TLS or compression crate dependencies.

use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use futures::future::join_all;
use nix_compat::nixbase32;
use nix_compat::nixhash::{CAHash, NixHash};
use nix_compat::store_path::StorePath;
use snix_castore::Node;
use snix_castore::blob_engine::BlobEngine;
use snix_castore::directoryservice::DirectoryService;
use snix_store::nar::ingest_nar_and_hash;
use snix_store::path_info::PathInfo;
use snix_store::pathinfoservice::PathInfoService;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::session::DaemonServices;

#[derive(Debug, Clone)]
pub struct NarInfo {
    pub store_path: String,
    pub url: String,
    pub compression: String,
    pub nar_hash: [u8; 32],
    pub nar_size: u64,
    pub references: Vec<String>,
    pub deriver: Option<String>,
    pub ca: Option<String>,
}

/// Parses a Nix `.narinfo` document into a [`NarInfo`].
pub fn parse_narinfo(text: &str, store_dir: &str) -> Result<NarInfo, String> {
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            fields.insert(k.trim(), v.trim());
        }
    }

    let store_path = fields
        .get("StorePath")
        .ok_or_else(|| "narinfo missing StorePath".to_string())?
        .to_string();
    let url = fields
        .get("URL")
        .ok_or_else(|| "narinfo missing URL".to_string())?
        .to_string();
    let compression = fields
        .get("Compression")
        .copied()
        .unwrap_or("none")
        .to_lowercase();
    let nar_size: u64 = fields
        .get("NarSize")
        .ok_or_else(|| "narinfo missing NarSize".to_string())?
        .parse()
        .map_err(|e| format!("invalid NarSize: {e}"))?;

    let nar_hash_raw = fields
        .get("NarHash")
        .ok_or_else(|| "narinfo missing NarHash".to_string())?;
    let nar_hash_str = nar_hash_raw
        .strip_prefix("sha256:")
        .or_else(|| nar_hash_raw.strip_prefix("sha256-"))
        .ok_or_else(|| format!("unsupported NarHash algorithm: {nar_hash_raw}"))?;
    let nar_hash = if nar_hash_str.len() == 52 {
        nixbase32::decode_fixed(nar_hash_str)
            .map_err(|e| format!("invalid nixbase32 NarHash: {e}"))?
    } else if nar_hash_str.len() == 64 {
        data_encoding::HEXLOWER
            .decode(nar_hash_str.as_bytes())
            .map_err(|e| format!("invalid hex NarHash: {e}"))?
            .try_into()
            .map_err(|_| "hex NarHash must be 32 bytes".to_string())?
    } else {
        data_encoding::BASE64
            .decode(nar_hash_str.as_bytes())
            .map_err(|e| format!("invalid base64 NarHash: {e}"))?
            .try_into()
            .map_err(|_| "base64 NarHash must be 32 bytes".to_string())?
    };

    let prefix = store_dir.trim_end_matches('/');
    let references = fields
        .get("References")
        .map(|s| {
            s.split_whitespace()
                .filter(|r| !r.is_empty())
                .map(|r| {
                    if r.starts_with('/') {
                        r.to_string()
                    } else {
                        format!("{prefix}/{r}")
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let deriver = fields
        .get("Deriver")
        .copied()
        .filter(|d| !d.is_empty() && *d != "unknown-deriver")
        .map(|d| {
            if d.starts_with('/') {
                d.to_string()
            } else {
                format!("{prefix}/{d}")
            }
        });

    let ca = fields
        .get("CA")
        .copied()
        .filter(|c| !c.is_empty())
        .map(ToString::to_string);

    Ok(NarInfo {
        store_path,
        url,
        compression,
        nar_hash,
        nar_size,
        references,
        deriver,
        ca,
    })
}

async fn fetch_narinfo(substituter: &str, hash_part: &str, store_dir: &str) -> Option<NarInfo> {
    let base = substituter.trim_end_matches('/');
    let url = format!("{base}/{hash_part}.narinfo");
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "30", &url])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    parse_narinfo(&text, store_dir).ok()
}

/// Attempts to satisfy `store_path` by checking:
/// 1. `services.path_info_service` (already cached in daemon)
/// 2. Already present on disk under `store_dir` (e.g. from C++ Nix)
/// 3. Configured HTTP binary cache `substituters` (recursively fetching references)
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

        // If the path already exists on the host `/nix/store`, return a synthetic/verified PathInfo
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
            .map_err(|e| format!("failed to ingest existing store path {}: {e}", disk_path.display()))?;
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
            return Ok(Some(info));
        }

        if services.substituters.is_empty() {
            return Ok(None);
        }

        let hash_part = nixbase32::encode(sp.digest());
        let mut found: Option<(String, NarInfo)> = None;
        for sub in &services.substituters {
            if let Some(ni) = fetch_narinfo(sub, &hash_part, store_dir).await {
                found = Some((sub.clone(), ni));
                break;
            }
        }

        let Some((sub_url, narinfo)) = found else {
            return Ok(None);
        };

        tracing::info!(
            store_path = %narinfo.store_path,
            substituter = %sub_url,
            compression = %narinfo.compression,
            "substituting store path from binary cache"
        );

        // Fetch references concurrently (skipping self-references).
        let ref_paths: Vec<StorePath> = narinfo
            .references
            .iter()
            .filter(|ref_str| *ref_str != &narinfo.store_path)
            .filter_map(|ref_str| StorePath::from_absolute_path_full(ref_str).ok().map(|(p, _)| p))
            .collect();
        let ref_futs = ref_paths.iter().map(|ref_sp| {
            let visited = visited.clone();
            async move {
                substitute_recursive(services, store_dir, ref_sp, visited).await
            }
        });
        for res in join_all(ref_futs).await {
            let _ = res?;
        }
        let references = ref_paths;

        let base = sub_url.trim_end_matches('/');
        let nar_url = if narinfo.url.starts_with("http://") || narinfo.url.starts_with("https://") {
            narinfo.url.clone()
        } else {
            format!("{base}/{}", narinfo.url.trim_start_matches('/'))
        };

        let mut curl_cmd = Command::new("curl");
        curl_cmd
            .args(["-fsSL", "--max-time", "300", &nar_url])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut curl_child = curl_cmd
            .spawn()
            .map_err(|e| format!("failed to spawn curl for {nar_url}: {e}"))?;
        let mut curl_stdout = curl_child
            .stdout
            .take()
            .ok_or_else(|| "failed to capture curl stdout".to_string())?;

        let ca = narinfo
            .ca
            .as_deref()
            .and_then(CAHash::from_nix_hex_str);

        let decomp_bin = match narinfo.compression.as_str() {
            "none" | "" => None,
            "xz" => Some(("xz", vec!["-dc"])),
            "zstd" => Some(("zstd", vec!["-dc"])),
            "gzip" | "gz" => Some(("gzip", vec!["-dc"])),
            "bzip2" | "bz2" => Some(("bzip2", vec!["-dc"])),
            other => {
                let _ = curl_child.kill().await;
                return Err(format!("unsupported NAR compression '{other}' for {nar_url}"));
            }
        };

        let (root_node, actual_sha256, actual_size) = if let Some((bin, args)) = decomp_bin {
            let mut dec_child = Command::new(bin)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("failed to spawn {bin}: {e}"))?;
            let mut dec_stdin = dec_child
                .stdin
                .take()
                .ok_or_else(|| format!("failed to capture {bin} stdin"))?;
            let mut dec_stdout = dec_child
                .stdout
                .take()
                .ok_or_else(|| format!("failed to capture {bin} stdout"))?;

            let pipe_task = tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = curl_stdout
                        .read(&mut buf)
                        .await
                        .map_err(|e| format!("curl read error: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    dec_stdin
                        .write_all(&buf[..n])
                        .await
                        .map_err(|e| format!("{bin} write error: {e}"))?;
                }
                let _ = dec_stdin.shutdown().await;
                Ok::<(), String>(())
            });

            let ingest_res = ingest_nar_and_hash(
                services.blob_engine.clone(),
                &services.directory_service,
                &mut dec_stdout,
                &ca,
            )
            .await
            .map_err(|e| format!("NAR ingestion failed for {nar_url}: {e}"));

            pipe_task
                .await
                .map_err(|e| format!("pipe task panicked: {e}"))??;
            let curl_status = curl_child
                .wait()
                .await
                .map_err(|e| format!("curl wait failed: {e}"))?;
            let dec_status = dec_child
                .wait()
                .await
                .map_err(|e| format!("{bin} wait failed: {e}"))?;
            if !curl_status.success() {
                return Err(format!("curl failed with status {curl_status} for {nar_url}"));
            }
            if !dec_status.success() {
                return Err(format!("{bin} failed with status {dec_status} for {nar_url}"));
            }
            ingest_res?
        } else {
            let ingest_res = ingest_nar_and_hash(
                services.blob_engine.clone(),
                &services.directory_service,
                &mut curl_stdout,
                &ca,
            )
            .await
            .map_err(|e| format!("NAR ingestion failed for {nar_url}: {e}"));
            let curl_status = curl_child
                .wait()
                .await
                .map_err(|e| format!("curl wait failed: {e}"))?;
            if !curl_status.success() {
                return Err(format!("curl failed with status {curl_status} for {nar_url}"));
            }
            ingest_res?
        };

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

        let deriver = narinfo
            .deriver
            .as_deref()
            .and_then(|d| StorePath::from_absolute_path(d.as_bytes()).ok());

        let info = PathInfo {
            store_path: sp.clone(),
            node: root_node,
            references,
            nar_size: actual_size,
            nar_sha256: actual_sha256,
            signatures: Vec::new(),
            deriver,
            ca,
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
