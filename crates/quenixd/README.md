<h1 align="center">quenixd</h1>

<p align="center"><b>Privileged gRPC daemon backing Quenix evaluation, store, fetching, and builds.</b></p>

`quenixd` serves both `EvalBridge` (`quenix.eval.v1`) and `Control` (`quenix.control.v1`) over TCP or a Unix domain socket. It wraps `snix-castore`, `snix-store`, `snix-build`, `snix-build-glue`, and optionally `nar-bridge` and `snix-castore-http`.

## Running

Evaluation-only over a Unix socket:

```console
$ quenixd --listen-unix /tmp/quenixd.sock
```

With binary-cache substitution and closure materialization into `/nix/store`:

```console
$ sudo RUST_LOG=warn quenixd \
    --listen 127.0.0.1:8001 \
    --substituter https://cache.nixos.org \
    --materialize-dir /nix/store
```

*(Note: `--listen-unix` accepts a bare socket path like `/tmp/quenixd.sock`; clients connect using `unix:///tmp/quenixd.sock` or `/tmp/quenixd.sock`.)*

## Configuration Flags

| Flag | Environment Variable | Default | Description |
| --- | --- | --- | --- |
| `--listen` | `QUENIXD_LISTEN` | `127.0.0.1:8001` | TCP bind address |
| `--listen-unix` | `QUENIXD_LISTEN_UNIX` | *(none)* | Unix socket path to bind instead of TCP |
| `--store-dir` | `QUENIXD_STORE_DIR` | `/nix/store` | Nix store directory path |
| `--blob-store-addr` | `QUENIXD_BLOB_STORE_ADDR` | `memory:` | `snix-castore` BlobStore backend |
| `--chunk-store-addr` | `QUENIXD_CHUNK_STORE_ADDR` | `memory:` | `snix-castore` ChunkStore backend |
| `--directory-service-addr` | `QUENIXD_DIRECTORY_SERVICE_ADDR` | `redb+memory:` | `snix-castore` DirectoryService backend |
| `--path-info-service-addr` | `QUENIXD_PATH_INFO_SERVICE_ADDR` | `redb+memory:` | `snix-store` PathInfoService backend |
| `--build-service-addr` | `QUENIXD_BUILD_SERVICE_ADDR` | `dummy:` | Build backend (`local:/path`, `dummy:`, `oci:/path`, `bwrap:/path`, `grpc+http://...`) |
| `--max-concurrent-jobs` | `QUENIXD_MAX_CONCURRENT_JOBS` | `4` | Max concurrent derivation builds |
| `--max-concurrent-fetches` | `QUENIXD_MAX_CONCURRENT_FETCHES` | `4` | Max concurrent source fetches |
| `--substituter` | `QUENIXD_SUBSTITUTERS` | *(none)* | HTTP binary cache URL(s), repeatable or comma-separated |
| `--materialize-dir` | `QUENIXD_MATERIALIZE_DIR` | *(none)* | Local directory to materialize realized store paths |
| `--nar-bridge-listen` | `QUENIXD_NAR_BRIDGE_LISTEN` | *(none)* | Optional HTTP listen address serving `nar-bridge` |
| `--nar-bridge-priority` | `QUENIXD_NAR_BRIDGE_PRIORITY` | `40` | Priority advertised in `/nix-cache-info` |
| `--castore-http-listen` | `QUENIXD_CASTORE_HTTP_LISTEN` | *(none)* | Optional HTTP listen address serving `snix-castore-http` |

## What It Handles

- **Sandboxed session I/O**: Enforces per-session `allowed_roots` and `source_policies` on every file read, directory listing, stat, hash, and import.
- **Virtual castore subpaths**: `import_path` checks `resolve_store_node` before falling back to host filesystem ingestion, so fetched `/nix/store/<hash>-source/...` subpaths resolve cleanly from castore.
- **Source fetching**: `fetchurl`, `fetchTarball`, `fetchGit`, `fetchMercurial`, `fetchNAR`, and `fetchExecutable`.
- **On-disk adoption & substitution**: Checks existing `/nix/store` paths and configured binary caches before triggering local builds.
- **Unix socket permissions**: Sets `0o666` on the bound Unix socket so unprivileged evaluators (`quenix-eval`, `velto`) can connect.

## Building

```console
$ cargo build --release -p quenixd
```

## License

MIT.
