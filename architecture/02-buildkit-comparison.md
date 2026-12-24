# Learning from BuildKit: Mapping Protos to Quenix

BuildKit cleanly separates **unprivileged frontends** (e.g., Dockerfile, Earthfile, custom build languages) from **privileged daemon execution** (`buildkitd`). Studying BuildKit's protos in `/Users/sai/vscode/buildkit` gives Quenix a battle-tested blueprint.

## BuildKit Proto Architecture Summary

| BuildKit Proto File | Role | Key Services / Messages |
| --- | --- | --- |
| `frontend/gateway/pb/gateway.proto` | Frontend ↔ Daemon RPC bridge | `LLBBridge`: `Ping`, `ResolveSourceMeta`, `ResolveImageConfig`, `Solve`, `ReadFile`, `ReadDir`, `StatFile`, `Evaluate`, `Inputs`, `Return`, `Warn`, `NewContainer`, `ExecProcess`, `ReleaseContainer` |
| `solver/pb/ops.proto` | Content-addressed DAG representation | `Definition`, `Op` (`ExecOp`, `SourceOp`, `FileOp`, `BuildOp`, `MergeOp`, `DiffOp`), `Platform`, `NetMode`, `SecurityMode`, `SourceInfo` |
| `api/services/control/control.proto` | CLI ↔ Daemon control plane | `Control`: `Solve`, `Status` (stream), `Session` (bidi stream for local fs/secrets/SSH), `DiskUsage`, `Prune`, `ListWorkers`, `Info`, `ListenBuildHistory` |
| `sourcepolicy/pb/policy.proto` | Policy control over external sources | `Policy`, `Rule` (`ALLOW`, `DENY`, `CONVERT`), `Selector` (`WILDCARD`, `EXACT`, `REGEX`), `AttrConstraint` |
| `util/apicaps/pb/caps.proto` | Forward/backward capability negotiation | `APICap` (`ID`, `Enabled`, `Deprecated`, `DisabledReason`, `DisabledAlternative`) |
| `solver/errdefs/errdefs.proto` | Typed structured error details | `Vertex`, `Source`, `Frontend`, `CompatibilityFeature`, `Solve`, `FileAction` |

## Why BuildKit's Split Works So Well

1. **No direct host I/O in the frontend**: When a Dockerfile frontend needs to resolve a git repo, HTTP tarball, or container image, it never opens a TCP socket. It calls `LLBBridge.ResolveSourceMeta`.
2. **File access is scoped to refs**: `ReadFile`, `ReadDir`, and `StatFile` accept a `Ref` (an opaque handle to a solved/fetched content tree) rather than unrestricted host paths.
3. **Host inputs flow through a Session**: In `control.proto`, `rpc Session(stream BytesMessage) returns (stream BytesMessage)` tunnels client-side capabilities (local filesystem context, SSH agent, secrets) into the daemon only when explicitly allowed.
4. **Source policy is enforced centrally**: Every `ResolveSourceMeta` and `Solve` request carries `repeated sourcepolicy.Policy SourcePolicies` so the daemon can deny, allow, or rewrite URLs/repos in one place.
5. **Capability negotiation prevents breaking changes**: `LLBBridge.Ping` returns `repeated APICap` so older frontends and newer daemons (or vice versa) negotiate optional features dynamically.
6. **Typed error details eliminate string parsing**: `google.rpc.Status` carries structured `errdefs` payloads (`Source`, `Vertex`, `FileAction`).

## Direct Concept Mapping: BuildKit → Quenix

| BuildKit Concept | Quenix / Snix Equivalent | Notes |
| --- | --- | --- |
| Frontend (e.g., `dockerfile.v0`) | Sandboxed evaluator (`quenix-eval`) | Runs Nix bytecode; zero fs/net/env authority |
| `LLBBridge` (`gateway.proto`) | `quenix.eval.v1.EvalBridge` | Single gRPC service covering all non-sandbox Nix evaluation ops |
| `LLBBridge.Ping` + `apicaps.APICap` | `EvalBridge.Ping` + `quenix.common.v1.ApiCap` | Negotiates optional fast-paths (`eval.hash_file`, `fetch.git`, etc.) |
| `LLBBridge.ResolveSourceMeta` | `EvalBridge.FetchSource` | Handles `fetchurl`, `fetchTarball`, `fetchGit`, `NAR`, `Executable` |
| `LLBBridge.ReadFile` / `ReadDir` / `StatFile` | `EvalBridge.OpenFile` (stream), `ReadDir`, `StatFile`, `PathExists` | Works on store paths (with IFD) and policy-allowed host paths; optional `handle` reserves BuildKit-style ref support |
| `LLBBridge.Solve` / `Evaluate` | `EvalBridge.RegisterDerivation` + `RealizeStorePaths` | Daemon owns `KnownPaths` and `BuildScheduler` |
| `LLBBridge.Warn` | `EvalBridge.EmitWarning` | Uses canonical `quenix.common.v1.SourceSpan` |
| `solver/pb/ops.proto` (`Op` DAG) | `snix.build.v1.BuildRequest` + Nix `Derivation` ATerm | Reuses existing Snix build proto |
| `sourcepolicy/pb/policy.proto` | `quenix.common.v1.SourcePolicy` | Shared across `EvalBridge` and `Control` |
| `solver/errdefs/errdefs.proto` | `quenix.common.v1` `errors.proto` | Typed `HashMismatchError`, `PolicyDeniedError`, `BuildFailedError`, `PathOutOfBoundsError` |
| `control.proto` (`Status`, `Prune`, `DiskUsage`, `Session`) | `quenix.control.v1.Control` | Reuses canonical `OperationEvent` and `ServerInfo` |

## Key Differences Between BuildKit and Nix Evaluation

1. **Import From Derivation (IFD)**: Unlike Dockerfile frontends that emit a full DAG before execution, `builtins.readFile "${drv}/file"` blocks evaluation until `drv` is built.
   - Solution: `OpenFile`, `ReadDir`, `StatFile`, `PathExists`, and `HashFile` carry `realize_if_needed` so `quenixd` transparently triggers `BuildScheduler::realize_store_path`.
2. **Dynamic path filters (`builtins.filterSource`, `builtins.path { filter = ...; }`)**: Filter functions are arbitrary Nix closures living in the evaluator VM.
   - Solution: `EvalBridge.IngestFilteredPath` is a bidirectional gRPC stream — the daemon walks the directory and sends `FilterQuery`, the evaluator invokes the closure and replies `FilterDecision`, and the daemon ingests accepted entries and returns `StorePathInfo`.
