//! The driver over fake ports: done, refused, failed under retry, pending,
//! resume, reissue under the logged key, the lossy-log defeat run, the missing
//! run port, a crash between an effect and the append, and the file log.

use forge_flow::{
    parse_flow_yaml, Driver, DriverError, Ended, FileLog, Flow, LogStore, PortCall, PortReply,
    PromptPort, RunPort, Start,
};
use forge_flow_model::event_log::{fold, Entry, LogRecord};
use forge_flow_model::reduce::{AttemptKey, Command, Event};
use forge_flow_model::spend::Spend;
use forge_flow_model::strategy::Strategy;
use std::collections::{BTreeMap, VecDeque};

const THREE: &str = "name: three
steps:
  - id: s1
    prompt: one
    default: s2
  - id: s2
    prompt: two
    default: s3
  - id: s3
    prompt: three
";

const WITH_RUN: &str = "name: with-run
steps:
  - id: s1
    prompt: one
    default: s2
  - id: s2
    run: echo hi
";

fn flow(yaml: &str) -> Flow {
    parse_flow_yaml(yaml).expect("fixture parses")
}

fn start() -> Start {
    Start {
        exec_id: "exec".to_string(),
        ..Start::default()
    }
}

fn finished(text: &str) -> PortReply {
    PortReply::Finished {
        reply: text.to_string(),
        spend: Spend::default(),
        node: None,
    }
}

/// Counts calls and records keys. A script answers a step's calls in order, and
/// the default answer is `Finished`.
#[derive(Default)]
struct FakePrompt {
    script: BTreeMap<String, VecDeque<PortReply>>,
    calls: Vec<AttemptKey>,
}

impl FakePrompt {
    fn scripted(step: &str, replies: Vec<PortReply>) -> Self {
        let mut fake = FakePrompt::default();
        fake.script.insert(step.to_string(), replies.into());
        fake
    }
    fn calls_for(&self, step: &str) -> Vec<&AttemptKey> {
        self.calls.iter().filter(|k| k.step_id == step).collect()
    }
}

impl PromptPort for FakePrompt {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        self.calls.push(call.key.clone());
        self.script
            .get_mut(&call.key.step_id)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| finished(&format!("done {}", call.key.step_id)))
    }
}

#[derive(Default)]
struct FakeRun {
    calls: Vec<AttemptKey>,
}

impl RunPort for FakeRun {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        self.calls.push(call.key.clone());
        finished(r#"{"success":true,"stdout":"hi"}"#)
    }
}

/// An in-memory log. `fail_on_append` makes that numbered append (from 1) fail,
/// which is what a crash after an effect looks like to the driver.
#[derive(Default)]
struct MemLog {
    records: Vec<LogRecord>,
    appends: usize,
    fail_on_append: Option<usize>,
}

impl LogStore for MemLog {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        Ok(self.records.clone())
    }
    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        self.appends += 1;
        if self.fail_on_append == Some(self.appends) {
            return Err("the process died before the append".to_string());
        }
        self.records.extend_from_slice(records);
        Ok(())
    }
}

/// A log that holds records but replays nothing: the defeat run's store.
#[derive(Default)]
struct LossyLog(MemLog);

impl LogStore for LossyLog {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        Ok(Vec::new())
    }
    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        self.0.append(records)
    }
}

