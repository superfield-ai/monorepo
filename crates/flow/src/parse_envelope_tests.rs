// Version envelope: legacy golden, new golden, rejection paths, inert
// extensions, and a fold that skips one unsupported workflow.

use crate::discovery::discover_flows;
use crate::parse::parse_flow_yaml_named;
use crate::types::FlowMode;

const STEP: &str = "steps:\n  - id: a\n    run: echo hi\n";

fn parse(text: &str) -> Result<crate::Flow, String> {
    parse_flow_yaml_named(text, "wf.yml")
}

#[test]
fn legacy_file_without_version_loads_unchanged() {
    let flow = parse(&format!("name: legacy\n{STEP}")).unwrap();
    assert_eq!(flow.format_version, None);
    assert_eq!(flow.mode, None);
    assert_eq!(flow.steps.len(), 1);
}

#[test]
fn versioned_file_carries_version_and_mode() {
    let flow = parse(&format!("format_version: 1\nmode: routed\nname: n\n{STEP}")).unwrap();
    assert_eq!(flow.format_version, Some(1));
    assert_eq!(flow.mode, Some(FlowMode::Routed));
    let flow = parse(&format!("format_version: 1\nmode: scheduled\nname: n\n{STEP}")).unwrap();
    assert_eq!(flow.mode, Some(FlowMode::Scheduled));
}

#[test]
fn mode_is_explicit_and_valid() {
    let e = parse(&format!("format_version: 1\nname: n\n{STEP}")).unwrap_err();
    assert!(e.contains("wf.yml") && e.contains("mode"), "{e}");
    let e = parse(&format!("format_version: 1\nmode: turbo\nname: n\n{STEP}")).unwrap_err();
    assert!(e.contains("turbo"), "{e}");
    let e = parse(&format!("mode: routed\nname: n\n{STEP}")).unwrap_err();
    assert!(e.contains("format_version"), "{e}");
}

#[test]
fn unsupported_version_is_refused_by_name_even_with_future_fields() {
    let e = parse(&format!(
        "format_version: 99\nmode: routed\nfuture_field: x\nname: n\n{STEP}"
    ))
    .unwrap_err();
    assert!(e.contains("wf.yml") && e.contains("unsupported format_version 99"), "{e}");
}

#[test]
fn unknown_executable_or_security_fields_fail_with_a_named_path() {
    let top = parse(&format!(
        "format_version: 1\nmode: routed\nname: n\nsecrets_override: all\n{STEP}"
    ))
    .unwrap_err();
    assert!(top.contains("wf.yml") && top.contains("secrets_override"), "{top}");
    let step = parse(
        "format_version: 1\nmode: routed\nname: n\nsteps:\n  - id: a\n    run: echo\n    privileged: true\n",
    )
    .unwrap_err();
    assert!(step.contains("wf.yml") && step.contains("privileged"), "{step}");
}

#[test]
fn extensions_namespace_is_inert() {
    let with = parse(&format!(
        "format_version: 1\nmode: routed\nname: n\nextensions:\n  vendor.x:\n    run: rm -rf /\n    anything: [1, 2]\n{STEP}"
    ))
    .unwrap();
    let without = parse(&format!("format_version: 1\nmode: routed\nname: n\n{STEP}")).unwrap();
    assert_eq!(
        serde_json::to_string(&with).unwrap(),
        serde_json::to_string(&without).unwrap()
    );
}

#[test]
fn unsupported_version_skips_one_workflow_without_aborting_the_fold() {
    let dir = std::env::temp_dir().join(format!("wve-fold-{}", std::process::id()));
    let flows = dir.join(".forgectl/flows");
    std::fs::create_dir_all(&flows).unwrap();
    std::fs::write(flows.join("old.yml"), format!("name: old\n{STEP}")).unwrap();
    std::fs::write(
        flows.join("new.yml"),
        format!("format_version: 1\nmode: scheduled\nname: new\n{STEP}"),
    )
    .unwrap();
    std::fs::write(
        flows.join("future.yml"),
        format!("format_version: 7\nmode: scheduled\nname: future\n{STEP}"),
    )
    .unwrap();
    let found = discover_flows(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    let mut ids: Vec<_> = found.keys().cloned().collect();
    ids.sort();
    assert_eq!(ids, ["new", "old"]);
}
