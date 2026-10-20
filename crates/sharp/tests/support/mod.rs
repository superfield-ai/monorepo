//! Toolchain checks shared by Sharp's integration and scenario tests.
//!
//! A test that needs `rust-analyzer` or `cargo` calls [`require_tool`] first.
//! A missing or broken tool fails the test with the tool's name. No test is
//! `#[ignore]`d or returns early for a missing toolchain: a green
//! `cargo test -p sharp` means the merge guarantee ran. The CI image installs
//! both tools at build time (`ci/Dockerfile`).

#![allow(dead_code)]

use std::path::PathBuf;
use std::process::Command;

/// How to install rust-analyzer when [`require_tool`] cannot find it.
pub const RUST_ANALYZER_HINT: &str =
    "install it with `rustup component add rust-analyzer` (the CI image does this at build time)";

/// How to install cargo when [`require_tool`] cannot find it.
pub const CARGO_HINT: &str = "install a Rust toolchain with rustup";

/// Find `name` on `PATH` and prove it runs with `--version`.
///
/// Returns the absolute path, so a test can hand the exact binary it checked
/// to the code under test. Panics with the tool's name and `hint` when the
/// tool is absent or fails to run. A rustup proxy whose component is not
/// installed fails here, not halfway through a merge.
pub fn require_tool(name: &str, hint: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let Some(bin) = std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
    else {
        panic!("required tool `{name}` is not on PATH; {hint}");
    };
    match Command::new(&bin).arg("--version").output() {
        Ok(out) if out.status.success() => bin,
        Ok(out) => panic!(
            "required tool `{name}` at {} does not run: `--version` exited with {}: {}; {hint}",
            bin.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => panic!(
            "required tool `{name}` at {} does not run: {e}; {hint}",
            bin.display()
        ),
    }
}

/// [`require_tool`] for `rust-analyzer`.
pub fn require_rust_analyzer() -> PathBuf {
    require_tool("rust-analyzer", RUST_ANALYZER_HINT)
}

/// [`require_tool`] for `cargo`, which the `cargo check` gate runs.
pub fn require_cargo() -> PathBuf {
    require_tool("cargo", CARGO_HINT)
}
