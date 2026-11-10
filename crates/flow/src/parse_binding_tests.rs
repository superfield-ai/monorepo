// `{{steps.<id>.output}}`, `max_visits:` and `wait:` at the parse surface
// (`workctl-step-output-binding-max-visits-ci-event-wait`): each field parses,
// and each refusal names the step and the reason.

use crate::parse::parse_flow_yaml_named;
use forge_flow_model::types::StepKind;

fn parse(text: &str) -> Result<crate::Flow, String> {
    parse_flow_yaml_named(text, "wf.yml")
}

const READS_AN_EARLIER_STEP: &str = r#"
name: n
steps:
  - id: check
    run: echo tail
  - id: fix
    prompt: "Fix this: {{steps.check.output}}"
    expect: json
    default: check
"#;

#[test]
fn a_prompt_may_read_the_output_of_a_step_in_the_flow() {
    let flow = parse(READS_AN_EARLIER_STEP).unwrap();
    assert!(flow.steps[1].prompt.contains("{{steps.check.output}}"));
}

#[test]
fn a_prompt_may_read_a_step_declared_after_it() {
    // A routed flow loops, so the step it reads can sit later in the file.
    let text = READS_AN_EARLIER_STEP.replace("{{steps.check.output}}", "{{steps.later.output}}")
        + "  - id: later\n    prompt: x\n";
    assert!(parse(&text).is_ok());
}

#[test]
fn the_parser_refuses_a_reference_to_an_unknown_step() {
    let text = READS_AN_EARLIER_STEP.replace("steps.check.output", "steps.nope.output");
    let err = parse(&text).unwrap_err();
    assert!(
        err.contains("Step 'fix'") && err.contains("no step 'nope'"),
        "{err}"
    );
}

#[test]
fn the_parser_refuses_any_other_steps_placeholder() {
    for bad in [
        "{{steps.check}}",
        "{{steps.check.out}}",
        "{{steps..output}}",
    ] {
        let text = READS_AN_EARLIER_STEP.replace("{{steps.check.output}}", bad);
        let err = parse(&text).unwrap_err();
        assert!(err.contains("steps.<id>.output"), "{bad}: {err}");
    }
}

#[test]
fn a_run_command_may_not_read_step_output() {
    let text = "name: n\nsteps:\n  - id: a\n    run: echo hi\n  - id: b\n    run: echo '{{steps.a.output}}'\n";
    let err = parse(text).unwrap_err();
    assert!(err.contains("only a prompt step can"), "{err}");
}

const LOOP: &str = r#"
name: n
steps:
  - id: work
    max_visits: 3
    prompt: go
    default: work
"#;

#[test]
fn max_visits_and_its_outcome_name_parse() {
    let flow = parse(LOOP).unwrap();
    assert_eq!(flow.steps[0].max_visits, Some(3));
    assert_eq!(flow.steps[0].max_visits_outcome, None);
    assert_eq!(flow.steps[0].max_visits_outcome_name(), "work-max-visits");
    let named = parse(&LOOP.replace(
        "max_visits: 3",
        "max_visits: 3\n    max_visits_outcome: spent",
    ))
    .unwrap();
    assert_eq!(named.steps[0].max_visits_outcome_name(), "spent");
}

#[test]
fn max_visits_refusals() {
    let err = parse(&LOOP.replace("max_visits: 3", "max_visits: 0")).unwrap_err();
    assert!(err.contains("max_visits: 0"), "{err}");
    let err = parse(&LOOP.replace("max_visits: 3", "max_visits_outcome: x")).unwrap_err();
    assert!(err.contains("without max_visits"), "{err}");
    let err = parse(&LOOP.replace(
        "max_visits: 3",
        "max_visits: 3\n    max_visits_outcome: has space",
    ))
    .unwrap_err();
    assert!(err.contains("no whitespace"), "{err}");
    let scheduled = "name: n\nsteps:\n  - id: a\n    run: echo\n  - id: b\n    needs: a\n    max_visits: 2\n    run: echo\n";
    let err = parse(scheduled).unwrap_err();
    assert!(err.contains("scheduled flow"), "{err}");
}

const WAITS: &str = r#"
name: n
steps:
  - id: ci
    wait: ci
    timeout-minutes: 90
    branches:
      - condition: .result == green
        goto: done
    default: done
  - id: done
    prompt: ok
"#;

#[test]
fn a_wait_step_parses_with_its_timeout_and_routes_on_json() {
    let flow = parse(WAITS).unwrap();
    let step = &flow.steps[0];
    assert_eq!(step.kind(), StepKind::Wait);
    assert_eq!(step.wait.as_deref(), Some("ci"));
    assert_eq!(step.timeout_minutes, Some(90));
    assert!(matches!(step.expect, crate::types::FlowExpect::Json));
}

#[test]
fn wait_refusals() {
    let err = parse(&WAITS.replace("    timeout-minutes: 90\n", "")).unwrap_err();
    assert!(err.contains("needs timeout-minutes"), "{err}");
    let err = parse(&WAITS.replace("timeout-minutes: 90", "timeout-minutes: 0")).unwrap_err();
    assert!(err.contains("needs timeout-minutes"), "{err}");
    let err = parse(&WAITS.replace("wait: ci", "wait: deploy")).unwrap_err();
    assert!(err.contains("not an event"), "{err}");
    let err = parse(&WAITS.replace("wait: ci", "wait: ci\n    prompt: hi")).unwrap_err();
    assert!(err.contains("one kind"), "{err}");
    let err = parse(&WAITS.replace("wait: ci", "wait: ci\n    env: {A: b}")).unwrap_err();
    assert!(err.contains("run options"), "{err}");
}
