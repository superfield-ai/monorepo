//! Tests of the event log: the line format, the fold, and `in_flight`.

use crate::event_log::{
    decode_line, encode_line, fold, in_flight, step_replies, Entry, LogError, LogRecord,
};
use crate::reduce::{AttemptKey, Command, Event, ExecState, Verdict};
use crate::reduce_tests::{needing, routed, scheduled, step, waiting, Run};
use crate::spend::{Budget, Spend};
use crate::strategy::Strategy;
use crate::types::{Flow, HaltReason};
use std::collections::BTreeMap;

fn key(step: &str, attempt: u32) -> AttemptKey {
    AttemptKey {
        exec_id: "x1".to_string(),
        step_id: step.to_string(),
        attempt,
    }
}

fn every_event() -> Vec<Event> {
    vec![
        Event::Started {
            exec_id: "x1".to_string(),
            budget: Some(Budget {
                max_tokens: Some(10),
                max_usd: Some(0.1),
            }),
            strategies: BTreeMap::from([
                ("a".to_string(), Strategy::Once),
                ("b".to_string(), Strategy::Retry { max_attempts: 3 }),
                ("c".to_string(), Strategy::FanOut),
                ("d".to_string(), Strategy::WaitUntil),
            ]),
            now: 7,
        },
        Event::StepFinished {
            key: key("a", 2),
            verdict: Verdict::Refused,
            reply: "line\nbreak \"quoted\" \u{e9}".to_string(),
            spend: Spend {
                tokens: 3,
                usd: 0.1 + 0.2,
            },
            node: Some("n1".to_string()),
            now: 9,
        },
        Event::Timer {
            key: key("w", 1),
            now: 3,
        },
        Event::ChildFinished {
            key: key("a", 1),
            outcome: "ok".to_string(),
        },
        Event::Feedback {
            note: "good".to_string(),
        },
    ]
}

fn every_command() -> Vec<Command> {
    vec![
        Command::RunStep { key: key("a", 1) },
        Command::Kill { key: key("a", 1) },
        Command::StartChild {
            key: key("a", 1),
            flow_id: "child".to_string(),
        },
        Command::SetTimer {
            key: key("w", 1),
            minutes: 30,
        },
        Command::Halt {
            reason: HaltReason::BudgetExhausted,
        },
        Command::Halt {
            reason: HaltReason::JudgedStalled {
                reason: "spinning".to_string(),
            },
        },
        Command::Done {
            outcome: Some("fix-max-visits".to_string()),
        },
        Command::Done { outcome: None },
    ]
}

mod event_log {
    use super::*;

    mod lines {
        use super::*;

        #[test]
        fn every_event_survives_a_line() {
            for (seq, event) in every_event().into_iter().enumerate() {
                let record = LogRecord {
                    seq: seq as u64,
                    entry: Entry::Event(event),
                };
                let line = encode_line(&record);
                assert!(!line.contains('\n'), "one record is one line: {line}");
                assert_eq!(decode_line(&line), Ok(record));
            }
        }

        #[test]
        fn every_command_survives_a_line() {
            for (seq, command) in every_command().into_iter().enumerate() {
                let record = LogRecord {
                    seq: seq as u64,
                    entry: Entry::Command(command),
                };
                let line = encode_line(&record);
                assert!(!line.contains('\n'), "one record is one line: {line}");
                assert_eq!(decode_line(&line), Ok(record));
            }
        }

        #[test]
        fn an_unknown_event_is_refused_by_name() {
            let line = r#"{"seq":0,"event":"teleported","key":null}"#;
            assert_eq!(
                decode_line(line),
                Err(LogError::UnknownEvent("teleported".to_string()))
            );
            assert!(decode_line(line)
                .unwrap_err()
                .to_string()
                .contains("teleported"));
        }

        #[test]
        fn an_unknown_command_is_refused_by_name() {
            let line = r#"{"seq":1,"command":"detonate"}"#;
            assert_eq!(
                decode_line(line),
                Err(LogError::UnknownCommand("detonate".to_string()))
            );
        }

        #[test]
        fn a_line_that_is_not_a_record_is_malformed() {
            for line in ["", "[]", r#"{"event":"timer"}"#, r#"{"seq":0}"#, "{"] {
                assert!(
                    matches!(decode_line(line), Err(LogError::Malformed(_))),
                    "{line}"
                );
            }
        }
    }

    mod in_flight {
        use super::*;

        #[test]
        fn a_cut_log_returns_the_unanswered_command_under_its_first_key() {
            let (mut run, first) = Run::start(scheduled());
            let issued = first[0].clone();
            run.finish("a", "ok");
            // Cut after the issue of b and c, with no reply to either.
            let before_b = run.log.clone();
            let state = fold(&run.flow, &before_b);
            let pending = in_flight(&state);
            assert_eq!(
                pending,
                [
                    Command::RunStep { key: key("b", 1) },
                    Command::RunStep { key: key("c", 1) }
                ]
            );
            // A log that ends on the first issue returns it with its key.
            let one = fold(&run.flow, &run.log[..1]);
            assert_eq!(in_flight(&one), [issued]);
        }

        #[test]
        fn a_replayed_log_is_reissued_under_the_original_key() {
            let strategies =
                BTreeMap::from([("a".to_string(), Strategy::Retry { max_attempts: 3 })]);
            let (mut run, _) = Run::start_with(
                crate::reduce_tests::flow_of(vec![step("a")]),
                None,
                strategies,
            );
            run.answer("a", Verdict::Failed, "boom");
            let lines: Vec<String> = run.log.iter().map(encode_line).collect();
            let restored: Vec<LogRecord> = lines.iter().map(|l| decode_line(l).unwrap()).collect();
            let state = fold(&run.flow, &restored);
            assert_eq!(in_flight(&state), [Command::RunStep { key: key("a", 2) }]);
        }

