# Phase 3: Daemon-Side Fetching, Filtered Imports & Realization

## Objectives

Move all network/repository fetching, store ingestion (including dynamic Nix filter callbacks), derivation registration, and full build realization strictly into `quenixd`.

## Concrete Tasks

1. **Daemon-side `RegisterDerivation` & `KnownPaths`**:
   - In `snix/glue/src/builtins/derivation.rs`, `builtin_derivation_strict` currently mutates `state.scheduler.known_paths` directly.
   - Split cleanly:
     - Evaluator constructs the `DerivationBuilder` / ATerm bytes purely (no host access needed).
     - Evaluator calls `EvalBridge.RegisterDerivation { session_id, name, aterm_bytes }`.
     - Daemon parses & validates the ATerm, inserts it into the session's `KnownPaths`, and returns `{ drv_path, outputs }`.
   - `populate_inputs` resolves `NixContextElement::Derivation` output names via the session's `KnownPaths` (cached locally in the evaluator from prior `RegisterDerivation` responses, or queried if absent).
2. **Daemon-side `RealizeStorePaths` & IFD**:
   - Wire `EvalBridge.RealizeStorePaths` directly to `BuildScheduler::realize_store_path` (already implemented in `snix/build-glue/src/scheduler.rs` with `SingleFlight` deduplication, concurrency semaphores, input closure collection, refscanning, and `PathInfo` persistence).
   - Also implement the currently stubbed `NixDaemonIO` methods in `snix/nix-daemon/src/lib.rs` (`build_paths`, `build_paths_with_results`, `build_derivation`, `query_missing`, `query_derivation_output_map`) using the same shared `BuildScheduler` engine.
   - For **Import From Derivation (IFD)**: when `EvalBridge.OpenFile`, `ReadDir`, `StatFile`, or `PathExists` receives a store path with `realize_if_needed = true`, the daemon calls `realize_store_path` transparently before serving the file/directory from `castore`.
3. **Daemon-side `FetchSource` (URL, Tarball, NAR, Executable, Git)**:
   - Expose `snix/build-glue/src/fetchers/Fetcher` through `EvalBridge.FetchSource`.
   - Preserve lazy fetching semantics:
     - When `allow_lazy = true` and the request contains an expected hash (`exp_hash` / `exp_nar_sha256`), the daemon registers the `Fetch` in the session's `KnownPaths` and returns `{ store_path, deferred: true }` without hitting the network.
     - When the store path is later read or needed as a build input, `realize_store_path` performs the fetch and persists to `castore` / `PathInfoService`.
     - When no expected hash is provided (or `allow_lazy = false`), the daemon fetches immediately and returns `{ store_path, deferred: false }`.
   - **Implement `Fetch::Git` in `snix/build-glue/src/fetchers/`** (currently `todo!()`):
     - Use daemon-side git fetching (e.g., `gix` or sandboxed `git` subprocess) respecting `SourcePolicy`.
     - Return `rev`, `shortRev`, `lastModified`, `lastModifiedDate` in `FetchSourceResponse.metadata` so `builtins.fetchGit` returns the exact attrset expected by Nix/flakes.
4. **Daemon-side `ImportPath` & `WriteTextToStore`**:
   - `EvalBridge.ImportPath` replaces `EvalIO::import_path` and unfiltered `builtins.path`.
   - `EvalBridge.WriteTextToStore` replaces `builtins.toFile`: evaluator sends `(name, content, references)` and daemon writes to `BlobEngine`, calculates NAR hash, builds text store path, and persists `PathInfo`.
5. **Bidirectional Streaming `IngestFilteredPath` (`builtins.filterSource` & `builtins.path { filter = ...; }`)**:
   - Evaluator opens `EvalBridge.IngestFilteredPath` and sends `StartFilteredIngest`.
   - Daemon walks `path` with `walkdir::WalkDir` (enforcing `allowed_roots` and `SourcePolicy`).
   - For each entry, daemon sends `FilterQuery { query_id, path, file_type }`.
   - Evaluator runs the Nix filter closure via `generators::request_call_with` and sends `FilterDecision { query_id, keep }`.
   - If `keep == false` and entry is a directory, daemon calls `it.skip_current_dir()`.
   - When traversal completes, daemon ingests accepted entries into `castore`, verifies `expected_sha256` if set, persists `PathInfo`, and sends `StorePathResponse`.

## Verification

- Test IFD end-to-end: evaluate a Nix expression that calls `builtins.readFile (derivation { ... })` with `quenix-eval` connected to `quenixd`.
- Test lazy `fetchurl` / `fetchTarball` with known hash (verify zero HTTP traffic until read/built) and unhashed fetches (verify immediate daemon-side fetch).
- Test `builtins.filterSource` excluding a subdirectory over the bidirectional gRPC stream.
- Verify `quenixd` handles concurrent evaluator sessions building the same derivation via `SingleFlight` deduplication.
