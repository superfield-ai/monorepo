//! The pure transition functions of a flow: which step is current after a step
//! finished. No clock, no I/O, no persistence: `forge-core`'s ledger calls these
//! with its own `FlowState` and records the result.

use crate::types::{
    FlowBranch, FlowExecutedStep, FlowState, FlowStep, StepConclusion, StepOutcome, StepStatus,
};
use std::collections::{HashMap, HashSet};

/// The ids in `edges` that are not yet `done` and whose dependencies all are.
///
/// Iteration order is that of the `HashMap`; callers that need determinism sort.
pub fn ready_among<K: Eq + std::hash::Hash + Clone>(
    edges: &HashMap<K, Vec<K>>,
    done: &HashSet<K>,
) -> Vec<K> {
    edges
        .iter()
        .filter(|(id, _)| !done.contains(*id))
        .filter(|(_, deps)| deps.iter().all(|d| done.contains(d)))
        .map(|(id, _)| id.clone())
        .collect()
}

/// The branch picker over a bare parsed reply, with the conclusion assumed
/// successful. See [`evaluate_branches_on_outcome`].
pub fn evaluate_condition_on(
    response: &serde_json::Value,
    branches: &[FlowBranch],
) -> Option<String> {
    evaluate_branches_on_outcome(&StepOutcome::success(response.clone()), branches)
}

/// The branch picker, reading a whole outcome rather than a bare reply, so
/// `success()`/`failure()`/`always()` work in a `branches:` condition and not
/// only in an `if:`.
pub fn evaluate_branches_on_outcome(
    outcome: &StepOutcome,
    branches: &[FlowBranch],
) -> Option<String> {
    for branch in branches {
        if crate::conditions::evaluate_condition_on_outcome(&branch.condition, outcome) {
            return Some(branch.goto.clone());
        }
    }
    None
}

/// After recording a scheduled step's result, find the next ready step
/// in the DAG. Steps are ready when all their `needs:` are satisfied by
/// the `executed` record. When multiple steps are ready, the first
/// (alphabetically) is returned as `current_step`; the caller's loop
/// will reach the others via subsequent `flow_advance_on` calls. When
/// no steps remain, `state.done` is set and `None` is returned.
pub fn advance_scheduled(
    state: &mut FlowState,
    steps: &[FlowStep],
    upstream: &StepOutcome,
    node: Option<&str>,
    now: u64,
) -> Option<String> {
    let runnable = ready_to_run(state, steps, upstream, node, now, &HashSet::new());
    match runnable.into_iter().next() {
        Some(first) => {
            state.current_step = first.clone();
            Some(first)
        }
        None => {
            state.done = true;
            None
        }
    }
}

/// Every step of a scheduled flow that is ready and should run now, sorted by
/// step id. A ready step whose `if:` is false is recorded as skipped and left
/// out. A ready step named in `in_flight` was already issued: it is neither
/// skipped nor returned, so a second finish cannot cancel or reissue it.
///
/// Does not touch `current_step` or `done`: the caller knows whether other
/// steps are still in flight.
pub fn ready_to_run(
    state: &mut FlowState,
    steps: &[FlowStep],
    upstream: &StepOutcome,
    node: Option<&str>,
    now: u64,
    in_flight: &HashSet<String>,
) -> Vec<String> {
    let executed_set: HashSet<String> = state.executed.iter().map(|e| e.step_id.clone()).collect();
    let needs: HashMap<String, Vec<String>> = steps
        .iter()
        .map(|s| (s.id.clone(), s.needs.clone()))
        .collect();
    let mut ready = ready_among(&needs, &executed_set);
    ready.sort();

    let mut runnable = Vec::new();
    // Walk ready steps, skipping any whose `if:` condition is false.
    for step_id in &ready {
        if in_flight.contains(step_id) {
            continue;
        }
        let step = match steps.iter().find(|s| s.id == *step_id) {
            Some(s) => s,
            None => continue,
        };
        if let Some(ref cond) = step.if_condition {
            if !crate::conditions::evaluate_condition_on_outcome(cond, upstream) {
                state.executed.push(FlowExecutedStep {
                    step_id: step.id.clone(),
                    response: String::new(),
                    parsed: None,
                    variables: Vec::new(),
                    status: StepStatus::Completed,
                    conclusion: StepConclusion::Skipped,
                    started_at: None,
                    finished_at: (now > 0).then_some(now),
                    node: node.map(|n| n.to_string()),
                });
                continue;
            }
        }
        runnable.push(step.id.clone());
    }
    runnable
}

/// How many times `step_id` has run in this execution. A step recorded as
/// skipped did not run, so it does not count against `max_visits:`.
pub fn visits_of(state: &FlowState, step_id: &str) -> u32 {
    state
        .executed
        .iter()
        .filter(|e| e.step_id == step_id && e.conclusion != StepConclusion::Skipped)
        .count() as u32
}

