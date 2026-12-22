//! The step, gate, and attest commands: receipts, the run-time promotion check, human gates, eager rollback, and the log.
//! Everything runs real programs (`true`, `false`, `mkdir`, `touch`) against real directories and a real KMS key.

use melt_cred::kms::Kms;
use melt_runbook::engine::{roots, Attestor, Engine, EventSink, FileSink, Outcome, EXIT_PARKED};
use melt_runbook::model::Env;
use melt_runbook::store::{FileStore, Record, RecordKind};
use melt_runbook::{exemplar, Flow};
use melt_worker::spawn::Limits;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const T0: u64 = 1_800_000_000;
const DIGEST: &str = "sha256:aaaaaaaa";

fn record_file(kind: &str, runbook: &str, digest: &str, step: &str) -> String {
    let mut hash = Sha256::new();
    for part in [kind, runbook, digest, step] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("{kind}__{hex}.rec")
}

struct Lab {
    dir: PathBuf,
    kms: Arc<Kms>,
    clock: Arc<AtomicU64>,
    /// What the engine reads from its environment in place of the process's: `Some` sets a variable, `None` unsets
    /// it. Any other variable comes from the process.
    vars: RefCell<BTreeMap<String, Option<String>>>,
}

impl Lab {
    fn new(tag: &str) -> Lab {
        // The cutover steps declare `cutover-token`. The node's secret store would put it in the environment.
        let vars = BTreeMap::from([(
            "CUTOVER_TOKEN".to_string(),
            Some("test-cutover-secret".to_string()),
        )]);
        let dir = std::env::temp_dir().join(format!("melt-runbook-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo/crates")).unwrap();
        fs::write(dir.join("repo/crates/a.txt"), "one").unwrap();
        fs::write(dir.join("repo/Cargo.lock"), "lock").unwrap();
        Lab {
            dir,
            kms: Arc::new(Kms::new(vec![(1, [4u8; 32])]).unwrap()),
            clock: Arc::new(AtomicU64::new(T0)),
            vars: RefCell::new(vars),
        }
    }

    /// Set (`Some`) or unset (`None`) a variable in the environment the next engine reads.
    fn set_var(&self, key: &str, value: Option<&str>) {
        self.vars
            .borrow_mut()
            .insert(key.to_string(), value.map(str::to_string));
    }

    fn engine<'a>(&self, flow: &'a Flow, env: Env, digest: &str) -> Engine<'a> {
        let clock = self.clock.clone();
        Engine {
            flow,
            node_env: env,
            node_name: format!("{}-node", env.name()),
            digest: digest.to_string(),
            store: Box::new(FileStore::new(&self.dir.join("records"), self.kms.clone()).unwrap()),
            roots: roots(&[("app", &self.dir.join("repo"))]),
            sink: Box::new(FileSink(self.dir.join("events.jsonl"))),
            clock: Arc::new(move || clock.load(Ordering::SeqCst)),
            limits: Limits {
                timeout: Duration::from_secs(20),
                max_output: 4096,
            },
            operator: "test-operator".into(),
            process_env: {
                let vars = self.vars.borrow().clone();
                Box::new(move |k| match vars.get(k) {
                    Some(v) => v.clone(),
                    None => std::env::var(k).ok(),
                })
            },
        }
    }

    fn advance(&self, secs: u64) {
        self.clock.fetch_add(secs, Ordering::SeqCst);
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).display().to_string()
    }

    fn events(&self) -> Vec<serde_json::Value> {
        fs::read_to_string(self.dir.join("events.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The exemplar with every command replaced by `true`, so tests override only what they care about.
fn flow_of_trues() -> Flow {
    let mut f = exemplar("app-upgrade");
    for s in &mut f.steps {
        if s.env.contains_key("MELT_CMD") {
            s.env.insert("MELT_CMD".into(), "true".into());
        }
    }
    f
}

#[test]
fn step_timeout_overrides_engine_default() {
    let lab = Lab::new("step-timeout");
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "ci:code-readiness", "sleep 0.1");
    flow.steps
        .iter_mut()
        .find(|s| s.id == "ci:code-readiness")
        .unwrap()
        .timeout_minutes = Some(1);
    let mut engine = lab.engine(&flow, Env::Ci, DIGEST);
    engine.limits.timeout = Duration::from_millis(1);
    assert_eq!(engine.run_step("ci:code-readiness"), Outcome::Passed);
}

fn set_cmd(f: &mut Flow, id: &str, cmd: &str) {
    f.steps
        .iter_mut()
        .find(|s| s.id == id)
        .unwrap()
        .env
        .insert("MELT_CMD".into(), cmd.into());
}

fn human(scopes: &[&str]) -> Attestor {
    Attestor {
        id: "alice".into(),
        human: true,
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
    }
}

fn run_env(lab: &Lab, flow: &Flow, env: Env, digest: &str) -> Vec<(String, Outcome)> {
    let ids: Vec<(String, bool)> = flow
        .steps
        .iter()
        .filter(|s| s.runs_on.contains(&format!("env:{}", env.name())))
        .map(|s| {
            (
                s.id.clone(),
                s.env.get("MELT_STEP_KIND").map(String::as_str) == Some("gate"),
            )
        })
        .collect();
    let mut out = Vec::new();
    let mut done = std::collections::HashSet::new();
    // Run in dependency order: repeatedly take any step whose in-environment needs are done.
    while done.len() < ids.len() {
        let next = ids
            .iter()
            .find(|(id, _)| {
                !done.contains(id)
                    && flow
                        .steps
                        .iter()
                        .find(|s| &s.id == id)
                        .unwrap()
                        .needs
                        .iter()
                        .all(|n| done.contains(n) || !ids.iter().any(|(i, _)| i == n))
            })
            .cloned()
            .expect("acyclic");
        let mut e = lab.engine(flow, env, digest);
        let outcome = if next.1 {
            e.run_gate(&next.0)
        } else {
            e.run_step(&next.0)
        };
        out.push((next.0.clone(), outcome));
        done.insert(next.0);
    }
    out
}

#[test]
fn the_whole_chain_runs_ci_then_stage_then_prod_with_two_human_gates() {
    let lab = Lab::new("chain");
    let flow = flow_of_trues();

    let ci = run_env(&lab, &flow, Env::Ci, DIGEST);
    assert!(ci.iter().all(|(_, o)| *o == Outcome::Passed), "{ci:?}");

    let stage = run_env(&lab, &flow, Env::Stage, DIGEST);
    let (last_id, last) = stage.last().unwrap();
    assert_eq!(
        (last_id.as_str(), last),
        ("stage:report", &Outcome::Parked),
        "the stage report waits for a person: {stage:?}"
    );
    assert_eq!(Outcome::Parked.exit_code(), EXIT_PARKED);
    let mut e = lab.engine(&flow, Env::Stage, DIGEST);
    assert_eq!(
        e.attest(
            "stage:report",
            &human(&[]),
            "rehearsal reviewed, link filed"
        ),
        Outcome::Passed
    );
    assert_eq!(
        lab.engine(&flow, Env::Stage, DIGEST)
            .run_gate("stage:report"),
        Outcome::Passed
    );

    // Production: everything up to the authorization runs, then it parks until a person with the cutover scope decides.
    let mut ran = Vec::new();
    for id in [
        "prod:baseline",
        "prod:backup-snapshot",
        "prod:preflight-live",
    ] {
        ran.push(lab.engine(&flow, Env::Prod, DIGEST).run_step(id));
    }
    assert!(ran.iter().all(|o| *o == Outcome::Passed), "{ran:?}");
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_gate("prod:authorize-cutover"),
        Outcome::Parked
    );
    assert!(
        matches!(
            lab.engine(&flow, Env::Prod, DIGEST)
                .run_step("prod:execute-migrate"),
            Outcome::Refused(_)
        ),
        "no migration before the authorization"
    );
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST).attest(
            "prod:authorize-cutover",
            &human(&["cutover"]),
            "approved for the maintenance window"
        ),
        Outcome::Passed
    );
    for id in [
        "prod:execute-migrate",
        "prod:execute-rollout",
        "prod:verify-postflight",
    ] {
        let o = if id == "prod:authorize-cutover" {
            unreachable!()
        } else {
            lab.engine(&flow, Env::Prod, DIGEST).run_step(id)
        };
        assert_eq!(o, Outcome::Passed, "{id}");
    }
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_gate("prod:authorize-cutover"),
        Outcome::Passed
    );
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST).attest(
            "prod:report",
            &human(&[]),
            "rollout report filed"
        ),
        Outcome::Passed
    );
}

