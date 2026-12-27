//! JavaScript frontend for Quenix backed by V8 (`rusty_v8`) and `quenix-eval-client`.
//!
//! All Nix evaluation runs through the sandboxed `GrpcEvalIO` boundary talking to
//! `quenixd` over gRPC or a Unix domain socket.
//!
//! Type mapping from Nix to JavaScript:
//! - `null` -> `null`
//! - `bool` -> `boolean`
//! - `int` / `float` -> `number`
//! - `string` / `path` -> `string`
//! - `list` -> native JS `Array` (supports `.map`, `.filter`, `.length`, indexing, spread)
//! - `attrset` -> native JS `Map` (preserves key order, safe keys, `.get`/`.has`/`.keys`/`.entries`)
//! - `function` / `builtin` -> callable JS `Function` (supports multi-arg auto-currying)

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Arc, Once};

use bstr::ByteSlice;
use quenix_eval_client::{GrpcEvalIO, Value as NixValue, evaluate_nix_with_source};
use quenix_flake::{
    Installable, OutputKind, ParsedFlakeRef, build_flake_eval_expr, read_local_flake,
};

const MAX_CONVERT_DEPTH: usize = 24;
const STATE_SLOT: u32 = 0;

/// Optional callback invoked with human-readable status lines during slow operations
/// (fetching remote sources, evaluating flakes, forcing lazy Nix thunks).
pub type ProgressCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Options for [`eval_js_with_options`].
#[derive(Default)]
pub struct EvalOptions {
    pub base_dir: Option<PathBuf>,
    pub json_output: bool,
    pub on_progress: Option<ProgressCallback>,
}

fn default_system() -> &'static str {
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
enum Selector {
    Attr(String),
    Index(usize),
}

#[derive(Clone, Debug)]
struct FnHandle {
    root_expr: String,
    selectors: Vec<Selector>,
}

struct RuntimeState {
    eval_io: GrpcEvalIO,
    base_dir: Option<PathBuf>,
    fn_handles: Vec<FnHandle>,
    on_progress: Option<ProgressCallback>,
}

impl RuntimeState {
    fn register_fn(&mut self, root_expr: String, selectors: Vec<Selector>) -> u32 {
        let id = self.fn_handles.len() as u32;
        self.fn_handles.push(FnHandle {
            root_expr,
            selectors,
        });
        id
    }

    fn get_fn(&self, id: u32) -> Option<FnHandle> {
        self.fn_handles.get(id as usize).cloned()
    }

    fn progress(&self, msg: &str) {
        if let Some(ref cb) = self.on_progress {
            cb(msg);
        }
    }
}

/// Evaluate a JavaScript script inside a fresh V8 isolate wired to `eval_io` (`quenixd`).
///
/// Globals injected into the V8 context:
/// - `fetchSource(ref)` / `fetchTree(ref)`: fetches any Nix flake/source ref (`github:`, `gitlab:`, `sourcehut:`, `git+...`, `hg+...`, `tarball+...`, `file+...`, `path:...`, `nixpkgs`, etc.) via `quenixd`.
/// - `importNix(spec, [args], [opts])`: imports a local `.nix` path or remote source ref (with optional Nix function args and optional `{ attr }` selector).
/// - `importFlake(installable, [opts])` / `getFlake(installable, [opts])`: evaluates a local or remote flake (and optional `#attr` fragment) via `quenix-flake` and `quenixd`.
/// - `nixpkgs([ref], [opts])`: shorthand for `importNix(ref || "nixpkgs", opts)`.
/// - `evalNix(expr)`: evaluates an inline Nix expression via `quenixd` and bridges Nix types to JS.
/// - `console.log(...)`: prints formatted JS values to stdout.
/// - `mapToObject(map)`: recursively converts a JS `Map` into a plain JS object.
/// - `toNix(value)`: serializes a JS value (`null`, bool, number, string, Array, Map, Object) to Nix syntax.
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

