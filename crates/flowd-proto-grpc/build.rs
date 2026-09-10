fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir()?;
    let proto_file = cwd.join("proto/flowd.proto");
    let proto_dir = cwd.join("proto");
    
    // Use system protoc - ensure it's in PATH
    std::env::set_var("PATH", format!("{}:{}", "/usr/local/bin", std::env::var("PATH").unwrap()));
    std::env::set_var("PROTOC", "/usr/local/bin/protoc");
    
    eprintln!("PATH: {:?}", std::env::var("PATH"));
    eprintln!("PROTOC: {:?}", std::env::var("PROTOC"));
    eprintln!("proto_file: {:?}", proto_file);
    eprintln!("proto_file exists: {:?}", proto_file.exists());
    eprintln!("proto_dir: {:?}", proto_dir);
    eprintln!("proto_dir exists: {:?}", proto_dir.exists());
    eprintln!("cwd: {:?}", cwd);
    
    // Change to the crate directory before running protoc
    std::env::set_current_dir(&cwd)?;
    
    // Use tonic_build with system protoc
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .out_dir("src/pb")
        .compile_protos(&["proto/flowd.proto"], &["proto"])?;
    Ok(())
}