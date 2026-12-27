//! Local host execution backend implementing `snix_build::buildservice::BuildService`.
//!
//! Upstream `snix-build` only ships `oci:` and `bwrap:` backends on Linux.
//! This backend executes `BuildRequest`s directly on the host (macOS & Linux) using
//! a per-build scratch directory, zero-copy fast path for inputs already materialized
//! in `store_dir`, live stdout/stderr streaming, and `snix-castore` output ingestion
//! with reference scanning.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use futures::StreamExt;
use futures::stream::BoxStream;
use snix_build::buildservice::{BuildFailure, BuildRequest, BuildService, BuildUpdate};
use snix_castore::Node;
use snix_castore::blob_engine::BlobEngine;
use snix_castore::directoryservice::DirectoryService;
use snix_castore::import::fs::ingest_path;
use snix_castore::refscan::{ReferencePattern, ReferenceScanner};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, info, warn};
use uuid::Uuid;

/// A `BuildService` that runs derivation builders directly on the local host.
pub struct LocalBuildService {
    build_root: PathBuf,
    store_dir: PathBuf,
    blob_engine: Arc<dyn BlobEngine>,
    directory_service: Arc<dyn DirectoryService>,
    semaphore: Arc<Semaphore>,
}

impl LocalBuildService {
    pub fn new(
        build_root: PathBuf,
        store_dir: PathBuf,
        blob_engine: Arc<dyn BlobEngine>,
        directory_service: Arc<dyn DirectoryService>,
        max_concurrent_jobs: usize,
    ) -> Self {
        Self {
            build_root,
            store_dir,
            blob_engine,
            directory_service,
            semaphore: Arc::new(Semaphore::new(max_concurrent_jobs.max(1))),
        }
    }
}

struct CleanupDir(PathBuf);

impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl BuildService for LocalBuildService {
    fn do_build(&self, request: BuildRequest) -> BoxStream<'_, BuildUpdate> {
        let build_root = self.build_root.clone();
        let store_dir = self.store_dir.clone();
        let blob_engine = self.blob_engine.clone();
        let directory_service = self.directory_service.clone();
        let semaphore = self.semaphore.clone();

        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            if let Err(failure) = run_local_build(
                build_root,
                store_dir,
                blob_engine,
                directory_service,
                semaphore,
                request,
                &tx,
            )
            .await
            {
                let _ = tx.send(BuildUpdate::BuildFailure(failure)).await;
            }
        });

        ReceiverStream::new(rx).boxed()
    }
}

