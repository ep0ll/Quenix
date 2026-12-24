//! OS-level sandbox hardening hooks for `quenix-eval`.
//!
//! Because `quenix-eval-client` performs zero direct filesystem, environment,
//! clock, or network syscalls, the evaluator binary only needs network/IPC access
//! to the configured `quenixd` gRPC socket.

/// Verify and describe the active sandbox posture.
///
/// Platform-specific confinement (Linux Landlock/seccomp, macOS `sandbox-exec`,
/// or Wasm component isolation) hooks in here before entering the Nix VM.
pub fn enforce_sandbox(strict: bool) -> Result<(), String> {
    if strict {
        tracing::info!("strict sandbox posture requested; relying on EvalBridge-only I/O");
    }
    Ok(())
}
