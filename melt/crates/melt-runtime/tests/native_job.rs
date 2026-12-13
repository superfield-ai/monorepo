//! Tests for `melt-runtime::native_job` (feature `platform-task-request-executor`).
//!
//! Evidence class: ADVISORY. The provider is `native_job_fixture::FixtureProvider`, a stateful in-process double
//! that models create, prepare, activate, exact-incarnation stop, a log stream and the refusals the native server
//! gives. One test drives the real `fastenv` wire client against the fixture over a unix socket. No real
//! container, no fastenv server and no protected profile ran. Image tree and volume data are not mounted into a
//! job by the native server yet, so the fixture refuses a source volume the way the server does.
//!
//! Defeat runs: `defeat_run_a_skipped_stop_leaves_the_child_running`,
//! `defeat_run_a_weakened_profile_is_visible_in_the_provider_spec` and
//! `defeat_run_a_writable_broker_mount_reaches_the_provider`.

use melt_runtime::native_job::*;
use melt_runtime::native_job_fixture::{serve, serve_controlled, FixtureProvider, Receipts};
use std::collections::BTreeMap;
use std::sync::Arc;

const SESSION: &str = "aaaaaaaa-0000-4000-8000-000000000001";

type Dbl = FixtureProvider;

fn job(id: &str) -> JobSpec {
    JobSpec {
        id: id.into(),
        image_repository: "registry.example/task".into(),
        image_digest: format!("sha256:{}", "ab".repeat(32)),
        command: vec!["/task".into()],
        env: BTreeMap::new(),
        profile: "native-worker".into(),
        credentials_mode: "none".into(),
        egress: vec![],
        memory_bytes: 1 << 28,
        cpus: Some(1.0),
        pids: Some(64),
        disk_bytes: Some(1 << 28),
        wall_clock_secs: 30,
        source_mount: None,
        output_mount: None,
        broker_mount: None,
        image_user: None,
    }
}

fn jobs(d: &Dbl) -> NativeJobs {
    NativeJobs::new(Arc::new(d.clone()), "tasks", SESSION).unwrap()
}

#[test]
fn a_job_starts_once_runs_to_exit_and_its_log_is_read() {
    let d = Dbl::new();
    let j = jobs(&d);
    let start = j.start(&job("op-1")).unwrap();
    assert_eq!(
        d.effects(),
        ["create:op-1", "prepare:op-1", "activate:op-1"]
    );
    // A retry after a lost reply resends the same requests and starts nothing.
    let again = j.start(&job("op-1")).unwrap();
    assert_eq!(again, start);
    assert_eq!(d.effects().len(), 3);
    let seen = j.observe("op-1").unwrap();
    assert_eq!(seen.phase, JobPhase::Running);
    assert!(seen.alive());
    assert_eq!(
        seen.incarnation.as_deref(),
        Some(start.incarnation.as_str())
    );
    d.finish("op-1", 0);
    let seen = j.observe("op-1").unwrap();
    assert_eq!(seen.phase, JobPhase::Exited);
    assert_eq!(seen.exit, Some(JobExit::Code(0)));
    assert!(!seen.alive());
    assert_eq!(j.logs(&start.incarnation).unwrap(), "task op-1 running\n");
    assert_eq!(j.observe("never").unwrap().phase, JobPhase::Absent);
}

#[test]
fn the_provider_spec_carries_the_bounds_the_job_asked_for() {
    let d = Dbl::new();
    let mut spec = job("op-2");
    spec.egress = vec!["queue-api".into()];
    jobs(&d).start(&spec).unwrap();
    let wire = d.spec_json("op-2").unwrap();
    assert_eq!(wire["profile"], "native-worker");
    assert_eq!(wire["tier"], "grant");
    assert_eq!(wire["credentials"]["mode"], "none");
    assert_eq!(wire["network"]["egress"][0], "queue-api");
    assert_eq!(wire["network"]["ingress"].as_array().unwrap().len(), 0);
    assert_eq!(wire["limits"]["wall_clock_secs"], 30);
    assert_eq!(wire["limits"]["memory_bytes"], 1 << 28);
    assert_eq!(wire["limits"]["pids"], 64);
}

