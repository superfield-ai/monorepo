//! The step and gate commands workctl calls (design: docs/design/runbooks.md, "The step commands").
//!
//! `run_step` implements the check, receipt, and run semantics and the run-time promotion check, and starts the eager rollback
//! when a production step after the migration fails. `run_gate` parks until a human attests. `attest` records that decision.
//! Every start is written to the event log first. If the log cannot be written the step does not run.
//!
//! Exit codes for the CLI: 0 passed or skipped by a valid receipt, 1 failed or rolled back, 2 blocked (the rollback also failed),
//! 3 refused, 75 parked at a gate.

use crate::catalog;
use crate::cmd::split_command;
use crate::depends::{artifacts_present, hash_depends};
use crate::model::{Env, Flow, Kind, Step};
use crate::store::{FileStore, Record, RecordKind, StoreError};
use crate::validate::{closures, validate};
use melt_worker::spawn::{self, Limits};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const EXIT_PARKED: i32 = 75;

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

/// Where run events go. The default writes one JSON line per event to a file.
pub trait EventSink {
    fn emit(&mut self, event: &serde_json::Value) -> Result<(), String>;
}

pub struct FileSink(pub PathBuf);

impl EventSink for FileSink {
    fn emit(&mut self, event: &serde_json::Value) -> Result<(), String> {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)
            .map_err(|e| e.to_string())?;
        writeln!(f, "{event}").map_err(|e| e.to_string())?;
        f.sync_data().map_err(|e| e.to_string())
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
    pub store: FileStore,
    /// Repo name to checkout root, for receipt dependency hashing.
    pub roots: BTreeMap<String, PathBuf>,
    pub sink: Box<dyn EventSink + 'a>,
    pub clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub limits: Limits,
}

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
        let ev = json!({
            "ts": (self.clock)(), "event": kind, "runbook": self.flow.name, "digest": self.digest, "step": step.id,
            "env": step_env(step).map(Env::name), "node": self.node_name, "detail": detail, "duration_ms": elapsed.map(|d| d.as_millis() as u64),
        });
        self.sink.emit(&ev)
    }

    /// The earlier environment must have finished this digest before this one starts (run-time half of the promotion rule).
    fn promotion_check(&self, step: &Step) -> Result<(), String> {
        let Some(prev) = step_env(step).and_then(Env::previous) else {
            return Ok(());
        };
        let now = (self.clock)();
        for earlier in self.flow.steps.iter().filter(|s| step_env(s) == Some(prev)) {
            let kind = if kind_of(earlier) == Some(Kind::Gate) {
                RecordKind::Attestation
            } else {
                RecordKind::Completion
            };
            match self
                .store
                .get(kind, &self.flow.name, &self.digest, &earlier.id)
            {
                Ok(Some(r)) if r.is_live(now) => {}
                Ok(Some(_)) => {
                    return Err(format!(
                        "{} has a record for this digest, but it has expired",
                        earlier.id
                    ))
                }
                Ok(None) => {
                    return Err(format!(
                        "{} has no record for this digest, so {} cannot start",
                        earlier.id,
                        prev.name()
                    ))
                }
                Err(e) => return Err(e.to_string()),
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
            .map(|_| "prod:verify-postflight");
        for need in &step.needs {
            if Some(need.as_str()) == exempt {
                continue;
            }
            let Some(needed) = self.find(need) else {
                continue;
            };
            let kind = if kind_of(needed) == Some(Kind::Gate) {
                RecordKind::Attestation
            } else {
                RecordKind::Completion
            };
            match self.store.get(kind, &self.flow.name, &self.digest, need) {
                Ok(Some(r)) if r.is_live(now) => {}
                Ok(Some(_)) => {
                    return Err(format!(
                        "{need} has a record for this digest, but it has expired"
                    ))
                }
                Ok(None) => {
                    return Err(format!(
                        "{need} has not passed for this digest, so {} cannot start",
                        step.id
                    ))
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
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
        if let Ok(path) = std::env::var("PATH") {
            child_env.push(("PATH".into(), path));
        }
        let env_refs: Vec<(&str, &str)> = child_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
        spawn::run(&words[0], &args, &env_refs, b"", &self.limits).map_err(|e| e.to_string())
    }

    fn succeeded(o: &spawn::Output) -> bool {
        o.status == Some(0) && !o.timed_out
    }

    fn describe(o: &spawn::Output) -> String {
        if o.timed_out {
            "timed out".into()
        } else {
            let tail = String::from_utf8_lossy(&o.stderr)
                .lines()
                .last()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect::<String>();
            format!(
                "exit {:?}{}",
                o.status,
                if tail.is_empty() {
                    String::new()
                } else {
                    format!(": {tail}")
                }
            )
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
            depends_hash,
            created_at: now,
            expires_at,
            node: self.node_name.clone(),
            who: None,
            detail: None,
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
        if !r.is_live((self.clock)()) || &r.depends_hash != depends_hash {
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
            || step.id == "prod:rollback-eager"
            || kind_of(step) == Some(Kind::Gate)
        {
            return false;
        }
        closures(self.flow).is_some_and(|c| {
            c.get(&step.id)
                .is_some_and(|set| set.contains("prod:execute-migrate"))
        })
    }

    fn rollback(&mut self) -> Outcome {
        let Some(rb) = self.find("prod:rollback-eager") else {
            return Outcome::Blocked("there is no prod:rollback-eager step".into());
        };
        let _ = self.event("rollback:start", rb, None, None);
        match self.run_command(rb) {
            Ok(o) if Self::succeeded(&o) => {
                let _ = self.write_completion(rb, None);
                let _ = self.event("rollback:end", rb, Some("restored the prior digest"), None);
                Outcome::RolledBack("rolled back to the prior digest".into())
            }
            Ok(o) => {
                let _ = self.event(
                    "rollback:end",
                    rb,
                    Some(&format!("FAILED {}", Self::describe(&o))),
                    None,
                );
                Outcome::Blocked(format!("the rollback failed too: {}", Self::describe(&o)))
            }
            Err(e) => Outcome::Blocked(format!("the rollback could not start: {e}")),
        }
    }

    /// Run one check, receipt, or run step.
    pub fn run_step(&mut self, id: &str) -> Outcome {
        let Some(step) = self.find(id) else {
            return Outcome::Refused(format!("no step {id:?} in this runbook"));
        };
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
        if self.event("step:start", step, None, None).is_err() {
            return Outcome::Refused(
                "the event log could not be written, so the step did not start".into(),
            );
        }
        let started = Instant::now();
        if kind == Kind::Receipt {
            match self.receipt_hit(step, &depends) {
                Ok(true) => {
                    let _ = self.event(
                        "step:end",
                        step,
                        Some("receipt valid, skipped"),
                        Some(started.elapsed()),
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
                    if self.write_completion(step, depends.clone()).is_err() {
                        return Outcome::Refused("the record store could not be written".into());
                    }
                    let _ = self.event("step:end", step, Some("passed"), Some(started.elapsed()));
                    return Outcome::Passed;
                }
                Ok(o) => last = Self::describe(&o),
                Err(e) => last = e,
            }
            if attempt < attempts {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = self.event(
            "step:end",
            step,
            Some(&format!("FAILED {last}")),
            Some(started.elapsed()),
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
            Ok(Some(r)) if r.is_live((self.clock)()) => {
                let _ = self.write_completion(step, None);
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
        if catalog::find(id).is_some_and(|c| c.cutover) && !by.scopes.iter().any(|s| s == "cutover")
        {
            return Outcome::Refused("attesting this gate needs the cutover scope".into());
        }
        if by.id.is_empty() || detail.trim().is_empty() || detail.len() > 2000 {
            return Outcome::Refused("an attestation needs who decided and what they wrote".into());
        }
        if let Err(e) = self.promotion_check(step) {
            return Outcome::Refused(e);
        }
        if self
            .event(
                "attest",
                step,
                Some(&format!("{}: {}", by.id, detail)),
                None,
            )
            .is_err()
        {
            return Outcome::Refused("the event log could not be written".into());
        }
        let now = (self.clock)();
        let rec = Record {
            kind: RecordKind::Attestation,
            runbook: self.flow.name.clone(),
            digest: self.digest.clone(),
            step: step.id.clone(),
            depends_hash: None,
            created_at: now,
            expires_at: None,
            node: self.node_name.clone(),
            who: Some(by.id.clone()),
            detail: Some(detail.to_string()),
        };
        match self.store.put(&rec) {
            Ok(()) => Outcome::Passed,
            Err(e) => Outcome::Refused(e.to_string()),
        }
    }
}

/// Where a repo checkout lives. A convenience for building the `roots` map.
pub fn roots(pairs: &[(&str, &Path)]) -> BTreeMap<String, PathBuf> {
    pairs
        .iter()
        .map(|(n, p)| (n.to_string(), p.to_path_buf()))
        .collect()
}
