//! Grades chord-server-rs against the frozen verdict-level conformance
//! vectors (`chord/conformance/vectors/verdict/*.json`), per
//! `chord/conformance/VECTOR-FORMAT.md` §5.3.
//!
//! For each golden vector `<name>.json` / `<name>.expected.json`: parse the
//! spec half, run it through `chord_server_rs::validate_spec`, and assert
//! the resulting `Observation` equals the recorded expected half exactly
//! (verdict strict equality + diagnostic-kind SET equality — `Observation`'s
//! derived `PartialEq` gives set equality for free via `BTreeSet`).
//!
//! Per the test-coverage invariant "exit 0 != tested": a directory with zero
//! discoverable vectors is a hard failure, never a silent pass (mirrors the
//! shared TS runner's `zero-vectors` loud-fail, VECTOR-FORMAT.md §0 invariant
//! 3).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use chord_server_rs::pin::verify_contract_pin;
use chord_server_rs::{capability_registry, component_registry, validate_spec, Observation};
use serde_json::Value;

// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) TEST: add the reject vectors `script-key`,
// `extra-property` and `bad-prop-type` (each expecting verdict reject with kind `schema`) to this list and to
// chord/conformance/vectors/verdict/; the defeat run restores the six-fact check and shows `script-key` passes.
/// The four verdict vectors frozen at `runtimeVersion` 1
/// (`chord/conformance/vectors/verdict/README.md`).
const FROZEN_VERDICT_VECTORS: [&str; 4] = [
    "accept",
    "missing-version",
    "unknown-component",
    "wrong-version",
];

fn repo_root() -> PathBuf {
    // chord-server-rs/Cargo.toml's directory is CARGO_MANIFEST_DIR; the repo
    // root is its parent.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("chord-server-rs must live directly under the repo root")
        .to_path_buf()
}

fn read_json(path: &Path) -> Value {
    let raw = fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()))
}

#[test]
fn all_verdict_vectors_are_graded_and_pass() {
    let root = repo_root();
    // Grade only the pinned contract: an edited schema, registry, or vector
    // fails here before any verdict is compared.
    verify_contract_pin(&root.join("chord")).unwrap_or_else(|err| panic!("{err}"));
    let schema_json = read_json(&root.join("chord/schema.json"));
    let capabilities_json = read_json(&root.join("chord/capabilities.json"));
    let known_components = component_registry(&schema_json);
    let known_capabilities = capability_registry(&capabilities_json);
    assert!(
        !known_components.is_empty(),
        "chord/schema.json's componentName enum must not be empty"
    );
    assert!(
        !known_capabilities.is_empty(),
        "chord/capabilities.json must declare at least one capability"
    );

    let vectors_dir = root.join("chord/conformance/vectors/verdict");
    let entries = fs::read_dir(&vectors_dir).unwrap_or_else(|err| {
        panic!(
            "failed to read vectors dir {}: {err}",
            vectors_dir.display()
        )
    });

    let mut basenames: BTreeSet<String> = BTreeSet::new();
    for entry in entries {
        let entry = entry.expect("directory entry");
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if let Some(basename) = file_name.strip_suffix(".expected.json") {
            basenames.insert(basename.to_string());
        }
    }

    // Loud-fail, never silent-skip: a missing/empty vector directory must
    // turn this test (and the CI job) red, not green.
    assert!(
        !basenames.is_empty(),
        "zero verdict vectors discovered under {} — a stubbed or empty vector \
         directory must fail the conformance harness, never pass silently",
        vectors_dir.display()
    );

    // runtimeVersion 1 freezes exactly four verdict vectors. A deleted or
    // renamed vector must fail here, not shrink the graded set.
    let frozen: BTreeSet<String> = FROZEN_VERDICT_VECTORS
        .iter()
        .map(|name| name.to_string())
        .collect();
    assert_eq!(
        basenames,
        frozen,
        "the verdict vectors under {} must be exactly the four frozen ones",
        vectors_dir.display()
    );

    let mut graded = 0usize;
    for basename in &basenames {
        let spec = read_json(&vectors_dir.join(format!("{basename}.json")));
        let expected: Observation = serde_json::from_value(read_json(
            &vectors_dir.join(format!("{basename}.expected.json")),
        ))
        .unwrap_or_else(|err| panic!("failed to parse expected observation for {basename}: {err}"));

        // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) TEST: pass the compiled schema validator once
        // validate_spec takes it.
        let observed = validate_spec(&spec, &known_components, &known_capabilities);

        assert_eq!(
            observed, expected,
            "vector '{basename}': observed {observed:?} does not equal expected {expected:?}"
        );
        graded += 1;
    }

    assert_eq!(
        graded,
        FROZEN_VERDICT_VECTORS.len(),
        "every frozen vector is graded"
    );
}
