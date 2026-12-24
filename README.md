# Quenix

A Nix daemon (`quenixd`) decoupled from the Nix expression evaluator (`quenix-eval`), built in Rust on top of Snix.

Quenix separates expression evaluation from store, fetching, and build operations over a gRPC bridge (`proto/quenix/eval/v1/eval_bridge.proto`). The evaluator runs cleanly as a sandboxed client while `quenixd` handles store interactions, source fetching, and build orchestration.

## Architecture

```text
+-----------------+       gRPC (TCP or Unix Socket)       +------------------+
|   quenix-eval   | <-----------------------------------> |     quenixd      |
|  (Snix-based    |     eval_bridge.proto (capabilities,  |  (store, fetch,  |
|   Nix evaluator)|     IO, fetch, derivation, build)     |   build daemon)  |
+-----------------+                                       +------------------+
        |                                                          |
   Local Nix                                                 /nix/store
   expression                                                & Snix stores
   evaluation                                                (blob/chunk/dir/
   & sandboxing                                               path-info/build)
```

- **`quenix-eval`**: Lightweight CLI evaluator built on `quenix-eval-client` and Snix. Supports strict sandboxing (`--strict-sandbox`, `--allowed-root`), pure evaluation (`--pure`), and optional warning output (`--show-warnings`).
- **`quenixd`**: Standalone gRPC daemon managing blob, chunk, directory, path-info, and build services, plus source fetching (`fetchurl`, `fetchTarball`, `fetchGit`, `fetchMercurial`, `fetchTree`).
- **`quenix-proto`**: Shared protobuf definitions and capability constants (`quenix.eval.v1`).
- **`quenix-eval-client`**: Reusable Rust library wiring Snix's evaluator to `quenixd` over gRPC, including builtin registration and `derivation.nix` pre-evaluation.

## Highlights

- **40/40 exact `drvPath` parity with C++ Nix** across a broad `nixpkgs` sweep on `aarch64-darwin`:
  `bash`, `bat`, `cargo`, `clang`, `cmake`, `coreutils`, `curl`, `fd`, `gcc`, `gettext`, `git`, `gnumake`, `go`, `hello`, `jq`, `libiconv`, `libxml2`, `llvm`, `ncurses`, `neovim`, `ninja`, `nodejs`, `openssh`, `openssl`, `pcre2`, `perl`, `pkg-config`, `postgresql`, `python3`, `redis`, `ripgrep`, `ruby`, `rustc`, `sqlite`, `tmux`, `vim`, `wget`, `xz`, `zlib`, `zsh`.
- **Decoupled daemon/client protocol**: Communicate over Unix domain sockets (`unix:///tmp/quenixd.sock`) or TCP (`127.0.0.1:8001`).
- **Broad builtin coverage**: All 104 Nix 2.3 builtins plus common post-2.3 builtins implemented across client and daemon.
- **No warning spam**: `addErrorContext` is overridden as a lazy no-op; pass `--show-warnings` when you want formatted evaluation warnings.

## Requirements

- Rust toolchain `1.95.0` or newer (edition `2024`)
- Git (with submodule support for `deps/snix`)
- macOS or Linux
- Optional: Nix store (`/nix/store`) for derivation compatibility and local `nixpkgs` checkout

## Installation

### Install script

From your Quenix checkout, run the included installer (supports `--prefix`, `--version`, and `--from-source`):

```sh
./scripts/install.sh --from-source
```

By default, binaries (`quenixd` and `quenix-eval`) are installed to `/usr/local/bin` (override with `--prefix`):

```sh
./scripts/install.sh --prefix "$HOME/.local" --from-source
```

To uninstall:

```sh
./scripts/uninstall.sh
# or with a custom prefix:
./scripts/uninstall.sh --prefix "$HOME/.local"
```

### Homebrew (macOS / Linux)

Install from the local formula using `--HEAD`:

```sh
brew install --HEAD ./packaging/homebrew/quenix.rb
```

To run `quenixd` as a background service via Homebrew:

```sh
brew services start quenix
```

### Build from source

With the `deps/snix` submodule initialized:

```sh
git submodule update --init --recursive
cargo build --release --bin quenixd --bin quenix-eval
```

The compiled binaries will be at:

- `target/release/quenixd`
- `target/release/quenix-eval`

### Service files (`launchd` / `systemd`)

#### macOS (`launchd`)

```sh
cp packaging/launchd/dev.quenix.quenixd.plist ~/Library/LaunchAgents/
launchctl load ~/Library/LaunchAgents/dev.quenix.quenixd.plist
```

#### Linux (`systemd`)

```sh
sudo cp packaging/systemd/quenixd.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now quenixd
```

Both service definitions listen on `unix:///tmp/quenixd.sock` and run `/usr/local/bin/quenixd`.

## Quickstart

### 1. Start the daemon

```sh
quenixd --listen-unix /tmp/quenixd.sock
```

Or listen over TCP (default `127.0.0.1:8001`):

```sh
quenixd --listen 127.0.0.1:8001
```

### 2. Evaluate an expression

```sh
quenix-eval \
  --daemon-addr unix:///tmp/quenixd.sock \
  --expr '1 + 2'
```

### 3. Evaluate `nixpkgs` with strict sandboxing

