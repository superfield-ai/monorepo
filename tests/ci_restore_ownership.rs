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
        forge_test_skip::skipping!("docker is not available");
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

/// `ci-entrypoint-root-passwd-entry`: the entrypoint's nss_wrapper passwd
/// file names uid 0 whenever the process is root (so a command kept as root
/// resolves its own user) and the caller's uid whenever one was given.
#[test]
fn the_entrypoint_passwd_file_names_root_and_the_caller() {
    if !docker_available() {
        forge_test_skip::skipping!("docker is not available");
        return;
    }
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("ci/docker-entrypoint.sh");
    let run = |keep_root: bool| -> String {
        let mut args = vec![
            "run".to_string(),
            "--rm".to_string(),
            "-v".to_string(),
            format!("{}:/entry:ro", entry.display()),
            "-e".to_string(),
            "FORGE_CI_UID=4242".to_string(),
            "-e".to_string(),
            "FORGE_CI_GID=4243".to_string(),
        ];
        if keep_root {
            args.push("-e".to_string());
            args.push("FORGE_CI_KEEP_ROOT=1".to_string());
        }
        args.extend([
            "busybox:1.36".to_string(),
            "sh".to_string(),
            "/entry".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            // setpriv is absent in busybox, so the drop branch cannot exec;
            // print the files from a trap-free position by running inline.
            "cat /tmp/forgectl-passwd /tmp/forgectl-group".to_string(),
        ]);
        let out = Command::new("docker")
            .args(&args)
            .output()
            .expect("docker runs");
        format!(
            "{}\n--stderr--\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    let kept = run(true);
    assert!(
        kept.contains("root:x:0:0:"),
        "root kept must name uid 0: {kept}"
    );
    assert!(
        kept.contains("forgectl-ci:x:4242:4243:"),
        "caller entry missing: {kept}"
    );
    assert!(
        kept.contains("root:x:0:\n") && kept.contains("forgectl-ci:x:4243:"),
        "{kept}"
    );
}

/// `rust-efficient-build-defaults`: the image's entrypoint layers the measured
/// Rust settings through cargo's user-level config, never a project's
/// Cargo.toml: installed by default, absent when `FORGE_RUST_DEFAULTS=0`, and
/// a config the project (or an earlier step) already has is left alone.
#[test]
fn the_entrypoint_installs_the_rust_defaults_unless_off_or_a_config_exists() {
    if !docker_available() {
        forge_test_skip::skipping!("docker is not available");
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let entry = root.join("ci/docker-entrypoint.sh");
    let defaults = root.join("ci/rust-defaults.config.toml");
    let run = |env: &[&str], pre: &str| -> String {
        let mut args = vec![
            "run".to_string(),
            "--rm".to_string(),
            "-v".to_string(),
            format!("{}:/entry:ro", entry.display()),
            "-v".to_string(),
            format!(
                "{}:/usr/local/share/forge/rust-defaults.config.toml:ro",
                defaults.display()
            ),
            "-e".to_string(),
            "CARGO_HOME=/tmp/ch".to_string(),
        ];
        for e in env {
            args.push("-e".to_string());
            args.push((*e).to_string());
        }
        args.extend([
            "busybox:1.36".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "mkdir -p /tmp/ch; {pre}; sh /entry sh -c 'cat /tmp/ch/config.toml 2>/dev/null || echo NONE'"
            ),
        ]);
        let out = Command::new("docker")
            .args(&args)
            .output()
            .expect("docker runs");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let installed = run(&[], "true");
    assert!(
        installed.contains("incremental = false"),
        "default install missing: {installed}"
    );
    assert!(
        installed.contains("compress-debug-sections=zstd"),
        "{installed}"
    );
    let off = run(&["FORGE_RUST_DEFAULTS=0"], "true");
    assert!(
        off.trim() == "NONE",
        "FORGE_RUST_DEFAULTS=0 must install nothing: {off}"
    );
    let mine = run(
        &[],
        "echo '# a project config of its own' > /tmp/ch/config.toml",
    );
    assert!(
        mine.contains("a project config of its own") && !mine.contains("incremental = false"),
        "an existing config must be left alone: {mine}"
    );
}
