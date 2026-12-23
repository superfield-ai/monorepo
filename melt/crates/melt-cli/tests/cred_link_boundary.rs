//! Only the `melt` program links CCSD's programs (owner decision, 21 December 2026, `melt/docs/decisions.md`, "`melt-cred`
//! is a pass-through of CCSD, and Melt ships CCSD"). An application that linked `ccsd-core` would hold the keys CCSD
//! keeps from it.
//!
//! `scripts/check-product-deps.py` compares products, so it cannot tell `melt-cli` from another Melt crate. This test
//! can: it reads `cargo tree -e normal` of every package of the workspace, with its default features.
//!
//! The rule is a function over `cargo tree` text, so a fixture with a banned crate shows the rule bites.
//!
//! Defeat run, by hand: add `ccsd-core` under `[dependencies]` of `melt/crates/melt-cred/Cargo.toml`, and
//! `only_the_melt_program_links_ccsd_core` fails naming `melt-cred`.

use std::path::Path;
use std::process::Command;

/// CCSD's programs, as library crates.
const PROGRAMS: [&str; 2] = ["ccsd-core", "ccsd-audit"];

/// Every way the normal tree of `package` breaks the rule. `tree` is one `name vVERSION (path)` line per crate, and
/// `in_ccsd` says that the package lives under `ccsd/`.
fn violations(package: &str, in_ccsd: bool, tree: &str) -> Vec<String> {
    let names: Vec<&str> = tree
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    let mut found = Vec::new();
    let mut banned = |krate: &str| found.push(format!("{package} links {krate}"));
    if package != "melt-cli" && names.contains(&"melt-cli") {
        banned("melt-cli");
    }
    if package == "melt-cred" {
        let mut others: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| n.starts_with("ccsd-") && *n != "ccsd-protocol")
            .collect();
        others.sort_unstable();
        others.dedup();
        others.into_iter().for_each(&mut banned);
    } else if package != "melt-cli" && !in_ccsd {
        PROGRAMS
            .into_iter()
            .filter(|p| names.contains(p))
            .for_each(&mut banned);
    }
    let required: &[&str] = match package {
        "melt-cli" => &PROGRAMS,
        "melt-cred" => &["ccsd-protocol"],
        _ => &[],
    };
    for krate in required.iter().filter(|r| !names.contains(r)) {
        found.push(format!("{package} does not link {krate}"));
    }
    found
}

fn cargo(args: &[&str]) -> String {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let out = Command::new(cargo)
        .current_dir(
            Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../.."),
        )
        .args(args)
        .output()
        .expect("cargo runs");
    assert!(
        out.status.success(),
        "cargo {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("cargo prints UTF-8")
}

#[test]
fn only_the_melt_program_links_ccsd_core() {
    let metadata: serde_json::Value = serde_json::from_str(&cargo(&[
        "metadata",
        "--offline",
        "--no-deps",
        "--format-version",
        "1",
    ]))
    .expect("cargo metadata prints JSON");
    let root = metadata["workspace_root"].as_str().unwrap();
    let packages = metadata["packages"].as_array().unwrap();
    let ccsd = Path::new(root).join("ccsd");

    let mut found = Vec::new();
    let mut seen = Vec::new();
    for p in packages {
        let text = |key: &str| p[key].as_str().unwrap();
        let name = text("name");
        let tree = cargo(&[
            "tree",
            "--offline",
            "-q",
            "-e",
            "normal",
            "--prefix",
            "none",
            "-p",
            text("id"),
        ]);
        assert_eq!(tree.split_whitespace().next(), Some(name), "{tree}");
        found.extend(violations(
            name,
            Path::new(text("manifest_path")).starts_with(&ccsd),
            &tree,
        ));
        seen.push(name);
    }
    for name in ["melt-cli", "melt-cred", "superfield-platform", "ccsd-core"] {
        assert!(seen.contains(&name), "{name} was not checked: {seen:?}");
    }
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn the_rule_bites_on_a_fixture() {
    let melt_cred = "melt-cred v0.5.0 (/r/melt/crates/melt-cred)\n\
        ccsd-protocol v0.1.0 (/r/ccsd/crates/protocol)\n\
        zeroize v1.9.0\n";
    assert!(violations("melt-cred", false, melt_cred).is_empty());
    let linked = format!("{melt_cred}ccsd-core v0.1.0 (/r/ccsd/crates/core)\n");
    assert_eq!(
        violations("melt-cred", false, &linked),
        ["melt-cred links ccsd-core"]
    );
    let policy = format!("{melt_cred}ccsd-policy v0.1.0 (/r/ccsd/crates/policy)\n");
    assert_eq!(
        violations("melt-cred", false, &policy),
        ["melt-cred links ccsd-policy"]
    );
    assert_eq!(
        violations("melt-cred", false, "melt-cred v0.5.0\n"),
        ["melt-cred does not link ccsd-protocol"]
    );

    let app = "app v0.1.0 (/r/app)\nmelt-cli v0.5.0\nccsd-core v0.1.0\nccsd-audit v0.1.0\n";
    assert_eq!(
        violations("app", false, app),
        [
            "app links melt-cli",
            "app links ccsd-core",
            "app links ccsd-audit"
        ]
    );
    assert_eq!(
        violations("ccsd-audit", true, app),
        ["ccsd-audit links melt-cli"]
    );
    assert_eq!(
        violations("melt-cli", false, "melt-cli v0.5.0\nccsd-core v0.1.0\n"),
        ["melt-cli does not link ccsd-audit"]
    );
}