async fn run_local_build(
    build_root: PathBuf,
    store_dir: PathBuf,
    blob_engine: Arc<dyn BlobEngine>,
    directory_service: Arc<dyn DirectoryService>,
    semaphore: Arc<Semaphore>,
    request: BuildRequest,
    tx: &mpsc::Sender<BuildUpdate>,
) -> Result<(), BuildFailure> {
    let _permit = semaphore.acquire().await?;

    let Some(program) = request.command_args.first() else {
        return Err(BuildFailure::Other {
            message: "BuildRequest.command_args is empty".to_string(),
        });
    };

    let build_id = Uuid::new_v4();
    let effective_build_root = if let Err(e) = std::fs::create_dir_all(&build_root) {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            let fallback = user_scoped_build_root();
            warn!(
                build_root = %build_root.display(),
                fallback = %fallback.display(),
                error = %e,
                "build_root is not writable; falling back to user-scoped directory"
            );
            std::fs::create_dir_all(&fallback).map_err(|fe| BuildFailure::Other {
                message: format!(
                    "failed to create fallback build_root '{}': {fe}",
                    fallback.display()
                ),
            })?;
            fallback
        } else {
            return Err(BuildFailure::Other {
                message: format!("failed to create build_root '{}': {e}", build_root.display()),
            });
        }
    } else {
        build_root.clone()
    };
    if !store_dir.exists() {
        std::fs::create_dir_all(&store_dir).map_err(|e| BuildFailure::Other {
            message: format!("failed to create store_dir '{}': {e}", store_dir.display()),
        })?;
    }

    let mut scratch_dir = effective_build_root.join(build_id.to_string());
    if let Err(e) = std::fs::create_dir_all(&scratch_dir) {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            let fallback_root = user_scoped_build_root();
            warn!(
                build_root = %effective_build_root.display(),
                fallback = %fallback_root.display(),
                error = %e,
                "cannot write inside build_root (likely owned by another user); falling back to user-scoped directory"
            );
            std::fs::create_dir_all(&fallback_root).map_err(|fe| BuildFailure::Other {
                message: format!(
                    "failed to create fallback build_root '{}': {fe}",
                    fallback_root.display()
                ),
            })?;
            scratch_dir = fallback_root.join(build_id.to_string());
            std::fs::create_dir_all(&scratch_dir).map_err(|fe| BuildFailure::Other {
                message: format!(
                    "failed to create scratch_dir '{}': {fe}",
                    scratch_dir.display()
                ),
            })?;
        } else {
            return Err(BuildFailure::Other {
                message: format!(
                    "failed to create scratch_dir '{}': {e}",
                    scratch_dir.display()
                ),
            });
        }
    }
    let _cleanup = CleanupDir(scratch_dir.clone());

    let working_dir_rel = request.working_dir.trim_matches('/');
    let work_dir = if working_dir_rel.is_empty() {
        scratch_dir.clone()
    } else {
        scratch_dir.join(working_dir_rel)
    };
    std::fs::create_dir_all(&work_dir).map_err(|e| BuildFailure::Other {
        message: format!("failed to create work_dir '{}': {e}", work_dir.display()),
    })?;

    // Write additional files (e.g. passAsFile / structuredAttrs) into scratch_dir.
    for af in &request.additional_files {
        let rel = af.path.strip_prefix("/").unwrap_or(&af.path);
        let dest = scratch_dir.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| BuildFailure::Other {
                message: format!(
                    "failed to create parent dir '{}' for additional file: {e}",
                    parent.display()
                ),
            })?;
        }
        tokio::fs::write(&dest, &af.contents)
            .await
            .map_err(|e| BuildFailure::Other {
                message: format!("failed to write additional file '{}': {e}", dest.display()),
            })?;
    }

    let inputs_dir_clean = request.inputs_dir.trim_matches('/');

    // Fast path: if all expected outputs already exist on disk in `store_dir`
    // (e.g. built previously by C++ Nix or an earlier quenixd run), adopt/ingest
    // them directly instead of failing with `mkdir $out: File exists`.
    let output_paths: Vec<(usize, snix_build::buildservice::Output, PathBuf)> = request
        .outputs
        .iter()
        .enumerate()
        .map(|(idx, out)| {
            let host = resolve_output_path(&store_dir, inputs_dir_clean, &out.path);
            (idx, out.clone(), host)
        })
        .collect();

    if !output_paths.is_empty() && output_paths.iter().all(|(_, _, p)| p.exists()) {
        info!(
            build_id = %build_id,
            outputs = output_paths.len(),
            "all outputs already exist on disk; adopting without rebuilding"
        );
        for (idx, out, host_output_path) in output_paths {
            let scanner = ReferenceScanner::new(ReferencePattern::new(out.refscan_needles));
            let node = ingest_path(
                &blob_engine,
                &directory_service,
                &host_output_path,
                Some(&scanner),
            )
            .await?;

            let refscan_needles: BTreeSet<u64> = scanner
                .matches()
                .into_iter()
                .enumerate()
                .filter(|(_, matched)| *matched)
                .map(|(i, _)| i as u64)
                .collect();

            let _ = tx
                .send(BuildUpdate::ProducedOutput {
                    node,
                    idx: idx as u64,
                    refscan_needles,
                })
                .await;
        }
        return Ok(());
    }

    let pre_existing_outputs: Vec<bool> = output_paths.iter().map(|(_, _, p)| p.exists()).collect();

    // Materialize input nodes into `store_dir` only when missing on disk.
    for (name, node) in &request.inputs {
        let name_os = OsStr::from_bytes(name.as_ref());
        let dest = store_dir.join(name_os);
        if dest.exists() {
            continue;
        }
        let tmp_dest = store_dir.join(format!(
            ".{}.tmp-{}",
            String::from_utf8_lossy(name.as_ref()),
            Uuid::new_v4()
        ));
        write_node(&blob_engine, &directory_service, node, &tmp_dest)
            .await
            .map_err(|message| {
                let is_perm = message.contains("Permission denied")
                    || message.contains("os error 13");
                if is_perm && store_dir == Path::new("/nix/store") {
                    BuildFailure::Other {
                        message: format!(
                            "{message} — /nix/store is not writable by this user; run quenixd with write access to /nix/store (e.g. `sudo quenixd ...` or a user in group nixbld)"
                        ),
                    }
                } else {
                    BuildFailure::Other { message }
                }
            })?;
        if let Err(e) = std::fs::rename(&tmp_dest, &dest) {
            let _ = std::fs::remove_dir_all(&tmp_dest);
            let _ = std::fs::remove_file(&tmp_dest);
            if !dest.exists() {
                return Err(BuildFailure::Other {
                    message: format!(
                        "failed to finalize materialized input {}: {e}",
                        dest.display()
                    ),
                });
            }
        }
    }

    let sandbox_work_prefix = if working_dir_rel.is_empty() {
        None
    } else {
        Some(format!("/{working_dir_rel}"))
    };
    let work_dir_str = work_dir.to_string_lossy().into_owned();
    let homeless_dir = scratch_dir.join("homeless-shelter");
    let homeless_str = homeless_dir.to_string_lossy().into_owned();

    let mut cmd = Command::new(program);
    cmd.args(&request.command_args[1..])
        .current_dir(&work_dir)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut saw_nix_build_top = false;
    let mut saw_tmpdir = false;
    let mut saw_temp = false;
    let mut saw_tmp = false;

    for ev in &request.environment_vars {
        match ev.key.as_str() {
            "NIX_BUILD_TOP" => saw_nix_build_top = true,
            "TMPDIR" => saw_tmpdir = true,
            "TEMP" => saw_temp = true,
            "TMP" => saw_tmp = true,
            _ => {}
        }
        let val_os = remap_env_value(
            &ev.value,
            sandbox_work_prefix.as_deref(),
            &work_dir_str,
            &homeless_str,
        );
        cmd.env(&ev.key, val_os);
    }

    if !saw_nix_build_top {
        cmd.env("NIX_BUILD_TOP", &work_dir);
    }
    if !saw_tmpdir {
        cmd.env("TMPDIR", &work_dir);
    }
    if !saw_temp {
        cmd.env("TEMP", &work_dir);
    }
    if !saw_tmp {
        cmd.env("TMP", &work_dir);
    }

    info!(
        build_id = %build_id,
        program = %program,
        work_dir = %work_dir.display(),
        "starting local build"
    );

    let mut child = cmd.spawn().map_err(|e| BuildFailure::Other {
        message: format!("failed to spawn builder '{program}': {e}"),
    })?;

    let stdout_task = child.stdout.take().map(|mut stdout| {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx
                            .send(BuildUpdate::ProducedStdout(buf[..n].to_vec()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        })
    });

    let stderr_task = child.stderr.take().map(|mut stderr| {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx
                            .send(BuildUpdate::ProducedStderr(buf[..n].to_vec()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        })
    });

    let status = child.wait().await?;
    if let Some(t) = stdout_task {
        let _ = t.await;
    }
    if let Some(t) = stderr_task {
        let _ = t.await;
    }

    if !status.success() {
        for (existed, (_, _, host_output_path)) in pre_existing_outputs.iter().zip(&output_paths) {
            if !existed && host_output_path.exists() {
                let _ = std::fs::remove_dir_all(host_output_path);
                let _ = std::fs::remove_file(host_output_path);
            }
        }
        warn!(build_id = %build_id, status = %status, "local build failed");
        return Err(BuildFailure::NonzeroExitCode);
    }

    for (idx, out, host_output_path) in output_paths {
        if !host_output_path.exists() {
            return Err(BuildFailure::MissingOutput { output: out.path });
        }

        debug!(
            build_id = %build_id,
            host_path = %host_output_path.display(),
            "ingesting local build output"
        );
        let scanner = ReferenceScanner::new(ReferencePattern::new(out.refscan_needles));
        let node = ingest_path(
            &blob_engine,
            &directory_service,
            &host_output_path,
            Some(&scanner),
        )
        .await?;

        let refscan_needles: BTreeSet<u64> = scanner
            .matches()
            .into_iter()
            .enumerate()
            .filter(|(_, matched)| *matched)
            .map(|(i, _)| i as u64)
            .collect();

        let _ = tx
            .send(BuildUpdate::ProducedOutput {
                node,
                idx: idx as u64,
                refscan_needles,
            })
            .await;
    }

    Ok(())
}

