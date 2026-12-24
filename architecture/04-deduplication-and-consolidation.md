# Deduplication, Consolidation & Extensibility Refinements

This document records every merge, split, deduplication, and future-proofing improvement applied over the initial draft architecture.

## 1. Extracted `quenix.common.v1` (Removed Cross-Service Coupling)

**Before**: `policy.proto` lived under `quenix/eval/v1/`, forcing `control.proto` to depend on `eval/v1`. Messages like `FileType`, `OperationEvent` vs. `StatusEvent`, `StorePathResponse` vs. `RealizeCompleted`, and `InfoResponse` vs. `ServerInfo` were duplicated across services.

**After**: Clean strict-DAG layering:

```text
quenix.common.v1  (types.proto, caps.proto, errors.proto, policy.proto)
        ▲                       ▲
        │                       │
quenix.eval.v1          quenix.control.v1
(eval_bridge.proto)       (control.proto)
```

| Duplicated Concept (Before) | Canonical Type (After) | Location |
| --- | --- | --- |
| `StorePathResponse` + `RealizeCompleted` | `StorePathInfo` | `quenix/common/v1/types.proto` |
| `RealizeProgress` + `StatusEvent` | `OperationEvent` + `OperationStage` | `quenix/common/v1/types.proto` |
| `RealizeLogChunk` | `LogChunk` | `quenix/common/v1/types.proto` |
| `EmitWarningRequest.{file,line,column}` | `SourceSpan` | `quenix/common/v1/types.proto` |
| `UrlFetch.expected_hash` (`string`) vs. `TarballFetch.expected_nar_sha256` (`bytes`) vs. `GitFetch.expected_nar_sha256` (`string`) | `HashDigest` (`raw` bytes or `encoded` string + `HashAlgo`) | `quenix/common/v1/types.proto` |
| `Control.InfoResponse` fields | `ServerInfo` (shared by `EvalBridge.PongResponse` and `Control.InfoResponse`) | `quenix/common/v1/caps.proto` |
| Untyped error strings (`RealizeFailed.message`) | `google.rpc.Status.details` with `HashMismatchError`, `PolicyDeniedError`, `BuildFailedError`, `PathOutOfBoundsError` | `quenix/common/v1/errors.proto` |
| `quenix/eval/v1/policy.proto` | `quenix/common/v1/policy.proto` | `quenix/common/v1/policy.proto` |

## 2. Eliminated Redundant RPCs & Wire Noise

- **Dropped `GetCurrentTime` and `GetStoreDir` unary RPCs**: Both values are already returned upfront in `CreateSessionResponse`, removing unnecessary round-trips on the evaluation hot path.
- **Dropped `FileChunk.eof` boolean**: In gRPC server streaming, stream termination itself signals EOF. Sending `eof` on every chunk wastes framing logic and invites inconsistent states.
- **Merged existence into `StatFileResponse.exists`**: Callers needing both existence and metadata do one round-trip, while `PathExists` stays dedicated for hot-path `NIX_PATH` probing and `builtins.pathExists`.
- **Single `KnownPaths` source of truth**: The daemon owns `KnownPaths` exclusively. `RegisterDerivationResponse` returns `{ drv_path, outputs }` so the evaluator caches only the tiny `drv_path → output names` map rather than duplicating derivation structs or registration logic.

## 3. Added Zero-Breaking-Change Extension Hooks

- **BuildKit-style `Ping` + `ApiCap` negotiation**: Optional optimizations (`eval.hash_file`, `fetch.git`, `ingest.filtered_stream`, `control.session_tunnel`) are advertised dynamically at handshake time. New evaluators gracefully fall back when talking to older daemons.
- **Optional `handle` field on `PathRequest` / `OpenFileRequest`**: Supports future opaque content refs (like BuildKit `LLBBridge` refs for virtual or unmaterialized trees) without changing method signatures.
- **`reserved` field ranges** on extensible messages (`CreateSessionRequest`, `CreateSessionResponse`, `PathRequest`, `OpenFileRequest`, `ImportPathRequest`, `FetchSourceRequest`, `RegisterDerivationRequest`, `StorePathInfo`, `OperationEvent`, `UsageRecord`, `PruneRequest`).
- **Server-side `HashFile` fast-path**: Allows `builtins.hashFile` to hash large files directly inside `quenixd` instead of streaming gigabytes across the Unix socket, while falling back to `OpenFile` streaming when `eval.hash_file` is disabled.

## 4. Clean Split of Rust Crate Responsibilities

```text
quenix-proto         (tonic/prost generated code only; zero business logic)
   ▲          ▲
   │          │
quenix-eval-client   quenixd (or snix-nix-daemon)
(GrpcEvalIO +        (EvalBridgeServer + ControlServer + SessionManager +
 GrpcGlueBackend;     SourcePolicyEngine + Shared BuildScheduler)
 no fs/net/store)
```

Splitting `quenix-proto` (wire types) from `quenix-eval-client` (pure evaluator RPC adapter) and `quenixd` (daemon server) guarantees that:
- `quenix-eval` cannot accidentally pull in `reqwest`, `walkdir`, `snix-store`, or `snix-build-glue`.
- Third-party frontends (Go, Python, Wasm) can implement `EvalBridge` clients directly from `proto/` without touching Rust internals.
