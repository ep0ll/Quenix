# Builtin Migration Matrix (`snix` → `quenixd` gRPC)

Complete mapping of every impure or store-coupled builtin in `/Users/sai/vscode/snix` to its execution location and gRPC contract in Quenix.

| Builtin | Current Location in `snix` | Current Side Effect | Quenix Location | `EvalBridge` RPC / Cap |
| --- | --- | --- | --- | --- |
| `builtins.pathExists` | `snix/eval/src/builtins/impure.rs` | `EvalIO::path_exists` (`StdIO` fallback) | Daemon | `PathExists` |
| `builtins.readDir` | `snix/eval/src/builtins/impure.rs` | `EvalIO::read_dir` (`StdIO` fallback) | Daemon | `ReadDir` |
| `builtins.readFile` | `snix/eval/src/builtins/impure.rs` | `EvalIO::open` (`StdIO` fallback) | Daemon | `OpenFile` (stream) |
| `builtins.readFileType` | `snix/eval/src/builtins/impure.rs` | `EvalIO::file_type` (`StdIO` fallback) | Daemon | `StatFile` |
| `builtins.hashFile` | `snix/eval/src/builtins/impure.rs` | `EvalIO::open` + hash | Daemon (preferred) or Evaluator fallback | `HashFile` (`eval.hash_file`) / `OpenFile` |
| `builtins.getEnv` | `snix/eval/src/builtins/impure.rs` | `std::env::var_os` | Daemon (policy-gated) | `GetEnv` |
| `builtins.currentTime` | `snix/eval/src/builtins/impure.rs` | `SystemTime::now()` | Daemon (pinned in pure mode) | Cached from `CreateSessionResponse` |
| `builtins.storeDir` | `snix/eval/src/io.rs` | `EvalIO::store_dir` | Daemon | Cached from `CreateSessionResponse` |
| `builtins.unsafeGetAttrPos` | `snix/eval/src/vm/generators.rs` | `std::fs::canonicalize` | Daemon | `CanonicalizePath` |
| Path literal coercion (`"${./foo}"`) | `snix/eval/src/vm/generators.rs` (`VMRequest::PathImport`) | `EvalIO::import_path` | Daemon | `ImportPath` |
| `<...>` (`NIX_PATH` lookup) | `snix/eval/src/nix_search_path.rs` | `EvalIO::path_exists` | Daemon | `PathExists` |
| `builtins.path` (no filter) | `snix/glue/src/builtins/import.rs` | `walkdir`, `std::fs`, `BlobEngine`, `PathInfoService` | Daemon | `ImportPath` |
| `builtins.path` (with filter) | `snix/glue/src/builtins/import.rs` | `walkdir` + Nix closure callback | Daemon walks; Evaluator runs closure | `IngestFilteredPath` (`ingest.filtered_stream`) |
| `builtins.filterSource` | `snix/glue/src/builtins/import.rs` | `walkdir` + Nix closure callback | Daemon walks; Evaluator runs closure | `IngestFilteredPath` (`ingest.filtered_stream`) |
| `builtins.storePath` | `snix/glue/src/builtins/import.rs` | `EvalIO::path_exists` | Daemon | `PathExists` |
| `builtins.toFile` | `snix/glue/src/builtins/import.rs` | `BlobEngine`, `NarCalculationService`, `PathInfoService` | Daemon | `WriteTextToStore` |
| `builtins.fetchurl` | `snix/glue/src/builtins/fetchers.rs` | `reqwest` / `KnownPaths::add_fetch` | Daemon (lazy or eager) | `FetchSource` (`UrlFetch`, `fetch.lazy`) |
| `builtins.fetchTarball` | `snix/glue/src/builtins/fetchers.rs` | `reqwest` / archive ingest / `KnownPaths` | Daemon (lazy or eager) | `FetchSource` (`TarballFetch`, `fetch.lazy`) |
| `builtins.fetchGit` | `snix/glue/src/builtins/fetchers.rs` | Currently `NotImplemented` | Daemon (new impl) | `FetchSource` (`GitFetch`, `fetch.git`) |
| `builtins.parseFlakeRef` | `snix/glue/src/builtins/fetchers.rs` | None (pure string parsing) | Evaluator (move to pure builtins) | None |
| `builtins.placeholder` | `snix/glue/src/builtins/derivation.rs` | None (pure hash calculation) | Evaluator (move to pure builtins) | None |
| `builtins.derivationStrict` | `snix/glue/src/builtins/derivation.rs` | `KnownPaths::add_derivation` | Evaluator builds ATerm; Daemon registers | `RegisterDerivation` |
| IFD / store path realization | `snix/glue/src/snix_store_io.rs` | `BuildScheduler::realize_store_path` | Daemon (automatic on read or explicit) | `RealizeStorePaths` / `realize_if_needed` (`eval.ifd`) |
| `/__corepkgs__/fetchurl.nix` | `snix/glue/src/snix_io.rs` | Virtual `include_bytes!` | Daemon virtual handler | `PathExists` / `StatFile` / `OpenFile` |
