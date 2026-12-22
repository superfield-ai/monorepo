//! The step and gate commands workctl calls (design: docs/design/runbooks.md, "The step commands").
//!
//! `run_step` implements the check, receipt, and run semantics and the run-time promotion check, and starts the eager rollback
//! when a production step after the migration fails. `run_gate` parks until a human attests. `attest` records that decision.
//! Every start is written to the event log first. If the log cannot be written the step does not run.
//!
//! Exit codes for the CLI: 0 passed or skipped by a valid receipt, 1 failed or rolled back, 2 blocked (the rollback also failed),
//! 3 refused, 75 parked at a gate.

use crate::catalog::{self, ControlStep, RunbookKind};
use crate::cmd::split_command;
use crate::depends::{artifacts_present, hash_depends};
use crate::model::{Env, Flow, Kind, Step};
use crate::store::{Record, RecordKind, RecordStore, StoreError};
use crate::validate::{closures, validate};
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-worker delete forces this use to change (see the melt-worker line in Cargo.toml).
use melt_worker::spawn::{self, Limits};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const EXIT_PARKED: i32 = 75;

/// How many of its last stderr lines a failed command's event and message keep. The cause of a failure is usually near
/// the end, and one line was often only a build tool's summary.
pub const STDERR_TAIL_LINES: usize = 40;

/// The most characters kept from one stderr line, so a failed step's event stays bounded.
pub const STDERR_LINE_CHARS: usize = 200;

/// What a declared secret's value becomes in a failed command's stderr tail. The same marker `melt_core::Redacted` prints.
pub const REDACTED: &str = "[redacted]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    /// A valid receipt made the run unnecessary.
    SkippedByReceipt,
    /// A gate is waiting for a person.
    Parked,
    Failed(String),
    /// A production step failed after the migration and the eager rollback succeeded.
    RolledBack(String),
    /// A production step failed and the rollback failed too. Needs a person now.
    Blocked(String),
    /// The step did not start: wrong node, missing earlier environment, tampered record, or the log was down.
    Refused(String),
}

impl Outcome {
    pub fn exit_code(&self) -> i32 {
        match self {
            Outcome::Passed | Outcome::SkippedByReceipt => 0,
            Outcome::Failed(_) | Outcome::RolledBack(_) => 1,
            Outcome::Blocked(_) => 2,
            Outcome::Refused(_) => 3,
            Outcome::Parked => EXIT_PARKED,
        }
    }
}

/// Where run events go. [`FileSink`] writes one whole JSON line per event to a file, for offline use. With a database,
/// `crate::pg` has [`crate::pg::PgEventSink`] for the `runbook_events` table and [`crate::pg::EpisodesSink`] for
/// anomaly's `episodes`, and [`Tee`] writes to both.
pub trait EventSink {
    fn emit(&mut self, event: &serde_json::Value) -> Result<(), String>;
}

/// Writes each event to every sink, in order. The first failure stops it and is the result, so an event that
/// did not reach every sink counts as not written.
pub struct Tee<'a>(pub Vec<Box<dyn EventSink + 'a>>);

impl EventSink for Tee<'_> {
    fn emit(&mut self, event: &serde_json::Value) -> Result<(), String> {
        for sink in &mut self.0 {
            sink.emit(event)?;
        }
        Ok(())
    }
}

pub struct FileSink(pub PathBuf);

impl EventSink for FileSink {
    fn emit(&mut self, event: &serde_json::Value) -> Result<(), String> {
        // Formatting a `Value` straight into a `File` is many small writes, so the line is built first.
        let line = format!("{event}\n");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)
            .map_err(|e| e.to_string())?;
        // One `write_all` can still take several writes. The lock keeps other writers out until the file closes.
        lock_exclusive(&f).map_err(|e| e.to_string())?;
        f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_data().map_err(|e| e.to_string())
    }
}

