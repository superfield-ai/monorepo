//! With no usable Docker, Postgres tests fail loudly. They never skip and never fall back to a host Postgres.
//! This file holds one test because it empties PATH for the whole process.

use melt_runtime::testpg::{start, StartError, TestPg};

#[test]
fn missing_docker_fails_loudly_and_clearly() {
    let empty = std::env::temp_dir().join(format!("melt-empty-path-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();
    std::env::set_var("PATH", &empty);

    match TestPg::start() {
        Err(StartError::Unavailable(_)) => {}
        Err(other) => panic!("expected Unavailable, got {other}"),
        Ok(_) => panic!("started a container without docker on PATH"),
    }

    let panic = std::panic::catch_unwind(start).expect_err("start() must panic without docker");
    let msg = panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default();
    for needle in ["require Docker", "cannot be skipped", "install Docker"] {
        assert!(msg.contains(needle), "message should say {needle:?}: {msg}");
    }
    let _ = std::fs::remove_dir_all(&empty);
}
