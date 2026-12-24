//! A database-free worker can take melt-etl's sources with the `store` feature off (melt/docs/design/etl.md).
//!
//! The fixture is `no-store-probe`, its own Cargo workspace that takes melt-etl with `default-features = false`, so no
//! other crate in the monorepo can turn `store` back on through feature unification. This test runs `cargo tree` on
//! it and refuses any database crate in its normal dependency graph, then runs the probe's own tests, which list a
//! source, build an `HttpApiSource`, and check a runner `Config` against it.
//!
//! Both run offline and `--locked` against the probe's own `Cargo.lock`. When a melt-etl or melt-http dependency
//! changes, refresh it: copy the root `Cargo.lock` into the probe and run `cargo tree --offline` there once.
//!
//! Defeat run: import `melt_pg` from `src/http.rs` again and this test fails, because the probe no longer builds.
//! Add async-imap back to melt-etl and `the_lockfile_holds_no_imap_client` fails.
//!
//! The IMAP client left Melt (melt/docs/decisions.md, 22 December 2026), so the root `Cargo.lock` holds none of it, and
//! melt-etl's only features are `default` and `store`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Crates that hold or reach a database or the KMS. None may be in the probe's tree.
const BANNED: &[&str] = &[
    "melt-pg",
    "melt-cred",
    "melt-auth",
    "melt-data",
    "melt-queue",
    "melt-runtime",
];

/// The IMAP client, its parser, and the unmaintained crate it brought (RUSTSEC-2026-0441).
const NO_IMAP: &[&str] = &["async-imap", "imap-proto", "pin-utils"];

fn probe_manifest() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("no-store-probe/Cargo.toml")
}

fn cargo(args: &[&str]) -> (bool, String) {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    // Its own target dir: the cargo running this test holds the lock on the outer one.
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
    .join("no-store-probe");
    let manifest = probe_manifest();
    let out = Command::new(cargo)
        .args(args)
        .arg("--manifest-path")
        .arg(&manifest)
        .args(["--offline", "--locked"])
        .env("CARGO_TARGET_DIR", &target)
        .output()
        .expect("cargo runs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
fn the_probe_tree_has_no_database_crate() {
    let (ok, tree) = cargo(&["tree", "-q", "-e", "normal", "--prefix", "none"]);
    assert!(ok, "cargo tree on the probe failed:\n{tree}");
    let names: Vec<&str> = tree
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    // Not vacuous: the tree is the probe's, and melt-etl and its HTTP client are in it.
    for present in ["melt-etl-no-store-probe", "melt-etl", "melt-http"] {
        assert!(
            names.contains(&present),
            "{present} is missing from the probe tree:\n{tree}"
        );
    }
    for banned in BANNED {
        assert!(
            !names.contains(banned),
            "{banned} is in the dependency tree of melt-etl with default features off:\n{tree}"
        );
    }
}

#[test]
fn the_probe_builds_and_its_tests_pass_without_the_store() {
    let (ok, out) = cargo(&["test", "-q"]);
    assert!(
        ok,
        "the no-store probe does not build or its tests fail:\n{out}"
    );
    assert!(
        out.contains("2 passed"),
        "the probe's two tests did not both run:\n{out}"
    );
}

#[test]
fn the_lockfile_holds_no_imap_client() {
    let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../../Cargo.lock");
    let lock = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let names: Vec<&str> = lock
        .lines()
        .filter_map(|l| l.strip_prefix("name = \"")?.strip_suffix('"'))
        .collect();
    // Not vacuous: the file read is the lockfile that holds melt-etl.
    assert!(
        names.contains(&"melt-etl"),
        "melt-etl is not in {}",
        path.display()
    );
    for banned in NO_IMAP {
        assert!(
            !names.contains(banned),
            "{banned} is in the root Cargo.lock"
        );
    }
}

#[test]
fn melt_etl_features_are_default_and_store() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .args(["--offline", "--locked", "--manifest-path"])
        .arg(Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("Cargo.toml"))
        .output()
        .expect("cargo runs");
    assert!(
        out.status.success(),
        "cargo metadata failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    let etl = meta["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .find(|p| p["name"] == "melt-etl")
        .expect("melt-etl in cargo metadata");
    assert_eq!(
        etl["features"],
        serde_json::json!({"default": ["store"], "store": ["dep:melt-pg", "dep:melt-cred"]})
    );
}
