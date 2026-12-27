use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use quenix_eval_client::{EvalIO, GrpcEvalIO};

use crate::FlakeError;
use crate::lock::LockFile;
use crate::ref_parser::{ParsedFlakeRef, nix_quote};
use crate::schema::{OutputKind, build_output_selector_expr};

/// Source files loaded for a flake via `GrpcEvalIO`.
#[derive(Debug, Clone)]
pub struct FlakeSource {
    pub root_dir: Option<PathBuf>,
    pub subdir: Option<String>,
    pub flake_nix: String,
    pub lock: Option<LockFile>,
    pub lock_raw: Option<String>,
}

/// Read `flake.nix` and optional `flake.lock` strictly via [`GrpcEvalIO`].
pub fn read_local_flake(
    eval_io: &GrpcEvalIO,
    flake_ref: &ParsedFlakeRef,
) -> Result<FlakeSource, FlakeError> {
    let root_dir = flake_ref.local_root().ok_or_else(|| {
        FlakeError::UnsupportedRef("read_local_flake requires a local path flake ref".to_string())
    })?;
    let effective_dir = match &flake_ref.dir {
        Some(sub) => root_dir.join(sub),
        None => root_dir.clone(),
    };
    let flake_nix_path = effective_dir.join("flake.nix");
    let mut flake_nix = String::new();
    eval_io
        .open(&flake_nix_path)
        .map_err(|e| FlakeError::Io(format!("{}: {e}", flake_nix_path.display())))?
        .read_to_string(&mut flake_nix)
        .map_err(|e| FlakeError::Io(format!("{}: {e}", flake_nix_path.display())))?;

    let lock_path = effective_dir.join("flake.lock");
    let (lock, lock_raw) = match eval_io.open(&lock_path) {
        Ok(mut reader) => {
            let mut buf = String::new();
            reader
                .read_to_string(&mut buf)
                .map_err(|e| FlakeError::Io(format!("{}: {e}", lock_path.display())))?;
            let parsed = LockFile::parse(&buf)?;
            (Some(parsed), Some(buf))
        }
        Err(_) => (None, None),
    };

    Ok(FlakeSource {
        root_dir: Some(root_dir),
        subdir: flake_ref.dir.clone(),
        flake_nix,
        lock,
        lock_raw,
    })
}

/// Build a complete, pure, lazy Nix evaluation expression for a flake (local or remote).
///
/// For local flakes, `flake.nix` is embedded directly from the gRPC read (avoiding
/// redundant round trips), and `self` points at `builtins.path { path = <root>; }`
/// so relative imports inside `flake.nix` work cleanly.
///
/// For remote flakes (`github:`, `git+...`, `tarball:`, etc.), the harness fetches
/// the remote tree via `builtins.fetchTree`, reads its `flake.nix` and `flake.lock`
/// lazily inside Nix evaluation, and resolves inputs accordingly.
pub fn build_flake_eval_expr(
    flake_ref: &ParsedFlakeRef,
    local_source: Option<&FlakeSource>,
    kind: OutputKind,
    system: &str,
    attr_path: &[String],
) -> Result<String, FlakeError> {
    let tail_expr = build_output_selector_expr(kind, system, attr_path);

    if let Some(src) = local_source {
        let root_str = src
            .root_dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| ".".to_string());
        let subdir_expr = match &src.subdir {
            Some(sub) => format!(" + \"/{sub}\""),
            None => String::new(),
        };
        let nodes_nix = match &src.lock {
            Some(lock) => build_lock_nodes_nix(lock)?,
            None => "__node_root = __self_node;".to_string(),
        };
        let root_binding = match &src.lock {
            Some(lock) => format!("__node_{}", sanitize_ident(&lock.root)),
            None => "__self_node".to_string(),
        };

        let expr = format!(
            r#"let
  __src = {{
    outPath = builtins.path {{ path = {root_q}; }};
    narHash = "";
    lastModified = 0;
  }};
  __flake = import (builtins.toPath ((toString __src.outPath){subdir_expr} + "/flake.nix"));
  __loadFlake = src:
    let
      f = import (builtins.toPath ((toString src.outPath) + "/flake.nix"));
    in f;
  __mkNode = {{ src, isFlake, inputs }}:
    if isFlake then
      let
        f = __loadFlake src;
        __outputs = f.outputs (inputs // {{ self = __self; }});
        __self = src // {{
          inherit inputs;
          outputs = __outputs;
          sourceInfo = src;
          _type = "flake";
        }};
      in __self
    else
      src // {{ sourceInfo = src; }};
  __self_outputs = __flake.outputs ({root_binding}.inputs // {{ self = __self_node; }});
  __self_node = __src // {{
    inputs = if builtins.hasAttr "inputs" {root_binding} then {root_binding}.inputs else {{}};
    outputs = __self_outputs;
    sourceInfo = __src;
    _type = "flake";
  }};
  {nodes_nix}
  outputs = __self_outputs;
