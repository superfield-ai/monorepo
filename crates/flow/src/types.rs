use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Flow {
    pub name: String,
    pub steps: Vec<FlowStep>,
    /// Default vendor for this flow when it's nest-run as `@skill:<id>` from
    /// another flow's step. `None` inherits the referencing execution's vendor.
    #[serde(default)]
    pub vendor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowStep {
    pub id: String,
    pub prompt: String,
    pub expect: FlowExpect,
    pub branches: Vec<FlowBranch>,
    pub default: Option<String>,
    pub output: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowExpect {
    #[serde(rename = "json")]
    Json,
    #[serde(rename = "text")]
    Text,
}

impl std::str::FromStr for FlowExpect {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "json" => Ok(FlowExpect::Json),
            "text" => Ok(FlowExpect::Text),
            _ => Err(format!("Unknown expect type: {}", s)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowBranch {
    pub condition: String,
    pub goto: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowVariable {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowExecutedStep {
    pub step_id: String,
    pub response: String,
    pub parsed: Option<serde_json::Value>,
    pub variables: Vec<FlowVariable>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowState {
    pub current_step: String,
    pub variables: std::collections::HashMap<String, String>,
    pub executed: Vec<FlowExecutedStep>,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredFlow {
    pub id: String,
    pub name: String,
    pub steps: Vec<FlowStep>,
}
