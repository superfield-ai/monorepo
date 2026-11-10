// Execution-profile tests (`execution-profiles-limits`). Included from
// `execution.rs`'s test module so they share `execution_tests.rs`'s real
// harness: a scratch git repository, a real durable store, a local-process
// step runner and a scripted runtime supervisor.

use crate::profile_limits::{
    admit, attempt_deadline, ci_small, concurrency_hint, gate_evidence_check, terminal_reason,
    AuthorityReserve, ConcurrencyHint, ExecutionProfile, ExecutionProfiles, HostCapacity,
    RuntimeCapabilities, DEFAULT_PROFILE_NAME, TERMINAL_REASON_MAX_BYTES,
};

/// A runner whose runtime cannot enforce any hard limit.
struct NoHardLimitsRunner(Arc<ScriptStepRunner>);

impl AttemptStepRuntime for NoHardLimitsRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        sandbox: &SandboxConfig,
        env: &[(String, String)],
        label: &str,
        max_output_bytes: u64,
    ) -> Result<StepRun, String> {
        self.0
            .run(command, workspace, sandbox, env, label, max_output_bytes)
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities::none("test runtime: no pids controller, no storage quota")
    }
}

fn profile_named(name: &str) -> ExecutionProfile {
    ExecutionProfile {
        name: name.to_string(),
        ..ci_small()
    }
}

fn one_project(root: &Path, profile_name: &str) -> (HashMap<String, RegisteredProject>, String) {
    let (repo, oid) = init_repo(root, "ctl");
    let mut p = project(
        "ctl",
        repo.to_str().unwrap(),
        vec![manifest_step("a", "echo ok")],
    );
    p.execution_profile = profile_name.to_string();
    let mut projects = HashMap::new();
    projects.insert("ctl".to_string(), p);
    (projects, oid)
}

// --- the built-in default and configuration ---------------------------------

#[test]
fn ci_small_is_the_built_in_default_with_the_spec_budget() {
    let p = ci_small();
    assert_eq!(p.name, DEFAULT_PROFILE_NAME);
    assert_eq!(p.cpu_cores, 2.0);
    assert_eq!(p.memory_bytes, 4 * 1024 * 1024 * 1024);
    assert_eq!(p.pids_max, 512);
    assert_eq!(p.workspace_bytes, 10 * 1024 * 1024 * 1024);
    assert_eq!(p.attempt_deadline, 30 * 60);
    assert_eq!(p.output_retained_bytes, 64 * 1024 * 1024);
    assert!(p.is_bounded());
    let set = ExecutionProfiles::default();
    assert_eq!(set.get("ci-small"), Some(&p));
    assert_eq!(set.get("ci-unprivileged").map(|p| p.pids_max), Some(512));
    assert!(set.get("ci-huge").is_none(), "no implicit larger profile");
}

#[test]
fn execution_profiles_are_configured_in_flowd_config_and_validated() {
    let yaml = r#"
execution_profiles:
  - name: ci-large
    cpu_cores: 8
    memory_bytes: 34359738368
    pids_max: 4096
    workspace_bytes: 107374182400
    attempt_deadline: 7200
    output_retained_bytes: 134217728
  - name: developer-weak
    cpu_cores: 2
    memory_bytes: 4294967296
    pids_max: 0
    workspace_bytes: 0
    attempt_deadline: 1800
    output_retained_bytes: 67108864
authority_reserve: { cpu_cores: 2, memory_bytes: 2147483648, storage_bytes: 4294967296 }
"#;
    let config: crate::config::FlowdConfig = serde_saphyr::from_str(yaml).unwrap();
    assert_eq!(config.execution_profiles.len(), 2);
    assert_eq!(config.authority_reserve.cpu_cores, 2.0);
    let set = ExecutionProfiles::from_config(&config.execution_profiles).unwrap();
    assert_eq!(set.get("ci-large").unwrap().cpu_cores, 8.0);
    assert!(set.get("ci-small").is_some(), "built-ins stay available");
    assert!(!set.get("developer-weak").unwrap().is_bounded());
    assert_eq!(
        set.get("developer-weak").unwrap().unbounded_dimensions(),
        vec!["pids_max", "workspace_bytes"]
    );

    let dup = vec![profile_named("x"), profile_named("x")];
    let err = ExecutionProfiles::from_config(&dup).unwrap_err();
    assert!(err.contains("duplicate"), "{err}");
    let unnamed = vec![profile_named("  ")];
    assert!(ExecutionProfiles::from_config(&unnamed).is_err());
    let reserved = vec![profile_named(crate::profile_limits::UNPROFILED)];
    assert!(ExecutionProfiles::from_config(&reserved).is_err());
}

