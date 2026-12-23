//! A port answers `Pending`, the driver logs it and waits, and a later driver
//! over the same file adopts the work. The start count is the measure: outside
//! work is started once however many times the driver is built.

use forge_flow::{
    parse_flow_yaml, Driver, DriverError, Ended, FileLog, Flow, LogStore, PortCall, PortReply,
    PromptPort, Start,
};
use forge_flow_model::event_log::{decode_line, Entry, LogRecord};
use forge_flow_model::reduce::{AttemptKey, Event};
use forge_flow_model::spend::{Budget, Spend};
use forge_flow_model::strategy::Strategy;
use forge_flow_model::types::HaltReason;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;

const ROUTED: &str = "name: routed
steps:
  - id: s1
    prompt: one
    default: s2
  - id: s2
    prompt: two
    expect: json
    branches:
      - condition: .ok == true
        goto: good
      - condition: .ok == false
        goto: bad
  - id: good
    prompt: g
  - id: bad
    prompt: b
";

const FAN: &str = "name: fan
steps:
  - id: a
    prompt: a
  - id: b
    needs: a
    prompt: b
  - id: c
    needs: a
    prompt: c
";

fn flow(yaml: &str) -> Flow {
    parse_flow_yaml(yaml).expect("fixture parses")
}

/// Outside work, shared by every port built over one table: what a vendor's
/// batch service keeps.
#[derive(Default)]
struct Table {
    works: Vec<Work>,
    starts: u32,
    calls: Vec<(AttemptKey, Option<String>)>,
}

struct Work {
    key: AttemptKey,
    handle: String,
    outcome: Option<PortReply>,
}

type Shared = Rc<RefCell<Table>>;

fn end_work(table: &Shared, step: &str, reply: PortReply) {
    let mut table = table.borrow_mut();
    let work = table
        .works
        .iter_mut()
        .rev()
        .find(|w| w.key.step_id == step)
        .expect("work was started");
    work.outcome = Some(reply);
}

fn ok(text: &str, tokens: u64) -> PortReply {
    PortReply::Finished {
        reply: text.to_string(),
        spend: Spend { tokens, usd: 0.0 },
        node: None,
    }
}

/// Starts outside work for the steps in `outside`, and answers every other
/// step at once. An adopting port finds work by the attempt key, and checks the
/// handle when it is given one. A port that does not adopt ignores both.
struct Port {
    table: Shared,
    outside: Vec<&'static str>,
    adopt: bool,
    tokens: BTreeMap<&'static str, u64>,
}

impl Port {
    fn new(table: &Shared, outside: &[&'static str]) -> Self {
        Port {
            table: table.clone(),
            outside: outside.to_vec(),
            adopt: true,
            tokens: BTreeMap::new(),
        }
    }
    fn ignoring(mut self) -> Self {
        self.adopt = false;
        self
    }
    fn spending(mut self, step: &'static str, tokens: u64) -> Self {
        self.tokens.insert(step, tokens);
        self
    }
}

impl PromptPort for Port {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        let mut table = self.table.borrow_mut();
        table
            .calls
            .push((call.key.clone(), call.handle.map(str::to_string)));
        let step = call.key.step_id.as_str();
        if !self.outside.contains(&step) {
            let tokens = self.tokens.get(step).copied().unwrap_or(10);
            return ok(&format!("done {step}"), tokens);
        }
        if self.adopt {
            if let Some(handle) = call.handle {
                assert!(
                    table.works.iter().any(|w| w.handle == handle),
                    "handle {handle} names no work"
                );
            }
            if let Some(work) = table.works.iter().find(|w| &w.key == call.key) {
                return work.outcome.clone().unwrap_or(PortReply::Pending {
                    handle: work.handle.clone(),
                });
            }
        }
        table.starts += 1;
        let handle = format!("work-{}", table.starts);
        table.works.push(Work {
            key: call.key.clone(),
            handle: handle.clone(),
            outcome: None,
        });
        PortReply::Pending { handle }
    }
}

fn log_path(name: &str) -> PathBuf {
    let dir = PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("pending_adopt");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

fn start() -> Start {
    Start {
        exec_id: "exec".to_string(),
        ..Start::default()
    }
}

fn run_with(flow: &Flow, port: &mut Port, path: &PathBuf, start: &Start) -> Ended {
    let mut log = FileLog::new(path);
    Driver::new(flow, port, None, &mut log)
        .run(start)
        .expect("the run ends in a conclusion")
        .ended
}

fn waiting_on(ended: &Ended) -> Vec<(String, String)> {
    match ended {
        Ended::Waiting { pending } => pending
            .iter()
            .map(|p| (p.step.clone(), p.handle.clone()))
            .collect(),
        other => panic!("expected Waiting, got {other:?}"),
    }
}

fn events(path: &PathBuf) -> Vec<Event> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|l| match decode_line(l).unwrap().entry {
            Entry::Event(e) => Some(e),
            Entry::Command(_) => None,
        })
        .collect()
}

