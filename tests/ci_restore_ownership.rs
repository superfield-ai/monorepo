//! `ci-container-drops-root`: `ci/restore-ownership.sh` gives every
//! root-owned file under the named paths back to the caller, and leaves the
//! caller's own files alone. Exercised as root inside a throwaway container
//! because only root can create a root-owned file to hand back; skipped
//! where docker is unavailable, like the other container tests here.

use std::path::Path;
use std::process::Command;

fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn root_owned_files_under_the_named_paths_are_given_back_to_the_caller() {
    if !docker_available() {
        eprintln!("skipping: docker is not available");
        return;
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("ci/restore-ownership.sh");
    // The caller is whatever uid runs this test; the container writes as root
    // into a tmpfs it owns, then the script hands the files back.
    let out = Command::new("docker")
        .args([
            "run",
            "--rm",
            "-v",
            &format!("{}:/restore:ro", script.display()),
            "busybox:1.36",
            "sh",
            "-ec",
            "mkdir -p /ws/target/deps /cache/registry && \
             echo a > /ws/target/deps/lib.rlib && echo b > /cache/registry/index && \
             mkdir -p /ws/untouched && echo c > /ws/untouched/mine && chown 4242:4242 /ws/untouched/mine && \
             sh /restore 1234 5678 /ws /cache && \
             stat -c '%u:%g %n' /ws/target/deps/lib.rlib /cache/registry/index /ws /ws/untouched/mine",
        ])
        .output()
        .expect("docker runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(
        stdout.contains("1234:5678 /ws/target/deps/lib.rlib"),
        "{stdout}"
    );
    assert!(
        stdout.contains("1234:5678 /cache/registry/index"),
        "{stdout}"
    );
    assert!(stdout.contains("1234:5678 /ws\n"), "{stdout}");
    assert!(
        stdout.contains("4242:4242 /ws/untouched/mine"),
        "a file the caller already owned must not be touched: {stdout}"
    );
}
