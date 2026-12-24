//! Central `SourcePolicy` engine (modeled on BuildKit's `sourcepolicy`).
//!
//! Evaluates `ALLOW`, `DENY`, and `CONVERT` rules before every non-sandboxed
//! daemon operation and redacts credentials from identifiers in errors/logs.

use quenix_proto::common::v1::{
    MatchType, PolicyAction, PolicyKind, PolicyRule, SourcePolicy,
};
use regex::Regex;
use tonic::Status;
use url::Url;

/// Result of evaluating all session `SourcePolicy` rules against an operation.
#[derive(Debug, Clone)]
pub enum PolicyDecision {
    Allow,
    Convert { new_identifier: String },
    Deny { reason: String },
}

/// Drops potentially sensitive username and password from URLs before returning
/// errors or emitting logs (mirrors `snix_build_glue::fetchers::redact_url`).
pub fn redact_identifier(raw: &str) -> String {
    if let Ok(mut url) = Url::parse(raw)
        && (!url.username().is_empty() || url.password().is_some())
    {
        if !url.username().is_empty() {
            let _ = url.set_username("redacted");
        }
        if url.password().is_some() {
            let _ = url.set_password(Some("redacted"));
        }
        return url.to_string();
    }
    raw.to_string()
}

fn matches_pattern(match_type: i32, pattern: &str, value: &str) -> bool {
    match MatchType::try_from(match_type).unwrap_or(MatchType::Wildcard) {
        MatchType::Exact => pattern == value,
        MatchType::Regex => Regex::new(pattern)
            .map(|re| re.is_match(value))
            .unwrap_or(false),
        MatchType::Wildcard => {
            if pattern == "*" || pattern == value {
                return true;
            }
            if let Some(prefix) = pattern.strip_suffix('*') {
                return value.starts_with(prefix);
            }
            value.contains(pattern)
        }
    }
}

fn evaluate_rule(rule: &PolicyRule, kind: PolicyKind, identifier: &str) -> Option<PolicyDecision> {
    let sel = rule.selector.as_ref()?;
    let rule_kind = PolicyKind::try_from(sel.kind).unwrap_or(PolicyKind::Unspecified);
    if rule_kind != PolicyKind::Unspecified && rule_kind != kind {
        return None;
    }
    if !matches_pattern(sel.match_type, &sel.identifier, identifier) {
        return None;
    }

    match PolicyAction::try_from(rule.action).unwrap_or(PolicyAction::Unspecified) {
        PolicyAction::Allow => Some(PolicyDecision::Allow),
        PolicyAction::Deny => Some(PolicyDecision::Deny {
            reason: format!(
                "blocked by policy rule matching '{}' for {:?}",
                redact_identifier(&sel.identifier),
                kind
            ),
        }),
        PolicyAction::Convert => {
            let update = rule.update.as_ref()?;
            Some(PolicyDecision::Convert {
                new_identifier: update.identifier.clone(),
            })
        }
        PolicyAction::Unspecified => None,
    }
}

/// Evaluates `policies` in order; returns the first matching decision or `Allow`.
pub fn check_policy(
    policies: &[SourcePolicy],
    kind: PolicyKind,
    identifier: &str,
) -> Result<String, Status> {
    let mut current = identifier.to_string();
    for policy in policies {
        for rule in &policy.rules {
            if let Some(decision) = evaluate_rule(rule, kind, &current) {
                match decision {
                    PolicyDecision::Allow => return Ok(current),
                    PolicyDecision::Convert { new_identifier } => {
                        current = new_identifier;
                    }
                    PolicyDecision::Deny { reason } => {
                        return Err(Status::permission_denied(reason));
                    }
                }
            }
        }
    }
    Ok(current)
}
