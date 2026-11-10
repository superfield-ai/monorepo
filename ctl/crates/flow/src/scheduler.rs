//! Runs-on label matching: which steps no known node can run.
//!
//! The dependency-graph dispatcher and the scheduled-flow wave driver that used
//! to live here were removed (design step 2 of
//! `docs/technical/control-flow-design.md`): production dispatch goes through
//! `forge_core::dag::ready_among` directly.

use crate::types::Flow;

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
/// it does not watch which steps are ready, so it belongs before a caller
/// starts dispatching: a step can be need-ready and still never able to run.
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
            env: std::collections::BTreeMap::new(),
            working_directory: None,
            shell: None,
            timeout_minutes: None,
            container: None,
            capabilities: Vec::new(),
            secrets: Vec::new(),
            cache: Vec::new(),
            ..Default::default()
        }
    }

    fn flow(name: &str, steps: Vec<FlowStep>) -> Flow {
        Flow {
            format_version: None,
            mode: None,
            name: name.to_string(),
            steps,
            vendor: None,
            worktree: Default::default(),
            triggers: Vec::new(),
        }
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
}
