# Quenix Architecture Overview: Separating Nix Evaluation from the Daemon via gRPC

## Goal

Decouple the **Nix expression evaluator** (`snix-eval` + a thin, unprivileged evaluator frontend) from the **privileged daemon** (`quenixd` / evolved `snix-nix-daemon`) across an explicit, versioned **gRPC boundary**, modeled after how BuildKit separates unprivileged frontends from `buildkitd` via `LLBBridge`, `apicaps`, `errdefs`, and `sourcepolicy`.

After this separation:

- The **evaluator process (`quenix-eval`)** is purely computational (sandboxed): it parses, compiles, and runs Nix bytecode without direct access to the host filesystem, environment variables, wall clock, network, HTTP clients, git repositories, Nix store, or build execution.
- The **daemon (`quenixd`)** owns **all** non-sandboxed side effects and is the single source of truth for store state, `KnownPaths`, and realization:
  - Host filesystem reads/stats/directory listings/canonicalization (policy-gated).
  - Path ingestion into `castore` (`import_path`, `builtins.path`, `builtins.filterSource`, `builtins.toFile`).
  - Network and repository fetching (`fetchurl`, `fetchTarball`, `fetchGit`, `NAR`, `Executable`).
  - Derivation registration and full DAG realization (`BuildScheduler`, `KnownPaths`, `BuildService`, IFD).
  - Environment variable lookup (`getEnv`), evaluation clock (`currentTime`), and GC root management.
  - Content store (`BlobEngine`, `DirectoryService`, `PathInfoService`, `NarCalculationService`).

## High-Level Topology

```text
+-----------------------------------+              +----------------------------------------+
|  Evaluator Frontend (Sandboxed)   |              |         quenixd (Daemon)               |
|  - snix-eval (no `impure` / no    |              |  - EvalBridge gRPC Service             |
|    StdIO, no reqwest, no fs)      |              |  - Control gRPC Service                |
|  - GrpcEvalIO implements EvalIO   |   gRPC /     |  - SourcePolicy + ApiCaps engine       |
|  - GrpcGlueBackend (thin stubs)   |<------------>|  - Fetcher (HTTP, Tarball, Git, NAR)   |
|  - Pure builtins only             |  Unix Sock   |  - Per-session KnownPaths registry     |
|  - Filter closures executed       |   or TCP     |  - BuildScheduler + BuildService       |
|    locally over bidi gRPC stream  |              |  - castore / store / PathInfoService   |
+-----------------------------------+              +----------------------------------------+
```

## Protobuf Layering (Strict Downward DAG)

```text
proto/quenix/common/v1/   (types.proto, caps.proto, errors.proto, policy.proto)
        ▲                               ▲
        │                               │
proto/quenix/eval/v1/           proto/quenix/control/v1/
(eval_bridge.proto)               (control.proto)
```

Shared concepts (`HashDigest`, `StorePathInfo`, `OperationEvent`, `LogChunk`, `SourceSpan`, `ApiCap`, `ServerInfo`, `SourcePolicy`, and typed `google.rpc.Status` error details) live strictly in `quenix.common.v1` so services never duplicate types or import across siblings.

## Core Design Principles

1. **Zero ambient authority in the evaluator** — mirrors BuildKit's frontend model where a Dockerfile frontend cannot touch `/`, open sockets, or invoke `runc` directly; it calls `LLBBridge`.
2. **Reuse Snix's existing `EvalIO` and generator suspension seam** — swap `StdIO` / `SnixStoreIO` for `GrpcEvalIO` + `GrpcGlueBackend`.
3. **Reuse Snix's existing protobuf store & build contracts** — `snix.castore.v1`, `snix.store.v1`, and `snix.build.v1` remain the underlying data/worker planes.
4. **Additive-only public contracts + capability negotiation** — `Ping`/`CreateSession` exchange `ApiCap` flags so clients and daemons evolve independently without breaking changes.
5. **Preserve lazy evaluation and Nix semantics** — Fixed-output fetches with known hashes are deferred via `RegisterFetch`/`FetchSource(allow_lazy=true)` until needed.
6. **Handle `builtins.filterSource` / `builtins.path` cleanly** — Bidirectional stream `IngestFilteredPath` keeps directory walking in the daemon and Nix closure evaluation in the evaluator.
7. **Full realization inside the daemon** — `RegisterDerivation` records the derivation in the session's `KnownPaths`; reads with `realize_if_needed=true` (IFD) or `RealizeStorePaths` trigger `BuildScheduler::realize_store_path` server-side.

## Document Map

- `architecture/01-snix-current-state.md` — Deep audit of where non-sandbox operations currently live in `snix`.
- `architecture/02-buildkit-comparison.md` — Mapping BuildKit's `gateway.proto`, `ops.proto`, `control.proto`, `policy.proto`, `caps.proto`, and `errdefs.proto` onto Quenix.
- `architecture/03-security-and-isolation.md` — Trust boundaries, sandboxing the evaluator, session forwarding, and source policies.
- `architecture/04-deduplication-and-consolidation.md` — Record of all merges, splits, deduplications, and future-proofing hooks.
- `contracts/00-public-contracts-and-versioning.md` — Protobuf versioning rules, `ApiCap` registry, typed error contract, Rust trait seams, and ownership invariants.
- `proto/quenix/common/v1/` — Shared canonical types, capabilities, error details, and source policy protos.
- `proto/quenix/eval/v1/eval_bridge.proto` — Evaluator-to-daemon gRPC service.
- `proto/quenix/control/v1/control.proto` — Daemon operator/CLI control service.
- `plan/00-roadmap.md` — Phased execution roadmap with milestones and exit criteria.
- `plan/01-phase1-proto-and-grpc-bridge.md` — Phase 1: `quenix-proto`, `SessionManager`, `Ping`/`ApiCap`, and `EvalIO` RPCs.
- `plan/02-phase2-evaluator-isolation.md` — Phase 2: `EvalIO` leaks closed, `GrpcEvalIO`, `GlueBackend`, and pure `quenix-eval`.
- `plan/03-phase3-daemon-realization-and-fetching.md` — Phase 3: Daemon realization, IFD, `fetchGit`, and streaming `IngestFilteredPath`.
- `plan/04-phase4-policy-streaming-and-hardening.md` — Phase 4: `SourcePolicy`, `Control` streaming, OS sandboxing, and E2E tests.
- `plan/05-builtin-migration-matrix.md` — Exact mapping of every impure/glue builtin in `snix` to its gRPC RPC.
