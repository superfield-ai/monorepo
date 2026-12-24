//! The run steps of a gate flow file (`flowd-gate-steps-from-pinned-flow-file`).
//!
//! One flow file is the only list of a gate's steps. flowd reads it from the
//! expected trunk object (after checking its digest against the pin) and
//! `run-ci` reads it on a node with no v2 listener. Both call
//! [`gate_steps_from_flow_text`], so the two paths cannot disagree about the
//! step ids, their order, or their commands.
//!
//! A gate runs commands, so only `run:` steps are read. A `prompt:` step, a
//! `wait:` step, an `if:` condition and a `branches:`/`default:` route each
//! need an engine a gate does not have, so the file is refused by step name
//! instead of being run with that step silently dropped or always taken.

use crate::parse::parse_flow_yaml_named;
use crate::types::StepKind;

/// One step a gate runs, in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateStep {
    /// The step id from the file.
    pub id: String,
    /// The step's commands joined with ` && `, so the step stops at the first
    /// command that fails, as a `run:` list does.
    pub command: String,
    /// `timeout-minutes:` in seconds, when the step sets one.
    pub timeout_seconds: Option<u64>,
}

/// Parse `text` (the bytes of the flow file at `path`) with the shared flow
/// parser and return its run steps in file order.
///
/// Refuses, naming `path` and the step: a file the parser refuses, a file with
/// no run step, a `prompt:` or `wait:` step, and a step with `if:`,
/// `branches:` or `default:`.
pub fn gate_steps_from_flow_text(text: &str, path: &str) -> Result<Vec<GateStep>, String> {
    let flow = parse_flow_yaml_named(text, path)?;
    let mut steps = Vec::new();
    for step in &flow.steps {
        match step.kind() {
            StepKind::Run => {}
            kind => {
                return Err(format!(
                    "{path}: step '{}' is a {kind} step; a gate flow file may hold only run steps",
                    step.id
                ))
            }
        }
        if step.if_condition.is_some() || !step.branches.is_empty() || step.default.is_some() {
            return Err(format!(
                "{path}: step '{}' routes with if:/branches:/default:; a gate runs every step in file order",
                step.id
            ));
        }
        steps.push(GateStep {
            id: step.id.clone(),
            command: step.run.join(" && "),
            timeout_seconds: step.timeout_minutes.map(|m| m.saturating_mul(60)),
        });
    }
    if steps.is_empty() {
        return Err(format!("{path}: the gate flow file has no run step"));
    }
    Ok(steps)
}

/// The most inputs one step may declare.
pub const MAX_DECLARED_INPUTS: usize = 64;

/// The `inputs:` each step of a flow file declares, by step id. A step that declares none is not in the answer.
///
/// An input is a path of the checkout, relative to its root. A folder ends in a slash and stands for everything
/// under it, and `./` is the whole checkout. Refused, naming `path` and the step: an absolute path, a `..` or empty
/// part, a backslash, a wildcard, and more than [`MAX_DECLARED_INPUTS`] entries. The declaration is a statement by
/// the file's author that the step's result depends on those paths, on its command and on its image only. Nothing
/// here checks it: flowd's shadow log does (`ctl/docs/technical/daemon.md`, `check_reuse`).
pub fn declared_inputs_from_flow_text(
    text: &str,
    path: &str,
) -> Result<std::collections::BTreeMap<String, Vec<String>>, String> {
    let flow: crate::parse::FlowYaml =
        serde_saphyr::from_str(text).map_err(|e| format!("{path}: YAML parse error: {e}"))?;
    let mut out = std::collections::BTreeMap::new();
    for step in flow.steps {
        let mut inputs = step.inputs.into_values();
        if inputs.is_empty() {
            continue;
        }
        let refuse = |why: String| Err(format!("{path}: step '{}': inputs: {why}", step.id));
        if inputs.len() > MAX_DECLARED_INPUTS {
            return refuse(format!("more than {MAX_DECLARED_INPUTS} entries"));
        }
        for input in &inputs {
            let body = input.strip_suffix('/').unwrap_or(input);
            let plain =
                |part: &str| !part.is_empty() && part != ".." && (part != "." || input == "./");
            if input.starts_with('/')
                || input.contains(['\\', '*', '?', '[', '\n', '\0'])
                || !body.split('/').all(plain)
            {
                return refuse(format!(
                    "`{input}` is not a path of the checkout: write `src/` for a folder, `Cargo.toml` for a file \
                     and `./` for everything, with no wildcard"
                ));
            }
        }
        inputs.sort();
        inputs.dedup();
        out.insert(step.id, inputs);
    }
    Ok(out)
}

// Plan: forge prototype plan section 4.6 and owner decision 24 (docs/prototypes/forge-prototype-plan.md).
// Intent: a step says that it runs the project's Rust tests, so a run that asks for Sharp's trace can hand it the
//         selected tests, or leave it out when no test reaches the change.
// Approach: one optional word on a `run:` step. A step without it is a command with no graph, and it always runs.
//           It is not a declaration of what the step reads: `inputs:` is that, and nothing here reads `inputs:`.
// Status: implemented, compile only. Ran on the forge demo, no test.
/// The one word `select:` takes.
pub const SELECT_RUST_TESTS: &str = "rust-tests";

/// The `select:` word of each step of a flow file, by step id. A step that has none is not in the answer. Refused,
/// naming `path` and the step: any word but [`SELECT_RUST_TESTS`].
pub fn selectable_steps_from_flow_text(
    text: &str,
    path: &str,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let flow: crate::parse::FlowYaml =
        serde_saphyr::from_str(text).map_err(|e| format!("{path}: YAML parse error: {e}"))?;
    let mut out = std::collections::BTreeMap::new();
    for step in flow.steps {
        let Some(word) = step.select else { continue };
        // The shadow log of `inputs:` writes a step's result down as a run on those inputs. A step that a selection
        // leaves out did not run, so the two are kept apart.
        if !step.inputs.into_values().is_empty() {
            return Err(format!(
                "{path}: step '{}': select: and inputs: are on one step. Keep one of them",
                step.id
            ));
        }
        if word != SELECT_RUST_TESTS {
            return Err(format!(
                "{path}: step '{}': select: `{word}` is not a known word. The only one is `{SELECT_RUST_TESTS}`",
                step.id
            ));
        }
        out.insert(step.id, word);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_steps_come_back_in_file_order_with_their_commands() {
        let text = "name: gate\nsteps:\n  - id: build\n    run: cargo build\n  - id: test\n    run:\n      - cargo test\n      - cargo doc\n    timeout-minutes: 15\n";
        let steps = gate_steps_from_flow_text(text, "gate.yaml").unwrap();
        assert_eq!(
            steps,
            vec![
                GateStep {
                    id: "build".into(),
                    command: "cargo build".into(),
                    timeout_seconds: None
                },
                GateStep {
                    id: "test".into(),
                    command: "cargo test && cargo doc".into(),
                    timeout_seconds: Some(900)
                },
            ]
        );
    }

    #[test]
    fn a_prompt_step_is_refused_by_name() {
        let text =
            "name: gate\nsteps:\n  - id: build\n    run: make\n  - id: ask\n    prompt: hello\n";
        let err = gate_steps_from_flow_text(text, "gate.yaml").unwrap_err();
        assert!(err.contains("'ask'") && err.contains("prompt"), "{err}");
    }

    #[test]
    fn a_file_the_parser_refuses_is_refused() {
        let err = gate_steps_from_flow_text("name: [", "gate.yaml").unwrap_err();
        assert!(err.contains("gate.yaml"), "{err}");
    }
}
