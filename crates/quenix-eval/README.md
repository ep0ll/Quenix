<h1 align="center">quenix-eval</h1>

<p align="center"><b>Sandboxed Nix expression evaluator &amp; package CLI over gRPC.</b></p>

`quenix-eval` is the primary Nix CLI client for `quenixd`. It evaluates Nix expressions, files, and flakes inside a sandboxed evaluator session while delegating store reads, fetching, substitution, and builds to `quenixd` over TCP or a Unix domain socket.

## Quickstart

```console
$ export QUENIX_DAEMON_ADDR=unix:///tmp/quenixd.sock
$ quenix-eval eval -e '1 + 2'
3
$ quenix-eval --strict-sandbox --allowed-root "$NIXPKGS" \
    eval -e "(import $NIXPKGS { system = \"aarch64-darwin\"; config = {}; overlays = []; }).hello.drvPath"
```

## Subcommands

| Command | Purpose |
| --- | --- |
| `eval` | Evaluate a Nix expression or file (`-e`, `-f`, `--json`) |
| `build` | Evaluate and realize store paths, derivations, or flake installables (`-p`, `--nixpkgs`, `--store-path`, `--out-link`, `--keep-going`, `--json`) |
| `shell` | Realize packages or a flake `devShell` and spawn `$SHELL` with `bin/` on `PATH` (`-p`, `--nixpkgs`, `-c`, `--keep-going`) |
| `run` | Realize a package or flake app and execute its binary (`-p`, `--nixpkgs`, `-- [args...]`) |
| `install` | Realize packages or a flake output and install into a versioned profile (`-p`, `--nixpkgs`, `--profile`, `--keep-going`) |
| `flake` | `metadata`, `show`, `eval`, `lock`, and `check` |
| `profile` | `list`, `remove`, `rollback`, and `history` |
| `store` | `ping`, `info`, `path-info`, `path-from-hash`, `ls`, `cat`, `stat`, `add`, `nar`, `missing`, `disk-usage`, `gc`, and `add-root` |
| `castore` | `ls`, `cat`, `stat`, and `hash` (`sha256`, `sha512`, `sha1`, `md5`, `blake3`) |
| `derivation` | `show` — evaluate a `.drvPath` and display its output map |

## Global Flags

| Flag | Env Var | Purpose |
| --- | --- | --- |
| `--daemon-addr` | `QUENIX_DAEMON_ADDR` | Daemon endpoint (`http://...`, `unix:///path.sock`, or `/path.sock`) |
| `--pure` | — | Block env lookups, pin time, enforce policies |
| `--allowed-root` | — | Allowed host path prefix (repeatable) |
| `--strict-sandbox` | — | Enable strict OS sandbox posture hook |
| `--show-warnings` | — | Print formatted evaluation warnings with source spans |
| `--no-progress` | `QUENIX_NO_PROGRESS` | Disable interactive progress spinners and timers |

## Building

```console
$ cargo build --release -p quenix-eval
```

## License

MIT.
