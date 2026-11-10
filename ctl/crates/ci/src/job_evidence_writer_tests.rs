//! End to end for the writer: a real scheduler run through
//! `run_job_workflow_with` with a fake step port, the writer, then the
//! merge gate's verdict on what was written.

use super::*;
use crate::exec::CiExecResult;
use crate::exec::RunCost;
use crate::fan_out_host::{run_job_workflow_with, StepContext, StepRunPort};
use forge_core::executor_trust::{
    merge_blockers_at, set_bindings, trust_executor, JOB_EVIDENCE_REFUSED,
};
use forge_core::plan::results::{read_step_result, WORKFLOW_NAME};
use forge_flow::{PortCall, PortReply};
use forge_flowd_protocol::TrustedExecutor;
use std::path::PathBuf;

const WF: &str = r#"
format_version: 1
mode: scheduled
name: ci
jobs:
  a:
    outputs: [out.txt]
    steps:
      - {id: a1, run: echo a}
  b:
    needs: [a]
    inputs:
      - {name: out.txt, from: a}
    steps:
      - {id: b1, run: echo b}
"#;

struct Fake {
    fail: Option<&'static str>,
}

impl StepRunPort for Fake {
    fn run(&mut self, ctx: &StepContext<'_>, _call: &PortCall<'_>) -> (PortReply, RunCost) {
        if ctx.job == "a" {
            std::fs::write(ctx.dir.join("out.txt"), "x").unwrap();
        }
        let reply = if self.fail != Some(ctx.job) {
            PortReply::Finished {
                reply: String::new(),
                spend: Default::default(),
                node: None,
            }
        } else {
            PortReply::Failed {
                reason: "boom".into(),
            }
        };
        (reply, RunCost::default())
    }
}

struct Env {
    root: PathBuf,
    store: PathBuf,
    sha: String,
}

