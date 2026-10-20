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

/// `docker-api-job-carries-trace-context`: what the job's argv gets for a
/// usable `traceparent`, for none at all, and for one that cannot be one.
///
/// The defeat run for this feature: drop the `trace_context_args` push from
/// `DockerApiRun::start` — or stop pushing the `-e` pair here — and the first
/// assertion fails by name.
#[test]
fn the_jobs_argv_carries_a_valid_traceparent_and_nothing_else() {
    let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let (args, warning) = super::wiring::trace_context_args(Some(valid));
    assert_eq!(
        args,
        vec!["-e".to_string(), format!("TRACEPARENT={valid}")],
        "a valid traceparent must reach the job as its TRACEPARENT, verbatim"
    );
    assert!(warning.is_none(), "{warning:?}");
    // The literal argv shape, as a `docker run` command line reads it.
    let mut sandbox = SandboxConfig::default();
    sandbox.docker_args.extend(args);
    assert!(
        sandbox
            .docker_args
            .windows(2)
            .any(|w| w[0] == "-e" && w[1] == format!("TRACEPARENT={valid}")),
        "{:?}",
        sandbox.docker_args
    );

    // No trace context: nothing is added, and no warning is owed for a run
    // that was simply never traced.
    for none in [None, Some(""), Some("   ")] {
        let (args, warning) = super::wiring::trace_context_args(none);
        assert!(args.is_empty(), "{none:?} must add no argument: {args:?}");
        assert!(
            warning.is_none(),
            "{none:?} is not a bad value: {warning:?}"
        );
    }

    // An unusable value is dropped — no argument at all, never a malformed
    // one — with a warning naming it, and the job still runs: this function
    // cannot refuse, it can only decline to add.
    for bad in [
        "not-a-traceparent",
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
        "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
        "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
    ] {
        let (args, warning) = super::wiring::trace_context_args(Some(bad));
        assert!(
            args.is_empty(),
            "{bad:?} must contribute no TRACEPARENT argument: {args:?}"
        );
        let warning = warning.expect("a dropped traceparent is warned about");
        assert!(
            warning.contains(bad) && warning.contains("TRACEPARENT"),
            "the warning must name the value it dropped: {warning}"
        );
    }
}
