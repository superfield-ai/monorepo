//! `ctx-executor-budgets`: the confined command adapter against a real
//! container. A step's command sees only its granted inputs, read-only, no
//! network, only its granted credentials; it is bounded by the plan's budgets;
//! credentials are redacted from what leaves it. Skipped where Docker or the
//! `alpine:3` image is missing.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();
// `tests-never-mutate-process-env`: the ambient variable that must not be
// forwarded, in this process's environment from before any test thread.
forge_core::pre_main_env!("CTX_EXEC_AMBIENT_SECRET" => "ambient-value");

use flowd_authority::context_ops::executor::*;
use flowd_authority::context_ops::*;
use forge_flow_model::types::StepConclusion;
use forge_flowd::context_executor::ConfinedCommandExecutor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const NOW: u64 = 1_000;
const CAPABILITY: &str = "confined-command/1";

fn have_image() -> bool {
    let ok = forge_sandbox::docker_available()
        && Command::new("docker")
            .args(["image", "inspect", "alpine:3"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    if !ok {
        forge_test_skip::skipping!("no docker, or no alpine:3, on this host");
    }
    ok
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-ctx-confined-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn budget() -> StepBudget {
    StepBudget {
        wall_time_secs: 30,
        input_bytes: 4096,
        output_bytes: 1024,
        tokens: 10,
        model_calls: 1,
        cost_units: 1,
    }
}

/// The leftover-container check counts every container of this process, so
/// these tests take turns.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Bench {
    _turn: std::sync::MutexGuard<'static, ()>,
    dir: PathBuf,
    rt: ContextOperationRuntime,
    store: CandidateStore,
    policy: GrantPolicy,
}

impl Bench {
    fn new(name: &str) -> Self {
        let turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch(name);
        let rt = ContextOperationRuntime::open(&dir.join("ops"), NOW).unwrap();
        rt.declare_limits(
            "ctl",
            NamespaceLimits {
                max_operations: 4,
                per_domain_concurrency: 1,
                per_domain_operations: 4,
                max_retry_attempts: 1,
                max_deadline_secs: 100_000,
                pool_concurrency: PoolReservations {
                    capture: 1,
                    reads: 1,
                    maintenance: 1,
                },
            },
        )
        .unwrap();
        let mut policy = GrantPolicy::default();
        policy.allow(
            CAPABILITY,
            AllowedGrants {
                credentials: ["API_KEY".to_string()].into(),
                ..AllowedGrants::default()
            },
        );
        Bench {
            _turn: turn,
            store: CandidateStore::open(&dir.join("candidates")).unwrap(),
            rt,
            policy,
            dir,
        }
    }

    /// Run `script` (via `sh -c`) as the one step of a fresh operation.
    fn run(
        &self,
        script: &str,
        budget: StepBudget,
        inputs: Vec<StepInput>,
        grants: &Grants,
    ) -> Result<StepRun, RunError> {
        self.run_with(script, budget, inputs, grants, |e| e)
    }

    /// [`Self::run`], with the executor adjusted by `tune` first.
    fn run_with(
        &self,
        script: &str,
        budget: StepBudget,
        inputs: Vec<StepInput>,
        grants: &Grants,
        tune: impl FnOnce(ConfinedCommandExecutor) -> ConfinedCommandExecutor,
    ) -> Result<StepRun, RunError> {
        let def = OperationDefinition {
            definition_id: "confined".into(),
            definition_revision: "r1".into(),
            steps: vec![StepDefinition {
                id: "only".into(),
                kind: "retrieval".into(),
                inputs: vec!["snapshot".into(), "notes".into()],
                outputs: vec!["out".into()],
                needs: vec![],
                executor_capability: CAPABILITY.into(),
                budget,
            }],
            concurrency: 1,
            retry: RetryPolicy {
                max_attempts: 1,
                backoff_secs: 1,
            },
            deadline_at: 10_000,
            cancellation: CancellationBehavior::Terminate,
        };
        let adm = self
            .rt
            .admit(
                AdmissionRequest {
                    namespace: "ctl".into(),
                    domain: "d".into(),
                    pool: CapacityPool::Maintenance,
                    causation_id: "c".into(),
                    idempotency_key: format!("k-{}", script.len()),
                    request_digest: format!("d-{script}"),
                    definition: def,
                    input_snapshot: InputSnapshotRef {
                        namespace: "ctl".into(),
                        commit_seq: 3,
                        digest: "b".repeat(64),
                    },
                },
                NOW,
            )
            .unwrap();
        let lease = self.rt.lease(adm.operation_id, "exec", 600, NOW).unwrap();
        let exec = Arc::new(tune(ConfinedCommandExecutor::new(
            CAPABILITY,
            "alpine:3",
            "sh",
            &["-c", script],
            &self.dir.join("scratch"),
        )));
        let mut runner = ContextStepRunner::new(&self.rt, &self.store, &self.policy);
        runner.grace = Duration::from_secs(10);
        runner.run_step(
            adm.operation_id,
            &lease,
            exec,
            inputs,
            grants,
            &CancelToken::new(),
            NOW,
        )
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn snapshot(bytes: &[u8]) -> Vec<StepInput> {
    vec![StepInput {
        name: "snapshot".into(),
        bytes: bytes.to_vec(),
    }]
}

fn leftover_containers() -> usize {
    let out = Command::new("docker")
        .args(["ps", "-aq", "--filter"])
        .arg(format!("name=ctx-exec-{}-", std::process::id()))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .count()
}

fn candidate_text(b: &Bench, run: &StepRun) -> String {
    match run {
        StepRun::Reported {
            retained: Some(c), ..
        } => {
            String::from_utf8_lossy(&b.store.read(&c.digest).expect("retained bytes")).into_owned()
        }
        other => panic!("expected a retained candidate, got {other:?}"),
    }
}

#[test]
fn a_command_reads_its_granted_input_and_its_output_is_retained_with_an_enforced_attestation() {
    if !have_image() {
        forge_test_skip::skipping!("docker or alpine:3 unavailable");
        return;
    }
    let b = Bench::new("granted");
    let run = b
        .run(
            "cat /workspace/snapshot; echo; wc -c < /workspace/snapshot",
            budget(),
            snapshot(b"hello snapshot"),
            &Grants::default(),
        )
        .unwrap();
    let text = candidate_text(&b, &run);
    assert!(text.starts_with("hello snapshot"), "{text:?}");
    let StepRun::Reported {
        retained,
        conclusion,
        ..
    } = &run
    else {
        unreachable!()
    };
    assert_eq!(*conclusion, StepConclusion::Success);
    let kept = retained.as_ref().unwrap();
    assert_eq!(kept.envelope.trust, InputTrust::EnforcedInput);
    assert!(kept.envelope.trust.ambient_knowledge_known());
    assert_eq!(
        kept.envelope.inputs[0].digest,
        sha256_hex(b"hello snapshot")
    );
    assert_eq!(leftover_containers(), 0);
}

#[test]
fn an_ungranted_input_and_the_host_are_invisible_and_nothing_is_writable() {
    if !have_image() {
        return;
    }
    let b = Bench::new("confined");
    // Data that exists on the host, beside the executor's scratch, and a plan
    // input ("notes") the step was not given.
    let secret_dir = b.dir.join("scratch");
    std::fs::create_dir_all(&secret_dir).unwrap();
    let host_secret = secret_dir.join("ungranted.txt");
    std::fs::write(&host_secret, "private").unwrap();
    let script = format!(
        "echo files:$(ls /workspace); \
         test -e /workspace/notes && echo NOTES-VISIBLE || echo notes-absent; \
         test -e {host} && echo HOST-VISIBLE || echo host-absent; \
         (touch /workspace/new 2>/dev/null && echo WRITABLE-INPUTS) || echo inputs-read-only; \
         (touch /etc/new 2>/dev/null && echo WRITABLE-ROOT) || echo root-read-only; \
         (wget -q -T 2 -O /dev/null http://1.1.1.1/ 2>/dev/null && echo NETWORK) || echo no-network",
        host = host_secret.display()
    );
    let run = b
        .run(&script, budget(), snapshot(b"s"), &Grants::default())
        .unwrap();
    let text = candidate_text(&b, &run);
    for expected in [
        "files:snapshot",
        "notes-absent",
        "host-absent",
        "inputs-read-only",
        "root-read-only",
        "no-network",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text:?}");
    }
    for leak in ["NOTES-VISIBLE", "HOST-VISIBLE", "WRITABLE", "NETWORK"] {
        assert!(!text.contains(leak), "{leak} in {text:?}");
    }
    assert_eq!(leftover_containers(), 0);
}

#[test]
fn only_granted_credentials_reach_the_environment_and_never_the_retained_output() {
    if !have_image() {
        return;
    }
    // A variable in this process's environment must not be forwarded; it is
    // set before main by `pre_main_env!`.
    assert_eq!(
        std::env::var("CTX_EXEC_AMBIENT_SECRET").as_deref(),
        Ok("ambient-value")
    );
    let b = Bench::new("env");
    let mut grants = Grants::default();
    grants
        .credentials
        .insert("API_KEY".into(), Secret::new("granted-value-123"));
    let run = b
        .run(
            "env | cut -d= -f1 | sort | tr '\\n' ' '; test -n \"$API_KEY\" && echo has-key",
            budget(),
            snapshot(b"s"),
            &grants,
        )
        .unwrap();
    let text = candidate_text(&b, &run);
    assert!(
        text.contains("API_KEY") && text.contains("has-key"),
        "{text:?}"
    );
    assert!(!text.contains("CTX_EXEC_AMBIENT_SECRET"), "{text:?}");
    assert!(!text.contains("granted-value-123") && !text.contains("ambient-value"));

    // A command that prints the credential has its output discarded.
    let leaking = b
        .run("echo $API_KEY", budget(), snapshot(b"s2"), &grants)
        .unwrap();
    let StepRun::Reported {
        retained,
        conclusion,
        error,
        ..
    } = leaking
    else {
        panic!()
    };
    assert_eq!(conclusion, StepConclusion::Failure);
    assert!(
        retained.is_none(),
        "an output carrying a credential is never retained"
    );
    let error = error.unwrap();
    assert!(!error.contains("granted-value-123"), "{error}");
    assert!(error.contains("granted credential"), "{error}");
    assert_eq!(leftover_containers(), 0);
}

#[test]
fn a_failing_command_reports_its_stderr_with_credentials_redacted() {
    if !have_image() {
        return;
    }
    let b = Bench::new("redact");
    let mut grants = Grants::default();
    grants
        .credentials
        .insert("API_KEY".into(), Secret::new("tok-9f8e7d6c"));
    let run = b
        .run(
            "echo \"auth failed with $API_KEY\" >&2; exit 7",
            budget(),
            snapshot(b"s"),
            &grants,
        )
        .unwrap();
    let StepRun::Reported {
        retained,
        conclusion,
        error,
        ..
    } = run
    else {
        panic!()
    };
    assert_eq!(conclusion, StepConclusion::Failure);
    assert!(retained.is_none());
    let error = error.unwrap();
    assert!(
        error.contains("auth failed") && error.contains("[redacted]"),
        "{error}"
    );
    assert!(!error.contains("tok-9f8e7d6c"), "{error}");
    assert_eq!(leftover_containers(), 0);
}

#[test]
fn an_output_past_the_budget_kills_the_container_and_is_never_a_candidate() {
    if !have_image() {
        return;
    }
    let b = Bench::new("output-cap");
    let started = Instant::now();
    let run = b
        .run(
            "head -c 200000 /dev/zero | tr '\\0' x; sleep 30",
            budget(),
            snapshot(b"s"),
            &Grants::default(),
        )
        .unwrap();
    let StepRun::Reported {
        retained,
        conclusion,
        error,
        ..
    } = run
    else {
        panic!()
    };
    assert_eq!(conclusion, StepConclusion::Failure);
    assert!(retained.is_none());
    let error = error.unwrap();
    assert!(error.contains("OutputBytes"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "it did not wait for sleep 30"
    );
    assert_eq!(leftover_containers(), 0);
}

#[test]
fn the_wall_time_budget_stops_a_runaway_container() {
    if !have_image() {
        return;
    }
    let b = Bench::new("wall");
    let mut tight = budget();
    tight.wall_time_secs = 2;
    let started = Instant::now();
    let run = b
        .run("sleep 60", tight, snapshot(b"s"), &Grants::default())
        .unwrap();
    let StepRun::Reported {
        retained,
        conclusion,
        ..
    } = run
    else {
        panic!()
    };
    assert_eq!(conclusion, StepConclusion::TimedOut);
    assert!(retained.is_none());
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        leftover_containers(),
        0,
        "the timed-out container was removed"
    );
}

#[test]
fn an_egress_grant_is_refused_because_this_adapter_has_no_egress_proxy() {
    if !have_image() {
        return;
    }
    let mut b = Bench::new("egress");
    b.policy.allow(
        CAPABILITY,
        AllowedGrants {
            egress: ["example.com".to_string()].into(),
            ..AllowedGrants::default()
        },
    );
    let mut grants = Grants::default();
    grants.egress.insert("example.com".into());
    let run = b
        .run("echo should-not-run", budget(), snapshot(b"s"), &grants)
        .unwrap();
    let StepRun::Reported {
        retained, error, ..
    } = run
    else {
        panic!()
    };
    assert!(retained.is_none());
    assert!(error.unwrap().contains("egress"));
}

#[test]
fn the_adapter_redacts_credentials_from_its_own_error_text_before_anything_else_sees_it() {
    if !have_image() {
        return;
    }
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("direct");
    let exec = ConfinedCommandExecutor::new(
        CAPABILITY,
        "alpine:3",
        "sh",
        &["-c", "echo \"denied for tok-direct-1234\" >&2; exit 9"],
        &dir.join("scratch"),
    );
    let mut grants = Grants::default();
    grants
        .credentials
        .insert("API_KEY".into(), Secret::new("tok-direct-1234"));
    let envelope = InputEnvelope {
        operation_id: forge_flowd_protocol::OperationId::new(),
        step_id: "only".into(),
        fence: 1,
        snapshot: InputSnapshotRef {
            namespace: "ctl".into(),
            commit_seq: 1,
            digest: "c".repeat(64),
        },
        inputs: vec![],
        trust: InputTrust::EnforcedInput,
        digest: String::new(),
    };
    let b = budget();
    let request = StepRequest {
        envelope: &envelope,
        inputs: &[],
        grants: &grants,
        budget: &b,
    };
    let err = exec
        .execute(&request, &Meter::new(b.clone()), &CancelToken::new())
        .unwrap_err();
    let ExecFailure::Failed(text) = err else {
        panic!("expected a failure, got {err:?}")
    };
    assert!(
        text.contains("denied for") && text.contains("[redacted]"),
        "{text}"
    );
    assert!(!text.contains("tok-direct-1234"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A docker client that refuses the first `fail_rms` removes, counting every
/// remove in `<dir>/rm-count`, and passes everything else to the real one.
/// `context-executor-ignores-docker-errors`: on a loaded daemon a remove
/// fails or lands early; this makes that happen on cue, with no load.
fn flaky_docker(dir: &Path, fail_rms: u32) -> PathBuf {
    let real = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v docker"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let count = dir.join("rm-count");
    let client = dir.join("flaky-docker");
    std::fs::write(
        &client,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = rm ]; then\n\
               n=$(cat '{count}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{count}'\n\
               if [ $n -le {fail_rms} ]; then echo 'flaky: refusing rm' >&2; exit 1; fi\n\
             fi\n\
             exec '{real}' \"$@\"\n",
            count = count.display(),
            real = real.trim(),
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).unwrap();
    client
}

fn rm_count(dir: &Path) -> u32 {
    std::fs::read_to_string(dir.join("rm-count"))
        .map(|s| s.trim().parse().unwrap())
        .unwrap_or(0)
}

#[test]
fn a_refused_remove_is_retried_until_the_container_is_gone() {
    if !have_image() {
        forge_test_skip::skipping!("docker or alpine:3 unavailable");
        return;
    }
    let b = Bench::new("rm-retried");
    let client = flaky_docker(&b.dir, 1);
    let run = b
        .run_with(
            "echo ok",
            budget(),
            snapshot(b"x"),
            &Grants::default(),
            |e| e.with_docker_client(&client),
        )
        .unwrap();
    assert_eq!(candidate_text(&b, &run).trim(), "ok");
    assert!(rm_count(&b.dir) >= 2, "the refused remove was retried");
    assert_eq!(leftover_containers(), 0);
}

#[test]
fn a_remove_refused_past_the_deadline_fails_the_step_by_name() {
    if !have_image() {
        forge_test_skip::skipping!("docker or alpine:3 unavailable");
        return;
    }
    let b = Bench::new("rm-refused");
    let client = flaky_docker(&b.dir, u32::MAX);
    let run = b
        .run_with(
            "echo ok",
            budget(),
            snapshot(b"x"),
            &Grants::default(),
            |e| {
                e.with_docker_client(&client)
                    .with_cleanup_deadline(Duration::from_millis(500))
            },
        )
        .unwrap();
    let text = format!("{run:?}");
    assert!(
        text.contains("cleanup failed: container ctx-exec-") && text.contains("was not removed"),
        "{text}"
    );
    assert!(
        !matches!(
            run,
            StepRun::Reported {
                retained: Some(_),
                ..
            }
        ),
        "{text}"
    );
    // The real client cleans up what the refusing one would not.
    let ids = Command::new("docker")
        .args(["ps", "-aq", "--filter"])
        .arg(format!("name=ctx-exec-{}-", std::process::id()))
        .output()
        .unwrap();
    for id in String::from_utf8_lossy(&ids.stdout).split_whitespace() {
        let _ = Command::new("docker").args(["rm", "-f", "-v", id]).output();
    }
    assert_eq!(leftover_containers(), 0);
}