#[test]
fn a_later_environment_will_not_start_without_the_earlier_one() {
    let lab = Lab::new("promo");
    let flow = flow_of_trues();
    // Stage with nothing done in ci.
    let o = lab
        .engine(&flow, Env::Stage, DIGEST)
        .run_step("stage:baseline");
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("ci:") && m.contains("no valid record")),
        "{o:?}"
    );
    assert_eq!(o.exit_code(), 3);
    // Prod with nothing done in stage.
    let o = lab
        .engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:baseline");
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("stage:")),
        "{o:?}"
    );
    // Ci done, but for another digest: not enough.
    run_env(&lab, &flow, Env::Ci, "sha256:bbbbbbbb");
    assert!(
        matches!(
            lab.engine(&flow, Env::Stage, DIGEST)
                .run_step("stage:baseline"),
            Outcome::Refused(_)
        ),
        "records are bound to a digest"
    );
    run_env(&lab, &flow, Env::Ci, DIGEST);
    assert_eq!(
        lab.engine(&flow, Env::Stage, DIGEST)
            .run_step("stage:baseline"),
        Outcome::Passed
    );
}

#[test]
fn one_missing_earlier_step_blocks_the_whole_next_environment() {
    let lab = Lab::new("partial");
    let flow = flow_of_trues();
    for id in [
        "ci:code-readiness",
        "ci:image-provenance",
        "ci:migration-review",
        "ci:compat-fixtures",
    ] {
        assert_eq!(
            lab.engine(&flow, Env::Ci, DIGEST).run_step(id),
            Outcome::Passed
        );
    }
    // ci:rehearse never ran.
    let o = lab
        .engine(&flow, Env::Stage, DIGEST)
        .run_step("stage:baseline");
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("ci:rehearse")),
        "{o:?}"
    );
}

#[test]
fn an_expired_earlier_receipt_stops_promotion_until_it_is_redone() {
    let lab = Lab::new("expiry");
    let flow = flow_of_trues();
    run_env(&lab, &flow, Env::Ci, DIGEST);
    run_env(&lab, &flow, Env::Stage, DIGEST);
    lab.engine(&flow, Env::Stage, DIGEST)
        .attest("stage:report", &human(&[]), "ok");
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:baseline"),
        Outcome::Passed
    );
    // Three hours later the two-hour stage baseline no longer counts, so prod cannot start a new step.
    lab.advance(3 * 3600);
    let o = lab
        .engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:backup-snapshot");
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("stage:") && m.contains("no valid record")),
        "the promotion check itself must name the expired stage step: {o:?}"
    );
    // Redo the stage receipts and the gate still stands, because it is bound to the digest and does not lapse.
    let stage = run_env(&lab, &flow, Env::Stage, DIGEST);
    assert!(
        stage
            .iter()
            .any(|(id, o)| id == "stage:baseline" && *o == Outcome::Passed),
        "{stage:?}"
    );
    // The production baseline is a two-hour receipt as well, and its lifetime ran out too, so it must be redone first.
    let o = lab
        .engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:backup-snapshot");
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("prod:baseline") && m.contains("not passed")),
        "{o:?}"
    );
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:baseline"),
        Outcome::Passed
    );
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:backup-snapshot"),
        Outcome::Passed
    );
}

#[test]
fn a_node_only_runs_steps_of_its_own_environment() {
    let lab = Lab::new("node");
    let flow = flow_of_trues();
    let o = lab
        .engine(&flow, Env::Stage, DIGEST)
        .run_step("ci:code-readiness");
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("stage node")),
        "{o:?}"
    );
    let o = lab.engine(&flow, Env::Ci, DIGEST).run_step("prod:baseline");
    assert!(matches!(o, Outcome::Refused(_)));
    let mut e = lab.engine(&flow, Env::Ci, DIGEST);
    assert!(
        matches!(
            e.attest("stage:report", &human(&[]), "x"),
            Outcome::Refused(_)
        ),
        "a ci node cannot attest a stage gate"
    );
    assert!(matches!(
        lab.engine(&flow, Env::Ci, DIGEST).run_step("no:such-step"),
        Outcome::Refused(_)
    ));
}