/// Land on the next step that actually runs, recording every `if:`-false
/// step it passes as [`StepConclusion::Skipped`].
///
/// A skipped step is *recorded and not run*, which is the distinction the
/// Actions idiom rests on: `if: failure()` triage that never fires still
/// has to be visible in the record, or "nothing ran" and "the guard was
/// false" look the same afterwards.
///
/// The successor of a skipped step is its `default`, and failing that the
/// step written after it — never its branches, which describe routing on
/// an outcome it never produced. That is the same rule as "a routed flow
/// is the scheduled flow where every step needs the one before it", read
/// for the case where the step is not there.
///
/// The skipped steps are evaluated against the outcome of the last step
/// that *ran*, not against each other: `if:` is a condition over the
/// upstream outcome, and a skip produces none.
pub fn route_skipping(
    state: &mut FlowState,
    steps: &[FlowStep],
    first: Option<String>,
    upstream: &StepOutcome,
    node: Option<&str>,
    now: u64,
) -> Option<String> {
    let mut next_id = first;
    // Bounded by the step count: every iteration consumes one step by
    // skipping it, and a `default` that points backwards would otherwise
    // spin here forever rather than in the engine above.
    for _ in 0..=steps.len() {
        let next = match next_id {
            Some(n) => n,
            None => break,
        };
        let (idx, step) = match steps.iter().enumerate().find(|(_, s)| s.id == next) {
            Some(found) => found,
            // A `goto` off the end of the flow ends the execution, which
            // is what it has always meant.
            None => break,
        };
        let runs = match &step.if_condition {
            None => true,
            Some(cond) => crate::conditions::evaluate_condition_on_outcome(cond, upstream),
        };
        if runs {
            // `max_visits:` refuses the visit after the last allowed one. The
            // flow ends here, naming why, instead of running the step again:
            // a bounded loop is a flow that stops, not one an outer step
            // budget cuts off wherever it happens to be.
            if let Some(max) = step.max_visits {
                if visits_of(state, &step.id) >= max {
                    state.outcome = Some(step.max_visits_outcome_name());
                    state.done = true;
                    return None;
                }
            }
            state.current_step = step.id.clone();
            return Some(state.current_step.clone());
        }
        state.executed.push(FlowExecutedStep {
            step_id: step.id.clone(),
            response: String::new(),
            parsed: None,
            variables: Vec::new(),
            status: StepStatus::Completed,
            conclusion: StepConclusion::Skipped,
            started_at: None,
            finished_at: (now > 0).then_some(now),
            node: node.map(|n| n.to_string()),
        });
        next_id = step
            .default
            .clone()
            .or_else(|| steps.get(idx + 1).map(|s| s.id.clone()));
    }
    state.done = true;
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn step(id: &str, needs: &[&str], if_condition: Option<&str>) -> FlowStep {
        FlowStep {
            id: id.into(),
            needs: needs.iter().map(|s| s.to_string()).collect(),
            if_condition: if_condition.map(str::to_string),
            ..FlowStep::default()
        }
    }

    fn state(current: &str) -> FlowState {
        FlowState {
            current_step: current.into(),
            variables: HashMap::new(),
            executed: Vec::new(),
            done: false,
            outcome: None,
        }
    }

    fn ran(state: &mut FlowState, id: &str) {
        state.executed.push(FlowExecutedStep {
            step_id: id.into(),
            response: String::new(),
            parsed: None,
            variables: Vec::new(),
            status: StepStatus::Completed,
            conclusion: StepConclusion::Success,
            started_at: None,
            finished_at: None,
            node: None,
        });
    }

    #[test]
    fn ready_among_waits_for_every_dependency() {
        let mut edges = HashMap::new();
        edges.insert("a", vec![]);
        edges.insert("b", vec!["a"]);
        edges.insert("c", vec!["a", "b"]);
        let mut done = HashSet::new();
        assert_eq!(ready_among(&edges, &done), vec!["a"]);
        done.insert("a");
        assert_eq!(ready_among(&edges, &done), vec!["b"]);
    }

    #[test]
    fn route_skipping_records_a_false_if_and_lands_on_the_next_step() {
        let steps = vec![
            step("a", &[], None),
            step("b", &[], Some("failure()")),
            step("c", &[], None),
        ];
        let mut st = state("a");
        let next = route_skipping(
            &mut st,
            &steps,
            Some("b".into()),
            &StepOutcome::success(json!({})),
            Some("n1"),
            7,
        );
        assert_eq!(next.as_deref(), Some("c"));
        assert_eq!(st.executed.len(), 1);
        assert_eq!(st.executed[0].step_id, "b");
        assert_eq!(st.executed[0].conclusion, StepConclusion::Skipped);
        assert_eq!(st.executed[0].finished_at, Some(7));
        assert_eq!(st.executed[0].node.as_deref(), Some("n1"));
    }

    #[test]
    fn max_visits_ends_the_flow_on_the_visit_after_the_last_allowed_one() {
        let mut fix = step("fix", &[], None);
        fix.max_visits = Some(2);
        fix.max_visits_outcome = Some("fix-loop-exhausted".into());
        let steps = vec![step("check", &[], None), fix];
        let out = StepOutcome::success(json!({}));
        let mut st = state("check");
        // Visits one and two are allowed.
        for _ in 0..2 {
            let next = route_skipping(&mut st, &steps, Some("fix".into()), &out, None, 0);
            assert_eq!(next.as_deref(), Some("fix"));
            assert!(!st.done);
            ran(&mut st, "fix");
        }
        // The third is the N+1th: the flow ends, naming the outcome.
        let next = route_skipping(&mut st, &steps, Some("fix".into()), &out, None, 0);
        assert_eq!(next, None);
        assert!(st.done);
        assert_eq!(st.outcome.as_deref(), Some("fix-loop-exhausted"));
        assert_eq!(visits_of(&st, "fix"), 2, "the refused visit did not run");
    }

    #[test]
    fn max_visits_names_an_outcome_after_the_step_when_none_is_given() {
        let mut fix = step("fix", &[], None);
        fix.max_visits = Some(1);
        let steps = vec![fix];
        let mut st = state("fix");
        ran(&mut st, "fix");
        let out = StepOutcome::success(json!({}));
        assert_eq!(
            route_skipping(&mut st, &steps, Some("fix".into()), &out, None, 0),
            None
        );
        assert_eq!(st.outcome.as_deref(), Some("fix-max-visits"));
    }

    #[test]
    fn a_step_with_no_max_visits_loops_without_end() {
        let steps = vec![step("a", &[], None)];
        let mut st = state("a");
        for _ in 0..50 {
            ran(&mut st, "a");
        }
        let out = StepOutcome::success(json!({}));
        assert_eq!(
            route_skipping(&mut st, &steps, Some("a".into()), &out, None, 0).as_deref(),
            Some("a")
        );
        assert_eq!(st.outcome, None);
    }

    #[test]
    fn route_off_the_end_finishes_the_flow() {
        let steps = vec![step("a", &[], None)];
        let mut st = state("a");
        let next = route_skipping(
            &mut st,
            &steps,
            Some("nowhere".into()),
            &StepOutcome::success(json!({})),
            None,
            0,
        );
        assert_eq!(next, None);
        assert!(st.done);
    }

    #[test]
    fn advance_scheduled_picks_the_ready_step_then_finishes() {
        let steps = vec![step("a", &[], None), step("b", &["a"], None)];
        let mut st = state("a");
        ran(&mut st, "a");
        let out = StepOutcome::success(json!({}));
        assert_eq!(
            advance_scheduled(&mut st, &steps, &out, None, 0).as_deref(),
            Some("b")
        );
        ran(&mut st, "b");
        assert_eq!(advance_scheduled(&mut st, &steps, &out, None, 0), None);
        assert!(st.done);
    }

    #[test]
    fn advance_scheduled_skips_a_step_whose_if_is_false() {
        let steps = vec![step("a", &[], None), step("b", &["a"], Some("failure()"))];
        let mut st = state("a");
        ran(&mut st, "a");
        let out = StepOutcome::success(json!({}));
        assert_eq!(advance_scheduled(&mut st, &steps, &out, None, 0), None);
        assert_eq!(
            st.executed.last().unwrap().conclusion,
            StepConclusion::Skipped
        );
    }

    #[test]
    fn branches_pick_the_first_true_condition() {
        let branches = vec![
            FlowBranch {
                condition: ".ok == true".into(),
                goto: "yes".into(),
            },
            FlowBranch {
                condition: ".ok == false".into(),
                goto: "no".into(),
            },
        ];
        assert_eq!(
            evaluate_condition_on(&json!({"ok": false}), &branches).as_deref(),
            Some("no")
        );
        assert_eq!(evaluate_condition_on(&json!({"ok": 3}), &branches), None);
    }
}

