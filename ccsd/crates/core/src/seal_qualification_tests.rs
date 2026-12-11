//! The qualification suite against the software seal, in every `cargo test`,
//! and its defeat run: with the binding check off the suite fails by name.

use super::qualify;
use crate::seal::{SoftwareSeal, DEFEAT_BINDING};
use std::os::unix::fs::PermissionsExt;

fn seal() -> (tempfile::TempDir, SoftwareSeal) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let s = SoftwareSeal::create(&d.path().join("kek")).unwrap();
    (d, s)
}

#[test]
fn the_software_seal_passes_the_qualification_suite() {
    let (_a, a) = seal();
    let (_b, b) = seal();
    let report = qualify(&a, &b).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(report.len(), 7, "{report:#?}");
    assert!(report.iter().all(|l| l.starts_with("PASS ")), "{report:#?}");
}

#[test]
fn defeat_run_a_seal_that_authenticates_no_binding_fails_the_suite() {
    let (_a, a) = seal();
    let (_b, b) = seal();
    DEFEAT_BINDING.with(|c| c.set(true));
    let out = qualify(&a, &b);
    DEFEAT_BINDING.with(|c| c.set(false));
    let e = out.expect_err("a seal without the binding passed qualification");
    assert!(e.starts_with("FAIL binding"), "{e}");
}
