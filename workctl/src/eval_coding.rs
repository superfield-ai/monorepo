//! The coding profile's real arm executor (`ctx-continuation-qualification`).
//!
//! `forge_eval` runs nothing, so the arm that drives a harness lives here,
//! behind the same `ArmExecutor` trait the shared runner already calls. One
//! run of one task on one arm:
//!
//! 1. Clone the task's snapshot into a fresh scratch workspace.
//! 2. Run the harness's `start` phase. It does part of the change.
//! 3. Interrupt: the contextctl arm captures the interruption, checkpoints
//!    and retains the workspace for portable recovery through contextctl's
//!    coding contract. Then the workspace is destroyed, for every arm.
//! 4. Recover, timed. Native and handoff get a fresh clone of the snapshot
//!    (the handoff note lives outside the workspace and survives). contextctl
//!    restores the retained workspace and hands the harness its continuation.
//!    Continuity is whether the recovered workspace holds the interrupted
//!    work, measured here before the harness runs again.
//! 5. Run the harness's `resume` phase. Exit 0 means it says the change is
//!    complete.
//! 6. Run the independent check in the workspace. Exit 0 passes.
//!
//! The harness is the same command on every arm; only `QUAL_ROLE` and what
//! survives the interruption differ. Measurements a process did not report
//! stay unknown. The harness must report which harness and model actually
//! ran: an unreported one is recorded as `unreported`, which the gate reads
//! as a confounder.
//!
//! Environment given to the harness: `QUAL_PHASE` (`start`/`resume`),
//! `QUAL_ROLE`, `QUAL_TASK`, `QUAL_RUN`, `QUAL_WORKSPACE`, `QUAL_REPORT` (a
//! JSON file it may write), and per role `QUAL_HANDOFF` (handoff: the note,
//! outside the workspace), `QUAL_CONTEXT_CONFIG` (contextctl: the
//! `contextctl-coding` configuration) and `QUAL_CONTINUATION` (contextctl,
//! resume phase: the composed continuation). The check gets `QUAL_TASK`,
//! `QUAL_WORKSPACE` and `QUAL_CHECK_REPORT`.

use contextctl::coding::scope::{resolve_scope, restore_workspace, DirtyState};
use contextctl::coding::session::{
    checkpoint, open_store, open_stream, record_event, resume_session, retain_workspace,
};
use contextctl::coding::CodingConfig;
use forge_eval::coding::CodingPreregistration;
use forge_eval::{
    Arm, ArmExecutor, ChangeOutcome, CheckRecord, CodingObservation, CodingRole, ExecError,
    Outcome, RunObservation, Task,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

/// `workctl eval run --coding-config <file>`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodingArmConfig {
    /// The coding preregistration file. Its manifest is the one run.
    pub preregistration: PathBuf,
    /// A clone source holding every task snapshot.
    pub origin: String,
    /// Where each run's workspace, store and handoff note are made.
    pub scratch: PathBuf,
    /// The harness argv, the same on every arm.
    pub harness: Vec<String>,
    /// The independent check argv.
    pub check: Vec<String>,
    /// Who the check is; must not be the generator for a result to count.
    pub checker: String,
    /// Who produces the change.
    pub generator: String,
}

impl CodingArmConfig {
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let cfg: CodingArmConfig = serde_json::from_str(&text)
            .map_err(|e| format!("coding config {} does not parse: {e}", path.display()))?;
        if cfg.harness.is_empty() || cfg.check.is_empty() {
            return Err("the coding config needs a harness and a check command".into());
        }
        Ok(cfg)
    }
}

pub(crate) struct CodingArmExecutor {
    config: CodingArmConfig,
    digest: String,
}

/// What the harness may report about a run.
#[derive(Debug, Default, Deserialize)]
struct HarnessReport {
    harness: Option<String>,
    model: Option<String>,
    repeated_errors: Option<u64>,
    retrieval_hit: Option<bool>,
    tokens: Option<u64>,
    cost_micro_usd: Option<u64>,
    human_minutes: Option<u64>,
}

/// What the independent check may report.
#[derive(Debug, Default, Deserialize)]
struct CheckReport {
    cross_package_regressions: Option<u64>,
    cross_branch_regressions: Option<u64>,
    authority_violation: Option<bool>,
}

fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git {args:?}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn role_name(role: CodingRole) -> &'static str {
    match role {
        CodingRole::Native => "native",
        CodingRole::Handoff => "handoff",
        CodingRole::Contextctl => "contextctl",
    }
}

impl CodingArmExecutor {
    pub(crate) fn new(config: CodingArmConfig, prereg: &CodingPreregistration) -> Self {
        CodingArmExecutor {
            config,
            digest: prereg.digest(),
        }
    }

    fn clone_snapshot(&self, dest: &Path, task: &Task) -> Result<(), String> {
        let parent = dest.parent().ok_or("a workspace needs a parent")?;
        git(
            parent,
            &[
                "clone",
                "--quiet",
                &self.config.origin,
                &dest.to_string_lossy(),
            ],
        )?;
        git(
            dest,
            &[
                "checkout",
                "--quiet",
                "-B",
                &format!("task/{}", task.id),
                &task.snapshot,
            ],
        )
    }

    /// Run one argv with the run's environment; `Err` only when it could not
    /// be started at all.
    fn spawn(&self, argv: &[String], dir: &Path, env: &[(&str, String)]) -> Result<bool, String> {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]).current_dir(dir).stdin(Stdio::null());
        for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("QUAL_")) {
            cmd.env_remove(k);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("cannot start {:?}: {e}", argv[0]))?;
        Ok(out.status.success())
    }
}