// --- admission, stamping and the runtime mapping ----------------------------

#[test]
fn profile_is_stamped_on_the_record_and_its_limits_reach_the_sandbox() {
    let root = scratch_root("profile-stamp");
    let (projects, oid) = one_project(&root, "ci-small");
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin");
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.execution_profile, "ci-small");
    assert_eq!(record.manifest.execution_profile, "ci-small");
    // 30-minute whole-attempt deadline from the profile, not the project's 3600.
    assert_eq!(record.absolute_deadline, Some(1000 + 30 * 60));

    submit(&h, outcome.execution_id, "a", 1001).expect("submit");
    let sandbox = h.runner.last_sandbox().unwrap();
    assert_eq!(sandbox.cpus, "2.00");
    assert_eq!(sandbox.memory, "4294967296b");
    assert_eq!(sandbox.pids, "512");
    assert!(
        sandbox
            .docker_args
            .contains(&"--storage-opt=size=10737418240b".to_string()),
        "{:?}",
        sandbox.docker_args
    );
    // The sandbox crate turns those into the docker flags.
    let argv = forge_sandbox::docker_argv(&sandbox, Path::new("/w"), &[]).unwrap();
    assert!(argv.contains(&"--cpus=2.00".to_string()), "{argv:?}");
    assert!(argv.contains(&"--memory=4294967296b".to_string()), "{argv:?}");
    assert!(argv.contains(&"--memory-swap=4294967296b".to_string()), "{argv:?}");
    assert!(argv.contains(&"--pids-limit=512".to_string()), "{argv:?}");
    assert!(argv.contains(&"--storage-opt=size=10737418240b".to_string()), "{argv:?}");

    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.state(), AttemptState::Succeeded);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_project_runtime_limit_may_only_tighten_the_profile() {
    let mut sandbox = SandboxConfig::default();
    let tighter = forge_flowd_protocol::ResourceLimits {
        cpu_millicores: Some(500),
        memory_bytes: Some(8 * 1024 * 1024 * 1024),
        disk_bytes: Some(1024),
    };
    crate::profile_limits::apply_to_sandbox(&ci_small(), &tighter, &mut sandbox);
    assert_eq!(sandbox.cpus, "0.50", "lower project cpu wins");
    assert_eq!(sandbox.memory, "4294967296b", "higher project memory does not loosen");
    assert!(sandbox
        .docker_args
        .contains(&"--storage-opt=size=1024b".to_string()));
}