impl Env {
    fn new(name: &str) -> Env {
        let root = std::env::temp_dir().join(format!(
            "forge-ci-jew-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let path = repo.to_str().unwrap();
        for args in [
            vec!["init", "-q", "."],
            vec!["config", "user.email", "t@example.invalid"],
            vec!["config", "user.name", "t"],
        ] {
            assert!(forge_git::run_in("git", &args, Some(path)).exit_ok);
        }
        std::fs::write(repo.join("m.txt"), "x\n").unwrap();
        for args in [vec!["add", "-A"], vec!["commit", "-qm", "init"]] {
            assert!(forge_git::run_in("git", &args, Some(path)).exit_ok);
        }
        let sha = forge_git::run_in("git", &["rev-parse", "HEAD"], Some(path))
            .stdout
            .trim()
            .to_string();
        let store = root.join("proj.plan");
        forge_core::plan::bootstrap(&store).unwrap();
        Env { root, store, sha }
    }

    fn trust(&self, key: &ReceiptKey) {
        trust_executor(
            &self.store,
            "proj",
            TrustedExecutor {
                key_id: key.key_id().to_string(),
                public_key: key.public_key_hex(),
                allowed_profiles: Vec::new(),
            },
            &forge_core::node::Signer::default(),
        )
        .unwrap();
    }

    fn result_key(&self) -> ResultKey {
        ResultKey {
            sha: self.sha.clone(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "cfg-hash".to_string(),
            image: "img:1".to_string(),
        }
    }

    /// Run the workflow and the writer. Returns the writer's answer and the
    /// conclusion the run reported.
    fn run(
        &self,
        key: Option<&ReceiptKey>,
        fail: Option<&'static str>,
    ) -> (Result<bool, String>, StepConclusion) {
        let cache = self.root.join("cache");
        let work = self.root.join("work");
        let slots = self.root.join("slots");
        let run_dir = self.root.join("job-runs").join("run-1");
        let repo = self.root.join("repo");
        let req = JobWorkflowRequest {
            repo: &repo,
            sha: &self.sha,
            workflow: "wf.yaml",
            text: WF,
            workflow_hash: "wfhash",
            image: None,
            flowd_socket: Path::new(""),
            project: "",
            cache_root: &cache,
            work_root: &work,
            slot_dir: &slots,
            slots: 2,
            run_dir: &run_dir,
            now: 100,
        };
        let conclusion = match run_job_workflow_with(&req, &mut Fake { fail }).unwrap() {
            CiExecResult::Ran(r) => r.conclusion,
            CiExecResult::Busy { .. } => panic!("busy"),
        };
        let wrote = write_job_evidence_result(
            &self.store,
            key,
            &self.result_key(),
            &req,
            conclusion.clone(),
            200,
        );
        (wrote, conclusion)
    }

    fn blockers(&self) -> Vec<&'static str> {
        merge_blockers_at(&self.store, &self.result_key(), &["ci".to_string()], 210)
    }

    fn written(&self) -> Option<StepResultFile> {
        read_step_result(&self.store, &self.result_key(), "ci")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_green_run_writes_evidence_at_the_gate_key_and_the_gate_accepts() {
    let env = Env::new("green");
    let key = ReceiptKey::generate("rk-jew", "node").unwrap();
    env.trust(&key);
    let (wrote, conclusion) = env.run(Some(&key), None);
    assert_eq!(wrote, Ok(true));
    assert!(conclusion.is_success());
    let file = env.written().expect("result at the gate's key");
    assert!(file.job_evidence.is_some());
    assert!(file.conclusion.is_success());
    assert_eq!(file.step, "ci");
    assert_eq!(env.blockers(), Vec::<&str>::new());
}

#[test]
fn a_failed_required_job_is_written_as_failure_and_refused_by_the_gate() {
    let env = Env::new("red");
    let key = ReceiptKey::generate("rk-jew", "node").unwrap();
    env.trust(&key);
    let (wrote, conclusion) = env.run(Some(&key), Some("a"));
    assert_eq!(wrote, Ok(true));
    assert!(!conclusion.is_success());
    let file = env.written().unwrap();
    assert_eq!(file.conclusion, conclusion);
    assert!(!file.conclusion.is_success());
    assert_eq!(env.blockers(), vec![JOB_EVIDENCE_REFUSED]);
}

#[test]
fn no_policy_no_key_or_a_pinned_manifest_writes_nothing() {
    let env = Env::new("none");
    let key = ReceiptKey::generate("rk-jew", "node").unwrap();
    // No policy at all.
    assert_eq!(env.run(Some(&key), None).0, Ok(false));
    assert!(env.written().is_none(), "no policy");
    env.trust(&key);
    // A policy and no key.
    assert_eq!(env.run(None, None).0, Ok(false));
    assert!(env.written().is_none(), "no key");
    // A policy that pins a manifest.
    let pinned = format!("sha256:{}", "2".repeat(64));
    set_bindings(
        &env.store,
        "",
        &pinned,
        0,
        &forge_core::node::Signer::default(),
    )
    .unwrap();
    assert_eq!(env.run(Some(&key), None).0, Ok(false));
    assert!(env.written().is_none(), "pinned manifest");
}

#[test]
fn an_unreadable_policy_writes_nothing_and_the_gate_fails_closed() {
    let env = Env::new("corrupt");
    let key = ReceiptKey::generate("rk-jew", "node").unwrap();
    env.trust(&key);
    let policy = env
        .store
        .join(forge_core::executor_trust::TRUST_DIR)
        .join("policy.yaml");
    std::fs::write(&policy, "{{ not yaml: [").unwrap();
    assert!(forge_core::executor_trust::read_policy(&env.store).is_err());
    assert_eq!(env.run(Some(&key), None).0, Ok(false));
    assert!(env.written().is_none());
    assert_eq!(env.blockers(), vec!["executor-policy-unreadable"]);
}
