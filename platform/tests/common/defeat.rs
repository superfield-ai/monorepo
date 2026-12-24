//! The two Platform builds a defeat run uses (`platform/src/defeat.rs`).
//!
//! The shipped build is the binary cargo builds for these tests, with Platform's default features. It has no
//! defeat hook. The defeat build is `superfield-platform-defeat-hooks`, the same program with the `defeat-hooks`
//! feature. Only it reads `PLATFORM_DEFEAT`, the setting that arms a hook for the whole process. A defeat run
//! stops the shipped server and starts the defeat build on the same database and data directory with one hook
//! armed. No request header and no body field reaches a hook in either build.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;

/// The setting that arms hooks in the defeat build, comma separated. The shipped build never reads it.
pub const ENV: &str = "PLATFORM_DEFEAT";

/// The nine request headers that switched a gate off before the hooks left the request path. A shipped build
/// must treat a request that carries one exactly like a request without it.
pub const OLD_HEADERS: [&str; 9] = [
    "x-defeat-trust-body-tenant",
    "x-defeat-skip-payment-gate",
    "x-defeat-skip-service-enablement",
    "x-defeat-change-usage-identity",
    "x-defeat-publish-metadata-before-bytes",
    "x-defeat-authorize-by-digest",
    "x-defeat-lookup-current-ref",
    "x-defeat-stale-consent",
    "x-defeat-use-permanent-boolean",
];

/// Every old header set to `true`, for a request to the shipped build.
pub fn all_old_headers() -> Vec<(&'static str, &'static str)> {
    OLD_HEADERS.iter().map(|h| (*h, "true")).collect()
}

/// The shipped build.
pub fn shipped() -> &'static Path {
    Path::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
}

/// The defeat build, built once per test process. Always the dev profile: the release profile refuses the feature.
pub fn build() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let out = Command::new(env!("CARGO"))
            .args([
                "build",
                "-q",
                "-p",
                "superfield-platform",
                "--features",
                "defeat-hooks",
                "--bin",
                "superfield-platform-defeat-hooks",
                "--message-format=json",
            ])
            .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for the defeat build");
        assert!(
            out.status.success(),
            "cargo build of superfield-platform-defeat-hooks failed"
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        PathBuf::from(
            stdout
                .lines()
                .filter_map(|l| l.split("\"executable\":\"").nth(1))
                .filter_map(|r| r.split('"').next())
                .find(|p| p.ends_with("/superfield-platform-defeat-hooks"))
                .expect("cargo reported no superfield-platform-defeat-hooks executable"),
        )
    })
}

/// Stop `child` and start `cmd` in its place with `PLATFORM_DEFEAT=hooks`. Answers the new server's port.
/// `cmd` names the build to run and carries every other setting, so the new server reads the same database and
/// data directory.
pub fn respawn(child: &mut Child, mut cmd: Command, hooks: &str) -> u16 {
    let _ = child.kill();
    let _ = child.wait();
    let (new, port) = super::spawn_ready(cmd.env(ENV, hooks));
    *child = new;
    port
}