#[test]
fn an_unknown_profile_is_refused_at_admission_by_name() {
    let root = scratch_root("profile-unknown");
    let (projects, oid) = one_project(&root, "ci-huge");
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let err = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{err}");
    assert!(err.to_string().contains("ci-huge"), "{err}");
    assert!(err.to_string().contains("no implicit unbounded profile"), "{err}");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_runtime_that_cannot_enforce_a_hard_limit_refuses_the_profile_not_the_limit() {
    let root = scratch_root("profile-unenforceable");
    let (projects, oid) = one_project(&root, "ci-small");
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    let weak_runtime = Arc::new(NoHardLimitsRunner(Arc::clone(&h.runner)));
    h.engine = h.engine.with_step_runner(weak_runtime as Arc<dyn AttemptStepRuntime>);

    let err = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{err}");
    let text = err.to_string();
    assert!(text.contains("execution profile ci-small is unavailable on this host"), "{text}");
    assert!(text.contains("pids_max=512"), "{text}");
    assert!(text.contains("workspace_bytes=10737418240"), "{text}");
    assert!(text.contains("weaker developer profile"), "{text}");
    assert!(text.contains("Only runs that explicitly name ci-small are affected"), "{text}");
    assert!(text.contains("runs that do not name this profile are unaffected"), "{text}");
    assert!(text.contains("execution_profiles:` in config.yaml"), "{text}");
    assert!(h.runner.calls().is_empty(), "nothing ran under weaker limits");

    // The pure decision, for both hard limits separately.
    let caps = RuntimeCapabilities {
        pids_limit: true,
        storage_quota: false,
        detail: "overlayfs".into(),
    };
    let err = admit(&ExecutionProfiles::default(), "ci-small", &caps).unwrap_err();
    assert!(err.contains("workspace_bytes") && !err.contains("pids_max"), "{err}");

    // The operator's way out: a separately named weaker developer profile.
    let mut developer = profile_named("developer-weak");
    developer.pids_max = 0;
    developer.workspace_bytes = 0;
    let set = ExecutionProfiles::from_config(&[developer]).unwrap();
    let admitted = admit(&set, "developer-weak", &RuntimeCapabilities::none("x")).unwrap();
    assert_eq!(admitted.name, "developer-weak");
    assert!(gate_evidence_check(&set, "developer-weak").is_err());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn refusal_can_name_configured_consumers_without_calling_all_ci_unavailable() {
    let caps = RuntimeCapabilities::none("docker info could not run: daemon unavailable");
    let err = crate::profile_limits::admit_with_consumers(
        &ExecutionProfiles::default(),
        "ci-small",
        &caps,
        &["ctl".to_string(), "monorepo".to_string()],
    )
    .unwrap_err();
    assert!(err.contains("configured consumers: ctl, monorepo"), "{err}");
    assert!(err.contains("Only runs that explicitly name ci-small are affected"), "{err}");
    assert!(err.contains("Configure a separately named weaker developer profile"), "{err}");
}

#[test]
fn runtime_capabilities_follow_the_docker_decision_table() {
    let c = RuntimeCapabilities::from_docker_facts("overlayfs", "2", false, "", "rw,relatime");
    assert!(c.pids_limit && !c.storage_quota, "{c:?}");
    let c = RuntimeCapabilities::from_docker_facts("overlay2", "2", true, "extfs", "rw");
    assert!(!c.storage_quota);
    let c = RuntimeCapabilities::from_docker_facts("overlay2", "2", true, "xfs", "rw,prjquota");
    assert!(c.storage_quota);
    let c = RuntimeCapabilities::from_docker_facts("overlay2", "2", true, "xfs", "rw,noquota");
    assert!(!c.storage_quota);
    let c = RuntimeCapabilities::from_docker_facts("btrfs", "1", false, "", "");
    assert!(c.storage_quota && !c.pids_limit);
    let c = RuntimeCapabilities::from_docker_facts("zfs", "1", true, "", "");
    assert!(c.storage_quota && c.pids_limit);
    let none = RuntimeCapabilities::none("docker info failed");
    assert!(!none.pids_limit && !none.storage_quota);
    let unknown_fs = RuntimeCapabilities::from_docker_facts("overlayfs", "2", false, "", "rw");
    assert!(unknown_fs
        .detail
        .contains("backing filesystem unavailable (Docker did not report Backing Filesystem)"));
    let mounts = "/dev/a / ext4 rw 0 0\n/dev/b /var/lib/docker xfs rw,prjquota 0 0\n";
    assert_eq!(
        crate::profile_limits::mount_options_for(mounts, Path::new("/var/lib/docker/overlay2")),
        "rw,prjquota"
    );
    assert_eq!(
        crate::profile_limits::mount_options_for(mounts, Path::new("/home")),
        "rw"
    );
}

// --- the limits that end an attempt ------------------------------------------

#[test]
fn the_profile_deadline_times_out_only_after_confirmed_termination() {
    let root = scratch_root("profile-deadline");
    let (projects, oid) = one_project(&root, "ci-short");
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    let mut short = profile_named("ci-short");
    short.attempt_deadline = 100;
    h.engine = h
        .engine
        .with_execution_profiles(ExecutionProfiles::from_config(&[short]).unwrap());
    let outcome = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin");
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.absolute_deadline, Some(1100));

    // Past the deadline while the runtime will not confirm it is gone.
    h.clock.store(1100, Ordering::SeqCst);
    h.supervisor.answer(RuntimeProbe::Found);
    let err = submit(&h, outcome.execution_id, "a", 1100).unwrap_err();
    assert!(err.to_string().contains("deadline"), "{err}");
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert!(
        matches!(
            record.state(),
            AttemptState::Reconciling {
                cause: Some(StopCause::DeadlineExceeded),
                ..
            }
        ),
        "{}",
        record.state()
    );
    assert!(record.state().holds_slot());
    assert_eq!(record.stop_cause, Some(StopCause::DeadlineExceeded));

    // Confirmed gone: now, and only now, TimedOut.
    h.supervisor.answer(RuntimeProbe::Absent);
    let report = h.engine.reap_once(1101);
    assert_eq!(report.settled, vec![outcome.execution_id]);
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.state(), AttemptState::TimedOut);
    assert_eq!(record.stop_cause, Some(StopCause::DeadlineExceeded));
    assert_eq!(record.execution_profile, "ci-short");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn output_exhaustion_records_output_limit_exceeded_only_after_termination() {
    let root = scratch_root("profile-output");
    let (projects, oid) = one_project(&root, "ci-tiny-output");
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    let mut tiny = profile_named("ci-tiny-output");
    tiny.output_retained_bytes = 8;
    h.engine = h
        .engine
        .with_execution_profiles(ExecutionProfiles::from_config(&[tiny]).unwrap());
    let outcome = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin");

    // "echo ok" fits in 8 bytes; a step with more output does not.
    h.runner.answer("echo ok", "this is far more than eight bytes of output\n");
    h.supervisor.answer(RuntimeProbe::Found);
    let err = submit(&h, outcome.execution_id, "a", 1001).unwrap_err();
    assert!(matches!(err, ProtocolError::ExecutionFailed(_)), "{err}");
    assert!(err.to_string().contains("OUTPUT_LIMIT_EXCEEDED"), "{err}");
    assert!(err.to_string().contains("ci-tiny-output"), "{err}");

    // Termination not confirmed: the failure is not recorded as terminal yet.
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert!(
        matches!(
            record.state(),
            AttemptState::Reconciling {
                cause: Some(StopCause::OutputLimitExceeded),
                ..
            }
        ),
        "{}",
        record.state()
    );
    assert_ne!(record.state(), AttemptState::Failed);
    assert!(record.state().holds_slot());
    assert_eq!(record.stop_cause, Some(StopCause::OutputLimitExceeded));
    assert_eq!(record.steps[0].status, AttemptStepStatus::Failed);

    // Confirmed terminated: the explicit output_limit_exceeded failure.
    h.supervisor.answer(RuntimeProbe::Absent);
    let report = h.engine.reap_once(1002);
    assert_eq!(report.settled, vec![outcome.execution_id]);
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.state(), AttemptState::Failed);
    assert_eq!(record.stop_cause, Some(StopCause::OutputLimitExceeded));
    assert_eq!(record.stop_cause.unwrap().as_str(), "output_limit_exceeded");
    assert!(record
        .failure_reason
        .as_deref()
        .unwrap()
        .contains("OUTPUT_LIMIT_EXCEEDED"));
    assert!(record
        .lifecycle_history
        .contains(&AttemptState::Stopping {
            cause: StopCause::OutputLimitExceeded
        }));

    // The slot is released by the confirmed terminal state.
    assert!(h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .is_ok());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_runtime_reported_exhaustion_is_an_output_failure_even_when_retained_bytes_fit() {
    // The confined runner stops the container at the budget and keeps
    // exactly the budget; the flag, not the byte count, is the signal.
    let root = scratch_root("profile-output-flag");
    let (projects, oid) = one_project(&root, "ci-small");
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    struct FlagRunner;
    impl AttemptStepRuntime for FlagRunner {
        fn run(
            &self,
            _: &str,
            _: &Path,
            _: &SandboxConfig,
            _: &[(String, String)],
            _: &str,
            _: u64,
        ) -> Result<StepRun, String> {
            Ok(StepRun {
                exit_code: Some(137),
                stdout: "x".repeat(8),
                stderr: String::new(),
                failed_command: Some("echo ok".into()),
                output_exhausted: true,
            })
        }
    }
    h.engine = h.engine.with_step_runner(Arc::new(FlagRunner));
    let outcome = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin");
    let err = submit(&h, outcome.execution_id, "a", 1001).unwrap_err();
    assert!(err.to_string().contains("OUTPUT_LIMIT_EXCEEDED"), "{err}");
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.state(), AttemptState::Failed);
    assert_eq!(record.stop_cause, Some(StopCause::OutputLimitExceeded));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_memory_killed_step_fails_naming_the_profile_limit() {
    let root = scratch_root("profile-oom");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "exit 137")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin");
    let result = submit(&h, outcome.execution_id, "a", 1001).expect("submit reports the step");
    assert_eq!(result.exit_code, Some(137));
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.state(), AttemptState::Failed);
    assert_eq!(record.stop_cause, Some(StopCause::StepFailed));
    let reason = record.failure_reason.unwrap();
    assert!(reason.contains("memory limit 4294967296 bytes"), "{reason}");
    assert!(reason.contains("ci-unprivileged"), "{reason}");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn terminal_state_capacity_is_separate_from_output_capacity() {
    let huge = "é".repeat(TERMINAL_REASON_MAX_BYTES);
    let cut = terminal_reason(&huge);
    assert!(cut.len() <= TERMINAL_REASON_MAX_BYTES + "… [truncated]".len());
    assert!(cut.ends_with("[truncated]"));
    assert_eq!(terminal_reason("short"), "short");

    // Through the engine: a step whose stderr is far beyond the output
    // budget still leaves a terminal record whose reason fits.
    let root = scratch_root("profile-terminal-fits");
    let (projects, oid) = one_project(&root, "ci-small");
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin");
    h.runner.fail("echo ok");
    submit(&h, outcome.execution_id, "a", 1001).expect("a failed step is reported");
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.state(), AttemptState::Failed);
    assert!(record.failure_reason.unwrap().len() <= TERMINAL_REASON_MAX_BYTES + 16);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn attempt_deadline_never_exceeds_the_project_horizon() {
    assert_eq!(attempt_deadline(&ci_small(), 3600, 1000), 1000 + 1800);
    assert_eq!(attempt_deadline(&ci_small(), 600, 1000), 1600);
    let mut unbounded = ci_small();
    unbounded.attempt_deadline = 0;
    assert_eq!(attempt_deadline(&unbounded, 600, 1000), 1600);
}