impl ArmExecutor for CodingArmExecutor {
    fn execute(&self, arm: &Arm, task: &Task, run: u32) -> Result<RunObservation, ExecError> {
        let role = arm
            .coding_role
            .ok_or_else(|| ExecError::Unavailable(format!("arm {:?} has no coding_role", arm.id)))?;
        let failed = ExecError::RunFailed;
        let dir = self
            .config
            .scratch
            .join(&arm.id)
            .join(&task.id)
            .join(format!("run-{run}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| failed(e.to_string()))?;
        let dir = dir.canonicalize().map_err(|e| failed(e.to_string()))?;
        let work = dir.join("work");
        let report = dir.join("report.json");
        let check_report = dir.join("check.json");
        let handoff = dir.join("handoff.md");
        let continuation = dir.join("continuation.json");
        let context_config = dir.join("coding.json");
        self.clone_snapshot(&work, task).map_err(failed)?;

        let cfg = CodingConfig::new(&work.to_string_lossy(), &dir.join("store").to_string_lossy());
        if role == CodingRole::Contextctl {
            cfg.save(&context_config).map_err(failed)?;
            let store = open_store(&cfg).map_err(failed)?;
            let mut stream = open_stream(&store, &cfg).map_err(failed)?;
            record_event(&mut stream, &cfg, &format!("task: {} run {run}", task.id))
                .map_err(failed)?;
        }
        let env = |phase: &str| {
            let mut v = vec![
                ("QUAL_PHASE", phase.to_string()),
                ("QUAL_ROLE", role_name(role).to_string()),
                ("QUAL_TASK", task.id.clone()),
                ("QUAL_RUN", run.to_string()),
                ("QUAL_WORKSPACE", work.to_string_lossy().to_string()),
                ("QUAL_REPORT", report.to_string_lossy().to_string()),
            ];
            match role {
                CodingRole::Native => {}
                CodingRole::Handoff => {
                    v.push(("QUAL_HANDOFF", handoff.to_string_lossy().to_string()))
                }
                CodingRole::Contextctl => {
                    v.push((
                        "QUAL_CONTEXT_CONFIG",
                        context_config.to_string_lossy().to_string(),
                    ));
                    if phase == "resume" {
                        v.push((
                            "QUAL_CONTINUATION",
                            continuation.to_string_lossy().to_string(),
                        ));
                    }
                }
            }
            v
        };

        // Start, then the interruption.
        self.spawn(&self.config.harness, &work, &env("start"))
            .map_err(failed)?;
        let before = resolve_scope(&work).map_err(failed)?;
        let retained = if role == CodingRole::Contextctl {
            let store = open_store(&cfg).map_err(failed)?;
            let mut stream = open_stream(&store, &cfg).map_err(failed)?;
            // Checkpoint, retain, then the interruption lands in the tail:
            // the pinned checkpoint-plus-tail continuation.
            checkpoint(&store, &stream, &cfg).map_err(failed)?;
            let reqs = retain_workspace(&store, &cfg, &before, 256 << 20).map_err(failed)?;
            record_event(&mut stream, &cfg, "interrupted: workspace destroyed").map_err(failed)?;
            Some(reqs)
        } else {
            None
        };
        std::fs::remove_dir_all(&work).map_err(|e| failed(e.to_string()))?;

        // Recovery, timed.
        let started = Instant::now();
        match &retained {
            None => self.clone_snapshot(&work, task).map_err(failed)?,
            Some(reqs) => {
                let store = open_store(&cfg).map_err(failed)?;
                let ws = reqs.workspace.clone().ok_or_else(|| failed("no workspace".into()))?;
                let dirty = match &ws.dirty_digest {
                    Some(d) => {
                        let digest = contextctl::schema::Digest::new(d.clone())
                            .map_err(|e| failed(e.to_string()))?;
                        let bytes = store
                            .read_artifact(&digest)
                            .map_err(|e| failed(e.to_string()))?
                            .ok_or_else(|| failed("the dirty work was not retained".into()))?;
                        Some(
                            serde_json::from_slice::<DirtyState>(&bytes)
                                .map_err(|e| failed(e.to_string()))?,
                        )
                    }
                    None => None,
                };
                restore_workspace(
                    &work,
                    &self.config.origin,
                    &ws.commit,
                    dirty.as_ref(),
                    ws.dirty_digest.as_deref(),
                )
                .map_err(failed)?;
                git(&work, &["checkout", "--quiet", "-B", &format!("task/{}", task.id)])
                    .map_err(failed)?;
                let stream = open_stream(&store, &cfg).map_err(failed)?;
                let boundary = stream.coverage().accepted;
                let c = resume_session(&store, &stream, &cfg, boundary, reqs);
                let body = serde_json::json!({
                    "available": c.is_available(),
                    "unavailable": c.unavailable.iter().map(|u| format!("{u:?}")).collect::<Vec<_>>(),
                    "tail": c.tail.iter().map(|t| String::from_utf8_lossy(&t.payload).to_string()).collect::<Vec<_>>(),
                });
                std::fs::write(&continuation, body.to_string())
                    .map_err(|e| failed(e.to_string()))?;
            }
        }
        let recovery_secs = started.elapsed().as_secs();
        let after = resolve_scope(&work).map_err(failed)?;
        let continuity_ok =
            after.commit == before.commit && after.dirty_digest == before.dirty_digest;

        // Resume, then the independent check.
        let completed = self
            .spawn(&self.config.harness, &work, &env("resume"))
            .map_err(failed)?;
        let passed = self
            .spawn(
                &self.config.check,
                &work,
                &[
                    ("QUAL_TASK", task.id.clone()),
                    ("QUAL_WORKSPACE", work.to_string_lossy().to_string()),
                    ("QUAL_CHECK_REPORT", check_report.to_string_lossy().to_string()),
                ],
            )
            .map_err(failed)?;

        let h: HarnessReport = read_json(&report);
        let c: CheckReport = read_json(&check_report);
        let mut o = RunObservation::unmeasured(if completed && passed {
            Outcome::Merged
        } else {
            Outcome::Failed
        });
        o.tokens = h.tokens;
        o.cost_micro_usd = h.cost_micro_usd;
        o.correct = completed.then_some(passed);
        o.coding = Some(CodingObservation {
            preregistration: self.digest.clone(),
            evaluated_at: now(),
            harness: h.harness.unwrap_or_else(|| "unreported".into()),
            model: h.model.unwrap_or_else(|| "unreported".into()),
            generator: self.config.generator.clone(),
            change: Some(if completed {
                ChangeOutcome::Completed
            } else {
                ChangeOutcome::Incomplete
            }),
            check: Some(CheckRecord {
                checker: self.config.checker.clone(),
                passed,
            }),
            repeated_errors: h.repeated_errors,
            cross_package_regressions: c.cross_package_regressions,
            cross_branch_regressions: c.cross_branch_regressions,
            authority_violation: c.authority_violation,
            continuity_ok: Some(continuity_ok),
            retrieval_hit: h.retrieval_hit,
            recovery_secs: Some(recovery_secs),
            human_minutes: h.human_minutes,
        });
        Ok(o)
    }
}
