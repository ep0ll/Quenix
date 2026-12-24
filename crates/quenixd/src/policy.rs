//! `SourcePolicy` evaluation, `allowed_roots` containment, and URL credential redaction.

use std::path::{Path, PathBuf};

use quenix_proto::common::v1::{
    MatchType, PolicyAction, PolicyKind, PolicySelector, SourcePolicy,
};
use regex::Regex;
use tonic::Status;
use url::Url;

/// Strip usernames and passwords from URLs before returning them in error details.
pub fn redact_url(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(mut u) => {
            if !u.username().is_empty() || u.password().is_some() {
                let _ = u.set_username("");
                let _ = u.set_password(None);
            }
            u.to_string()
        }
        Err(_) => raw.to_string(),
    }
}

/// Result of evaluating a session's `SourcePolicy` rules.
#[derive(Debug, Clone)]
pub enum PolicyDecision {
    Allow,
    Convert { new_identifier: String },
    Deny { reason: String },
}

/// Evaluate all `SourcePolicy` rules for a given `(kind, identifier)`.
/// First matching rule wins; if no rule matches, defaults to `Allow`.
pub fn evaluate_policy(
    policies: &[SourcePolicy],
    kind: PolicyKind,
    identifier: &str,
) -> PolicyDecision {
    for policy in policies {
        for rule in &policy.rules {
            let Some(selector) = &rule.selector else {
                continue;
            };
            if !matches_selector(selector, kind, identifier) {
                continue;
            }
            match PolicyAction::try_from(rule.action).unwrap_or(PolicyAction::Unspecified) {
                PolicyAction::Allow => return PolicyDecision::Allow,
                PolicyAction::Deny => {
                    return PolicyDecision::Deny {
                        reason: format!(
                            "blocked by SourcePolicy rule for {} {}",
                            kind.as_str_name(),
                            redact_url(identifier)
                        ),
                    };
                }
                PolicyAction::Convert => {
                    if let Some(update) = &rule.update {
                        if !update.identifier.is_empty() {
                            return PolicyDecision::Convert {
                                new_identifier: update.identifier.clone(),
                            };
                        }
                    }
                    return PolicyDecision::Allow;
                }
                PolicyAction::Unspecified => {}
            }
        }
    }
    PolicyDecision::Allow
}

fn matches_selector(selector: &PolicySelector, kind: PolicyKind, identifier: &str) -> bool {
    let sel_kind = PolicyKind::try_from(selector.kind).unwrap_or(PolicyKind::Unspecified);
    if sel_kind != PolicyKind::Unspecified && sel_kind != kind {
        return false;
    }

    match MatchType::try_from(selector.match_type).unwrap_or(MatchType::Wildcard) {
        MatchType::Exact => identifier == selector.identifier,
        MatchType::Regex => Regex::new(&selector.identifier)
            .map(|re| re.is_match(identifier))
            .unwrap_or(false),
        MatchType::Wildcard => wildcard_match(&selector.identifier, identifier),
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let escaped = regex::escape(pattern).replace("\\*", ".*").replace("\\?", ".");
    Regex::new(&format!("^{escaped}$"))
        .map(|re| re.is_match(text))
        .unwrap_or(false)
}

/// Lexically normalize `.` and `..` components without touching the host filesystem.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Ensure `path` is inside one of `allowed_roots` (when `allowed_roots` is non-empty).
/// Lexically normalizes `.` / `..` first so traversal like `/allowed/../etc/passwd`
/// is always rejected.
pub fn check_allowed_roots(
    path: &Path,
    allowed_roots: &[PathBuf],
    store_dir: &str,
) -> Result<(), Status> {
    if allowed_roots.is_empty() {
        return Ok(());
    }
    let normalized = normalize_lexical(path);
    if normalized.starts_with(store_dir) {
        return Ok(());
    }
    if allowed_roots
        .iter()
        .any(|root| normalized.starts_with(normalize_lexical(root)))
    {
        return Ok(());
    }
    Err(crate::errors::path_out_of_bounds(
        path.as_os_str().to_string_lossy().as_bytes(),
        format!("path {} is outside session allowed_roots", path.display()),
    ))
}