#[test]
fn a_receipt_skips_the_command_until_something_it_depends_on_changes() {
    let lab = Lab::new("receipt");
    let mut flow = flow_of_trues();
    // `mkdir` fails if the directory exists, so a second real execution would fail while a skip passes.
    set_cmd(
        &mut flow,
        "ci:compat-fixtures",
        &format!("mkdir {}", lab.path("ran-compat")),
    );
    run_env(&lab, &flow, Env::Ci, DIGEST); // first run executes the command
    assert!(Path::new(&lab.path("ran-compat")).exists());
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:compat-fixtures"),
        Outcome::SkippedByReceipt,
        "same digest, same files: no rerun"
    );

    // A dependency changes: the receipt no longer holds, so the command runs again (and mkdir fails, proving it ran).
    fs::write(lab.dir.join("repo/crates/a.txt"), "two").unwrap();
    assert!(
        matches!(
            lab.engine(&flow, Env::Ci, DIGEST)
                .run_step("ci:compat-fixtures"),
            Outcome::Failed(_)
        ),
        "a changed file invalidates the receipt"
    );
    fs::remove_dir_all(lab.path("ran-compat")).unwrap();
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:compat-fixtures"),
        Outcome::Passed,
        "it reruns and records a fresh receipt"
    );
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:compat-fixtures"),
        Outcome::SkippedByReceipt
    );

    // A new file under a dependency pattern also counts.
    fs::write(lab.dir.join("repo/crates/b.txt"), "new").unwrap();
    assert!(matches!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:compat-fixtures"),
        Outcome::Failed(_)
    ));
    fs::remove_dir_all(lab.path("ran-compat")).unwrap();
    lab.engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:compat-fixtures");

    // A different digest never uses another digest's receipt, so with its own earlier steps done it runs the command for real.
    fs::remove_dir_all(lab.path("ran-compat")).unwrap();
    for id in ["ci:code-readiness", "ci:migration-review"] {
        assert_eq!(
            lab.engine(&flow, Env::Ci, "sha256:cccccccc").run_step(id),
            Outcome::Passed
        );
    }
    assert_eq!(
        lab.engine(&flow, Env::Ci, "sha256:cccccccc")
            .run_step("ci:compat-fixtures"),
        Outcome::Passed,
        "it ran, so the directory was recreated"
    );
}

#[test]
fn a_receipt_expires_and_needs_its_artifacts() {
    let lab = Lab::new("ttl");
    let mut flow = flow_of_trues();
    // The command creates its artifact, a directory, so a real execution fails if it already exists.
    let artifact = lab.path("proof-dir");
    set_cmd(
        &mut flow,
        "ci:compat-fixtures",
        &format!("mkdir {artifact}"),
    );
    flow.steps
        .iter_mut()
        .find(|s| s.id == "ci:compat-fixtures")
        .unwrap()
        .env
        .insert("MELT_ARTIFACTS".into(), artifact.clone());
    run_env(&lab, &flow, Env::Ci, DIGEST);
    assert!(Path::new(&artifact).exists());
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:compat-fixtures"),
        Outcome::SkippedByReceipt
    );

    // The artifact goes missing: the receipt is no longer enough, so the command runs again and recreates it.
    fs::remove_dir_all(&artifact).unwrap();
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:compat-fixtures"),
        Outcome::Passed,
        "it reran, because mkdir succeeded"
    );
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:compat-fixtures"),
        Outcome::SkippedByReceipt
    );

    // The lifetime runs out (ci:compat-fixtures is 48 hours). A rerun that executes fails here because the directory exists.
    lab.advance(47 * 3600);
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:compat-fixtures"),
        Outcome::SkippedByReceipt
    );
    lab.advance(2 * 3600);
    assert!(
        matches!(
            lab.engine(&flow, Env::Ci, DIGEST)
                .run_step("ci:compat-fixtures"),
            Outcome::Failed(_)
        ),
        "past 48 hours it reruns"
    );
}

#[test]
fn a_step_that_succeeds_without_producing_its_declared_artifacts_fails() {
    let lab = Lab::new("noartifact");
    let mut flow = flow_of_trues();
    let missing = lab.path("never-made.dump");
    flow.steps
        .iter_mut()
        .find(|s| s.id == "ci:compat-fixtures")
        .unwrap()
        .env
        .insert("MELT_ARTIFACTS".into(), missing);
    let o = lab
        .engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:code-readiness");
    assert_eq!(o, Outcome::Passed);
    let o = lab
        .engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:image-provenance");
    assert_eq!(o, Outcome::Passed);
    lab.engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:migration-review");
    let o = lab
        .engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:compat-fixtures");
    assert!(
        matches!(&o, Outcome::Failed(m) if m.contains("did not produce")),
        "{o:?}"
    );
    assert!(
        matches!(
            lab.engine(&flow, Env::Ci, DIGEST).run_step("ci:rehearse"),
            Outcome::Refused(_)
        ),
        "and nothing downstream may start on a receipt that was never written"
    );
}

#[test]
fn a_step_will_not_start_until_the_steps_it_needs_have_passed_for_this_digest() {
    let lab = Lab::new("needs");
    let flow = flow_of_trues();
    // ci:image-provenance needs ci:code-readiness, which has not run.
    let o = lab
        .engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:image-provenance");
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("ci:code-readiness has not passed")),
        "{o:?}"
    );
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:code-readiness"),
        Outcome::Passed
    );
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:image-provenance"),
        Outcome::Passed
    );
    // A pass for another digest does not count.
    let o = lab
        .engine(&flow, Env::Ci, "sha256:99999999")
        .run_step("ci:image-provenance");
    assert!(matches!(o, Outcome::Refused(_)));
}

#[test]
fn the_eager_rollback_runs_when_postflight_failed_even_though_it_needs_postflight() {
    let lab = Lab::new("rb-direct");
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "prod:verify-postflight", "false");
    set_cmd(
        &mut flow,
        "prod:rollback-eager",
        &format!("touch {}", lab.path("rolled-back")),
    );
    ready_for_prod(&lab, &flow);
    lab.engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:execute-migrate");
    lab.engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:execute-rollout");
    let _ = fs::remove_file(lab.path("rolled-back"));
    // workctl's `if: failure()` step calls the step command directly. It must run, though postflight has no record.
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:rollback-eager"),
        Outcome::Passed
    );
    assert!(Path::new(&lab.path("rolled-back")).exists());
    // Its only need is the step it answers, so once the environment checks pass it may run at any point in production.
    // That is safe: restoring the prior digest is what it does.
}

#[test]
fn a_check_runs_every_time_and_may_retry() {
    let lab = Lab::new("check");
    let mut flow = flow_of_trues();
    set_cmd(
        &mut flow,
        "ci:code-readiness",
        &format!("mkdir {}", lab.path("once")),
    );
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:code-readiness"),
        Outcome::Passed
    );
    assert!(
        matches!(
            lab.engine(&flow, Env::Ci, DIGEST)
                .run_step("ci:code-readiness"),
            Outcome::Failed(_)
        ),
        "a check is not skipped, so the second run executed and mkdir failed"
    );

    set_cmd(&mut flow, "ci:code-readiness", "false");
    flow.steps
        .iter_mut()
        .find(|s| s.id == "ci:code-readiness")
        .unwrap()
        .env
        .insert("MELT_RETRY".into(), "3".into());
    let o = lab
        .engine(&flow, Env::Ci, "sha256:dddddddd")
        .run_step("ci:code-readiness");
    assert!(
        matches!(&o, Outcome::Failed(m) if m.contains("after 3 attempts")),
        "{o:?}"
    );
}

