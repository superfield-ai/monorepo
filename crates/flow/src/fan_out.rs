//! The `fan-out` strategy's driver half (`control-flow-design.md`, step 13).
//!
//! [`run_jobs`] runs a job workflow: it asks the scheduler for the next ready
//! job, builds that attempt's flow ([`forge_flow_model::fan_out::job_flow`]),
//! drives it through [`Driver`] over a section of one log, and reports what the
//! log says it concluded. Jobs run one at a time, in ready order. The scheduler
//! decides every graph rule. The reducer decides every step. A host supplies
//! the ports and nothing else: it holds no loop that picks the next job or the
//! next step.
//!
//! The host's work for one job attempt is the [`JobHost`] trait: enter (a slot,
//! a workspace, verified inputs), run one step, collect the outputs, leave. The
//! first three are `run` commands of the attempt's flow, so each is in the log
//! once, with its reply.
//!
//! [`run_commands`] is the degenerate case: one chain of run steps over a port,
//! with no graph (`run-ci`'s command walk and a `ci.workflow` step list).

use crate::driver::{Driver, DriverError, Ended, RunReport, Start};
use crate::ports::{LogStore, PortCall, PortReply, PromptPort, RunPort};
use forge_flow_model::event_log::LogRecord;
use forge_flow_model::fan_out::{
    command_flow, fan_out_strategies, job_end, job_flow, replay, report_of, COLLECT_STEP,
    ENTER_STEP,
};
pub use forge_flow_model::fan_out::{is_synthetic, parse_section_id, section_id};
use forge_flow_model::job_sched::{Admission, JobScheduler};
use forge_flow_model::jobs::JobGraph;
use forge_flow_model::reduce::ExecState;
use forge_flow_model::spend::Spend;
use forge_flow_model::types::FlowStep;
use std::collections::BTreeMap;

/// How `enter` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enter {
    /// The attempt holds its slot and workspace, and its inputs verified.
    Ready,
    /// The attempt cannot run (no workspace, an input that failed its digest
    /// check). The job fails with this text.
    Failed(String),
    /// Every slot is taken. Nothing ran. The run ends busy.
    Busy { total: usize },
    /// The host could not even try. The run ends with this error.
    Error(String),
}

/// Everything a host does for one job attempt. The attempt's steps are the
/// workflow's own, and the host reaches each through [`PortCall`].
pub trait JobHost {
    /// Take the slot, make the workspace, and bring the inputs in. `verify`
    /// checks a digest the host observed for an input against the recorded one.
    fn enter(
        &mut self,
        adm: &Admission,
        verify: &dyn Fn(&str, &str) -> Result<(), String>,
    ) -> Enter;
    /// Run one step of the job in its workspace.
    fn run_step(&mut self, adm: &Admission, call: &PortCall<'_>) -> PortReply;
    /// Store the declared outputs. Output name and `sha256:` digest.
    fn collect(&mut self, adm: &Admission) -> Result<Vec<(String, String)>, String>;
    /// The attempt is over. Remove the workspace and give the slot back.
    fn leave(&mut self, adm: &Admission);
}

/// A prompt port for a host that has no prompt steps.
pub struct NoPrompt;

impl PromptPort for NoPrompt {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        PortReply::Refused {
            reason: format!(
                "step {} is a prompt step, and this host has no prompt port",
                call.step.id
            ),
        }
    }
}

/// A log kept in memory. For a walk that leaves no file.
#[derive(Default)]
pub struct MemLog {
    records: Vec<LogRecord>,
}

impl MemLog {
    pub fn records(&self) -> &[LogRecord] {
        &self.records
    }
}

impl LogStore for MemLog {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        Ok(self.records.clone())
    }
    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        for record in records {
            let have = self.records.len() as u64;
            if record.seq < have {
                continue;
            }
            if record.seq != have {
                return Err(format!(
                    "append has seq {} where {have} was expected",
                    record.seq
                ));
            }
            self.records.push(record.clone());
        }
        Ok(())
    }
}

/// One section of a shared log, seen as a log of its own. Its records start at
/// sequence 0, and an append lands after the records before the section.
struct SectionLog<'a> {
    inner: &'a mut dyn LogStore,
    offset: u64,
}

impl LogStore for SectionLog<'_> {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        let all = self.inner.replay()?;
        Ok(all
            .into_iter()
            .skip(self.offset as usize)
            .map(|mut r| {
                r.seq -= self.offset;
                r
            })
            .collect())
    }
    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        let shifted: Vec<LogRecord> = records
            .iter()
            .cloned()
            .map(|mut r| {
                r.seq += self.offset;
                r
            })
            .collect();
        self.inner.append(&shifted)
    }
}

/// Why a port stopped the run.
enum Stop {
    Busy { total: usize },
    Error(String),
}

/// The run port of one job attempt: it answers the entry and collect steps
/// through the host, and every other step through the host's `run_step`.
struct JobPort<'a> {
    host: &'a mut dyn JobHost,
    adm: &'a Admission,
    sched: &'a JobScheduler,
    stop: Option<Stop>,
    /// The full text of the last failure, which the log truncates.
    note: Option<String>,
}

