//! `workctl flow run <file> --once --log <path> --vendor <id>`: run one flow
//! file on the driver, against an event log the caller names.
//!
//! The command registers no flow, starts no execution in the plan store and
//! saves nothing to it. The plan store is read for one thing: the registered
//! vendor. Running the same command again with the same log resumes the run:
//! a finished step is not run again.
//!
//! Refused before any step starts, by step name, with exit 6:
//! * a `wait:` step, because a one-file run has no feature to watch;
//! * a prompt that names `@skill:`, because there is no flow registry to resolve it;
//! * a log that began from a different flow file than the one given.
//!
//! Exit codes: 0 for a flow that ended well, 1 when its last step failed or
//! the log could not be written, 6 when it was refused.
//!
//! The ports and the attempt key. A vendor process and the run executor have no
//! idempotency key, so a crash between the effect and the log append runs that
//! one step again. Everything the log already holds is never run again. See
//! `forge_flow::ports` for which ports can adopt work under a key.

use forge_core::exit::{CommandOutcome, EXIT_FAILED, EXIT_REFUSED};
use forge_core::step::{StepExecutor, StepRequest};
use forge_core::{Database, RegisteredVendor, StepConclusion, StepKind};
use forge_flow::{
    parse_flow_yaml_named, Driver, Ended, FileLog, LogStore, PortCall, PortReply,
    PromptPort, RunPort, Start,
};
use forge_flow::event_log::{Entry, LogRecord};
use forge_flow::reduce::Event;
use forge_flow::spend::Spend;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct OnceArgs {
    pub file: PathBuf,
    pub log: PathBuf,
    pub vendor: String,
    pub timeout: u64,
    pub verbose: bool,
    pub allow_unconfined: bool,
}

/// How an execution id carries the digest of the flow file it began from.
const EXEC_PREFIX: &str = "once-";
const DIGEST_CHARS: usize = 16;

fn exec_id_for(digest: &str) -> String {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{EXEC_PREFIX}{digest}-{nonce:x}-{:x}", std::process::id())
}

/// The digest an execution id carries, if it is one of ours.
fn digest_of(exec_id: &str) -> Option<&str> {
    exec_id
        .strip_prefix(EXEC_PREFIX)?
        .split('-')
        .next()
        .filter(|d| d.len() == DIGEST_CHARS)
}

fn started_exec_id(records: &[LogRecord]) -> Option<&str> {
    records.iter().find_map(|r| match &r.entry {
        Entry::Event(Event::Started { exec_id, .. }) => Some(exec_id.as_str()),
        _ => None,
    })
}

fn refuse(message: String) -> CommandOutcome {
    eprintln!("{message}");
    CommandOutcome::with_code(EXIT_REFUSED)
}

pub fn run_once(db: &Database, args: &OnceArgs) -> CommandOutcome {
    let text = match std::fs::read_to_string(&args.file) {
        Ok(text) => text,
        Err(e) => return refuse(format!("could not read {}: {e}", args.file.display())),
    };
    let flow = match parse_flow_yaml_named(&text, &args.file.display().to_string()) {
        Ok(flow) => flow,
        Err(e) => return refuse(e),
    };
    for step in &flow.steps {
        if step.kind() == StepKind::Wait {
            return refuse(format!(
                "step {}: a wait step needs a feature to watch, and a one-file run has none",
                step.id
            ));
        }
        if step.prompt.contains("@skill:") {
            return refuse(format!(
                "step {}: an @skill: reference needs the flow registry, and a one-file run has none",
                step.id
            ));
        }
    }
    let Some(vendor) = db.vendor_get(&args.vendor).cloned() else {
        return refuse(format!(
            "vendor not found: {}. Run `workctl vendor list`.",
            args.vendor
        ));
    };

    // The log decides whether this is a fresh run or a resume, and a resume
    // must be of the same file.
    let digest: String = forge_ci::fan_out_host::text_digest(&text)
        .chars()
        .take(DIGEST_CHARS)
        .collect();
    let mut log = FileLog::new(&args.log);
    let records = match log.replay() {
        Ok(records) => records,
        Err(e) => {
            eprintln!("{e}");
            return CommandOutcome::failed();
        }
    };
    let exec_id = match started_exec_id(&records) {
        Some(existing) if digest_of(existing) == Some(digest.as_str()) => existing.to_string(),
        Some(_) => {
            return refuse(format!(
                "{} began from a different flow file than {}. No step was run. Use a new --log for the changed file.",
                args.log.display(),
                args.file.display()
            ))
        }
        None => exec_id_for(&digest),
    };

    let mut prompt = VendorPromptPort {
        vendor,
        timeout: args.timeout,
        verbose: args.verbose,
        redact: db.sandbox.env.clone(),
    };
    let mut run = ToolRunPort {
        flowd_socket: db.config().flowd_socket.value.clone(),
        allow_unconfined: args.allow_unconfined,
    };
    let start = Start {
        exec_id: exec_id.clone(),
        ..Start::default()
    };
    let result = Driver::new(&flow, &mut prompt, Some(&mut run), &mut log).run(&start);
    match result {
        Ok(report) => match report.ended {
            Ended::Refused { step, reason } => refuse(format!("step {step}: refused: {reason}")),
            Ended::Halted(reason) => {
                eprintln!("[{exec_id}] halted: {reason:?}");
                CommandOutcome::failed()
            }
            Ended::StepLimit { max } => {
                eprintln!("[{exec_id}] stopped at the step limit of {max}");
                CommandOutcome::failed()
            }
            waiting @ Ended::Waiting { .. } => {
                eprintln!("[{exec_id}] {}", crate::drive::refuse_waiting(&waiting));
                CommandOutcome::failed()
            }
            Ended::Done { .. } => {
                let last = report.state.flow.executed.last();
                let failed = last.is_some_and(|step| {
                    matches!(
                        step.conclusion,
                        StepConclusion::Failure
                            | StepConclusion::TimedOut
                            | StepConclusion::Cancelled
                            | StepConclusion::Interrupted
                    )
                });
                if let (true, Some(step)) = (failed, last) {
                    eprintln!(
                        "[{exec_id}] step {} ended {:?}: {}",
                        step.step_id,
                        step.conclusion,
                        crate::first_line(&step.response, 200)
                    );
                    return CommandOutcome::with_code(EXIT_FAILED);
                }
                println!(
                    "[{exec_id}] done after {} step(s)",
                    report.state.flow.executed.len()
                );
                CommandOutcome::ok()
            }
        },
        Err(error) => {
            eprintln!("[{exec_id}] {error}");
            CommandOutcome::failed()
        }
    }
}

