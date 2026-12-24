# Phase 4: Source Policy, Streaming Observability, Sandboxing & Hardening

## Objectives

Add BuildKit-grade policy enforcement, live build/fetch progress streaming, OS-level sandboxing of the evaluator process, and full end-to-end verification.

## Concrete Tasks

1. **Central `SourcePolicy` engine in `quenixd`**:
   - Implement policy matcher for `quenix.eval.v1.SourcePolicy` (matching `EXACT`, `WILDCARD`, `REGEX` on `URL`, `TARBALL`, `GIT`, `FS_READ`, `FS_IMPORT`, `ENV`, `DERIVATION`).
   - Enforce `ALLOW`, `DENY`, and `CONVERT` (e.g., rewriting upstream GitHub URLs to an internal mirror) before every daemon-side side effect.
   - Return structured gRPC `PERMISSION_DENIED` errors with redacted URLs on denial.
2. **`Control` service & live progress streaming**:
   - Wire `RealizeUpdate` and `WatchStatus` events to `snix-tracing` / `indicatif` progress reporting on the CLI side.
   - Implement `Control.AddTempRoot` and `Control.AddIndirectRoot` (replacing the warn-only stubs in `snix/nix-daemon/src/lib.rs`).
   - Implement `Control.DiskUsage` and `Control.Prune` backed by `PathInfoService` / `BlobEngine`.
   - Plan `Control.Session` (bidirectional byte tunnel modeled on BuildKit) so a future remote `quenixd` can pull local workspace files from an unprivileged client without mounting host paths.
3. **OS-level sandboxing of `quenix-eval`**:
   - **Linux**: Apply Landlock (deny all FS except daemon socket) + seccomp-bpf (deny `connect` except `AF_UNIX`, deny `execve`, deny raw sockets).
   - **macOS**: Launch/wrap with a minimal `sandbox-exec` profile allowing only IPC to the `quenixd` Unix socket.
   - Ensure `quenix-eval` exits cleanly if the gRPC socket is closed or policy denies a critical operation.
4. **Performance & latency optimizations**:
   - Batch/cache metadata lookups inside `GrpcEvalIO` per evaluation session (e.g., negative/positive cache for `PathExists` and `StatFile` on immutable store paths, similar to how the VM already caches `import_cache` and `path_import_cache`).
   - Use adaptive streaming chunk sizes (64 KiB–1 MiB) for `OpenFile`.
   - Support pipelined/concurrent `FetchSource` requests where Nix evaluation permits.
5. **Security & E2E test suite**:
   - Path traversal tests (`../` escaping `allowed_roots` must fail).
   - Pure mode tests (`getEnv`, unhashed `fetchurl`, out-of-root `readFile` must fail).
   - Credential redaction tests (passwords in URLs never leak in gRPC errors or logs).
   - Full `nixpkgs` attribute evaluation + derivation realization smoke tests comparing output hashes against `snix` / C++ Nix.
