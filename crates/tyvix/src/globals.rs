//! Global functions and JS runtime helpers installed in each V8 context.
//!
//! Inspired by:
//! - `fzakaria/jinx`: natural dot-access and lazy derivation composition
//!   (`pkgs.stdenv.mkDerivation({ src: pkgs.fetchurl(...), meta: { license: pkgs.lib.licenses.gpl3Plus } })`).
//! - `purenix-org/purenix`: explicit FFI boundary and laziness control (`value`, `force`, `typeOf`, `has`, `keys`).
//! - `rndhouse/rusix`: preserving Nix laziness and attaching caller expression provenance on errors.

use std::path::PathBuf;

use quenix_flake::{
    Installable, OutputKind, ParsedFlakeRef, attr_path_expr, build_flake_eval_expr, nix_quote,
    parse_attr_path, read_local_flake,
};

use crate::bridge::{eval_and_bridge, format_js_value, js_to_nix_expr, throw_js_error};
use crate::{default_system, state_from_scope};

/// Install all Quenix globals, `console.*`, lazy `Proxy` handles, and the `quenix` namespace.
pub(crate) fn install_globals<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    context: v8::Local<'s, v8::Context>,
) -> Result<(), String> {
    let global = context.global(scope);

    fn bind<'s>(
        scope: &mut v8::PinScope<'s, '_>,
        target: v8::Local<'s, v8::Object>,
        name: &str,
        cb: impl v8::MapFnTo<v8::FunctionCallback>,
        len: i32,
    ) -> Result<v8::Local<'s, v8::Function>, String> {
        let f = v8::Function::builder(cb)
            .length(len)
            .build(scope)
            .ok_or_else(|| format!("failed to create {name}"))?;
        let key = v8::String::new(scope, name).unwrap();
        target.set(scope, key.into(), f.into());
        Ok(f)
    }

    bind(scope, global, "importNix", js_import_nix, 1)?;
    let fetch_fn = bind(scope, global, "fetchSource", js_fetch_source, 1)?;
    let fetch_tree_key = v8::String::new(scope, "fetchTree").unwrap();
    global.set(scope, fetch_tree_key.into(), fetch_fn.into());

    let flake_fn = bind(scope, global, "importFlake", js_import_flake, 1)?;
    let get_flake_key = v8::String::new(scope, "getFlake").unwrap();
    global.set(scope, get_flake_key.into(), flake_fn.into());

    bind(scope, global, "evalNix", js_eval_nix, 1)?;
    bind(scope, global, "__quenixFetchExpr", js_nix_fetch_expr, 1)?;

    // Register `console.log`, `console.warn`, and `console.error`.
    let console = v8::Object::new(scope);
    bind(scope, console, "log", js_console_log, 0)?;
    bind(scope, console, "warn", js_console_warn, 0)?;
    bind(scope, console, "error", js_console_error, 0)?;
    let console_key = v8::String::new(scope, "console").unwrap();
    global.set(scope, console_key.into(), console.into());

    // Expose host system string for JS helpers.
    let sys_val = v8::String::new(scope, default_system()).unwrap();
    let sys_key = v8::String::new(scope, "__quenixDefaultSystem").unwrap();
    global.set(scope, sys_key.into(), sys_val.into());

    // Install JS-native helpers: `mapToObject`, `toNix`, `isLazyNix`, `lazyNix`, `nixpkgs`, `quenix`.
    let helpers = r#"
const __QUENIX_LAZY = Symbol.for("quenix.lazyExpr");

globalThis.isLazyNix = function isLazyNix(v) {
  return (typeof v === "object" || typeof v === "function") && v !== null && typeof v[__QUENIX_LAZY] === "string";
};

