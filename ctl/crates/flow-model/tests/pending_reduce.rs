//! `StepPending`: the record, the fold, the JSON line, an old log, and the
//! refusals. Pure: no port, no file.

use forge_flow_model::event_log::{
    decode_line, encode_line, fold, in_flight, record, reissue, Entry, LogRecord,
};
use forge_flow_model::reduce::{
    reduce, reduce_checked, AttemptKey, Command, Event, ExecState, ReduceError, Verdict,
};
use forge_flow_model::spend::Spend;
use forge_flow_model::types::{Flow, FlowStep, WorktreeAccess};
use std::collections::BTreeMap;

fn step(id: &str, needs: &[&str]) -> FlowStep {
    FlowStep {
        id: id.to_string(),
        prompt: format!("do {id}"),
        needs: needs.iter().map(|s| s.to_string()).collect(),
        ..FlowStep::default()
    }
}

fn flow_of(steps: Vec<FlowStep>) -> Flow {
    Flow {
        format_version: None,
        mode: None,
        name: "t".to_string(),
        steps,
        vendor: None,
        worktree: WorktreeAccess::default(),
        triggers: Vec::new(),
    }
}

/// a, then b and c, then d: a fan-out of two.
fn fan_out() -> Flow {
    flow_of(vec![
        step("a", &[]),
        step("b", &["a"]),
        step("c", &["a"]),
        step("d", &["b", "c"]),
    ])
}

fn sequence() -> Flow {
    let mut a = step("a", &[]);
    a.default = Some("b".to_string());
    flow_of(vec![a, step("b", &[])])
}

fn key(step: &str, attempt: u32) -> AttemptKey {
    AttemptKey {
        exec_id: "x".to_string(),
        step_id: step.to_string(),
        attempt,
    }
}

fn started() -> Event {
    Event::Started {
        exec_id: "x".to_string(),
        budget: None,
        strategies: BTreeMap::new(),
        now: 1,
    }
}

fn finished(step: &str) -> Event {
    Event::StepFinished {
        key: key(step, 1),
        verdict: Verdict::Finished,
        reply: format!("ok {step}"),
        spend: Spend::default(),
        node: None,
        now: 2,
    }
}

fn pending(step: &str, attempt: u32, handle: &str) -> Event {
    Event::StepPending {
        key: key(step, attempt),
        handle: handle.to_string(),
    }
}

#[test]
fn reduce_records_the_handle_on_the_in_flight_step_and_returns_no_command() {
    let flow = sequence();
    let (state, _) = reduce(&flow, ExecState::new(), started());
    let (after, commands) = reduce(&flow, state.clone(), pending("a", 1, "h1"));
    assert!(commands.is_empty());
    assert_eq!(after.handle_of(&key("a", 1)), Some("h1"));
    assert_eq!(after.in_flight, state.in_flight, "the step stays in flight");
    assert!(after.flow.executed.is_empty(), "the step is not concluded");
    assert!(!after.flow.done);
}

#[test]
fn the_handle_leaves_the_state_when_the_step_concludes() {
    let flow = sequence();
    let (state, _) = reduce(&flow, ExecState::new(), started());
    let (state, _) = reduce(&flow, state, pending("a", 1, "h1"));
    let (state, _) = reduce(&flow, state, finished("a"));
    assert!(state.pending.is_empty());
    assert_eq!(state.flow.executed.len(), 1);
}

#[test]
fn a_log_with_a_pending_record_folds_to_the_live_state_and_reissues_with_the_handle() {
    let flow = fan_out();
    let mut log: Vec<LogRecord> = Vec::new();
    let mut live = ExecState::new();
    for event in [
        started(),
        finished("a"),
        pending("b", 1, "hb"),
        pending("c", 1, "hc"),
    ] {
        live = record(&flow, live, &mut log, event);
    }
    assert_eq!(fold(&flow, &log), live);
    assert_eq!(fold(&flow, &log).canonical_json(), live.canonical_json());
    let reissued = reissue(&fold(&flow, &log));
    assert_eq!(reissued.len(), 2);
    assert_eq!(reissued[0].command, Command::RunStep { key: key("b", 1) });
    assert_eq!(reissued[0].handle.as_deref(), Some("hb"));
    assert_eq!(reissued[1].handle.as_deref(), Some("hc"));
    assert_eq!(
        in_flight(&live).len(),
        2,
        "in_flight still names the commands"
    );
}

#[test]
fn a_log_with_no_pending_record_folds_to_the_same_state_as_before() {
    let flow = fan_out();
    let mut log = Vec::new();
    let mut live = ExecState::new();
    for event in [started(), finished("a")] {
        live = record(&flow, live, &mut log, event);
    }
    let folded = fold(&flow, &log);
    assert_eq!(folded, live);
    assert!(folded.pending.is_empty());
    // A state serialised before the field existed still reads.
    let mut value = serde_json::to_value(&folded).unwrap();
    value.as_object_mut().unwrap().remove("pending");
    let old: ExecState = serde_json::from_value(value).unwrap();
    assert_eq!(old, folded);
}

#[test]
fn a_pending_record_round_trips_through_its_json_line() {
    let record = LogRecord {
        seq: 7,
        entry: Entry::Event(pending("b", 2, "batch-9")),
    };
    let line = encode_line(&record);
    assert!(line.contains("\"event\":\"step_pending\""), "{line}");
    assert_eq!(decode_line(&line).unwrap(), record);
    assert_eq!(encode_line(&decode_line(&line).unwrap()), line);
}

#[test]
fn pending_for_a_step_not_in_flight_is_refused_by_name_and_changes_nothing() {
    let flow = sequence();
    let (state, _) = reduce(&flow, ExecState::new(), started());
    let refused = reduce_checked(&flow, state.clone(), pending("b", 1, "h")).unwrap_err();
    assert_eq!(
        refused,
        ReduceError::PendingNotInFlight {
            step_id: "b".to_string()
        }
    );
    assert!(refused.to_string().contains("not in flight"));
    let (after, commands) = reduce(&flow, state.clone(), pending("b", 1, "h"));
    assert_eq!(after, state);
    assert!(commands.is_empty());
}

#[test]
fn pending_with_a_key_that_does_not_match_is_refused_by_name_and_changes_nothing() {
    let flow = sequence();
    let (state, _) = reduce(&flow, ExecState::new(), started());
    let refused = reduce_checked(&flow, state.clone(), pending("a", 2, "h")).unwrap_err();
    assert!(
        matches!(&refused, ReduceError::PendingKeyMismatch { given, in_flight }
            if given.attempt == 2 && in_flight == &vec![key("a", 1)]),
        "{refused:?}"
    );
    assert!(refused.to_string().contains("attempt 2"));
    let (after, _) = reduce(&flow, state.clone(), pending("a", 2, "h"));
    assert_eq!(after, state);
    // A wrong exec id is a different key too.
    let mut other = key("a", 1);
    other.exec_id = "y".to_string();
    let wrong = Event::StepPending {
        key: other,
        handle: "h".to_string(),
    };
    assert!(reduce_checked(&flow, state.clone(), wrong).is_err());
}

#[test]
fn a_valid_pending_goes_through_reduce_checked() {
    let flow = sequence();
    let (state, _) = reduce(&flow, ExecState::new(), started());
    let (after, commands) = reduce_checked(&flow, state, pending("a", 1, "h")).unwrap();
    assert!(commands.is_empty());
    assert_eq!(after.handle_of(&key("a", 1)), Some("h"));
}