fn user_scoped_build_root() -> PathBuf {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "user".to_string());
    let sanitized: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    std::env::temp_dir().join(format!("quenix-builds-{sanitized}"))
}

fn resolve_output_path(store_dir: &Path, inputs_dir: &str, out_path: &str) -> PathBuf {
    let trimmed = out_path.trim_matches('/');
    if !inputs_dir.is_empty() {
        if let Some(rest) = trimmed
            .strip_prefix(inputs_dir)
            .and_then(|s| s.strip_prefix('/'))
        {
            return store_dir.join(rest);
        }
    }
    PathBuf::from("/").join(trimmed)
}

fn remap_env_value(
    raw: &[u8],
    sandbox_work_prefix: Option<&str>,
    work_dir_str: &str,
    homeless_str: &str,
) -> std::ffi::OsString {
    if raw == b"/homeless-shelter" {
        return std::ffi::OsString::from(homeless_str);
    }
    if let Some(prefix) = sandbox_work_prefix {
        let pb = prefix.as_bytes();
        if raw == pb {
            return std::ffi::OsString::from(work_dir_str);
        }
        if raw.len() > pb.len() && raw.starts_with(pb) && raw[pb.len()] == b'/' {
            let mut remapped = Vec::with_capacity(work_dir_str.len() + raw.len() - pb.len());
            remapped.extend_from_slice(work_dir_str.as_bytes());
            remapped.extend_from_slice(&raw[pb.len()..]);
            return std::ffi::OsString::from(OsStr::from_bytes(&remapped));
        }
    }
    std::ffi::OsString::from(OsStr::from_bytes(raw))
}

fn write_node<'a>(
    blob_engine: &'a Arc<dyn BlobEngine>,
    directory_service: &'a Arc<dyn DirectoryService>,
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
                    let name_os = OsStr::from_bytes(name.as_ref());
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
                    let target_os = OsStr::from_bytes(target.as_ref());
                    std::os::unix::fs::symlink(target_os, dest)
                        .map_err(|e| format!("symlink {}: {e}", dest.display()))?;
                }
            }
        }
        Ok(())
    })
}
