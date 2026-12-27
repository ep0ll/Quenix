use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::FlakeError;
use crate::ref_parser::{forge_tarball_url, nix_quote};

/// Representation of a `flake.lock` file (versions 5, 6, and 7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockFile {
    pub version: u64,
    pub root: String,
    pub nodes: BTreeMap<String, LockNode>,
}

/// A single node in `flake.lock`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LockNode {
    #[serde(default)]
    pub inputs: BTreeMap<String, InputRef>,
    #[serde(default)]
    pub locked: Option<LockedSpec>,
    #[serde(default)]
    pub original: Option<OriginalSpec>,
    #[serde(default)]
    pub flake: Option<bool>,
}

/// An input edge in `flake.lock`: either a direct node name or a `follows` path.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputRef {
    Direct(String),
    Follows(Vec<String>),
}

/// The `locked` object of a `flake.lock` node.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockedSpec {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
    #[serde(default)]
    pub nar_hash: Option<String>,
    #[serde(default)]
    pub last_modified: Option<u64>,
    #[serde(default)]
    pub rev_count: Option<u64>,
    #[serde(default)]
    pub submodules: Option<bool>,
    #[serde(default)]
    pub shallow: Option<bool>,
    #[serde(default)]
    pub all_refs: Option<bool>,
}

/// The `original` object of a `flake.lock` node.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginalSpec {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
}

impl LockFile {
    pub fn parse(json_str: &str) -> Result<Self, FlakeError> {
        let lock: Self = serde_json::from_str(json_str)
            .map_err(|e| FlakeError::LockParse(format!("invalid flake.lock JSON: {e}")))?;
        if lock.version < 5 || lock.version > 7 {
            return Err(FlakeError::LockParse(format!(
                "unsupported flake.lock version {} (supported: 5..=7)",
                lock.version
            )));
        }
        if !lock.nodes.contains_key(&lock.root) {
            return Err(FlakeError::LockParse(format!(
                "flake.lock root node '{}' missing from nodes map",
                lock.root
            )));
        }
        // Validate any `narHash` fields using `nix_compat::nixhash::NixHash`.
        for (name, node) in &lock.nodes {
            if let Some(locked) = &node.locked {
                if let Some(nar_hash) = &locked.nar_hash {
                    if !nar_hash.is_empty() {
                        nix_compat::nixhash::NixHash::from_str(nar_hash, None).map_err(|e| {
                            FlakeError::LockParse(format!(
                                "invalid narHash '{nar_hash}' on lock node '{name}': {e}"
                            ))
                        })?;
                    }
                }
            }
        }
        Ok(lock)
    }

    pub fn to_pretty_json(&self) -> Result<String, FlakeError> {
        serde_json::to_string_pretty(self)
            .map_err(|e| FlakeError::LockParse(format!("failed to serialize flake.lock: {e}")))
    }

    /// Resolve a direct or `follows` input reference relative to `from_node`, with cycle detection.
    pub fn resolve_input(&self, from_node: &str, input_name: &str) -> Option<String> {
        let node = self.nodes.get(from_node)?;
        let input_ref = node.inputs.get(input_name)?;
        let mut visited = HashSet::new();
        self.resolve_ref(from_node, input_ref, &mut visited)
    }

    fn resolve_ref(
        &self,
        _current_node: &str,
        input_ref: &InputRef,
        visited: &mut HashSet<String>,
    ) -> Option<String> {
        match input_ref {
            InputRef::Direct(target) => Some(target.clone()),
            InputRef::Follows(path) => {
                if path.is_empty() {
                    return Some(self.root.clone());
                }
                let mut cur = self.root.clone();
                for step in path {
                    let key = format!("{cur}::{step}");
                    if !visited.insert(key) {
                        return None;
                    }
                    let node = self.nodes.get(&cur)?;
                    let next_ref = node.inputs.get(step)?;
                    cur = match next_ref {
                        InputRef::Direct(target) => target.clone(),
                        InputRef::Follows(_) => self.resolve_ref(&cur, next_ref, visited)?,
                    };
                }
                Some(cur)
            }
        }
    }

