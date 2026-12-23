//! `workctl-flowd-tests-never-touch-real-home`: this crate's test binaries run
//! under a scratch `HOME` and scratch XDG directories, set by
//! `forge_core::scratch_home_ctor!` before any test thread starts, and a path
//! resolved under the real home's worktrees or flowd trees panics.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::Path;

#[test]
fn this_process_runs_under_the_scratch_home() {
    forge_core::test_home::assert_scratch_home_installed();
}

#[test]
fn a_flowd_layout_or_worktrees_root_under_the_real_home_is_refused() {
    forge_core::test_home::assert_real_home_is_refused();
}

/// Every test binary of this crate installs the constructor: a new file that
/// forgot it would run under the operator's real home.
#[test]
fn every_test_binary_installs_the_scratch_home() {
    let dir = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests");
    let needle = concat!("forge_core::scratch_home_", "ctor!();");
    let offenders: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .filter(|p| !std::fs::read_to_string(p).unwrap().contains(needle))
        .collect();
    assert!(
        offenders.is_empty(),
        "missing scratch_home_ctor!: {offenders:?}"
    );
}