fn calls_for(table: &Shared, step: &str) -> Vec<(AttemptKey, Option<String>)> {
    table
        .borrow()
        .calls
        .iter()
        .filter(|(k, _)| k.step_id == step)
        .cloned()
        .collect()
}

#[test]
fn the_driver_logs_the_pending_step_and_returns_waiting() {
    let flow = flow(ROUTED);
    let path = log_path("waiting");
    let table = Shared::default();
    let mut port = Port::new(&table, &["s2"]);
    let ended = run_with(&flow, &mut port, &path, &start());
    assert_eq!(
        waiting_on(&ended),
        vec![("s2".to_string(), "work-1".to_string())]
    );
    assert_eq!(table.borrow().starts, 1);
    let pendings: Vec<_> = events(&path)
        .into_iter()
        .filter(|e| matches!(e, Event::StepPending { .. }))
        .collect();
    assert_eq!(pendings.len(), 1);
    assert!(matches!(&pendings[0], Event::StepPending { key, handle }
        if key.step_id == "s2" && key.attempt == 1 && handle == "work-1"));
}

#[test]
fn a_second_driver_adopts_the_handle_and_the_flow_routes_on_the_reply() {
    let flow = flow(ROUTED);
    let path = log_path("adopt");
    let table = Shared::default();
    run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &start());
    let original = calls_for(&table, "s2")[0].0.clone();

    // A fresh port over the same outside-work table: still running.
    let ended = run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &start());
    assert_eq!(waiting_on(&ended).len(), 1);
    let second = calls_for(&table, "s2");
    assert_eq!(second.len(), 2);
    assert_eq!(second[1], (original.clone(), Some("work-1".to_string())));
    assert_eq!(table.borrow().starts, 1);
    let pendings = events(&path)
        .into_iter()
        .filter(|e| matches!(e, Event::StepPending { .. }))
        .count();
    assert_eq!(pendings, 1, "the same handle is not logged again");

    // The outside work ends. The reply routes the flow.
    end_work(&table, "s2", ok(r#"{"ok": false}"#, 5));
    let ended = run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &start());
    assert_eq!(ended, Ended::Done { outcome: None });
    assert_eq!(table.borrow().starts, 1);
    assert_eq!(calls_for(&table, "bad").len(), 1, "routed to bad");
    assert!(calls_for(&table, "good").is_empty());
    assert_eq!(
        calls_for(&table, "s1").len(),
        1,
        "a finished step is not reissued"
    );
}

/// A store that dies on the append that would hold `StepPending`.
struct CutLog(FileLog);

impl LogStore for CutLog {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        self.0.replay()
    }
    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        if records
            .iter()
            .any(|r| matches!(r.entry, Entry::Event(Event::StepPending { .. })))
        {
            return Err("the process died before the append".to_string());
        }
        self.0.append(records)
    }
}

#[test]
fn a_log_cut_before_the_pending_append_reissues_with_the_key_and_no_handle() {
    let flow = flow(ROUTED);
    let path = log_path("cut");
    let table = Shared::default();
    let mut port = Port::new(&table, &["s2"]);
    let mut cut = CutLog(FileLog::new(&path));
    let error = Driver::new(&flow, &mut port, None, &mut cut)
        .run(&start())
        .unwrap_err();
    assert!(matches!(error, DriverError::Log(_)), "{error}");
    assert_eq!(table.borrow().starts, 1);
    assert!(!events(&path)
        .iter()
        .any(|e| matches!(e, Event::StepPending { .. })));
    let original = calls_for(&table, "s2")[0].0.clone();

    end_work(&table, "s2", ok(r#"{"ok": true}"#, 5));
    let ended = run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &start());
    assert_eq!(ended, Ended::Done { outcome: None });
    let calls = calls_for(&table, "s2");
    assert_eq!(calls[1], (original, None), "the key, and no handle");
    assert_eq!(table.borrow().starts, 1);
    assert_eq!(calls_for(&table, "good").len(), 1);
}

fn retrying() -> Start {
    Start {
        strategies: BTreeMap::from([("s2".to_string(), Strategy::Retry { max_attempts: 3 })]),
        ..start()
    }
}

#[test]
fn a_pending_step_that_returns_refused_concludes_refused_and_is_not_retried() {
    let flow = flow(ROUTED);
    let path = log_path("refused");
    let table = Shared::default();
    run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &retrying());
    end_work(
        &table,
        "s2",
        PortReply::Refused {
            reason: "declined".to_string(),
        },
    );
    let ended = run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &retrying());
    assert!(
        matches!(&ended, Ended::Refused { step, reason } if step == "s2" && reason == "declined"),
        "{ended:?}"
    );
    assert_eq!(calls_for(&table, "s2").len(), 2, "no retry call");
    assert_eq!(table.borrow().starts, 1);
}