    /// Lower a locked node's source specification to a Nix expression that evaluates to an
    /// attrset compatible with `fetchTree` (plus `sourceInfo` fields).
    ///
    /// Forge-specific locked specs (`github`, `gitlab`, `sourcehut`) are lowered to
    /// immutable `tarball` archive URLs so they work with `quenix-eval-client`'s `fetchTree`.
    pub fn to_nix_fetch_expr(&self, node_name: &str) -> Result<String, FlakeError> {
        let node = self
            .nodes
            .get(node_name)
            .ok_or_else(|| FlakeError::LockParse(format!("missing lock node '{node_name}'")))?;
        let locked = node.locked.as_ref().ok_or_else(|| {
            FlakeError::LockParse(format!("lock node '{node_name}' has no 'locked' spec"))
        })?;

        locked_spec_to_nix_expr(locked)
    }

    /// Render a structured JSON summary for `quenix-eval flake metadata`.
    pub fn metadata_json(&self) -> serde_json::Value {
        let mut inputs = serde_json::Map::new();
        if let Some(root) = self.nodes.get(&self.root) {
            for name in root.inputs.keys() {
                if let Some(target) = self.resolve_input(&self.root, name) {
                    if let Some(n) = self.nodes.get(&target) {
                        inputs.insert(
                            name.clone(),
                            json!({
                                "node": target,
                                "flake": n.flake.unwrap_or(true),
                                "locked": n.locked,
                                "original": n.original,
                            }),
                        );
                    }
                }
            }
        }
        json!({
            "version": self.version,
            "root": self.root,
            "nodeCount": self.nodes.len(),
            "inputs": inputs,
        })
    }
}

