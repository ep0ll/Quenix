# Quenix Architecture Overview: Separating Nix Evaluation from the Daemon via gRPC

## Goal

Decouple the **Nix expression evaluator** (`snix-eval` + a thin, unprivileged evaluator frontend) from the **privileged daemon** (`quenixd` / evolved `snix-nix-daemon`) across an explicit **gRPC boundary**, modeled after how BuildKit separates unprivileged frontends from `buildkitd` via `LLBBridge`.

After this separation:

- The **evaluator process** is purely computational (sandboxed): it parses, compiles, and runs Nix bytecode without direct access to the host filesystem, environment variables, network, HTTP clients, git repositories, Nix store, or build execution.
- The **daemon (`quenixd`)** owns **all** non-sandboxed side effects:
  - Host filesystem reads/stats/directory listings (mediated by policy and session forwarding).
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
|  - GrpcEvalIO implements EvalIO   |   gRPC /     |  - SourcePolicy engine                 |
|  - Pure builtins only             |<------------>|  - Fetcher (HTTP, Tarball, Git, NAR)   |
|  - Impure / Glue builtins stub    |  Unix Sock   |  - KnownPaths + Derivation registry    |
|    to EvalBridge RPC calls        |   or TCP     |  - BuildScheduler + BuildService       |
|  - Filter callbacks evaluated     |              |  - castore / store / PathInfoService   |
|    locally over streaming RPC     |              |  - Local Session / fsutil forwarding   |
+-----------------------------------+              +----------------------------------------+
```

## Core Design Principles

1. **Zero ambient authority in the evaluator** — mirrors BuildKit's frontend model where a Dockerfile frontend cannot touch `/`, open sockets, or invoke `runc` directly; it calls `LLBBridge`.
2. **Reuse Snix's existing `EvalIO` and generator suspension seam** — `snix-eval` already isolates filesystem/env I/O behind `EvalIO` and suspends builtins via `VMRequest` / `VMResponse`. We swap `StdIO` / `SnixStoreIO` for `GrpcEvalIO`.
3. **Reuse Snix's existing protobuf store & build contracts** — `snix.castore.v1`, `snix.store.v1`, and `snix.build.v1` remain the underlying data plane; Quenix adds the **control plane** (`quenix.eval.v1.EvalBridge`, `quenix.control.v1.Control`, and `quenix.eval.v1.SourcePolicy`).
4. **Preserve lazy evaluation and Nix semantics** — Fixed-output fetches with known hashes can still be deferred via lazy registration in the daemon (`RegisterFetch`) until actually needed by a read or build, just like `SnixStoreIO::fetch_lazy` does today.
5. **Handle `builtins.filterSource` / `builtins.path` callbacks cleanly** — Because Nix filter functions are arbitrary closures that live inside the evaluator VM, path ingestion with a filter uses a **bidirectional gRPC stream** (`IngestFilteredPath`) where the daemon walks the directory and asks the evaluator whether to keep each entry before ingesting it into `castore`.
6. **Build realization moves entirely into the daemon** — `builtins.derivationStrict` registers the derivation in the daemon (`RegisterDerivation`), and any read/IFD (`open`, `read_dir`, `path_exists`, `file_type`) or explicit realization request triggers `BuildScheduler::realize_store_path` strictly server-side.

## Document Map

- `architecture/01-snix-current-state.md` — Deep audit of where non-sandbox operations currently live in `snix`.
- `architecture/02-buildkit-comparison.md` — Mapping BuildKit's `gateway.proto`, `ops.proto`, `control.proto`, and `policy.proto` onto Quenix.
- `architecture/03-security-and-isolation.md` — Trust boundaries, sandboxing the evaluator, session forwarding, and source policies.
- `proto/quenix/eval/v1/eval_bridge.proto` — Draft gRPC service for all evaluator-to-daemon non-sandbox calls.
- `proto/quenix/eval/v1/policy.proto` — Draft source & filesystem policy proto modeled on BuildKit's `sourcepolicy`.
- `proto/quenix/control/v1/control.proto` — Draft daemon control/status/GC/session service.
- `plan/00-roadmap.md` — Phased execution roadmap with milestones and exit criteria.
- `plan/01-phase1-proto-and-grpc-bridge.md` — Protobuf crate setup and `EvalBridge` server/client scaffolding.
- `plan/02-phase2-evaluator-isolation.md` — Decoupling `snix-eval` and `snix-glue` from `StdIO` and `SnixStoreIO`.
- `plan/03-phase3-daemon-realization-and-fetching.md` — Completing `snix-nix-daemon` realization, `fetchGit`, and streaming filtered imports.
- `plan/04-phase4-policy-streaming-and-hardening.md` — Policy enforcement, progress streaming, evaluator OS sandboxing, and testing.
- `plan/05-builtin-migration-matrix.md` — Exact mapping of every impure/glue builtin in `snix` to its gRPC RPC.
