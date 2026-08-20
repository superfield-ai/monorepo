pub mod types;
pub mod conditions;
pub mod executor;
pub mod parse;

pub use types::{
    Flow, FlowStep, FlowBranch, FlowExpect, FlowVariable,
    FlowExecutedStep, FlowState, RegisteredFlow,
};
pub use executor::FlowExecutor;
pub use conditions::evaluate_condition;
pub use parse::parse_flow_yaml;

use serde_json::Value;

pub fn evaluate_condition_on(response: &Value, branches: &[FlowBranch]) -> Option<String> {
    for branch in branches {
        if evaluate_condition(&branch.condition, response) {
            return Some(branch.goto.clone());
        }
    }
    None
}
