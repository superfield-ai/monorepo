//! Proves `chord/` is pinned at `runtimeVersion` 1 by
//! `chord/runtime-v1.pin.json`, and that every way of drifting from the pin
//! fails the check.
//!
//! The drift cases run on a private copy of `chord/` in a temp directory, so
//! no test writes to the checkout.

use std::fs;
use std::path::{Path, PathBuf};

use chord_server_rs::pin::{sha256_hex, verify_contract_pin, PinError, PIN_FILE};
use serde_json::Value;

// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) TEST: add `script-key`, `extra-property` and `bad-prop-type`
// to this list once those vectors are pinned.
/// The four frozen verdict vectors, each a spec half and an expected half.
const VERDICT_VECTORS: [&str; 4] = [
    "accept",
    "missing-version",
    "unknown-component",
    "wrong-version",
];

fn studio_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("chord-server-rs must live directly under studio/")
        .to_path_buf()
}

fn chord_dir() -> PathBuf {
    studio_root().join("chord")
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create copy dir");
    for entry in fs::read_dir(from).expect("read source dir") {
        let entry = entry.expect("directory entry");
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy file");
        }
    }
}

/// A private copy of `chord/` that a test may change.
fn chord_copy() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().expect("temp dir");
    let dir = tmp.path().join("chord");
    copy_dir(&chord_dir(), &dir);
    (tmp, dir)
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read json")).expect("parse json")
}

fn write_json(path: &Path, value: &Value) {
    let mut text = serde_json::to_string_pretty(value).expect("serialize json");
    text.push('\n');
    fs::write(path, text).expect("write json");
}

/// Rewrite one artifact and record its new digest in the pin, so a test
/// reaches the semantic checks that run after the digest check.
fn repin(dir: &Path, artifact: &str, value: &Value) {
    write_json(&dir.join(artifact), value);
    let digest = sha256_hex(&fs::read(dir.join(artifact)).expect("read artifact"));
    let pin_path = dir.join(PIN_FILE);
    let mut pin = read_json(&pin_path);
    pin["artifacts"][artifact] = Value::String(digest);
    write_json(&pin_path, &pin);
}

#[test]
fn the_checkout_matches_the_runtime_v1_pin() {
    let pin = verify_contract_pin(&chord_dir()).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(pin.runtime_version, "1");
    assert_eq!(pin.registry_version, "1");
    for name in ["schema.json", "capabilities.json", "frames.md"] {
        assert!(pin.artifacts.contains_key(name), "the pin must name {name}");
    }
    for vector in VERDICT_VECTORS {
        for half in [
            format!("conformance/vectors/verdict/{vector}.json"),
            format!("conformance/vectors/verdict/{vector}.expected.json"),
        ] {
            assert!(
                pin.artifacts.contains_key(&half),
                "the pin must name {half}"
            );
        }
    }
}

// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) TEST: when chord-runtime-js/schema.json and
// capabilities.json stop being separate copies (one copy of the contract), this test checks the generated or linked
// file instead, or is deleted with the copy.
#[test]
fn the_js_runtime_embeds_the_pinned_schema_and_registry() {
    let pin = verify_contract_pin(&chord_dir()).unwrap_or_else(|err| panic!("{err}"));
    let embedded = studio_root().join("chord-runtime-js");
    for name in ["schema.json", "capabilities.json"] {
        let actual = sha256_hex(&fs::read(embedded.join(name)).expect("read embedded copy"));
        assert_eq!(
            Some(&actual),
            pin.artifacts.get(name),
            "chord-runtime-js/{name} differs from the pinned chord/{name}"
        );
    }
}

#[test]
fn an_edited_vector_fails_the_pin() {
    let (_tmp, dir) = chord_copy();
    let artifact = "conformance/vectors/verdict/wrong-version.expected.json";
    let mut expected = read_json(&dir.join(artifact));
    expected["diagnosticKinds"] = serde_json::json!(["schema"]);
    write_json(&dir.join(artifact), &expected);

    match verify_contract_pin(&dir) {
        Err(PinError::DigestMismatch {
            artifact: named, ..
        }) => assert_eq!(named, artifact),
        other => panic!("expected a digest mismatch on {artifact}, got {other:?}"),
    }
}

