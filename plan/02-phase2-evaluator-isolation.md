# Phase 2: Evaluator Isolation & `GrpcEvalIO`

## Objectives

Remove **all** direct host side effects from the evaluator process by implementing `GrpcEvalIO` (`snix_eval::EvalIO`) and `GrpcGlueBackend` (`snix_glue::GlueBackend`), closing the two hidden leaks inside `snix/eval`, and building a pure `quenix-eval` binary.

## Concrete Tasks

1. **Close hidden leaks in `snix/eval` (additive default methods only)**:
   - **`builtins.currentTime`** (`snix/eval/src/builtins/impure.rs`):
     - Currently calls `SystemTime::now()` directly.
     - Add `fn current_time(&self) -> Option<i64> { None }` to `EvalIO`; `GrpcEvalIO` returns the cached `current_time_unix` from `CreateSessionResponse`.
   - **`VMRequest::GetSpanPos`** (`snix/eval/src/vm/generators.rs`):
     - Currently calls `std::fs::canonicalize(file.name())` directly.
     - Add `fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> { Ok(path.to_path_buf()) }` to `EvalIO`; `GrpcEvalIO` delegates to `EvalBridge.CanonicalizePath`.
2. **Create `quenix-eval-client` crate**:
   - **`GrpcEvalIO`**: implements `snix_eval::EvalIO` over `EvalBridgeClient<Channel>`, bridging synchronous `EvalIO` calls to Tokio without buffering whole files (`OpenFile` stream adapter implements `std::io::Read`).
   - Checks `ApiCap` flags returned by `CreateSessionResponse`:
     - Uses `EvalBridge.HashFile` when `eval.hash_file` is enabled, otherwise falls back to streaming `OpenFile` and hashing locally.
     - Caches immutable `store_dir`, `current_time_unix`, and `drv_path → output names` metadata per session.
   - **`GrpcGlueBackend`**: implements the new `GlueBackend` trait over `EvalBridge` for ingestion, fetching, derivation registration, and realization.
3. **Decouple `snix-glue` builtins from concrete `Rc<SnixStoreIO>`**:
   - Replace hardcoded `#[builtins(state = "Rc<SnixStoreIO>")]` in `derivation.rs`, `fetchers.rs`, and `import.rs` with `#[builtins(state = "Rc<dyn GlueBackend>")]` (or generic backend parameter).
   - Provide `SnixStoreIO` (existing in-process mode) and `GrpcGlueBackend` (remote daemon mode) implementations.
   - Move pure builtins `parseFlakeRef` and `placeholder` out of stateful glue builtins into pure builtins so they require zero backend calls.
4. **Create the isolated `quenix-eval` binary**:
   - Depend on `snix-eval` **without** `feature = "impure"` (`StdIO` excluded at compile time; I/O builtins that only yield `VMRequest` sit under a separate `io-builtins` feature).
   - Depend on `quenix-proto` and `quenix-eval-client` only — **no** `reqwest`, `walkdir`, `snix-store`, `snix-build`, or `snix-build-glue`.
5. **Verify `NIX_PATH` resolution**:
   - Confirm `snix/eval/src/nix_search_path.rs` uses only `EvalIO::path_exists` (zero direct `std::fs` calls).

## Verification

- Run `snix-eval`'s `nix-lang-test-suite` via `quenix-eval` connected to `quenixd` over a Unix socket.
- Run `cargo tree -p quenix-eval` and assert zero dependencies on `reqwest`, `walkdir`, `snix-store`, `snix-build`, and `snix-build-glue`.
- Verify `HashFile` fallback works cleanly when `eval.hash_file` capability is disabled on the daemon.
