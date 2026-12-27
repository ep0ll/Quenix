<h1 align="center">tyvix</h1>

<p align="center"><b>Strictly typed TypeScript &amp; JavaScript frontend for Quenix, powered by V8.</b></p>

`tyvix` embeds V8 (`rusty_v8`) on top of `quenix-eval-client` and `quenix-flake` so you can evaluate Nix expressions, flakes, and full `nixpkgs` trees directly from TypeScript or JavaScript with zero direct host filesystem or network access.

```ts
const pkgs: LazyNix<Nixpkgs> = tyvix.pkgs("github:NixOS/nixpkgs/nixos-24.11");
const name: string = pkgs.hello.name.value() as string;
name
```

```console
$ velto --ts -e 'const pkgs: LazyNix<Nixpkgs> = tyvix.pkgs("github:NixOS/nixpkgs/nixos-24.11"); const name: string = pkgs.hello.name.value() as string; name'
hello-2.12.1
✓ finished in 11.03s
```

## Why

Inspired by [jinx](https://github.com/fzakaria/jinx), [rusix](https://github.com/rndhouse/rusix), and [purenix](https://github.com/purenix-org/purenix), `tyvix` keeps exact lazy Nix evaluation underneath (`quenixd` + `snix-eval`) while presenting an ergonomic, strictly typed JS/TS surface:

- **`fzakaria/jinx` pattern**: Two-layer model—exact lazy Nix semantics underneath with natural dot-access and lazy derivation composition (`pkgs.stdenv.mkDerivation({ pname, version, src: pkgs.fetchurl(...), meta: { license: pkgs.lib.licenses.gpl3Plus } })`).
- **`rndhouse/rusix` pattern**: Keeps function application and composition lazy while attaching caller expression provenance (`while evaluating lazy Nix expression: ...`) on errors.
- **`purenix-org/purenix` pattern**: Clean FFI boundary mapping host primitives, lists, and records directly to Nix types with explicit forcing controls (`value()`, `force()`, `toJSON()`, `typeOf()`, `has()`, `keys()`).

## Type Mapping

### Eager (`evalNix`, `importNix`, `importFlake`, `fetchSource`)

| Nix | Tyvix (JS / TS) |
| --- | --- |
| `null` | `null` |
| `bool` | `boolean` |
| `int` / `float` | `number` |
| `string` / `path` | `string` |
| `list` | `Array` (`ReadonlyArray<T>`) |
| `attrset` | `Map` (`ReadonlyMap<string, T>`) |
| `function` / `builtin` | callable auto-curried `Function` |
| `thunk` | forced via `quenixd` up to max nesting depth |

### Lazy (`lazyNix`, `nixpkgs(ref)` without `attr`, `tyvix.lazy`)

Lazy handles are JS `Proxy` objects backed by `Symbol.for("quenix.lazyExpr")`. Attribute reads and function calls stay lazy until explicitly forced:

- `.toExpr()` — return the underlying Nix expression without forcing.
- `.value()` / `.force()` — force and bridge via `quenixd`.
- `.toJSON()` — evaluate in a **single** `builtins.toJSON` pass (falls back to `mapToObject` if unserializable).
- `.keys()` — evaluate `builtins.attrNames`.
- `.typeOf()` — evaluate `builtins.typeOf`.
- `.has(key)` — evaluate `expr ? "key"`.
- `.override(args)` / `.overrideAttrs(args)` — return a new lazy handle.

## Globals & Namespace

`tyvix` installs a frozen `tyvix` namespace (with `quenix` kept as an alias) plus top-level helpers:

- `evalNix<T>(expr)`
- `importNix<T>(spec, args?, options?)`
- `fetchSource(ref)` / `fetchTree(ref)`
- `importFlake<T>(installable, options?)` / `getFlake<T>(installable, options?)`
- `nixpkgs(ref?, options?)`
- `lazyNix<T>(expr)` / `isLazyNix(value)`
- `toNix(value)` / `mapToObject(value)`
- `console.log` / `console.warn` / `console.error`

`__nixQuote` escapes `\\`, `"`, `\n`, `\r`, `\t`, and `${` → `\${` so interpolated strings convert safely to Nix. Remote refs reuse `quenix_flake::ParsedFlakeRef` and `quenix_flake::nix_quote` directly.

## Strict TypeScript Support

- **`tyvix.d.ts`** — Strict ambient definitions covering `NixPrimitive`, `NixSystem`, `FlakeRef`, `NixValue`, `NixList<T>`, `NixAttrSet<T>`, `NixFunction<A, R>`, `NixToJson<T>`, `NixSource`, `NixLicense`, `NixMaintainer`, `NixMeta`, `NixDerivationArgs`, `NixDerivation`, `LazyNix<T>`, `NixLib`, `NixStdenv`, `Nixpkgs`, and all globals.
- **`tsconfig.json`** — Strict preset (`strict`, `noImplicitAny`, `strictNullChecks`, `strictFunctionTypes`, `exactOptionalPropertyTypes`, `noUncheckedIndexedAccess`, `noImplicitOverride`, `noEmit`).
- **`src/ts.rs`** — Zero-dependency pure-Rust TypeScript type stripper (`strip_typescript`, `is_ts_extension`) preserving strings, template literals, comments, and line numbers for V8 stack traces.

V8 executes the stripped JavaScript at runtime; static type-checking runs in your editor (VS Code / TS Server) or via `tsc --noEmit`.

## Architecture

- `src/lib.rs` — Crate root (`eval_js`, `eval_ts`, `eval_js_with_options`, `EvalOptions`, `ProgressCallback`, `TYVIX_DTS`, `TYVIX_TSCONFIG`).
- `src/bridge.rs` — Bidirectional Nix ↔ JS bridge, batched selector generation, and thunk forcing.
- `src/globals.rs` — V8 global bindings, `lazyNix` proxy runtime, `__quenixFetchExpr`, and `tyvix` namespace.
- `src/ts.rs` — Zero-dependency TypeScript type stripper.

## Testing

```console
$ cargo test -p tyvix
```

Verified tests:
- `bridge::tests::selector_expr_batches_attrs_and_indices`
- `globals::tests::classifies_remote_and_local_refs`
- `ts::tests::preserves_strings_and_comments`
- `ts::tests::strips_function_params_generics_and_return_type`
- `ts::tests::strips_interfaces_types_and_var_annotations`

## License

MIT.
