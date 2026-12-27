//! Zero-dependency TypeScript-to-JavaScript type stripper for Tyvix.
//!
//! Strips TypeScript-only syntax (`import type`, `export type`, `type`, `interface`,
//! variable/parameter/return annotations, generic type arguments, `as Type` assertions,
//! and non-null `!`) while preserving string literals, template literals, comments,
//! and line numbers so V8 stack traces stay aligned with the original `.ts` source.

/// Returns `true` if `path` has a TypeScript extension (`.ts`, `.tsx`, `.mts`, `.cts`).
pub fn is_ts_extension(path: &std::path::Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("ts" | "tsx" | "mts" | "cts")
    )
}

/// Strip TypeScript type annotations and type-only declarations from `source`.
pub fn strip_typescript(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Single-line comment
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push_str(&source[start..i]);
            continue;
        }

        // Block comment
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            }
            out.push_str(&source[start..i]);
            continue;
        }

        // String or template literal
        if matches!(bytes[i], b'"' | b'\'' | b'`') {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&source[start..i]);
            continue;
        }

        // Statement-level TS-only declarations at line start (ignoring horizontal whitespace)
        if is_line_start(&out) {
            if let Some(next_i) = skip_ts_only_declaration(source, i) {
                emit_newlines(&source[i..next_i], &mut out);
                i = next_i;
                continue;
            }
        }

        // Identifiers / keywords
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < len && is_ident_part(bytes[i]) {
                i += 1;
            }
            let word = &source[start..i];

            // Handle `as Type` assertion (when preceded by whitespace/expression, not `import ... as`)
            if word == "as" && !is_import_or_export_line(&out) {
                let mut j = i;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < len {
                    let end = consume_type_expr(source, j, &[';', ',', ')', ']', '}', '\n']);
                    emit_newlines(&source[start..end], &mut out);
                    i = end;
                    continue;
                }
            }

            out.push_str(word);

            // Handle generic params on `function foo<T>(...)`
            if word == "function" {
                // Keep function name if present, then strip `<...>` before `(`
                let mut j = i;
                while j < len && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                let name_start = j;
                if j < len && is_ident_start(bytes[j]) {
                    j += 1;
                    while j < len && is_ident_part(bytes[j]) {
                        j += 1;
                    }
                    out.push_str(&source[i..j]);
                    i = j;
                } else {
                    j = name_start;
                }
                while j < len && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < len && bytes[j] == b'<' {
                    if let Some(end) = skip_balanced(source, j, b'<', b'>') {
                        emit_newlines(&source[i..end], &mut out);
                        i = end;
                    }
                }
                continue;
            }

            // Variable declaration type annotation: `const x: Type = ...` or `let x: Type;`
            if matches!(word, "const" | "let" | "var") {
                let mut j = i;
                while j < len && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                let name_start = j;
                if j < len && is_ident_start(bytes[j]) {
                    j += 1;
                    while j < len && is_ident_part(bytes[j]) {
                        j += 1;
                    }
                    if name_start > i {
                        out.push_str(&source[i..j]);
                        i = j;
                    }
                    // Skip optional `!` definite assignment assertion
                    let mut k = i;
                    if k < len && bytes[k] == b'!' {
                        k += 1;
                    }
                    while k < len && matches!(bytes[k], b' ' | b'\t') {
                        k += 1;
                    }
                    if k < len && bytes[k] == b':' {
                        let end = consume_type_expr(source, k + 1, &['=', ';', '\n']);
                        emit_newlines(&source[i..end], &mut out);
                        if end < len && bytes[end] == b'=' && !out.ends_with(' ') {
                            out.push(' ');
                        }
                        i = end;
                    }
                }
                continue;
            }

            // Strip generic call arguments `foo<T, U>(` (only when immediately followed by `(`)
            if i < len && bytes[i] == b'<' {
                if let Some(gt_end) = skip_balanced(source, i, b'<', b'>') {
                    let mut after = gt_end;
                    while after < len && matches!(bytes[after], b' ' | b'\t') {
                        after += 1;
                    }
                    if after < len && bytes[after] == b'(' {
                        emit_newlines(&source[i..gt_end], &mut out);
                        i = gt_end;
                    }
                }
            }

            continue;
        }

        // Parameter list `(`: strip `: Type` and `?: Type` annotations inside `(...)`
        // and optional return type `: ReturnType` before `{` or `=>`.
        if bytes[i] == b'(' {
            if let Some(close) = skip_balanced(source, i, b'(', b')') {
                let mut after = close;
                while after < len && matches!(bytes[after], b' ' | b'\t') {
                    after += 1;
                }
                let is_fn_params = after < len
                    && (bytes[after] == b':'
                        || bytes[after] == b'{'
                        || (after + 1 < len && bytes[after] == b'=' && bytes[after + 1] == b'>'));

                if is_fn_params {
                    let inner = &source[i + 1..close - 1];
                    out.push('(');
                    out.push_str(&strip_param_list(inner));
                    out.push(')');
                    i = close;

                    if after < len && bytes[after] == b':' {
                        let ret_end = consume_type_expr(source, after + 1, &['{', '=']);
                        emit_newlines(&source[close..ret_end], &mut out);
                        if ret_end < len
                            && matches!(bytes[ret_end], b'{' | b'=')
                            && !out.ends_with(' ')
                        {
                            out.push(' ');
                        }
                        i = ret_end;
                    }
                    continue;
                }
            }
        }

        // Non-null assertion `ident!` (not `!=` or `!==` or `!expr`)
        if bytes[i] == b'!'
            && !(i + 1 < len && bytes[i + 1] == b'=')
            && out
                .bytes()
                .last()
                .is_some_and(|b| is_ident_part(b) || b == b')' || b == b']')
        {
            i += 1;
            continue;
        }

        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_part(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn is_line_start(out: &str) -> bool {
    match out.rfind('\n') {
        Some(pos) => out[pos + 1..].bytes().all(|b| b == b' ' || b == b'\t'),
        None => out.bytes().all(|b| b == b' ' || b == b'\t'),
    }
}

fn is_import_or_export_line(out: &str) -> bool {
    let line = match out.rfind('\n') {
        Some(pos) => &out[pos + 1..],
        None => out,
    };
    let trimmed = line.trim_start();
    trimmed.starts_with("import ") || trimmed.starts_with("export ")
}

fn emit_newlines(s: &str, out: &mut String) {
    for b in s.bytes() {
        if b == b'\n' {
            out.push('\n');
        }
    }
}

fn skip_ts_only_declaration(source: &str, start: usize) -> Option<usize> {
    let rest = &source[start..];
    let bytes = source.as_bytes();
    let len = bytes.len();

    // `import type ...;`
    if rest.starts_with("import type ") || rest.starts_with("export type ") {
        let mut i = start;
        while i < len && bytes[i] != b';' && bytes[i] != b'\n' {
            i += 1;
        }
        if i < len && bytes[i] == b';' {
            i += 1;
        }
        return Some(i);
    }

    // `declare ...` (ambient declarations have no runtime representation)
    if rest.starts_with("declare ") {
        let mut i = start + "declare ".len();
        while i < len {
            if bytes[i] == b'{' {
                if let Some(end) = skip_balanced(source, i, b'{', b'}') {
                    return Some(end);
                }
            }
            if bytes[i] == b';' {
                return Some(i + 1);
            }
            if bytes[i] == b'\n' {
                return Some(i);
            }
            i += 1;
        }
        return Some(len);
    }

    // `interface Name { ... }` or `export interface Name { ... }`
    let iface_offset = if rest.starts_with("export interface ") {
        Some("export interface ".len())
    } else if rest.starts_with("interface ") {
        Some("interface ".len())
    } else {
        None
    };
    if let Some(off) = iface_offset {
        let mut i = start + off;
        while i < len && bytes[i] != b'{' {
            if bytes[i] == b';' {
                return Some(i + 1);
            }
            i += 1;
        }
        if i < len && bytes[i] == b'{' {
            return skip_balanced(source, i, b'{', b'}');
        }
    }

    // `type Name<...> = ...;`
    if rest.starts_with("type ") {
        let after_kw = &rest["type ".len()..];
        let first = after_kw.as_bytes().first().copied()?;
        if is_ident_start(first) {
            let mut i = start + "type ".len();
            while i < len && is_ident_part(bytes[i]) {
                i += 1;
            }
            while i < len && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            if i < len && bytes[i] == b'<' {
                i = skip_balanced(source, i, b'<', b'>')?;
                while i < len && matches!(bytes[i], b' ' | b'\t') {
                    i += 1;
                }
            }
            if i < len && bytes[i] == b'=' {
                let end = consume_type_expr(source, i + 1, &[';']);
                let final_end = if end < len && bytes[end] == b';' {
                    end + 1
                } else {
                    end
                };
                return Some(final_end);
            }
        }
    }

    None
}

fn skip_balanced(source: &str, start: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    if start >= len || bytes[start] != open {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < len {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            let quote = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn consume_type_expr(source: &str, start: usize, stops: &[char]) -> usize {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = start;
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;

    while i < len {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            let quote = b;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if angle == 0 && paren == 0 && brace == 0 && bracket == 0 {
            let ch = source[i..].chars().next().unwrap();
            if stops.contains(&ch) {
                // Keep `=>` inside function return types when stopping at `=`
                if ch == '=' && i + 1 < len && bytes[i + 1] == b'>' {
                    // Caller stopping on `=` for arrow fn wants to stop here
                    return i;
                }
                return i;
            }
        }
        match b {
            b'<' => angle += 1,
            b'>' => {
                // Ignore `=>`
                if i > 0 && bytes[i - 1] == b'=' {
                    // part of arrow
                } else {
                    angle = angle.saturating_sub(1);
                }
            }
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    i
}

fn strip_param_list(inner: &str) -> String {
    if inner.trim().is_empty() {
        return inner.to_string();
    }
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Copy leading whitespace or rest `...`
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'.') {
            out.push(bytes[i] as char);
            i += 1;
        }
        if i >= len {
            break;
        }
        // Parameter identifier or destructured pattern
        if bytes[i] == b'{' || bytes[i] == b'[' {
            let (open, close) = if bytes[i] == b'{' {
                (b'{', b'}')
            } else {
                (b'[', b']')
            };
            if let Some(end) = skip_balanced(inner, i, open, close) {
                out.push_str(&inner[i..end]);
                i = end;
            } else {
                out.push_str(&inner[i..]);
                break;
            }
        } else if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < len && is_ident_part(bytes[i]) {
                i += 1;
            }
            out.push_str(&inner[start..i]);
        } else {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }

        // Optional `?` marker
        while i < len && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < len && bytes[i] == b'?' {
            i += 1;
        }
        while i < len && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        // Type annotation `: Type`
        if i < len && bytes[i] == b':' {
            let end = consume_type_expr(inner, i + 1, &[',', '=']);
            emit_newlines(&inner[i..end], &mut out);
            i = end;
        }
        // Default value `= expr` (copy until top-level `,`)
        if i < len && bytes[i] == b'=' {
            let start = i;
            let end = consume_type_expr(inner, i + 1, &[',']);
            out.push_str(&inner[start..end]);
            i = end;
        }
        if i < len && bytes[i] == b',' {
            out.push(',');
            i += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_interfaces_types_and_var_annotations() {
        let src = r#"
import type { Nixpkgs } from "./tyvix";
interface Config {
  name: string;
}
type System = "aarch64-darwin" | "x86_64-linux";
const pkgs: LazyNix<Nixpkgs> = tyvix.pkgs("github:NixOS/nixpkgs/nixos-24.11");
const name: string = pkgs.hello.name.value() as string;
name
"#;
        let js = strip_typescript(src);
        assert!(!js.contains("import type"));
        assert!(!js.contains("interface Config"));
        assert!(!js.contains("type System"));
        assert!(js.contains("const pkgs = tyvix.pkgs(\"github:NixOS/nixpkgs/nixos-24.11\");"));
        assert!(js.contains("const name = pkgs.hello.name.value()"));
        assert!(!js.contains("as string"));
    }

    #[test]
    fn strips_function_params_generics_and_return_type() {
        let src = r#"
function double(xs: ReadonlyArray<number>): Array<number> {
  return xs.map((x: number): number => x * 2);
}
const val = evalNix<number>("21 + 21");
double([val!])
"#;
        let js = strip_typescript(src);
        assert!(js.contains("function double(xs) {"));
        assert!(js.contains("xs.map((x) => x * 2)"));
        assert!(js.contains("evalNix(\"21 + 21\")"));
        assert!(js.contains("double([val])"));
    }

    #[test]
    fn preserves_strings_and_comments() {
        let src = r#"
// const x: number = 1;
const msg: string = "a: string as number";
msg
"#;
        let js = strip_typescript(src);
        assert!(js.contains("// const x: number = 1;"));
        assert!(js.contains("const msg = \"a: string as number\";"));
    }
}
