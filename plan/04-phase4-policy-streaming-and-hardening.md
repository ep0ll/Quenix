# Phase 4: Source Policy, Streaming Observability, Sandboxing & Hardening

## Objectives

Add BuildKit-grade `SourcePolicy` enforcement, unified `OperationEvent` progress streaming, OS-level sandboxing of `quenix-eval`, and full end-to-end verification.

## Concrete Tasks

1. **Central `SourcePolicy` engine in `quenixd`**:
   - Implement rule matcher for `quenix.common.v1.SourcePolicy` (`EXACT`, `WILDCARD`, `REGEX` across `URL`, `TARBALL`, `GIT`, `FS_READ`, `FS_IMPORT`, `ENV`, `DERIVATION`).
   - Enforce `ALLOW`, `DENY`, and `CONVERT` (e.g., rewriting upstream GitHub URLs to an internal mirror) before every daemon-side side effect.
   - Return gRPC `PERMISSION_DENIED` with typed `PolicyDeniedError` details and redacted URLs (reusing `redact_url` from `snix/build-glue/src/fetchers/mod.rs`).
2. **`Control` service & live progress streaming**:
   - Reuse canonical `quenix.common.v1.OperationEvent` and `LogChunk` across both `EvalBridge.RealizeStorePaths` and `Control.WatchStatus`.
   - Implement `Control.AddTempRoot` and `Control.AddIndirectRoot` (replacing the warn-only stubs in `snix/nix-daemon/src/lib.rs`).
   - Implement `Control.DiskUsage` and `Control.Prune` backed by `PathInfoService` / `BlobEngine`.
   - Design/gate `Control.Session` behind `apicap: "control.session_tunnel"` so future remote `quenixd` deployments can pull local workspace files from unprivileged clients without mounting host paths.
3. **OS-level sandboxing of `quenix-eval`**:
   - **Linux**: Apply Landlock (deny all FS except the daemon Unix socket) + seccomp-bpf (deny `connect` except `AF_UNIX`, deny `execve`, deny raw sockets).
   - **macOS**: Launch/wrap with a minimal `sandbox-exec` profile allowing only IPC to the `quenixd` Unix socket.
   - Ensure `quenix-eval` exits cleanly with clear diagnostics if the socket closes or policy denies a critical op.
4. **Performance & latency optimizations**:
   - Positive/negative per-session cache in `GrpcEvalIO` for immutable store path `PathExists` / `StatFile` calls.
   - Adaptive streaming chunk sizes (64 KiB–1 MiB) for `OpenFile`.
   - Optional `BatchPathExists` / `BatchStat` RPC if profiling shows `NIX_PATH` or `nixpkgs` probing is latency-bound (added additively with a new `ApiCap`).
5. **Security & E2E test suite**:
   - Path traversal tests (`../` escaping `allowed_roots` returns `PERMISSION_DENIED` + `PathOutOfBoundsError`).
   - Hash mismatch tests (verify `FAILED_PRECONDITION` + `HashMismatchError` with redacted URL).
   - Pure mode tests (`getEnv`, unhashed `fetchurl`, out-of-root `readFile` denied).
   - Credential redaction tests (passwords never appear in logs or gRPC error details).
   - Full `nixpkgs` evaluation + derivation realization smoke tests comparing output hashes against `snix` / C++ Nix.
