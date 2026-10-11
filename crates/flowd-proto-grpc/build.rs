fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let proto_dir = manifest_dir.join("proto");
    let proto_file = proto_dir.join("flowd.proto");
    let out_dir = manifest_dir.join("src/pb");

    println!("cargo:rerun-if-changed={}", proto_file.display());

    // Use system protoc if available
    if std::env::var("PROTOC").is_err() && std::path::Path::new("/usr/local/bin/protoc").exists() {
        std::env::set_var("PROTOC", "/usr/local/bin/protoc");
    }

    let protoc_available =
        std::env::var("PROTOC").is_ok() || std::path::Path::new("/usr/local/bin/protoc").exists();

    if protoc_available {
        std::fs::create_dir_all(&out_dir)?;
        tonic_build::configure()
            .build_server(true)
            .build_client(true)
            .out_dir(&out_dir)
            .compile_protos(&[proto_file], &[proto_dir])?;

        let generated_file = out_dir.join("flowd.v2.rs");
        if generated_file.exists() {
            let content = std::fs::read_to_string(&generated_file)?;
            if let Some(pos) = content.find("/// Generated client implementations.") {
                let (messages, services) = content.split_at(pos);
                std::fs::write(&generated_file, messages)?;
                // One file per direction, so no generated file passes the
                // repository's navigation ceiling as the services grow;
                // `services.rs` just includes them in the order tonic emits.
                match services.find("/// Generated server implementations.") {
                    Some(at) => {
                        let (clients, servers) = services.split_at(at);
                        std::fs::write(out_dir.join("services_client.rs"), clients)?;
                        std::fs::write(out_dir.join("services_server.rs"), servers)?;
                        std::fs::write(
                            out_dir.join("services.rs"),
                            "include!(\"services_client.rs\");\ninclude!(\"services_server.rs\");\n",
                        )?;
                    }
                    None => std::fs::write(out_dir.join("services.rs"), services)?,
                }
            }
        }
    }

    Ok(())
}
