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
        serde_yaml::from_str(yaml_text).map_err(|e| format!("YAML parse error: {}", e))?;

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

    parsed.try_into()
}
