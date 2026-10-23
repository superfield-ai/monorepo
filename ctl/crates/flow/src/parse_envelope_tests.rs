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

// ---- typed expressions in a versioned flow (typed-expression-grammar-wiring)

const HEAD_V: &str = "format_version: 1\nmode: routed\nname: n\n";

fn matrix_flow(head: &str, run: &str, axis_values: &str) -> String {
    format!(
        "{head}steps:\n  - id: t\n    run: {run}\n    strategy:\n      matrix:\n        os: [{axis_values}]\n"
    )
}

#[test]
fn versioned_matrix_binds_the_value_to_an_env_var_golden() {
    let flow = parse(&matrix_flow(HEAD_V, "echo ${{ matrix.os }}", "linux, mac")).unwrap();
    let got: Vec<_> = flow
        .steps
        .iter()
        .map(|s| (s.id.clone(), s.run.clone(), s.env.clone()))
        .collect();
    let env = |v: &str| std::collections::BTreeMap::from([("FORGE_EXPR_0".to_string(), v.to_string())]);
    assert_eq!(
        got,
        vec![
            ("t[os=linux]".to_string(), vec!["echo \"${FORGE_EXPR_0}\"".to_string()], env("linux")),
            ("t[os=mac]".to_string(), vec!["echo \"${FORGE_EXPR_0}\"".to_string()], env("mac")),
        ]
    );
}

#[test]
fn versioned_two_command_run_list_gets_distinct_env_names() {
    let yaml = format!(
        "{HEAD_V}steps:\n  - id: t\n    run:\n      - echo ${{{{ matrix.os }}}}\n      - echo ${{{{ matrix.os }}}} ${{{{ matrix.os }}}}\n    strategy:\n      matrix:\n        os: [x]\n"
    );
    let step = &parse(&yaml).unwrap().steps[0];
    assert_eq!(step.run[0], "echo \"${FORGE_EXPR_0}\"");
    assert_eq!(step.run[1], "echo \"${FORGE_EXPR_1}\" \"${FORGE_EXPR_2}\"");
    let names: Vec<_> = step.env.keys().cloned().collect();
    assert_eq!(names, ["FORGE_EXPR_0", "FORGE_EXPR_1", "FORGE_EXPR_2"]);
}

#[test]
fn versioned_non_shell_fields_are_rendered_as_text_and_run_is_not_spliced() {
    let yaml = format!(
        "{HEAD_V}steps:\n  - id: t\n    run: echo hi\n    working-directory: d-${{{{ matrix.os }}}}\n    env:\n      A: v-${{{{ matrix.os }}}}\n    strategy:\n      matrix:\n        os: [x]\n"
    );
    let step = &parse(&yaml).unwrap().steps[0];
    assert_eq!(step.working_directory.as_deref(), Some("d-x"));
    assert_eq!(step.env["A"], "v-x");
    assert_eq!(step.run, ["echo hi"]);
    assert_eq!(step.env.len(), 1);
}

#[test]
fn versioned_parse_errors_carry_path_line_and_column() {
    let one = |run: &str| parse(&matrix_flow(HEAD_V, run, "a")).unwrap_err();
    let e = one("echo ${{ matrix.os");
    assert!(e.starts_with("wf.yml:") && e.contains("never closed") && e.contains("column"), "{e}");
    let e = one("echo ${{ nope.x }}");
    assert!(e.starts_with("wf.yml:5:") && e.contains("unknown identifier `nope`") && e.contains("column 10"), "{e}");
    let e = one("echo ${{ matrix.zzz }}");
    assert!(e.contains("no axis `zzz`") && e.contains("run[0]"), "{e}");
    let e = one("echo ${{ !'x' }}");
    assert!(e.contains("column"), "{e}");
    let e = parse(&format!(
        "{HEAD_V}steps:\n  - id: a\n    run: echo\n    env:\n      FORGE_EXPR_0: x\n"
    ))
    .unwrap_err();
    assert!(e.contains("wf.yml:8:") && e.contains("FORGE_EXPR_0"), "{e}");
}

#[test]
fn versioned_matrix_reference_without_a_matrix_is_refused() {
    let e = parse(&format!("{HEAD_V}steps:\n  - id: a\n    run: echo ${{{{ matrix.os }}}}\n")).unwrap_err();
    assert!(e.contains("no strategy.matrix"), "{e}");
}

#[test]
fn unversioned_matrix_keeps_the_legacy_replace_exactly() {
    let flow = parse(&matrix_flow("name: n\n", "echo ${{ matrix.os }}", "linux, mac")).unwrap();
    let got: Vec<_> = flow.steps.iter().map(|s| (s.id.as_str(), s.run[0].as_str(), s.env.len())).collect();
    assert_eq!(got, [("t[os=linux]", "echo linux", 0), ("t[os=mac]", "echo mac", 0)]);
}

#[test]
fn unversioned_flow_still_accepts_text_the_typed_grammar_rejects() {
    // Unclosed, an unknown root, a bad axis, and a reserved-looking env key.
    for run in ["echo ${{ matrix.os", "echo ${{ nope.x }}", "echo ${{ matrix.zzz }}"] {
        let flow = parse(&matrix_flow("name: n\n", run, "a")).unwrap();
        assert!(flow.steps[0].env.is_empty(), "{run}");
    }
    assert_eq!(
        parse(&matrix_flow("name: n\n", "echo ${{ matrix.zzz }}", "a")).unwrap().steps[0].run[0],
        "echo ${{ matrix.zzz }}"
    );
    let flow = parse("name: n\nsteps:\n  - id: a\n    run: echo ${{ !'x' }}\n    env:\n      FORGE_EXPR_0: keep\n").unwrap();
    assert_eq!(flow.steps[0].env["FORGE_EXPR_0"], "keep");
    assert_eq!(flow.steps[0].run[0], "echo ${{ !'x' }}");
}