#[test]
fn a_pending_step_that_returns_failed_is_retried_under_a_new_key_and_may_start_new_work() {
    let flow = flow(ROUTED);
    let path = log_path("failed");
    let table = Shared::default();
    run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &retrying());
    end_work(
        &table,
        "s2",
        PortReply::Failed {
            reason: "batch errored".to_string(),
        },
    );
    let ended = run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &retrying());
    assert_eq!(
        waiting_on(&ended),
        vec![("s2".to_string(), "work-2".to_string())]
    );
    let calls = calls_for(&table, "s2");
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1].0.attempt, 1);
    assert_eq!(
        calls[2],
        (
            AttemptKey {
                attempt: 2,
                ..calls[1].0.clone()
            },
            None
        )
    );
    assert_eq!(table.borrow().starts, 2, "new work under the new key");
}

#[test]
fn spend_for_a_step_that_was_pending_is_recorded_once_across_resumes() {
    let flow = flow(ROUTED);
    let path = log_path("spend");
    let table = Shared::default();
    for _ in 0..3 {
        run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &start());
    }
    end_work(&table, "s2", ok(r#"{"ok": true}"#, 50));
    let mut log = FileLog::new(&path);
    let mut port = Port::new(&table, &["s2"]);
    let report = Driver::new(&flow, &mut port, None, &mut log)
        .run(&start())
        .unwrap();
    assert_eq!(report.ended, Ended::Done { outcome: None });
    // s1 10, s2 50, good 10.
    assert_eq!(report.state.spend.tokens, 70);
    assert_eq!(table.borrow().starts, 1);
}

#[test]
fn a_resume_with_an_exhausted_budget_halts_before_the_port_is_called() {
    let flow = flow(FAN);
    let path = log_path("budget");
    let table = Shared::default();
    let start = Start {
        budget: Some(Budget {
            max_tokens: Some(100),
            max_usd: None,
        }),
        ..start()
    };
    // b starts outside work. c runs at once and spends the rest of the budget.
    let ended = run_with(
        &flow,
        &mut Port::new(&table, &["b"]).spending("c", 100),
        &path,
        &start,
    );
    assert_eq!(waiting_on(&ended).len(), 1);
    let before = table.borrow().calls.len();
    let ended = run_with(&flow, &mut Port::new(&table, &["b"]), &path, &start);
    assert_eq!(ended, Ended::Halted(HaltReason::BudgetExhausted));
    assert_eq!(table.borrow().calls.len(), before, "no port was called");
}

#[test]
fn in_a_fan_out_the_driver_finishes_the_runnable_step_before_it_waits() {
    let flow = flow(FAN);
    let path = log_path("fan");
    let table = Shared::default();
    let ended = run_with(&flow, &mut Port::new(&table, &["b"]), &path, &start());
    assert_eq!(
        waiting_on(&ended),
        vec![("b".to_string(), "work-1".to_string())]
    );
    // b sorts before c, and still c was finished before the driver waited.
    let order: Vec<String> = table
        .borrow()
        .calls
        .iter()
        .map(|(k, _)| k.step_id.clone())
        .collect();
    assert_eq!(order, vec!["a", "b", "c"]);
    let finished: Vec<String> = events(&path)
        .into_iter()
        .filter_map(|e| match e {
            Event::StepFinished { key, .. } => Some(key.step_id),
            _ => None,
        })
        .collect();
    assert_eq!(finished, vec!["a", "c"]);
    assert_eq!(table.borrow().starts, 1);

    end_work(&table, "b", ok("b done", 1));
    let ended = run_with(&flow, &mut Port::new(&table, &["b"]), &path, &start());
    assert_eq!(ended, Ended::Done { outcome: None });
    assert_eq!(calls_for(&table, "c").len(), 1, "c is not run again");
}

#[test]
fn a_port_that_ignores_the_handle_starts_work_twice() {
    let flow = flow(ROUTED);
    let path = log_path("defeat");
    let table = Shared::default();
    run_with(&flow, &mut Port::new(&table, &["s2"]), &path, &start());
    assert_eq!(table.borrow().starts, 1);
    run_with(
        &flow,
        &mut Port::new(&table, &["s2"]).ignoring(),
        &path,
        &start(),
    );
    assert_eq!(
        table.borrow().starts,
        2,
        "the counter sees the double start"
    );
}

/// Logs a sending record before it starts work, checks the record is already
/// in the file, then starts the work. With `sending` off it skips the record
/// (the defeat run). It finds work it started only by a logged handle, as a
/// port whose work is named by the provider's reply must.
struct SendingPort {
    path: PathBuf,
    starts: Rc<RefCell<u32>>,
    sending: bool,
}

impl PromptPort for SendingPort {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        if let Some(handle) = call.handle {
            assert_eq!(
                handle, "sending-1",
                "the reissue carries the sending record"
            );
            return ok("adopted", 1);
        }
        if self.sending {
            assert_eq!(call.log_sending("sending-1"), Ok(true));
            let durable = std::fs::read_to_string(&self.path).unwrap();
            assert!(
                durable.contains("sending-1"),
                "the record is durable before the work starts"
            );
        }
        *self.starts.borrow_mut() += 1;
        PortReply::Pending {
            handle: format!("work-{}", self.starts.borrow()),
        }
    }
}