#[test]
fn a_failed_command_leaves_no_record_and_so_promotes_nothing() {
    let lab = Lab::new("failed");
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "ci:rehearse", "false");
    run_env(&lab, &flow, Env::Ci, DIGEST);
    assert!(matches!(
        lab.engine(&flow, Env::Stage, DIGEST)
            .run_step("stage:baseline"),
        Outcome::Refused(_)
    ));
    let mut ok = flow.clone();
    set_cmd(&mut ok, "ci:rehearse", "true");
    assert!(run_env(&lab, &ok, Env::Ci, DIGEST)
        .iter()
        .all(|(_, outcome)| *outcome == Outcome::Passed));
    assert_eq!(
        lab.engine(&ok, Env::Stage, DIGEST)
            .run_step("stage:baseline"),
        Outcome::Passed
    );
}

#[test]
fn only_a_human_with_the_right_scope_attests_and_only_for_that_digest() {
    let lab = Lab::new("attest");
    let flow = flow_of_trues();
    run_env(&lab, &flow, Env::Ci, DIGEST);
    run_env(&lab, &flow, Env::Stage, DIGEST);
    let agent = Attestor {
        id: "robot".into(),
        human: false,
        scopes: vec!["cutover".into()],
    };
    assert!(
        matches!(
            lab.engine(&flow, Env::Stage, DIGEST)
                .attest("stage:report", &agent, "looks fine"),
            Outcome::Refused(_)
        ),
        "an agent never attests, whatever scopes it holds"
    );
    let nobody = Attestor {
        id: String::new(),
        human: true,
        scopes: vec![],
    };
    assert!(matches!(
        lab.engine(&flow, Env::Stage, DIGEST)
            .attest("stage:report", &nobody, "x"),
        Outcome::Refused(_)
    ));
    assert!(
        matches!(
            lab.engine(&flow, Env::Stage, DIGEST)
                .attest("stage:report", &human(&[]), "  "),
            Outcome::Refused(_)
        ),
        "a decision needs words"
    );
    assert!(
        matches!(
            lab.engine(&flow, Env::Stage, DIGEST)
                .attest("stage:baseline", &human(&[]), "x"),
            Outcome::Refused(_)
        ),
        "only gates take attestations"
    );
    assert_eq!(
        lab.engine(&flow, Env::Stage, DIGEST)
            .run_gate("stage:report"),
        Outcome::Parked,
        "none of the refusals recorded anything"
    );

    assert_eq!(
        lab.engine(&flow, Env::Stage, DIGEST)
            .attest("stage:report", &human(&[]), "reviewed"),
        Outcome::Passed
    );
    assert_eq!(
        lab.engine(&flow, Env::Stage, DIGEST)
            .run_gate("stage:report"),
        Outcome::Passed
    );
    // The same decision does not cover a different build.
    run_env(&lab, &flow, Env::Ci, "sha256:eeeeeeee");
    run_env(&lab, &flow, Env::Stage, "sha256:eeeeeeee");
    assert_eq!(
        lab.engine(&flow, Env::Stage, "sha256:eeeeeeee")
            .run_gate("stage:report"),
        Outcome::Parked
    );
}

#[test]
fn authorizing_the_cutover_needs_the_cutover_scope() {
    let lab = Lab::new("cutover");
    let flow = flow_of_trues();
    run_env(&lab, &flow, Env::Ci, DIGEST);
    run_env(&lab, &flow, Env::Stage, DIGEST);
    lab.engine(&flow, Env::Stage, DIGEST)
        .attest("stage:report", &human(&[]), "ok");
    for id in [
        "prod:baseline",
        "prod:backup-snapshot",
        "prod:preflight-live",
    ] {
        lab.engine(&flow, Env::Prod, DIGEST).run_step(id);
    }
    let o = lab.engine(&flow, Env::Prod, DIGEST).attest(
        "prod:authorize-cutover",
        &human(&["reports:read"]),
        "go",
    );
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("cutover scope")),
        "{o:?}"
    );
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_gate("prod:authorize-cutover"),
        Outcome::Parked
    );
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST).attest(
            "prod:authorize-cutover",
            &human(&["cutover"]),
            "go"
        ),
        Outcome::Passed
    );
}

#[test]
fn a_gate_cannot_be_attested_before_the_earlier_environment_is_done() {
    let lab = Lab::new("early");
    let flow = flow_of_trues();
    let o = lab
        .engine(&flow, Env::Stage, DIGEST)
        .attest("stage:report", &human(&[]), "trust me");
    assert!(matches!(o, Outcome::Refused(_)), "{o:?}");
}

/// Set up a production run that has passed authorization, ready to execute.
fn ready_for_prod(lab: &Lab, flow: &Flow) {
    run_env(lab, flow, Env::Ci, DIGEST);
    run_env(lab, flow, Env::Stage, DIGEST);
    lab.engine(flow, Env::Stage, DIGEST)
        .attest("stage:report", &human(&[]), "ok");
    for id in [
        "prod:baseline",
        "prod:backup-snapshot",
        "prod:preflight-live",
    ] {
        assert_eq!(
            lab.engine(flow, Env::Prod, DIGEST).run_step(id),
            Outcome::Passed
        );
    }
    lab.engine(flow, Env::Prod, DIGEST).attest(
        "prod:authorize-cutover",
        &human(&["cutover"]),
        "go",
    );
}

/// An upgrade still resumes by record: a second approval of its cutover does not run a finished run step again. Only an
/// operation binds its run steps to the approval (docs/design/runbooks.md, "Runbook kinds").
#[test]
fn an_upgrade_run_step_resumes_by_record_after_a_new_approval() {
    let lab = Lab::new("upgrade-resume");
    let mut flow = flow_of_trues();
    set_cmd(
        &mut flow,
        "prod:execute-migrate",
        &format!("mkdir {}", lab.path("migrated")),
    );
    ready_for_prod(&lab, &flow);
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:execute-migrate"),
        Outcome::Passed
    );
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST).attest(
            "prod:authorize-cutover",
            &human(&["cutover"]),
            "go again"
        ),
        Outcome::Passed
    );
    // A rerun that executed would fail, because the directory exists.
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:execute-migrate"),
        Outcome::SkippedByReceipt
    );
}

