# Learning from BuildKit: Mapping Protos to Quenix

BuildKit cleanly separates **unprivileged frontends** (e.g., Dockerfile, Earthfile, custom build languages) from **privileged daemon execution** (`buildkitd`). Studying BuildKit's protos in `/Users/sai/vscode/buildkit` gives Quenix a battle-tested blueprint.

## BuildKit Proto Architecture Summary

| BuildKit Proto File | Role | Key Services / Messages |
| --- | --- | --- |
| `frontend/gateway/pb/gateway.proto` | Frontend ↔ Daemon RPC bridge | `LLBBridge`: `ResolveSourceMeta`, `ResolveImageConfig`, `Solve`, `ReadFile`, `ReadDir`, `StatFile`, `Evaluate`, `Inputs`, `Return`, `Warn`, `NewContainer`, `ExecProcess`, `ReleaseContainer` |
| `solver/pb/ops.proto` | Content-addressed DAG representation | `Definition`, `Op` (`ExecOp`, `SourceOp`, `FileOp`, `BuildOp`, `MergeOp`, `DiffOp`), `Platform`, `NetMode`, `SecurityMode`, `SourceInfo` |
| `api/services/control/control.proto` | CLI ↔ Daemon control plane | `Control`: `Solve`, `Status` (stream), `Session` (bidi stream for local fs/secrets/SSH), `DiskUsage`, `Prune`, `ListWorkers`, `Info`, `ListenBuildHistory` |
| `sourcepolicy/pb/policy.proto` | Policy control over external sources | `Policy`, `Rule` (`ALLOW`, `DENY`, `CONVERT`), `Selector` (`WILDCARD`, `EXACT`, `REGEX`), `AttrConstraint` |

## Why BuildKit's Split Works So Well

1. **No direct host I/O in the frontend**: When a Dockerfile frontend needs to resolve a git repo, HTTP tarball, or container image, it never opens a TCP socket. It calls `LLBBridge.ResolveSourceMeta`.
2. **File access is scoped to refs**: `ReadFile`, `ReadDir`, and `StatFile` accept a `Ref` (an opaque handle to a solved/fetched content tree) rather than unrestricted host paths.
3. **Host inputs flow through a Session**: In `control.proto`, `rpc Session(stream BytesMessage) returns (stream BytesMessage)` tunnels client-side capabilities (local filesystem context, SSH agent, secrets) into the daemon only when explicitly allowed.
4. **Source policy is enforced centrally**: Every `ResolveSourceMeta` and `Solve` request carries `repeated sourcepolicy.Policy SourcePolicies` so the daemon can deny, allow, or rewrite URLs/repos in one place.
5. **Streaming status and warnings**: Build progress, vertex logs, and structured source-mapped warnings stream back independently of the evaluation result.

## Direct Concept Mapping: BuildKit → Quenix

| BuildKit Concept | Quenix / Snix Equivalent | Notes |
| --- | --- | --- |
| Frontend (e.g., `dockerfile.v0`) | Sandboxed evaluator (`snix-eval` + `GrpcEvalIO`) | Runs Nix bytecode; zero fs/net/env authority |
| `LLBBridge` (`gateway.proto`) | `quenix.eval.v1.EvalBridge` | Single gRPC service covering all non-sandbox Nix evaluation ops |
| `LLBBridge.ResolveSourceMeta` | `EvalBridge.Fetch` / `EvalBridge.ResolveSourceMeta` | Handles `fetchurl`, `fetchTarball`, `fetchGit`, `NAR`, `Executable` |
| `LLBBridge.ReadFile` / `ReadDir` / `StatFile` | `EvalBridge.OpenFile` (stream), `EvalBridge.ReadDir`, `EvalBridge.StatFile`, `EvalBridge.PathExists` | Works transparently on both store paths (with lazy realization) and policy-allowed host paths |
| `LLBBridge.Solve` / `Evaluate` | `EvalBridge.RegisterDerivation` + `EvalBridge.Realize` | Daemon owns `KnownPaths` and `BuildScheduler`; evaluator never runs builds |
| `LLBBridge.Warn` | `EvalBridge.EmitWarning` / `Control.WatchStatus` | Structured warnings with `SourceInfo` spans |
| `LLBBridge.Return` | `EvalBridge.CompleteEval` (optional session finalization) | Reports final evaluated value / drv paths / errors |
| `solver/pb/ops.proto` (`Op` DAG) | `snix.build.v1.BuildRequest` + Nix `Derivation` ATerm | Existing Snix build proto already models sandboxed execution cleanly |
| `sourcepolicy/pb/policy.proto` | `quenix.eval.v1.SourcePolicy` | Allow/deny/rewrite HTTP URLs, git remotes, local path prefixes, env vars |
| `control.proto` (`Control.Session`) | `quenix.control.v1.Control.Session` | Future: let unprivileged clients expose only specific local workspace dirs to a remote `quenixd` |
| `control.proto` (`Status`, `Prune`, `DiskUsage`) | `quenix.control.v1.Control` | Streaming build/fetch progress, GC roots, store usage |

## Key Difference Between BuildKit and Nix Evaluation

Unlike Dockerfile frontends that emit a full DAG before any execution happens, Nix supports **Import From Derivation (IFD)** and **dynamic path filters** (`builtins.filterSource`, `builtins.path { filter = ...; }`):

- **IFD**: During evaluation, `builtins.readFile "${drv}/file"` blocks evaluation until `drv` is built.
  - Solution: `EvalBridge.OpenFile` / `ReadDir` / `StatFile` / `PathExists` transparently trigger daemon-side `BuildScheduler::realize_store_path` when given a store path produced by a registered derivation or deferred fetch.
- **Filter callbacks**: `builtins.filterSource (path: type: ...) ./src` executes a Nix closure inside the evaluator for each directory entry walked by the daemon.
  - Solution: `EvalBridge.IngestFilteredPath` is a **bidirectional gRPC stream**: the daemon walks the directory and sends `FilterQuery { path, file_type }` frames; the evaluator invokes the Nix closure and replies with `FilterDecision { keep }`; when walking finishes, the daemon ingests the accepted entries into `castore` and sends `IngestResult { store_path }`.
