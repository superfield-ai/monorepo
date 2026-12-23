//! `flow-crates-move-to-shared-crates`: the neutral `forge-flow` crate reads no ctl path, so the
//! two sweeps over ctl's own `flows/` directory live here instead of in that crate.
//!
//! The first parses every flow file and refuses a zero count. The second converts each one with
//! proven equivalence, as the converter's own fixture sweep does for its fixtures.

use forge_flow::convert::{check_equivalence, convert_workflow};
use forge_flow::parse::parse_flow_yaml_named;
use std::path::{Path, PathBuf};

/// The yaml and yml files of one directory, sorted.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("yml" | "yaml")))
        .collect();
    v.sort();
    v
}

fn flows_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("flows")
}

/// The count guard: a sweep that found no file proves nothing.
fn nonzero(files: Vec<PathBuf>, dir: &Path) -> Vec<PathBuf> {
    assert!(
        !files.is_empty(),
        "no flow files found under {}",
        dir.display()
    );
    files
}

#[test]
fn every_flow_file_in_the_repo_still_parses() {
    let dir = flows_dir();
    for path in nonzero(files_in(&dir), &dir) {
        let raw = std::fs::read_to_string(&path).unwrap();
        parse_flow_yaml_named(&raw, &path.display().to_string())
            .unwrap_or_else(|e| panic!("{} failed to parse: {e}", path.display()));
    }
}

#[test]
fn the_count_guard_refuses_an_empty_directory() {
    let result = std::panic::catch_unwind(|| nonzero(Vec::new(), Path::new("nowhere")));
    assert!(result.is_err(), "an empty sweep must fail, not pass");
}

#[test]
fn every_repository_flow_converts_with_proven_equivalence() {
    let dir = flows_dir();
    for f in nonzero(files_in(&dir), &dir) {
        let name = f.display().to_string();
        let legacy = std::fs::read_to_string(&f).unwrap();
        let c = convert_workflow(&legacy, &name).unwrap_or_else(|e| panic!("{e}"));
        let old = parse_flow_yaml_named(&legacy, &name).unwrap();
        let new = parse_flow_yaml_named(&c.converted, &name).unwrap();
        check_equivalence(&old, &new, c.mode).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(new.format_version, Some(1), "{name}");
        assert_eq!(old.format_version, None, "{name}");
        assert_eq!(c.steps, old.steps.len(), "{name}");
        assert!(c.diff.contains("+format_version: 1"), "{name}:\n{}", c.diff);
        assert_eq!(
            c.converted.lines().count(),
            legacy.lines().count() + 2,
            "{name}: only the two envelope lines may be added"
        );
    }
}