#[test]
fn an_unproven_request_is_unsupported_and_nothing_is_started() {
    let d = Dbl::new();
    let j = jobs(&d);
    let mut spec = job("op-3");
    spec.profile = "ci-isolated".into();
    assert!(matches!(
        j.start(&spec),
        Err(JobError::Unsupported { field, missing, .. })
            if field == "profile" && missing.as_deref() == Some("profile:ci-isolated")
    ));
    let mut spec = job("op-3");
    spec.egress = vec!["collector".into()];
    assert!(matches!(
        j.start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "network.egress"
    ));
    let mut spec = job("op-3");
    spec.image_digest = "registry/task:latest".into();
    assert!(matches!(
        j.start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "image.digest"
    ));
    assert!(d.effects().is_empty(), "a refusal changes nothing");
}

#[test]
fn a_credential_mode_that_needs_activation_is_never_started_without_it() {
    let d = Dbl::new();
    d.set_credential_modes(&["none", "ccsd-proxy"]);
    let mut spec = job("op-4");
    spec.credentials_mode = "ccsd-proxy".into();
    // The double lists ccsd-proxy, yet it can deliver no receipt (the version 1 wire): the activation is refused,
    // the prepared incarnation is stopped, and the job is unsupported. It never ran.
    assert!(matches!(
        jobs(&d).start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "credentials.activation"
    ));
    assert!(!d.effects().iter().any(|e| e.starts_with("activate:")));
    assert!(d.live().is_empty(), "no incarnation is left prepared");
    // A provider that does not offer the mode at all is refused before any side effect.
    let d = Dbl::new();
    assert!(matches!(
        jobs(&d).start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "credentials.activation"
    ));
    assert!(d.effects().is_empty());
}

#[test]
fn a_credentialed_job_runs_only_with_a_consumed_receipt_and_uses_it_at_once() {
    let d = Dbl::new();
    d.set_credential_modes(&["none", "ccsd-proxy", "file"]);
    d.set_receipts(Receipts::Issue);
    for (id, mode) in [("cred-1", "ccsd-proxy"), ("cred-2", "file")] {
        let mut spec = job(id);
        spec.credentials_mode = mode.into();
        spec.command = vec!["/task".into(), "use-credential".into()];
        jobs(&d).start(&spec).unwrap();
        let seen = jobs(&d).observe(id).unwrap();
        assert_eq!(seen.exit, Some(JobExit::Code(0)), "{mode}: immediate use");
    }
}

#[test]
fn a_provider_that_activates_without_a_receipt_is_stopped_and_unsupported() {
    let d = Dbl::new();
    d.set_credential_modes(&["none", "ccsd-proxy"]);
    d.set_receipts(Receipts::Lie);
    let mut spec = job("cred-3");
    spec.credentials_mode = "ccsd-proxy".into();
    spec.command = vec!["/task".into(), "hang".into()];
    assert!(matches!(
        jobs(&d).start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "credentials.activation"
    ));
    assert!(d.live().is_empty(), "the unauthorized job was stopped");
}

#[test]
fn defeat_run_a_skipped_receipt_check_runs_a_job_with_no_credential() {
    let d = Dbl::new();
    d.set_credential_modes(&["none", "ccsd-proxy"]);
    d.set_receipts(Receipts::Lie);
    let j = jobs(&d);
    j.set_defeat(JobDefeat::SkipReceiptCheck);
    let mut spec = job("cred-4");
    spec.credentials_mode = "ccsd-proxy".into();
    spec.command = vec!["/task".into(), "hang".into()];
    // The check is what made the previous test pass: without it the job runs unauthorized.
    assert!(j.start(&spec).is_ok());
    assert_eq!(d.live(), vec!["cred-4".to_string()]);
}

#[test]
fn a_source_volume_is_read_and_an_output_volume_is_written() {
    let root = std::env::temp_dir().join(format!("nj-vol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src-1")).unwrap();
    std::fs::create_dir_all(root.join("out-1")).unwrap();
    std::fs::write(root.join("src-1/a.txt"), "hello\n").unwrap();
    let d = Dbl::new();
    d.set_volume_root(&root);
    let mut spec = job("vol-1");
    spec.command = vec!["/task".into(), "verify-source".into(), "a.txt".into()];
    spec.source_mount = Some(SourceMount {
        volume: "src-1".into(),
        path: "/workspace".into(),
    });
    spec.output_mount = Some(SourceMount {
        volume: "out-1".into(),
        path: "/out".into(),
    });
    jobs(&d).start(&spec).unwrap();
    let wire = d.spec_json("vol-1").unwrap();
    assert_eq!(wire["volumes"][0]["read_only"], true);
    assert_eq!(wire["volumes"][1]["read_only"], false);
    assert_eq!(
        jobs(&d).observe("vol-1").unwrap().exit,
        Some(JobExit::Code(0))
    );
    // A volume the operator did not register is refused before any side effect.
    let mut spec = job("vol-2");
    spec.output_mount = Some(SourceMount {
        volume: "out-missing".into(),
        path: "/out".into(),
    });
    assert!(matches!(
        jobs(&d).start(&spec),
        Err(JobError::Unsupported { field, .. }) if field == "volumes"
    ));
    let _ = std::fs::remove_dir_all(&root);
}