in
{tail_expr}"#,
            root_q = nix_quote(&root_str),
        );
        return Ok(expr);
    }

    // Remote flake: fetch via `builtins.fetchTree`, load `flake.nix` and `flake.lock` lazily.
    let fetch_root = flake_ref.to_nix_fetch_expr()?;
    let subdir_expr = match &flake_ref.dir {
        Some(sub) => format!(" + \"/{sub}\""),
        None => String::new(),
    };
    let expr = format!(
        r#"let
  __src = {fetch_root};
  __flakeDir = (toString __src.outPath){subdir_expr};
  __flake = import (builtins.toPath (__flakeDir + "/flake.nix"));
  __lockPath = builtins.toPath (__flakeDir + "/flake.lock");
  __lock = if builtins.pathExists __lockPath
    then builtins.fromJSON (builtins.readFile __lockPath)
    else {{ version = 7; root = "root"; nodes = {{ root = {{ inputs = {{}}; }}; }}; }};
  __fetchLocked = locked:
    let
      t = locked.type;
    in if t == "github" then
      let
        host = locked.host or "github.com";
        rev = locked.rev or (locked.ref or "HEAD");
        url = if host == "github.com"
          then "https://api.github.com/repos/${{locked.owner}}/${{locked.repo}}/tarball/${{rev}}"
          else "https://${{host}}/api/v3/repos/${{locked.owner}}/${{locked.repo}}/tarball/${{rev}}";
        args = {{ type = "tarball"; inherit url; }}
          // (if locked ? narHash then {{ narHash = locked.narHash; }} else {{}});
      in (builtins.fetchTree args) // (if locked ? rev then {{ rev = locked.rev; shortRev = builtins.substring 0 7 locked.rev; }} else {{}})
        // (if locked ? lastModified then {{ lastModified = locked.lastModified; }} else {{}})
        // (if locked ? revCount then {{ revCount = locked.revCount; }} else {{}})
    else if t == "gitlab" then
      let
        host = locked.host or "gitlab.com";
        rev = locked.rev or (locked.ref or "HEAD");
        url = "https://${{host}}/api/v4/projects/${{locked.owner}}%2F${{locked.repo}}/repository/archive.tar.gz?sha=${{rev}}";
        args = {{ type = "tarball"; inherit url; }}
          // (if locked ? narHash then {{ narHash = locked.narHash; }} else {{}});
      in (builtins.fetchTree args) // (if locked ? rev then {{ rev = locked.rev; shortRev = builtins.substring 0 7 locked.rev; }} else {{}})
    else if t == "sourcehut" then
      let
        host = locked.host or "git.sr.ht";
        rev = locked.rev or (locked.ref or "HEAD");
        url = "https://${{host}}/${{locked.owner}}/${{locked.repo}}/archive/${{rev}}.tar.gz";
        args = {{ type = "tarball"; inherit url; }}
          // (if locked ? narHash then {{ narHash = locked.narHash; }} else {{}});
      in (builtins.fetchTree args) // (if locked ? rev then {{ rev = locked.rev; shortRev = builtins.substring 0 7 locked.rev; }} else {{}})
    else if t == "git" || t == "hg" || t == "tarball" || t == "file" then
      builtins.fetchTree locked
    else if t == "path" then
      {{ outPath = builtins.path {{ path = locked.path; }}; narHash = locked.narHash or ""; lastModified = locked.lastModified or 0; }}
    else throw "unsupported locked input type: ${{t}}";
  __resolveRef = cur: ref:
    if builtins.isString ref then ref
    else builtins.foldl' (nodeName: step:
      let
        node = __lock.nodes.${{nodeName}};
        next = node.inputs.${{step}};
      in __resolveRef nodeName next
    ) __lock.root ref;
  __evalNode = nodeName:
    if nodeName == __lock.root then __self_node
    else let
      node = __lock.nodes.${{nodeName}};
      isFlake = node.flake or true;
      locked = node.locked;
      src = __fetchLocked locked;
      inputs = builtins.mapAttrs (inName: inRef: __evalNode (__resolveRef nodeName inRef)) (node.inputs or {{}});
    in if isFlake then
      let
        f = import (builtins.toPath ((toString src.outPath) + (if locked ? dir then "/" + locked.dir else "") + "/flake.nix"));
        __out = f.outputs (inputs // {{ self = __this; }});
        __this = src // {{
          inherit inputs;
          outputs = __out;
          sourceInfo = src;
          _type = "flake";
        }};
      in __this
    else src // {{ sourceInfo = src; }};
  __rootInputs = builtins.mapAttrs (inName: inRef: __evalNode (__resolveRef __lock.root inRef)) (__lock.nodes.${{__lock.root}}.inputs or {{}});
  __self_outputs = __flake.outputs (__rootInputs // {{ self = __self_node; }});
  __self_node = __src // {{
    inputs = __rootInputs;
    outputs = __self_outputs;
    sourceInfo = __src;
    _type = "flake";
  }};
  outputs = __self_outputs;