fn finished_steps(log: &[LogRecord]) -> Vec<String> {
    log.iter()
        .filter_map(|r| match &r.entry {
            Entry::Event(Event::StepFinished { key, .. }) => Some(key.step_id.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_three_step_flow_ends_done_with_each_step_issued_once_and_the_fold_equal() {
    let flow = flow(THREE);
    let (mut prompt, mut log) = (FakePrompt::default(), MemLog::default());
    let report = Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap();
    assert_eq!(report.ended, Ended::Done { outcome: None });
    for step in ["s1", "s2", "s3"] {
        assert_eq!(prompt.calls_for(step).len(), 1, "{step}");
    }
    assert_eq!(fold(&flow, &log.records), report.state);
}

#[test]
fn a_refused_reply_ends_the_run_and_is_not_retried_even_under_retry() {
    let flow = flow(THREE);
    let mut prompt = FakePrompt::scripted(
        "s1",
        vec![PortReply::Refused {
            reason: "no".to_string(),
        }],
    );
    let mut log = MemLog::default();
    let start = Start {
        strategies: BTreeMap::from([("s1".to_string(), Strategy::Retry { max_attempts: 3 })]),
        ..start()
    };
    let report = Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start)
        .unwrap();
    assert_eq!(
        report.ended,
        Ended::Refused {
            step: "s1".to_string(),
            reason: "no".to_string()
        }
    );
    assert_eq!(prompt.calls.len(), 1);
}

#[test]
fn a_failed_reply_under_retry_is_issued_again_under_a_distinct_attempt_key() {
    let flow = flow(THREE);
    let mut prompt = FakePrompt::scripted(
        "s1",
        vec![
            PortReply::Failed {
                reason: "x".to_string(),
            },
            PortReply::Failed {
                reason: "y".to_string(),
            },
            finished("ok"),
        ],
    );
    let mut log = MemLog::default();
    let start = Start {
        strategies: BTreeMap::from([("s1".to_string(), Strategy::Retry { max_attempts: 3 })]),
        ..start()
    };
    let report = Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start)
        .unwrap();
    assert_eq!(report.ended, Ended::Done { outcome: None });
    let attempts: Vec<u32> = prompt.calls_for("s1").iter().map(|k| k.attempt).collect();
    assert_eq!(attempts, vec![1, 2, 3]);
}

fn pending() -> PortReply {
    PortReply::Pending {
        handle: "h1".to_string(),
    }
}

#[test]
fn a_pending_reply_ends_the_run_waiting_on_the_step_and_logs_no_finish() {
    let flow = flow(THREE);
    let mut prompt = FakePrompt::scripted("s2", vec![pending()]);
    let mut log = MemLog::default();
    let report = Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap();
    assert!(
        matches!(&report.ended, Ended::Waiting { pending } if pending.len() == 1 && pending[0].step == "s2" && pending[0].handle == "h1"),
        "{:?}",
        report.ended
    );
    assert_eq!(finished_steps(&log.records), vec!["s1".to_string()]);
}

#[test]
fn a_second_driver_skips_a_finished_step_and_reissues_the_in_flight_one_under_its_logged_key() {
    let flow = flow(THREE);
    let mut prompt = FakePrompt::scripted("s2", vec![pending()]);
    let mut log = MemLog::default();
    Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap();
    // The key the log recorded when it issued step two.
    let logged: Vec<&AttemptKey> = log
        .records
        .iter()
        .filter_map(|r| match &r.entry {
            Entry::Command(Command::RunStep { key }) if key.step_id == "s2" => Some(key),
            _ => None,
        })
        .collect();
    assert_eq!(logged.len(), 1);
    let logged = logged[0].clone();

    // Same fake: its call counts carry over, its script is spent.
    let report = Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap();
    assert_eq!(report.ended, Ended::Done { outcome: None });
    assert_eq!(prompt.calls_for("s1").len(), 1, "step one was issued again");
    let s2 = prompt.calls_for("s2");
    assert_eq!(s2.len(), 2, "pending call, then the reissue");
    assert_eq!(s2[1], &logged);
    assert_eq!(s2[0], s2[1]);
    assert_eq!(fold(&flow, &log.records), report.state);
}

#[test]
fn defeat_run_a_log_that_replays_nothing_issues_step_one_a_second_time() {
    let flow = flow(THREE);
    let mut prompt = FakePrompt::scripted("s2", vec![pending()]);
    let mut log = LossyLog::default();
    Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap();
    Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap();
    assert_eq!(prompt.calls_for("s1").len(), 2);
}

#[test]
fn a_host_with_no_run_port_refuses_a_run_step_by_name_and_calls_no_port() {
    let flow = flow(WITH_RUN);
    let (mut prompt, mut log) = (FakePrompt::default(), MemLog::default());
    let report = Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap();
    assert!(
        matches!(&report.ended, Ended::Refused { step, .. } if step == "s2"),
        "{:?}",
        report.ended
    );
    assert!(prompt.calls.is_empty());
    assert!(log.records.is_empty());
}

#[test]
fn a_run_step_goes_to_the_run_port() {
    let flow = flow(WITH_RUN);
    let (mut prompt, mut run, mut log) =
        (FakePrompt::default(), FakeRun::default(), MemLog::default());
    let report = Driver::new(&flow, &mut prompt, Some(&mut run), &mut log)
        .run(&start())
        .unwrap();
    assert_eq!(report.ended, Ended::Done { outcome: None });
    assert_eq!(prompt.calls.len(), 1);
    assert_eq!(run.calls.len(), 1);
}

/// A port that keeps a reply journal keyed by the attempt key, so a reissue
/// adopts the reply instead of doing the work again.
#[derive(Default)]
struct KeyedPrompt {
    journal: BTreeMap<AttemptKey, String>,
    effects: Vec<String>,
}

impl PromptPort for KeyedPrompt {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        if let Some(reply) = self.journal.get(call.key) {
            return finished(reply);
        }
        self.effects.push(call.key.step_id.clone());
        let reply = format!("done {}", call.key.step_id);
        self.journal.insert(call.key.clone(), reply.clone());
        finished(&reply)
    }
}

#[test]
fn a_crash_between_the_effect_and_the_append_is_safe_for_a_port_that_honours_the_key() {
    let flow = flow(THREE);
    let mut prompt = KeyedPrompt::default();
    // Appends: 1 started, 2 step one finished, 3 step two finished (lost).
    let mut log = MemLog {
        fail_on_append: Some(3),
        ..MemLog::default()
    };
    let error = Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap_err();
    assert!(matches!(error, DriverError::Log(_)));
    assert_eq!(prompt.effects, vec!["s1", "s2"]);

    let report = Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap();
    assert_eq!(report.ended, Ended::Done { outcome: None });
    // Step two was reissued under its key and adopted. Nothing ran twice.
    assert_eq!(prompt.effects, vec!["s1", "s2", "s3"]);
    assert_eq!(fold(&flow, &log.records), report.state);
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::path::Path::new(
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
    .join(format!("driver-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("events.jsonl")
}

fn some_records() -> Vec<LogRecord> {
    let flow = flow(THREE);
    let (mut prompt, mut log) = (FakePrompt::default(), MemLog::default());
    Driver::new(&flow, &mut prompt, None, &mut log)
        .run(&start())
        .unwrap();
    log.records
}

#[test]
fn the_file_log_replays_what_was_appended_in_order_after_reopening_and_ignores_a_torn_line() {
    let path = scratch("round-trip");
    let _ = std::fs::remove_file(&path);
    let records = some_records();
    let (head, tail) = records.split_at(3);
    let mut log = FileLog::new(&path);
    assert!(log.replay().unwrap().is_empty());
    log.append(head).unwrap();
    // The same records again are already durable and add nothing.
    log.append(head).unwrap();

    let mut reopened = FileLog::new(&path);
    assert_eq!(reopened.replay().unwrap(), head);

    // A crash mid-line leaves a torn last line.
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"{\"event\":\"step_fin").unwrap();
    drop(file);
    let mut torn = FileLog::new(&path);
    assert_eq!(torn.replay().unwrap(), head);

    // Appending after the torn line is clean.
    torn.append(tail).unwrap();
    let mut last = FileLog::new(&path);
    assert_eq!(last.replay().unwrap(), records);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().lines().count(),
        records.len()
    );
}

#[test]
fn the_file_log_refuses_a_different_record_under_a_seq_it_already_holds() {
    let path = scratch("conflict");
    let _ = std::fs::remove_file(&path);
    let records = some_records();
    let mut log = FileLog::new(&path);
    log.append(&records[..2]).unwrap();
    let mut other = records[1].clone();
    other.entry = Entry::Event(Event::Feedback {
        note: "x".to_string(),
    });
    assert!(log.append(&[other]).is_err());
    assert!(log.append(&records[3..4]).is_err(), "a gap is refused");
}

#[test]
fn the_driver_resumes_over_a_file_log() {
    let flow = flow(THREE);
    let path = scratch("resume");
    let _ = std::fs::remove_file(&path);
    let mut prompt = FakePrompt::scripted("s2", vec![pending()]);
    Driver::new(&flow, &mut prompt, None, &mut FileLog::new(&path))
        .run(&start())
        .unwrap();
    let report = Driver::new(&flow, &mut prompt, None, &mut FileLog::new(&path))
        .run(&start())
        .unwrap();
    assert_eq!(report.ended, Ended::Done { outcome: None });
    assert_eq!(prompt.calls_for("s1").len(), 1);
}
