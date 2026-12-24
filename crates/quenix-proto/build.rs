fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto_root = "../../proto";
    let protos = [
        "../../proto/quenix/common/v1/types.proto",
        "../../proto/quenix/common/v1/caps.proto",
        "../../proto/quenix/common/v1/errors.proto",
        "../../proto/quenix/common/v1/policy.proto",
        "../../proto/quenix/eval/v1/eval_bridge.proto",
        "../../proto/quenix/control/v1/control.proto",
    ];

    for p in &protos {
        println!("cargo:rerun-if-changed={p}");
    }

    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&protos, &[proto_root])?;

    Ok(())
}
