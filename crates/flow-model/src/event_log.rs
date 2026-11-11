//! The event log as a pure value.
//!
//! An execution's record is an append-only list of [`LogRecord`]s. State is a
//! fold of its events through [`crate::reduce::reduce`]. Commands are recorded
//! too, for audit, but a fold ignores them: reduce derives them again from the
//! events, so a log cut after an event and before its commands still replays.
//!
//! One record is one line of JSON, the format `events.jsonl` holds (see
//! `docs/technical/store-formats.md`). This module only encodes and decodes
//! lines. Holding them in a file is a host's job.

use crate::reduce::{reduce, Command, Event, ExecState, Verdict};
use crate::types::Flow;
use serde_json::{json, Value};

/// What a record holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Event(Event),
    Command(Command),
}

/// One line of the log. `seq` rises by one from 0 and is the line's position.
#[derive(Debug, Clone, PartialEq)]
pub struct LogRecord {
    pub seq: u64,
    pub entry: Entry,
}

/// Why a line could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogError {
    /// The line is not a JSON object of the expected shape.
    Malformed(String),
    /// The line names an event this build does not know.
    UnknownEvent(String),
    /// The line names a command this build does not know.
    UnknownCommand(String),
}

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogError::Malformed(why) => write!(f, "malformed log line: {why}"),
            LogError::UnknownEvent(name) => write!(f, "unknown event `{name}` in log line"),
            LogError::UnknownCommand(name) => write!(f, "unknown command `{name}` in log line"),
        }
    }
}

impl std::error::Error for LogError {}

const EVENT_NAMES: &[&str] = &[
    "started",
    "step_finished",
    "timer",
    "child_finished",
    "feedback",
    "judged",
    "step_pending",
];
const COMMAND_NAMES: &[&str] = &[
    "run_step",
    "kill",
    "start_child",
    "set_timer",
    "halt",
    "done",
];

/// The record as one line of JSON, with no newline.
pub fn encode_line(record: &LogRecord) -> String {
    let mut value = match &record.entry {
        Entry::Event(e) => serde_json::to_value(e),
        Entry::Command(c) => serde_json::to_value(c),
    }
    .expect("log entries serialise");
    value
        .as_object_mut()
        .expect("log entries are objects")
        .insert("seq".to_string(), json!(record.seq));
    value.to_string()
}

/// The record a line holds. An unknown event or command name is refused by
/// name, so a log written by a newer build is never half-read.
pub fn decode_line(line: &str) -> Result<LogRecord, LogError> {
    let value: Value =
        serde_json::from_str(line).map_err(|e| LogError::Malformed(e.to_string()))?;
    let object = value
        .as_object()
        .ok_or_else(|| LogError::Malformed("not a JSON object".to_string()))?;
    let seq = object
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or_else(|| LogError::Malformed("missing `seq`".to_string()))?;
    let name_of = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_string);
    let entry = if let Some(name) = name_of("event") {
        if !EVENT_NAMES.contains(&name.as_str()) {
            return Err(LogError::UnknownEvent(name));
        }
        Entry::Event(
            serde_json::from_value(value.clone())
                .map_err(|e| LogError::Malformed(format!("event `{name}`: {e}")))?,
        )
    } else if let Some(name) = name_of("command") {
        if !COMMAND_NAMES.contains(&name.as_str()) {
            return Err(LogError::UnknownCommand(name));
        }
        Entry::Command(
            serde_json::from_value(value.clone())
                .map_err(|e| LogError::Malformed(format!("command `{name}`: {e}")))?,
        )
    } else {
        return Err(LogError::Malformed(
            "neither `event` nor `command`".to_string(),
        ));
    };
    Ok(LogRecord { seq, entry })
}

/// One answered command, as the log holds it: the whole reply, with no cap.
///
/// `ExecState::flow.executed[].response` is cut to `MAX_PERSISTED_STEP_RESPONSE_CHARS`. The reply in the
/// `StepFinished` event is not, so a host that needs a step's whole reply reads it here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepReply {
    pub step_id: String,
    pub attempt: u32,
    pub verdict: Verdict,
    pub reply: String,
}

/// Every answered command of a log, in order, with its whole reply. A retried step appears once per attempt.
pub fn step_replies(log: &[LogRecord]) -> Vec<StepReply> {
    log.iter()
        .filter_map(|record| match &record.entry {
            Entry::Event(Event::StepFinished {
                key,
                verdict,
                reply,
                ..
            }) => Some(StepReply {
                step_id: key.step_id.clone(),
                attempt: key.attempt,
                verdict: *verdict,
                reply: reply.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// The state a log describes: its events, in order, through [`reduce`].
pub fn fold(flow: &Flow, log: &[LogRecord]) -> ExecState {
    let mut state = ExecState::new();
    for record in log {
        // fold-anchor
        if let Entry::Event(event) = &record.entry {
            state = reduce(flow, state, event.clone()).0;
        }
    }
    state
}

/// Every issued command with no reply, with the attempt key its first issue
/// carried. After a restart these are what a host reissues.
pub fn in_flight(state: &ExecState) -> Vec<Command> {
    state
        .in_flight
        .iter()
        .map(|key| Command::RunStep { key: key.clone() })
        .collect()
}

/// A command to issue again after a restart, with the handle its port recorded
/// when it answered pending. `handle` is `None` for work whose port never
/// answered, and the port then finds the work by the attempt key alone.
#[derive(Debug, Clone, PartialEq)]
pub struct Reissue {
    pub command: Command,
    pub handle: Option<String>,
}

/// [`in_flight`] with each command's recorded handle.
pub fn reissue(state: &ExecState) -> Vec<Reissue> {
    state
        .in_flight
        .iter()
        .map(|key| Reissue {
            command: Command::RunStep { key: key.clone() },
            handle: state.handle_of(key).map(str::to_string),
        })
        .collect()
}

/// Reduce `event` and append the records it produced: the event, then each
/// command it issued. Returns the new state.
pub fn record(flow: &Flow, state: ExecState, log: &mut Vec<LogRecord>, event: Event) -> ExecState {
    let (state, commands) = reduce(flow, state, event.clone());
    let first = log.len() as u64;
    log.push(LogRecord {
        seq: first,
        entry: Entry::Event(event),
    });
    for (offset, command) in commands.into_iter().enumerate() {
        log.push(LogRecord {
            seq: first + 1 + offset as u64,
            entry: Entry::Command(command),
        });
    }
    state
}

/// The commands a log's last event issued, read back from its records: the
/// commands after the final event.
pub fn trailing_commands(log: &[LogRecord]) -> Vec<Command> {
    let start = log
        .iter()
        .rposition(|r| matches!(r.entry, Entry::Event(_)))
        .map_or(0, |i| i + 1);
    log[start..]
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::Command(c) => Some(c.clone()),
            Entry::Event(_) => None,
        })
        .collect()
}