/// Evaluate JavaScript with live progress reporting and optional JSON serialization.
pub fn eval_js_with_options(
    eval_io: GrpcEvalIO,
    code: &str,
    opts: EvalOptions,
) -> Result<String, String> {
    ensure_v8_initialized();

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

        install_globals(scope, context)?;

        let source = v8::String::new(scope, code)
            .ok_or_else(|| "failed to allocate JS source string".to_string())?;
        let script = v8::Script::compile(scope, source, None)
            .ok_or_else(|| "JavaScript compilation failed".to_string())?;
        let value = script
            .run(scope)
            .ok_or_else(|| "JavaScript execution threw an exception".to_string())?;

        if value.is_undefined() {
            Ok(String::new())
        } else if opts.json_output {
            let expr = v8::String::new(scope, "JSON.stringify(mapToObject(globalThis.__quenixLast))")
                .ok_or_else(|| "failed to build JSON serializer".to_string())?;
            let global = context.global(scope);
            let key = v8::String::new(scope, "__quenixLast").unwrap();
            global.set(scope, key.into(), value);
            let json_script = v8::Script::compile(scope, expr, None)
                .ok_or_else(|| "failed to compile JSON serializer".to_string())?;
            match json_script.run(scope) {
                Some(s) if s.is_string() => Ok(s.to_rust_string_lossy(scope)),
                _ => Ok(format_js_value(scope, value, 0)),
            }
        } else {
            Ok(format_js_value(scope, value, 0))
        }
    };

    // Safe: the isolate has been dropped, so no V8 callbacks can reference `state_ptr`.
    unsafe {
        drop(Box::from_raw(state_ptr));
    }

    result
}

fn install_globals<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    context: v8::Local<'s, v8::Context>,
) -> Result<(), String> {
    let global = context.global(scope);

    let import_fn = v8::Function::builder(js_import_nix)
        .length(1)
        .build(scope)
        .ok_or_else(|| "failed to create importNix".to_string())?;
    let import_key = v8::String::new(scope, "importNix").unwrap();
    global.set(scope, import_key.into(), import_fn.into());

    let fetch_fn = v8::Function::builder(js_fetch_source)
        .length(1)
        .build(scope)
        .ok_or_else(|| "failed to create fetchSource".to_string())?;
    let fetch_key = v8::String::new(scope, "fetchSource").unwrap();
    global.set(scope, fetch_key.into(), fetch_fn.into());
    let fetch_tree_key = v8::String::new(scope, "fetchTree").unwrap();
    global.set(scope, fetch_tree_key.into(), fetch_fn.into());

    let flake_fn = v8::Function::builder(js_import_flake)
        .length(1)
        .build(scope)
        .ok_or_else(|| "failed to create importFlake".to_string())?;
    let flake_key = v8::String::new(scope, "importFlake").unwrap();
    global.set(scope, flake_key.into(), flake_fn.into());
    let get_flake_key = v8::String::new(scope, "getFlake").unwrap();
    global.set(scope, get_flake_key.into(), flake_fn.into());

    let eval_fn = v8::Function::builder(js_eval_nix)
        .length(1)
        .build(scope)
        .ok_or_else(|| "failed to create evalNix".to_string())?;
    let eval_key = v8::String::new(scope, "evalNix").unwrap();
    global.set(scope, eval_key.into(), eval_fn.into());

    let console = v8::Object::new(scope);
    let log_fn = v8::Function::builder(js_console_log)
        .build(scope)
        .ok_or_else(|| "failed to create console.log".to_string())?;
    let log_key = v8::String::new(scope, "log").unwrap();
    console.set(scope, log_key.into(), log_fn.into());
    let console_key = v8::String::new(scope, "console").unwrap();
    global.set(scope, console_key.into(), console.into());

    let helpers = r#"
globalThis.mapToObject = function mapToObject(v) {
  if (v instanceof Map) {
    const out = {};
    for (const [k, val] of v.entries()) {
      out[k] = mapToObject(val);
    }
    return out;
  }
  if (Array.isArray(v)) {
    return v.map(mapToObject);
  }
  return v;
};

globalThis.toNix = function toNix(v) {
  if (v === null || v === undefined) return "null";
  if (typeof v === "boolean") return v ? "true" : "false";
  if (typeof v === "number") return Number.isFinite(v) ? String(v) : "null";
  if (typeof v === "string") return JSON.stringify(v);
  if (Array.isArray(v)) return "[ " + v.map((x) => "(" + toNix(x) + ")").join(" ") + " ]";
  if (v instanceof Map) {
    const parts = [];
    for (const [k, val] of v.entries()) {
      parts.push(JSON.stringify(String(k)) + " = " + toNix(val) + ";");
    }
    return "{ " + parts.join(" ") + " }";
  }
  if (typeof v === "object") {
    const parts = Object.entries(v).map(([k, val]) => JSON.stringify(k) + " = " + toNix(val) + ";");
    return "{ " + parts.join(" ") + " }";
  }
  throw new TypeError("cannot convert JS value to Nix: " + typeof v);
};

globalThis.nixpkgs = function nixpkgs(ref, opts) {
  const spec = ref || "nixpkgs";
  if (opts && typeof opts === "object" && Object.prototype.hasOwnProperty.call(opts, "attr")) {
    const { attr, ...rest } = opts;
    return importNix(spec, rest, { attr });
  }
  return importNix(spec, opts);
};
"#;
    let src = v8::String::new(scope, helpers).unwrap();
    let script = v8::Script::compile(scope, src, None)
        .ok_or_else(|| "failed to compile JS helpers".to_string())?;
    script
        .run(scope)
        .ok_or_else(|| "failed to initialize JS helpers".to_string())?;

    Ok(())
}

