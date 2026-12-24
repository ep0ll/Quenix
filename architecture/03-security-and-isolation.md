# Security, Trust Boundaries & Sandbox Isolation

## Trust Model

| Component | Trust Level | OS Sandbox | Network | Host FS | Store Write | Build Exec |
| --- | --- | --- | --- | --- | --- | --- |
| **Evaluator (`snix-eval` frontend)** | Untrusted / Minimal | Seccomp / Landlock / sandbox-exec / Wasm-capable | None | None | None | None |
| **`quenixd` (Daemon)** | Trusted | Managed service | Yes (policy-gated) | Yes (policy-gated) | Yes | Yes (spawns sandboxed builders) |
| **Builder (`snix-build` worker)** | Untrusted build script | OCI / bwrap / sandbox | None (except FODs) | None (inputs mounted RO) | Outputs only | Self only |

## Session Scoping (Pure vs. Impure Mode)

Every evaluation opens an **evaluation session** (`EvalSession`) via `EvalBridge.CreateSession`:

- **`pure = true` (default for flakes/hermetic eval)**:
  - `GetEnv` returns empty (unless allowlisted).
  - `GetCurrentTime` returns pinned epoch or session-fixed timestamp.
  - `Fetch` rejects unhashed network URLs unless allowed by `SourcePolicy`.
  - Host filesystem reads outside explicit `allowed_roots` (session workspace / store) are denied.
- **`pure = false` (impure eval / legacy Nix compat)**:
  - `GetEnv`, `GetCurrentTime`, unhashed `fetchurl` / `fetchTarball` / `fetchGit`, and host path reads are still executed **by the daemon**, never by the evaluator, and still audited and gated by `SourcePolicy`.

## Enforcing Evaluator Isolation

1. **Compile-time isolation**:
   - Compile `snix-eval` without `feature = "impure"` in the evaluator binary so `StdIO` is not even linked.
   - Do not link `reqwest`, `walkdir`, `snix-store`, `snix-build`, or `snix-build-glue` into the evaluator binary.
   - Only link `snix-eval` (pure), `tonic` (gRPC client), `nix-compat` (store path / hash / derivation types), and the generated `quenix-proto` stubs.
2. **Runtime OS isolation** (Defense in Depth):
   - Linux: Landlock (no filesystem paths except the daemon Unix socket), seccomp-bpf (deny `connect` except `AF_UNIX`, deny `openat`/`execve`).
   - macOS: `sandbox-exec` profile denying network and file reads outside the Unix socket.
   - Optional future target: compile evaluator directly to `wasm32-unknown-unknown` / WASI with host calls mapped to `EvalBridge` RPCs (already hinted at in `snix/eval/src/builtins/impure.rs` comments).

## Path Canonicalization & Traversal Guards

In `quenixd`:

- Reject `..` escapes outside session `allowed_roots` for non-store paths.
- Canonicalize paths inside the daemon (including for `GetSpanPos` / `unsafeGetAttrPos`).
- Keep `COREPKGS_FETCHURL` (`/__corepkgs__/fetchurl.nix`) served as an explicit virtual resource rather than touching host `/__corepkgs__`.
- Never allow an evaluator session to read another session's unregistered `KnownPaths` unless explicitly shared via `session_id`.

## Credential & Secret Hygiene

- Credentials for private git repos, netrc, or authenticated HTTP mirrors live **only inside `quenixd`** (or are forwarded narrowly via `Control.Session`).
- Redact URL usernames/passwords in logs, traces, and gRPC error messages (reusing `redact_url` from `snix/build-glue/src/fetchers/mod.rs`).
