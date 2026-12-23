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

/// A spawned flowd inherits the scratch home: `--help` resolves its default
/// config path and prints it, without starting a daemon or opening a store.
#[test]
fn a_spawned_flowd_defaults_under_the_scratch_home() {
    let out = std::process::Command::new(&*std::env::var("CARGO_BIN_EXE_flowd").unwrap().leak())
        .arg("--help")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let config = forge_core::test_home::scratch_home().join("config/flowd/config.yaml");
    assert!(
        out.status.success() && stdout.contains(&config.display().to_string()),
        "status {:?}, stdout {stdout}",
        out.status
    );
}

/// The spawned flowd trips the guard itself. Its "real home" is a scratch dir
/// standing in for the operator's (`HOME` and `FORGECTL_TEST_REAL_HOME` both
/// point there), and `--help` only resolves paths, so even with the guard
/// defeated nothing real is opened and no daemon starts.
#[test]
fn a_flowd_given_the_real_home_panics_resolving_its_layout() {
    let fake_real = forge_core::test_home::scratch_home().join("fake-real-home");
    std::fs::create_dir_all(&fake_real).unwrap();
    let out = std::process::Command::new(&*std::env::var("CARGO_BIN_EXE_flowd").unwrap().leak())
        .arg("--help")
        .env("HOME", &fake_real)
        .env(forge_core::test_home::REAL_HOME_ENV, &fake_real)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("tests-never-touch-real-home"),
        "status {:?}, stderr {stderr}",
        out.status
    );
}