/// A broker volume (ccsd ADR 0013, step 12) is sent read-only beside the writable output volume, and a broker mount
/// that names the output or source volume, or shares its path, is refused by name before any side effect.
#[test]
fn a_broker_mount_is_read_only_and_never_the_output_volume() {
    let d = Dbl::new();
    let mut spec = job("brk-1");
    spec.output_mount = Some(SourceMount {
        volume: "snaps".into(),
        path: "/run/snapshot".into(),
    });
    spec.broker_mount = Some(SourceMount {
        volume: "pg-brokers".into(),
        path: "/run/pg-brokers".into(),
    });
    jobs(&d).start(&spec).unwrap();
    let wire = d.spec_json("brk-1").unwrap();
    let vols = wire["volumes"].as_array().unwrap();
    assert_eq!(vols.len(), 2, "{wire}");
    assert_eq!(vols[0]["name"], "snaps");
    assert_eq!(vols[0]["read_only"], false);
    assert_eq!(vols[1]["name"], "pg-brokers");
    assert_eq!(vols[1]["path"], "/run/pg-brokers");
    assert_eq!(
        vols[1]["read_only"], true,
        "a broker socket is never mounted writable"
    );

    let d = Dbl::new();
    for (volume, path, why) in [
        ("snaps", "/run/pg-brokers", "is the output volume"),
        ("pg-brokers", "/run/snapshot/", "is the output mount's path"),
    ] {
        let mut bad = spec.clone();
        bad.id = "brk-2".into();
        bad.broker_mount = Some(SourceMount {
            volume: volume.into(),
            path: path.into(),
        });
        match jobs(&d).start(&bad) {
            Err(JobError::Unsupported { field, reason, .. }) => {
                assert_eq!(field, "broker_mount");
                assert!(reason.contains(why), "{reason}");
            }
            other => panic!("a writable broker mount was not refused: {other:?}"),
        }
    }
    let mut bad = spec.clone();
    bad.id = "brk-3".into();
    bad.output_mount = None;
    bad.source_mount = Some(SourceMount {
        volume: "pg-brokers".into(),
        path: "/src".into(),
    });
    assert!(matches!(
        jobs(&d).start(&bad),
        Err(JobError::Unsupported { field, .. }) if field == "broker_mount"
    ));
    assert!(d.effects().is_empty(), "a refusal changes nothing");
}

/// The defeat run: a host that mounts the broker volume writable and skips the broker mount's refusals. The
/// broker volume then reaches the provider writable, and the assertion of the test above fails on it.
#[test]
fn defeat_run_a_writable_broker_mount_reaches_the_provider() {
    let d = Dbl::new();
    let j = jobs(&d);
    j.set_defeat(JobDefeat::WritableBrokerMount);
    let mut spec = job("brk-9");
    spec.broker_mount = Some(SourceMount {
        volume: "pg-brokers".into(),
        path: "/run/pg-brokers".into(),
    });
    j.start(&spec).unwrap();
    assert_eq!(
        d.spec_json("brk-9").unwrap()["volumes"][0]["read_only"],
        false,
        "the defeat mounts the broker volume writable"
    );
}

