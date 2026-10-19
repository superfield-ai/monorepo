//! flowd's wiring of a `docker_api` run (`ci-docker-test-lane` item 4).

use super::wiring::{child_limits, summary_lines};
use super::RunReport;
use forge_core::SandboxConfig;

#[test]
fn a_child_is_capped_at_the_jobs_own_share() {
    let l = child_limits(&SandboxConfig {
        cpus: "1.5".into(),
        memory: "2g".into(),
        pids: "256".into(),
        ..Default::default()
    });
    assert_eq!(
        (l.nano_cpus, l.memory, l.pids),
        (1_500_000_000, 2 << 30, 256)
    );
    let d = child_limits(&SandboxConfig::default());
    assert_eq!(
        (d.nano_cpus, d.memory, d.pids),
        (2_000_000_000, 4 << 30, 512)
    );
}

#[test]
fn the_summary_names_peaks_and_the_granted_network_warning() {
    let lines = summary_lines(&RunReport {
        requests: 9,
        refused: 1,
        peak_containers: 3,
        granted_networks: vec!["egress".into()],
        ..Default::default()
    });
    assert!(
        lines[0].contains("9 requests, 1 refused") && lines[0].contains("3 containers"),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("reach host ports")),
        "{lines:?}"
    );
    let plain = summary_lines(&RunReport::default());
    assert!(!plain.iter().any(|l| l.contains("reach host ports")));
}