function __nixQuote(s) {
  return "\"" + String(s)
    .replace(/\\/g, "\\\\")
    .replace(/"/g, "\\\"")
    .replace(/\n/g, "\\n")
    .replace(/\r/g, "\\r")
    .replace(/\t/g, "\\t")
    .replace(/\$\{/g, "\\${") + "\"";
}

globalThis.mapToObject = function mapToObject(v) {
  if (isLazyNix(v)) return v.toJSON();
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
  if (isLazyNix(v)) return "(" + v[__QUENIX_LAZY] + ")";
  if (v === null || v === undefined) return "null";
  if (typeof v === "boolean") return v ? "true" : "false";
  if (typeof v === "number") return Number.isFinite(v) ? String(v) : "null";
  if (typeof v === "string") return __nixQuote(v);
  if (Array.isArray(v)) return "[ " + v.map((x) => "(" + toNix(x) + ")").join(" ") + " ]";
  if (v instanceof Map) {
    const parts = [];
    for (const [k, val] of v.entries()) {
      parts.push(__nixQuote(k) + " = " + toNix(val) + ";");
    }
    return "{ " + parts.join(" ") + " }";
  }
  if (typeof v === "object") {
    const parts = Object.entries(v).map(([k, val]) => __nixQuote(k) + " = " + toNix(val) + ";");
    return "{ " + parts.join(" ") + " }";
  }
  throw new TypeError("cannot convert JS value to Nix: " + typeof v);
};

function __evalWithContext(expr) {
  try {
    return evalNix(expr);
  } catch (err) {
    const msg = (err && err.message) ? err.message : String(err);
    const wrapped = new Error(msg + "\n  while evaluating lazy Nix expression: " + expr);
    wrapped.cause = err;
    throw wrapped;
  }
}

globalThis.lazyNix = function lazyNix(expr) {
  const target = function () {};
  return new Proxy(target, {
    get(_t, prop) {
      if (prop === __QUENIX_LAZY) return expr;
      if (prop === "toExpr") return () => expr;
      if (prop === "value" || prop === "force") return () => __evalWithContext(expr);
      if (prop === "toJSON") return () => {
        try {
          return JSON.parse(__evalWithContext("builtins.toJSON (" + expr + ")"));
        } catch (_err) {
          return mapToObject(__evalWithContext(expr));
        }
      };
      if (prop === "keys") return () => __evalWithContext("builtins.attrNames (" + expr + ")");
      if (prop === "typeOf") return () => __evalWithContext("builtins.typeOf (" + expr + ")");
      if (prop === "has") return (k) => __evalWithContext("(" + expr + ") ? " + __nixQuote(k));
      if (prop === "override") return (args) => lazyNix("(" + expr + ").override (" + toNix(args) + ")");
      if (prop === "overrideAttrs") return (args) => lazyNix("(" + expr + ").overrideAttrs (" + toNix(args) + ")");
      if (prop === "toString" || prop === Symbol.toPrimitive) return () => String(__evalWithContext(expr));
      if (prop === "then") return undefined;
      if (typeof prop === "symbol") return undefined;
      return lazyNix("(" + expr + ")." + __nixQuote(prop));
    },
    apply(_t, _thisArg, argList) {
      const applied = argList.reduce((acc, a) => "(" + acc + ") (" + toNix(a) + ")", expr);
      return lazyNix(applied);
    }
  });
};

globalThis.nixpkgs = function nixpkgs(ref, opts) {
  const spec = ref || "nixpkgs";
  const hasAttr = opts && typeof opts === "object" && Object.prototype.hasOwnProperty.call(opts, "attr");
  if (hasAttr) {
    const { attr, ...rest } = opts;
    return importNix(spec, rest, { attr });
  }
  const argObj = (opts && typeof opts === "object") ? opts : { system: globalThis.__quenixDefaultSystem };
  const isRemote = spec.includes(":") || ["nixpkgs", "home-manager", "flake-utils"].includes(spec.split("/")[0]);
  const target = isRemote
    ? "(" + globalThis.__quenixFetchExpr(spec) + ")"
    : __nixQuote(spec);
  return lazyNix("(import " + target + ") (" + toNix(argObj) + ")");
};

globalThis.tyvix = Object.freeze({
  eval: evalNix,
  import: importNix,
  flake: importFlake,
  fetch: fetchSource,
  lazy: lazyNix,
  isLazy: isLazyNix,
  pkgs: nixpkgs,
  system: globalThis.__quenixDefaultSystem,
  toNix,
  nixQuote: __nixQuote,
  toObject: mapToObject
});
globalThis.quenix = globalThis.tyvix;
"#;
    let src = v8::String::new(scope, helpers).unwrap();
    let script = v8::Script::compile(scope, src, None)
        .ok_or_else(|| "failed to compile JS helpers".to_string())?;
    script
        .run(scope)
        .ok_or_else(|| "failed to initialize JS helpers".to_string())?;

    Ok(())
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

fn js_nix_fetch_expr(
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
    let target = match &parsed.dir {
        Some(sub) => format!(
            "builtins.toPath ((toString ({fetch_expr}).outPath) + {})",
            nix_quote(&format!("/{sub}"))
        ),
        None => format!("({fetch_expr}).outPath"),
    };
    if let Some(val) = v8::String::new(scope, &target) {
        rv.set(val.into());
    }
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
                nix_quote(&format!("/{sub}"))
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

    let final_expr = if args.length() >= 3 {
        if let Some(attr) = extract_opt_string(scope, args.get(2), "attr") {
            let segs = parse_attr_path(&attr);
            if segs.is_empty() {
                expr
            } else {
                attr_path_expr(&format!("({expr})"), &segs)
            }
        } else {
            expr
        }
    } else {
        expr
    };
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
    let system =
        extract_opt_string(scope, opts, "system").unwrap_or_else(|| default_system().to_string());
    let mut attr_path = installable.attr_path.clone();
    if let Some(extra_attr) = extract_opt_string(scope, opts, "attr") {
        attr_path.extend(parse_attr_path(&extra_attr));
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

fn format_args(scope: &mut v8::PinScope<'_, '_>, args: v8::FunctionCallbackArguments<'_>) -> String {
    let mut parts = Vec::with_capacity(args.length() as usize);
    for i in 0..args.length() {
        parts.push(format_js_value(scope, args.get(i), 0));
    }
    parts.join(" ")
}

fn js_console_log(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    println!("{}", format_args(scope, args));
}

fn js_console_warn(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    eprintln!("warn: {}", format_args(scope, args));
}

fn js_console_error(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments<'_>,
    _rv: v8::ReturnValue<'_, v8::Value>,
) {
    eprintln!("error: {}", format_args(scope, args));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_remote_and_local_refs() {
        assert!(is_remote_or_flake_ref("github:NixOS/nixpkgs/nixos-24.11"));
        assert!(is_remote_or_flake_ref("gitlab:owner/repo"));
        assert!(is_remote_or_flake_ref("git+https://example.com/repo.git"));
        assert!(is_remote_or_flake_ref("nixpkgs"));
        assert!(is_remote_or_flake_ref("nixpkgs/nixos-unstable"));
        assert!(!is_remote_or_flake_ref("./default.nix"));
        assert!(!is_remote_or_flake_ref("/Users/sai/vscode/nixpkgs"));
    }
}
