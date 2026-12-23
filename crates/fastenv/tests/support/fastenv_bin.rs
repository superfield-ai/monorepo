// The `fastenv` program the tests that start it run.
//
// By default the program is built by crates/fastenv-cli, so `cargo test -p fastenv` does not build it
// itself: this helper runs `cargo build -p fastenv-cli --bin fastenv` into this run's target directory
// and profile, once per test process. With `redesign-pending` the program is this package's own bin.

/// The path of the `fastenv` program.
#[cfg(feature = "redesign-pending")]
pub fn path() -> &'static str {
    (&*std::env::var("CARGO_BIN_EXE_fastenv").unwrap().leak())
}

/// The path of the `fastenv` program, built first.
#[cfg(not(feature = "redesign-pending"))]
pub fn path() -> &'static str {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(build)
}

#[cfg(not(feature = "redesign-pending"))]
fn build() -> String {
    use std::path::Path;
    // This test runs from <target>[/<triple>]/<profile>/deps/.
    let exe = std::env::current_exe().expect("the test's own path");
    let profile_dir = exe
        .parent()
        .and_then(Path::parent)
        .expect("a profile directory");
    let target = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .parent()
    .expect("a target directory");
    let profile = match profile_dir.file_name().and_then(|n| n.to_str()) {
        Some("debug") => "dev",
        Some(name) => name,
        None => panic!("no profile name in {}", profile_dir.display()),
    };
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").into());
    let mut cmd = std::process::Command::new(cargo);
    cmd.args(["build", "--locked", "-p", "fastenv-cli", "--bin", "fastenv"])
        .args(["--profile", profile, "--target-dir"])
        .arg(target)
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let parent = profile_dir.parent().expect("a parent of the profile");
    if parent != target {
        cmd.arg("--target")
            .arg(parent.file_name().expect("a target triple"));
    }
    let status = cmd.status().expect("run cargo build -p fastenv-cli");
    assert!(status.success(), "cargo build -p fastenv-cli failed");
    let bin = profile_dir.join("fastenv");
    assert!(bin.is_file(), "no {}", bin.display());
    bin.into_os_string()
        .into_string()
        .expect("a UTF-8 target directory")
}
