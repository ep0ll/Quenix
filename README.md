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

For evaluation only:

```sh
quenixd --listen-unix /tmp/quenixd.sock
```

For substituting and running packages on macOS/Linux (materializing runtime closures directly into `/nix/store` so dynamic libraries resolve):

```sh
sudo RUST_LOG=warn quenixd \
  --listen 127.0.0.1:8001 \
  --substituter cache.nixos.org \
  --materialize-dir /nix/store
```

*(Include the `https://` scheme on `--substituter` and `http://` on `--daemon-addr` when connecting over TCP. `quenixd` silences `nix_compat::derivation::builder` shadow warnings by default; opt back in via `RUST_LOG=nix_compat::derivation::builder=warn`.)*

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

### 4. Install multiple packages into a profile

```sh
NIXPKGS=/path/to/nixpkgs
quenix-eval \
  --daemon-addr 127.0.0.1:8001 \
  install \
  --nixpkgs "$NIXPKGS" \
  -p hello -p jq -p fd
```

### 5. Launch a shell or run a package

```sh
quenix-eval \
  --daemon-addr 127.0.0.1:8001 \
  shell \
  --nixpkgs "$NIXPKGS" \
  -p hello -p jq -c "hello && jq --version"
```

### 6. Evaluate a file and show warnings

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
| `--substituter` | `QUENIXD_SUBSTITUTERS` | *(none)* | HTTP binary cache URL(s), repeatable or comma-separated |
| `--materialize-dir` | `QUENIXD_MATERIALIZE_DIR` | *(none)* | Directory to materialize realized closures into (use `/nix/store` for runnable binaries) |

### `quenix-eval`

Global flags (apply to legacy flat invocation and subcommands):

| Flag | Environment Variable | Description |
| --- | --- | --- |
| `--daemon-addr` | `QUENIX_DAEMON_ADDR` | Daemon gRPC address (e.g. `unix:///tmp/quenixd.sock` or TCP `127.0.0.1:8001`); optional for `profile` |
| `--pure` | — | Enable pure evaluation mode |
| `--allowed-root` | — | Allowed filesystem root path (repeatable) |
| `--strict-sandbox` | — | Enforce strict filesystem sandboxing (for `eval` and `build` without `--out-link`) |
| `--show-warnings` | — | Print formatted evaluation warnings |

Legacy flat flags also support `-e/--expr`, `-f/--file`, `--realize`, `--install`, `--shell`, `--run <CMD>`, `--profile`, `--out-link`, `--keep-going`, and `--json`.

Subcommands:

| Command | Purpose |
| --- | --- |
| `eval` | Evaluate a Nix expression or file (`-e`, `-f`, `--json`) |
| `build` | Evaluate and realize store paths or derivations (`-p`, `--nixpkgs`, `--store-path`, `--out-link`, `--keep-going`, `--json`) |
| `shell` | Realize packages and spawn `$SHELL` with their `bin/` on `PATH` (`-p`, `--nixpkgs`, `-c`, `--keep-going`) |
| `run` | Realize a package and execute its binary (`-p`, `--nixpkgs`, `-- [args...]`) |
| `install` | Realize packages and install into a versioned profile (`-p`, `--nixpkgs`, `--profile`, `--keep-going`) |
| `profile list \| remove \| rollback \| history` | Manage local profile generations and manifests |
| `store info \| path-info \| missing \| disk-usage \| gc \| add-root` | Inspect and manage the `quenixd` store |
| `derivation show` | Evaluate a `.drvPath` and display its output map |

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
│   ├── quenix-proto/           # Shared protobuf types & capability constants (README)
│   ├── quenix-eval-client/     # Sandboxed gRPC eval client & custom builtins (README)
│   ├── quenix-flake/           # Sandboxed Nix Flakes parser, lock & eval (README)
│   ├── quenix-eval/            # Nix CLI evaluator binary (README)
│   ├── quenixd/                # Privileged gRPC daemon binary (README)
│   ├── tyvix/                  # Strictly typed TS/JS frontend on V8 (README)
│   └── velto-cli/              # Velto CLI binary for Tyvix scripts (README)
├── proto/
│   └── quenix/eval/v1/         # eval_bridge.proto definition
├── deps/
│   └── snix/                   # Upstream Snix submodule
├── scripts/
│   ├── install.sh              # Source / release installer
│   └── uninstall.sh            # Uninstaller
└── packaging/
    ├── homebrew/quenix.rb      # Homebrew formula
    ├── launchd/                # macOS launchd plist
    └── systemd/                # Linux systemd unit
```

### Crate Guides

- [`quenix-proto`](crates/quenix-proto/README.md) — generated protobuf/gRPC wire types and capabilities
- [`quenix-eval-client`](crates/quenix-eval-client/README.md) — sandboxed `snix-eval` gRPC client library
- [`quenix-flake`](crates/quenix-flake/README.md) — sandboxed Nix Flakes parsing, locking, and evaluation
- [`quenix-eval`](crates/quenix-eval/README.md) — Nix CLI (`eval`, `build`, `shell`, `run`, `install`, `flake`, `profile`, `store`, `castore`, `derivation`)
- [`quenixd`](crates/quenixd/README.md) — privileged store, fetch, substitution, and build daemon
- [`tyvix`](crates/tyvix/README.md) — strictly typed TypeScript/JavaScript Nix frontend backed by V8
- [`velto-cli`](crates/velto-cli/README.md) — `velto` CLI for running Tyvix scripts and inline expressions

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
