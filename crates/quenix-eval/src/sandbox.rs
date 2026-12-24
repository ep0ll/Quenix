//! OS-level sandbox hardening hooks for `quenix-eval`.
//!
//! Because `quenix-eval-client` performs zero direct filesystem, environment,
//! clock, or network syscalls, the evaluator binary only needs IPC/network access
//! to the configured `quenixd` gRPC endpoint.

/// Escape a string for safe inclusion inside a Seatbelt SBPL double-quoted literal.
#[cfg(target_os = "macos")]
fn sbpl_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out
}

/// Convert a daemon gRPC endpoint URI into a minimal Seatbelt `network-outbound` rule.
#[cfg(target_os = "macos")]
fn seatbelt_ipc_rule(daemon_addr: &str) -> Result<String, String> {
    let unix_sock = daemon_addr
        .strip_prefix("unix://")
        .or_else(|| daemon_addr.starts_with('/').then_some(daemon_addr));
    if let Some(sock) = unix_sock {
        let mut paths = vec![sock.to_string()];
        // On macOS `/tmp` is a symlink to `/private/tmp`; Seatbelt evaluates
        // rules against the resolved path, so allow both forms.
        let resolved = std::fs::canonicalize(sock)
            .map(|p| p.to_string_lossy().into_owned())
            .ok()
            .or_else(|| sock.strip_prefix("/tmp/").map(|r| format!("/private/tmp/{r}")));
        if let Some(canon) = resolved
            && canon != sock
        {
            paths.push(canon);
        }

        let mut rules = Vec::new();
        for p in &paths {
            let escaped = sbpl_escape(p);
            // Allow traversing symlinked parent directories to locate the socket.
            let mut cur = std::path::Path::new(p).parent();
            while let Some(dir) = cur {
                let d = dir.to_string_lossy();
                if d != "/" && !d.is_empty() {
                    rules.push(format!(
                        "(allow file-read-metadata (literal \"{}\"))",
                        sbpl_escape(&d)
                    ));
                }
                cur = dir.parent();
            }
            rules.push(format!(
                "(allow network-outbound (remote unix-socket (path-literal \"{escaped}\")))"
            ));
            rules.push(format!(
                "(allow file-read-metadata file-write-data (literal \"{escaped}\"))"
            ));
        }
        return Ok(rules.join("\n"));
    }

    let stripped = daemon_addr
        .strip_prefix("http://")
        .or_else(|| daemon_addr.strip_prefix("https://"))
        .unwrap_or(daemon_addr);
    let authority = stripped.split('/').next().unwrap_or(stripped);
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (h, tail) = rest
            .split_once(']')
            .ok_or_else(|| format!("invalid IPv6 daemon_addr: {daemon_addr}"))?;
        let p = tail.strip_prefix(':').unwrap_or("*");
        (h, p)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p)
    } else {
        (authority, "*")
    };

    if host.is_empty() {
        return Err(format!("empty host in daemon_addr: {daemon_addr}"));
    }

    let sbpl_host = match host {
        "127.0.0.1" | "::1" | "localhost" => "localhost",
        other => other,
    };
    let escaped_host = sbpl_escape(sbpl_host);
    let escaped_port = sbpl_escape(port);
    Ok(format!(
        "(allow network-outbound (remote ip \"{escaped_host}:{escaped_port}\"))"
    ))
}

/// Generate a minimal macOS Seatbelt (`sandbox-exec`) profile denying all
/// host filesystem reads/writes and permitting only IPC to the daemon endpoint.
#[cfg(target_os = "macos")]
pub fn macos_sandbox_profile(daemon_addr: &str) -> Result<String, String> {
    let ipc_rule = seatbelt_ipc_rule(daemon_addr)?;
    Ok(format!(
        "(version 1)\n\
         (deny default)\n\
         (allow process-exec)\n\
         (allow process-fork)\n\
         (allow signal (target self))\n\
         (allow sysctl-read)\n\
         (allow file-read-metadata (literal \"/\"))\n\
         {ipc_rule}\n"
    ))
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn sandbox_init(
        profile: *const std::ffi::c_char,
        flags: u64,
        errorbuf: *mut *mut std::ffi::c_char,
    ) -> std::ffi::c_int;
    fn sandbox_free_error(errorbuf: *mut std::ffi::c_char);
}

/// Apply OS-level confinement before entering the Nix VM.
///
/// Fails explicitly rather than reporting a false positive when confinement
/// cannot be enforced on the current platform or with the given `daemon_addr`.
pub fn enforce_sandbox(strict: bool, daemon_addr: &str) -> Result<(), String> {
    if !strict {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CStr, CString};

        let profile_str = macos_sandbox_profile(daemon_addr)?;
        let c_profile = CString::new(profile_str)
            .map_err(|e| format!("invalid NUL byte in Seatbelt profile: {e}"))?;
        let mut errorbuf: *mut std::ffi::c_char = std::ptr::null_mut();
        // SAFETY: `c_profile` is a valid NUL-terminated string, `flags = 0` selects
        // a raw SBPL profile string, and `errorbuf` is freed with `sandbox_free_error`.
        let rc = unsafe { sandbox_init(c_profile.as_ptr(), 0, &mut errorbuf) };
        if rc != 0 {
            let msg = if !errorbuf.is_null() {
                let s = unsafe { CStr::from_ptr(errorbuf) }
                    .to_string_lossy()
                    .into_owned();
                unsafe { sandbox_free_error(errorbuf) };
                s
            } else {
                format!("sandbox_init returned {rc}")
            };
            return Err(format!("failed to apply macOS Seatbelt sandbox: {msg}"));
        }
        tracing::info!(daemon_addr = %daemon_addr, "macOS Seatbelt sandbox applied");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        use landlock::{
            ABI, Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreatedAttr,
            RulesetStatus,
        };

        let abi = ABI::V5;
        let mut ruleset = Ruleset::default()
            .handle_access(AccessFs::from_all(abi))
            .map_err(|e| format!("landlock handle_access failed: {e}"))?
            .create()
            .map_err(|e| format!("landlock ruleset create failed: {e}"))?;

        // Permit connecting to the daemon Unix socket when applicable.
        let unix_sock = daemon_addr
            .strip_prefix("unix://")
            .or_else(|| daemon_addr.starts_with('/').then_some(daemon_addr));
        if let Some(sock) = unix_sock {
            if let Ok(fd) = PathFd::new(sock) {
                ruleset = ruleset
                    .add_rule(PathBeneath::new(fd, AccessFs::ReadFile | AccessFs::WriteFile))
                    .map_err(|e| format!("landlock socket rule failed: {e}"))?;
            }
        }

        let status = ruleset
            .restrict_self()
            .map_err(|e| format!("landlock restrict_self failed: {e}"))?;
        if status.ruleset == RulesetStatus::NotEnforced {
            return Err(
                "kernel refused to enforce Landlock ruleset (RulesetStatus::NotEnforced)"
                    .to_string(),
            );
        }
        tracing::info!(
            daemon_addr = %daemon_addr,
            status = ?status.ruleset,
            "Linux Landlock sandbox applied"
        );
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = daemon_addr;
        Err("strict OS sandbox is not supported on this platform".to_string())
    }
}