// --- the gate -----------------------------------------------------------------

#[test]
fn the_gate_refuses_evidence_from_an_unbounded_or_unknown_profile() {
    let mut developer = profile_named("developer-weak");
    developer.workspace_bytes = 0;
    let set = ExecutionProfiles::from_config(&[developer]).unwrap();
    assert!(gate_evidence_check(&set, "ci-small").is_ok());
    let err = gate_evidence_check(&set, "").unwrap_err();
    assert!(err.contains("no execution profile"), "{err}");
    let err = gate_evidence_check(&set, "ci-nowhere").unwrap_err();
    assert!(err.contains("unknown"), "{err}");
    let err = gate_evidence_check(&set, "developer-weak").unwrap_err();
    assert!(err.contains("unbounded in workspace_bytes"), "{err}");

    // On a real record, the stamp decides; a pre-stamp record falls back
    // to its manifest's profile name.
    let root = scratch_root("profile-gate-record");
    let (projects, oid) = one_project(&root, "ci-small");
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin");
    let mut record = h.engine.get_attempt(outcome.execution_id).unwrap();
    let ctx = crate::gate::GateContext {
        execution_profiles: set.clone(),
        ..Default::default()
    };
    assert!(crate::gate::attempt_profile_admissible(&ctx, &record).is_ok());
    record.execution_profile = "developer-weak".to_string();
    assert!(crate::gate::attempt_profile_admissible(&ctx, &record).is_err());
    record.execution_profile.clear();
    record.manifest.execution_profile = "ci-nowhere".to_string();
    assert!(crate::gate::attempt_profile_admissible(&ctx, &record).is_err());
    std::fs::remove_dir_all(&root).ok();
}