fn state_from_scope<'a>(scope: &v8::PinScope<'_, '_>) -> &'a mut RuntimeState {
    let ptr = scope.get_data(STATE_SLOT) as *mut RuntimeState;
    debug_assert!(!ptr.is_null());
    unsafe { &mut *ptr }
}

fn throw_js_error(scope: &mut v8::PinScope<'_, '_>, msg: &str) {
    if let Some(m) = v8::String::new(scope, msg) {
        let exc = v8::Exception::error(scope, m);
        scope.throw_exception(exc);
    }
}

fn is_remote_or_flake_ref(spec: &str) -> bool {
    let s = spec.trim();
    if s == "." || s == ".." || s.starts_with("./") || s.starts_with("../") || s.starts_with('/') {
        return false;
    }
    s.contains(':')
        || matches!(
            s.split('/').next().unwrap_or(""),
            "nixpkgs" | "home-manager" | "flake-utils"
        )
}

fn nix_quote_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

fn append_attr_selector(mut expr: String, attr: Option<&str>) -> String {
    if let Some(path) = attr {
        let segs = quenix_flake::parse_attr_path(path);
        if !segs.is_empty() {
            expr = format!("({expr})");
            for seg in segs {
                expr.push('.');
                expr.push_str(&nix_quote_str(&seg));
            }
        }
    }
    expr
}

fn extract_opt_string(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<'_, v8::Value>,
    key: &str,
) -> Option<String> {
    if !val.is_object() || val.is_null() || val.is_undefined() {
        return None;
    }
    let obj: v8::Local<'_, v8::Object> = val.try_into().ok()?;
    let k = v8::String::new(scope, key)?;
    let prop = obj.get(scope, k.into())?;
    if prop.is_undefined() || prop.is_null() {
        return None;
    }
    Some(prop.to_rust_string_lossy(scope))
}