in
{tail_expr}"#
    );
    Ok(expr)
}

/// Emit `let rec`-compatible Nix bindings for every node in a parsed `flake.lock`.
fn build_lock_nodes_nix(lock: &LockFile) -> Result<String, FlakeError> {
    let mut lines = Vec::new();
    for (name, node) in &lock.nodes {
        let ident = format!("__node_{}", sanitize_ident(name));
        let mut input_entries = BTreeMap::new();
        for in_name in node.inputs.keys() {
            if let Some(target) = lock.resolve_input(name, in_name) {
                input_entries.insert(in_name.clone(), format!("__node_{}", sanitize_ident(&target)));
            }
        }
        let inputs_nix = format!(
            "{{ {} }}",
            input_entries
                .iter()
                .map(|(k, v)| format!("{} = {v};", nix_quote(k)))
                .collect::<Vec<_>>()
                .join(" ")
        );

        if name == &lock.root {
            lines.push(format!("{ident} = {{ inputs = {inputs_nix}; }};"));
        } else {
            let fetch = lock.to_nix_fetch_expr(name)?;
            let is_flake = node.flake.unwrap_or(true);
            let sub = node
                .locked
                .as_ref()
                .and_then(|l| l.dir.as_deref())
                .map(|d| format!(" + \"/{d}\""))
                .unwrap_or_default();
            if is_flake && sub.is_empty() {
                lines.push(format!(
                    "{ident} = __mkNode {{ src = {fetch}; isFlake = true; inputs = {inputs_nix}; }};"
                ));
            } else if is_flake {
                lines.push(format!(
                    r#"{ident} = let __s = {fetch}; __f = import (builtins.toPath ((toString __s.outPath){sub} + "/flake.nix")); __o = __f.outputs ({inputs_nix} // {{ self = {ident}; }}); in __s // {{ inputs = {inputs_nix}; outputs = __o; sourceInfo = __s; _type = "flake"; }};"#
                ));
            } else {
                lines.push(format!(
                    "{ident} = __mkNode {{ src = {fetch}; isFlake = false; inputs = {inputs_nix}; }};"
                ));
            }
        }
    }
    Ok(lines.join("\n  "))
}

fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Produce a JSON expression evaluating a local flake's `description` and `flake.lock` metadata.
pub fn local_metadata_json(src: &FlakeSource) -> serde_json::Value {
    let lock_json = src
        .lock
        .as_ref()
        .map(|l| l.metadata_json())
        .unwrap_or_else(|| serde_json::json!(null));
    serde_json::json!({
        "root": src.root_dir.as_ref().map(|p| p.display().to_string()),
        "dir": src.subdir,
        "hasLock": src.lock.is_some(),
        "lock": lock_json,
    })
}

/// Canonicalize a local flake path relative to `cwd` if it is relative.
pub fn resolve_local_path(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}
