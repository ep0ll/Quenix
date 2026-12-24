# Current State Analysis: Non-Sandbox Operations in Snix

This audit identifies every crate, trait, struct, and builtin in `/Users/sai/vscode/snix` that currently performs non-sandboxed operations (filesystem I/O, environment reads, wall-clock reads, network/tarball/git fetching, store mutations, or derivation realization).

## Existing Crate Boundaries

| Crate | Current Responsibility | Direct Side Effects Present |
| --- | --- | --- |
| `snix/eval` | Bytecode compiler, VM, pure builtins, `EvalIO` trait, generator loop | `StdIO` (`feature = "impure"`), `SystemTime::now()` for `builtins.currentTime`, `std::fs::canonicalize` in `VMRequest::GetSpanPos` |
| `snix/glue` | Wires `snix-eval` to `snix-store` and `snix-build-glue` via `SnixStoreIO` | Local `StdIO` fallback, `tokio_handle.block_on(...)` store/build calls, `walkdir` filesystem traversal, `reqwest` fetches via `BuildScheduler`, `KnownPaths` writes |
| `snix/build-glue` | `BuildScheduler`, `KnownPaths`, `Fetcher`, `derivation_into_build_request` | `reqwest::Client` HTTP downloads, `tokio::fs::File::open` for `file://`, archive decompression & ingestion, `BuildService::do_build` orchestration |
| `snix/castore` | Content-addressed blob/directory model and gRPC protos | Already has gRPC protos (`castore.proto`, `blobstore.proto`, `rpc_blobstore.proto`, `rpc_directory.proto`, `rpc_chunkstore.proto`) |
| `snix/store` | `PathInfoService`, NAR calculation/ingestion, import helpers | Already has gRPC protos (`pathinfo.proto`, `rpc_pathinfo.proto`) |
| `snix/build` | `BuildService` trait, `bwrap`/`oci` runners, gRPC protos | Already has gRPC protos (`build.proto`, `rpc_build.proto`) |
| `snix/nix-daemon` | `SnixDaemon` implementing legacy `nix_compat::nix_daemon::NixDaemonIO` | Store read/write works (`query_path_info`, `query_path_from_hash_part`, `add_to_store_nar`, `nar_from_path`); **build/realization methods are unimplemented stubs** |
| `snix/cli/nix-daemon` | CLI binary serving legacy Nix daemon Unix socket | Hosts `SnixDaemon` over `tokio_listener`, no gRPC evaluator bridge yet |

## Key Findings

### 1. `snix/eval/src/io.rs` Already Defines the Cleanest Seam

The `EvalIO` trait has only 7 methods:

- `path_exists(&self, path: &Path) -> io::Result<bool>`
- `open(&self, path: &Path) -> io::Result<Box<dyn io::Read>>`
- `file_type(&self, path: &Path) -> io::Result<FileType>`
- `read_dir(&self, path: &Path) -> io::Result<Vec<(bytes::Bytes, FileType)>>`
- `import_path(&self, path: &Path) -> io::Result<PathBuf>`
- `store_dir(&self) -> Option<String>`
- `get_env(&self, key: &OsStr) -> Option<OsString>`

All impure builtins in `snix/eval/src/builtins/impure.rs` (`getEnv`, `hashFile`, `pathExists`, `readDir`, `readFile`, `readFileType`) route through `VMRequest` / `VMResponse` in `snix/eval/src/vm/generators.rs`, which then delegate to `self.io_handle.as_ref()` (`EvalIO`).

### 2. Subtle Hidden Host Leakage Inside `snix/eval`

Even without `StdIO`, two small leaks remain inside `snix/eval`:

1. `snix/eval/src/builtins/impure.rs` calls `SystemTime::now().duration_since(UNIX_EPOCH)` directly to compute `builtins.currentTime`.
2. `snix/eval/src/vm/generators.rs` calls `std::fs::canonicalize(file.name())` directly inside the `VMRequest::GetSpanPos` handler (used by `builtins.unsafeGetAttrPos`).

Both must move behind `EvalIO` / `EvalBridge` for a strictly sandboxed evaluator.

### 3. `snix/glue` Tightly Couples Evaluation to `SnixStoreIO`

