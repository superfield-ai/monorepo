//! flowd's wiring of a `docker_api` run (`ci-docker-test-lane` item 4).

use super::wiring::{child_limits, summary_lines};
use super::RunReport;
use forge_core::SandboxConfig;
use std::path::Path;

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

/// `docker-api-job-carries-trace-context`: what the job's argv gets for a
/// usable `traceparent`, for none at all, and for one that cannot be one.
///
/// Asserted on [`super::wiring::job_args`] — the whole argv block
/// `DockerApiRun::start` pushes, not the trace helper alone — so the defeat
/// run for this feature is real: delete the `trace_context_args` call from
/// `job_args` and the first assertion fails by name, and delete the push in
/// `start` instead and the job loses `DOCKER_HOST` with it, which the lane's
/// docker tests already refuse.
#[test]
fn the_jobs_argv_carries_a_valid_traceparent_and_nothing_else() {
    let socket = Path::new("/run/forge/r1/docker-api.sock");
    let has = |args: &[String], value: &str| {
        args.windows(2)
            .any(|w| w[0] == "-e" && w[1] == format!("TRACEPARENT={value}"))
    };

    let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let (args, warning) = super::wiring::job_args(socket, Some(valid));
    assert!(
        has(&args, valid),
        "a valid traceparent must reach the job as -e TRACEPARENT=<value>, verbatim: {args:?}"
    );
    assert!(warning.is_none(), "{warning:?}");
    // Beside the lane's other `-e` arguments, in the same block, so the one
    // thing cannot be pushed without the others.
    assert!(
        args.iter()
            .any(|a| a == &format!("DOCKER_HOST=unix://{}", super::wiring::JOB_SOCKET)),
        "{args:?}"
    );

    // No trace context: nothing is added, and no warning is owed for a run
    // that was simply never traced. The rest of the block is unchanged.
    let (untraced, warning) = super::wiring::job_args(socket, None);
    assert!(warning.is_none(), "{warning:?}");
    assert!(
        untraced.iter().all(|a| !a.contains("TRACEPARENT")),
        "a run with no trace context must get no TRACEPARENT argument: {untraced:?}"
    );
    for none in [Some(""), Some("   ")] {
        let (args, warning) = super::wiring::job_args(socket, none);
        assert_eq!(args, untraced, "{none:?} must add no argument");
        assert!(
            warning.is_none(),
            "{none:?} is not a bad value: {warning:?}"
        );
    }

    // An unusable value is dropped — no argument at all, never a malformed
    // one — with a warning naming it, and the job still runs: this cannot
    // refuse a run, it can only decline to add.
    for bad in [
        "not-a-traceparent",
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
        "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
        "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
    ] {
        let (args, warning) = super::wiring::job_args(socket, Some(bad));
        assert_eq!(
            args, untraced,
            "{bad:?} must contribute no TRACEPARENT argument"
        );
        let warning = warning.expect("a dropped traceparent is warned about");
        assert!(
            warning.contains(bad) && warning.contains("TRACEPARENT"),
            "the warning must name the value it dropped: {warning}"
        );
    }
}
