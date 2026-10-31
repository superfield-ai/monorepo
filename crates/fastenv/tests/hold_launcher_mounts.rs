//! `fastenv-hold-launcher-mounts-implementation`: the production launcher and `fastenv serve`'s wire
//! server, at host tier.
//!
//! Canonical doc: "The production launcher, as implemented" in `crates/fastenv/docs/service-seam.md`.
//!
//! Evidence label: advisory. The server runs on the fixture host (a fixture cgroup tree) and the launcher
//! is `NsHold` given a stated feature list, so no job starts and no kernel mount happens here. These tests
//! prove what the operator's file wires and what the launcher claims from the features it lists. The kernel
//! pivot, the read-only bind and the writable volume are `tests/grant_host.rs`.

use std::sync::Arc;

use fastenv::launcher::barrier::host_boot_id;
use fastenv::launcher::ns_hold::NsHold;
use fastenv::native_foundation::{observe, Integration, Wiring};
use fastenv::wire_serve::{open_server, CgroupPlacement, OperatorConfig};
use fastenv::wire_server::fixture;

fn tmp(tag: &str) -> tempfile::TempDir {
    let base = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("fe-hold-{tag}-"))
        .tempdir_in(&base)
        .unwrap()
}

fn wiring(o: &fastenv::native_foundation::Observation, i: Integration) -> &Wiring {
    &o.integrations.iter().find(|(x, _)| *x == i).unwrap().1
}

/// Open the wire server from an operator file that names a volume registry, with a launcher that lists
/// `features`. Returns the observation.
fn observed(features: &str, with_volumes: bool) -> fastenv::native_foundation::Observation {
    let t = tmp("serve");
    let host = fixture::Host::new(&t.path().join("host")).unwrap();
    let vols = t.path().join("vols");
    let json = if with_volumes {
        format!(
            r#"{{"state_dir":"{}","volumes":{{"dir":"{}"}}}}"#,
            t.path().join("daemon").display(),
            vols.display()
        )
    } else {
        format!(r#"{{"state_dir":"{}"}}"#, t.path().join("daemon").display())
    };
    let cfg = OperatorConfig::parse(&json).unwrap();
    let placement = CgroupPlacement {
        root: host.cgroup_root().to_path_buf(),
        reported: host.reported_root(),
    };
    let launcher = NsHold::with_features(
        "/nonexistent/fastenv-ns",
        cfg.workspace(),
        t.path().join("scratch"),
        features,
    );
    let server = open_server(
        &cfg,
        &host_boot_id().unwrap(),
        &placement,
        Arc::new(launcher),
        Box::new(host.probe()),
    )
    .unwrap();
    observe(&server)
}

#[test]
fn volumes_in_the_operators_file_are_wired_only_when_the_launcher_lists_pinned_root() {
    let current = observed(
        "barrier map-user nest-scope nest-narrow relay pinned-root",
        true,
    );
    assert!(
        wiring(&current, Integration::FencedVolumes).is_wired(),
        "{:?}",
        wiring(&current, Integration::FencedVolumes)
    );
    // The launcher installed on the grant host predates pinned-root: the capability is unobserved, so it
    // is refused as unsupported, never claimed.
    let stale = observed("barrier map-user nest-scope nest-narrow relay", true);
    match wiring(&stale, Integration::FencedVolumes) {
        Wiring::Unwired { reason } => assert!(reason.contains("launcher"), "{reason}"),
        other => panic!("a stale launcher was published as {other:?}"),
    }
}

#[test]
fn an_integration_absent_from_the_operators_file_is_refused_not_defaulted_on() {
    let o = observed("barrier relay pinned-root", false);
    assert!(!wiring(&o, Integration::FencedVolumes).is_wired());
    assert!(!wiring(&o, Integration::AuthorizedImages).is_wired());
    assert!(wiring(&o, Integration::AuthenticatedClient).is_wired());
    assert!(wiring(&o, Integration::Cleanup).is_wired());
}

#[test]
fn a_launcher_that_cannot_be_run_claims_no_mount() {
    let t = tmp("absent");
    let h = NsHold::observe(
        t.path().join("no-such-fastenv-ns"),
        t.path().join("ws"),
        t.path().join("scratch"),
    );
    assert!(h.features().is_err());
    assert_eq!(
        h.missing_features().len(),
        fastenv::launcher::ns_hold::REQUIRED_FEATURES.len()
    );
}