/// The general shape of `has_cycle` in `forge-core`: would adding an edge `feature_id ->
/// dep` close a cycle, walking whatever `deps_of` says a node's existing
/// out-edges are?
///
/// Parameterized on `deps_of` rather than a `HashMap` so a caller whose graph
/// is not `HashMap<String, Feature>` — `forge-flow`'s `needs:` graph among
/// them — reuses this walk instead of writing a second one. That second walk
/// is a named prior mistake in this codebase already, for the condition
/// evaluator (`docs/technical/statemachine-dsl-unification.md`'s
/// "Consolidation" section): two copies of one graph algorithm drifted and
/// both carried the same bug. `has_cycle` in `forge-core` itself is kept as a thin
/// `HashMap`-shaped wrapper below so its many existing callers and tests are
/// untouched; this is the version everyone new should call.
pub fn has_cycle_via<K, D>(node_id: &K, dep: &K, deps_of: D) -> bool
where
    K: Eq + std::hash::Hash + Clone,
    D: Fn(&K) -> Vec<K>,
{
    let mut stack = vec![dep.clone()];
    let mut visited = HashSet::new();
    while let Some(current) = stack.pop() {
        if current == *node_id {
            return true;
        }
        if !visited.insert(current.clone()) {
            continue;
        }
        for d in deps_of(&current) {
            stack.push(d);
        }
    }
    false
}