In `snix/glue/src/snix_store_io.rs`:

- `SnixStoreIO` embeds `Arc<BuildScheduler>`, `StdIO`, and `tokio::runtime::Handle`.
- Every store path lookup (`store_path_to_path_info`) calls `self.scheduler.realize_store_path(store_path)` **in-process**.
- If a path is not a store path or does not exist in `PathInfoService`, it falls back directly to `self.std_io` on the evaluator's host.
- All glue builtins (`derivation.rs`, `fetchers.rs`, `import.rs`) take `Rc<SnixStoreIO>` as state:
  - `snix/glue/src/builtins/fetchers.rs`: `fetchurl`, `fetchTarball`, `fetchGit` (currently `NotImplemented`), `parseFlakeRef` (pure parsing, though registered here).
  - `snix/glue/src/builtins/import.rs`: `path`, `filterSource`, `storePath`, `toFile`. Directly calls `walkdir::WalkDir`, `std::fs::metadata`, `state.open`, `blob_engine.open_write`, `nar_calculation_service.calculate_nar`, and `path_info_service.put`.
  - `snix/glue/src/builtins/derivation.rs`: `placeholder` (pure), `derivationStrict` (mutates `state.scheduler.known_paths`).

### 4. `snix/glue/src/snix_io.rs` Virtual Corepkgs Hack

`SnixIO` intercepts `/__corepkgs__/fetchurl.nix` using `include_bytes!("fetchurl.nix")`. In the separated architecture, this virtual path should either remain a pure embedded asset inside the evaluator or be explicitly served by `quenixd`'s `EvalBridge` (recommended: keep it server-side or in the evaluator's virtual read-only layer, never touching host `/`).

### 5. `snix/build-glue/src/fetchers/mod.rs` Gaps

The `Fetch` enum currently supports:

- `Fetch::URL { url, exp_hash }`
- `Fetch::Tarball { url, exp_nar_sha256 }`
- `Fetch::NAR { url, hash }`
- `Fetch::Executable { url, hash }`
- `Fetch::Git()` — currently `todo!()` / `unimplemented!()`.

`do_download` handles `file://` via `tokio::fs::File::open` and HTTP(S) via `reqwest::Client`. Supporting `fetchGit` and flake sources should be implemented strictly inside the daemon's fetcher layer.

### 6. `snix/nix-daemon/src/lib.rs` Gaps

`SnixDaemon` already wraps `Arc<BuildScheduler>`, which has a working `realize_store_path` implementation with:

- `SingleFlight` deduplication for both fetches and derivations (`in_flight_fetches`, `in_flight_derivations`).
- Concurrency semaphores (`concurrent_builds`, `concurrent_fetches`).
- Transitive input closure collection (`collect_input_closure`).
- Derivation-to-`BuildRequest` translation (`builder::derivation_into_build_request`).
- Output reference scanning and `PathInfo` persistence.

However, `SnixDaemon`'s `NixDaemonIO` implementation has stubs for:

- `build_paths` (returns `Ok(())` no-op!)
- `build_paths_with_results` (returns unimplemented error)
- `build_derivation` (returns unimplemented error)
- `query_missing` (returns unimplemented error)
- `query_derivation_output_map` (returns unimplemented error)
- `add_temp_root` / `add_indirect_root` (logs warning only)

And `SnixDaemon` has **no gRPC server** exposing `EvalIO`, fetchers, imports, `KnownPaths`, or realization to a remote evaluator process.

### 7. Existing Snix Protos Already Cover the Data Plane

Snix already ships `buf.yaml` / `buf.gen.yaml` and protobuf definitions for:

- `snix/castore/protos/castore.proto`, `blobstore.proto`, `rpc_blobstore.proto`, `rpc_directory.proto`, `rpc_chunkstore.proto`
- `snix/store/protos/pathinfo.proto`, `rpc_pathinfo.proto`
- `snix/build/protos/build.proto`, `rpc_build.proto`

These are **data-plane** and **worker-plane** protos (analogous to containerd's content/snapshot/task APIs). What is missing is the **evaluator-to-daemon bridge proto** analogous to BuildKit's `frontend/gateway/pb/gateway.proto`.