#[test]
fn cutover_attestation_requires_the_whole_production_preflight() {
    let lab = Lab::new("cutover-ancestors");
    let flow = flow_of_trues();
    run_env(&lab, &flow, Env::Ci, DIGEST);
    run_env(&lab, &flow, Env::Stage, DIGEST);
    assert_eq!(
        lab.engine(&flow, Env::Stage, DIGEST)
            .attest("stage:report", &human(&[]), "ok"),
        Outcome::Passed
    );
    assert!(matches!(
        lab.engine(&flow, Env::Prod, DIGEST).attest(
            "prod:authorize-cutover",
            &human(&["cutover"]),
            "go"
        ),
        Outcome::Refused(_)
    ));
    assert!(matches!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:execute-migrate"),
        Outcome::Refused(_)
    ));
}

#[test]
fn added_cutover_gate_requires_cutover_scope() {
    let lab = Lab::new("added-cutover-gate");
    let mut flow = flow_of_trues();
    let mut gate = flow
        .steps
        .iter()
        .find(|s| s.id == "prod:authorize-cutover")
        .unwrap()
        .clone();
    gate.id = "prod:extra-gate".into();
    gate.run = vec!["melt runbook gate prod:extra-gate".into()];
    gate.needs = vec!["prod:authorize-cutover".into()];
    flow.steps.push(gate);
    ready_for_prod(&lab, &flow);
    assert!(matches!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .attest("prod:extra-gate", &human(&[]), "go"),
        Outcome::Refused(_)
    ));
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .attest("prod:extra-gate", &human(&["cutover"]), "go"),
        Outcome::Passed
    );
}

#[test]
fn a_failed_rollout_rolls_production_back_at_once() {
    let lab = Lab::new("rollback");
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "prod:execute-rollout", "false");
    set_cmd(
        &mut flow,
        "prod:rollback-eager",
        &format!("touch {}", lab.path("rolled-back")),
    );
    ready_for_prod(&lab, &flow);
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:execute-migrate"),
        Outcome::Passed
    );
    let o = lab
        .engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:execute-rollout");
    assert!(
        matches!(&o, Outcome::RolledBack(m) if m.contains("prod:execute-rollout failed")),
        "{o:?}"
    );
    assert_eq!(o.exit_code(), 1, "the step still fails so the flow stops");
    assert!(
        Path::new(&lab.path("rolled-back")).exists(),
        "the rollback command ran"
    );
    let names: Vec<String> = lab
        .events()
        .iter()
        .map(|e| e["event"].as_str().unwrap().to_string())
        .collect();
    assert!(
        names.contains(&"rollback:start".to_string())
            && names.contains(&"rollback:end".to_string())
    );
}

#[test]
fn completed_migration_is_not_repeated_and_rollback_revokes_its_record() {
    let lab = Lab::new("migration-resume");
    let mut flow = flow_of_trues();
    set_cmd(
        &mut flow,
        "prod:execute-migrate",
        &format!("mkdir {}", lab.path("migrated")),
    );
    set_cmd(&mut flow, "prod:execute-rollout", "false");
    ready_for_prod(&lab, &flow);
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:execute-migrate"),
        Outcome::Passed
    );
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:execute-migrate"),
        Outcome::SkippedByReceipt
    );
    assert!(matches!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:execute-rollout"),
        Outcome::RolledBack(_)
    ));
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:rollback-eager"),
        Outcome::SkippedByReceipt
    );
    assert!(matches!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:execute-migrate"),
        Outcome::Refused(_)
    ));
}

#[test]
fn a_failed_postflight_also_rolls_back() {
    let lab = Lab::new("postflight");
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "prod:verify-postflight", "false");
    set_cmd(
        &mut flow,
        "prod:rollback-eager",
        &format!("touch {}", lab.path("rolled-back")),
    );
    ready_for_prod(&lab, &flow);
    lab.engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:execute-migrate");
    lab.engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:execute-rollout");
    assert!(matches!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:verify-postflight"),
        Outcome::RolledBack(_)
    ));
    assert!(Path::new(&lab.path("rolled-back")).exists());
    assert_eq!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:rollback-eager"),
        Outcome::SkippedByReceipt,
        "the on-failure step must not run rollback twice"
    );
}

#[test]
fn a_failed_rollback_is_blocked_and_needs_a_person() {
    let lab = Lab::new("blocked");
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "prod:execute-rollout", "false");
    set_cmd(&mut flow, "prod:rollback-eager", "false");
    ready_for_prod(&lab, &flow);
    lab.engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:execute-migrate");
    let o = lab
        .engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:execute-rollout");
    assert!(
        matches!(&o, Outcome::Blocked(m) if m.contains("rollback failed too")),
        "{o:?}"
    );
    assert_eq!(o.exit_code(), 2);
}

#[test]
fn a_failed_migration_does_not_trigger_a_rollback_because_migrations_are_forward_only() {
    let lab = Lab::new("forward");
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "prod:execute-migrate", "false");
    set_cmd(
        &mut flow,
        "prod:rollback-eager",
        &format!("touch {}", lab.path("rolled-back")),
    );
    ready_for_prod(&lab, &flow);
    let o = lab
        .engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:execute-migrate");
    assert!(matches!(o, Outcome::Failed(_)), "{o:?}");
    assert!(
        !Path::new(&lab.path("rolled-back")).exists(),
        "nothing was rolled out, so there is nothing to roll back"
    );
}

#[test]
fn steps_before_the_migration_never_trigger_a_rollback() {
    let lab = Lab::new("early-fail");
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "prod:preflight-live", "false");
    set_cmd(
        &mut flow,
        "prod:rollback-eager",
        &format!("touch {}", lab.path("rolled-back")),
    );
    run_env(&lab, &flow, Env::Ci, DIGEST);
    run_env(&lab, &flow, Env::Stage, DIGEST);
    lab.engine(&flow, Env::Stage, DIGEST)
        .attest("stage:report", &human(&[]), "ok");
    lab.engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:baseline");
    lab.engine(&flow, Env::Prod, DIGEST)
        .run_step("prod:backup-snapshot");
    assert!(matches!(
        lab.engine(&flow, Env::Prod, DIGEST)
            .run_step("prod:preflight-live"),
        Outcome::Failed(_)
    ));
    assert!(!Path::new(&lab.path("rolled-back")).exists());
}

struct DeadSink;
impl EventSink for DeadSink {
    fn emit(&mut self, _e: &serde_json::Value) -> Result<(), String> {
        Err("log volume is full".into())
    }
}

#[test]
fn if_the_event_log_cannot_be_written_the_step_does_not_run() {
    let lab = Lab::new("sink");
    let mut flow = flow_of_trues();
    set_cmd(
        &mut flow,
        "ci:code-readiness",
        &format!("touch {}", lab.path("ran")),
    );
    let mut e = lab.engine(&flow, Env::Ci, DIGEST);
    e.sink = Box::new(DeadSink);
    assert!(
        matches!(e.run_step("ci:code-readiness"), Outcome::Refused(m) if m.contains("event log"))
    );
    assert!(
        !Path::new(&lab.path("ran")).exists(),
        "audit first: no log, no action"
    );
    run_env(&lab, &flow, Env::Ci, DIGEST);
    run_env(&lab, &flow, Env::Stage, DIGEST);
    let mut e = lab.engine(&flow, Env::Stage, DIGEST);
    e.sink = Box::new(DeadSink);
    assert!(matches!(e.run_gate("stage:report"), Outcome::Refused(m) if m.contains("event log")));
}