/// A file log that dies when the work's own handle is appended: the host
/// crashed after the work started and before its `StepPending`.
struct DiesAtWork(FileLog);

impl LogStore for DiesAtWork {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        self.0.replay()
    }
    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        if records.iter().any(|r| {
            matches!(&r.entry, Entry::Event(Event::StepPending { handle, .. }) if handle.starts_with("work-"))
        }) {
            return Err("the host died".to_string());
        }
        self.0.append(records)
    }
}

/// The work's start count and the `StepPending` handles the log holds.
fn crash_after_start(sending: bool) -> (u32, Vec<String>) {
    let flow = flow("name: one\nsteps:\n  - id: s1\n    prompt: one\n");
    let path = log_path(if sending { "sending" } else { "no-sending" });
    let starts = Rc::new(RefCell::new(0));
    let port = || SendingPort {
        path: path.clone(),
        starts: starts.clone(),
        sending,
    };
    let mut log = DiesAtWork(FileLog::new(&path));
    let err = Driver::new(&flow, &mut port(), None, &mut log)
        .run(&start())
        .expect_err("the host dies at the append");
    assert!(matches!(err, DriverError::Log(_)), "{err:?}");
    let mut log = FileLog::new(&path);
    let _ = Driver::new(&flow, &mut port(), None, &mut log)
        .run(&start())
        .expect("the next run replays");
    let handles = events(&path)
        .into_iter()
        .filter_map(|e| match e {
            Event::StepPending { handle, .. } => Some(handle),
            _ => None,
        })
        .collect();
    let n = *starts.borrow();
    (n, handles)
}

#[test]
fn a_sending_record_is_durable_before_the_work_and_the_reissue_carries_it() {
    let (starts, handles) = crash_after_start(true);
    assert_eq!(starts, 1, "the work is started once");
    assert_eq!(handles, ["sending-1"]);
}

/// Defeat run: with no sending record the reissue has no handle and starts
/// the work again.
#[test]
fn defeat_run_without_a_sending_record_the_work_starts_twice() {
    assert_eq!(crash_after_start(false).0, 2);
}

/// A sending record the store cannot make durable ends the run as a log
/// error, whatever the port answered.
#[test]
fn a_sending_record_that_fails_to_append_ends_the_run_as_a_log_error() {
    struct Refuses;
    impl LogStore for Refuses {
        fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
            Ok(Vec::new())
        }
        fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
            if records
                .iter()
                .any(|r| matches!(r.entry, Entry::Event(Event::StepPending { .. })))
            {
                return Err("disk full".to_string());
            }
            Ok(())
        }
    }
    struct Ignores;
    impl PromptPort for Ignores {
        fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
            assert!(call.log_sending("sending-1").is_err());
            ok("went ahead anyway", 1)
        }
    }
    let flow = flow("name: one\nsteps:\n  - id: s1\n    prompt: one\n");
    let err = Driver::new(&flow, &mut Ignores, None, &mut Refuses)
        .run(&start())
        .expect_err("the failed append ends the run");
    assert_eq!(err, DriverError::Log("disk full".to_string()));
}
