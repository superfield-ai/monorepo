use crate::types::{Flow, FlowBranch, FlowExpect, FlowStep};
use serde::Deserialize;
use std::str::FromStr;

#[derive(Debug, Deserialize)]
pub struct FlowYaml {
    pub name: String,
    #[serde(default)]
    pub steps: Vec<StepYaml>,
    #[serde(default)]
    pub vendor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct StepYaml {
    pub id: String,
    pub prompt: String,
    #[serde(rename = "expect", default = "default_expect")]
    expect: String,
    #[serde(default)]
    branches: Vec<BranchYaml>,
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    output: Option<String>,
    /// `if:` — the step runs only when this holds against the previous step's
    /// outcome. Absent means unconditional, which is every step written before
    /// this existed.
    #[serde(rename = "if", default)]
    if_condition: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BranchYaml {
    pub condition: String,
    pub goto: String,
}

fn default_expect() -> String {
    "text".to_string()
}

impl TryFrom<FlowYaml> for Flow {
    type Error = String;

    fn try_from(yaml: FlowYaml) -> Result<Self, Self::Error> {
        let steps: Result<Vec<FlowStep>, _> = yaml
            .steps
            .into_iter()
            .map(|s| {
                let expect = FlowExpect::from_str(&s.expect)?;
                Ok::<FlowStep, String>(FlowStep {
                    id: s.id,
                    prompt: s.prompt,
                    expect,
                    branches: s
                        .branches
                        .into_iter()
                        .map(|b| FlowBranch {
                            condition: b.condition,
                            goto: b.goto,
                        })
                        .collect(),
                    default: s.default,
                    output: s.output,
                    if_condition: s.if_condition,
                })
            })
            .collect();

        Ok(Flow {
            name: yaml.name,
            steps: steps?,
            vendor: yaml.vendor,
        })
    }
}

pub fn parse_flow_yaml(yaml_text: &str) -> Result<Flow, String> {
    let parsed: FlowYaml =
        serde_saphyr::from_str(yaml_text).map_err(|e| format!("YAML parse error: {}", e))?;

    if parsed.steps.is_empty() {
        return Err("Flow must have at least one step".to_string());
    }

    let mut seen = std::collections::HashSet::new();
    for step in &parsed.steps {
        if !seen.insert(step.id.clone()) {
            return Err(format!("Duplicate step ID: {}", step.id));
        }
    }

    let step_ids: std::collections::HashSet<&str> = seen.iter().map(|s| s.as_str()).collect();
    for step in &parsed.steps {
        for branch in &step.branches {
            if !step_ids.contains(branch.goto.as_str()) {
                return Err(format!(
                    "Step '{}' branch goto references unknown step: {}",
                    step.id, branch.goto
                ));
            }
        }
        if let Some(ref default) = step.default {
            if !step_ids.contains(default.as_str()) {
                return Err(format!(
                    "Step '{}' default references unknown step: {}",
                    step.id, default
                ));
            }
        }
    }

    // Checked here, at the file surface, because the evaluator cannot say no:
    // routing answers in one bit, so an unreadable condition there can only
    // mean "did not match" and the step quietly takes its `default:` forever.
    // The case that forced this is `! .field`, which `architecture.md` once
    // advertised and which the old evaluator answered `true` to unconditionally
    // — a branch that fires on every response reads as a working flow.
    //
    // Both `workctl flow register` and the agent-driven `--apply-to` rewrite
    // land here, which is the point: a model rewriting a flow is exactly the
    // author most likely to reach for the spelling the docs used to show.
    for step in &parsed.steps {
        for branch in &step.branches {
            crate::check_condition(&branch.condition)
                .map_err(|e| format!("Step '{}' branch condition: {}", step.id, e))?;
        }
        // An `if:` gets the identical treatment, and for a sharper version of
        // the same reason: an unreadable branch condition falls through to
        // `default:`, but an unreadable `if:` evaluates false and *skips the
        // step altogether*. A typo would silently remove a step from the flow.
        if let Some(cond) = &step.if_condition {
            crate::check_condition(cond)
                .map_err(|e| format!("Step '{}' if: condition: {}", step.id, e))?;
        }
    }

    parsed.try_into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_minimal_single_step_flow() {
        let flow = parse_flow_yaml("name: test\nsteps:\n  - id: a\n    prompt: hello\n").unwrap();
        assert_eq!(flow.name, "test");
        assert_eq!(flow.steps.len(), 1);
        assert_eq!(flow.steps[0].id, "a");
        assert_eq!(flow.steps[0].expect, FlowExpect::Text);
    }

    #[test]
    fn rejects_a_flow_with_no_steps() {
        let err = parse_flow_yaml("name: empty\nsteps: []\n").unwrap_err();
        assert!(err.contains("at least one step"), "{}", err);
    }

    #[test]
    fn rejects_duplicate_step_ids() {
        let yaml = "name: dup\nsteps:\n  - id: a\n    prompt: x\n  - id: a\n    prompt: y\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("Duplicate step ID: a"), "{}", err);
    }

    #[test]
    fn rejects_a_branch_goto_to_an_unknown_step() {
        let yaml = "name: badgoto\nsteps:\n  - id: a\n    prompt: x\n    branches:\n      - condition: '.ok == true'\n        goto: nowhere\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("unknown step: nowhere"), "{}", err);
    }

    #[test]
    fn rejects_a_default_pointing_at_an_unknown_step() {
        let yaml = "name: baddefault\nsteps:\n  - id: a\n    prompt: x\n    default: nowhere\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("unknown step: nowhere"), "{}", err);
    }

    #[test]
    fn accepts_a_branch_goto_that_matches_a_real_step() {
        let yaml = "name: ok\nsteps:\n  - id: a\n    prompt: x\n    branches:\n      - condition: '.ok == true'\n        goto: b\n  - id: b\n    prompt: y\n";
        let flow = parse_flow_yaml(yaml).unwrap();
        assert_eq!(flow.steps[0].branches[0].goto, "b");
    }

    /// The refusal that has to happen here because the evaluator cannot make
    /// it: `! .ok` is not a condition, and answering it at routing time can
    /// only mean "did not match", which looks exactly like a branch that was
    /// simply not taken. Registration is the last moment somebody is looking
    /// at the file.
    #[test]
    fn rejects_a_branch_condition_the_evaluator_cannot_read() {
        let yaml = "name: bare\nsteps:\n  - id: a\n    prompt: x\n    branches:\n      - condition: '! .ok'\n        goto: b\n  - id: b\n    prompt: y\n";
        let err = parse_flow_yaml(yaml).unwrap_err();
        assert!(err.contains("Step 'a' branch condition"), "{}", err);
        assert!(err.contains("`.ok`"), "{}", err);
    }

    #[test]
    fn accepts_the_compound_and_negated_conditions_the_grammar_documents() {
        let yaml = "name: ok\nsteps:\n  - id: a\n    prompt: x\n    branches:\n      - condition: '.novel == true && .existing_feature == null'\n        goto: b\n      - condition: '!(.a == 1 || .b == 2)'\n        goto: b\n  - id: b\n    prompt: y\n";
        let flow = parse_flow_yaml(yaml).unwrap();
        assert_eq!(flow.steps[0].branches.len(), 2);
    }

    #[test]
    fn parses_json_expect() {
        let flow = parse_flow_yaml("name: t\nsteps:\n  - id: a\n    prompt: x\n    expect: json\n")
            .unwrap();
        assert_eq!(flow.steps[0].expect, FlowExpect::Json);
    }

    /// The actual compatibility check for the serde_yaml -> serde-saphyr
    /// migration: every real flow definition in this repo, not just the
    /// synthetic examples above, still parses. `CARGO_MANIFEST_DIR` is this
    /// crate's own directory (`crates/flow`); `flows/` lives two levels up,
    /// at the repo root.
    #[test]
    fn every_flow_file_in_the_repo_still_parses() {
        let flows_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../flows");
        let mut checked = 0;
        for entry in std::fs::read_dir(&flows_dir).unwrap() {
            let path = entry.unwrap().path();
            let is_yaml = matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("yaml") | Some("yml")
            );
            if !is_yaml {
                continue;
            }
            let raw = std::fs::read_to_string(&path).unwrap();
            parse_flow_yaml(&raw)
                .unwrap_or_else(|e| panic!("{} failed to parse: {}", path.display(), e));
            checked += 1;
        }
        assert!(
            checked > 0,
            "no flow files found under {}",
            flows_dir.display()
        );
    }

    /// `if:` reaches the step, and is validated the same way a branch
    /// condition is — an unreadable one would evaluate false and remove the
    /// step from the flow silently.
    #[test]
    fn an_if_condition_is_parsed_and_checked() {
        let flow = parse_flow_yaml(
            "name: t\nsteps:\n  - id: a\n    prompt: go\n  - id: cleanup\n    prompt: tidy\n    if: always()\n",
        )
        .unwrap();
        assert_eq!(flow.steps[0].if_condition, None);
        assert_eq!(flow.steps[1].if_condition.as_deref(), Some("always()"));

        let err = parse_flow_yaml(
            "name: t\nsteps:\n  - id: a\n    prompt: go\n    if: \"! .ok\"\n",
        )
        .unwrap_err();
        assert!(
            err.contains("if: condition"),
            "the refusal must name what it refused: {}",
            err
        );
    }
}