#[test]
fn events_are_written_in_order_with_the_run_context() {
    let lab = Lab::new("events");
    let flow = flow_of_trues();
    lab.engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:code-readiness");
    let ev = lab.events();
    let names: Vec<&str> = ev.iter().map(|e| e["event"].as_str().unwrap()).collect();
    assert_eq!(names, ["step:start", "step:end"]);
    assert_eq!(
        (
            ev[0]["runbook"].as_str(),
            ev[0]["digest"].as_str(),
            ev[0]["step"].as_str(),
            ev[0]["env"].as_str(),
            ev[0]["node"].as_str()
        ),
        (
            Some("app-upgrade"),
            Some(DIGEST),
            Some("ci:code-readiness"),
            Some("ci"),
            Some("ci-node")
        )
    );
    assert_eq!(ev[1]["detail"].as_str(), Some("passed"));
    assert!(ev[1]["duration_ms"].as_u64().is_some());
    assert_eq!(ev[0]["ts"].as_u64(), Some(T0));
}

#[test]
fn records_that_are_edited_or_moved_do_not_open_and_block_promotion() {
    let lab = Lab::new("tamper");
    let flow = flow_of_trues();
    run_env(&lab, &flow, Env::Ci, DIGEST);
    let records = lab.dir.join("records");
    let target = records.join(record_file("completion", &flow.name, DIGEST, "ci:rehearse"));
    let original = fs::read_to_string(&target).unwrap();
    // Flip one character of the sealed body.
    let mut edited = original.clone().into_bytes();
    let i = edited.len() / 2;
    edited[i] = if edited[i] == b'A' { b'B' } else { b'A' };
    fs::write(&target, &edited).unwrap();
    let o = lab
        .engine(&flow, Env::Stage, DIGEST)
        .run_step("stage:baseline");
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("tampered")),
        "{o:?}"
    );
    // Restore it and move another step's record over it: also refused.
    fs::write(&target, &original).unwrap();
    assert_eq!(
        lab.engine(&flow, Env::Stage, DIGEST)
            .run_step("stage:baseline"),
        Outcome::Passed
    );
    let other = records.join(record_file(
        "completion",
        &flow.name,
        DIGEST,
        "ci:code-readiness",
    ));
    fs::copy(&other, &target).unwrap();
    assert!(
        matches!(lab.engine(&flow, Env::Stage, DIGEST).run_step("stage:backup-restore-proof"), Outcome::Refused(m) if m.contains("tampered")),
        "a record filed under the wrong step name does not open"
    );
}

#[test]
fn a_record_sealed_with_another_key_is_refused() {
    let lab = Lab::new("otherkey");
    let flow = flow_of_trues();
    run_env(&lab, &flow, Env::Ci, DIGEST);
    let mut e = lab.engine(&flow, Env::Stage, DIGEST);
    e.store = Box::new(
        FileStore::new(
            &lab.dir.join("records"),
            Arc::new(Kms::new(vec![(1, [5u8; 32])]).unwrap()),
        )
        .unwrap(),
    );
    assert!(
        matches!(e.run_step("stage:baseline"), Outcome::Refused(m) if m.contains("tampered")),
        "an attacker who writes records with their own key gets nowhere"
    );
}

#[test]
fn commands_are_never_run_through_a_shell() {
    let lab = Lab::new("noshell");
    let mut flow = flow_of_trues();
    let marker = lab.path("pwned");
    set_cmd(
        &mut flow,
        "ci:code-readiness",
        &format!("echo hello ; touch {marker} && touch {marker}"),
    );
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:code-readiness"),
        Outcome::Passed,
        "echo succeeds with the hostile-looking words as plain arguments"
    );
    assert!(
        !Path::new(&marker).exists(),
        "the semicolon and && were arguments to echo, not operators"
    );
    // A shell as the program is refused by the spawner.
    set_cmd(&mut flow, "ci:code-readiness", "sh -c true");
    assert!(matches!(
        lab.engine(&flow, Env::Ci, "sha256:ffffffff")
            .run_step("ci:code-readiness"),
        Outcome::Failed(_)
    ));
    // An unterminated quote is refused, not guessed.
    set_cmd(&mut flow, "ci:code-readiness", "echo \"open");
    assert!(
        matches!(lab.engine(&flow, Env::Ci, "sha256:ffffffff").run_step("ci:code-readiness"), Outcome::Refused(m) if m.contains("quote"))
    );
}

#[test]
fn an_invalid_runbook_is_refused_before_anything_runs() {
    let lab = Lab::new("invalid");
    let mut flow = flow_of_trues();
    flow.steps.retain(|s| s.id != "prod:report");
    set_cmd(
        &mut flow,
        "ci:code-readiness",
        &format!("touch {}", lab.path("ran")),
    );
    let o = lab
        .engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:code-readiness");
    assert!(
        matches!(&o, Outcome::Refused(m) if m.contains("invalid")),
        "{o:?}"
    );
    assert!(!Path::new(&lab.path("ran")).exists());
}

#[test]
fn the_child_gets_the_digest_and_step_variables_but_not_melt_settings_or_the_parents_secrets() {
    // The test runs in a child test process with the secret in its real environment, where the engine reads it.
    if !melt_runtime::testchild::in_child(|c| {
        c.env("PARENT_SECRET_FOR_TEST", "leak-me");
    }) {
        return;
    }
    let lab = Lab::new("env");
    let mut flow = flow_of_trues();
    let out = lab.path("digest.txt");
    // `cp` copies a file named by an env-derived path is awkward, so check with printenv exit codes instead.
    set_cmd(&mut flow, "ci:code-readiness", "printenv TARGET_DIGEST");
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:code-readiness"),
        Outcome::Passed,
        "TARGET_DIGEST is set"
    );
    set_cmd(
        &mut flow,
        "ci:code-readiness",
        "printenv PARENT_SECRET_FOR_TEST",
    );
    assert!(
        matches!(
            lab.engine(&flow, Env::Ci, "sha256:11111111")
                .run_step("ci:code-readiness"),
            Outcome::Failed(_)
        ),
        "the parent's variable did not reach the child"
    );
    set_cmd(&mut flow, "ci:code-readiness", "printenv MELT_CMD");
    assert!(
        matches!(
            lab.engine(&flow, Env::Ci, "sha256:22222222")
                .run_step("ci:code-readiness"),
            Outcome::Failed(_)
        ),
        "melt's own settings are not passed on"
    );
    let _ = out;
}

