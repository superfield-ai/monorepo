//! Test contract pin verification for melt-ui.

use std::fs;
use std::path::{Path, PathBuf};

use melt_ui::{sha256_hex, verify_contract_pin, verify_embedded_pin, PINNED_RUNTIME_VERSION};

fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

#[test]
fn the_embedded_contract_matches_runtime_v1_pin() {
    let pin = verify_embedded_pin().expect("embedded pin must verify");
    assert_eq!(pin.runtime_version, PINNED_RUNTIME_VERSION);
    assert_eq!(pin.registry_version, "1");
}

#[test]
fn the_checkout_chord_dir_matches_runtime_v1_pin() {
    let root = repo_root();
    let chord_dir = root.join("chord");
    let pin = verify_contract_pin(&chord_dir).expect("checkout chord dir must match its pin");
    assert_eq!(pin.runtime_version, PINNED_RUNTIME_VERSION);
}

// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) TEST: this compares the vendored copy with chord/; it goes,
// or checks the generated file, once melt-ui reads the one contract copy.
// SCOUT(docs-reconcile-canonical-documents-with-code) TEST: re-pinning chord/frames.md changes
// chord/runtime-v1.pin.json, so this test fails until melt/crates/melt-ui/contract/runtime-v1.pin.json (embedded by
// melt/crates/melt-ui/src/pin.rs) is recopied in the same commit.
#[test]
fn melt_ui_vendored_contract_matches_checkout_chord_dir() {
    let root = repo_root();
    let chord_dir = root.join("chord");
    let vendored_dir =
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("contract");

    for file_name in ["schema.json", "capabilities.json", "runtime-v1.pin.json"] {
        let checkout_bytes = fs::read(chord_dir.join(file_name))
            .unwrap_or_else(|e| panic!("failed to read chord/{file_name}: {e}"));
        let vendored_bytes = fs::read(vendored_dir.join(file_name))
            .unwrap_or_else(|e| panic!("failed to read melt-ui/contract/{file_name}: {e}"));

        assert_eq!(
            sha256_hex(&vendored_bytes),
            sha256_hex(&checkout_bytes),
            "vendored {file_name} digest must match root chord/{file_name}"
        );
    }
}