/// Waits for an exclusive `flock` on `f`. Closing the file releases it. `File::lock` needs a newer Rust than the
/// workspace's minimum.
fn lock_exclusive(f: &std::fs::File) -> std::io::Result<()> {
    loop {
        // SAFETY: `flock` takes only a descriptor, and `f` keeps it open for the call.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// A person or agent deciding a gate.
#[derive(Debug, Clone)]
pub struct Attestor {
    pub id: String,
    /// Only a human may attest. An agent never can (design: agents run everything except an operator gate).
    pub human: bool,
    pub scopes: Vec<String>,
}

pub struct Engine<'a> {
    pub flow: &'a Flow,
    /// The environment of the node this process runs on.
    pub node_env: Env,
    pub node_name: String,
    pub digest: String,
    /// Sealed receipts and attestations: Postgres when a database is configured, a directory for offline use.
    pub store: Box<dyn RecordStore + 'a>,
    /// Repo name to checkout root, for receipt dependency hashing.
    pub roots: BTreeMap<String, PathBuf>,
    pub sink: Box<dyn EventSink + 'a>,
    pub clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub limits: Limits,
    /// Who ran the command, for the event log. A person's id, or the name of a script.
    pub operator: String,
    /// Reads this process's environment, where the node's secret store put the declared secrets, and `PATH`.
    /// Tests pass their own reader, so none changes the process environment.
    pub process_env: EnvReader<'a>,
}

/// Reads one environment variable: `None` when it is not set.
pub type EnvReader<'a> = Box<dyn Fn(&str) -> Option<String> + 'a>;

fn step_env(step: &Step) -> Option<Env> {
    step.runs_on
        .iter()
        .find_map(|l| l.strip_prefix("env:"))
        .and_then(Env::parse)
}

fn kind_of(step: &Step) -> Option<Kind> {
    step.env.get("MELT_STEP_KIND").and_then(|k| Kind::parse(k))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn system_clock() -> Arc<dyn Fn() -> u64 + Send + Sync> {
    Arc::new(now_secs)
}

impl<'a> Engine<'a> {
    fn flow_hash(&self) -> String {
        let bytes = serde_json::to_vec(self.flow).expect("runbook model is serializable");
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn record_live(&self, record: &Record, now: u64) -> bool {
        record.is_live(now) && record.flow_hash == self.flow_hash()
    }

    /// Whether this step's completion is bound to an approval: a run or check step of an operation. A person approves
    /// an operation each time, so a completion counts only under the approval it ran under. Every other kind, and a
    /// receipt, resumes by record alone (design: docs/design/runbooks.md, "Runbook kinds").
    fn binds_approval(&self, step: &Step) -> bool {
        RunbookKind::of_runbook(&self.flow.name) == RunbookKind::Operation
            && matches!(kind_of(step), Some(Kind::Run | Kind::Check))
    }

    /// The approval in force for a step of an operation: the id on the live attestation of its environment's
    /// `authorize-operation`. `None` when that gate has no live attestation. An attestation written before approvals
    /// carried an id stands for itself by its time.
    fn current_approval(&self, step: &Step, now: u64) -> Result<Option<String>, String> {
        let Some(env) = step_env(step) else {
            return Ok(None);
        };
        let gate = format!("{}:{}", env.name(), catalog::OPERATION_GATE);
        let record = self
            .store
            .get(
                RecordKind::Attestation,
                &self.flow.name,
                &self.digest,
                &gate,
            )
            .map_err(|e| e.to_string())?;
        Ok(record.filter(|r| self.record_live(r, now)).map(|r| {
            r.approval
                .unwrap_or_else(|| format!("legacy:{}", r.created_at))
        }))
    }

    /// Whether a step's completion record still counts: live, and in an operation written under the approval in force.
    fn completion_counts(&self, step: &Step, record: &Record, now: u64) -> Result<bool, String> {
        if !self.record_live(record, now) {
            return Ok(false);
        }
        if !self.binds_approval(step) {
            return Ok(true);
        }
        let current = self.current_approval(step, now)?;
        Ok(current.is_some() && record.approval == current)
    }

    fn find(&self, id: &str) -> Option<&'a Step> {
        self.flow.steps.iter().find(|s| s.id == id)
    }

    fn event(
        &mut self,
        kind: &str,
        step: &Step,
        detail: Option<&str>,
        elapsed: Option<Duration>,
    ) -> Result<(), String> {
        self.event_with(kind, step, detail, elapsed, None)
    }

    /// Every event names the operator. An event that ends something also names its outcome:
    /// `passed`, `skipped`, `failed`, `attested`, `restored`, or `refused`.
    fn event_with(
        &mut self,
        kind: &str,
        step: &Step,
        detail: Option<&str>,
        elapsed: Option<Duration>,
        outcome: Option<&str>,
    ) -> Result<(), String> {
        let ev = json!({
            "ts": (self.clock)(), "event": kind, "runbook": self.flow.name, "digest": self.digest, "step": step.id,
            "env": step_env(step).map(Env::name), "node": self.node_name, "operator": self.operator,
            "detail": detail, "outcome": outcome, "duration_ms": elapsed.map(|d| d.as_millis() as u64),
        });
        self.sink.emit(&ev)
    }

    /// A refusal is an event too. The step may not exist, so this does not need one. It is best effort: a refusal
    /// is already the answer, and a dead log must not change it.
    pub fn log_refusal(&mut self, action: &str, id: &str, outcome: &Outcome) {
        if let Outcome::Refused(why) = outcome {
            let env = self.find(id).and_then(step_env).map(Env::name);
            let ev = json!({
                "ts": (self.clock)(), "event": "refused", "action": action, "runbook": self.flow.name, "digest": self.digest,
                "step": id, "env": env, "node": self.node_name, "operator": self.operator,
                "detail": why, "outcome": "refused", "duration_ms": null,
            });
            let _ = self.sink.emit(&ev);
        }
    }

    /// The earlier environment must have finished this digest before this one starts (run-time half of the promotion rule).
    fn promotion_check(&self, step: &Step) -> Result<(), String> {
        let Some(prev) = step_env(step).and_then(Env::previous) else {
            return Ok(());
        };
        let now = (self.clock)();
        for earlier in self.flow.steps.iter().filter(|s| step_env(s) == Some(prev)) {
            if !self.passed(earlier, now)? {
                return Err(format!(
                    "{} has no valid record for this digest, so {} cannot start",
                    earlier.id,
                    prev.name()
                ));
            }
        }
        Ok(())
    }

    /// Every step this one needs must have passed for this digest, whatever workctl decided about scheduling. A migration
    /// must not run because a scheduler skipped past an unmet gate. The eager rollback is exempt from the step it answers,
    /// because it runs precisely when that step failed.
    fn needs_check(&self, step: &Step) -> Result<(), String> {
        let now = (self.clock)();
        let exempt = catalog::find(&step.id)
            .filter(|c| c.on_failure)
            .map(|_| ControlStep::VerifyPostflight.id());
        let closure = closures(self.flow).ok_or("needs form a cycle")?;
        let ancestors = closure
            .get(&step.id)
            .ok_or("step is absent from the runbook")?;
        for need in ancestors {
            if Some(need.as_str()) == exempt {
                continue;
            }
            let Some(needed) = self.find(need) else {
                continue;
            };
            if !self.passed(needed, now)? {
                return Err(format!(
                    "{need} has not passed for this digest, so {} cannot start",
                    step.id
                ));
            }
        }
        Ok(())
    }

    fn passed(&self, step: &Step, now: u64) -> Result<bool, String> {
        let kind = kind_of(step).ok_or("step has no kind")?;
        if kind == Kind::Receipt {
            let depends = self.depends_of(step)?;
            return self.receipt_hit(step, &depends);
        }
        let record_kind = if kind == Kind::Gate {
            RecordKind::Attestation
        } else {
            RecordKind::Completion
        };
        let record = self
            .store
            .get(record_kind, &self.flow.name, &self.digest, &step.id)
            .map_err(|e| e.to_string())?;
        match record {
            None => Ok(false),
            Some(r) if record_kind == RecordKind::Attestation => Ok(self.record_live(&r, now)),
            Some(r) => self.completion_counts(step, &r, now),
        }
    }

    fn preflight(&mut self, step: &'a Step) -> Result<Kind, Outcome> {
        let problems = validate(self.flow);
        if !problems.is_empty() {
            return Err(Outcome::Refused(format!(
                "the runbook is invalid: {}",
                problems[0]
            )));
        }
        let Some(env) = step_env(step) else {
            return Err(Outcome::Refused("step has no environment".into()));
        };
        if env != self.node_env {
            return Err(Outcome::Refused(format!(
                "this is a {} node and the step belongs to {}",
                self.node_env.name(),
                env.name()
            )));
        }
        self.promotion_check(step).map_err(Outcome::Refused)?;
        self.needs_check(step).map_err(Outcome::Refused)?;
        kind_of(step).ok_or_else(|| Outcome::Refused("step has no kind".into()))
    }

    fn run_command(&self, step: &Step) -> Result<spawn::Output, String> {
        let words = split_command(step.env.get("MELT_CMD").map(String::as_str).unwrap_or(""))
            .map_err(|e| e.0.to_string())?;
        let mut child_env: Vec<(String, String)> = step
            .env
            .iter()
            .filter(|(k, _)| !k.starts_with("MELT_"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        child_env.push(("TARGET_DIGEST".into(), self.digest.clone()));
        // A declared secret reaches the command by name: `db-admin-password` arrives as `DB_ADMIN_PASSWORD`, read from
        // this process's environment, where the node's secret store put it. A secret that is not there stops the step
        // before the command starts, so it never runs half configured.
        for secret in &step.secrets {
            let name = secret.to_uppercase().replace('-', "_");
            match (self.process_env)(&name) {
                Some(value) => child_env.push((name, value)),
                None => {
                    return Err(format!(
                        "the declared secret {secret} is not in the environment as {name}"
                    ))
                }
            }
        }
        let path = (self.process_env)("PATH");
        let mut limits = self.limits.clone();
        if let Some(minutes) = step.timeout_minutes {
            limits.timeout = Duration::from_secs(minutes.saturating_mul(60));
        }
        if step.on_host() {
            // The command runs on the target host, over ssh, never here. The host and the identity come from this
            // node's configuration, never from the runbook. A declared secret was checked above, so the step still
            // needs a node that holds it, but it stays on this node: ssh would put it on a command line.
            let ssh = SshTarget::from_config(&self.process_env)?;
            let forwarded: Vec<(String, String)> = child_env
                .into_iter()
                .filter(|(k, _)| !secret_names(step).contains(k))
                .collect();
            let args = ssh.args(&forwarded, &words);
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut env: Vec<(&str, &str)> = Vec::new();
            if let Some(p) = path.as_deref() {
                env.push(("PATH", p));
            }
            return spawn::run("ssh", &arg_refs, &env, b"", &limits).map_err(|e| e.to_string());
        }
        if let Some(path) = path {
            child_env.push(("PATH".into(), path));
        }
        let env_refs: Vec<(&str, &str)> = child_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
        spawn::run(&words[0], &args, &env_refs, b"", &limits).map_err(|e| e.to_string())
    }

    fn succeeded(o: &spawn::Output) -> bool {
        o.status == Some(0) && !o.timed_out
    }

    /// Why a command failed: its exit status, then the last [`STDERR_TAIL_LINES`] lines of its stderr, in order, each
    /// cut to [`STDERR_LINE_CHARS`] characters so the event stays bounded. Every declared secret's value is replaced by
    /// [`REDACTED`] before the tail is cut, so neither the event log nor the printed message ever holds one.
    fn describe(&self, step: &Step, o: &spawn::Output) -> String {
        let mut stderr = String::from_utf8_lossy(&o.stderr).into_owned();
        for name in secret_names(step) {
            if let Some(value) = (self.process_env)(&name).filter(|v| !v.is_empty()) {
                stderr = stderr.replace(&value, REDACTED);
            }
        }
        let lines: Vec<&str> = stderr.lines().collect();
        let tail: Vec<String> = lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..]
            .iter()
            .map(|l| l.chars().take(STDERR_LINE_CHARS).collect())
            .collect();
        let head = if o.timed_out {
            "timed out".to_string()
        } else {
            format!("exit {:?}", o.status)
        };
        if tail.iter().all(|l| l.trim().is_empty()) {
            head
        } else {
            format!("{head}, last stderr lines:\n{}", tail.join("\n"))
        }
    }

    fn depends_of(&self, step: &Step) -> Result<Option<String>, String> {
        let Some(list) = step.env.get("MELT_DEPENDS_ON") else {
            return Ok(None);
        };
        let entries: Vec<&str> = list.split_whitespace().collect();
        hash_depends(&entries, &self.roots)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    fn write_completion(
        &self,
        step: &Step,
        depends_hash: Option<String>,
        approval: Option<String>,
    ) -> Result<(), StoreError> {
        let now = (self.clock)();
        let expires_at = step
            .env
            .get("MELT_TTL_HOURS")
            .and_then(|t| t.parse::<u64>().ok())
            .map(|h| now + h * 3600);
        self.store.put(&Record {
            kind: RecordKind::Completion,
            runbook: self.flow.name.clone(),
            digest: self.digest.clone(),
            step: step.id.clone(),
            flow_hash: self.flow_hash(),
            depends_hash,
            created_at: now,
            expires_at,
            node: self.node_name.clone(),
            who: None,
            detail: None,
            approval,
        })
    }

    /// Whether a receipt is good: sealed and untampered, unexpired, same dependencies, artifacts present.
    fn receipt_hit(&self, step: &Step, depends_hash: &Option<String>) -> Result<bool, String> {
        let Some(r) = self
            .store
            .get(
                RecordKind::Completion,
                &self.flow.name,
                &self.digest,
                &step.id,
            )
            .map_err(|e| e.to_string())?
        else {
            return Ok(false);
        };
        if !self.record_live(&r, (self.clock)()) || &r.depends_hash != depends_hash {
            return Ok(false);
        }
        let artifacts: Vec<&str> = step
            .env
            .get("MELT_ARTIFACTS")
            .map(|a| a.split_whitespace().collect())
            .unwrap_or_default();
        Ok(artifacts_present(&artifacts))
    }

    /// Steps whose failure must roll production back: production steps that come after the migration, other than the
    /// rollback itself and the human gates.
    fn triggers_rollback(&self, step: &Step) -> bool {
        if step_env(step) != Some(Env::Prod)
            || ControlStep::from_id(&step.id) == Some(ControlStep::RollbackEager)
            || kind_of(step) == Some(Kind::Gate)
        {
            return false;
        }
        closures(self.flow).is_some_and(|c| {
            c.get(&step.id)
                .is_some_and(|set| set.contains(ControlStep::ExecuteMigrate.id()))
        })
    }

    fn rollback(&mut self) -> Outcome {
        let Some(rb) = self.find(ControlStep::RollbackEager.id()) else {
            return Outcome::Blocked("there is no prod:rollback-eager step".into());
        };
        match self.store.get(
            RecordKind::Completion,
            &self.flow.name,
            &self.digest,
            &rb.id,
        ) {
            Ok(Some(r)) if self.record_live(&r, (self.clock)()) => {
                return Outcome::RolledBack("already rolled back to the prior digest".into())
            }
            Ok(Some(_)) => {}
            Ok(None) => {}
            Err(e) => return Outcome::Blocked(e.to_string()),
        }
        if self.event("rollback:start", rb, None, None).is_err() {
            return Outcome::Blocked("the rollback could not be logged".into());
        }
        match self.run_command(rb) {
            Ok(o) if Self::succeeded(&o) => {
                for step in self
                    .flow
                    .steps
                    .iter()
                    .filter(|s| step_env(s) == Some(Env::Prod))
                {
                    if step.id == rb.id {
                        continue;
                    }
                    for kind in [RecordKind::Completion, RecordKind::Attestation] {
                        if let Err(e) =
                            self.store
                                .remove(kind, &self.flow.name, &self.digest, &step.id)
                        {
                            return Outcome::Blocked(format!(
                                "rollback succeeded but records could not be revoked: {e}"
                            ));
                        }
                    }
                }
                if let Err(e) = self.write_completion(rb, None, None) {
                    return Outcome::Blocked(format!(
                        "rollback succeeded but could not be recorded: {e}"
                    ));
                }
                let _ = self.event_with(
                    "rollback:end",
                    rb,
                    Some("restored the prior digest"),
                    None,
                    Some("restored"),
                );
                Outcome::RolledBack("rolled back to the prior digest".into())
            }
            Ok(o) => {
                let _ = self.event_with(
                    "rollback:end",
                    rb,
                    Some(&format!("FAILED {}", self.describe(rb, &o))),
                    None,
                    Some("failed"),
                );
                Outcome::Blocked(format!(
                    "the rollback failed too: {}",
                    self.describe(rb, &o)
                ))
            }
            Err(e) => Outcome::Blocked(format!("the rollback could not start: {e}")),
        }
    }

    /// Run one check, receipt, or run step.
    pub fn run_step(&mut self, id: &str) -> Outcome {
        let outcome = self.run_step_inner(id);
        self.log_refusal("step", id, &outcome);
        outcome
    }

    fn run_step_inner(&mut self, id: &str) -> Outcome {
        let Some(step) = self.find(id) else {
            return Outcome::Refused(format!("no step {id:?} in this runbook"));
        };
        if ControlStep::from_id(id) == Some(ControlStep::RollbackEager) {
            if step_env(step) != Some(self.node_env) {
                return Outcome::Refused("rollback belongs to a different environment".into());
            }
            match self
                .store
                .get(RecordKind::Completion, &self.flow.name, &self.digest, id)
            {
                Ok(Some(_)) => return Outcome::SkippedByReceipt,
                Ok(None) => {}
                Err(e) => return Outcome::Refused(e.to_string()),
            }
        }
        let kind = match self.preflight(step) {
            Ok(k) => k,
            Err(o) => return o,
        };
        if kind == Kind::Gate {
            return Outcome::Refused("a gate is run with `melt runbook gate`".into());
        }
        let depends = match kind {
            Kind::Receipt => match self.depends_of(step) {
                Ok(d) => d,
                Err(e) => return Outcome::Refused(e),
            },
            _ => None,
        };
        // Validate the record path and contents before starting a command with side effects.
        let existing = match self.store.get(
            RecordKind::Completion,
            &self.flow.name,
            &self.digest,
            &step.id,
        ) {
            Ok(r) => r,
            Err(e) => return Outcome::Refused(e.to_string()),
        };
        // In an operation the completion is bound to the approval in force, so a resume under the same approval skips a
        // finished run step, and a later approval runs it again.
        let approval = if self.binds_approval(step) {
            match self.current_approval(step, (self.clock)()) {
                Ok(Some(a)) => Some(a),
                Ok(None) => {
                    return Outcome::Refused(format!(
                        "{} has no live approval, so {} cannot start",
                        catalog::OPERATION_GATE,
                        step.id
                    ))
                }
                Err(e) => return Outcome::Refused(e),
            }
        } else {
            None
        };
        if kind == Kind::Run {
            if let Some(r) = existing {
                match self.completion_counts(step, &r, (self.clock)()) {
                    Ok(true) => return Outcome::SkippedByReceipt,
                    Ok(false) => {}
                    Err(e) => return Outcome::Refused(e),
                }
            }
        }
        if kind == Kind::Check {
            if let Err(e) = self.store.remove(
                RecordKind::Completion,
                &self.flow.name,
                &self.digest,
                &step.id,
            ) {
                return Outcome::Refused(e.to_string());
            }
        }
        if self.event("step:start", step, None, None).is_err() {
            return Outcome::Refused(
                "the event log could not be written, so the step did not start".into(),
            );
        }
        let started = Instant::now();
        if kind == Kind::Receipt {
            match self.receipt_hit(step, &depends) {
                Ok(true) => {
                    let _ = self.event_with(
                        "step:end",
                        step,
                        Some("receipt valid, skipped"),
                        Some(started.elapsed()),
                        Some("skipped"),
                    );
                    return Outcome::SkippedByReceipt;
                }
                Ok(false) => {}
                Err(e) => return Outcome::Refused(e),
            }
        }
        let attempts = if kind == Kind::Check {
            step.env
                .get("MELT_RETRY")
                .and_then(|r| r.parse::<u32>().ok())
                .unwrap_or(1)
        } else {
            1
        };
        let mut last = String::new();
        for attempt in 1..=attempts {
            match self.run_command(step) {
                Ok(o) if Self::succeeded(&o) => {
                    let artifacts: Vec<&str> = step
                        .env
                        .get("MELT_ARTIFACTS")
                        .map(|a| a.split_whitespace().collect())
                        .unwrap_or_default();
                    if !artifacts_present(&artifacts) {
                        last = "the command succeeded but did not produce its declared artifacts"
                            .into();
                        break;
                    }
                    if ControlStep::from_id(&step.id) == Some(ControlStep::ExecuteMigrate) {
                        if let Err(e) = self.store.remove(
                            RecordKind::Completion,
                            &self.flow.name,
                            &self.digest,
                            ControlStep::RollbackEager.id(),
                        ) {
                            return Outcome::Blocked(format!(
                                "migration ran but rollback state could not be reset: {e}"
                            ));
                        }
                    }
                    if let Err(e) = self.write_completion(step, depends.clone(), approval.clone()) {
                        let message = format!(
                            "command succeeded but its completion could not be recorded: {e}"
                        );
                        let _ =
                            self.event("step:end", step, Some(&message), Some(started.elapsed()));
                        return if self.triggers_rollback(step) {
                            match self.rollback() {
                                Outcome::RolledBack(m) => {
                                    Outcome::RolledBack(format!("{message}. {m}"))
                                }
                                other => other,
                            }
                        } else {
                            Outcome::Blocked(message)
                        };
                    }
                    let _ = self.event_with(
                        "step:end",
                        step,
                        Some("passed"),
                        Some(started.elapsed()),
                        Some("passed"),
                    );
                    return Outcome::Passed;
                }
                Ok(o) => last = self.describe(step, &o),
                Err(e) => last = e,
            }
            if attempt < attempts {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = self.event_with(
            "step:end",
            step,
            Some(&format!("FAILED {last}")),
            Some(started.elapsed()),
            Some("failed"),
        );
        if self.triggers_rollback(step) {
            return match self.rollback() {
                Outcome::RolledBack(m) => Outcome::RolledBack(format!("{id} failed ({last}). {m}")),
                other => other,
            };
        }
        Outcome::Failed(if attempts > 1 {
            format!("{last} (after {attempts} attempts)")
        } else {
            last
        })
    }

    /// A gate: passes once a live attestation exists for this digest, and parks otherwise.
    pub fn run_gate(&mut self, id: &str) -> Outcome {
        let outcome = self.run_gate_inner(id);
        self.log_refusal("gate", id, &outcome);
        outcome
    }

    fn run_gate_inner(&mut self, id: &str) -> Outcome {
        let Some(step) = self.find(id) else {
            return Outcome::Refused(format!("no step {id:?} in this runbook"));
        };
        let kind = match self.preflight(step) {
            Ok(k) => k,
            Err(o) => return o,
        };
        if kind != Kind::Gate {
            return Outcome::Refused("only a gate is run with `melt runbook gate`".into());
        }
        if self.event("gate", step, Some("checking"), None).is_err() {
            return Outcome::Refused("the event log could not be written".into());
        }
        match self.store.get(
            RecordKind::Attestation,
            &self.flow.name,
            &self.digest,
            &step.id,
        ) {
            Ok(Some(r)) if self.record_live(&r, (self.clock)()) => {
                let _ = self.write_completion(step, None, None);
                let _ = self.event(
                    "gate",
                    step,
                    Some(&format!("attested by {}", r.who.unwrap_or_default())),
                    None,
                );
                Outcome::Passed
            }
            Ok(_) => {
                let _ = self.event("gate", step, Some("parked, waiting for a person"), None);
                Outcome::Parked
            }
            Err(e) => Outcome::Refused(e.to_string()),
        }
    }

    /// Record a person's decision on a gate. It applies to this digest only.
    pub fn attest(&mut self, id: &str, by: &Attestor, detail: &str) -> Outcome {
        self.attest_with_approval(id, by, detail, None)
    }

    /// Record a person's decision on a gate, validating single-use approval replay prevention.
    pub fn attest_with_approval(
        &mut self,
        id: &str,
        by: &Attestor,
        detail: &str,
        approval_id: Option<&str>,
    ) -> Outcome {
        let outcome = self.attest_inner(id, by, detail, approval_id);
        self.log_refusal("attest", id, &outcome);
        outcome
    }

    fn attest_inner(
        &mut self,
        id: &str,
        by: &Attestor,
        detail: &str,
        approval_id: Option<&str>,
    ) -> Outcome {
        let Some(step) = self.find(id) else {
            return Outcome::Refused(format!("no step {id:?} in this runbook"));
        };
        if kind_of(step) != Some(Kind::Gate) {
            return Outcome::Refused("only a gate can be attested".into());
        }
        if step_env(step) != Some(self.node_env) {
            return Outcome::Refused(format!(
                "this is a {} node and the gate belongs to {}",
                self.node_env.name(),
                step_env(step).map(Env::name).unwrap_or("?")
            ));
        }
        if !by.human {
            return Outcome::Refused("only a human may attest a gate".into());
        }
        if step.runs_on.iter().any(|label| label == "role:cutover")
            && !by.scopes.iter().any(|s| s == "cutover")
        {
            return Outcome::Refused("attesting this gate needs the cutover scope".into());
        }
        if by.id.is_empty() || detail.trim().is_empty() || detail.len() > 2000 {
            return Outcome::Refused("an attestation needs who decided and what they wrote".into());
        }
        if let Some(app_id) = approval_id {
            match self.store.is_approval_used(app_id) {
                Ok(true) => {
                    return Outcome::Refused(format!(
                        "replayed approval proof cannot authorize human-only promotion: approval {app_id} already used"
                    ));
                }
                Err(e) => return Outcome::Refused(e.to_string()),
                Ok(false) => {}
            }
        }
        if let Err(e) = self.promotion_check(step) {
            return Outcome::Refused(e);
        }
        if let Err(e) = self.needs_check(step) {
            return Outcome::Refused(e);
        }
        // Each approval of an operation gets a fresh id, so the run steps it authorizes are bound to it and run again under
        // the next one. Every other gate carries none and keeps resuming by record.
        let approval = if RunbookKind::of_runbook(&self.flow.name) == RunbookKind::Operation
            && catalog_name(&step.id) == Some(catalog::OPERATION_GATE)
        {
            match melt_cred::policy::random_password() {
                Ok(id) => Some(id),
                Err(e) => return Outcome::Refused(format!("could not make an approval id: {e}")),
            }
        } else {
            None
        };
        let ev = json!({
            "ts": (self.clock)(), "event": "attest", "runbook": self.flow.name, "digest": self.digest, "step": step.id,
            "env": step_env(step).map(Env::name), "node": self.node_name, "operator": self.operator,
            "detail": format!("{}: {}", by.id, detail), "outcome": "attested", "duration_ms": null,
            "approval_id": approval_id,
            "approver": by.id,
            "operation_approval": approval,
        });
        if self.sink.emit(&ev).is_err() {
            return Outcome::Refused("the event log could not be written".into());
        }
        let now = (self.clock)();
        let rec = Record {
            kind: RecordKind::Attestation,
            runbook: self.flow.name.clone(),
            digest: self.digest.clone(),
            step: step.id.clone(),
            flow_hash: self.flow_hash(),
            depends_hash: None,
            created_at: now,
            expires_at: None,
            node: self.node_name.clone(),
            who: Some(by.id.clone()),
            detail: Some(detail.to_string()),
            approval,
        };
        match self.store.put(&rec) {
            Ok(()) => {
                if let Some(app_id) = approval_id {
                    let _ = self.store.record_approval(app_id);
                }
                Outcome::Passed
            }
            Err(e) => Outcome::Refused(e.to_string()),
        }
    }
}

/// The name part of a step id `<env>:<name>`.
fn catalog_name(id: &str) -> Option<&str> {
    id.split_once(':').map(|(_, name)| name)
}

fn secret_names(step: &Step) -> Vec<String> {
    step.secrets
        .iter()
        .map(|s| s.to_uppercase().replace('-', "_"))
        .collect()
}

/// The configuration a node reads to reach its environment's host: `MELT_RUNBOOK_SSH_HOST` (`host` or `user@host`)
/// and `MELT_RUNBOOK_SSH_IDENTITY` (an absolute path to the private key) are required. `MELT_RUNBOOK_SSH_PORT` and
/// `MELT_RUNBOOK_SSH_KNOWN_HOSTS` (an absolute path, checked strictly) are optional. A runbook cannot set any of them:
/// validate refuses an unknown `MELT_` key in a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub host: String,
    pub identity: String,
    pub port: Option<u16>,
    pub known_hosts: Option<String>,
}

pub const SSH_HOST: &str = "MELT_RUNBOOK_SSH_HOST";
pub const SSH_IDENTITY: &str = "MELT_RUNBOOK_SSH_IDENTITY";
pub const SSH_PORT: &str = "MELT_RUNBOOK_SSH_PORT";
pub const SSH_KNOWN_HOSTS: &str = "MELT_RUNBOOK_SSH_KNOWN_HOSTS";

impl SshTarget {
    pub fn from_config(read: &dyn Fn(&str) -> Option<String>) -> Result<SshTarget, String> {
        let (Some(host), Some(identity)) = (read(SSH_HOST), read(SSH_IDENTITY)) else {
            return Err(format!(
                "a host step needs {SSH_HOST} and {SSH_IDENTITY} in this node's configuration"
            ));
        };
        // A leading dash would be read as an ssh option. Whitespace or a control byte is never part of a host name.
        if host.is_empty()
            || host.starts_with('-')
            || host.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!("{SSH_HOST} is not a host name"));
        }
        if !identity.starts_with('/') {
            return Err(format!("{SSH_IDENTITY} must be an absolute path"));
        }
        let port = match read(SSH_PORT) {
            None => None,
            Some(p) => match p.parse::<u16>() {
                Ok(n) if n > 0 => Some(n),
                _ => return Err(format!("{SSH_PORT} must be a port from 1 to 65535")),
            },
        };
        let known_hosts = read(SSH_KNOWN_HOSTS);
        if known_hosts.as_deref().is_some_and(|k| !k.starts_with('/')) {
            return Err(format!("{SSH_KNOWN_HOSTS} must be an absolute path"));
        }
        Ok(SshTarget {
            host,
            identity,
            port,
            known_hosts,
        })
    }

    /// The arguments to `ssh`: no prompts, only the configured identity, then the host and one remote command. The
    /// remote command sets the step's variables with `env` and runs the step's words, each quoted for the remote shell
    /// so it is read back as exactly one word.
    pub fn args(&self, vars: &[(String, String)], words: &[String]) -> Vec<String> {
        let mut args: Vec<String> = [
            "-o",
            "BatchMode=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-i",
            &self.identity,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if let Some(port) = self.port {
            args.extend(["-p".to_string(), port.to_string()]);
        }
        if let Some(kh) = &self.known_hosts {
            args.extend([
                "-o".to_string(),
                format!("UserKnownHostsFile={kh}"),
                "-o".to_string(),
                "StrictHostKeyChecking=yes".to_string(),
            ]);
        }
        let mut remote: Vec<String> = Vec::new();
        if !vars.is_empty() {
            remote.push("env".into());
            remote.extend(vars.iter().map(|(k, v)| quote(&format!("{k}={v}"))));
        }
        remote.extend(words.iter().map(|w| quote(w)));
        args.extend(["--".to_string(), self.host.clone(), remote.join(" ")]);
        args
    }
}

/// One word for a POSIX shell: inside single quotes nothing is special, and a single quote is closed, escaped, and
/// reopened.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// Where a repo checkout lives. A convenience for building the `roots` map.
pub fn roots(pairs: &[(&str, &Path)]) -> BTreeMap<String, PathBuf> {
    pairs
        .iter()
        .map(|(n, p)| (n.to_string(), p.to_path_buf()))
        .collect()
}