```sh
NIXPKGS=/path/to/nixpkgs
quenix-eval \
  --daemon-addr unix:///tmp/quenixd.sock \
  --strict-sandbox \
  --allowed-root "$NIXPKGS" \
  --expr "(import $NIXPKGS { system = \"aarch64-darwin\"; config = {}; overlays = []; }).hello.drvPath"
```

### 4. Evaluate a file and show warnings

```sh
quenix-eval \
  --daemon-addr unix:///tmp/quenixd.sock \
  --file ./default.nix \
  --show-warnings
```

## CLI Reference

### `quenixd`

| Flag | Environment Variable | Default | Description |
| --- | --- | --- | --- |
| `--listen` | `QUENIXD_LISTEN` | `127.0.0.1:8001` | TCP address to listen on |
| `--listen-unix` | `QUENIXD_LISTEN_UNIX` | *(none)* | Unix socket path to listen on |
| `--store-dir` | `QUENIXD_STORE_DIR` | `/nix/store` | Store directory path |
| `--blob-store-addr` | `QUENIXD_BLOB_STORE_ADDR` | `memory:` | Blob store backend address |
| `--chunk-store-addr` | `QUENIXD_CHUNK_STORE_ADDR` | `memory:` | Chunk store backend address |
| `--directory-service-addr` | `QUENIXD_DIRECTORY_SERVICE_ADDR` | `redb+memory:` | Directory service backend address |
| `--path-info-service-addr` | `QUENIXD_PATH_INFO_SERVICE_ADDR` | `redb+memory:` | Path info service backend address |
| `--build-service-addr` | `QUENIXD_BUILD_SERVICE_ADDR` | `dummy:` | Build service backend address |
| `--max-concurrent-jobs` | `QUENIXD_MAX_CONCURRENT_JOBS` | `4` | Maximum concurrent build jobs |
| `--max-concurrent-fetches` | `QUENIXD_MAX_CONCURRENT_FETCHES` | `4` | Maximum concurrent source fetches |

### `quenix-eval`

| Flag | Environment Variable | Description |
| --- | --- | --- |
| `--daemon-addr` | `QUENIX_DAEMON_ADDR` | Daemon gRPC address (e.g. `unix:///tmp/quenixd.sock` or TCP `127.0.0.1:8001`) |
| `-e, --expr` | — | Nix expression to evaluate (conflicts with `--file`) |
| `-f, --file` | — | Path to a `.nix` file to evaluate (conflicts with `--expr`) |
| `--pure` | — | Enable pure evaluation mode |
| `--allowed-root` | — | Allowed filesystem root path (repeatable) |
| `--strict-sandbox` | — | Enforce strict filesystem sandboxing |
| `--show-warnings` | — | Print formatted evaluation warnings |

## Builtin Coverage

Quenix implements all **104 Nix 2.3 builtins** plus common post-2.3 builtins:

- **Client-side evaluator builtins**: Standard Snix builtins, plus `addErrorContext` (lazy no-op), `scopedImport`, `nixPath`, `traceVerbose`, `break`, `warn`, `ceil`, `floor`, `groupBy`, `zipAttrsWith`, `splitVersion`, `readFileType`, `parseFlakeRef`, `flakeRefToString`, `convertHash` (`base16`, `nix32`/`base32`, `base64`, `sri`), and `addDrvOutputDependencies`.
- **Daemon-backed builtins**: `findFile` (via `path_exists`), `fetchMercurial` (via `fetch.mercurial` capability), and `fetchTree` (dispatching `path`, `git`, `hg`, `tarball`, and `file`), alongside standard Snix/daemon fetch and store operations.
- **Not yet implemented** (require separate subsystems or experimental features): `getFlake`, `fetchClosure`, `outputOf`, `wasm`.

## Repository Layout

```text
Quenix/
├── Cargo.toml                  # Workspace manifest
├── crates/
│   ├── quenix-proto/           # Shared protobuf types & capability constants
│   ├── quenix-eval-client/     # gRPC eval client & custom builtins
│   ├── quenix-eval/            # CLI evaluator binary
│   └── quenixd/                # gRPC daemon binary
├── proto/
│   └── quenix/eval/v1/         # eval_bridge.proto definition
├── deps/
│   └── snix/                   # Upstream Snix submodule (unmodified)
├── scripts/
│   ├── install.sh              # Source / release installer
│   └── uninstall.sh            # Uninstaller
└── packaging/
    ├── homebrew/quenix.rb      # Homebrew formula
    ├── launchd/                # macOS launchd plist
    └── systemd/                # Linux systemd unit
```

## Development & Testing

Run the full workspace test suite and build both binaries:

```sh
cargo test --workspace
cargo build --bin quenixd --bin quenix-eval
```

Verify evaluation output against C++ Nix:

```sh
NIXPKGS=/path/to/nixpkgs
./target/debug/quenix-eval \
  --daemon-addr unix:///tmp/quenixd.sock \
  --strict-sandbox \
  --allowed-root "$NIXPKGS" \
  --expr "(import $NIXPKGS { system = \"aarch64-darwin\"; config = {}; overlays = []; }).hello.drvPath"
```

## License

Licensed under the MIT License.
