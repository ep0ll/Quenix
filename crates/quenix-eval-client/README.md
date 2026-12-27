<h1 align="center">quenix-eval-client</h1>

<p align="center"><b>Strictly sandboxed Nix expression evaluator client backed by gRPC.</b></p>

`quenix-eval-client` wires `snix-eval` to `quenixd` over `EvalBridge` gRPC so expression evaluation can run with zero direct host filesystem, environment, network, or store access.

## Compile-Time Guarantees

- Depends on `snix-eval` with `default-features = false` (excludes `impure` / `StdIO`).
- Zero `reqwest`, `walkdir`, `snix-store`, `snix-build`, or `snix-build-glue` dependencies.
- Every filesystem read, wall-clock query, environment lookup, source fetch, store write, and realization traverses `EvalBridge` gRPC through `GrpcEvalIO` and `GrpcGlueBackend`.

## Usage

```rust
use quenix_eval_client::{GrpcEvalIO, SessionContext, evaluate_nix_with_source};

let (eval_result, source_map) = evaluate_nix_with_source(
    eval_io,
    "1 + 2",
    None,
);
assert!(eval_result.errors.is_empty());
```

### Public API

- `evaluate_nix(eval_io, code, location)` — evaluates a Nix expression and returns `EvaluationResult`.
- `evaluate_nix_with_source(eval_io, code, location)` — also returns `snix_eval::SourceCode` for source-span warning formatting via `EvalWarning::fancy_format_str`.
- `GrpcEvalIO` / `SessionContext` — `snix_eval::EvalIO` implementation backed by `quenixd`.
- `GrpcGlueBackend` / `GlueBackend` / `FetchSpec` — derivation and fetcher bridge over gRPC.
- `quenix_builtins(backend)` — registers Quenix's client-side Nix builtins.
- Re-exports `Builtin`, `ErrorKind`, `EvalIO`, `Evaluation`, `EvaluationResult`, `FileType`, and `Value` from `snix-eval`.

## How It Avoids Sandbox Violations

- Resolves evaluation `location` to an absolute path using the daemon session's `current_dir` before calling `snix-eval`, preventing `std::env::current_dir()` calls that fail under strict macOS Seatbelt.
- Pre-evaluates the bundled `derivation.nix` with an explicit absolute `location` using `DummyIO`.
- Registers `scopedImport` directly against `GrpcEvalIO` and the initialized `GlobalsMap`.

## Testing

```console
$ cargo check -p quenix-eval-client
$ cargo test -p quenix-eval-client
```

## License

MIT.
