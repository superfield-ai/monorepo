//! The runbook validator: the exemplar passes, and each promotion rule fails when it is broken.

use melt_runbook::{check, exemplar, parse, to_yaml, validate, Flow, Violation};

fn ok_flow() -> Flow {
    exemplar("app-upgrade-v1.4.x-to-v1.5.x")
}

fn problems(f: &Flow) -> Vec<Violation> {
    validate(f)
}

fn has(f: &Flow, needle: &str) -> bool {
    problems(f).iter().any(|v| v.to_string().contains(needle))
}

fn step<'a>(f: &'a mut Flow, id: &str) -> &'a mut melt_runbook::Step {
    f.steps
        .iter_mut()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no step {id}"))
}

#[test]
fn the_exemplar_is_valid_and_has_twenty_steps() {
    let f = ok_flow();
    assert_eq!(problems(&f), Vec::<Violation>::new());
    assert_eq!(f.steps.len(), 20);
}

#[test]
fn receipt_artifacts_reject_unexpanded_placeholders() {
    for artifact in [
        "$BACKUP_DIR/preupgrade.dump.enc",
        "backup/preupgrade-<STAMP>.dump.enc",
    ] {
        let mut flow = ok_flow();
        step(&mut flow, "stage:backup-restore-proof")
            .env
            .insert("MELT_ARTIFACTS".into(), artifact.into());
        assert!(
            has(&flow, "MELT_ARTIFACTS must contain concrete paths"),
            "{artifact}"
        );
    }
}

#[test]
fn the_exemplar_round_trips_through_yaml_and_still_validates() {
    let f = ok_flow();
    let yaml = to_yaml(&f).unwrap();
    assert!(
        yaml.contains("runs-on") && yaml.contains("MELT_STEP_KIND"),
        "{yaml}"
    );
    let back = parse(&yaml).unwrap();
    assert_eq!(back, f);
    assert!(check(&yaml).is_ok());
}

#[test]
fn unknown_fields_and_bad_shapes_are_parse_errors_so_a_file_stays_valid_workctl_input() {
    let base = to_yaml(&ok_flow()).unwrap();
    let with_prompt = base.replacen("- id:", "- prompt: hello\n  id:", 1);
    assert!(
        parse(&with_prompt).is_err(),
        "prompt is not a runbook field"
    );
    for extra in [
        "expect: json",
        "branches: []",
        "container: x",
        "cache: []",
        "shell: bash",
        "working_directory: /tmp",
        "unknown_key: 1",
    ] {
        let text = base.replacen("- id:", &format!("- {extra}\n  id:"), 1);
        assert!(parse(&text).is_err(), "{extra}");
    }
    for bad in [
        "",
        "name: x",
        "steps: []",
        "name: 1\nsteps: 2",
        "- just\n- a list",
        "name: x\nsteps:\n  - id: 5",
    ] {
        assert!(check(bad).is_err(), "{bad:?}");
    }
    // Positive control: the same insertion with a field the format does allow parses fine, so the refusals above
    // are about the field and not about how the test edits the text.
    let known = base.replacen("- id:", "- timeout_minutes: 5\n  id:", 1);
    assert!(parse(&known).is_ok(), "{:?}", parse(&known).err());
    let top_extra = format!("{base}\nextra_top_level: true\n");
    assert!(parse(&top_extra).is_err());
}

#[test]
fn skipping_an_environment_is_refused() {
    // Cut the stage chain out of the way: prod no longer waits for the stage report.
    let mut f = ok_flow();
    step(&mut f, "prod:baseline")
        .needs
        .retain(|n| n != "stage:report");
    assert!(has(&f, "prod:baseline: skips stage"), "{:?}", problems(&f));

    // Stage that does not wait for ci.
    let mut f = ok_flow();
    step(&mut f, "stage:baseline").needs.clear();
    assert!(has(&f, "stage:baseline: skips ci"));

    // Prod that waits for only part of stage.
    let mut f = ok_flow();
    step(&mut f, "prod:baseline").needs = vec!["stage:preflight-live".into()];
    let text = problems(&f)
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("stage:report") && text.contains("stage:rehearse-rollback"),
        "names what was skipped: {text}"
    );
}

