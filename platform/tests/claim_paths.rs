//! Every test claims through the shared helpers in `common/recovery.rs`, so none can miss the recovery key a first
//! claim must bind (`platform/docs/onboarding.md`, "Recovery-key protocol and provisioning"). Only the files that
//! test the claim protocol itself, its bodies, or its published paths may name the claim routes. A new test that
//! sends a claim by hand fails here with the helper to use, before it fails at run time with
//! `pairing_address_public_key_and_recovery_public_key_required`.

use std::path::{Path, PathBuf};

/// The files allowed to name `/v1/claims` routes, relative to `platform/tests`.
const PROTOCOL_TESTS: &[&str] = &[
    "claim_paths.rs",
    "claims.rs",
    "cli.rs",
    "common/acceptance/onboarding.rs",
    "common/recovery.rs",
    "discovery.rs",
    "pairing.rs",
    "recovery_keys.rs",
    "request_bodies.rs",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn only_the_claim_protocol_tests_send_claims_by_hand() {
    let root = PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    assert!(files.len() > 20, "the scan found the test files: {files:?}");
    let mut by_hand = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(file).unwrap();
        if text.contains("/v1/claims") && !PROTOCOL_TESTS.contains(&rel.as_str()) {
            by_hand.push(rel);
        }
    }
    assert!(
        by_hand.is_empty(),
        "these tests send a claim by hand; claim with common::recovery::claim(origin, address) or \
         common::recovery::claim_with(address, post) instead: {by_hand:?}"
    );
}
