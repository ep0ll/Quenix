# Phase 1: Protobuf Contracts & `EvalBridge` gRPC Bridge

## Objectives

Establish the wire contract between the sandboxed evaluator and `quenixd`, generate Rust stubs via `tonic-build` / `prost` (matching `snix`'s existing `buf.yaml` and `buf.gen.yaml` conventions), and stand up the initial gRPC server inside the daemon.

## Concrete Tasks

1. **Add proto definitions to workspace**:
   - Place `quenix/eval/v1/eval_bridge.proto`, `quenix/eval/v1/policy.proto`, and `quenix/control/v1/control.proto` under `proto/` (wired into `buf.yaml`).
   - Reuse existing `snix/castore/protos/`, `snix/store/protos/`, and `snix/build/protos/` as the backend data plane.
2. **Create `quenix-proto` crate** (analogous to `snix/build/src/proto/`):
   - Compile protos with `tonic-build` and re-export `eval_bridge_client`, `eval_bridge_server`, `control_client`, `control_server`, and message types.
3. **Add `SessionManager` in `quenixd` (`snix/nix-daemon`)**:
   - Track active `EvalSession` structs keyed by `session_id` (UUID).
   - Each session owns:
     - `pure: bool`
     - `allowed_roots: Vec<PathBuf>`
     - `pinned_time: i64`
     - `source_policy: SourcePolicy`
     - `known_paths: Arc<RwLock<KnownPaths>>` (scoped per session so concurrent evaluations don't collide on derivations or deferred fetches).
     - `temp_roots: HashSet<StorePath>` (auto-cleaned or downgraded on `CloseSession`).
   - Share the underlying `BlobEngine`, `DirectoryService`, `PathInfoService`, `NarCalculationService`, `BuildService`, and `Fetcher` across sessions via `Arc`.
4. **Serve `EvalBridge` + `Control` over gRPC**:
   - Extend `snix/cli/nix-daemon/src/main.rs` with `--grpc-listen-address` (defaulting to a Unix socket such as `/tmp/quenixd-grpc.sock`, supporting `tonic` over `tokio_listener` / UDS and TCP).
   - Keep the existing `NixDaemon` Unix socket listener running for backwards compatibility.
5. **Implement basic `EvalIO` RPC handlers**:
   - `CreateSession`, `CloseSession`
   - `PathExists`, `StatFile`, `ReadDir`, `OpenFile` (chunked server stream, e.g., 64 KiB chunks), `CanonicalizePath`
   - `GetEnv`, `GetCurrentTime`, `GetStoreDir`
   - Serve `/__corepkgs__/fetchurl.nix` virtually inside the daemon so host `/__corepkgs__` is never touched.

## Verification

- Integration test spinning up `quenixd` in-memory over a temporary Unix socket and exercising every `EvalIO` RPC from a `tonic` client.
- Verify raw non-UTF-8 Unix path bytes round-trip cleanly without loss.