// --- host concurrency ---------------------------------------------------------

#[test]
fn concurrency_hint_is_the_minimum_dimension_after_the_authority_reserve() {
    let gib = 1024u64 * 1024 * 1024;
    let host = HostCapacity {
        cpu_cores: 16.0,
        memory_bytes: 64 * gib,
        storage_bytes: Some(100 * gib),
    };
    let hint = concurrency_hint(host, AuthorityReserve::default(), &ci_small());
    assert_eq!(
        hint,
        ConcurrencyHint {
            by_cpu: 7,
            by_memory: 15,
            by_storage: Some(9),
            max_concurrent: 7,
        }
    );
    assert!(hint.to_string().contains("max concurrent attempts 7"), "{hint}");

    let small = HostCapacity {
        cpu_cores: 2.0,
        memory_bytes: 4 * gib,
        storage_bytes: None,
    };
    let hint = concurrency_hint(small, AuthorityReserve::default(), &ci_small());
    assert_eq!(hint.max_concurrent, 0, "nothing left after the reserve admits nothing");
    assert_eq!(hint.by_storage, None);

    assert_eq!(
        crate::profile_limits::mem_total_bytes("MemTotal:       16384 kB\nMemFree: 1 kB\n"),
        16384 * 1024
    );
    let measured = HostCapacity::measure(&std::env::temp_dir());
    assert!(measured.cpu_cores >= 1.0);
}