#[test]
fn every_stage_and_prod_step_must_follow_the_previous_environment_not_just_the_first() {
    let mut f = ok_flow();
    // A late prod step with a shortcut that bypasses the chain is fine only if it still comes after all of stage.
    step(&mut f, "prod:report").needs = vec!["prod:verify-postflight".into()];
    assert!(
        problems(&f).is_empty(),
        "closure through verify-postflight already covers stage"
    );
    // But a step that hangs off nothing is caught.
    step(&mut f, "prod:report").needs.clear();
    assert!(has(&f, "prod:report: skips stage"));
    // An added step in stage with no needs is caught too.
    let mut f = ok_flow();
    let mut extra = f.steps[5].clone();
    extra.id = "stage:extra-check".into();
    extra.run = vec!["melt runbook step stage:extra-check".into()];
    extra.needs.clear();
    f.steps.push(extra);
    assert!(has(&f, "stage:extra-check: skips ci"));
}

#[test]
fn an_added_production_step_must_follow_the_cutover_gate() {
    let mut flow = ok_flow();
    let mut hotfix = step(&mut flow, "prod:execute-rollout").clone();
    hotfix.id = "prod:hotfix".into();
    hotfix.run = vec!["melt runbook step prod:hotfix".into()];
    hotfix.needs = vec!["stage:report".into()];
    flow.steps.push(hotfix);
    assert!(has(
        &flow,
        "prod:hotfix: added production steps must come after prod:authorize-cutover"
    ));
}

#[test]
fn a_missing_catalog_step_is_refused() {
    for id in [
        "ci:image-provenance",
        "stage:rehearse-rollback",
        "prod:authorize-cutover",
        "prod:rollback-eager",
    ] {
        let mut f = ok_flow();
        f.steps.retain(|s| s.id != id);
        for s in &mut f.steps {
            s.needs.retain(|n| n != id);
        }
        assert!(
            has(&f, &format!("missing required step {id}")),
            "{id}: {:?}",
            problems(&f)
        );
    }
}

#[test]
fn a_runbook_may_add_steps_but_they_obey_the_rules() {
    let mut f = ok_flow();
    let mut extra = f
        .steps
        .iter()
        .find(|s| s.id == "prod:baseline")
        .unwrap()
        .clone();
    extra.id = "prod:notify".into();
    extra.run = vec!["melt runbook step prod:notify".into()];
    extra.needs = vec!["prod:verify-postflight".into()];
    f.steps.push(extra);
    assert_eq!(problems(&f), Vec::<Violation>::new());
    // A production run step without the cutover role is refused, catalog or not.
    let mut f = ok_flow();
    let mut deploy = f
        .steps
        .iter()
        .find(|s| s.id == "prod:execute-rollout")
        .unwrap()
        .clone();
    deploy.id = "prod:extra-deploy".into();
    deploy.run = vec!["melt runbook step prod:extra-deploy".into()];
    deploy.runs_on = vec!["env:prod".into()];
    deploy.secrets.clear();
    deploy.capabilities.clear();
    f.steps.push(deploy);
    assert!(has(&f, "a production run step must use role:cutover"));
}

#[test]
fn hosts_and_unknown_labels_are_refused() {
    for label in [
        "prod-db-01.example.com",
        "gpu",
        "env:qa",
        "role:admin",
        "host:10.0.0.4",
        "",
    ] {
        let mut f = ok_flow();
        step(&mut f, "ci:code-readiness").runs_on.push(label.into());
        assert!(has(&f, "is not allowed"), "{label:?}: {:?}", problems(&f));
    }
    let mut f = ok_flow();
    step(&mut f, "ci:code-readiness").runs_on = vec![];
    assert!(has(&f, "exactly one env: label"));
    let mut f = ok_flow();
    step(&mut f, "ci:code-readiness").runs_on = vec!["env:ci".into(), "env:stage".into()];
    assert!(has(&f, "exactly one env: label"));
}

