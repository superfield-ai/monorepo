//! `tests-never-touch-real-home`: these tests run with a scratch `HOME` and
//! scratch XDG directories (`support::scratch_home_ctor`), and a worktrees
//! root resolved under the operator's real home panics.

use crate::support;
use std::path::{Path, PathBuf};

fn real_home() -> PathBuf {
    PathBuf::from(
        std::env::var_os("FORGECTL_TEST_REAL_HOME")
            .expect("support's constructor records the real home before swapping HOME"),
    )
}

#[test]
fn this_process_runs_under_the_scratch_home() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert_eq!(home, support::scratch_home());
    assert_ne!(home, real_home());
    for var in [
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
    ] {
        let dir = PathBuf::from(std::env::var_os(var).unwrap());
        assert!(
            dir.starts_with(&home),
            "{var}={} escapes the scratch home",
            dir.display()
        );
    }
    let root = forge_core::build_cleanup::default_worktrees_root().unwrap();
    assert!(root.starts_with(&home), "{}", root.display());
}

/// The defeat run kept as a test: resolving with the real home in `HOME`
/// must trip the guard.
#[test]
fn a_root_under_the_real_home_is_refused() {
    let real = real_home();
    let escaped = std::panic::catch_unwind(|| {
        forge_core::build_cleanup::refuse_real_worktrees(
            &real.join("tmp/superfield-worktrees/ctl"),
            &real,
        )
    });
    assert!(
        escaped.is_err(),
        "the guard let the real worktrees root through"
    );
    forge_core::build_cleanup::refuse_real_worktrees(&support::scratch_home(), &real);
}

/// The spawned binary trips the same guard. The child's "real home" is a
/// scratch dir standing in for it (`FORGECTL_TEST_REAL_HOME` and `HOME` both
/// point there, with its own `tmp/superfield-worktrees`), so even with the
/// guard defeated the sweep can only ever list scratch.
#[test]
fn a_child_given_the_real_home_panics_before_sweeping() {
    let fake_real = support::scratch_home().join("fake-real-home");
    std::fs::create_dir_all(fake_real.join("tmp/superfield-worktrees")).unwrap();
    let repo = support::scratch_home().join("guard-repo");
    std::fs::create_dir_all(&repo).unwrap();
    let out = support::forgectl()
        .current_dir(&repo)
        .env("HOME", &fake_real)
        .env("FORGECTL_TEST_REAL_HOME", &fake_real)
        .args(["ci", "build-cleanup", "--dry-run"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("tests-never-touch-real-home"),
        "status {:?}, stderr {stderr}",
        out.status
    );
}

/// Every spawn of the binary goes through `support::forgectl()`.
#[test]
fn no_test_spawns_forgectl_around_the_helper() {
    let dir = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("tests");
    let needle = concat!("Command::new(env!(\"CARGO_BIN_EXE_", "forgectl\"))");
    let mut offenders = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs")
                && !p.ends_with("support/mod.rs")
                && std::fs::read_to_string(&p).unwrap().contains(needle)
            {
                offenders.push(p);
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "spawn through support::forgectl(): {offenders:?}"
    );
}
