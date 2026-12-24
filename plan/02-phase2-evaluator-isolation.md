# Phase 2: Evaluator Isolation & `GrpcEvalIO`

## Objectives

Remove **all** direct host side effects from the evaluator process by implementing `GrpcEvalIO` against `snix-eval`'s `EvalIO` trait, closing the two hidden leaks inside `snix/eval`, and decoupling glue builtins from `Rc<SnixStoreIO>`.

## Concrete Tasks

1. **Close hidden leaks in `snix/eval`**:
   - **`builtins.currentTime`** (`snix/eval/src/builtins/impure.rs`):
     - Currently calls `SystemTime::now()` directly.
     - Add `fn current_time(&self) -> Option<i64>` (or `VMRequest::CurrentTime`) to `EvalIO` so the evaluator asks the daemon via `EvalBridge.GetCurrentTime` (and returns the session-pinned value in pure mode).
   - **`VMRequest::GetSpanPos`** (`snix/eval/src/vm/generators.rs`):
     - Currently calls `std::fs::canonicalize(file.name())` directly.
     - Add `fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>` to `EvalIO` so `builtins.unsafeGetAttrPos` delegates to `EvalBridge.CanonicalizePath`.
2. **Build `GrpcEvalIO` crate (e.g., `quenix-eval-client`)**:
   - Implements `snix_eval::EvalIO` by delegating to an `EvalBridgeClient<Channel>` using a dedicated Tokio handle / `block_in_place` or `current_thread` runtime bridge (matching `snix-eval`'s synchronous `EvalIO` trait boundary).
   - For `open(&self, path)`: stream `FileChunk` frames from `EvalBridge.OpenFile` into an `io::Read` adapter (avoiding buffering giant files in RAM all at once).
   - Maintain an evaluator-local read-only cache for `store_dir` and `current_time` (fetched once at `CreateSession`).
3. **Decouple `snix-glue` builtins from `Rc<SnixStoreIO>`**:
   - Currently `derivation.rs`, `fetchers.rs`, and `import.rs` all hardcode `#[builtins(state = "Rc<SnixStoreIO>")]`.
   - Extract a trait (e.g., `GlueBackend` or `EvalStoreBridge`) implemented by:
     - `SnixStoreIO` (keeps existing in-process behavior if desired during transition).
     - `GrpcGlueBackend` (calls `EvalBridge` RPCs for every store/fetch/import/derivation operation).
   - Move `parseFlakeRef` and `placeholder` out of stateful builtins into pure builtins (they do not need `SnixStoreIO` at all).
4. **Create the isolated `quenix-eval` binary**:
   - Enable `snix-eval` **without** `feature = "impure"` (`StdIO` absent).
   - Do **not** depend on `reqwest`, `walkdir`, `snix-store`, `snix-build`, or `snix-build-glue`.
   - Keep `impure_builtins` that only route through `EvalIO` / `VMRequest` behind a feature flag (e.g., `io-builtins`) separate from `StdIO` (`stdio`).
5. **Handle `NIX_PATH` resolution purely via `EvalIO`**:
   - Verify `nix_search_path.rs` only calls `path_exists` on `EvalIO` (no direct `std::fs` calls) so `<nixpkgs>` lookups go through `EvalBridge.PathExists`.

## Verification

- Run `snix-eval`'s language test suite (`nix-lang-test-suite`) against `quenix-eval` talking to `quenixd` over a Unix socket.
- Inspect `Cargo.toml` dependency graph (`cargo tree -p quenix-eval`) to confirm zero dependencies on `reqwest`, `walkdir`, `snix-store`, `snix-build`, `snix-build-glue`.
