fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let proto_dir = manifest_dir.join("proto");
    let proto_file = proto_dir.join("flowd.proto");
    let out_dir = manifest_dir.join("src/pb");

    println!("cargo:rerun-if-changed={}", proto_file.display());

    // Use the system protoc when `$PROTOC` names none. Handed to prost as a
    // config value rather than by setting `$PROTOC` on this process
    // (`tests-never-mutate-process-env`: `clippy.toml` bans
    // `std::env::set_var` workspace-wide).
    // The first `protoc` on `$PATH`, wherever the host keeps it, rather than
    // a fixed install prefix.
    let system_protoc = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("protoc"))
            .find(|candidate| candidate.is_file())
    });
    let mut config = prost_build::Config::new();
    if std::env::var("PROTOC").is_err() {
        if let Some(protoc) = &system_protoc {
            config.protoc_executable(protoc);
        }
    }

    let protoc_available = std::env::var("PROTOC").is_ok() || system_protoc.is_some();

    if protoc_available {
        std::fs::create_dir_all(&out_dir)?;
        tonic_build::configure()
            .build_server(true)
            .build_client(true)
            .out_dir(&out_dir)
            .compile_protos_with_config(config, &[proto_file], &[proto_dir])?;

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
