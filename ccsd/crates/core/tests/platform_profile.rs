//! The real `ccsd` binary and its `--profile` flag (plan M6, macOS convenience
//! mode). This host is Linux. The macOS decisions are proven with a named fake
//! host in `ccsd_core::platform` and in the `ccsd` binary's unit tests
//! (`src/programs/ccsd/tests.rs`). A real run on a Mac is not proven here.

use std::process::Command;

fn ccsd(extra: &[&str]) -> std::process::Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args(["--socket", "/nonexistent-dir/s", "--allow-uid", "1000"])
        .args(extra)
        .output()
        .unwrap()
}

#[test]
fn the_hardened_profile_without_a_store_is_refused_by_name_with_status_2() {
    let o = ccsd(&["--profile", "hardened"]);
    assert_eq!(o.status.code(), Some(2));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("hardened startup aborted"), "{err}");
}

#[test]
fn an_unknown_profile_is_refused() {
    let o = ccsd(&["--profile", "secure"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("--profile must be"));
}

#[test]
fn linux_prints_no_macos_banner() {
    let o = ccsd(&[]);
    assert!(!String::from_utf8_lossy(&o.stderr).contains("convenience"));
}
