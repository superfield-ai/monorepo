//! The one dispatcher both scheduling modes go through
//! (`docs/technical/statemachine-dsl-unification.md` §3): "a routed flow is,
//! formally, the scheduled flow where every step needs the one before it."
//!
//! [`Scheduler`] makes that literal rather than aspirational. A **scheduled**
//! flow's dependency graph is known up front — each step's own `needs:` — and
//! a **routed** flow's is discovered one edge at a time, as
//! [`crate::FlowExecutor`] resolves each `branches:`/`default:` choice: the
//! step it lands on gets recorded as needing exactly the step it came from.
//! Either way, "which steps can run right now" is answered by
//! [`Scheduler::ready`], which has exactly one implementation and one call
//! site of `forge_core::dag::ready_among` — `grep -rn ready_among
//! crates/flow/src` shows it. There is no second "what's ready" walk for
//! either mode to drift against, which is the named prior mistake this
//! feature's handoff points at (the condition evaluator, §8 of the same
//! document): two copies of one graph algorithm, both carrying the same bug.
//!
//! **Not yet the engine `workctl` runs on.** [`crate::FlowExecutor`] is this
//! crate's own routed executor, exercised by this module's tests and not by
//! any binary — the design doc's own table calls it "dead code" (§"What
//! exists today"). Production's routed dispatch is a fourth, separate
//! implementation, `forge_core::Database::flow_advance`/`route_skipping`
//! (`crates/core/src/db.rs`), which predates this module and never calls
//! [`Scheduler`] (`grep -n Scheduler crates/core/src/db.rs` finds nothing).
//! It reads a step's own `needs:` field exactly once, in the
//! `flow_start`/`RegisteredFlow::is_scheduled` refusal below, only to
//! *detect* scheduled mode and decline it; no other line there reads
//! `.needs` as a field (a field-access grep, not the word appearing in a
//! comment or a test's struct literal, confirms it). `flow_start` refuses a
//! scheduled flow for exactly that reason
//! (`RegisteredFlow::is_scheduled`'s doc comment in
//! `crates/core/src/types.rs`) rather than mis-running it: wiring
//! `Database::flow_advance` onto this scheduler is `docs/technical/
//! statemachine-dsl-unification.md`'s phase 5 ("workctl on the shared
//! engine"), not this phase. What this module delivers now is the DAG engine
//! itself, runnable directly via [`run_scheduled`] — real, working, and
//! shared between both scheduling modes within this crate — not yet the
//! thing every `workctl flow` command dispatches through.

use std::collections::{HashMap, HashSet};

use crate::types::Flow;

/// The shared dependency-graph dispatcher. See the module doc comment for
/// why one type serves both scheduling modes.
#[derive(Debug, Clone, Default)]
pub struct Scheduler {
    /// Step id -> the step ids it needs. The whole graph for a scheduled
    /// flow (seeded once, in [`Scheduler::for_scheduled_flow`]); a
    /// work-in-progress for a routed flow, grown one entry at a time by
    /// [`Scheduler::learn_edge`] as `branches:`/`default:` resolve.
    needs: HashMap<String, Vec<String>>,
    done: HashSet<String>,
}

impl Scheduler {
    /// A scheduled flow's graph is exactly its steps' own `needs:` — nothing
    /// to discover, because nothing here depends on a response the flow
    /// hasn't produced yet. `forge_flow::parse_flow_yaml` has already
    /// refused any flow reaching here where a step also routes
    /// (`FlowStep::is_routed`), so this is only ever called for a flow with
    /// no `branches:`/`default:` anywhere.
    pub fn for_scheduled_flow(flow: &Flow) -> Self {
        let needs = flow
            .steps
            .iter()
            .map(|s| (s.id.clone(), s.needs.clone()))
            .collect();
        Scheduler {
            needs,
            done: HashSet::new(),
        }
    }

    /// A routed flow's graph does not exist up front: `branches:` picks the
    /// next step from the step's *response*, which is not known before the
    /// step has run. This seeds the graph with only the flow's first step,
    /// which needs nothing — the one edge every routed flow starts with,
    /// scheduled or not.
    pub fn for_routed_flow(first_step_id: &str) -> Self {
        let mut needs = HashMap::new();
        needs.insert(first_step_id.to_string(), Vec::new());
        Scheduler {
            needs,
            done: HashSet::new(),
        }
    }

    /// Record that `step_id` needs `deps` — the routed executor's one write
    /// to the graph [`Scheduler::ready`] reads, made exactly once a
    /// `branches:`/`default:` choice has resolved to `step_id`. A scheduled
    /// flow never calls this: its whole graph is seeded up front.
    pub fn learn_edge(&mut self, step_id: &str, deps: Vec<String>) {
        self.needs.insert(step_id.to_string(), deps);
    }