/// A job that ran and was removed starts again under the same name as a `replace` of the generation the provider
/// still holds, from a new session, as each tool job of a native snapshot does (feature
/// `melt-native-snapshot-grant-tier-run`: the real server refused the second tool's `create` as `already-exists`).
/// A retry of that start resends the same `replace` and starts nothing new.
#[test]
fn a_job_that_ended_starts_again_under_its_name_as_a_replace() {
    let d = Dbl::new();
    d.offer_replace(true);
    let first = jobs(&d);
    let a = first.start(&job("tool")).unwrap();
    d.finish("tool", 0);
    first.remove_ended("tool", &a.incarnation).unwrap();
    let second = NativeJobs::new(
        Arc::new(d.clone()),
        "tasks",
        "aaaaaaaa-0000-4000-8000-000000000002",
    )
    .unwrap();
    let b = second.start(&job("tool")).unwrap();
    assert_ne!(a.incarnation, b.incarnation);
    assert_eq!(second.observe("tool").unwrap().phase, JobPhase::Running);
    let again = second.start(&job("tool")).unwrap();
    assert_eq!(again, b, "a retry starts nothing new");
    assert_eq!(
        d.effects(),
        [
            "create:tool",
            "prepare:tool",
            "activate:tool",
            "remove:tool",
            "replace:tool",
            "prepare:tool",
            "activate:tool",
        ]
    );
    // A job still alive is never replaced: its create is refused.
    let third = NativeJobs::new(
        Arc::new(d.clone()),
        "tasks",
        "aaaaaaaa-0000-4000-8000-000000000003",
    )
    .unwrap();
    let e = third.start(&job("tool")).unwrap_err();
    assert!(format!("{e:?}").contains("already-exists"), "{e:?}");
}

/// The defeat run: a start that sends `create` for a name the provider still holds is refused `already-exists`, as
/// the real server refused the snapshot's second tool job.
#[test]
fn defeat_run_a_create_over_an_ended_job_is_refused_already_exists() {
    let d = Dbl::new();
    d.offer_replace(true);
    let first = jobs(&d);
    let a = first.start(&job("tool")).unwrap();
    d.finish("tool", 0);
    first.remove_ended("tool", &a.incarnation).unwrap();
    let second = NativeJobs::new(
        Arc::new(d.clone()),
        "tasks",
        "aaaaaaaa-0000-4000-8000-000000000002",
    )
    .unwrap();
    second.set_defeat(JobDefeat::CreateOverEndedJob);
    let e = second.start(&job("tool")).unwrap_err();
    assert!(format!("{e:?}").contains("already-exists"), "{e:?}");
}

/// A short per-test socket directory, removed on drop: a worktree or `$TMPDIR` path is too long for a socket
/// (`unix-socket-path-too-long-in-worktrees`).
fn socket_dir() -> melt_test::socket::SocketDir {
    melt_test::socket::SocketDir::new("fastenv.sock").unwrap_or_else(|e| panic!("{e}"))
}

/// Polls `what` until it holds or `limit` passes, and says whether it held.
fn eventually(limit: std::time::Duration, what: impl Fn() -> bool) -> bool {
    let until = std::time::Instant::now() + limit;
    while !what() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    what()
}

/// The fixture keeps a handle to a connection only while it serves it: a closed connection holds no descriptor of
/// the test process. A handle kept for every connection ever made ran a long scheduler test process out of
/// descriptors on a loaded host (feature `melt-tests-hold-under-host-load`). A live connection is still held, so
/// `drop_connections` can still cut it.
#[test]
fn a_closed_connection_leaves_no_handle_and_a_live_one_can_still_be_dropped() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let dir = socket_dir();
    let d = Dbl::new();
    let sock = dir.join("f.sock");
    let control = serve_controlled(&sock, Arc::new(d.clone())).unwrap();
    for _ in 0..200 {
        let mut c = UnixStream::connect(&sock).unwrap();
        writeln!(c, "{{}}").unwrap();
        let mut line = String::new();
        BufReader::new(&c).read_line(&mut line).unwrap();
    }
    let wait = std::time::Duration::from_secs(30);
    assert!(
        eventually(wait, || control.open_connections() == 0),
        "{} closed connections are still held",
        control.open_connections()
    );
    let live = UnixStream::connect(&sock).unwrap();
    assert!(eventually(wait, || control.open_connections() == 1));
    control.drop_connections();
    let mut line = String::new();
    let read = BufReader::new(&live).read_line(&mut line).unwrap();
    assert_eq!(read, 0, "the dropped connection reads end of file");
    drop(dir);
}

