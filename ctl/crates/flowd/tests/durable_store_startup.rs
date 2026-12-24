//! `flowd-durable-store-open-failure-loud`: a durable root flowd cannot open
//! is a named startup refusal, before the socket is bound. It used to be
//! opened with `.ok()`, so flowd ran with no durable store and said nothing.
//!
//! The unopenable root is a path whose parent is a regular file, which no
//! uid can create, root included. Needs no docker: the refusal comes first.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../..")
        .canonicalize()
        .unwrap()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "flowd-durable-startup-itest-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn an_unopenable_durable_root_refuses_to_start_by_name_without_binding() {
    let scratch = Scratch::new("unopenable");
    let prefix = scratch.0.join("root");
    let install = Command::new("bash")
        .arg(repo_root().join("scripts/install-flowd.sh"))
        .args(["--profile", "developer", "--prefix"])
        .arg(&prefix)
        .arg("--binary")
        .arg(&*std::env::var("CARGO_BIN_EXE_flowd").unwrap().leak())
        .env("HOME", &scratch.0)
        .output()
        .expect("run the developer install");
    assert!(
        install.status.success(),
        "developer install failed: {}",
        String::from_utf8_lossy(&install.stderr)
    );

    let blocker = scratch.0.join("not-a-dir");
    std::fs::write(&blocker, b"a regular file").unwrap();
    let durable_root = blocker.join("durable");
    let config_path = prefix.join("etc/flowd/config.yaml");
    let config = std::fs::read_to_string(&config_path).unwrap();
    let seeded = format!("durable_root: {}/var/lib/flowd/durable\n", prefix.display());
    assert!(config.contains(&seeded), "{config}");
    let config = config.replace(
        &seeded,
        &format!("durable_root: {}\n", durable_root.display()),
    );
    std::fs::write(&config_path, config).unwrap();

    let output = Command::new(&*std::env::var("CARGO_BIN_EXE_flowd").unwrap().leak())
        .arg("--config")
        .arg(&config_path)
        .env("HOME", &scratch.0)
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CACHE_HOME")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run the real flowd binary");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "must refuse: {stderr}");
    let expected = format!(
        "flowd: refusing to start: durable store: cannot open durable_root {}: ",
        durable_root.display()
    );
    assert!(stderr.contains(&expected), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "set `durable_root:` in {} to one that is",
            config_path.display()
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("flowd: listening on"), "{stderr}");
    assert!(!prefix.join("run/flowd/flowd.sock").exists());
}
