# Quenix Implementation Roadmap

A 4-phase plan to separate the Nix expression evaluator from the daemon over gRPC, keeping all non-sandboxed operations (filesystem access, fetching, store ingestion, env/clock, and derivation realization) inside `quenixd`.

## Phase Summary

| Phase | Focus | Primary Target Crates / Modules | Exit Criteria |
| --- | --- | --- | --- |
| **Phase 1** | Protobuf contracts & `EvalBridge` gRPC skeleton | `proto/`, new `quenix-proto`, `snix/nix-daemon` (or `quenixd`) | `buf` compiles protos; `quenixd` serves `EvalBridge` over Unix socket; `CreateSession`/`CloseSession`/`EvalIO` round-trip tests pass |
| **Phase 2** | Evaluator isolation & `GrpcEvalIO` | `snix/eval`, `snix/glue` (split into thin RPC client builtins) | Evaluator binary builds **without** `snix-eval/impure`, `StdIO`, `reqwest`, `walkdir`, `snix-store`, or `snix-build-glue`; pure + impure `EvalIO` tests pass over gRPC |
| **Phase 3** | Daemon-side fetching, filtered imports & drv realization | `snix/nix-daemon`, `snix/build-glue` | `RegisterDerivation`, `RealizeStorePaths`, IFD via `OpenFile`/`ReadDir`, `FetchSource` (incl. `fetchGit`), and streaming `IngestFilteredPath` all execute strictly in `quenixd` |
| **Phase 4** | SourcePolicy, progress streaming, OS sandboxing & hardening | `quenixd`, `quenix-eval` CLI, `Control` service | Policy rules block/rewrite disallowed URLs/paths/env; evaluator runs under Landlock/seccomp (Linux) or `sandbox-exec` (macOS); end-to-end nixpkgs eval + build suite passes |

## Dependency Graph

```text
Phase 1 (Protos + EvalBridge skeleton)
   │
   ├──► Phase 2 (GrpcEvalIO + pure/isolated evaluator)
   │       │
   └──► Phase 3 (Daemon realization + FetchGit + IngestFilteredPath)
           │
           ▼
        Phase 4 (SourcePolicy + Control streaming + OS sandbox + E2E tests)
```

## Non-Goals (Out of Scope Initially)

- Breaking compatibility with the existing legacy Nix daemon socket (`nix_compat::nix_daemon::NixDaemonIO`). `quenixd` can continue serving both the legacy Unix socket and the new gRPC `EvalBridge` / `Control` endpoints side by side.
- Replacing `snix.castore.v1`, `snix.store.v1`, or `snix.build.v1`. Those remain the internal data and worker planes.
- Full multi-tenant remote authentication before Phase 4 (start with Unix domain socket + peer UID/permissions, then add mTLS/token auth for remote TCP daemons).
