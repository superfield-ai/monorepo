pub mod conditions;
pub mod executor;
pub mod parse;
pub mod types;

pub use conditions::{check_condition, evaluate_condition};
pub use executor::FlowExecutor;
pub use parse::parse_flow_yaml;
pub use types::{
    Flow, FlowBranch, FlowExecutedStep, FlowExpect, FlowState, FlowStep, FlowVariable,
    RegisteredFlow,
};

use serde_json::Value;

pub fn evaluate_condition_on(response: &Value, branches: &[FlowBranch]) -> Option<String> {
    for branch in branches {
        if evaluate_condition(&branch.condition, response) {
            return Some(branch.goto.clone());
        }
    }
    None
}
