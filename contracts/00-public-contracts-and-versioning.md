# Public Contracts, Compatibility & Versioning

This document defines the stability invariants that let Quenix evolve internally without breaking public Rust traits, gRPC wire contracts, or third-party frontends.

## 1. Protobuf Compatibility Rules

Quenix follows strict additive-only evolution within a major package version (`v1`):

1. **Never reuse or renumber deleted field tags or enum values.** Mark removed numbers and names with `reserved`.
2. **Never change a field's type or cardinality** (`singular` ↔ `repeated`) in `v1`. Add a new field and deprecate the old one.
3. **Never rename packages or RPC method names** within `v1`. Breaking changes require a new package (`v2`) served side by side with `v1`.
4. **Always use `quenix.common.v1` canonical types** for hashes (`HashDigest`), spans (`SourceSpan`), progress (`OperationEvent`), store path info (`StorePathInfo`), policies (`SourcePolicy`), and capabilities (`ApiCap`).
5. **Enforce via `buf` in CI**: `proto/buf.yaml` enforces `STANDARD`, `FILE_LOWER_SNAKE_CASE`, and `FILE`-level breaking-change checks.

## 2. Capability Negotiation Registry (`ApiCap`)

Modeled on BuildKit's `util/apicaps/pb/caps.proto`, daemons return supported capabilities in both `EvalBridge.Ping` and `EvalBridge.CreateSessionResponse`:

| Capability ID | Meaning When `enabled = true` | Client Fallback When Disabled |
| --- | --- | --- |
| `eval.hash_file` | Daemon implements `EvalBridge.HashFile` locally | Stream via `OpenFile` and hash in evaluator |
| `eval.ifd` | Daemon honors `realize_if_needed = true` on read RPCs | Call `RealizeStorePaths` explicitly before reading |
| `fetch.git` | Daemon supports `GitFetch` in `FetchSource` | Return `Unimplemented` error for `builtins.fetchGit` |
| `fetch.lazy` | Daemon supports `allow_lazy = true` deferred fetches | Pass `allow_lazy = false` (eager fetch) |
| `ingest.filtered_stream` | Daemon supports bidi `IngestFilteredPath` | Return clear unsupported error for `filterSource` |
| `control.session_tunnel` | Daemon supports multiplexed `Control.Session` | Require `allowed_roots` on daemon host |

Clients MUST check capability flags before relying on optional fast-paths or newly added features.

## 3. Typed Error Contract (`google.rpc.Status`)

Errors returned by `EvalBridge` and `Control` use standard gRPC status codes paired with typed detail payloads from `quenix.common.v1` (`errors.proto`):

| Condition | gRPC Code | Detail Payload |
| --- | --- | --- |
| Policy blocks URL, repo, path, env, or drv | `PERMISSION_DENIED` | `PolicyDeniedError` |
| Path escapes session `allowed_roots` | `PERMISSION_DENIED` | `PathOutOfBoundsError` |
| Expected hash ≠ actual hash | `FAILED_PRECONDITION` | `HashMismatchError` |
| Build exited nonzero or omitted output | `ABORTED` / `INTERNAL` | `BuildFailedError` |
| File/store path does not exist | `NOT_FOUND` | Standard message |
| Unsupported optional feature/cap | `UNIMPLEMENTED` | Standard message |
| Unknown/expired `session_id` | `INVALID_ARGUMENT` | Standard message |

All URLs in error messages and `HashMismatchError.subject` / `PolicyDeniedError.redacted_identifier` MUST have usernames/passwords redacted before leaving `quenixd`.

## 4. Internal Rust Trait Contracts

To keep `snix-eval` and `snix-glue` decoupled from gRPC transport details:

- **`snix_eval::EvalIO`**: Sole filesystem/env/clock/path-resolution seam inside `snix-eval`. Add only minimal additive methods with safe default impls:
  - `fn current_time(&self) -> Option<i64> { None }`
  - `fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> { Ok(path.to_path_buf()) }`
  - `fn current_dir(&self) -> io::Result<PathBuf> { Err(io::Error::new(io::ErrorKind::Unsupported, "current_dir unavailable")) }`
- **`Compiler` input contract**: Pass `root_dir` (pre-resolved directory), `canonical_file_path` (for `__curPos`), and `nix_path` explicitly so compiling Nix code performs **zero** `std::fs` or `std::env` calls.
- **`GlueBackend` (new trait in `snix-glue`)**: Abstracts store ingestion, fetching, derivation registration, and realization so builtins in `derivation.rs`, `fetchers.rs`, and `import.rs` never depend on concrete `SnixStoreIO` or `tonic::Channel` types.
  - Implementations: `SnixStoreIO` (in-process) and `GrpcGlueBackend` (over `EvalBridge`).

## 5. Single-Source-of-Truth Invariants

1. **Daemon owns `KnownPaths`**: Each `EvalSession` owns its own `KnownPaths` registry. Concurrent sessions never share unbuilt derivations or deferred fetches.
2. **Daemon owns `Store` & `BuildService`**: Only `quenixd` reads/writes `BlobEngine`, `DirectoryService`, `PathInfoService`, `NarCalculationService`, and invokes `BuildService`.
3. **Evaluator owns VM & Closures**: Only the evaluator executes Nix bytecode and filter closures (`builtins.filterSource` / `builtins.path { filter = ...; }`).
4. **Evaluator binary is pure by construction**: `quenix-eval` compiles without `snix-eval/impure` (`StdIO`), `reqwest`, `walkdir`, `snix-store`, `snix-build`, or `snix-build-glue`, and performs zero `std::fs` / `std::env` / `SystemTime` calls.
5. **Session-scoped environment defaults**: `store_dir`, `current_time_unix`, `current_dir`, `nix_path`, and `home_dir` are returned upfront in `CreateSessionResponse` and cached by `GrpcEvalIO` (empty/pinned in pure mode).