#[test]
fn a_dropped_connection_is_dialed_again_and_the_job_is_observed() {
    let dir = socket_dir();
    let d = Dbl::new();
    let control = serve_controlled(&dir.join("f.sock"), Arc::new(d.clone())).unwrap();
    std::fs::write(dir.join("tok"), "t\n").unwrap();
    let j = NativeJobs::connect(&dir.join("f.sock"), &dir.join("tok"), "tasks", SESSION).unwrap();
    let mut spec = job("rc-1");
    spec.command = vec!["/task".into(), "hang".into()];
    j.start(&spec).unwrap();
    control.drop_connections();
    // The read repeats on a new connection.
    assert_eq!(j.observe("rc-1").unwrap().phase, JobPhase::Running);
    // A start whose connection dropped before it was sent is sent on a new connection, once.
    control.drop_connections();
    let mut spec = job("rc-2");
    spec.command = vec!["/task".into(), "hang".into()];
    j.start(&spec).unwrap();
    assert_eq!(
        d.effects()
            .iter()
            .filter(|e| e.starts_with("create:rc-2"))
            .count(),
        1
    );
    drop(dir);
}

#[test]
fn defeat_run_without_reconnect_a_dropped_connection_loses_the_job() {
    let dir = socket_dir();
    let d = Dbl::new();
    let control = serve_controlled(&dir.join("f.sock"), Arc::new(d.clone())).unwrap();
    std::fs::write(dir.join("tok"), "t\n").unwrap();
    let j = NativeJobs::connect(&dir.join("f.sock"), &dir.join("tok"), "tasks", SESSION).unwrap();
    j.set_defeat(JobDefeat::NoReconnect);
    let mut spec = job("nrc-1");
    spec.command = vec!["/task".into(), "hang".into()];
    j.start(&spec).unwrap();
    control.drop_connections();
    assert!(j.observe("nrc-1").is_err(), "no reconnect, no observation");
    drop(dir);
}

#[test]
fn a_source_volume_the_provider_does_not_mount_is_refused_by_name() {
    let d = Dbl::new();
    d.refuse_volumes(true);
    let mut spec = job("op-5");
    spec.source_mount = Some(SourceMount {
        volume: "src-1".into(),
        path: "/workspace".into(),
    });
    assert!(matches!(
        jobs(&d).start(&spec),
        Err(JobError::Unsupported { missing, .. })
            if missing.as_deref() == Some("job-root-and-volume-mounts")
    ));
    assert!(d.effects().is_empty());
}

#[test]
fn an_unknown_outcome_is_never_retried_as_new_work() {
    let d = Dbl::new();
    d.lose_reply_on("activate");
    let j = jobs(&d);
    assert!(matches!(j.start(&job("op-6")), Err(JobError::Unknown(_))));
    // The retry resends the same request IDs: the stored unknown is returned, and nothing starts twice.
    assert!(matches!(j.start(&job("op-6")), Err(JobError::Unknown(_))));
    assert_eq!(d.effects(), ["create:op-6", "prepare:op-6"]);
}

#[test]
fn stop_names_the_exact_incarnation_and_ends_the_child() {
    let d = Dbl::new();
    let j = jobs(&d);
    let s = j.start(&job("op-7")).unwrap();
    j.stop("op-7", &s.incarnation, 5).unwrap();
    let seen = j.observe("op-7").unwrap();
    assert_eq!(seen.phase, JobPhase::Exited);
    assert_eq!(seen.exit, Some(JobExit::Signal(15)));
    // A repeat is harmless.
    j.stop("op-7", &s.incarnation, 5).unwrap();
}

#[test]
fn defeat_run_a_skipped_stop_leaves_the_child_running() {
    let d = Dbl::new();
    let j = jobs(&d);
    let s = j.start(&job("op-8")).unwrap();
    j.set_defeat(JobDefeat::SkipStop);
    j.stop("op-8", &s.incarnation, 5).unwrap();
    assert!(
        j.observe("op-8").unwrap().alive(),
        "the defeat leaves a live child, which is what the guard exists to prevent"
    );
    j.set_defeat(JobDefeat::None);
    j.stop("op-8", &s.incarnation, 5).unwrap();
    assert!(!j.observe("op-8").unwrap().alive());
}

#[test]
fn defeat_run_a_weakened_profile_is_visible_in_the_provider_spec() {
    let d = Dbl::new();
    let j = jobs(&d);
    j.set_defeat(JobDefeat::WeakenProfile);
    j.start(&job("op-9")).unwrap();
    assert_ne!(
        d.spec_json("op-9").unwrap()["profile"],
        "native-worker",
        "the defeat weakens the profile, and the assertion in the other test fails on it"
    );
}

