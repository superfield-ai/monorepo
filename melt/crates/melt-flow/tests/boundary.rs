//! The product worker host links no database and no carrier: `cargo tree` for melt-flow with its default features
//! names none of melt-queue, melt-pg, melt-data, melt-auth, melt-telemetry, tonic or prost. It names both shared flow
//! crates, and no crate under `ctl/`. The `api-server` feature (the log app ops) is the one place a database crate may
//! appear, and a worker never turns it on.
//!
//! The rule is a function over `cargo tree` text, so a fixture with a banned crate shows the rule bites.

use std::path::Path;
use std::process::Command;

const BANNED: &[&str] = &[
    "melt-queue",
    "melt-pg",
    "melt-data",
    "melt-auth",
    "melt-telemetry",
    "tonic",
    "prost",
];
const REQUIRED: &[&str] = &["forge-flow", "forge-flow-model"];

/// Every way `tree` (one `name vVERSION (path)` line per crate) breaks the rule.
fn violations(tree: &str) -> Vec<String> {
    let mut found = Vec::new();
    let names: Vec<&str> = tree
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    for banned in BANNED {
        if names.contains(banned) {
            found.push(format!("the tree names {banned}"));
        }
    }
    for required in REQUIRED {
        if !names.contains(required) {
            found.push(format!("the tree does not name {required}"));
        }
    }
    for line in tree.lines() {
        if line.contains("/ctl/") || line.contains("/ctl)") {
            found.push(format!("the tree names a crate under ctl/: {line}"));
        }
    }
    found
}

fn default_tree() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let out = Command::new(cargo)
        .current_dir(root)
        .args([
            "tree",
            "--offline",
            "-q",
            "-p",
            "melt-flow",
            "-e",
            "normal",
            "--prefix",
            "none",
        ])
        .output()
        .expect("cargo tree runs");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("cargo tree prints UTF-8")
}

#[test]
fn default_tree_is_database_free_and_links_the_shared_driver() {
    let tree = default_tree();
    let found = violations(&tree);
    assert!(found.is_empty(), "{found:?}\n{tree}");
}

#[test]
fn the_rule_reports_a_tree_with_a_database_a_carrier_and_a_ctl_crate() {
    let fixture = "melt-flow v0.1.0 (/r/melt/crates/melt-flow)\n\
        forge-flow v0.19.0 (/r/crates/flow)\n\
        melt-pg v0.1.0 (/r/melt/crates/melt-pg)\n\
        tonic v0.12.3\n\
        forge-core v0.19.0 (/r/ctl/crates/core)\n";
    let found = violations(fixture);
    assert!(found.iter().any(|f| f.contains("melt-pg")), "{found:?}");
    assert!(found.iter().any(|f| f.contains("tonic")), "{found:?}");
    assert!(found.iter().any(|f| f.contains("ctl/")), "{found:?}");
    assert!(
        found.iter().any(|f| f.contains("forge-flow-model")),
        "{found:?}"
    );
}
