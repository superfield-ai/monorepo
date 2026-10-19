//! `oci-registry-sync-command`, at the CLI boundary: `forgectl registry sync`
//! names itself and refuses by name when there is no flowd to ask, and the
//! group is listed in help. The fill itself, a pin added after startup pulled
//! from the live listener, is tested against a real flowd listener in
//! `crates/flowd/src/oci_registry.rs`.

use crate::support;
use std::process::Output;

fn run(args: &[&str]) -> Output {
    let dir = std::env::temp_dir().join(format!("forgectl-registry-sync-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    support::forgectl()
        .current_dir(&dir)
        .arg("--db")
        .arg(dir.join("proj.plan"))
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_CAPS")
        .output()
        .expect("the forgectl binary must be runnable")
}

#[test]
fn registry_sync_refuses_by_name_when_there_is_no_flowd_to_ask() {
    let out = run(&["registry", "sync"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("registry sync: refused"), "{text}");
}

#[test]
fn registry_group_lists_sync_in_help() {
    let out = run(&["registry", "--help"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{text}");
    assert!(text.contains("sync"), "{text}");
}