fn finished(reply: String) -> PortReply {
    PortReply::Finished {
        reply,
        spend: Spend::default(),
        node: None,
    }
}

impl RunPort for JobPort<'_> {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        let reply = match call.step.id.as_str() {
            ENTER_STEP => {
                let sched = self.sched;
                let job = self.adm.job.clone();
                let verify =
                    move |name: &str, observed: &str| sched.verify_consumed(&job, name, observed);
                match self.host.enter(self.adm, &verify) {
                    Enter::Ready => finished(String::new()),
                    Enter::Failed(why) => PortReply::Failed { reason: why },
                    Enter::Busy { total } => {
                        self.stop = Some(Stop::Busy { total });
                        PortReply::Aborted {
                            reason: "every slot is taken".to_string(),
                        }
                    }
                    Enter::Error(why) => {
                        self.stop = Some(Stop::Error(why.clone()));
                        PortReply::Aborted { reason: why }
                    }
                }
            }
            COLLECT_STEP => match self.host.collect(self.adm) {
                Ok(pairs) => {
                    let map: BTreeMap<String, String> = pairs.into_iter().collect();
                    finished(serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string()))
                }
                Err(why) => PortReply::Failed { reason: why },
            },
            _ => self.host.run_step(self.adm, call),
        };
        if let PortReply::Failed { reason } | PortReply::Refused { reason } = &reply {
            self.note = Some(reason.clone());
        }
        reply
    }
}

/// How a run of jobs ended.
pub enum FanOutEnd {
    /// Every job is terminal. `notes` is attempt id to the failure text of each
    /// attempt this call ran.
    Finished {
        sched: Box<JobScheduler>,
        notes: BTreeMap<String, String>,
    },
    /// Every slot was taken before a job could start.
    Busy { total: usize },
}

/// Run `graph` to its result, or until a slot is not to be had. `identity`
/// names this run in the log (the commit and the workflow). A log that already
/// holds sections resumes: a finished job is not run again, and a job that was
/// in flight is run again as its next attempt.
pub fn run_jobs(
    graph: JobGraph,
    identity: &str,
    log: &mut dyn LogStore,
    host: &mut dyn JobHost,
) -> Result<FanOutEnd, String> {
    let records = log.replay()?;
    let (mut sched, _) = replay(graph, identity, &records)?;
    let mut offset = records.len() as u64;
    let mut notes = BTreeMap::new();
    while sched.result().is_none() {
        let Some(next) = sched.ready().first().cloned() else {
            return Err(
                "jobs are still in flight or unreachable: nothing is ready and there is no result"
                    .to_string(),
            );
        };
        let adm = sched.admit(&next)?;
        let outputs = sched
            .graph()
            .job(&next)
            .map(|j| j.outputs.clone())
            .unwrap_or_default();
        let flow = job_flow(&adm, &outputs);
        let exec_id = section_id(identity, &next, adm.attempt);
        let (ran, port_note, stop) = {
            let mut port = JobPort {
                host: &mut *host,
                adm: &adm,
                sched: &sched,
                stop: None,
                note: None,
            };
            let mut section = SectionLog {
                inner: &mut *log,
                offset,
            };
            let mut prompt = NoPrompt;
            let ran = Driver::new(&flow, &mut prompt, Some(&mut port), &mut section).run(&Start {
                exec_id,
                budget: None,
                strategies: fan_out_strategies(&flow),
            });
            (ran, port.note.take(), port.stop.take())
        };
        host.leave(&adm);
        match ran {
            Ok(report) => {
                let end = job_end(&flow, &report.state)
                    .ok_or_else(|| format!("job '{next}' ended with a step still in flight"))?;
                if let Some(note) = port_note.or(end.note.clone()) {
                    notes.insert(adm.attempt_id.clone(), note);
                }
                sched.report(&next, adm.attempt, report_of(&end))?;
            }
            Err(DriverError::Aborted { reason, .. }) => {
                sched.requeue(&next)?;
                return match stop {
                    Some(Stop::Busy { total }) => Ok(FanOutEnd::Busy { total }),
                    Some(Stop::Error(why)) => Err(why),
                    None => Err(reason),
                };
            }
            Err(other) => return Err(other.to_string()),
        }
        offset = log.replay()?.len() as u64;
    }
    Ok(FanOutEnd::Finished {
        sched: Box::new(sched),
        notes,
    })
}

/// Walk `steps` as one chain of run steps through `port`, over `log`. With
/// `fail_fast` the walk stops at the first step that fails. Returns the
/// reduced state, so a caller reads which steps ran and how they concluded.
pub fn run_commands(
    name: &str,
    steps: &[FlowStep],
    fail_fast: bool,
    port: &mut dyn RunPort,
    log: &mut dyn LogStore,
) -> Result<RunReport, DriverError> {
    if steps.is_empty() {
        return Ok(RunReport {
            state: ExecState::new(),
            ended: Ended::Done { outcome: None },
        });
    }
    let flow = command_flow(name, steps, fail_fast);
    let mut prompt = NoPrompt;
    Driver::new(&flow, &mut prompt, Some(port), log).run(&Start {
        exec_id: name.to_string(),
        budget: None,
        strategies: fan_out_strategies(&flow),
    })
}
