//! The shipped `fastenv record-profile` (feature `fastenv-serve-pulls-layout-from-node-registry`).
//!
//! Canonical docs: "Recording the native-service run" in `crates/fastenv/docs/service-seam.md`.
//!
//! Everywhere, the CI lane included: a launcher that cannot be used is refused by name, with a
//! non-zero exit and no run written. At grant tier (`grant_host_*`, `FASTENV_HOST_GRANT=1`, named in
//! `ci/not-run-in-ci.tsv`): a copy of the binary outside the checkout records a run that passes the
//! gate `fastenv serve` applies. Advisory developer-host evidence, never protected-runner proof.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use fastenv::grant::GRANT_PATH;

/// A short private directory under `$HOME/tmp`, outside the checkout.
fn home_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("rpt-{tag}-"))
        .tempdir_in(&base)
        .unwrap()
}

fn record(binary: &Path, dir: &Path, extra: &[&str]) -> Output {
    Command::new(binary)
        .arg("record-profile")
        .arg("--out")
        .arg(dir.join("evidence"))
        .arg("--work")
        .arg(dir.join("w"))
        .args(extra)
        .current_dir(dir)
        .env_clear()
        .env("HOME", std::env::var_os("HOME").expect("HOME"))
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("run fastenv record-profile")
}

#[test]
fn record_profile_refuses_an_unusable_launcher_by_name() {
    let dir = home_dir("refuse");
    let absent = dir.path().join("no-such-fastenv-ns");
    for (launcher, name) in [
        (absent.as_path(), "launcher-unreadable"),
        (Path::new("/bin/true"), "launcher-lacks-features"),
    ] {
        let o = record(
            Path::new(env!("CARGO_BIN_EXE_fastenv")),
            dir.path(),
            &["--launcher", launcher.to_str().unwrap()],
        );
        let err = String::from_utf8_lossy(&o.stderr);
        println!("{}: {err}", o.status);
        assert_eq!(o.status.code(), Some(1), "{err}");
        assert!(err.contains(name), "{name}: {err}");
        assert!(o.stdout.is_empty(), "no run path is printed: {o:?}");
        assert!(!dir.path().join("evidence").exists(), "no run is written");
    }
}

#[test]
fn grant_host_record_profile_from_a_copy_outside_the_checkout_records_a_run_serve_accepts() {
    let name =
        "grant_host_record_profile_from_a_copy_outside_the_checkout_records_a_run_serve_accepts";
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        eprintln!(
            "not run: {name}: needs the installed fastenv-ns with its AppArmor userns grant, \
             set FASTENV_HOST_GRANT=1 on a grant host"
        );
        return;
    }
    let dir = home_dir("copy");
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    assert!(
        !dir.path().starts_with(checkout),
        "{}",
        dir.path().display()
    );
    let copy = dir.path().join("fastenv");
    std::fs::copy(env!("CARGO_BIN_EXE_fastenv"), &copy).unwrap();
    let o = record(&copy, dir.path(), &[]);
    let (out, err) = (
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr),
    );
    // The case summary and the printed path, without the server's own log lines.
    for line in err.lines().filter(|l| !l.starts_with('{')) {
        println!("{line}");
    }
    println!("{}: {out}", o.status);
    assert!(o.status.success(), "record-profile: {err}");
    assert_eq!(out.lines().count(), 1, "stdout is the path alone: {out}");
    let printed = PathBuf::from(out.trim());
    assert!(printed.starts_with(dir.path()), "{}", printed.display());
    // The check `fastenv serve` makes of the file its operator names.
    let proven =
        fastenv::wire_serve::proven_profile_evidence(&printed, Path::new(GRANT_PATH)).unwrap();
    assert_eq!(proven, "native-service");
}
