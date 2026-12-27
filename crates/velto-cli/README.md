<h1 align="center">velto</h1>

<p align="center"><b>CLI runner for Tyvix (TypeScript / JavaScript) backed by <code>quenixd</code>.</b></p>

`velto` (`velto-cli`) runs `.ts`, `.mts`, `.js`, and `.mjs` files or inline `-e` expressions inside `tyvix`'s V8 runtime while talking to `quenixd` strictly over gRPC or a Unix domain socket.

## Quickstart

Start `quenixd` and point `velto` at it:

```console
$ quenixd --listen-unix /tmp/quenixd.sock &
$ export QUENIX_DAEMON_ADDR=unix:///tmp/quenixd.sock

$ velto -e 'const pkgs = tyvix.pkgs("github:NixOS/nixpkgs/nixos-24.11"); pkgs.hello.name.value()'
hello-2.12.1
✓ finished in 13.58s

$ velto --ts -e 'function double(xs: ReadonlyArray<number>): Array<number> { return xs.map((x: number): number => x * 2); } double([10, 20])'
[20, 40]
✓ finished in 0.00s

$ velto --json -e 'const pkgs = nixpkgs("github:NixOS/nixpkgs/nixos-24.11"); pkgs.hello.meta'
{"available":true,"broken":false,...,"mainProgram":"hello","name":"hello-2.12.1",...}

$ velto -e 'tyvix.system'
aarch64-darwin
✓ finished in 0.00s
```

## Flags

| Flag | Environment Variable | Purpose |
| --- | --- | --- |
| `--daemon-addr` | `QUENIX_DAEMON_ADDR` | Daemon gRPC endpoint (`http://...`, `unix:///path.sock`, or `/path.sock`) |
| `-e`, `--expr` | — | Inline Tyvix (TypeScript / JavaScript) expression or script |
| `<FILE>` | — | Path to a `.ts`, `.tsx`, `.mts`, `.cts`, `.js`, or `.mjs` file |
| `--ts` | — | Strip TypeScript type annotations for inline `-e` expressions (automatic for `.ts`/`.tsx`/`.mts`/`.cts` files) |
| `--emit-types` | — | Print strict `tyvix.d.ts` definitions to stdout and exit |
| `--init-ts` | — | Write strict `tyvix.d.ts` and `tsconfig.json` into the current directory and exit |
| `--pure` | — | Enable pure Nix evaluation mode in the daemon session |
| `--allowed-root` | — | Allowed host path prefix for the Nix daemon session (repeatable) |
| `--json` | — | Emit JSON output on stdout (uses single-pass `builtins.toJSON` for lazy handles; disables spinner and timing footer) |
| `-q`, `--quiet` | — | Suppress progress spinner and timing summary on stderr |
| `-v`, `--verbose` | — | Print evaluation phase transitions to stderr |

## TypeScript Project Setup

Generate strict ambient types and a matching `tsconfig.json` in one step:

```console
$ velto --init-ts
✓ wrote tyvix.d.ts and strict tsconfig.json
```

Or inspect the embedded definitions directly:

```console
$ velto --emit-types | head -n 20
```

## Building

```console
$ cargo build --release -p velto-cli
```

Binary output: `target/release/velto`.

## License

MIT.
