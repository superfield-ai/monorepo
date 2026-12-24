//! The `local-acme-separate-host` run of Platform at app.superfield.co (feature
//! `platform-real-host-evidence-at-app-superfield-co-optional`, owner decision of 11 December 2026,
//! `docs/engineering-strategy.md` section 4, "Optional items built against local real counterparts").
//!
//! It runs `platform/tests/real_host/run.sh`: a server host, a client host, CoreDNS and a Pebble ACME authority as
//! separate containers on one private network. The server gets its certificate over ACME and runs the hosted tests
//! through `melt deploy` (`hosted_host_target`, `stage3_acceptance`, `hosted_blueprint_audit`, `hosted_app_hosting`).
//! The client host probes health and clones over TLS by name, validating against Pebble's root. The defeat runs:
//! a self-signed certificate for the same name is refused by the client (in `run.sh`), and a loopback edge is
//! refused as separate-host evidence (`stage3_acceptance.rs`,
//! `defeat_a_loopback_edge_on_the_developer_host_is_refused_as_separate_host_evidence`).
//!
//! The CI lane never starts this test: it needs a Docker daemon and a private bridge network
//! (`ci/not-run-in-ci.tsv`). Its hand run is recorded on the feature's handoff.

use std::path::Path;
use std::process::Command;

#[test]
fn the_separate_host_run_serves_app_superfield_co_over_local_acme_to_another_host() {
    let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .unwrap();
    let home = std::env::var("HOME").expect("HOME names the developer's home");
    let ev = Path::new(&home).join(format!(
        "tmp/sf-real-host-evidence/test-{}",
        std::process::id()
    ));
    let status = Command::new("bash")
        .arg(root.join("platform/tests/real_host/run.sh"))
        .env("REAL_HOST_EVIDENCE", &ev)
        .current_dir(root)
        .status()
        .expect("bash runs platform/tests/real_host/run.sh");
    assert!(
        status.success(),
        "the separate-host run failed; its evidence is in {}",
        ev.display()
    );
    let records = std::fs::read_to_string(ev.join("host-target.records")).unwrap();
    for must in [
        "local-acme-separate-host",
        "name=app.superfield.co",
        "client-health=200",
        "client-git-clone=ok",
        "chain=",
    ] {
        assert!(
            records.contains(must),
            "the records lack `{must}`: {records}"
        );
    }
    let defeat = std::fs::read_to_string(ev.join("defeat-self-signed.txt")).unwrap();
    assert!(defeat.contains("curl exit 60"), "{defeat}");
}
