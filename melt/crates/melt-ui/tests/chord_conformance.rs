//! Grade melt-ui against the four frozen verdict conformance vectors.
//!
//! Mirrors `studio/chord-server-rs/tests/conformance_verdict.rs` per
//! `chord/conformance/VECTOR-FORMAT.md` §5.3.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use melt_ui::{Observation, Validator};
use serde_json::Value;

// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) TEST: this test discovers every vector in
// chord/conformance/vectors/verdict and does `assert_eq!(basenames, frozen)` ("exact set of four frozen verdict
// vectors"), so adding script-key, extra-property and bad-prop-type fails it; extend the list to seven, and
// melt_ui::Validator (melt/crates/melt-ui/src/validator.rs, the `safeKey`/script check) must also reject them with
// kind schema or the vectors fail there.
const FROZEN_VERDICT_VECTORS: [&str; 4] = [
    "accept",
    "missing-version",
    "unknown-component",
    "wrong-version",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .expect("melt-ui must live at melt/crates/melt-ui")
        .to_path_buf()
}

fn read_json(path: &Path) -> Value {
    let raw = fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()))
}

#[test]
fn all_frozen_verdict_vectors_pass() {
    let root = repo_root();
    let validator = Validator::load_embedded().expect("load embedded validator");

    let vectors_dir = root.join("chord/conformance/vectors/verdict");
    assert!(
        vectors_dir.exists(),
        "vectors dir {} must exist",
        vectors_dir.display()
    );

    let entries = fs::read_dir(&vectors_dir).expect("read vectors dir");
    let mut basenames = BTreeSet::new();
    for entry in entries {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(base) = name.strip_suffix(".expected.json") {
            basenames.insert(base.to_string());
        }
    }

    assert!(
        !basenames.is_empty(),
        "zero verdict vectors discovered — loud fail per VECTOR-FORMAT.md"
    );

    let frozen: BTreeSet<String> = FROZEN_VERDICT_VECTORS
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(
        basenames, frozen,
        "exact set of four frozen verdict vectors must be present"
    );

    for vector in &FROZEN_VERDICT_VECTORS {
        let spec_path = vectors_dir.join(format!("{vector}.json"));
        let expected_path = vectors_dir.join(format!("{vector}.expected.json"));

        let spec_val = read_json(&spec_path);
        let expected_val = read_json(&expected_path);
        let expected_obs: Observation =
            serde_json::from_value(expected_val).expect("parse expected observation");

        let observed = validator.validate(&spec_val);
        assert_eq!(
            observed, expected_obs,
            "vector '{vector}' observation must match expected observation"
        );
    }
}
