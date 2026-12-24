//! Typed gRPC error helpers matching `contracts/00-public-contracts-and-versioning.md`.
//!
//! Each helper attaches the canonical `quenix.common.v1` error detail payload
//! encoded via `prost::Message::encode_to_vec` into `tonic::Status::with_details`.

use bytes::Bytes;
use prost::Message;
use quenix_proto::common::v1::{
    BuildFailedError, HashDigest, HashMismatchError, PathOutOfBoundsError, PolicyDeniedError,
    PolicyKind, build_failed_error,
};
use tonic::{Code, Status};

use crate::policy::redact_url;

pub fn policy_denied(kind: PolicyKind, identifier: &str, rule_reason: &str) -> Status {
    let redacted = redact_url(identifier);
    let detail = PolicyDeniedError {
        kind: kind.as_str_name().to_string(),
        redacted_identifier: redacted.clone(),
        rule_reason: rule_reason.to_string(),
    };
    let msg = format!(
        "blocked by SourcePolicy rule for {} {redacted}: {rule_reason}",
        kind.as_str_name()
    );
    Status::with_details(Code::PermissionDenied, msg, Bytes::from(detail.encode_to_vec()))
}

pub fn path_out_of_bounds(requested_path: &[u8], reason: impl Into<String>) -> Status {
    let reason = reason.into();
    let detail = PathOutOfBoundsError {
        requested_path: Bytes::copy_from_slice(requested_path),
        reason: reason.clone(),
    };
    Status::with_details(Code::PermissionDenied, reason, Bytes::from(detail.encode_to_vec()))
}

#[allow(dead_code)]
pub fn hash_mismatch(
    subject: &str,
    expected: Option<HashDigest>,
    actual: Option<HashDigest>,
) -> Status {
    let redacted = redact_url(subject);
    let detail = HashMismatchError {
        subject: redacted.clone(),
        expected,
        actual,
    };
    Status::with_details(
        Code::FailedPrecondition,
        format!("hash mismatch for {redacted}"),
        Bytes::from(detail.encode_to_vec()),
    )
}

#[allow(dead_code)]
pub fn build_failed(store_path: &str, cause: build_failed_error::Cause) -> Status {
    let detail = BuildFailedError {
        store_path: store_path.to_string(),
        cause: Some(cause),
    };
    Status::with_details(
        Code::Aborted,
        format!("build failed for {store_path}"),
        Bytes::from(detail.encode_to_vec()),
    )
}
