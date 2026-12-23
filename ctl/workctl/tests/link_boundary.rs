//! Link boundary (`forge-ci-drops-flowd-server-link`, step 4 of the control
//! flow design): `technical/flowd.md` says workctl never links flowd's server
//! side. `cargo tree -e normal` for `workctl` must list no package named exactly
//! `forge-flowd`. The client crates (`forge-flowd-client`,
//! `forge-flowd-protocol`, `forge-flowd-proto-grpc`) are allowed.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME before any test
// thread starts. The constructor pins CARGO_HOME to the real one first.
forge_core::scratch_home_ctor!();

use std::process::Command;

const PACKAGE: &str = "workctl";
const RULE: &str = "technical/flowd.md: workctl never links flowd's server side \
(the forge-flowd crate); only the client and protocol crates may be linked";

/// The package names in a `cargo tree --prefix none --format '{p}'` listing
/// that are exactly `forge-flowd`.
fn server_crate_lines(tree: &str) -> Vec<&str> {
    tree.lines()
        .map(str::trim)
        .filter(|l| l.split_whitespace().next() == Some("forge-flowd"))
        .collect()
}

/// The violation message for a listing, or `None` when the tree is clean.
fn violation(package: &str, tree: &str) -> Option<String> {
    let bad = server_crate_lines(tree);
    if bad.is_empty() {
        return None;
    }
    Some(format!(
        "{package} links the forge-flowd server crate ({}). Rule, {RULE}. \
         Move what it needs to forge-core or forge-flowd-protocol, or make the \
         dependency dev-only.",
        bad.join("; ")
    ))
}

#[test]
fn workctl_links_no_normal_dependency_path_to_the_flowd_server_crate() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args(["tree", "--offline", "-p", PACKAGE, "-e", "normal"])
        .args(["--prefix", "none", "--format", "{p}"])
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .output()
        .expect("run cargo tree");
    assert!(
        out.status.success(),
        "cargo tree for {PACKAGE} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8_lossy(&out.stdout);
    assert!(
        tree.lines().any(|l| !l.trim().is_empty()),
        "cargo tree for {PACKAGE} printed nothing, so the check proves nothing"
    );
    if let Some(msg) = violation(PACKAGE, &tree) {
        panic!("{msg}");
    }
}

/// Defeat run: a tree that lists the server crate is a violation naming it.
#[test]
fn a_tree_listing_the_server_crate_is_a_violation() {
    let tree = "workctl v0.19.0 (/x/crates/workctl)\nforge-ci v0.19.0 (/x/crates/ci)\n\
                forge-flowd v0.19.0 (/x/crates/flowd)\nring v0.17.8\n";
    let msg = violation(PACKAGE, tree).expect("the server crate must be refused");
    assert!(msg.contains("forge-flowd"), "{msg}");
    assert!(msg.contains("technical/flowd.md"), "{msg}");
}

/// The client side shares the `forge-flowd` prefix and must not trip the check.
#[test]
fn the_client_and_protocol_crates_are_not_a_violation() {
    let tree = "forge-flowd-protocol v0.19.0 (/x/crates/flowd-protocol)\n\
                forge-flowd-client v0.19.0 (/x/crates/flowd-client)\n\
                forge-flowd-proto-grpc v0.19.0 (/x/crates/flowd-proto-grpc)\n";
    assert_eq!(violation(PACKAGE, tree), None);
}