fn js_fetch_source(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let raw_ref = args.get(0).to_rust_string_lossy(scope);
    let parsed = match ParsedFlakeRef::parse(&raw_ref) {
        Ok(r) => r,
        Err(e) => {
            throw_js_error(scope, &e.to_string());
            return;
        }
    };
    let fetch_expr = match parsed.to_nix_fetch_expr() {
        Ok(e) => e,
        Err(e) => {
            throw_js_error(scope, &e.to_string());
            return;
        }
    };
    let base_dir = {
        let st = state_from_scope(scope);
        st.progress(&format!("fetching {raw_ref} via quenixd..."));
        st.base_dir.clone()
    };
    eval_and_bridge(scope, &fetch_expr, base_dir, &mut rv);
}

fn js_import_nix(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let raw_spec = args.get(0).to_rust_string_lossy(scope);
    let base_dir = {
        let st = state_from_scope(scope);
        st.progress(&format!("importing {raw_spec}..."));
        st.base_dir.clone()
    };

    let (mut expr, location) = if is_remote_or_flake_ref(&raw_spec) {
        let parsed = match ParsedFlakeRef::parse(&raw_spec) {
            Ok(r) => r,
            Err(e) => {
                throw_js_error(scope, &e.to_string());
                return;
            }
        };
        let fetch_expr = match parsed.to_nix_fetch_expr() {
            Ok(e) => e,
            Err(e) => {
                throw_js_error(scope, &e.to_string());
                return;
            }
        };
        let target = match &parsed.dir {
            Some(sub) => format!(
                "builtins.toPath ((toString ({fetch_expr}).outPath) + {})",
                nix_quote_str(&format!("/{sub}"))
            ),
            None => format!("({fetch_expr}).outPath"),
        };
        (format!("import ({target})"), base_dir)
    } else {
        let path = PathBuf::from(&raw_spec);
        let abs_path = if path.is_absolute() {
            path
        } else if let Some(ref base) = base_dir {
            base.join(path)
        } else {
            path
        };
        let loc = abs_path.parent().map(PathBuf::from);
        (format!("import {}", abs_path.display()), loc)
    };

    if args.length() >= 2 {
        let nix_args = args.get(1);
        if !nix_args.is_undefined() && !nix_args.is_null() {
            match js_to_nix_expr(scope, nix_args, 0) {
                Ok(arg_expr) => {
                    expr = format!("({expr}) ({arg_expr})");
                }
                Err(e) => {
                    throw_js_error(scope, &e);
                    return;
                }
            }
        }
    }

    let attr = if args.length() >= 3 {
        extract_opt_string(scope, args.get(2), "attr")
    } else {
        None
    };
    let final_expr = append_attr_selector(expr, attr.as_deref());
    eval_and_bridge(scope, &final_expr, location, &mut rv);
}

fn js_import_flake(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let raw_installable = args.get(0).to_rust_string_lossy(scope);
    let installable = match Installable::parse(&raw_installable) {
        Ok(i) => i,
        Err(e) => {
            throw_js_error(scope, &e.to_string());
            return;
        }
    };

    let opts = args.get(1);
    let system = extract_opt_string(scope, opts, "system")
        .unwrap_or_else(|| default_system().to_string());
    let mut attr_path = installable.attr_path.clone();
    if let Some(extra_attr) = extract_opt_string(scope, opts, "attr") {
        attr_path.extend(quenix_flake::parse_attr_path(&extra_attr));
    }

    let eval_io = {
        let st = state_from_scope(scope);
        st.progress(&format!("evaluating flake {raw_installable} ({system})..."));
        st.eval_io.clone()
    };
    let base_dir = state_from_scope(scope).base_dir.clone();
    let local_source = if installable.flake_ref.local_root().is_some() {
        match read_local_flake(&eval_io, &installable.flake_ref) {
            Ok(src) => Some(src),
            Err(e) => {
                throw_js_error(scope, &e.to_string());
                return;
            }
        }
    } else {
        None
    };

    let expr = match build_flake_eval_expr(
        &installable.flake_ref,
        local_source.as_ref(),
        OutputKind::Eval,
        &system,
        &attr_path,
    ) {
        Ok(e) => e,
        Err(e) => {
            throw_js_error(scope, &e.to_string());
            return;
        }
    };

    eval_and_bridge(scope, &expr, base_dir, &mut rv);
}