#[test]
fn an_edited_frame_contract_fails_the_pin() {
    let (_tmp, dir) = chord_copy();
    let mut frames = fs::read_to_string(dir.join("frames.md")).expect("read frames");
    frames.push_str("\nAn unreviewed change.\n");
    fs::write(dir.join("frames.md"), frames).expect("write frames");

    match verify_contract_pin(&dir) {
        Err(PinError::DigestMismatch { artifact, .. }) => assert_eq!(artifact, "frames.md"),
        other => panic!("expected a digest mismatch on frames.md, got {other:?}"),
    }
}

#[test]
fn an_unpinned_vector_fails_the_pin() {
    let (_tmp, dir) = chord_copy();
    let verdict = dir.join("conformance/vectors/verdict");
    fs::copy(verdict.join("accept.json"), verdict.join("extra.json")).expect("copy vector");

    match verify_contract_pin(&dir) {
        Err(PinError::Unpinned { artifact }) => {
            assert_eq!(artifact, "conformance/vectors/verdict/extra.json")
        }
        other => panic!("expected an unpinned vector, got {other:?}"),
    }
}

#[test]
fn a_missing_vector_fails_the_pin() {
    let (_tmp, dir) = chord_copy();
    let missing = dir.join("conformance/vectors/verdict/accept.expected.json");
    fs::remove_file(&missing).expect("remove vector");

    match verify_contract_pin(&dir) {
        Err(PinError::Io { path, .. }) => assert_eq!(path, missing),
        other => panic!("expected a missing vector, got {other:?}"),
    }
}

#[test]
fn a_pin_for_another_runtime_version_is_refused() {
    let (_tmp, dir) = chord_copy();
    let pin_path = dir.join(PIN_FILE);
    let mut pin = read_json(&pin_path);
    pin["runtimeVersion"] = Value::String("2".to_string());
    write_json(&pin_path, &pin);

    match verify_contract_pin(&dir) {
        Err(PinError::RuntimeVersion { pinned }) => assert_eq!(pinned, "2"),
        other => panic!("expected a runtime version refusal, got {other:?}"),
    }
}

#[test]
fn a_schema_that_widens_runtime_version_is_refused_even_when_repinned() {
    let (_tmp, dir) = chord_copy();
    let mut schema = read_json(&dir.join("schema.json"));
    schema["properties"]["runtimeVersion"]["enum"] = serde_json::json!(["1", "2"]);
    repin(&dir, "schema.json", &schema);

    match verify_contract_pin(&dir) {
        Err(PinError::SchemaRuntimeVersion { found }) => {
            assert_eq!(found, serde_json::json!(["1", "2"]))
        }
        other => panic!("expected a schema runtime version refusal, got {other:?}"),
    }
}

#[test]
fn a_registry_version_bump_is_refused_even_when_repinned() {
    let (_tmp, dir) = chord_copy();
    let mut capabilities = read_json(&dir.join("capabilities.json"));
    capabilities["registryVersion"] = Value::String("2".to_string());
    repin(&dir, "capabilities.json", &capabilities);

    match verify_contract_pin(&dir) {
        Err(PinError::RegistryVersion { pinned, found }) => {
            assert_eq!(pinned, "1");
            assert_eq!(found, Value::String("2".to_string()));
        }
        other => panic!("expected a registry version refusal, got {other:?}"),
    }
}

#[test]
fn a_missing_pin_is_refused() {
    let (_tmp, dir) = chord_copy();
    fs::remove_file(dir.join(PIN_FILE)).expect("remove pin");

    match verify_contract_pin(&dir) {
        Err(PinError::Io { path, .. }) => assert_eq!(path, dir.join(PIN_FILE)),
        other => panic!("expected a missing pin, got {other:?}"),
    }
}
