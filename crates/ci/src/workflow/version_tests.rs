use super::check_workflow_version;
use forge_flow::{parse_flow_yaml, SUPPORTED_FORMAT_VERSIONS};
use forge_flowd_protocol::{ExecutorCapabilities, SUPPORTED_WORKFLOW_FORMAT_VERSIONS};

const STEP: &str = "steps:\n  - id: a\n    run: echo hi\n";

#[test]
fn parser_and_executor_advertise_the_same_versions() {
    assert_eq!(
        SUPPORTED_FORMAT_VERSIONS,
        SUPPORTED_WORKFLOW_FORMAT_VERSIONS
    );
}

#[test]
fn legacy_and_current_versions_pass_and_others_are_refused() {
    let caps = ExecutorCapabilities::current();
    let legacy = parse_flow_yaml(&format!("name: l\n{STEP}")).unwrap();
    check_workflow_version(&legacy, &caps).unwrap();
    let v1 = parse_flow_yaml(&format!(
        "format_version: 1\nmode: scheduled\nname: n\n{STEP}"
    ))
    .unwrap();
    check_workflow_version(&v1, &caps).unwrap();
    let mut future = v1.clone();
    future.format_version = Some(9);
    let err = check_workflow_version(&future, &caps).unwrap_err();
    assert!(err.contains('9') && err.contains("[1]"), "{err}");
}

#[test]
fn step_parser_refuses_a_version_the_executor_lacks_and_passes_current() {
    use crate::exec::{parse_step_yaml, parse_step_yaml_for};
    let yaml = format!("format_version: 1\nmode: scheduled\nname: n\n{STEP}");
    let lacking = ExecutorCapabilities {
        workflow_format_versions: vec![2],
    };
    let err = parse_step_yaml_for(&yaml, &lacking).unwrap_err();
    assert!(
        err.contains("needs format_version Some(1)") && err.contains("executor supports [2]"),
        "{err}"
    );
    parse_step_yaml_for(&yaml, &ExecutorCapabilities::current()).unwrap();
    parse_step_yaml(&yaml).unwrap();
}

#[test]
fn unversioned_step_runs_on_an_executor_advertising_nothing() {
    use crate::exec::parse_step_yaml_for;
    let none = ExecutorCapabilities {
        workflow_format_versions: Vec::new(),
    };
    parse_step_yaml_for(&format!("name: l\n{STEP}"), &none).unwrap();
}
