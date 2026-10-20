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
    // An unset field falls back to the `forge_sandbox` default the job itself
    // is confined by, so the child's cap is the job's share and not something
    // smaller. `agent-container-reaps-zombies` moved the pid default off
    // docker's 512 — a `cargo test --workspace` did not fit in it — and this
    // cap deliberately moved with it rather than capping a child below the
    // share `create_policy` forces an absent limit up to.
    let d = child_limits(&SandboxConfig::default());
    assert_eq!(
        (d.nano_cpus, d.memory, d.pids),
        (2_000_000_000, 4 << 30, 4096)
    );
    assert_eq!(
        d.pids.to_string(),
        forge_sandbox::DEFAULT_SANDBOX_PIDS,
        "the child cap must track the sandbox default, not a second number"
    );
}

#[test]
fn the_summary_names_the_requests_and_the_peaks() {
    let lines = summary_lines(&RunReport {
        requests: 9,
        refused: 1,
        peak_containers: 3,
        ..Default::default()
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("9 requests, 1 refused") && lines[0].contains("3 containers"),
        "{lines:?}"
    );
}