#[test]
fn the_id_and_the_environment_label_must_agree() {
    let mut f = ok_flow();
    step(&mut f, "ci:code-readiness").runs_on = vec!["env:prod".into()];
    assert!(has(&f, "the id says ci but runs-on says prod"));
    for bad in [
        "code-readiness",
        "qa:thing",
        "ci:",
        "ci:Bad_Name",
        "ci:has space",
        ":x",
    ] {
        let mut f = ok_flow();
        step(&mut f, "ci:code-readiness").id = bad.into();
        assert!(has(&f, "step ids look like"), "{bad:?}");
    }
}

#[test]
fn cutover_steps_need_the_role_a_secret_reference_and_the_capability() {
    let mut f = ok_flow();
    step(&mut f, "prod:execute-migrate").secrets.clear();
    assert!(has(&f, "must name the secret it uses"));
    let mut f = ok_flow();
    step(&mut f, "prod:execute-migrate").capabilities.clear();
    assert!(has(&f, "go together"));
    let mut f = ok_flow();
    step(&mut f, "prod:execute-migrate").runs_on = vec!["env:prod".into()];
    assert!(has(&f, "must run on role:cutover"));
    let mut f = ok_flow();
    step(&mut f, "stage:baseline")
        .runs_on
        .push("role:cutover".into());
    assert!(has(&f, "only for env:prod"));
    let mut f = ok_flow();
    step(&mut f, "prod:baseline")
        .runs_on
        .push("role:cutover".into());
    assert!(has(&f, "must not run on role:cutover"));
}

