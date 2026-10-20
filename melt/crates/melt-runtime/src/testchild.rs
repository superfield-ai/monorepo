//! Run one test again in a child test process with its own environment.
//!
//! A test never changes its own process's environment: `set_var` and `remove_var` in `std::env` race every other
//! thread that reads it, which is undefined behaviour (the workspace `clippy.toml` refuses both). A test that needs
//! a variable in the real process environment, because the code under test or a program it starts reads it there,
//! calls [`in_child`]. In the test process it starts the same test binary on that one test, with the environment
//! `configure` sets through [`Command::env`] and [`Command::env_remove`], waits for it, and fails unless the child
//! ran the test and it passed. In the child it returns `true`, and the test body runs.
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

use std::process::Command;

/// Names the test a child process was started for.
const CHILD: &str = "MELT_TEST_CHILD";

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
