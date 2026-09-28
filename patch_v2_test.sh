sed -i -e '/fn test_cli_merge_uses_session_routing_via_grpc_instead_of_unix_socket() {/,/}/c\
#[test]\
fn test_cli_merge_uses_session_routing_via_grpc_instead_of_unix_socket() {\
    let _guard = lock_cwd();\
    let (repo, _db) = repo_with_ready_feature("v2-merge", "a");\
    \
    std::fs::write(repo.join(".forge/config.yaml"), "flowd_endpoint: https://127.0.0.1:9999\n").unwrap();\
    \
    let out = std::process::Command::new(cargo_bin("forgectl"))\
        .current_dir(&repo)\
        .args(["merge-feature", "auth"])\
        .output()\
        .unwrap();\
    \
    assert!(!out.status.success());\
    let stderr = String::from_utf8_lossy(&out.stderr);\
    assert!(stderr.contains("transport error") || stderr.contains("connection error") || stderr.contains("invalid URL") || stderr.contains("error trying to connect"), "expected gRPC connection error, got: {}", stderr);\
    assert!(!stderr.contains("No such file or directory"), "should not attempt unix socket connection, got: {}", stderr);\
}' tests/flowd_v2_migration.rs
