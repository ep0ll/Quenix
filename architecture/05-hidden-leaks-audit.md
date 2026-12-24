# Forensic Audit: Hidden Non-Sandbox Leaks in `snix-eval` & `snix-glue`

A full source scan of `/Users/sai/vscode/snix/snix/eval/src` and `/Users/sai/vscode/snix/snix/glue/src` revealed **9 non-sandboxed host OS calls** outside `StdIO` and `SnixStoreIO` that would bypass isolation, leak host state, or **panic** inside a Landlock / seccomp / `sandbox-exec` / Wasm evaluator.

| # | Exact File & Line | Hidden Call | Trigger / Builtin | Impact in Sandbox | Fix |
| --- | --- | --- | --- | --- | --- |
| 1 | `snix/eval/src/builtins/impure.rs:90` | `SystemTime::now().duration_since(UNIX_EPOCH)` | `builtins.currentTime` | Leaks host clock | Route via `EvalIO::current_time()` (cached from `CreateSessionResponse`) |
| 2 | `snix/eval/src/vm/generators.rs:544` | `std::fs::canonicalize(file.name())` | `builtins.unsafeGetAttrPos` (`VMRequest::GetSpanPos`) | Direct host symlink `stat` | Route via `EvalIO::canonicalize(&path)` |
| 3 | `snix/eval/src/vm/mod.rs:259, 268` | `std::fs::canonicalize(path)` | `ImportCache::get` / `insert` on every `import` | Silent host FS syscalls on every imported file | Pass `&dyn EvalIO` into `ImportCache` (or canonicalize once via `EvalBridge.CanonicalizePath`) |
| 4 | `snix/eval/src/compiler/mod.rs:198` | `std::env::current_dir()` | `Compiler::new` for relative locations | Fails/errors in cwd-less sandbox | Pass `root_dir` / `EvalIO::current_dir()` from `CreateSessionResponse` |
| 5 | `snix/eval/src/compiler/mod.rs:215` | `root_dir.is_file()` | `Compiler::new` | Hidden host `stat` syscall | Caller supplies directory path or queries `EvalIO::file_type` |
| 6 | `snix/eval/src/compiler/mod.rs:1478` | `std::fs::canonicalize(self.file.name()).unwrap()` | `__curPos` compile-time constant | **Immediate PANIC in sandbox** | Pass canonical path from caller / `EvalIO::canonicalize` into `compile()` |
| 7 | `snix/eval/src/nix_search_path.rs:51` | `std::env::current_dir()` | `<...>` (`NIX_PATH` relative entries) | Breaks relative `<nixpkgs>` lookup | Use `io.as_ref().current_dir()` |
| 8 | `snix/eval/src/lib.rs:329` | `std::env::var("NIX_PATH")` | `EvaluationBuilder::enable_impure` | Direct host env read bypassing `EvalIO` | Read from `CreateSessionResponse.nix_path` or `io_handle.get_env("NIX_PATH")` |
| 9 | `snix/glue/src/builtins/import.rs:215` | `std::fs::metadata(&path)` | `builtins.path` / `builtins.filterSource` | Bypasses `EvalIO::file_type` completely | Route entirely through `GlueBackend` → `EvalBridge.ImportPath` / `IngestFilteredPath` |

## Additional Subtle VM Opcode Dependency

- **`Op::ResolveHomePath`** (`snix/eval/src/vm/mod.rs`, triggered by `~/foo` literals) calls `io_handle.as_ref().get_env("HOME")`. Rather than causing an extra RPC round-trip or failing unexpectedly, `CreateSessionResponse` returns an optional `home_dir` (empty in pure mode unless policy allows it).

## Required Additive `EvalIO` Seam Additions

To seal all 9 leaks without breaking existing `EvalIO` implementors:

```rust
pub trait EvalIO {
    // ... existing 7 methods ...

    /// Pinned or daemon-provided Unix timestamp (seconds).
    fn current_time(&self) -> Option<i64> { None }

    /// Canonicalize a path via the daemon (replaces std::fs::canonicalize).
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        Ok(path.to_path_buf())
    }

    /// Logical working directory for relative path and NIX_PATH resolution.
    fn current_dir(&self) -> io::Result<PathBuf> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "current_dir unavailable"))
    }
}
```
