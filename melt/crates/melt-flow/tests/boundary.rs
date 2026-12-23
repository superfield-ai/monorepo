//! The product worker host links no database and no carrier: `cargo tree` for melt-flow with its default features
//! names none of melt-queue, melt-pg, melt-data, melt-auth, melt-telemetry or tonic. It names both shared flow
//! crates, and no crate under `ctl/`.
//!
//! `prost` is the one carrier name that cannot be absent as the feature's criterion words it. The required model
//! client, `melt-inference`, links `anomaly`, and `anomaly` links `prost` 0.14 for its OTLP codec. So the rule is that
//! `prost` has no dependent but `anomaly`: melt-flow itself links no protobuf, and the removed flowd carrier (`tonic`
//! with `prost` 0.13) is gone. The `api-server` feature (the log app ops) is the one place a database crate may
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

/// The crates that depend directly on `prost`, from `cargo tree -i prost` text, that are not `anomaly`.
fn prost_dependents_but_anomaly(inverse: &str) -> Vec<String> {
    inverse
        .lines()
        .filter_map(|l| l.strip_prefix("├── ").or_else(|| l.strip_prefix("└── ")))
        .filter_map(|l| l.split_whitespace().next())
        .filter(|name| *name != "anomaly")
        .map(str::to_string)
        .collect()
}

fn cargo_tree(args: &[&str]) -> String {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../..");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let out = Command::new(cargo)
        .current_dir(root)
        .args(["tree", "--offline", "-q", "-p", "melt-flow", "-e", "normal"])
        .args(args)
        .output()
        .expect("cargo tree runs");
    assert!(
        out.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("cargo tree prints UTF-8")
}

fn default_tree() -> String {
    cargo_tree(&["--prefix", "none"])
}

#[test]
fn default_tree_is_database_free_and_links_the_shared_driver() {
    let tree = default_tree();
    let found = violations(&tree);
    assert!(found.is_empty(), "{found:?}\n{tree}");
    let inverse = cargo_tree(&["-i", "prost"]);
    let others = prost_dependents_but_anomaly(&inverse);
    assert!(
        others.is_empty(),
        "prost has dependents besides anomaly: {others:?}\n{inverse}"
    );
}

#[test]
fn the_prost_rule_reports_a_direct_protobuf_link() {
    let fixture =
        "prost v0.13.5\n├── anomaly v0.1.0 (/r/anomaly)\n└── melt-flow v0.1.0 (/r/melt-flow)\n";
    assert_eq!(prost_dependents_but_anomaly(fixture), ["melt-flow"]);
    assert!(
        prost_dependents_but_anomaly("prost v0.14.4\n└── anomaly v0.1.0 (/r/anomaly)\n").is_empty()
    );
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
