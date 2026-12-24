//! Sharp has one store, git (`docs/git-backed-design.md` §1, §14). Its manifest
//! names no database client, no `postgres` feature and no Superfield crate (its one feature,
//! `non-selection-verbs`, gates code and adds no dependency),
//! and the resolved dependency graph holds no `sqlx`.

use std::path::Path;
use std::process::Command;

fn manifest() -> String {
    std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("Cargo.toml"),
    )
    .expect("read Cargo.toml")
}

/// The manifest lines that are not comments.
fn manifest_code() -> Vec<String> {
    manifest()
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

#[test]
fn the_manifest_has_no_database_dependency_and_no_postgres_feature() {
    let code = manifest_code();
    for banned in ["sqlx", "postgres", "sf-db"] {
        let hits: Vec<&String> = code.iter().filter(|l| l.contains(banned)).collect();
        assert!(
            hits.is_empty(),
            "crates/sharp/Cargo.toml must not name {banned:?}: {hits:?}"
        );
    }
}

#[test]
fn the_dependency_graph_holds_no_sqlx() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args([
            "tree",
            "--offline",
            "-p",
            "sharp",
            "-e",
            "all",
            "--prefix",
            "none",
        ])
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .output()
        .expect("run cargo tree");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8_lossy(&out.stdout);
    assert!(
        tree.lines().any(|l| l.starts_with("sharp ")),
        "the tree lists sharp: {tree}"
    );
    let found: Vec<&str> = tree
        .lines()
        .filter(|l| l.starts_with("sqlx") || l.starts_with("sf-db "))
        .collect();
    assert!(
        found.is_empty(),
        "sharp's graph must hold no sqlx or sf-db: {found:?}"
    );
}
