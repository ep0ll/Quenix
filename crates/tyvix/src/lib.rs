//! **Tyvix** — TypeScript/JavaScript frontend for Quenix backed by V8 (`rusty_v8`),
//! `quenix-eval-client`, and `quenix-flake`.
//!
//! Run Tyvix scripts and inline expressions with the **Velto** CLI (`velto`).
//! All Nix evaluation runs through the sandboxed `GrpcEvalIO` boundary talking to
//! `quenixd` over gRPC or a Unix domain socket.
//!
//! Eager Nix-to-Tyvix (JS/TS) type mapping:
//! - `null` -> `null`, `bool` -> `boolean`, `int` / `float` -> `number`, `string` / `path` -> `string`
//! - `list` -> native JS `Array`
//! - `attrset` -> native JS `Map` (preserves key order, safe keys)
//! - `function` / `builtin` -> callable auto-curried JS `Function`
//!
//! Lazy `Proxy` handles (`lazyNix`, `nixpkgs(ref)` without `attr`, `tyvix.lazy`) let you
//! traverse massive attrsets like `nixpkgs` with natural dot-access (`pkgs.hello.name.value()`)
//! without eagerly evaluating unrelated attributes.

mod bridge;
mod globals;
pub mod ts;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Arc, Once};

use quenix_eval_client::GrpcEvalIO;
pub use ts::{is_ts_extension, strip_typescript};

/// Strict ambient TypeScript definitions for the Tyvix runtime (`tyvix.d.ts`).
pub const TYVIX_DTS: &str = include_str!("../tyvix.d.ts");

/// Strict `tsconfig.json` preset for Tyvix projects.
pub const TYVIX_TSCONFIG: &str = include_str!("../tsconfig.json");

pub(crate) const MAX_CONVERT_DEPTH: usize = 24;
const STATE_SLOT: u32 = 0;

/// Optional callback invoked with human-readable status lines during slow operations
/// (fetching remote sources, evaluating flakes, forcing lazy Nix thunks).
pub type ProgressCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Options for [`eval_js_with_options`].
#[derive(Default)]
pub struct EvalOptions {
    pub base_dir: Option<PathBuf>,
    pub json_output: bool,
    pub typescript: bool,
    pub on_progress: Option<ProgressCallback>,
}

/// Host Nix system triple (e.g. `aarch64-darwin`, `x86_64-linux`).
pub fn default_system() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-darwin"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-linux"
    } else {
        "x86_64-linux"
    }
}

static V8_INIT: Once = Once::new();

fn ensure_v8_initialized() {
    V8_INIT.call_once(|| {
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

#[derive(Clone, Debug)]
pub(crate) enum Selector {
    Attr(String),
    Index(usize),
}

#[derive(Clone, Debug)]
pub(crate) struct FnHandle {
    pub(crate) root_expr: String,
    pub(crate) selectors: Vec<Selector>,
}

pub(crate) struct RuntimeState {
    pub(crate) eval_io: GrpcEvalIO,
    pub(crate) base_dir: Option<PathBuf>,
    pub(crate) fn_handles: Vec<FnHandle>,
    pub(crate) on_progress: Option<ProgressCallback>,
}

impl RuntimeState {
    pub(crate) fn register_fn(&mut self, root_expr: String, selectors: Vec<Selector>) -> u32 {
        let id = self.fn_handles.len() as u32;
        self.fn_handles.push(FnHandle {
            root_expr,
            selectors,
        });
        id
    }

    pub(crate) fn get_fn(&self, id: u32) -> Option<FnHandle> {
        self.fn_handles.get(id as usize).cloned()
    }

    pub(crate) fn progress(&self, msg: &str) {
        if let Some(ref cb) = self.on_progress {
            cb(msg);
        }
    }
}

pub(crate) fn state_from_scope<'a>(scope: &v8::PinScope<'_, '_>) -> &'a mut RuntimeState {
    let ptr = scope.get_data(STATE_SLOT) as *mut RuntimeState;
    debug_assert!(!ptr.is_null());
    unsafe { &mut *ptr }
}

/// Evaluate a JavaScript script inside a fresh V8 isolate wired to `eval_io` (`quenixd`).
pub fn eval_js(
    eval_io: GrpcEvalIO,
    code: &str,
    base_dir: Option<PathBuf>,
) -> Result<String, String> {
    eval_js_with_options(
        eval_io,
        code,
        EvalOptions {
            base_dir,
            ..Default::default()
        },
    )
}

/// Evaluate a TypeScript script/expression by stripping TS types before running in V8.
pub fn eval_ts(
    eval_io: GrpcEvalIO,
    code: &str,
    base_dir: Option<PathBuf>,
) -> Result<String, String> {
    eval_js_with_options(
        eval_io,
        code,
        EvalOptions {
            base_dir,
            typescript: true,
            ..Default::default()
        },
    )
}

/// Evaluate JavaScript or TypeScript with live progress reporting and optional JSON serialization.
pub fn eval_js_with_options(
    eval_io: GrpcEvalIO,
    code: &str,
    opts: EvalOptions,
) -> Result<String, String> {
    ensure_v8_initialized();
    let executable = if opts.typescript {
        strip_typescript(code)
    } else {
        code.to_string()
    };

    let state = Box::new(RuntimeState {
        eval_io,
        base_dir: opts.base_dir,
        fn_handles: Vec::new(),
        on_progress: opts.on_progress,
    });
    let state_ptr = Box::into_raw(state);

    let result = {
        let isolate = &mut v8::Isolate::new(v8::CreateParams::default());
        isolate.set_data(STATE_SLOT, state_ptr as *mut c_void);

        v8::scope!(let handle_scope, isolate);
        let context = v8::Context::new(handle_scope, Default::default());
        let scope = &mut v8::ContextScope::new(handle_scope, context);

        globals::install_globals(scope, context)?;

        let source = v8::String::new(scope, &executable)
            .ok_or_else(|| "failed to allocate JS source string".to_string())?;
        let script = v8::Script::compile(scope, source, None)
            .ok_or_else(|| "JavaScript compilation failed".to_string())?;
        let value = script
            .run(scope)
            .ok_or_else(|| "JavaScript execution threw an exception".to_string())?;

        if value.is_undefined() {
            Ok(String::new())
        } else if opts.json_output {
            let expr = v8::String::new(
                scope,
                "JSON.stringify(mapToObject(globalThis.__quenixLast))",
            )
            .ok_or_else(|| "failed to build JSON serializer".to_string())?;
            let global = context.global(scope);
            let key = v8::String::new(scope, "__quenixLast").unwrap();
            global.set(scope, key.into(), value);
            let json_script = v8::Script::compile(scope, expr, None)
                .ok_or_else(|| "failed to compile JSON serializer".to_string())?;
            match json_script.run(scope) {
                Some(s) if s.is_string() => Ok(s.to_rust_string_lossy(scope)),
                _ => Ok(bridge::format_js_value(scope, value, 0)),
            }
        } else {
            Ok(bridge::format_js_value(scope, value, 0))
        }
    };

    // Safe: the isolate has been dropped, so no V8 callbacks can reference `state_ptr`.
    unsafe {
        drop(Box::from_raw(state_ptr));
    }

    result
}