#[test]
fn the_real_wire_client_runs_a_job_against_the_fixture_server() {
    let dir = socket_dir();
    let sock = dir.join("fastenv.sock");
    let token = dir.join("token");
    std::fs::write(&token, "job-token\n").unwrap();
    let d = Dbl::new();
    serve(&sock, Arc::new(d.clone())).unwrap();
    let j = NativeJobs::connect(&sock, &token, "tasks", SESSION).unwrap();
    let caps = j.capabilities().unwrap();
    assert!(caps.profiles.iter().any(|p| p == "native-worker"));
    let mut spec = job("op-w1");
    spec.command = vec!["/task".into(), "exit".into(), "3".into()];
    let s = j.start(&spec).unwrap();
    let seen = j.observe("op-w1").unwrap();
    assert_eq!(seen.phase, JobPhase::Exited);
    assert_eq!(seen.exit, Some(JobExit::Code(3)));
    assert_eq!(j.logs(&s.incarnation).unwrap(), "task op-w1 exit 3\n");
    // A refusal on the wire is unsupported, by name, and changes nothing.
    let mut bad = job("op-w2");
    bad.profile = "ci-isolated".into();
    assert!(matches!(j.start(&bad), Err(JobError::Unsupported { .. })));
    assert!(!d.services().contains(&"op-w2".to_string()));
    // A retry resends the same requests and starts nothing twice.
    assert_eq!(j.start(&spec).unwrap(), s);
    assert_eq!(
        d.effects()
            .iter()
            .filter(|e| e.starts_with("create"))
            .count(),
        1
    );
    drop(dir);
}

#[test]
fn connect_with_no_token_file_is_ok_a_call_before_it_exists_fails_by_name_and_it_dials_after() {
    // feature fastenv-operator-enroll-controller-by-pid: the worker starts before the operator enrolls it.
    let dir = socket_dir();
    let sock = dir.join("fastenv.sock");
    let token = dir.join("token");
    let d = Dbl::new();
    serve(&sock, Arc::new(d.clone())).unwrap();
    let j = NativeJobs::connect(&sock, &token, "tasks", SESSION)
        .expect("no token file is not an error");

    let mut spec = job("late-1");
    spec.command = vec!["/task".into(), "exit".into(), "0".into()];
    let before = j.start(&spec).expect_err("no token yet");
    let named = format!("{before:?}");
    assert!(
        named.contains("no job token yet") && named.contains("token"),
        "fails by name: {named}"
    );
    assert!(j.observe("late-1").is_err());
    assert!(
        d.effects().is_empty() && d.services().is_empty(),
        "nothing was started: {:?}",
        d.effects()
    );

    // The operator enrolls, then writes the file. The next call dials and works.
    std::fs::write(&token, "job-token\n").unwrap();
    let s = j
        .start(&spec)
        .expect("dials on first use once the file exists");
    assert_eq!(j.observe("late-1").unwrap().phase, JobPhase::Exited);
    assert_eq!(
        d.effects()
            .iter()
            .filter(|e| e.starts_with("create"))
            .count(),
        1
    );
    let _ = s;

    // An unreadable token file that exists is still an error at connect, never a pending client.
    let bad = dir.join("dir-not-file");
    std::fs::create_dir(&bad).unwrap();
    assert!(NativeJobs::connect(&sock, &bad, "tasks", SESSION).is_err());
    drop(dir);
}

#[test]
fn defeat_run_without_a_dial_on_first_use_a_call_after_the_file_exists_still_fails() {
    let dir = socket_dir();
    let sock = dir.join("fastenv.sock");
    let token = dir.join("token");
    let d = Dbl::new();
    serve(&sock, Arc::new(d.clone())).unwrap();
    let j = NativeJobs::connect(&sock, &token, "tasks", SESSION).unwrap();
    j.set_defeat(JobDefeat::NoReconnect);
    std::fs::write(&token, "job-token\n").unwrap();
    let mut spec = job("late-2");
    spec.command = vec!["/task".into(), "exit".into(), "0".into()];
    assert!(
        j.start(&spec).is_err(),
        "the defeat never dials, so the test above fails on it"
    );
    drop(dir);
}

// ---- the seed job of a native deploy (feature melt-native-provider-typical-app-profile) -------------------------

