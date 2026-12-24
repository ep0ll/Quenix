//! Shared conversion and hashing helpers for `quenixd`.

use std::io::Read;

use bytes::Bytes;
use md5::Md5;
use nix_compat::nixhash::NixHash;
use quenix_proto::common::v1::{
    FileMeta, FileType as ProtoFileType, HashAlgo, HashDigest, hash_digest,
};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use snix_castore::Node;
use tokio::io::{AsyncRead, AsyncReadExt};
use tonic::Status;

pub fn proto_to_nix_hash(h: &HashDigest) -> Result<NixHash, Status> {
    match &h.format {
        Some(hash_digest::Format::Encoded(s)) => NixHash::from_sri(s)
            .or_else(|_| NixHash::from_str(s, None))
            .map_err(|e| Status::invalid_argument(format!("invalid hash '{s}': {e}"))),
        Some(hash_digest::Format::Raw(bytes)) => {
            let algo = HashAlgo::try_from(h.algo).unwrap_or(HashAlgo::Unspecified);
            match algo {
                HashAlgo::Md5 => {
                    let arr: [u8; 16] = bytes
                        .as_ref()
                        .try_into()
                        .map_err(|_| Status::invalid_argument("md5 digest must be 16 bytes"))?;
                    Ok(NixHash::Md5(arr))
                }
                HashAlgo::Sha1 => {
                    let arr: [u8; 20] = bytes
                        .as_ref()
                        .try_into()
                        .map_err(|_| Status::invalid_argument("sha1 digest must be 20 bytes"))?;
                    Ok(NixHash::Sha1(arr))
                }
                HashAlgo::Sha256 => {
                    let arr: [u8; 32] = bytes
                        .as_ref()
                        .try_into()
                        .map_err(|_| Status::invalid_argument("sha256 digest must be 32 bytes"))?;
                    Ok(NixHash::Sha256(arr))
                }
                HashAlgo::Sha512 => {
                    let arr: [u8; 64] = bytes
                        .as_ref()
                        .try_into()
                        .map_err(|_| Status::invalid_argument("sha512 digest must be 64 bytes"))?;
                    Ok(NixHash::Sha512(Box::new(arr)))
                }
                _ => Err(Status::invalid_argument("unsupported hash algorithm")),
            }
        }
        None => Err(Status::invalid_argument("HashDigest missing format")),
    }
}

pub fn proto_to_sha256_bytes(h: &HashDigest) -> Result<[u8; 32], Status> {
    match proto_to_nix_hash(h)? {
        NixHash::Sha256(bytes) => Ok(bytes),
        other => Err(Status::invalid_argument(format!(
            "expected sha256 hash, got {}",
            other.algo()
        ))),
    }
}

pub fn nix_hash_to_proto(h: &NixHash) -> HashDigest {
    let algo = match h {
        NixHash::Md5(_) => HashAlgo::Md5,
        NixHash::Sha1(_) => HashAlgo::Sha1,
        NixHash::Sha256(_) => HashAlgo::Sha256,
        NixHash::Sha512(_) => HashAlgo::Sha512,
    };
    HashDigest {
        algo: algo as i32,
        format: Some(hash_digest::Format::Raw(Bytes::copy_from_slice(
            h.digest_as_bytes(),
        ))),
    }
}

pub fn node_to_file_meta(node: &Node) -> FileMeta {
    match node {
        Node::File {
            size, executable, ..
        } => FileMeta {
            file_type: ProtoFileType::Regular as i32,
            size: *size,
            executable: *executable,
        },
        Node::Directory { size, .. } => FileMeta {
            file_type: ProtoFileType::Directory as i32,
            size: *size,
            executable: false,
        },
        Node::Symlink { target } => FileMeta {
            file_type: ProtoFileType::Symlink as i32,
            size: target.as_ref().len() as u64,
            executable: false,
        },
    }
}

pub fn std_to_proto_file_type(ft: std::fs::FileType) -> ProtoFileType {
    if ft.is_file() {
        ProtoFileType::Regular
    } else if ft.is_dir() {
        ProtoFileType::Directory
    } else if ft.is_symlink() {
        ProtoFileType::Symlink
    } else {
        ProtoFileType::Unknown
    }
}

pub fn hash_file_bytes(algo: HashAlgo, reader: &mut dyn Read) -> Result<Bytes, Status> {
    let mut buf = [0u8; 8192];
    macro_rules! do_hash {
        ($hasher:ty) => {{
            let mut h = <$hasher>::new();
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|e| Status::internal(e.to_string()))?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(Bytes::copy_from_slice(&h.finalize()))
        }};
    }
    match algo {
        HashAlgo::Sha256 => do_hash!(Sha256),
        HashAlgo::Sha512 => do_hash!(Sha512),
        HashAlgo::Sha1 => do_hash!(Sha1),
        HashAlgo::Md5 => do_hash!(Md5),
        _ => Err(Status::invalid_argument("unsupported hash algorithm")),
    }
}

pub async fn hash_async_reader<R: AsyncRead + Unpin>(
    algo: HashAlgo,
    reader: &mut R,
) -> Result<Bytes, Status> {
    let mut buf = [0u8; 64 * 1024];
    macro_rules! do_hash {
        ($hasher:ty) => {{
            let mut h = <$hasher>::new();
            loop {
                let n = reader
                    .read(&mut buf)
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            Ok(Bytes::copy_from_slice(&h.finalize()))
        }};
    }
    match algo {
        HashAlgo::Sha256 => do_hash!(Sha256),
        HashAlgo::Sha512 => do_hash!(Sha512),
        HashAlgo::Sha1 => do_hash!(Sha1),
        HashAlgo::Md5 => do_hash!(Md5),
        _ => Err(Status::invalid_argument("unsupported hash algorithm")),
    }
}
