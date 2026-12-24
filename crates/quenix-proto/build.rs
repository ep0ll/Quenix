use std::io::Result;
use std::path::PathBuf;

fn main() -> Result<()> {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));

    // Mirrors snix's `build.rs` convention: default to `../../proto` during
    // local `cargo build`, or override via `PROTO_ROOT` inside Nix builds.
    let proto_root = std::env::var_os("PROTO_ROOT");
    let proto_root = proto_root
        .as_ref()
        .map(|s| s.to_str().expect("PROTO_ROOT must be valid UTF-8"))
        .unwrap_or("../../proto");

    tonic_prost_build::configure()
        .file_descriptor_set_path(out_dir.join("quenix.v1.bin"))
        .build_server(true)
        .build_client(true)
        .emit_rerun_if_changed(false)
        .bytes(".")
        .compile_protos(
            &[
                "quenix/common/v1/types.proto",
                "quenix/common/v1/caps.proto",
                "quenix/common/v1/errors.proto",
                "quenix/common/v1/policy.proto",
                "quenix/eval/v1/eval_bridge.proto",
                "quenix/control/v1/control.proto",
            ],
            &[proto_root],
        )?;

    Ok(())
}
