<h1 align="center">quenix-flake</h1>

<p align="center"><b>Strictly sandboxed Nix Flakes parsing, locking, and evaluation.</b></p>

`quenix-flake` implements Nix Flake reference parsing, installables, `flake.lock` resolution, output selection, and Nix fetch expression generation on top of `quenix-eval-client` and `nix-compat` (`flakeref`).

## Compile-Time Guarantees

- Depends only on `nix-compat` (`flakeref`), `quenix-eval-client`, `serde`, `serde_json`, `thiserror`, and `url`.
- Performs zero direct host filesystem or network I/O; local reads go through `GrpcEvalIO` and remote fetches go through `quenixd` via gRPC.

## Supported References

- Indirect registry names (`nixpkgs`, `nixpkgs/nixos-unstable`, `home-manager`, `flake-utils`)
- Forges (`github:owner/repo/ref`, `gitlab:owner/repo/ref`, `sourcehut:~owner/repo/ref`)
- VCS & archive schemes (`git+https://...`, `git+ssh://...`, `hg+https://...`, `tarball+https://...`, `https://...`)
- Local paths (`path:...`, `./...`, `../...`, `/...`) with optional `?dir=<subdir>`
- Installables (`ref#attr.path`, including quoted attribute segments)

## Public API

- **`ref_parser`**: `Installable`, `ParsedFlakeRef`, `ParsedFlakeKind`, `looks_like_installable`, `parse_attr_path`, and `nix_quote` (shared across Quenix and Tyvix so Nix string quoting lives in one place).
- **`lock`**: `LockFile`, `LockNode`, `InputRef`, `LockedSpec`, `OriginalSpec`, and `locked_spec_to_nix_expr` (handles direct and `follows` inputs).
- **`schema`**: `OutputKind`, `attr_has_expr`, `attr_path_expr`, and `build_output_selector_expr`.
- **`eval`**: `FlakeSource`, `read_local_flake`, `resolve_local_path`, `local_metadata_json`, and `build_flake_eval_expr`.

## Testing

```console
$ cargo test -p quenix-flake
```

Verified tests:
- `schema::tests::builds_safe_attr_checks`
- `ref_parser::tests::parse_quoted_attr_path`
- `ref_parser::tests::parse_installable_variants`
- `lock::tests::resolves_direct_and_follows_inputs`

## License

MIT.
