//! Tests of [`crate::reduce::reduce`]: per strategy, per event, and for the
//! budget check. The scripted runs also hold the fold to the stepwise state.

use crate::event_log::{fold, record, trailing_commands, LogRecord};
use crate::reduce::{AttemptKey, Command, Event, ExecState, Verdict};
use crate::spend::{Budget, Spend};
use crate::strategy::Strategy;
use crate::types::{
    Flow, FlowBranch, FlowExpect, FlowStep, HaltReason, StepConclusion, WorktreeAccess,
};
use std::collections::BTreeMap;

pub(crate) fn step(id: &str) -> FlowStep {
    FlowStep {
        id: id.to_string(),
        prompt: format!("do {id}"),
        ..FlowStep::default()
    }
}

pub(crate) fn needing(id: &str, needs: &[&str]) -> FlowStep {
    FlowStep {
        needs: needs.iter().map(|s| s.to_string()).collect(),
        ..step(id)
    }
}

pub(crate) fn flow_of(steps: Vec<FlowStep>) -> Flow {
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

fn branch(condition: &str, goto: &str) -> FlowBranch {
    FlowBranch {
        condition: condition.to_string(),
        goto: goto.to_string(),
    }
}

/// a routes on `.ok` to b or c.
pub(crate) fn routed() -> Flow {
    let mut a = step("a");
    a.expect = FlowExpect::Json;
    a.branches = vec![branch(".ok == true", "b"), branch(".ok == false", "c")];
    flow_of(vec![a, step("b"), step("c")])
}

/// a, then b and c once a is done, then d once both are.
pub(crate) fn scheduled() -> Flow {
    flow_of(vec![
        step("a"),
        needing("b", &["a"]),
        needing("c", &["a"]),
        needing("d", &["b", "c"]),
    ])
}

/// A wait step with a deadline.
pub(crate) fn waiting() -> Flow {
    let mut w = step("w");
    w.wait = Some("ci".to_string());
    w.expect = FlowExpect::Json;
    w.timeout_minutes = Some(30);
    w.default = Some("after".to_string());
    flow_of(vec![w, step("after")])
}

pub(crate) struct Run {
    pub flow: Flow,
    pub state: ExecState,
    pub log: Vec<LogRecord>,
}

impl Run {
    pub fn start(flow: Flow) -> (Run, Vec<Command>) {
        Run::start_with(flow, None, BTreeMap::new())
    }

    pub fn start_with(
        flow: Flow,
        budget: Option<Budget>,
        strategies: BTreeMap<String, Strategy>,
    ) -> (Run, Vec<Command>) {
        let mut run = Run {
            flow,
            state: ExecState::new(),
            log: Vec::new(),
        };
        let cmds = run.send(Event::Started {
            exec_id: "x1".to_string(),
            budget,
            strategies,
            now: 0,
        });
        (run, cmds)
    }

    pub fn send(&mut self, event: Event) -> Vec<Command> {
        let state = std::mem::take(&mut self.state);
        self.state = record(&self.flow, state, &mut self.log, event);
        trailing_commands(&self.log)
    }

    pub fn key_of(&self, step: &str) -> AttemptKey {
        self.state
            .in_flight
            .iter()
            .find(|k| k.step_id == step)
            .unwrap_or_else(|| panic!("{step} is not in flight: {:?}", self.state.in_flight))
            .clone()
    }

    pub fn answer(&mut self, step: &str, verdict: Verdict, reply: &str) -> Vec<Command> {
        let key = self.key_of(step);
        self.send(Event::StepFinished {
            key,
            verdict,
            reply: reply.to_string(),
            spend: Spend::default(),
            node: None,
            now: 0,
        })
    }

    pub fn finish(&mut self, step: &str, reply: &str) -> Vec<Command> {
        self.answer(step, Verdict::Finished, reply)
    }

    pub fn timer(&mut self, step: &str) -> Vec<Command> {
        let key = self.key_of(step);
        self.send(Event::Timer { key, now: 0 })
    }

    /// The step ids of the `RunStep`s in `cmds`, in order.
    pub fn runs(cmds: &[Command]) -> Vec<(String, u32)> {
        cmds.iter()
            .filter_map(|c| match c {
                Command::RunStep { key } => Some((key.step_id.clone(), key.attempt)),
                _ => None,
            })
            .collect()
    }

    pub fn assert_fold_equals_state(&self) {
        let folded = fold(&self.flow, &self.log);
        assert_eq!(folded, self.state);
        assert_eq!(folded.canonical_json(), self.state.canonical_json());
    }
}

fn exhausted() -> Option<Budget> {
    Some(Budget {
        max_tokens: Some(0),
        max_usd: None,
    })
}

mod fold_equals_state {
    use super::*;

    #[test]
    fn fold_equals_state_routed() {
        let (mut run, _) = Run::start(routed());
        run.finish("a", r#"{"ok": false}"#);
        assert_eq!(run.state.flow.current_step, "c");
        run.finish("c", "fine");
        assert!(run.state.flow.done);
        run.assert_fold_equals_state();
    }

    #[test]
    fn fold_equals_state_scheduled() {
        let (mut run, _) = Run::start(scheduled());
        run.finish("a", "ok");
        run.finish("c", "ok");
        run.finish("b", "ok");
        run.finish("d", "ok");
        assert!(run.state.flow.done);
        run.assert_fold_equals_state();
    }

    #[test]
    fn fold_equals_state_wait() {
        let (mut run, _) = Run::start(waiting());
        run.timer("w");
        run.finish("after", "done");
        run.assert_fold_equals_state();
        let (mut run, _) = Run::start(waiting());
        run.finish("w", r#"{"success": true}"#);
        run.finish("after", "done");
        run.assert_fold_equals_state();
    }

    #[test]
    fn fold_equals_state_retry() {
        let strategies = BTreeMap::from([("a".to_string(), Strategy::Retry { max_attempts: 3 })]);
        let (mut run, _) = Run::start_with(flow_of(vec![step("a")]), None, strategies);
        run.answer("a", Verdict::Failed, "boom");
        run.answer("a", Verdict::Failed, "boom");
        run.finish("a", "fine");
        run.assert_fold_equals_state();
    }

    #[test]
    fn fold_equals_state_max_visits() {
        let mut check = step("check");
        check.default = Some("fix".to_string());
        let mut fix = step("fix");
        fix.default = Some("check".to_string());
        fix.max_visits = Some(2);
        let (mut run, _) = Run::start(flow_of(vec![check, fix]));
        for _ in 0..2 {
            run.finish("check", "x");
            run.finish("fix", "x");
        }
        run.finish("check", "x");
        assert!(run.state.flow.done);
        assert_eq!(run.state.flow.outcome.as_deref(), Some("fix-max-visits"));
        run.assert_fold_equals_state();
    }

    #[test]
    fn fold_equals_state_skipped_if() {
        let mut b = needing("b", &["a"]);
        b.if_condition = Some("failure()".to_string());
        let (mut run, _) = Run::start(flow_of(vec![step("a"), b, needing("c", &["a"])]));
        run.finish("a", "ok");
        let skipped = run
            .state
            .flow
            .executed
            .iter()
            .find(|e| e.step_id == "b")
            .unwrap();
        assert_eq!(skipped.conclusion, StepConclusion::Skipped);
        run.finish("c", "ok");
        run.assert_fold_equals_state();
    }
}

mod reduce {
    use super::*;

    mod budget {
        use super::*;

        fn spent_start(strategy: Strategy) -> (Run, Vec<Command>) {
            let mut a = step("a");
            a.timeout_minutes = Some(5);
            let strategies = BTreeMap::from([("a".to_string(), strategy)]);
            Run::start_with(flow_of(vec![a]), exhausted(), strategies)
        }

        fn assert_halted_without_run_step(run: &Run, cmds: &[Command]) {
            assert_eq!(
                cmds,
                [Command::Halt {
                    reason: HaltReason::BudgetExhausted
                }]
            );
            assert!(Run::runs(cmds).is_empty());
            assert!(run.state.in_flight.is_empty());
            assert_eq!(run.state.halted, Some(HaltReason::BudgetExhausted));
        }

        #[test]
        fn once_halts_on_a_spent_budget() {
            let (run, cmds) = spent_start(Strategy::Once);
            assert_halted_without_run_step(&run, &cmds);
        }

        #[test]
        fn retry_halts_on_a_spent_budget() {
            let (run, cmds) = spent_start(Strategy::Retry { max_attempts: 3 });
            assert_halted_without_run_step(&run, &cmds);
        }

        #[test]
        fn fan_out_halts_on_a_spent_budget() {
            let (run, cmds) = spent_start(Strategy::FanOut);
            assert_halted_without_run_step(&run, &cmds);
        }

        #[test]
        fn wait_until_halts_on_a_spent_budget() {
            let (run, cmds) = spent_start(Strategy::WaitUntil);
            assert_halted_without_run_step(&run, &cmds);
            assert!(!cmds.iter().any(|c| matches!(c, Command::SetTimer { .. })));
        }

        #[test]
        fn a_scheduled_wave_halts_before_any_prompt_step() {
            let (run, cmds) = Run::start_with(scheduled(), exhausted(), BTreeMap::new());
            assert_halted_without_run_step(&run, &cmds);
        }

        #[test]
        fn spend_recorded_by_a_reply_closes_the_budget_for_the_next_step() {
            let budget = Budget {
                max_tokens: Some(100),
                max_usd: None,
            };
            let (mut run, cmds) = Run::start_with(
                flow_of(vec![
                    FlowStep {
                        default: Some("b".to_string()),
                        ..step("a")
                    },
                    step("b"),
                ]),
                Some(budget),
                BTreeMap::new(),
            );
            assert_eq!(Run::runs(&cmds), [("a".to_string(), 1)]);
            let key = run.key_of("a");
            let cmds = run.send(Event::StepFinished {
                key,
                verdict: Verdict::Finished,
                reply: "ok".to_string(),
                spend: Spend {
                    tokens: 100,
                    usd: 0.0,
                },
                node: None,
                now: 0,
            });
            assert!(Run::runs(&cmds).is_empty(), "b must not be issued");
            assert!(cmds.contains(&Command::Halt {
                reason: HaltReason::BudgetExhausted
            }));
        }

        #[test]
        fn a_run_step_is_not_gated_by_the_budget() {
            let mut r = step("r");
            r.run = vec!["true".to_string()];
            let (_, cmds) = Run::start_with(flow_of(vec![r]), exhausted(), BTreeMap::new());
            assert_eq!(Run::runs(&cmds).len(), 1);
        }

        #[test]
        fn a_halted_execution_accepts_no_events() {
            let (mut run, _) = spent_start(Strategy::Once);
            let before = run.state.clone();
            let cmds = run.send(Event::Feedback {
                note: "late".to_string(),
            });
            assert!(cmds.is_empty());
            assert_eq!(run.state, before);
        }
    }

    mod retry {
        use super::*;

        fn retrying() -> (Run, Vec<Command>) {
            let strategies =
                BTreeMap::from([("a".to_string(), Strategy::Retry { max_attempts: 3 })]);
            Run::start_with(flow_of(vec![step("a")]), None, strategies)
        }

        #[test]
        fn a_refused_step_is_issued_exactly_once() {
            let (mut run, first) = retrying();
            assert_eq!(Run::runs(&first), [("a".to_string(), 1)]);
            let cmds = run.answer("a", Verdict::Refused, "no");
            assert!(Run::runs(&cmds).is_empty());
            assert!(run.state.flow.done);
            assert_eq!(
                run.state.flow.executed[0].conclusion,
                StepConclusion::Refused
            );
            assert_eq!(run.state.issued["a"], 1);
        }

        #[test]
        fn a_failing_step_is_issued_three_times_with_rising_attempts() {
            let (mut run, first) = retrying();
            let mut issued = Run::runs(&first);
            for _ in 0..3 {
                let cmds = run.answer("a", Verdict::Failed, "boom");
                issued.extend(Run::runs(&cmds));
            }
            assert_eq!(
                issued,
                [
                    ("a".to_string(), 1),
                    ("a".to_string(), 2),
                    ("a".to_string(), 3)
                ]
            );
            assert!(run.state.flow.done);
            assert_eq!(run.state.flow.executed.len(), 1, "one visit, one record");
            assert_eq!(
                run.state.flow.executed[0].conclusion,
                StepConclusion::Failure
            );
        }

        #[test]
        fn a_success_on_the_second_attempt_stops_the_retry() {
            let (mut run, _) = retrying();
            run.answer("a", Verdict::Failed, "boom");
            let cmds = run.finish("a", "fine");
            assert!(Run::runs(&cmds).is_empty());
            assert!(run.state.flow.done);
        }

        #[test]
        fn once_does_not_retry_a_failure() {
            let (mut run, _) = Run::start(flow_of(vec![step("a")]));
            let cmds = run.answer("a", Verdict::Failed, "boom");
            assert!(Run::runs(&cmds).is_empty());
            assert_eq!(run.state.issued["a"], 1);
        }
    }

    mod fan_out {
        use super::*;

        #[test]
        fn two_steps_sharing_a_finished_dependency_are_both_issued_sorted() {
            let (mut run, first) = Run::start(flow_of(vec![
                step("a"),
                needing("z", &["a"]),
                needing("b", &["a"]),
            ]));
            assert_eq!(Run::runs(&first), [("a".to_string(), 1)]);
            let cmds = run.finish("a", "ok");
            assert_eq!(
                Run::runs(&cmds),
                [("b".to_string(), 1), ("z".to_string(), 1)]
            );
            assert_eq!(run.state.in_flight.len(), 2);
        }

        #[test]
        fn a_join_waits_for_every_branch_and_is_issued_once() {
            let (mut run, _) = Run::start(scheduled());
            run.finish("a", "ok");
            let cmds = run.finish("b", "ok");
            assert!(Run::runs(&cmds).is_empty(), "d still needs c");
            assert!(!run.state.flow.done);
            let cmds = run.finish("c", "ok");
            assert_eq!(Run::runs(&cmds), [("d".to_string(), 1)]);
            let cmds = run.finish("d", "ok");
            assert!(cmds.contains(&Command::Done { outcome: None }));
        }

        #[test]
        fn several_roots_are_issued_in_one_call() {
            let (_, cmds) = Run::start(flow_of(vec![
                step("b"),
                step("a"),
                needing("c", &["a", "b"]),
            ]));
            assert_eq!(
                Run::runs(&cmds),
                [("a".to_string(), 1), ("b".to_string(), 1)]
            );
        }
    }

    mod wait_until {
        use super::*;

        #[test]
        fn a_wait_step_gets_a_run_step_and_a_timer_from_one_call() {
            let (run, cmds) = Run::start(waiting());
            let key = run.key_of("w");
            assert_eq!(
                cmds,
                [
                    Command::RunStep { key: key.clone() },
                    Command::SetTimer { key, minutes: 30 }
                ]
            );
        }

        #[test]
        fn a_timer_before_the_reply_records_the_step_as_timed_out() {
            let (mut run, _) = Run::start(waiting());
            let key = run.key_of("w");
            let cmds = run.timer("w");
            assert!(cmds.contains(&Command::Kill { key }));
            assert_eq!(
                run.state.flow.executed[0].conclusion,
                StepConclusion::TimedOut
            );
            assert_eq!(run.state.flow.current_step, "after");
        }

        #[test]
        fn a_reply_after_the_timer_changes_nothing() {
            let (mut run, _) = Run::start(waiting());
            let key = run.key_of("w");
            run.timer("w");
            let before = run.state.clone();
            let cmds = run.send(Event::StepFinished {
                key,
                verdict: Verdict::Finished,
                reply: r#"{"success": true}"#.to_string(),
                spend: Spend::default(),
                node: None,
                now: 0,
            });
            assert!(cmds.is_empty());
            assert_eq!(run.state, before);
        }

        #[test]
        fn a_reply_before_the_timer_wins() {
            let (mut run, _) = Run::start(waiting());
            let key = run.key_of("w");
            run.finish("w", r#"{"success": true}"#);
            let before = run.state.clone();
            let cmds = run.send(Event::Timer { key, now: 0 });
            assert!(cmds.is_empty());
            assert_eq!(run.state, before);
            assert_eq!(
                run.state.flow.executed[0].conclusion,
                StepConclusion::Success
            );
        }
    }

    mod events {
        use super::*;

        #[test]
        fn a_second_start_is_ignored() {
            let (mut run, _) = Run::start(flow_of(vec![step("a")]));
            let before = run.state.clone();
            let cmds = run.send(Event::Started {
                exec_id: "other".to_string(),
                budget: None,
                strategies: BTreeMap::new(),
                now: 0,
            });
            assert!(cmds.is_empty());
            assert_eq!(run.state, before);
        }

        #[test]
        fn a_duplicate_reply_changes_nothing() {
            let (mut run, _) = Run::start(scheduled());
            let key = run.key_of("a");
            run.finish("a", "ok");
            let before = run.state.clone();
            let cmds = run.send(Event::StepFinished {
                key,
                verdict: Verdict::Finished,
                reply: "again".to_string(),
                spend: Spend::default(),
                node: None,
                now: 0,
            });
            assert!(cmds.is_empty());
            assert_eq!(run.state, before);
        }

        #[test]
        fn child_and_feedback_events_are_recorded_with_no_other_effect() {
            let (mut run, _) = Run::start(flow_of(vec![step("a")]));
            let flow_before = run.state.flow.clone();
            let key = run.key_of("a");
            assert!(run
                .send(Event::ChildFinished {
                    key,
                    outcome: "ok".to_string()
                })
                .is_empty());
            assert!(run
                .send(Event::Feedback {
                    note: "good".to_string()
                })
                .is_empty());
            assert_eq!(run.state.recorded.len(), 2);
            assert_eq!(run.state.flow, flow_before);
            run.assert_fold_equals_state();
        }

        #[test]
        fn a_reply_that_is_not_the_expected_json_fails_the_step() {
            let (mut run, _) = Run::start(routed());
            run.finish("a", "not json at all");
            assert_eq!(
                run.state.flow.executed[0].conclusion,
                StepConclusion::Failure
            );
        }

        #[test]
        fn an_output_variable_is_captured_from_a_usable_reply() {
            let mut a = step("a");
            a.output = Some("answer".to_string());
            let (mut run, _) = Run::start(flow_of(vec![a]));
            run.finish("a", "42");
            assert_eq!(run.state.flow.variables["answer"], "42");
        }

        #[test]
        fn an_empty_flow_is_done_at_once() {
            let (run, cmds) = Run::start(flow_of(Vec::new()));
            assert!(run.state.flow.done);
            assert_eq!(cmds, [Command::Done { outcome: None }]);
        }

        #[test]
        fn the_same_log_always_folds_to_the_same_state() {
            let (mut run, _) = Run::start(scheduled());
            run.finish("a", "ok");
            let first = fold(&run.flow, &run.log).canonical_json();
            for _ in 0..20 {
                assert_eq!(fold(&run.flow, &run.log).canonical_json(), first);
            }
        }
    }
}
