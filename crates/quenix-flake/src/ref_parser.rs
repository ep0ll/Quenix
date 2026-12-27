use std::path::PathBuf;
use std::str::FromStr;

use nix_compat::flakeref::FlakeRef;
use url::Url;

use crate::FlakeError;

/// A parsed Nix installable of the form `<flakeref>[#<attrpath>]`.
#[derive(Debug, Clone)]
pub struct Installable {
    pub raw: String,
    pub flake_ref: ParsedFlakeRef,
    pub attr_path: Vec<String>,
}

/// Wrapper around [`nix_compat::flakeref::FlakeRef`] with support for bare local paths,
/// `?dir=<subdir>`, registry shorthand (e.g. `nixpkgs`), and lowering to Nix fetch expressions.
#[derive(Debug, Clone)]
pub struct ParsedFlakeRef {
    pub raw: String,
    pub dir: Option<String>,
    pub kind: ParsedFlakeKind,
}

#[derive(Debug, Clone)]
pub enum ParsedFlakeKind {
    LocalPath {
        path: PathBuf,
        rev: Option<String>,
        nar_hash: Option<String>,
        rev_count: Option<u64>,
        last_modified: Option<u64>,
    },
    Git {
        url: String,
        r#ref: Option<String>,
        rev: Option<String>,
        submodules: bool,
        shallow: bool,
        all_refs: bool,
    },
    Hg {
        url: String,
        r#ref: Option<String>,
        rev: Option<String>,
    },
    GitHub {
        owner: String,
        repo: String,
        host: Option<String>,
        r#ref: Option<String>,
        rev: Option<String>,
    },
    GitLab {
        owner: String,
        repo: String,
        host: Option<String>,
        r#ref: Option<String>,
        rev: Option<String>,
    },
    SourceHut {
        owner: String,
        repo: String,
        host: Option<String>,
        r#ref: Option<String>,
        rev: Option<String>,
    },
    Tarball {
        url: String,
        nar_hash: Option<String>,
    },
    File {
        url: String,
        nar_hash: Option<String>,
    },
    Indirect {
        id: String,
        r#ref: Option<String>,
        rev: Option<String>,
    },
}

/// Return true if `s` looks like a flake installable rather than a plain package attribute name.
pub fn looks_like_installable(s: &str) -> bool {
    s.contains('#')
        || s.contains(':')
        || s.starts_with('.')
        || s.starts_with('/')
        || s.starts_with('~')
}

impl Installable {
    pub fn parse(input: &str) -> Result<Self, FlakeError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(FlakeError::InvalidRef("empty installable".to_string()));
        }

        let (ref_part, frag_part) = match trimmed.split_once('#') {
            Some((r, f)) => (r, Some(f)),
            None => (trimmed, None),
        };

        let effective_ref = if ref_part.is_empty() { "." } else { ref_part };
        let flake_ref = ParsedFlakeRef::parse(effective_ref)?;
        let attr_path = match frag_part {
            Some(f) if !f.is_empty() => parse_attr_path(f),
            _ => Vec::new(),
        };

        Ok(Self {
            raw: trimmed.to_string(),
            flake_ref,
            attr_path,
        })
    }
}

