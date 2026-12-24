# Phase 1: Protobuf Contracts & `EvalBridge` gRPC Bridge

## Objectives

Establish the versioned wire contract (`quenix.common.v1`, `quenix.eval.v1`, `quenix.control.v1`), generate Rust stubs in `quenix-proto` using `snix`'s existing `buf.yaml` lint conventions, and stand up the initial `EvalBridge` gRPC server inside `quenixd` with capability negotiation and per-session isolation.

## Concrete Tasks

1. **Finalize & lint protobuf definitions**:
   - `proto/quenix/common/v1/{types,caps,errors,policy}.proto` — canonical shared types (`FileType`, `FileMeta`, `StorePathInfo`, `HashDigest`, `SourceSpan`, `OperationEvent`, `LogChunk`), `ApiCap`/`ServerInfo`, typed error details, and `SourcePolicy`.
   - `proto/quenix/eval/v1/eval_bridge.proto` — evaluator ↔ daemon RPCs.
   - `proto/quenix/control/v1/control.proto` — operator/CLI ↔ daemon RPCs.
   - Add `buf.yaml` matching `snix/buf.yaml` (`BASIC`, `FILE_LOWER_SNAKE_CASE`) and run `buf lint` + `buf breaking` in CI.
2. **Create `quenix-proto` crate** (wire types only; zero business logic):
   - Compile protos with `tonic-build` / `prost` and re-export client/server stubs and `quenix::common::v1` types.
3. **Add `SessionManager` & `ApiCap` registry in `quenixd` (`snix/nix-daemon`)**:
   - Track active `EvalSession` structs keyed by `session_id` (UUID).
   - Each session owns: `pure`, `allowed_roots`, `pinned_time`, `source_policies`, `known_paths: Arc<RwLock<KnownPaths>>`, and `temp_roots: HashSet<StorePath>`.
   - Share `BlobEngine`, `DirectoryService`, `PathInfoService`, `NarCalculationService`, `BuildService`, and `Fetcher` across sessions via `Arc`.
   - Return `ServerInfo` + `repeated ApiCap` from both `EvalBridge.Ping` and `EvalBridge.CreateSession` (including `store_dir` and `current_time_unix` upfront so evaluators never need separate `GetStoreDir`/`GetCurrentTime` RPCs).
4. **Serve `EvalBridge` + `Control` over gRPC**:
   - Extend `snix/cli/nix-daemon/src/main.rs` with `--grpc-listen-address` (default Unix socket `/tmp/quenixd-grpc.sock`, supporting UDS and TCP).
   - Keep the existing legacy `NixDaemon` Unix socket listener running side by side for backwards compatibility.
5. **Implement basic `EvalIO` RPC handlers**:
   - `Ping`, `CreateSession`, `CloseSession`
   - `PathExists`, `StatFile` (returning `exists` + `FileMeta`), `ReadDir`, `OpenFile` (server stream; stream end signals EOF), `CanonicalizePath`, `GetEnv`
   - Optional `HashFile` fast-path (gated by `apicap: "eval.hash_file"`)
   - Serve `/__corepkgs__/fetchurl.nix` virtually inside the daemon so host `/__corepkgs__` is never touched.
   - Return typed `google.rpc.Status` details (`PathOutOfBoundsError`, `PolicyDeniedError`, etc.) via shared error-mapping helpers.

## Verification

- Integration test spinning up `quenixd` over a temporary Unix socket exercising `Ping`, `CreateSession`, all `EvalIO` RPCs, `HashFile`, and `CloseSession`.
- Verify raw non-UTF-8 Unix path bytes round-trip cleanly without loss.
- Run `buf lint` and verify zero cross-package cycles (`eval/v1` and `control/v1` depend only on `common/v1`).
