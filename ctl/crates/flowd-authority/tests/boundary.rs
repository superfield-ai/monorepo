//! Dependency boundary for the authority domain and the wire crates.
//!
//! - `flowd-authority` is transport-neutral: no tonic, prost or hyper, and no
//!   vendor (`forge-agent`), sandbox or plan (`forge-core`) crates.
//! - `forge-flowd-protocol` and `forge-flowd-client` never depend on the
//!   authority domain, nor on vendor or plan crates (dev-dependencies are
//!   exempt: the client's integration tests may wire a real engine).
//!
//! Checked from the crates' own `Cargo.toml` so the rule holds without a
//! resolved lockfile.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};

fn crates_dir() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .expect("crates dir")
        .to_path_buf()
}

/// Dependency names declared under `[dependencies]` and
/// `[build-dependencies]` (not dev-dependencies).
fn declared_dependencies(crate_dir: &str) -> Vec<String> {
    let manifest = crates_dir().join(crate_dir).join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest)
        .unwrap_or_else(|e| panic!("read {}: {e}", manifest.display()));
    let mut names = Vec::new();
    let mut in_scope = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_scope = matches!(line, "[dependencies]" | "[build-dependencies]");
            continue;
        }
        if !in_scope || line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((name, _)) = line.split_once('=') {
            names.push(name.trim().trim_matches('"').to_string());
        }
    }
    names
}

/// The one `forge-flow*` crate the authority domain may use: the pure flow
/// model (types, readiness and transition functions). It spawns nothing,
/// knows no vendor and touches no persistence — its own boundary test says
/// so — and `ctx-operation-runtime` reuses its sequential semantics rather
/// than growing a second scheduler. The executor crate `forge-flow` stays
/// banned.
const ALLOWED_PURE_MODEL: &[&str] = &["forge-flow-model"];

fn assert_no_dependency(crate_dir: &str, forbidden: &[&str]) {
    let deps = declared_dependencies(crate_dir);
    assert!(!deps.is_empty(), "{crate_dir}: no dependencies parsed");
    for dep in &deps {
        if ALLOWED_PURE_MODEL.contains(&dep.as_str()) {
            continue;
        }
        for banned in forbidden {
            assert!(
                dep != banned && !dep.starts_with(&format!("{banned}-")),
                "{crate_dir} must not depend on {dep} (matches banned {banned})"
            );
        }
    }
}

const TRANSPORT: &[&str] = &["tonic", "prost", "hyper", "tonic-build", "prost-build"];
const VENDOR_AND_PLAN: &[&str] = &["forge-agent", "forge-core", "forge-sandbox", "forge-flow"];

#[test]
fn authority_domain_is_transport_neutral() {
    assert_no_dependency("flowd-authority", TRANSPORT);
}

#[test]
fn authority_domain_has_no_vendor_or_plan_dependency() {
    assert_no_dependency("flowd-authority", VENDOR_AND_PLAN);
}

#[test]
fn protocol_crate_is_free_of_authority_vendor_and_plan() {
    assert_no_dependency("flowd-protocol", &["flowd-authority"]);
    assert_no_dependency("flowd-protocol", VENDOR_AND_PLAN);
}

#[test]
fn client_crate_is_free_of_authority_vendor_and_plan() {
    assert_no_dependency("flowd-client", &["flowd-authority"]);
    assert_no_dependency("flowd-client", VENDOR_AND_PLAN);
}

#[test]
fn grpc_adapter_depends_on_the_authority_domain() {
    let deps = declared_dependencies("flowd-proto-grpc");
    assert!(
        deps.iter().any(|d| d == "flowd-authority"),
        "forge-flowd-proto-grpc must call the authority through flowd-authority"
    );
}