fn js_eval_nix(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let expr = args.get(0).to_rust_string_lossy(scope);
    let base_dir = {
        let st = state_from_scope(scope);
        st.progress("evaluating Nix expression...");
        st.base_dir.clone()
    };
    eval_and_bridge(scope, &expr, base_dir, &mut rv);
}

fn eval_and_bridge(
    scope: &mut v8::PinScope<'_, '_>,
    expr: &str,
    location: Option<PathBuf>,
    rv: &mut v8::ReturnValue<'_, v8::Value>,
) {
    let eval_io = state_from_scope(scope).eval_io.clone();
    let (eval_result, _source_map) = evaluate_nix_with_source(eval_io, expr, location);

    if !eval_result.errors.is_empty() {
        let msg = eval_result
            .errors
            .iter()
            .map(|e| e.fancy_format_str())
            .collect::<Vec<_>>()
            .join("\n");
        throw_js_error(scope, &msg);
        return;
    }

    let Some(nix_val) = eval_result.value else {
        rv.set_undefined();
        return;
    };

    let js_val = nix_to_js(scope, &nix_val, expr, &mut Vec::new(), 0);
    rv.set(js_val);
}

fn nix_to_js<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    val: &NixValue,
    root_expr: &str,
    selectors: &mut Vec<Selector>,
    depth: usize,
) -> v8::Local<'s, v8::Value> {
    if depth >= MAX_CONVERT_DEPTH {
        return v8::null(scope).into();
    }

    match val {
        NixValue::Null => v8::null(scope).into(),
        NixValue::Bool(b) => v8::Boolean::new(scope, *b).into(),
        NixValue::Integer(i) => v8::Number::new(scope, *i as f64).into(),
        NixValue::Float(f) => v8::Number::new(scope, *f).into(),
        NixValue::String(s) => {
            let text = s.as_bstr().to_str_lossy();
            v8::String::new(scope, &text)
                .map(Into::into)
                .unwrap_or_else(|| v8::undefined(scope).into())
        }
        NixValue::Path(p) => {
            let text = p.to_string_lossy();
            v8::String::new(scope, &text)
                .map(Into::into)
                .unwrap_or_else(|| v8::undefined(scope).into())
        }
        NixValue::List(list) => {
            let mut elems = Vec::with_capacity(list.len());
            for (idx, item) in list.iter().enumerate() {
                selectors.push(Selector::Index(idx));
                let js_item = nix_to_js(scope, item, root_expr, selectors, depth + 1);
                selectors.pop();
                elems.push(js_item);
            }
            v8::Array::new_with_elements(scope, &elems).into()
        }
        NixValue::Attrs(attrs) => {
            let map = v8::Map::new(scope);
            for (k, v) in attrs.iter() {
                let key_str = k.as_bstr().to_str_lossy().into_owned();
                let Some(js_key) = v8::String::new(scope, &key_str) else {
                    continue;
                };
                selectors.push(Selector::Attr(key_str));
                let js_val = nix_to_js(scope, v, root_expr, selectors, depth + 1);
                selectors.pop();
                let _ = map.set(scope, js_key.into(), js_val);
            }
            map.into()
        }
        NixValue::Closure(_) | NixValue::Builtin(_) => {
            let id = state_from_scope(scope).register_fn(root_expr.to_string(), selectors.clone());
            let data = v8::Integer::new_from_unsigned(scope, id);
            v8::Function::builder(js_call_nix_fn)
                .data(data.into())
                .build(scope)
                .map(Into::into)
                .unwrap_or_else(|| v8::undefined(scope).into())
        }
        NixValue::Thunk(_) => {
            if depth < MAX_CONVERT_DEPTH {
                let sel_expr = build_selector_expr(root_expr, selectors);
                let (eval_io, base_dir) = {
                    let st = state_from_scope(scope);
                    if !selectors.is_empty() {
                        let path_desc = selectors
                            .iter()
                            .map(|s| match s {
                                Selector::Attr(a) => a.clone(),
                                Selector::Index(i) => format!("[{i}]"),
                            })
                            .collect::<Vec<_>>()
                            .join(".");
                        st.progress(&format!("forcing {path_desc}..."));
                    }
                    (st.eval_io.clone(), st.base_dir.clone())
                };
                let (res, _) = evaluate_nix_with_source(eval_io, &sel_expr, base_dir);
                if res.errors.is_empty() {
                    if let Some(forced) = res.value {
                        if !matches!(forced, NixValue::Thunk(_)) {
                            return nix_to_js(scope, &forced, root_expr, selectors, depth + 1);
                        }
                    }
                }
            }
            let text = format!("{val}");
            v8::String::new(scope, &text)
                .map(Into::into)
                .unwrap_or_else(|| v8::undefined(scope).into())
        }
        other => {
            let text = format!("{other}");
            v8::String::new(scope, &text)
                .map(Into::into)
                .unwrap_or_else(|| v8::undefined(scope).into())
        }
    }
}

