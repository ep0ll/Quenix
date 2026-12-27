<h1 align="center">quenix-proto</h1>

<p align="center"><b>Generated protobuf &amp; gRPC wire types for Quenix.</b></p>

`quenix-proto` contains the shared `prost`/`tonic` message definitions and capability identifiers used by every Quenix client (`quenix-eval`, `velto`, `quenix-eval-client`, `tyvix`) and the privileged daemon (`quenixd`). It contains **wire types only**—zero filesystem, network, or store logic lives here.

## Services

- **`quenix.common.v1`** — Shared primitives (`ApiCap`, `FileMeta`, `FileType`, `HashAlgo`, `HashDigest`, `OperationEvent`, `OperationStage`, `PolicyKind`, `ServerInfo`, `StorePathInfo`).
- **`quenix.eval.v1` (`EvalBridge`)** — Session lifecycle, sandboxed filesystem reads (`path_exists`, `stat_file`, `read_dir`, `open_file`, `hash_file`, `canonicalize_path`), `get_env`, `import_path`, `ingest_filtered_path`, `write_text_to_store`, `fetch_source`, `register_derivation`, and streaming `realize_store_paths`.
- **`quenix.control.v1` (`Control`)** — Daemon inspection and store management (`info`, `disk_usage`, `prune`, `add_temp_root`, `add_indirect_root`, `watch_status`, `query_path_info`, `query_path_from_hash_part`, `add_to_store_nar`, `nar_from_path`, `query_missing`, `query_derivation_output_map`, `session`).

## Capabilities

Modeled on BuildKit `apicaps`, clients can negotiate enabled daemon features with `quenix_proto::has_cap`:

```rust
use quenix_proto::{caps, has_cap};

let supports_ifd = has_cap(&server_info.capabilities, caps::EVAL_IFD);
let supports_git = has_cap(&server_info.capabilities, caps::FETCH_GIT);
```

Defined constants in `quenix_proto::caps`:

- `EVAL_HASH_FILE` (`"eval.hash_file"`)
- `EVAL_IFD` (`"eval.ifd"`)
- `FETCH_GIT` (`"fetch.git"`)
- `FETCH_MERCURIAL` (`"fetch.mercurial"`)
- `FETCH_LAZY` (`"fetch.lazy"`)
- `INGEST_FILTERED_STREAM` (`"ingest.filtered_stream"`)
- `CONTROL_SESSION_TUNNEL` (`"control.session_tunnel"`)

## Building

Generated Rust sources are checked in under `proto/gen/rust/` and included via `include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../proto/gen/rust/..."))`.

```console
$ cargo check -p quenix-proto
```

## License

MIT.