        #[test]
        fn an_answered_command_is_no_longer_in_flight() {
            let (mut run, _) = Run::start(crate::reduce_tests::flow_of(vec![step("a")]));
            run.finish("a", "ok");
            assert!(in_flight(&fold(&run.flow, &run.log)).is_empty());
        }
    }
}

/// xorshift64: a seeded generator with no dependency, so a failure replays.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const REPLIES: &[&str] = &[
    r#"{"ok": true}"#,
    r#"{"ok": false}"#,
    r#"{"success": true}"#,
    r#"{"success": false}"#,
    "plain text",
    "not json {",
];

fn fixed_flows() -> Vec<Flow> {
    let mut looping = routed();
    for s in looping.steps.iter_mut() {
        if s.id != "a" {
            s.default = Some("a".to_string());
        }
    }
    looping.steps[0].max_visits = Some(3);
    let mut skipping = scheduled();
    skipping.steps[1].if_condition = Some("failure()".to_string());
    skipping.steps.push(needing("e", &["d"]));
    vec![looping, skipping, waiting(), routed()]
}

fn generated_run(flow: &Flow, seed: u64) -> (Run, ExecState) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let budget = (rng.below(3) == 0).then_some(Budget {
        max_tokens: Some(40),
        max_usd: None,
    });
    let mut strategies = BTreeMap::new();
    if rng.below(2) == 0 {
        strategies.insert(
            flow.steps[0].id.clone(),
            Strategy::Retry {
                max_attempts: 1 + rng.below(3) as u32,
            },
        );
    }
    let (mut run, _) = Run::start_with(flow.clone(), budget, strategies);
    for _ in 0..40 {
        if run.state.closed || run.state.halted.is_some() {
            break;
        }
        let flying = run.state.in_flight.clone();
        let pick = |rng: &mut Rng| flying.get(rng.below(flying.len().max(1))).cloned();
        let stale = key("zz", 1 + rng.below(3) as u32);
        let event = match (rng.below(10), pick(&mut rng)) {
            (0..=5, Some(k)) => Event::StepFinished {
                key: k,
                verdict: match rng.below(10) {
                    0..=6 => Verdict::Finished,
                    7..=8 => Verdict::Failed,
                    _ => Verdict::Refused,
                },
                reply: REPLIES[rng.below(REPLIES.len())].to_string(),
                spend: Spend {
                    tokens: rng.below(30) as u64,
                    usd: 0.0,
                },
                node: (rng.below(2) == 0).then(|| "n1".to_string()),
                now: rng.below(100) as u64,
            },
            (6, Some(k)) => Event::Timer { key: k, now: 5 },
            (7, _) => Event::Timer { key: stale, now: 5 },
            (8, _) => Event::StepFinished {
                key: stale,
                verdict: Verdict::Finished,
                reply: "late".to_string(),
                spend: Spend::default(),
                node: None,
                now: 0,
            },
            (_, k) => match k {
                Some(k) if rng.below(2) == 0 => Event::ChildFinished {
                    key: k,
                    outcome: "ok".to_string(),
                },
                _ => Event::Feedback {
                    note: "n".to_string(),
                },
            },
        };
        run.send(event);
    }
    let state = run.state.clone();
    (run, state)
}

#[test]
fn fold_equals_state_for_generated_runs() {
    let flows = fixed_flows();
    let mut runs = 0;
    for (n, flow) in flows.iter().enumerate() {
        for seed in 1..=60u64 {
            let (run, stepwise) = generated_run(flow, seed + 1000 * n as u64);
            let folded = fold(&run.flow, &run.log);
            assert_eq!(
                folded.canonical_json(),
                stepwise.canonical_json(),
                "flow {n} seed {seed}"
            );
            // Through the text format as well: what a host reads back.
            let text: Vec<String> = run.log.iter().map(encode_line).collect();
            let restored: Vec<LogRecord> = text.iter().map(|l| decode_line(l).unwrap()).collect();
            assert_eq!(restored, run.log, "flow {n} seed {seed}");
            assert_eq!(
                fold(&run.flow, &restored).canonical_json(),
                stepwise.canonical_json()
            );
            runs += 1;
        }
    }
    assert!(runs >= 200, "only {runs} runs");
}

#[test]
fn step_replies_return_the_whole_reply_while_the_persisted_response_stays_capped() {
    use crate::reduce::MAX_PERSISTED_STEP_RESPONSE_CHARS as CAP;
    let (mut run, _) = Run::start(scheduled());
    let long = "x".repeat(CAP * 2 + 17);
    run.finish("a", &long);
    let replies = step_replies(&run.log);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].step_id, "a");
    assert_eq!(replies[0].attempt, 1);
    assert_eq!(replies[0].reply, long, "the handler side is whole");
    let kept = run
        .state
        .flow
        .executed
        .iter()
        .find(|e| e.step_id == "a")
        .expect("step a is recorded");
    assert_eq!(
        kept.response,
        crate::reduce::truncate_chars(&long, CAP),
        "the persisted cap stays"
    );
    assert!(kept.response.chars().count() < long.chars().count());
    assert_ne!(kept.response, long);
    // Defeat run: reading the persisted response in place of the log reply loses the tail.
    assert!(replies[0].reply.chars().count() > kept.response.chars().count());
}
