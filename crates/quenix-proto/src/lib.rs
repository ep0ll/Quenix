//! Generated protobuf & gRPC definitions for Quenix.
//!
//! Wire types only — zero filesystem, network, or store logic lives here.
//! Mirrors `snix-build` / `snix-store` / `snix-castore` proto crate conventions.

/// Compiled protobuf `FileDescriptorSet` for gRPC reflection (`tonic-reflection`).
pub const FILE_DESCRIPTOR_SET: &[u8] =
    tonic::include_file_descriptor_set!("quenix.v1");

pub mod common {
    pub mod v1 {
        tonic::include_proto!("quenix.common.v1");
    }
}

pub mod eval {
    pub mod v1 {
        tonic::include_proto!("quenix.eval.v1");
    }
}

pub mod control {
    pub mod v1 {
        tonic::include_proto!("quenix.control.v1");
    }
}

/// Stable capability identifier constants (modeled on BuildKit apicaps).
pub mod caps {
    pub const EVAL_HASH_FILE: &str = "eval.hash_file";
    pub const EVAL_IFD: &str = "eval.ifd";
    pub const FETCH_GIT: &str = "fetch.git";
    pub const FETCH_LAZY: &str = "fetch.lazy";
    pub const INGEST_FILTERED_STREAM: &str = "ingest.filtered_stream";
    pub const CONTROL_SESSION_TUNNEL: &str = "control.session_tunnel";
}

/// Helper to check whether a capability ID is enabled in a server response.
pub fn has_cap(caps: &[common::v1::ApiCap], id: &str) -> bool {
    caps.iter().any(|c| c.id == id && c.enabled)
}
