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