/// Parse a Nix attribute fragment like `packages.aarch64-darwin.hello` or `"foo.bar".baz`.
pub fn parse_attr_path(fragment: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;

    for ch in fragment.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '.' if !in_quotes => {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

impl ParsedFlakeRef {
    pub fn parse(input: &str) -> Result<Self, FlakeError> {
        let raw = input.trim().to_string();
        if raw.is_empty() {
            return Err(FlakeError::InvalidRef("empty flake reference".to_string()));
        }

        // Handle bare local paths: `.`, `..`, `./foo`, `../foo`, `/abs/path`.
        if raw == "."
            || raw == ".."
            || raw.starts_with("./")
            || raw.starts_with("../")
            || raw.starts_with('/')
        {
            let (path_str, dir) = split_query_dir(&raw);
            let path = PathBuf::from(path_str);
            return Ok(Self {
                raw,
                dir,
                kind: ParsedFlakeKind::LocalPath {
                    path,
                    rev: None,
                    nar_hash: None,
                    rev_count: None,
                    last_modified: None,
                },
            });
        }

        // Handle Mercurial URLs explicitly (`nix-compat` does not parse `hg+...` in FromStr).
        if let Some(rest) = raw.strip_prefix("hg+") {
            let url = Url::parse(rest)
                .map_err(|e| FlakeError::InvalidRef(format!("invalid hg URL '{raw}': {e}")))?;
            let dir = url.query_pairs().find(|(k, _)| k == "dir").map(|(_, v)| v.to_string());
            let r#ref = url.query_pairs().find(|(k, _)| k == "ref").map(|(_, v)| v.to_string());
            let rev = url.query_pairs().find(|(k, _)| k == "rev").map(|(_, v)| v.to_string());
            let mut clean = url.clone();
            clean.set_query(None);
            return Ok(Self {
                raw,
                dir,
                kind: ParsedFlakeKind::Hg {
                    url: clean.to_string(),
                    r#ref,
                    rev,
                },
            });
        }

        // Handle bare registry IDs like `nixpkgs` or `nixpkgs/nixos-unstable`.
        if !raw.contains(':') {
            let (id_and_ref, dir) = split_query_dir(&raw);
            let mut iter = id_and_ref.splitn(2, '/');
            let id = iter.next().unwrap_or(id_and_ref).to_string();
            let r#ref = iter.next().map(ToString::to_string);
            return Ok(Self {
                raw,
                dir,
                kind: ParsedFlakeKind::Indirect { id, r#ref, rev: None },
            });
        }

        // Extract optional `?dir=...` before delegating to `nix_compat::flakeref::FlakeRef`.
        let dir = extract_dir_param(&raw);
        let parsed = FlakeRef::from_str(&raw)
            .map_err(|e| FlakeError::InvalidRef(format!("failed to parse '{raw}': {e}")))?;

        let kind = match parsed {
            FlakeRef::Path {
                path,
                rev,
                nar_hash,
                rev_count,
                last_modified,
            } => ParsedFlakeKind::LocalPath {
                path,
                rev,
                nar_hash,
                rev_count,
                last_modified,
            },
            FlakeRef::Git {
                url,
                r#ref,
                rev,
                submodules,
                shallow,
                all_refs,
                ..
            } => {
                let mut clean = url.clone();
                clean.set_query(None);
                ParsedFlakeKind::Git {
                    url: clean.to_string(),
                    r#ref,
                    rev,
                    submodules,
                    shallow,
                    all_refs,
                }
            }
            FlakeRef::GitHub {
                owner,
                repo,
                host,
                r#ref,
                rev,
                ..
            } => ParsedFlakeKind::GitHub {
                owner,
                repo,
                host,
                r#ref,
                rev,
            },
            FlakeRef::GitLab {
                owner,
                repo,
                host,
                r#ref,
                rev,
                ..
            } => ParsedFlakeKind::GitLab {
                owner,
                repo,
                host,
                r#ref,
                rev,
            },
            FlakeRef::SourceHut {
                owner,
                repo,
                host,
                r#ref,
                rev,
                ..
            } => ParsedFlakeKind::SourceHut {
                owner,
                repo,
                host,
                r#ref,
                rev,
            },
            FlakeRef::Tarball { url, nar_hash, .. } => {
                let mut clean = url.clone();
                clean.set_query(None);
                ParsedFlakeKind::Tarball {
                    url: clean.to_string(),
                    nar_hash,
                }
            }
            FlakeRef::File { url, nar_hash, .. } => {
                let mut clean = url.clone();
                clean.set_query(None);
                ParsedFlakeKind::File {
                    url: clean.to_string(),
                    nar_hash,
                }
            }
            FlakeRef::Indirect { id, r#ref, rev } => ParsedFlakeKind::Indirect { id, r#ref, rev },
            FlakeRef::Mercurial { r#ref, rev } => ParsedFlakeKind::Hg {
                url: String::new(),
                r#ref,
                rev,
            },
            other => {
                return Err(FlakeError::UnsupportedRef(format!(
                    "unsupported flake reference variant: {other:?}"
                )));
            }
        };

        Ok(Self { raw, dir, kind })
    }

    /// Return the local directory path if this flake ref points to the local filesystem.
    pub fn local_dir(&self) -> Option<PathBuf> {
        match &self.kind {
            ParsedFlakeKind::LocalPath { path, .. } => {
                if let Some(dir) = &self.dir {
                    Some(path.join(dir))
                } else {
                    Some(path.clone())
                }
            }
            _ => None,
        }
    }

    /// Return the root directory path (without `?dir=`) if this is a local flake.
    pub fn local_root(&self) -> Option<PathBuf> {
        match &self.kind {
            ParsedFlakeKind::LocalPath { path, .. } => Some(path.clone()),
            _ => None,
        }
    }

    /// Lower this flake reference to a Nix expression that fetches/loads its source tree
    /// using the builtins implemented in `quenix-eval-client`.
    pub fn to_nix_fetch_expr(&self) -> Result<String, FlakeError> {
        let base = match &self.kind {
            ParsedFlakeKind::LocalPath { path, .. } => {
                let abs = path.display().to_string();
                let escaped = nix_escape_str(&abs);
                format!(
                    "{{ outPath = builtins.path {{ path = {escaped}; }}; narHash = \"\"; lastModified = 0; }}"
                )
            }
            ParsedFlakeKind::Git {
                url,
                r#ref,
                rev,
                submodules,
                shallow,
                all_refs,
            } => {
                let mut attrs = vec![
                    "type = \"git\"".to_string(),
                    format!("url = {}", nix_quote(url)),
                ];
                if let Some(r) = r#ref {
                    attrs.push(format!("ref = {}", nix_quote(r)));
                }
                if let Some(r) = rev {
                    attrs.push(format!("rev = {}", nix_quote(r)));
                }
                if *submodules {
                    attrs.push("submodules = true".to_string());
                }
                if *shallow {
                    attrs.push("shallow = true".to_string());
                }
                if *all_refs {
                    attrs.push("allRefs = true".to_string());
                }
                format!("builtins.fetchTree {{ {}; }}", attrs.join("; "))
            }
            ParsedFlakeKind::Hg { url, r#ref, rev } => {
                let mut attrs = vec![
                    "type = \"hg\"".to_string(),
                    format!("url = {}", nix_quote(url)),
                ];
                if let Some(r) = r#ref {
                    attrs.push(format!("ref = {}", nix_quote(r)));
                }
                if let Some(r) = rev {
                    attrs.push(format!("rev = {}", nix_quote(r)));
                }
                format!("builtins.fetchTree {{ {}; }}", attrs.join("; "))
            }
            ParsedFlakeKind::GitHub {
                owner,
                repo,
                host,
                r#ref,
                rev,
            } => {
                let url = forge_tarball_url("github", owner, repo, host.as_deref(), rev.as_deref().or(r#ref.as_deref()));
                format!(
                    "builtins.fetchTree {{ type = \"tarball\"; url = {}; }}",
                    nix_quote(&url)
                )
            }
            ParsedFlakeKind::GitLab {
                owner,
                repo,
                host,
                r#ref,
                rev,
            } => {
                let url = forge_tarball_url("gitlab", owner, repo, host.as_deref(), rev.as_deref().or(r#ref.as_deref()));
                format!(
                    "builtins.fetchTree {{ type = \"tarball\"; url = {}; }}",
                    nix_quote(&url)
                )
            }
            ParsedFlakeKind::SourceHut {
                owner,
                repo,
                host,
                r#ref,
                rev,
            } => {
                let url = forge_tarball_url("sourcehut", owner, repo, host.as_deref(), rev.as_deref().or(r#ref.as_deref()));
                format!(
                    "builtins.fetchTree {{ type = \"tarball\"; url = {}; }}",
                    nix_quote(&url)
                )
            }
            ParsedFlakeKind::Tarball { url, nar_hash } => {
                let mut attrs = vec![
                    "type = \"tarball\"".to_string(),
                    format!("url = {}", nix_quote(url)),
                ];
                if let Some(h) = nar_hash {
                    attrs.push(format!("narHash = {}", nix_quote(h)));
                }
                format!("builtins.fetchTree {{ {}; }}", attrs.join("; "))
            }
            ParsedFlakeKind::File { url, nar_hash } => {
                let mut attrs = vec![
                    "type = \"file\"".to_string(),
                    format!("url = {}", nix_quote(url)),
                ];
                if let Some(h) = nar_hash {
                    attrs.push(format!("narHash = {}", nix_quote(h)));
                }
                format!("builtins.fetchTree {{ {}; }}", attrs.join("; "))
            }
            ParsedFlakeKind::Indirect { id, r#ref, rev } => {
                // Default registry mapping for common flakes.
                let url = match id.as_str() {
                    "nixpkgs" => {
                        let target = rev
                            .as_deref()
                            .or(r#ref.as_deref())
                            .unwrap_or("nixpkgs-unstable");
                        format!("https://github.com/NixOS/nixpkgs/archive/{target}.tar.gz")
                    }
                    "home-manager" => {
                        let target = rev.as_deref().or(r#ref.as_deref()).unwrap_or("master");
                        format!(
                            "https://github.com/nix-community/home-manager/archive/{target}.tar.gz"
                        )
                    }
                    "flake-utils" => {
                        let target = rev.as_deref().or(r#ref.as_deref()).unwrap_or("main");
                        format!("https://github.com/numtide/flake-utils/archive/{target}.tar.gz")
                    }
                    other => {
                        return Err(FlakeError::UnsupportedRef(format!(
                            "unknown indirect flake registry id '{other}'"
                        )));
                    }
                };
                format!(
                    "builtins.fetchTree {{ type = \"tarball\"; url = {}; }}",
                    nix_quote(&url)
                )
            }
        };
        Ok(base)
    }
}

fn split_query_dir(raw: &str) -> (&str, Option<String>) {
    let Some((path, query)) = raw.split_once('?') else {
        return (raw, None);
    };
    let dir = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "dir")
        .map(|(_, v)| v.to_string());
    (path, dir)
}

fn extract_dir_param(raw: &str) -> Option<String> {
    let (_, query) = raw.split_once('?')?;
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "dir")
        .map(|(_, v)| v.to_string())
}

pub(crate) fn nix_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' => out.push_str("\\$"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) fn nix_escape_str(s: &str) -> String {
    nix_quote(s)
}

pub(crate) fn forge_tarball_url(
    forge: &str,
    owner: &str,
    repo: &str,
    host: Option<&str>,
    target: Option<&str>,
) -> String {
    let target = target.unwrap_or("HEAD");
    match forge {
        "github" => {
            let h = host.unwrap_or("github.com");
            if h == "github.com" {
                format!("https://api.github.com/repos/{owner}/{repo}/tarball/{target}")
            } else {
                format!("https://{h}/api/v3/repos/{owner}/{repo}/tarball/{target}")
            }
        }
        "gitlab" => {
            let h = host.unwrap_or("gitlab.com");
            format!(
                "https://{h}/api/v4/projects/{owner}%2F{repo}/repository/archive.tar.gz?sha={target}"
            )
        }
        "sourcehut" => {
            let h = host.unwrap_or("git.sr.ht");
            format!("https://{h}/{owner}/{repo}/archive/{target}.tar.gz")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_installable_variants() {
        let i = Installable::parse(".#hello").unwrap();
        assert_eq!(i.attr_path, vec!["hello"]);
        assert!(matches!(i.flake_ref.kind, ParsedFlakeKind::LocalPath { .. }));

        let i = Installable::parse("github:NixOS/nixpkgs/nixos-24.11#jq").unwrap();
        assert_eq!(i.attr_path, vec!["jq"]);
        assert!(matches!(i.flake_ref.kind, ParsedFlakeKind::GitHub { .. }));

        let i = Installable::parse("path:/tmp/myflake?dir=sub#packages.aarch64-darwin.app").unwrap();
        assert_eq!(i.flake_ref.dir.as_deref(), Some("sub"));
        assert_eq!(i.attr_path, vec!["packages", "aarch64-darwin", "app"]);
    }

    #[test]
    fn parse_quoted_attr_path() {
        assert_eq!(
            parse_attr_path("packages.\"x86_64-linux\".\"my.pkg\""),
            vec!["packages", "x86_64-linux", "my.pkg"]
        );
    }
}