/// The vendor CLI as the prompt port. It cannot adopt work under an attempt
/// key: a vendor process that was killed leaves an unknown outcome, and the
/// reissue starts it again.
struct VendorPromptPort {
    vendor: RegisteredVendor,
    timeout: u64,
    verbose: bool,
    redact: Vec<String>,
}

impl PromptPort for VendorPromptPort {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        println!(
            "\n=== [{}] step {} (attempt {}) ===",
            call.key.exec_id, call.key.step_id, call.key.attempt
        );
        if self.verbose {
            println!("--- prompt ---\n{}", call.prompt);
        }
        let opts = forge_agent::InvokeOptions {
            timeout: Duration::from_secs(self.timeout),
            cwd: None,
            sandbox: None,
        };
        let run = match forge_agent::invoke(&self.vendor, call.prompt, &opts) {
            Ok(run) => run,
            Err(reason) => return PortReply::Failed { reason },
        };
        if run.timed_out {
            return PortReply::Failed {
                reason: format!(
                    "vendor {} timed out after {}s and was killed",
                    self.vendor.id, self.timeout
                ),
            };
        }
        if run.reply.trim().is_empty() {
            return PortReply::Failed {
                reason: "empty reply".to_string(),
            };
        }
        let reply = crate::redact_secrets(&run.reply, &self.redact);
        println!("reply ({:.1}s): {}", run.duration.as_secs_f64(), crate::first_line(&reply, 100));
        PortReply::Finished {
            reply,
            spend: Spend {
                tokens: run.tokens_used.unwrap_or(0),
                usd: run.cost_usd.unwrap_or(0.0),
            },
            node: None,
        }
    }
}

/// The run executor as the run port. In this command it keeps no record of
/// its own, so it cannot adopt work under an attempt key either.
struct ToolRunPort {
    flowd_socket: PathBuf,
    allow_unconfined: bool,
}

impl RunPort for ToolRunPort {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        println!("\n=== [{}] step {} (run) ===", call.key.exec_id, call.key.step_id);
        let socket: &Path = &self.flowd_socket;
        let request = StepRequest::new(call.step)
            .with_flowd_socket(socket)
            .allow_unconfined(self.allow_unconfined);
        let outcome = match forge_ci::exec::RunExecutor.execute(&request) {
            Ok(outcome) => outcome,
            Err(reason) => return PortReply::Failed { reason },
        };
        let reply = match serde_json::to_string(&outcome.value) {
            Ok(reply) => reply,
            Err(e) => {
                return PortReply::Failed {
                    reason: format!("its outcome would not serialise: {e}"),
                }
            }
        };
        let refusal = outcome
            .value
            .get("stderr")
            .and_then(|s| s.as_str())
            .filter(|s| forge_ci::exec::is_unconfined_refusal(s));
        if let Some(reason) = refusal {
            return PortReply::Refused {
                reason: reason.to_string(),
            };
        }
        println!("outcome: {}", crate::first_line(&reply, 100));
        PortReply::Finished {
            reply,
            spend: Spend::default(),
            node: None,
        }
    }
}
