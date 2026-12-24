//! Review finding L9: the checkpoint store and the verifier refuse a seed file
//! that group or other can read, and name the file and mode instead of panicking.

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn run(bin: &str, args: &[&str], mode: u32) -> (Option<i32>, String) {
    let d = std::path::Path::new(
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
    .join(format!("seed-mode-{mode:o}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let seed = d.join("seed");
    std::fs::write(&seed, "11".repeat(32)).unwrap();
    std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(mode)).unwrap();
    let o = Command::new(bin)
        .args(args)
        .args(["--seed-file", seed.to_str().unwrap()])
        .output()
        .unwrap();
    (o.status.code(), String::from_utf8_lossy(&o.stderr).into())
}

#[test]
fn a_world_readable_seed_file_is_refused_by_both_services() {
    let store = &*std::env::var("CARGO_BIN_EXE_ccsd-checkpoint-store")
        .unwrap()
        .leak();
    let (code, err) = run(
        store,
        &[
            "--sink",
            "/nonexistent/s",
            "--head-dir",
            "/nonexistent/h",
            "--socket",
            "/nonexistent/x",
        ],
        0o644,
    );
    assert_eq!(code, Some(2), "{err}");
    assert!(
        err.contains("seed file refused") && err.contains("0644"),
        "{err}"
    );
    let ver = &*std::env::var("CARGO_BIN_EXE_ccsd-audit-verifier")
        .unwrap()
        .leak();
    let (code, err) = run(
        ver,
        &[
            "--serve",
            "/nonexistent/v.sock",
            "--sink",
            "/nonexistent/s",
            "--key-id",
            &"00".repeat(16),
        ],
        0o644,
    );
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("seed file refused"), "{err}");
}
