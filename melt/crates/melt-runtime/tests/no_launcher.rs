//! With no usable launcher, Postgres tests fail loudly. They never skip and never fall back to a host Postgres.
//! The test runs in a child process whose runtime root points somewhere unusable from the start.

use melt_runtime::testchild::in_child;
use melt_runtime::testpg::{start, StartError, TestPg};

#[test]
fn an_unusable_launcher_fails_loudly_and_clearly() {
    // A relative path is refused by the runtime, as an overlayfs root or a missing cgroup would be.
    if !in_child(|c| {
        c.env("MELT_TEST_RUNTIME_ROOT", "relative/not/absolute");
    }) {
        return;
    }

    match TestPg::start() {
        Err(StartError::Unavailable(m)) => {
            assert!(m.contains("MELT_TEST_RUNTIME_ROOT"), "names the fix: {m}")
        }
        Err(other) => panic!("expected Unavailable, got {other}"),
        Ok(_) => panic!("started a container on an unusable root"),
    }

    let panic = std::panic::catch_unwind(start).expect_err("start() must panic without a launcher");
    let msg = panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default();
    for needle in ["require the melt launcher", "cannot be skipped", "as root"] {
        assert!(msg.contains(needle), "message should say {needle:?}: {msg}");
    }
}
