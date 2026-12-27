//! Bidirectional Nix <-> JavaScript value conversion and thunk forcing.
//!
//! Reuses `quenix_flake::{attr_path_expr, nix_quote}` so Nix quoting and attribute
//! path formatting live in a single place across the workspace.

use std::path::PathBuf;

use bstr::ByteSlice;
use quenix_eval_client::{Value as NixValue, evaluate_nix_with_source};
use quenix_flake::{attr_path_expr, nix_quote};

use crate::{MAX_CONVERT_DEPTH, Selector, state_from_scope};

/// Throw a JavaScript `Error` with `msg`.
pub(crate) fn throw_js_error(scope: &mut v8::PinScope<'_, '_>, msg: &str) {
    if let Some(m) = v8::String::new(scope, msg) {
        let exc = v8::Exception::error(scope, m);
        scope.throw_exception(exc);
    }
}

/// Build a safe Nix expression selecting `selectors` from `root_expr`.
pub(crate) fn build_selector_expr(root_expr: &str, selectors: &[Selector]) -> String {
    let mut target = format!("({root_expr})");
    let mut attr_batch: Vec<String> = Vec::new();
    for sel in selectors {
        match sel {
            Selector::Attr(name) => attr_batch.push(name.clone()),
            Selector::Index(i) => {
                if !attr_batch.is_empty() {
                    target = attr_path_expr(&target, &attr_batch);
                    attr_batch.clear();
                }
                target = format!("builtins.elemAt ({target}) {i}");
            }
        }
    }
    if !attr_batch.is_empty() {
        target = attr_path_expr(&target, &attr_batch);
    }
    target
}

/// Evaluate a Nix expression via `quenixd` (`GrpcEvalIO`) and bridge the result to JS.
pub(crate) fn eval_and_bridge(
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

/// Convert a Nix [`NixValue`] to its native JS counterpart:
/// - primitives (`null`, `bool`, `int`, `float`, `string`, `path`) -> JS primitives
/// - `list` -> native JS `Array`
/// - `attrset` -> native JS `Map`
/// - `closure` / `builtin` -> callable auto-curried JS `Function`
/// - `thunk` -> forced via `quenixd` up to `MAX_CONVERT_DEPTH`
pub(crate) fn nix_to_js<'s>(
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
                if res.errors.is_empty()
                    && let Some(forced) = res.value
                    && !matches!(forced, NixValue::Thunk(_))
                {
                    return nix_to_js(scope, &forced, root_expr, selectors, depth + 1);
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

/// Invoke a bridged Nix function/closure with one or more JS arguments (auto-currying).
pub(crate) fn js_call_nix_fn(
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

/// Convert a JS value into a safe Nix expression string using `quenix_flake::nix_quote`.
pub(crate) fn js_to_nix_expr(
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
        return Ok(nix_quote(&s));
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
            let k_esc = nix_quote(&k_str);
            let v_expr = js_to_nix_expr(scope, v, depth + 1)?;
            fields.push(format!("{k_esc} = {v_expr};"));
            i += 2;
        }
        return Ok(format!("{{ {} }}", fields.join(" ")));
    }
    if val.is_object() {
        let obj: v8::Local<'_, v8::Object> = val.try_into().map_err(|_| "expected Object")?;
        let sym_name =
            v8::String::new(scope, "quenix.lazyExpr").ok_or("failed to allocate symbol key")?;
        let lazy_sym = v8::Symbol::for_key(scope, sym_name);
        if let Some(lazy_expr) = obj.get(scope, lazy_sym.into())
            && lazy_expr.is_string()
        {
            return Ok(format!("({})", lazy_expr.to_rust_string_lossy(scope)));
        }
        let names = obj
            .get_own_property_names(scope, v8::GetPropertyNamesArgs::default())
            .ok_or("failed to enumerate object keys")?;
        let mut fields = Vec::new();
        for i in 0..names.length() {
            let k = names.get_index(scope, i).ok_or("missing object key")?;
            let v = obj.get(scope, k).ok_or("missing object value")?;
            let k_str = k.to_rust_string_lossy(scope);
            let k_esc = nix_quote(&k_str);
            let v_expr = js_to_nix_expr(scope, v, depth + 1)?;
            fields.push(format!("{k_esc} = {v_expr};"));
        }
        return Ok(format!("{{ {} }}", fields.join(" ")));
    }
    Err("unsupported JS value type for Nix conversion".to_string())
}

/// Format a V8 value into a readable JS-style string for terminal output and `console.*`.
pub(crate) fn format_js_value(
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
    if val.is_array()
        && let Ok(arr) = v8::Local::<v8::Array>::try_from(val)
    {
        let mut items = Vec::with_capacity(arr.length() as usize);
        for i in 0..arr.length() {
            if let Some(elem) = arr.get_index(scope, i) {
                items.push(format_js_value(scope, elem, depth + 1));
            }
        }
        return format!("[{}]", items.join(", "));
    }
    if val.is_map()
        && let Ok(map) = v8::Local::<v8::Map>::try_from(val)
    {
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
    val.to_rust_string_lossy(scope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_expr_batches_attrs_and_indices() {
        let expr = build_selector_expr(
            "x",
            &[
                Selector::Attr("a".into()),
                Selector::Attr("b.c".into()),
                Selector::Index(2),
                Selector::Attr("name".into()),
            ],
        );
        assert_eq!(expr, "builtins.elemAt ((x).\"a\".\"b.c\") 2.\"name\"");
    }
}
