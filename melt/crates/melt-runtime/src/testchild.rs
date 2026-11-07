//! Run one test again in a child test process with its own environment.
//!
//! A test never changes its own process's environment: `set_var` and `remove_var` in `std::env` race every other
//! thread that reads it, which is undefined behaviour (the workspace `clippy.toml` refuses both). A test that needs
//! a variable in the real process environment, because the code under test or a program it starts reads it there,
//! calls [`in_child`]. In the test process it starts the same test binary on that one test, with the environment
//! `configure` sets through [`Command::env`] and [`Command::env_remove`], waits for it, and fails unless the child
//! ran the test and it passed. In the child it returns `true`, and the test body runs.
//!
//! The child shares the parent's test image cache. When the parent has no `MELT_TEST_RUNTIME_ROOT` and `configure`
//! neither sets nor removes it, the child gets it set to the cache the parent resolves (`$XDG_CACHE_HOME/melt`, else
//! `~/.cache/melt`). A child that gets a fresh `XDG_CACHE_HOME` then still finds Postgres and Greenmail where the
//! parent keeps them, and a hand run does not pull them again. A test that needs an isolated cache says so: it sets
//! `MELT_TEST_RUNTIME_ROOT` itself, or removes it with [`Command::env_remove`].
//!
//! ```ignore
//! #[test]
//! fn the_runtime_refuses_a_relative_root() {
//!     if !melt_runtime::testchild::in_child(|c| {
//!         c.env("MELT_TEST_RUNTIME_ROOT", "relative");
//!     }) {
//!         return;
//!     }
//!     // Runs in the child, which has MELT_TEST_RUNTIME_ROOT=relative.
//! }
//! ```

use std::ffi::OsString;
use std::process::Command;

/// Names the test a child process was started for.
const CHILD: &str = "MELT_TEST_CHILD";
/// Names the test image cache (`plain::base_dir`, `testrt::root_dir`).
const RUNTIME_ROOT: &str = "MELT_TEST_RUNTIME_ROOT";

/// The `MELT_TEST_RUNTIME_ROOT` a child started by `cmd` should get so that it shares the parent's image cache, or
/// `None` when it needs none: the parent has one, which the child inherits, or `configure` set or removed it.
fn shared_root(cmd: &Command, parent_root: Option<OsString>) -> Option<OsString> {
    if parent_root.is_some() || cmd.get_envs().any(|(k, _)| k == RUNTIME_ROOT) {
        return None;
    }
    crate::plain::base_dir().ok().map(OsString::from)
}

/// `true` in the child, where the test body runs. In the parent it runs the calling test in a child process whose
/// environment `configure` sets, panics unless that test ran there and passed, and returns `false`.
///
/// The test is found by the name libtest gives the thread it runs on. Call this from the test's own thread.
pub fn in_child(configure: impl FnOnce(&mut Command)) -> bool {
    let current = std::thread::current();
    let name = match current.name() {
        Some(n) if n != "main" => n.to_string(),
        _ => panic!("testchild::in_child must be called on the thread libtest runs the test on"),
    };
    if std::env::var_os(CHILD).is_some_and(|v| v == name.as_str()) {
        return true;
    }
    let exe = std::env::current_exe().expect("this test binary's path");
    let mut cmd = Command::new(exe);
    cmd.args([
        name.as_str(),
        "--exact",
        "--include-ignored",
        "--test-threads=1",
    ]);
    configure(&mut cmd);
    if let Some(root) = shared_root(&cmd, std::env::var_os(RUNTIME_ROOT)) {
        cmd.env(RUNTIME_ROOT, root);
    }
    cmd.env(CHILD, &name);
    let out = cmd.output().expect("start the child test process");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains(&format!("test {name} ... ok")),
        "the child process for {name} failed ({}):\n{stdout}\n{stderr}",
        out.status
    );
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Carries what the parent expects the child's `MELT_TEST_RUNTIME_ROOT` to be.
    const EXPECT: &str = "MELT_TEST_EXPECT_RUNTIME_ROOT";

    fn scratch_cache() -> std::path::PathBuf {
        std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME"))
            .join("tmp")
            .join(format!("melt-testchild-cache-{}", std::process::id()))
    }

    #[test]
    fn a_child_with_a_fresh_cache_home_shares_the_parents_image_cache() {
        // In the parent, the root the child must see: the parent's own, or the cache the parent resolves.
        let expect = std::env::var_os(RUNTIME_ROOT).unwrap_or_else(|| {
            OsString::from(crate::plain::base_dir().expect("a cache directory"))
        });
        if !in_child(|c| {
            c.env("XDG_CACHE_HOME", scratch_cache())
                .env(EXPECT, &expect);
        }) {
            return;
        }
        let got = std::env::var_os(RUNTIME_ROOT).expect("the child got the parent's cache root");
        assert_eq!(Some(got.clone()), std::env::var_os(EXPECT));
        assert_ne!(
            std::path::PathBuf::from(&got),
            std::path::PathBuf::from(std::env::var_os("XDG_CACHE_HOME").unwrap()).join("melt"),
            "the child's fresh cache home is not where its images come from"
        );
        assert_eq!(
            crate::plain::base_dir().unwrap(),
            std::path::PathBuf::from(got)
        );
    }

    #[test]
    fn a_child_that_sets_its_own_root_keeps_it() {
        if !in_child(|c| {
            c.env(RUNTIME_ROOT, "/isolated/root");
        }) {
            return;
        }
        assert_eq!(
            std::env::var_os(RUNTIME_ROOT),
            Some(OsString::from("/isolated/root"))
        );
    }

    #[test]
    fn a_child_that_removes_the_root_gets_none() {
        if !in_child(|c| {
            c.env_remove(RUNTIME_ROOT)
                .env("XDG_CACHE_HOME", scratch_cache());
        }) {
            return;
        }
        assert_eq!(std::env::var_os(RUNTIME_ROOT), None);
    }

    #[test]
    fn the_pass_through_is_only_for_a_parent_without_a_root() {
        let mut plain = Command::new("true");
        plain.env("XDG_CACHE_HOME", "/somewhere");
        assert_eq!(
            shared_root(&plain, Some(OsString::from("/parent"))),
            None,
            "the child inherits the parent's own root"
        );
        assert_eq!(
            shared_root(&plain, None),
            crate::plain::base_dir().ok().map(OsString::from)
        );
        let mut set = Command::new("true");
        set.env(RUNTIME_ROOT, "/mine");
        assert_eq!(shared_root(&set, None), None);
        let mut removed = Command::new("true");
        removed.env_remove(RUNTIME_ROOT);
        assert_eq!(shared_root(&removed, None), None);
    }
}
