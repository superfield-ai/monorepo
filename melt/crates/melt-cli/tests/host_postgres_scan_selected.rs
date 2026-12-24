//! melt-runtime's host Postgres scan (`melt-runtime/tests/containers_only.rs`) reads this crate's source, so a change
//! to melt-cli alone must run it, although melt-runtime does not depend on melt-cli. CI's selector answers that from
//! `[package.metadata.ci] scans` in melt-runtime's manifest. This test lives here, not beside the scan, so that adding
//! to it does not select every package built on melt-runtime.

use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn a_melt_cli_only_change_selects_the_host_postgres_scan() {
    let repo = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../..");
    let tmp = Path::new(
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
    );
    let meta = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        meta.status.success(),
        "{}",
        String::from_utf8_lossy(&meta.stderr)
    );
    let (meta_file, changed) = (
        tmp.join("scan-selection.json"),
        tmp.join("scan-selection.changed"),
    );
    fs::write(&meta_file, meta.stdout).unwrap();
    fs::write(&changed, "melt/crates/melt-cli/src/deploy.rs\n").unwrap();
    let out = Command::new("python3")
        .arg(repo.join("ci/affected-packages.py"))
        .arg("--metadata")
        .arg(&meta_file)
        .arg("--changed")
        .arg(&changed)
        .args(["--scope", "melt-runtime"])
        .output()
        .unwrap();
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{why}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "melt-runtime\n",
        "{why}"
    );
    assert!(
        why.contains("a file melt-runtime scans in its own tests"),
        "{why}"
    );
}