/// A deploy with one seed job and the service that follows it, driven by `native::Deployer` against this fixture.
/// The job ends only when the test says so, the way a real seed job exits by itself.
fn seed_then_web(
    d: &Dbl,
    code: i32,
) -> (Result<melt_runtime::native::Report, String>, Vec<String>) {
    use fastenv::backend::{Credentials, DeploymentId, ImageRef, Limits, NetworkSpec, ServiceSpec};
    use melt_runtime::native::*;
    let spec = |cmd: &str| ServiceSpec {
        image: ImageRef {
            repository: "registry.example/app".into(),
            digest: format!("sha256:{}", "ab".repeat(32)),
        },
        command: vec![cmd.into()],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits::default(),
        tier: "grant".into(),
        profile: "native-worker".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    };
    let want = Desired {
        release: "r1".into(),
        provider: ProviderKind::Fastenv,
        tier: "grant".into(),
        deployment: DeploymentId::parse("tasks").unwrap(),
        services: vec![DesiredService {
            name: "web".into(),
            spec: spec("/web"),
            rollback: RollbackClaim::Code,
        }],
        jobs: vec![DesiredJob {
            name: "seed".into(),
            spec: spec("/seed"),
            // The test ends the job itself once it has seen it run. The timeout is not under test here, so it
            // is long enough that a loaded host never reaches it first.
            timeout: std::time::Duration::from_secs(120),
        }],
        order: vec![],
    };
    // The record goes under $HOME/tmp, as other melt-runtime tests put theirs, never the system temp dir. The
    // deploy fsyncs the record and its directory around every request. In the CI image the system temp dir is on
    // the container overlay of the host's root disk, where the two seed tests stalled together for 1 to 7 s a
    // request on 13 December 2026 while other projects wrote to that disk. $HOME is the build dir the image mounts.
    let dir = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(format!(
        "tmp/melt-native-seed-{}-{code}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let opts = Options {
        health_deadline: std::time::Duration::from_secs(5),
        poll: std::time::Duration::from_millis(5),
        stop_grace_secs: 1,
        ..Options::default()
    };
    let backend = d.clone();
    let path = dir.join("record.json");
    let run = std::thread::spawn(move || {
        Deployer::new(&backend, path, opts)
            .reconcile(&want)
            .map_err(|e| e.to_string())
    });
    // The job runs. Nothing after it has started while it runs.
    //
    // Before the job's `activate` the deploy sends three requests and saves its record, with an fsync of the file
    // and its directory, twice around each. On a loaded host that time grows with the load: about 3 s to the
    // `activate` at load 27, and 28 to 42 s for the whole test at load 75, on 13 December 2026. The 5 s this wait
    // once allowed lost to it in that day's integration batch (load 30 to 150), failing at `["create:seed"]` with
    // the deploy still going. The wait is for the event itself: the `activate`, or the deploy ending without one,
    // whose own result then says why. The bound only stops a hung deploy from hanging the test.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !d.effects().contains(&"activate:seed".to_string()) {
        if run.is_finished() {
            let out = run.join().unwrap();
            panic!(
                "the deploy ended before the seed job was activated: {out:?} {:?}",
                d.effects()
            );
        }
        assert!(std::time::Instant::now() < until, "{:?}", d.effects());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    let while_running = d.effects();
    d.finish("seed", code);
    let out = run.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (out, while_running)
}

#[test]
fn a_seed_job_runs_to_completion_before_the_service_after_it_starts() {
    let d = Dbl::new();
    let (out, while_running) = seed_then_web(&d, 0);
    assert!(
        !while_running.iter().any(|e| e.ends_with(":web")),
        "web started while the seed job ran: {while_running:?}"
    );
    let r = out.unwrap();
    assert!(
        r.lines.contains(&"job seed: ran to exit 0".to_string()),
        "{:?}",
        r.lines
    );
    let e = d.effects();
    let at = |x: &str| e.iter().position(|y| y == x).unwrap();
    assert!(at("activate:seed") < at("create:web"), "{e:?}");
    assert_eq!(d.live(), vec!["web".to_string()]);
}

#[test]
fn a_failing_seed_job_fails_the_deploy_by_name_and_starts_nothing_after_it() {
    let d = Dbl::new();
    let (out, _) = seed_then_web(&d, 3);
    let e = out.unwrap_err();
    assert!(e.contains("job seed: exited with code 3"), "{e}");
    assert!(
        !d.effects().iter().any(|x| x.ends_with(":web")),
        "{:?}",
        d.effects()
    );
}