#[test]
fn a_bad_digest_or_runbook_name_cannot_escape_the_record_directory() {
    let lab = Lab::new("names");
    let flow = flow_of_trues();
    for bad in ["../evil", "a/b", "", "x y", "..", "a\0b"] {
        let o = lab
            .engine(&flow, Env::Ci, bad)
            .run_step("ci:code-readiness");
        assert!(
            matches!(o, Outcome::Refused(_) | Outcome::Failed(_)),
            "{bad:?}: {o:?}"
        );
    }
    assert!(!lab.dir.join("evil").exists() && !lab.dir.parent().unwrap().join("evil").exists());
}

#[test]
fn a_record_sealed_with_the_right_key_and_name_but_a_different_body_is_refused() {
    let lab = Lab::new("forged");
    let flow = flow_of_trues();
    run_env(&lab, &flow, Env::Ci, DIGEST);
    let name = record_file("completion", &flow.name, DIGEST, "ci:rehearse");
    let context = format!("completion|{}|{DIGEST}|ci:rehearse", flow.name);
    let forge = |body: serde_json::Value| {
        let sealed = lab
            .kms
            .encrypt(
                "melt-runbook-records",
                &context,
                body.to_string().as_bytes(),
            )
            .unwrap();
        fs::write(lab.dir.join("records").join(&name), sealed).unwrap();
        lab.engine(&flow, Env::Stage, DIGEST)
            .run_step("stage:baseline")
    };
    let rec = lab
        .engine(&flow, Env::Ci, DIGEST)
        .store
        .get(RecordKind::Completion, &flow.name, DIGEST, "ci:rehearse")
        .unwrap()
        .unwrap();
    let body = serde_json::json!({
        "kind": "completion", "runbook": rec.runbook, "digest": rec.digest, "step": rec.step, "flow_hash": rec.flow_hash,
        "depends_hash": rec.depends_hash, "created_at": rec.created_at, "expires_at": rec.expires_at,
        "node": rec.node, "who": rec.who, "detail": rec.detail,
    });
    // Positive control: a body that agrees with its name opens, so the refusals below come from the mismatch.
    assert_eq!(forge(body.clone()), Outcome::Passed);
    for (r, d, st) in [
        ("other", DIGEST, "ci:rehearse"),
        (flow.name.as_str(), "sha256:bbbbbbbb", "ci:rehearse"),
        (flow.name.as_str(), DIGEST, "ci:code-readiness"),
    ] {
        let mut changed = body.clone();
        changed["runbook"] = r.into();
        changed["digest"] = d.into();
        changed["step"] = st.into();
        let o = forge(changed);
        assert!(
            matches!(&o, Outcome::Refused(m) if m.contains("tampered")),
            "{r} {d} {st}: {o:?}"
        );
    }
}

#[test]
fn distinct_record_identifiers_have_distinct_files() {
    let lab = Lab::new("record-collision");
    let store = FileStore::new(&lab.dir.join("records"), lab.kms.clone()).unwrap();
    let record = |digest: &str, step: &str| Record {
        kind: RecordKind::Completion,
        runbook: "flow".into(),
        digest: digest.into(),
        step: step.into(),
        flow_hash: "flow-hash".into(),
        depends_hash: None,
        created_at: T0,
        expires_at: None,
        node: "node".into(),
        who: None,
        detail: None,
        approval: None,
    };
    let first = record("sha256:x", "a__b:c");
    let second = record("sha256_x", "a:b__c");
    store.put(&first).unwrap();
    store.put(&second).unwrap();
    assert_eq!(
        store
            .get(first.kind, &first.runbook, &first.digest, &first.step)
            .unwrap(),
        Some(first)
    );
    assert_eq!(
        store
            .get(second.kind, &second.runbook, &second.digest, &second.step)
            .unwrap(),
        Some(second)
    );
}

#[test]
fn changing_runbook_content_invalidates_prior_completions() {
    let lab = Lab::new("flow-content");
    let mut flow = flow_of_trues();
    run_env(&lab, &flow, Env::Ci, DIGEST);
    set_cmd(&mut flow, "ci:code-readiness", "false");
    let outcome = lab
        .engine(&flow, Env::Stage, DIGEST)
        .run_step("stage:baseline");
    assert!(matches!(outcome, Outcome::Refused(message) if message.contains("no valid record")));
    assert!(matches!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:code-readiness"),
        Outcome::Failed(_)
    ));
}

#[test]
fn a_declared_secret_reaches_the_command_by_name_and_a_missing_one_stops_the_step() {
    let lab = Lab::new("secrets");
    let script = lab.dir.join("check-secret.sh");
    fs::write(
        &script,
        "#!/bin/sh\ntest \"$PROBE_TOKEN\" = \"probe-value\" && echo ok > \"$0.ran\"\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut flow = flow_of_trues();
    set_cmd(
        &mut flow,
        "ci:code-readiness",
        &script.display().to_string(),
    );
    flow.steps
        .iter_mut()
        .find(|s| s.id == "ci:code-readiness")
        .unwrap()
        .secrets = vec!["probe-token".into()];

    // The secret is not set: the step fails before the command starts, and the message names it.
    lab.set_var("PROBE_TOKEN", None);
    let out = lab
        .engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:code-readiness");
    assert!(
        matches!(&out, Outcome::Failed(m) if m.contains("probe-token") && m.contains("PROBE_TOKEN")),
        "{out:?}"
    );
    assert!(!lab.dir.join("check-secret.sh.ran").exists());

    // Set, it arrives as PROBE_TOKEN, and the command sees the value.
    lab.set_var("PROBE_TOKEN", Some("probe-value"));
    assert_eq!(
        lab.engine(&flow, Env::Ci, DIGEST)
            .run_step("ci:code-readiness"),
        Outcome::Passed
    );
    assert!(lab.dir.join("check-secret.sh.ran").exists());
    // The value never lands in the event log.
    let log = fs::read_to_string(lab.dir.join("events.jsonl")).unwrap();
    assert!(!log.contains("probe-value"), "{log}");
}

#[test]
fn every_event_names_the_operator_and_every_refusal_and_ending_is_logged_with_an_outcome() {
    let lab = Lab::new("operator-events");
    let flow = flow_of_trues();

    // A refusal: a step that does not exist, a wrong-node step, and a gate run as a step.
    let mut engine = lab.engine(&flow, Env::Ci, DIGEST);
    assert!(matches!(
        engine.run_step("ci:no-such-step"),
        Outcome::Refused(_)
    ));
    assert!(matches!(
        engine.run_step("stage:baseline"),
        Outcome::Refused(_)
    ));
    assert!(matches!(
        engine.run_gate("ci:code-readiness"),
        Outcome::Refused(_)
    ));
    assert!(matches!(
        engine.attest("ci:code-readiness", &human(&[]), "no"),
        Outcome::Refused(_)
    ));
    // A pass.
    assert_eq!(engine.run_step("ci:code-readiness"), Outcome::Passed);

    let events = lab.events();
    let refused: Vec<_> = events.iter().filter(|e| e["event"] == "refused").collect();
    assert_eq!(refused.len(), 4, "{events:#?}");
    let actions: Vec<_> = refused
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["step", "step", "gate", "attest"]);
    assert!(refused
        .iter()
        .all(|e| e["outcome"] == "refused" && e["detail"].is_string()));
    assert_eq!(
        refused[1]["env"], "stage",
        "a refusal of a real step names its environment"
    );
    let end = events
        .iter()
        .find(|e| e["event"] == "step:end" && e["step"] == "ci:code-readiness")
        .unwrap();
    assert_eq!(end["outcome"], "passed");
    for e in &events {
        assert_eq!(e["operator"], "test-operator", "{e}");
    }
}