    /// Which step ids may run right now: every dependency already
    /// [`Scheduler::mark_done`], and not itself done yet. For a scheduled
    /// flow this can name several ids at once — the independent steps a
    /// caller is free to run concurrently, since none of them depends on
    /// anything the others are doing. For a routed flow it names at most
    /// one, because [`Scheduler::for_routed_flow`]/[`Scheduler::learn_edge`]
    /// never give it more than a single-parent chain to walk.
    ///
    /// The one call in this crate to `forge_core::dag::ready_among` — the
    /// general "which of these ids have every dependency done" walk `dag.rs`
    /// carries for exactly this reuse (see `ready_among`'s own doc comment).
    /// Feature scheduling's own readiness (`Database::ready_features`,
    /// behind `wave-width-invisible`/`waves-ignore-touchpoints`) is not
    /// rewritten in terms of it — it weighs group/status rules `ready_among`
    /// knows nothing about — but the walk itself is shared rather than
    /// re-derived here, which is the reuse this feature's handoff asks for.
    pub fn ready(&self) -> Vec<String> {
        forge_core::ready_among(&self.needs, &self.done)
    }

    pub fn mark_done(&mut self, step_id: &str) {
        self.done.insert(step_id.to_string());
    }

    pub fn is_done(&self, step_id: &str) -> bool {
        self.done.contains(step_id)
    }

    /// The dependency graph as currently known: the whole static graph for a
    /// scheduled flow, or whatever a routed flow's execution so far has
    /// discovered. Exposed so a test can assert that a routed flow, once
    /// fully executed, discovered exactly the graph an equivalent
    /// hand-written scheduled flow would have declared — the literal check
    /// behind "a routed flow is the scheduled flow where every step needs
    /// the one before it" (criterion 4).
    pub fn needs_graph(&self) -> &HashMap<String, Vec<String>> {
        &self.needs
    }
}

/// Drives a **scheduled** flow to completion one DAG wave at a time,
/// returning the waves in the order they ran. `run_step` is called once per
/// step, for every id [`Scheduler::ready`] names in a wave, before the next
/// wave is computed — a real dispatcher may call the ids within one wave
/// concurrently, since [`Scheduler::ready`] already guarantees none of them
/// needs any of the others; this function itself calls them one at a time,
/// because deciding *whether* to thread that out (and onto which node —
/// `runs-on:`) is `workctl`/`forge-ci`'s dispatch concern, not this crate's.
///
/// Returns `Err` naming the step ids left over if some are never ready —
/// which parsing has already ruled out for a cycle
/// (`forge_flow::parse_flow_yaml` refuses one), so the only way to reach this
/// in practice is a `runs-on:` requirement no known node satisfies; see
/// [`unsatisfiable_steps`] for reporting that case before a caller ever
/// starts running steps.
pub fn run_scheduled<F: FnMut(&str)>(
    flow: &Flow,
    mut run_step: F,
) -> Result<Vec<Vec<String>>, Vec<String>> {
    let mut scheduler = Scheduler::for_scheduled_flow(flow);
    let mut waves = Vec::new();
    loop {
        let mut ready = scheduler.ready();
        if ready.is_empty() {
            break;
        }
        ready.sort();
        for id in &ready {
            run_step(id);
            scheduler.mark_done(id);
        }
        waves.push(ready);
    }
    let remaining: Vec<String> = flow
        .steps
        .iter()
        .map(|s| s.id.clone())
        .filter(|id| !scheduler.is_done(id))
        .collect();
    if remaining.is_empty() {
        Ok(waves)
    } else {
        Err(remaining)
    }
}

/// Whether `available` (the labels one node announced via `peer-status`,
/// `forge_core::protocol::read_announced_labels`) satisfies `required` (a
/// step's `runs-on:`) — every required label present, no wildcards, exactly
/// as plain as `runs-on:` itself is in v1.
pub fn labels_satisfied(required: &[String], available: &[String]) -> bool {
    required.iter().all(|r| available.contains(r))
}

