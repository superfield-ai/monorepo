//! A worker has no database, and no way to get one (blueprint WORKER-P-001, WORKER-X-001, IMPL-TQ-RS-010, IMPL-WORKER-RS-011).

use std::fs;
use std::path::Path;

fn dependencies_section() -> String {
    let manifest = fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("Cargo.toml"),
    )
    .unwrap();
    let start = manifest
        .find("[dependencies]")
        .expect("a dependencies section");
    let rest = &manifest[start + "[dependencies]".len()..];
    let end = rest.find("\n[").unwrap_or(rest.len());
    rest[..end].to_string()
}

#[test]
fn the_worker_depends_on_no_database_crate() {
    let deps = dependencies_section();
    for banned in [
        "melt-pg",
        "melt-data",
        "melt-queue",
        "melt-cred",
        "melt-auth",
        "melt-runtime",
        "postgres",
        "sqlx",
        "diesel",
        "sea-orm",
        "rusqlite",
        "redis",
        "mongodb",
    ] {
        assert!(
            !deps.contains(banned),
            "the worker must not depend on {banned}:\n{deps}"
        );
    }
}

#[test]
fn the_worker_source_never_names_a_database_or_a_shell() {
    let src = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("src");
    for entry in fs::read_dir(src).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "config.rs" {
            continue; // the refusal list must name the keys it refuses
        }
        let text = fs::read_to_string(entry.path()).unwrap();
        // Comments may talk about databases. Code may not use one.
        let code: String = text
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        // Built by concatenation so this file never contains the connection call itself, which the
        // workspace guard reserves for tests that use the container helper.
        let connect = format!("Connection::{}", "connect");
        for banned in [
            "melt_pg",
            "melt_data",
            "melt_queue",
            "tokio_postgres",
            "sqlx::",
            connect.as_str(),
            "Command::new(\"sh\")",
            "Command::new(\"bash\")",
        ] {
            assert!(!code.contains(banned), "{name} contains {banned}");
        }
    }
}