#[test]
fn concurrent_writers_of_one_record_never_share_a_temporary_file_and_leave_none_behind() {
    let lab = Lab::new("store-race");
    let dir = lab.dir.join("records");
    let store = Arc::new(FileStore::new(&dir, lab.kms.clone()).unwrap());
    let record = |who: &str| Record {
        kind: RecordKind::Attestation,
        runbook: "app-upgrade".into(),
        digest: DIGEST.into(),
        step: "stage:report".into(),
        flow_hash: "h".into(),
        depends_hash: None,
        created_at: T0,
        expires_at: None,
        node: "n".into(),
        who: Some(who.into()),
        detail: Some("looked fine".into()),
        approval: None,
    };
    let handles: Vec<_> = (0..8)
        .map(|t| {
            let store = store.clone();
            let rec = record(&format!("writer-{t}"));
            std::thread::spawn(move || {
                for _ in 0..25 {
                    store.put(&rec).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    // One record file, no temporary leftovers, and whichever writer won, the record opens.
    let names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].ends_with(".rec"), "{names:?}");
    let got = store
        .get(
            RecordKind::Attestation,
            "app-upgrade",
            DIGEST,
            "stage:report",
        )
        .unwrap()
        .unwrap();
    assert!(got.who.unwrap().starts_with("writer-"));
}

/// Write an executable `/bin/sh` script into the lab and return its path.
fn script(lab: &Lab, name: &str, body: &str) -> String {
    let path = lab.dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.display().to_string()
}

/// The `FAILED` step:end event's detail.
fn failed_detail(lab: &Lab) -> String {
    lab.events()
        .iter()
        .rev()
        .find(|e| e["event"] == "step:end")
        .and_then(|e| e["detail"].as_str())
        .unwrap()
        .to_string()
}

#[test]
fn a_failed_step_keeps_the_last_forty_stderr_lines_in_order() {
    let lab = Lab::new("stderr-tail");
    let cmd = script(
        &lab,
        "noisy.sh",
        "i=1\nwhile [ $i -le 100 ]; do echo \"line $i\" >&2; i=$((i+1)); done\nexit 1\n",
    );
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "ci:code-readiness", &cmd);
    let out = lab
        .engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:code-readiness");
    let Outcome::Failed(message) = &out else {
        panic!("{out:?}")
    };
    let want: Vec<String> = (61..=100).map(|i| format!("line {i}")).collect();
    let detail = failed_detail(&lab);
    for (what, text) in [("printed message", message.as_str()), ("event", &detail)] {
        let got: Vec<&str> = text.lines().filter(|l| l.starts_with("line ")).collect();
        assert_eq!(
            got, want,
            "the {what} holds lines 61 to 100 in order: {text}"
        );
        assert!(text.contains("exit Some(1)"), "{what}: {text}");
    }
}

#[test]
fn a_declared_secret_echoed_to_stderr_is_redacted_in_the_failed_tail() {
    let lab = Lab::new("stderr-secret");
    let cmd = script(
        &lab,
        "leak.sh",
        "echo \"connecting with $PROBE_TOKEN\" >&2\necho \"refused\" >&2\nexit 1\n",
    );
    let mut flow = flow_of_trues();
    set_cmd(&mut flow, "ci:code-readiness", &cmd);
    flow.steps
        .iter_mut()
        .find(|s| s.id == "ci:code-readiness")
        .unwrap()
        .secrets = vec!["probe-token".into()];
    lab.set_var("PROBE_TOKEN", Some("probe-secret-value"));
    let out = lab
        .engine(&flow, Env::Ci, DIGEST)
        .run_step("ci:code-readiness");
    let Outcome::Failed(message) = &out else {
        panic!("{out:?}")
    };
    let log = fs::read_to_string(lab.dir.join("events.jsonl")).unwrap();
    for (what, text) in [("printed message", message.as_str()), ("event log", &log)] {
        assert!(!text.contains("probe-secret-value"), "{what}: {text}");
        assert!(
            text.contains("connecting with [redacted]") && text.contains("refused"),
            "{what}: {text}"
        );
    }
}

/// Parallel steps share one `events.jsonl`, each with its own sink. A line must never be cut by another writer's.
#[test]
fn file_sinks_on_one_path_write_whole_lines() {
    const THREADS: usize = 8;
    const EVENTS: usize = 50;
    let lab = Lab::new("whole-lines");
    let path = lab.dir.join("events.jsonl");
    let start = std::sync::Barrier::new(THREADS);
    std::thread::scope(|s| {
        for thread in 0..THREADS {
            let (path, start) = (path.clone(), &start);
            s.spawn(move || {
                let mut sink = FileSink(path);
                let pad = "x".repeat(8 * 1024);
                start.wait();
                for n in 0..EVENTS {
                    sink.emit(&serde_json::json!({"thread": thread, "n": n, "pad": pad}))
                        .unwrap();
                }
            });
        }
    });
    let log = fs::read_to_string(&path).unwrap();
    assert_eq!(log.lines().count(), THREADS * EVENTS);
    let seen: std::collections::BTreeSet<(u64, u64)> = log
        .lines()
        .map(|line| {
            let event: serde_json::Value = serde_json::from_str(line).expect("a whole JSON line");
            (
                event["thread"].as_u64().unwrap(),
                event["n"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(seen.len(), THREADS * EVENTS, "each event appears once");
}

#[test]
fn file_sink_reports_a_path_it_cannot_open() {
    let lab = Lab::new("unopenable-log");
    let mut sink = FileSink(lab.dir.join("no-such-dir/events.jsonl"));
    assert!(sink
        .emit(&serde_json::json!({"event": "step:start"}))
        .is_err());
}
