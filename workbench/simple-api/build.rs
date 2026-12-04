fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Requires `protoc` on PATH (Debian: protobuf-compiler). CI installs it in
    // .github/workflows/ci.yml before compiling the workspace.
    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(&["proto/items.proto"], &["proto"])?;
    Ok(())
}