fn build_selector_expr(root_expr: &str, selectors: &[Selector]) -> String {
    let mut target = format!("({root_expr})");
    for sel in selectors {
        match sel {
            Selector::Attr(name) => {
                let escaped = serde_json::to_string(name).unwrap_or_else(|_| format!("\"{name}\""));
                target.push_str(&format!(".{escaped}"));
            }
            Selector::Index(i) => {
                target = format!("builtins.elemAt ({target}) {i}");
            }
        }
    }
    target
}

fn js_call_nix_fn(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    mut rv: v8::ReturnValue<'_, v8::Value>,
) {
    let Some(id) = args.data().uint32_value(scope) else {
        throw_js_error(scope, "invalid Nix function handle");
        return;
    };
    let Some(handle) = state_from_scope(scope).get_fn(id) else {
        throw_js_error(scope, "unknown Nix function handle");
        return;
    };

    let mut call_expr = build_selector_expr(&handle.root_expr, &handle.selectors);
    for i in 0..args.length() {
        let arg = args.get(i);
        match js_to_nix_expr(scope, arg, 0) {
            Ok(nix_arg) => {
                call_expr = format!("({call_expr}) ({nix_arg})");
            }
            Err(e) => {
                throw_js_error(scope, &e);
                return;
            }
        }
    }

    let base_dir = state_from_scope(scope).base_dir.clone();
    eval_and_bridge(scope, &call_expr, base_dir, &mut rv);
}