#[test]
fn inline_secrets_are_refused_by_key_name_and_by_shape() {
    for (k, v) in [
        ("DB_PASSWORD", "hunter2"),
        ("API_TOKEN", "abc"),
        ("PRIVATE_THING", "x"),
        ("NOTE", "-----BEGIN PRIVATE KEY-----"),
        ("HEADER", "Authorization: Bearer abc.def"),
        ("GH", "ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
        ("AWS", "AKIAABCDEFGHIJKLMNOP"),
        ("MELT_CMD", "deploy --password hunter2"),
        ("MELT_CMD", "deploy --token=abc"),
        ("MELT_CMD", "deploy api_key=abc"),
    ] {
        let mut f = ok_flow();
        step(&mut f, "ci:code-readiness")
            .env
            .insert(k.into(), v.into());
        assert!(has(&f, "looks like a secret"), "{k}={v}");
    }
    let mut f = ok_flow();
    step(&mut f, "ci:code-readiness")
        .env
        .insert("TARGET_TAG".into(), "v1.5.0".into());
    assert!(problems(&f).is_empty(), "ordinary variables are fine");
}

/// A label, a change to apply to a step, and the text the resulting violation must contain.
type Case = (
    &'static str,
    Box<dyn Fn(&mut melt_runbook::Step)>,
    &'static str,
);

#[test]
fn melt_settings_are_checked_per_kind() {
    let cases: Vec<Case> = vec![
        (
            "kind missing",
            Box::new(|s| {
                s.env.remove("MELT_STEP_KIND");
            }),
            "MELT_STEP_KIND must be",
        ),
        (
            "kind wrong word",
            Box::new(|s| {
                s.env.insert("MELT_STEP_KIND".into(), "maybe".into());
            }),
            "MELT_STEP_KIND must be",
        ),
        (
            "command missing",
            Box::new(|s| {
                s.env.remove("MELT_CMD");
            }),
            "needs MELT_CMD",
        ),
        (
            "command blank",
            Box::new(|s| {
                s.env.insert("MELT_CMD".into(), "  ".into());
            }),
            "needs MELT_CMD",
        ),
        (
            "command has an unterminated quote",
            Box::new(|s| {
                s.env.insert("MELT_CMD".into(), "echo \"open".into());
            }),
            "MELT_CMD is invalid: unterminated quote",
        ),
        (
            "unknown setting",
            Box::new(|s| {
                s.env.insert("MELT_WHATEVER".into(), "1".into());
            }),
            "unknown melt setting",
        ),
        (
            "retry on non-check",
            Box::new(|s| {
                s.env.insert("MELT_RETRY".into(), "2".into());
            }),
            "MELT_RETRY is only for check",
        ),
        (
            "lower-case key",
            Box::new(|s| {
                s.env.insert("lower".into(), "1".into());
            }),
            "UPPER_SNAKE_CASE",
        ),
        (
            "timeout zero",
            Box::new(|s| s.timeout_minutes = Some(0)),
            "timeout_minutes",
        ),
        (
            "timeout huge",
            Box::new(|s| s.timeout_minutes = Some(1441)),
            "timeout_minutes",
        ),
        (
            "bad secret name",
            Box::new(|s| s.secrets.push("Bad Name".into())),
            "secret name",
        ),
    ];
    for (label, tweak, needle) in cases {
        let mut f = ok_flow();
        // ci:rehearse is a receipt, so it exercises the non-check paths.
        tweak(step(&mut f, "ci:rehearse"));
        assert!(has(&f, needle), "{label}: {:?}", problems(&f));
    }
    let mut f = ok_flow();
    step(&mut f, "ci:code-readiness")
        .env
        .insert("MELT_RETRY".into(), "6".into());
    assert!(has(&f, "MELT_RETRY must be 1 to 5"));
    step(&mut f, "ci:code-readiness")
        .env
        .insert("MELT_RETRY".into(), "3".into());
    assert!(!has(&f, "MELT_RETRY"), "a check step may retry");
}

#[test]
fn receipts_need_dependencies_a_bounded_lifetime_and_sane_globs() {
    for (k, v, needle) in [
        ("MELT_DEPENDS_ON", "", "MELT_DEPENDS_ON"),
        ("MELT_DEPENDS_ON", "crates/**", "MELT_DEPENDS_ON"),
        ("MELT_DEPENDS_ON", "app:/etc/passwd", "MELT_DEPENDS_ON"),
        ("MELT_DEPENDS_ON", "app:../secrets", "MELT_DEPENDS_ON"),
        ("MELT_DEPENDS_ON", "app:", "MELT_DEPENDS_ON"),
        ("MELT_TTL_HOURS", "0", "MELT_TTL_HOURS"),
        ("MELT_TTL_HOURS", "721", "MELT_TTL_HOURS"),
        ("MELT_TTL_HOURS", "soon", "MELT_TTL_HOURS"),
    ] {
        let mut f = ok_flow();
        step(&mut f, "ci:rehearse").env.insert(k.into(), v.into());
        assert!(has(&f, needle), "{k}={v}");
    }
    let mut f = ok_flow();
    step(&mut f, "ci:rehearse").env.remove("MELT_TTL_HOURS");
    assert!(has(&f, "MELT_TTL_HOURS from 1 to 720"));
    // A step the design fixes at 2 or 48 hours cannot be given a longer life, whatever a runbook says.
    for (id, cap) in [
        ("stage:baseline", 2),
        ("stage:preflight-live", 2),
        ("prod:baseline", 2),
        ("prod:preflight-live", 2),
        ("stage:backup-restore-proof", 48),
        ("stage:rehearse-twin", 48),
        ("stage:rehearse-rollback", 48),
    ] {
        let mut f = ok_flow();
        step(&mut f, id)
            .env
            .insert("MELT_TTL_HOURS".into(), (cap + 1).to_string());
        assert!(has(&f, &format!("from 1 to {cap}")), "{id} over {cap}");
        let mut f = ok_flow();
        step(&mut f, id)
            .env
            .insert("MELT_TTL_HOURS".into(), cap.to_string());
        assert!(!has(&f, "MELT_TTL_HOURS"), "{id} at {cap}");
        let mut f = ok_flow();
        step(&mut f, id)
            .env
            .insert("MELT_TTL_HOURS".into(), "1".into());
        assert!(!has(&f, "MELT_TTL_HOURS"), "{id} shorter is fine");
    }
    // Steps the design leaves open keep the general limit.
    let mut f = ok_flow();
    step(&mut f, "ci:rehearse")
        .env
        .insert("MELT_TTL_HOURS".into(), "720".into());
    assert!(!has(&f, "MELT_TTL_HOURS"));
    // Receipt-only settings on a non-receipt step.
    let mut f = ok_flow();
    step(&mut f, "ci:code-readiness")
        .env
        .insert("MELT_TTL_HOURS".into(), "5".into());
    assert!(has(&f, "only for receipt steps"));
}

#[test]
fn a_gate_waits_for_a_person_and_has_no_command() {
    let mut f = ok_flow();
    step(&mut f, "prod:authorize-cutover")
        .env
        .insert("MELT_CMD".into(), "melt do it".into());
    assert!(has(&f, "a gate has no MELT_CMD"));
}

#[test]
fn the_run_line_must_be_exactly_the_step_or_gate_command_for_its_own_id() {
    for (id, run) in [
        (
            "ci:code-readiness",
            vec!["melt runbook step ci:image-provenance".to_string()],
        ),
        (
            "ci:code-readiness",
            vec![
                "melt runbook step ci:code-readiness".to_string(),
                "echo extra".to_string(),
            ],
        ),
        ("ci:code-readiness", vec![]),
        (
            "ci:code-readiness",
            vec!["sh -c 'melt runbook step ci:code-readiness'".to_string()],
        ),
        (
            "prod:authorize-cutover",
            vec!["melt runbook step prod:authorize-cutover".to_string()],
        ),
        (
            "ci:code-readiness",
            vec!["melt runbook gate ci:code-readiness".to_string()],
        ),
    ] {
        let mut f = ok_flow();
        step(&mut f, id).run = run.clone();
        assert!(has(&f, "run must be exactly"), "{id} with {run:?}");
    }
}

#[test]
fn catalog_kinds_environments_and_conditions_are_fixed() {
    let mut f = ok_flow();
    let s = step(&mut f, "ci:image-provenance");
    s.env.insert("MELT_STEP_KIND".into(), "receipt".into());
    s.env.insert("MELT_DEPENDS_ON".into(), "app:x".into());
    s.env.insert("MELT_TTL_HOURS".into(), "5".into());
    assert!(has(&f, "this step must be a check step"));

    let mut f = ok_flow();
    step(&mut f, "prod:rollback-eager").if_condition = None;
    assert!(has(&f, "must have if: failure()"));
    step(&mut f, "prod:rollback-eager").if_condition = Some("always()".into());
    assert!(has(&f, "must have if: failure()"));
    let mut f = ok_flow();
    step(&mut f, "prod:report").if_condition = Some("failure()".into());
    assert!(has(&f, "only prod:rollback-eager may have an if condition"));
    let mut f = ok_flow();
    step(&mut f, "prod:rollback-eager")
        .needs
        .retain(|n| n != "prod:verify-postflight");
    step(&mut f, "prod:rollback-eager")
        .needs
        .push("prod:execute-rollout".into());
    assert!(has(&f, "must directly need prod:verify-postflight"));
}

#[test]
fn ordering_inside_an_environment_is_enforced() {
    let mut f = ok_flow();
    // Rollout no longer waits for the migration.
    step(&mut f, "prod:execute-rollout").needs = vec!["prod:authorize-cutover".into()];
    assert!(has(
        &f,
        "prod:execute-rollout: must come after prod:execute-migrate"
    ));
    let mut f = ok_flow();
    step(&mut f, "prod:execute-migrate")
        .needs
        .retain(|n| n != "prod:authorize-cutover");
    step(&mut f, "prod:execute-migrate")
        .needs
        .push("prod:preflight-live".into());
    assert!(
        has(
            &f,
            "prod:execute-migrate: must come after prod:authorize-cutover"
        ),
        "a migration cannot run before a human authorizes it"
    );
    let mut f = ok_flow();
    step(&mut f, "stage:report").needs = vec!["stage:preflight-live".into()];
    assert!(
        has(&f, "stage:report: must come after stage:rehearse-rollback"),
        "the stage report needs the rollback rehearsal"
    );
}

#[test]
fn ids_duplicates_dangling_references_self_needs_and_cycles_are_refused() {
    let mut f = ok_flow();
    let dup = f.steps[0].clone();
    f.steps.push(dup);
    assert!(has(&f, "duplicate step id"));
    let mut f = ok_flow();
    step(&mut f, "ci:code-readiness")
        .needs
        .push("ci:nonexistent".into());
    assert!(has(&f, "not a step in this file"));
    let mut f = ok_flow();
    step(&mut f, "ci:code-readiness")
        .needs
        .push("ci:code-readiness".into());
    assert!(has(&f, "cannot need itself"));
    let mut f = ok_flow();
    step(&mut f, "ci:code-readiness")
        .needs
        .push("ci:rehearse".into());
    assert!(has(&f, "form a cycle"));
    let mut f = ok_flow();
    step(&mut f, "ci:image-provenance")
        .needs
        .push("ci:code-readiness".into());
    assert!(has(&f, "twice"));
}

#[test]
fn names_and_sizes_are_bounded() {
    for bad in ["", "has space", "x/y", &"n".repeat(129)] {
        let mut f = ok_flow();
        f.name = bad.into();
        assert!(has(&f, "name must be"), "{bad:?}");
    }
    let mut f = ok_flow();
    f.steps.clear();
    assert!(has(&f, "between 1 and 200 steps"));
}

#[test]
fn every_problem_is_reported_in_one_pass() {
    let mut f = ok_flow();
    step(&mut f, "prod:baseline").needs.clear();
    step(&mut f, "ci:code-readiness")
        .runs_on
        .push("some-host".into());
    step(&mut f, "stage:report")
        .env
        .insert("MELT_CMD".into(), "x".into());
    f.steps.retain(|s| s.id != "prod:report");
    let all = problems(&f);
    assert!(all.len() >= 4, "{all:?}");
}

#[test]
fn a_host_step_may_not_clone_fetch_or_check_out_source() {
    let msg = "may not run git";
    for cmd in [
        "git clone https://example.com/app.git /srv/app",
        "/usr/bin/git fetch origin main",
        "git -C /srv/app checkout main",
        "sh -c 'cd /srv/app && git checkout main'",
        "sh -c 'git clone u'",
        "git status && git clone u /srv/app",
        "git --version; git fetch origin",
        "git -c advice.detachedHead=false fetch origin",
        "git pull",
    ] {
        let mut f = ok_flow();
        let s = step(&mut f, "stage:backup-restore-proof");
        s.env.insert("MELT_TARGET".into(), "host".into());
        s.env.insert("MELT_CMD".into(), cmd.into());
        let found: Vec<String> = problems(&f)
            .iter()
            .map(|v| v.to_string())
            .filter(|m| m.contains(msg))
            .collect();
        assert_eq!(found.len(), 1, "{cmd}: {found:?}");
        // It names the step.
        assert!(found[0].contains("stage:backup-restore-proof"), "{found:?}");
    }
}

#[test]
fn git_off_the_host_or_that_reads_only_is_not_refused() {
    let msg = "may not run git";
    for (target, cmd) in [
        ("runner", "git clone https://example.com/app.git /work/app"),
        ("host", "git --version"),
        ("host", "app-admin fetch-report"),
    ] {
        let mut f = ok_flow();
        let s = step(&mut f, "stage:backup-restore-proof");
        s.env.insert("MELT_TARGET".into(), target.into());
        s.env.insert("MELT_CMD".into(), cmd.into());
        assert!(!has(&f, msg), "{target} {cmd}: {:?}", problems(&f));
    }
}