/// Steps in `flow` whose `runs-on:` no entry in `node_labels` satisfies —
/// criterion 3's "a step whose labels no node satisfies is reported rather
/// than silently pending forever". `node_labels` is one entry per known
/// node, each the label set that node's own `peer-status` announced
/// (`forge_core::protocol::read_announced_labels`); a step with no
/// `runs-on:` is never unsatisfiable, since it matches any node including
/// none at all.
///
/// This is a static check over the flow and the roster as currently known —
/// it does not itself watch [`Scheduler::ready`], so it belongs before a
/// caller starts dispatching, not inside the wave loop: a step can be
/// need-ready and still never able to run.
pub fn unsatisfiable_steps(flow: &Flow, node_labels: &[Vec<String>]) -> Vec<String> {
    flow.steps
        .iter()
        .filter(|s| !s.runs_on.is_empty())
        .filter(|s| {
            !node_labels
                .iter()
                .any(|labels| labels_satisfied(&s.runs_on, labels))
        })
        .map(|s| s.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FlowBranch, FlowExpect, FlowStep};

    fn run_step(id: &str, needs: &[&str], runs_on: &[&str]) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: String::new(),
            expect: FlowExpect::Json,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: vec!["true".to_string()],
            needs: needs.iter().map(|s| s.to_string()).collect(),
            runs_on: runs_on.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn routed_step(id: &str, branches: Vec<FlowBranch>, default: Option<&str>) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: format!("prompt for {id}"),
            expect: FlowExpect::Text,
            branches,
            default: default.map(|s| s.to_string()),
            output: None,
            if_condition: None,
            run: Vec::new(),
            needs: Vec::new(),
            runs_on: Vec::new(),
        }
    }

    fn flow(name: &str, steps: Vec<FlowStep>) -> Flow {
        Flow {
            name: name.to_string(),
            steps,
            vendor: None,
        }
    }

    // --- Criterion 1: independent steps fan out; a step waits for all needs ---

    #[test]
    fn independent_steps_with_no_needs_land_in_the_same_wave() {
        let f = flow(
            "fanout",
            vec![run_step("a", &[], &[]), run_step("b", &[], &[])],
        );
        let mut ran = Vec::new();
        let waves = run_scheduled(&f, |id| ran.push(id.to_string())).expect("must complete");
        assert_eq!(waves, vec![vec!["a".to_string(), "b".to_string()]]);
        assert_eq!(ran.len(), 2);
    }

    #[test]
    fn a_step_waits_for_all_of_its_needs() {
        // c needs both a and b; a and b are independent of each other.
        let f = flow(
            "diamond",
            vec![
                run_step("a", &[], &[]),
                run_step("b", &[], &[]),
                run_step("c", &["a", "b"], &[]),
            ],
        );
        let waves = run_scheduled(&f, |_| {}).expect("must complete");
        assert_eq!(waves.len(), 2, "waves: {waves:?}");
        assert_eq!(waves[0], vec!["a".to_string(), "b".to_string()]);
        assert_eq!(waves[1], vec!["c".to_string()]);
    }

    #[test]
    fn a_step_with_one_unmet_need_is_not_ready_until_that_need_completes() {
        let f = flow(
            "chain",
            vec![run_step("a", &[], &[]), run_step("b", &["a"], &[])],
        );
        let mut scheduler = Scheduler::for_scheduled_flow(&f);
        assert_eq!(scheduler.ready(), vec!["a".to_string()]);
        scheduler.mark_done("a");
        assert_eq!(scheduler.ready(), vec!["b".to_string()]);
    }

    // --- Criterion 3: runs-on vs peer-status labels ---

    #[test]
    fn a_step_whose_labels_no_node_satisfies_is_reported() {
        let f = flow("gpu-only", vec![run_step("train", &[], &["gpu"])]);
        let node_labels = vec![
            vec!["linux".to_string()],
            vec!["linux".to_string(), "arm".to_string()],
        ];
        let stuck = unsatisfiable_steps(&f, &node_labels);
        assert_eq!(stuck, vec!["train".to_string()]);
    }

    #[test]
    fn a_step_whose_labels_some_node_satisfies_is_not_reported() {
        let f = flow("gpu-only", vec![run_step("train", &[], &["gpu"])]);
        let node_labels = vec![
            vec!["linux".to_string()],
            vec!["gpu".to_string(), "linux".to_string()],
        ];
        assert!(unsatisfiable_steps(&f, &node_labels).is_empty());
    }

    #[test]
    fn a_step_with_no_runs_on_is_never_unsatisfiable() {
        let f = flow("anywhere", vec![run_step("build", &[], &[])]);
        assert!(unsatisfiable_steps(&f, &[]).is_empty());
    }

    #[test]
    fn labels_satisfied_requires_every_required_label_present() {
        assert!(labels_satisfied(
            &["gpu".to_string()],
            &["gpu".to_string(), "linux".to_string()]
        ));
        assert!(!labels_satisfied(
            &["gpu".to_string(), "arm".to_string()],
            &["gpu".to_string()]
        ));
        assert!(labels_satisfied(&[], &[]));
    }

    // --- Criterion 4: a routed flow is the scheduled flow where every step
    // needs the one before it, and both dispatch through Scheduler::ready ---

    /// Drives `exec` to completion with a fixed response, returning the
    /// sequence of step ids visited in order — the routed side of the
    /// equivalence.
    fn drive_routed_to_completion(exec: &mut crate::FlowExecutor, response: &str) -> Vec<String> {
        let mut visited = Vec::new();
        while let Some(step) = exec.current_step() {
            visited.push(step.id.clone());
            match exec.advance(response.to_string()) {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(e) => panic!("advance failed: {e}"),
            }
        }
        visited
    }

    #[test]
    fn a_routed_flow_and_its_needs_chained_equivalent_share_the_scheduler() {
        // The routed flow: a -> b -> c, chained by `default:` alone (no
        // condition needed since every response is treated the same way).
        let routed = flow(
            "routed-chain",
            vec![
                routed_step("a", Vec::new(), Some("b")),
                routed_step("b", Vec::new(), Some("c")),
                routed_step("c", Vec::new(), None),
            ],
        );
        let mut exec = crate::FlowExecutor::new(routed);
        let routed_order = drive_routed_to_completion(&mut exec, "ok");
        assert_eq!(
            routed_order,
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );

        // The literal claim: the routed run's *discovered* needs graph is
        // exactly what a hand-written scheduled flow would declare with
        // `needs:` chaining each step to the one before it.
        let discovered = exec.discovered_needs().clone();
        let mut expected: HashMap<String, Vec<String>> = HashMap::new();
        expected.insert("a".to_string(), Vec::new());
        expected.insert("b".to_string(), vec!["a".to_string()]);
        expected.insert("c".to_string(), vec!["b".to_string()]);
        assert_eq!(discovered, expected);

        // Now build that exact graph as a real scheduled flow and drive it
        // through `run_scheduled` — the same public entry point a caller
        // uses for any scheduled flow, sharing `Scheduler::ready` with the
        // routed run above (not a second implementation that happens to
        // agree): `FlowExecutor::advance` (`crates/flow/src/executor.rs`)
        // and `run_scheduled` just below are the only two production call
        // sites of `Scheduler::ready` in this crate, and `Scheduler::ready`
        // itself is the one call site of `forge_core::dag::ready_among` —
        // `grep -rn ready_among crates/flow/src` shows it.
        let scheduled = flow(
            "scheduled-chain",
            vec![
                run_step("a", &[], &[]),
                run_step("b", &["a"], &[]),
                run_step("c", &["b"], &[]),
            ],
        );
        let mut scheduled_order = Vec::new();
        let waves = run_scheduled(&scheduled, |id| scheduled_order.push(id.to_string()))
            .expect("must complete");
        assert_eq!(
            waves,
            vec![
                vec!["a".to_string()],
                vec!["b".to_string()],
                vec!["c".to_string()]
            ],
            "a chain has no parallelism to fan out, one step per wave"
        );
        assert_eq!(scheduled_order, routed_order);

        // And directly: feeding the routed run's own discovered graph
        // through a fresh `Scheduler` (the same type, not a stand-in)
        // reproduces the identical ready-then-done sequence the routed run
        // took, one call to `ready`/`mark_done` at a time.
        let mut replay = Scheduler {
            needs: discovered.clone(),
            done: HashSet::new(),
        };
        let mut replay_order = Vec::new();
        loop {
            let mut ready = replay.ready();
            if ready.is_empty() {
                break;
            }
            ready.sort();
            for id in ready {
                replay.mark_done(&id);
                replay_order.push(id);
            }
        }
        assert_eq!(replay_order, routed_order);
    }

    /// A routed flow that loops back to an already-completed step is refused
    /// by the shared scheduler rather than silently re-run — a genuine
    /// behavioral consequence of `FlowExecutor::advance` deciding
    /// transitions through `Scheduler::ready` instead of trusting
    /// `branches:`/`default:` alone.
    #[test]
    fn a_routed_flow_may_not_loop_back_to_a_completed_step() {
        let routed = flow(
            "loop",
            vec![
                routed_step("a", Vec::new(), Some("b")),
                routed_step("b", Vec::new(), Some("a")),
            ],
        );
        let mut exec = crate::FlowExecutor::new(routed);
        assert_eq!(
            exec.advance("ok".to_string()).unwrap(),
            Some("b".to_string())
        );
        let err = exec.advance("ok".to_string()).unwrap_err();
        assert!(err.contains("already ran"), "{err}");
    }
}
