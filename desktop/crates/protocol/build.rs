use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let proto_dir = manifest_dir.ancestors().nth(3).ok_or("missing workspace root")?.join("proto");

    let protos = [
        proto_dir.join("mpt_host_control_v1.proto"),
        proto_dir.join("mpt_service_manager_v1.proto"),
        proto_dir.join("mpt_module_v1.proto"),
    ];

    for proto in &protos {
        println!("cargo:rerun-if-changed={}", proto.display());
    }
    println!("cargo:rerun-if-changed={}", proto_dir.display());

    let protoc = protoc_bin_vendored::protoc_bin_path()?;
    let protoc_include = protoc_bin_vendored::include_path()?;

    // SAFETY: build.rs executes single-threaded; no other threads read process env here.
    unsafe {
        std::env::set_var("PROTOC", &protoc);
    }

    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(&protos, &[proto_dir, protoc_include])?;

    Ok(())
}