/// Convert a [`LockedSpec`] into a Nix expression producing the fetched source tree attrset.
pub fn locked_spec_to_nix_expr(locked: &LockedSpec) -> Result<String, FlakeError> {
    let mut attrs = Vec::new();
    match locked.kind.as_str() {
        "github" | "gitlab" | "sourcehut" => {
            let owner = locked
                .owner
                .as_deref()
                .ok_or_else(|| FlakeError::LockParse(format!("{} lock missing owner", locked.kind)))?;
            let repo = locked
                .repo
                .as_deref()
                .ok_or_else(|| FlakeError::LockParse(format!("{} lock missing repo", locked.kind)))?;
            let target = locked.rev.as_deref().or(locked.r#ref.as_deref());
            let url = forge_tarball_url(&locked.kind, owner, repo, locked.host.as_deref(), target);
            attrs.push("type = \"tarball\"".to_string());
            attrs.push(format!("url = {}", nix_quote(&url)));
        }
        "git" => {
            let url = locked
                .url
                .as_deref()
                .ok_or_else(|| FlakeError::LockParse("git lock missing url".to_string()))?;
            attrs.push("type = \"git\"".to_string());
            attrs.push(format!("url = {}", nix_quote(url)));
            if let Some(r) = &locked.r#ref {
                attrs.push(format!("ref = {}", nix_quote(r)));
            }
            if let Some(r) = &locked.rev {
                attrs.push(format!("rev = {}", nix_quote(r)));
            }
            if locked.submodules.unwrap_or(false) {
                attrs.push("submodules = true".to_string());
            }
            if locked.shallow.unwrap_or(false) {
                attrs.push("shallow = true".to_string());
            }
            if locked.all_refs.unwrap_or(false) {
                attrs.push("allRefs = true".to_string());
            }
        }
        "hg" => {
            let url = locked
                .url
                .as_deref()
                .ok_or_else(|| FlakeError::LockParse("hg lock missing url".to_string()))?;
            attrs.push("type = \"hg\"".to_string());
            attrs.push(format!("url = {}", nix_quote(url)));
            if let Some(r) = &locked.r#ref {
                attrs.push(format!("ref = {}", nix_quote(r)));
            }
            if let Some(r) = &locked.rev {
                attrs.push(format!("rev = {}", nix_quote(r)));
            }
        }
        "tarball" => {
            let url = locked
                .url
                .as_deref()
                .ok_or_else(|| FlakeError::LockParse("tarball lock missing url".to_string()))?;
            attrs.push("type = \"tarball\"".to_string());
            attrs.push(format!("url = {}", nix_quote(url)));
        }
        "file" => {
            let url = locked
                .url
                .as_deref()
                .ok_or_else(|| FlakeError::LockParse("file lock missing url".to_string()))?;
            attrs.push("type = \"file\"".to_string());
            attrs.push(format!("url = {}", nix_quote(url)));
        }
        "path" => {
            let path = locked
                .path
                .as_deref()
                .ok_or_else(|| FlakeError::LockParse("path lock missing path".to_string()))?;
            let escaped = nix_quote(path);
            let nar = locked.nar_hash.as_deref().unwrap_or("");
            let lm = locked.last_modified.unwrap_or(0);
            let rc = locked.rev_count.unwrap_or(0);
            return Ok(format!(
                "{{ outPath = builtins.path {{ path = {escaped}; }}; narHash = {}; lastModified = {lm}; revCount = {rc}; }}",
                nix_quote(nar)
            ));
        }
        other => {
            return Err(FlakeError::UnsupportedRef(format!(
                "unsupported locked input type '{other}'"
            )));
        }
    }

    if let Some(h) = &locked.nar_hash {
        attrs.push(format!("narHash = {}", nix_quote(h)));
    }
    let fetch_expr = format!("builtins.fetchTree {{ {}; }}", attrs.join("; "));

    let mut meta = Vec::new();
    if let Some(rev) = &locked.rev {
        meta.push(format!("rev = {}", nix_quote(rev)));
        let short = &rev[..rev.len().min(7)];
        meta.push(format!("shortRev = {}", nix_quote(short)));
    }
    if let Some(lm) = locked.last_modified {
        meta.push(format!("lastModified = {lm}"));
    }
    if let Some(rc) = locked.rev_count {
        meta.push(format!("revCount = {rc}"));
    }
    if let Some(nar) = &locked.nar_hash {
        meta.push(format!("narHash = {}", nix_quote(nar)));
    }

    if meta.is_empty() {
        Ok(fetch_expr)
    } else {
        Ok(format!("({fetch_expr}) // {{ {}; }}", meta.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_direct_and_follows_inputs() {
        let json = r#"{
            "version": 7,
            "root": "root",
            "nodes": {
                "root": {
                    "inputs": {
                        "nixpkgs": "nixpkgs",
                        "utils": "utils"
                    }
                },
                "nixpkgs": {
                    "locked": {
                        "type": "github",
                        "owner": "NixOS",
                        "repo": "nixpkgs",
                        "rev": "0123456789abcdef",
                        "narHash": "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
                    }
                },
                "utils": {
                    "inputs": {
                        "nixpkgs": ["nixpkgs"]
                    },
                    "locked": {
                        "type": "github",
                        "owner": "numtide",
                        "repo": "flake-utils",
                        "rev": "fedcba9876543210"
                    }
                }
            }
        }"#;
        let lock = LockFile::parse(json).unwrap();
        assert_eq!(
            lock.resolve_input("root", "nixpkgs").as_deref(),
            Some("nixpkgs")
        );
        assert_eq!(
            lock.resolve_input("utils", "nixpkgs").as_deref(),
            Some("nixpkgs")
        );
        let expr = lock.to_nix_fetch_expr("nixpkgs").unwrap();
        assert!(expr.contains("type = \"tarball\""));
        assert!(expr.contains("tarball/0123456789abcdef"));
        assert!(expr.contains("shortRev = \"0123456\""));
    }
}