fn js_to_nix_expr(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<'_, v8::Value>,
    depth: usize,
) -> Result<String, String> {
    if depth >= MAX_CONVERT_DEPTH {
        return Err("JS-to-Nix conversion exceeded max nesting depth".to_string());
    }
    if val.is_null() || val.is_undefined() {
        return Ok("null".to_string());
    }
    if val.is_boolean() {
        return Ok(if val.boolean_value(scope) {
            "true"
        } else {
            "false"
        }
        .to_string());
    }
    if val.is_number() {
        let n = val.number_value(scope).unwrap_or(0.0);
        if n.is_finite() && n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 {
            return Ok(format!("{}", n as i64));
        }
        return Ok(format!("{n}"));
    }
    if val.is_string() {
        let s = val.to_rust_string_lossy(scope);
        return serde_json::to_string(&s).map_err(|e| e.to_string());
    }
    if val.is_array() {
        let arr: v8::Local<'_, v8::Array> = val.try_into().map_err(|_| "expected Array")?;
        let mut items = Vec::with_capacity(arr.length() as usize);
        for i in 0..arr.length() {
            let elem = arr
                .get_index(scope, i)
                .ok_or_else(|| format!("failed to read array index {i}"))?;
            items.push(format!("({})", js_to_nix_expr(scope, elem, depth + 1)?));
        }
        return Ok(format!("[ {} ]", items.join(" ")));
    }
    if val.is_map() {
        let map: v8::Local<'_, v8::Map> = val.try_into().map_err(|_| "expected Map")?;
        let kv = map.as_array(scope);
        let mut fields = Vec::new();
        let mut i = 0;
        while i + 1 < kv.length() {
            let k = kv.get_index(scope, i).ok_or("missing map key")?;
            let v = kv.get_index(scope, i + 1).ok_or("missing map value")?;
            let k_str = k.to_rust_string_lossy(scope);
            let k_esc = serde_json::to_string(&k_str).map_err(|e| e.to_string())?;
            let v_expr = js_to_nix_expr(scope, v, depth + 1)?;
            fields.push(format!("{k_esc} = {v_expr};"));
            i += 2;
        }
        return Ok(format!("{{ {} }}", fields.join(" ")));
    }
    if val.is_object() {
        let obj: v8::Local<'_, v8::Object> = val.try_into().map_err(|_| "expected Object")?;
        let names = obj
            .get_own_property_names(scope, v8::GetPropertyNamesArgs::default())
            .ok_or("failed to enumerate object keys")?;
        let mut fields = Vec::new();
        for i in 0..names.length() {
            let k = names.get_index(scope, i).ok_or("missing object key")?;
            let v = obj.get(scope, k).ok_or("missing object value")?;
            let k_str = k.to_rust_string_lossy(scope);
            let k_esc = serde_json::to_string(&k_str).map_err(|e| e.to_string())?;
            let v_expr = js_to_nix_expr(scope, v, depth + 1)?;
            fields.push(format!("{k_esc} = {v_expr};"));
        }
        return Ok(format!("{{ {} }}", fields.join(" ")));
    }
    Err("unsupported JS value type for Nix conversion".to_string())
}

fn js_console_log(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    let mut parts = Vec::with_capacity(args.length() as usize);
    for i in 0..args.length() {
        parts.push(format_js_value(scope, args.get(i), 0));
    }
    println!("{}", parts.join(" "));
}

fn format_js_value(
    scope: &mut v8::PinScope<'_, '_>,
    val: v8::Local<'_, v8::Value>,
    depth: usize,
) -> String {
    if depth >= MAX_CONVERT_DEPTH {
        return "...".to_string();
    }
    if val.is_null() {
        return "null".to_string();
    }
    if val.is_undefined() {
        return "undefined".to_string();
    }
    if val.is_string() {
        return val.to_rust_string_lossy(scope);
    }
    if val.is_array() {
        if let Ok(arr) = v8::Local::<v8::Array>::try_from(val) {
            let mut items = Vec::with_capacity(arr.length() as usize);
            for i in 0..arr.length() {
                if let Some(elem) = arr.get_index(scope, i) {
                    items.push(format_js_value(scope, elem, depth + 1));
                }
            }
            return format!("[{}]", items.join(", "));
        }
    }
    if val.is_map() {
        if let Ok(map) = v8::Local::<v8::Map>::try_from(val) {
            let kv = map.as_array(scope);
            let mut entries = Vec::new();
            let mut i = 0;
            while i + 1 < kv.length() {
                if let (Some(k), Some(v)) = (kv.get_index(scope, i), kv.get_index(scope, i + 1)) {
                    entries.push(format!(
                        "{} => {}",
                        format_js_value(scope, k, depth + 1),
                        format_js_value(scope, v, depth + 1)
                    ));
                }
                i += 2;
            }
            return format!("Map({}) {{ {} }}", map.size(), entries.join(", "));
        }
    }
    val.to_rust_string_lossy(scope)
}