// --- `secret-identity-delivery-wiring`: the delivery default ------------------

fn parse_profile(extra: &str) -> ExecutionProfile {
    let yaml = format!(
        "name: p\ncpu_cores: 1\nmemory_bytes: 1024\npids_max: 8\nworkspace_bytes: 1024\n\
         attempt_deadline: 60\noutput_retained_bytes: 1024\n{extra}"
    );
    serde_saphyr::from_str(&yaml).unwrap()
}

#[test]
fn a_uid_or_gid_without_secret_delivery_resolves_to_file_delivery() {
    use crate::profile_limits::SecretDelivery;
    assert_eq!(parse_profile("uid: 1000\n").secret_delivery, SecretDelivery::File);
    assert_eq!(parse_profile("gid: 1000\n").secret_delivery, SecretDelivery::File);
}

#[test]
fn explicit_env_and_identity_free_profiles_keep_env_delivery() {
    use crate::profile_limits::SecretDelivery;
    let explicit = parse_profile("uid: 1000\nsecret_delivery: env\n");
    assert_eq!(explicit.secret_delivery, SecretDelivery::Env);
    assert_eq!(parse_profile("").secret_delivery, SecretDelivery::Env);
    assert_eq!(parse_profile("secret_delivery: file\n").secret_delivery, SecretDelivery::File);
    for p in ExecutionProfiles::builtin().names() {
        assert_eq!(
            ExecutionProfiles::builtin().get(p).unwrap().secret_delivery,
            SecretDelivery::Env
        );
    }
}
