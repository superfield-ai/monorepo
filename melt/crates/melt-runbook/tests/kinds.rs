//! Runbook kinds and the dev environment (docs/design/runbooks.md, "Runbook kinds"): one valid runbook per kind
//! passes, each kind missing any required step fails naming it, and a dev runbook passes.

use melt_runbook::catalog::{required_steps, RunbookKind};
use melt_runbook::{check, exemplar, exemplar_of, to_yaml, validate, Env, Flow, Violation};

const SINGLE_ENV_KINDS: [RunbookKind; 5] = [
    RunbookKind::Initialization,
    RunbookKind::Deployment,
    RunbookKind::Rebuild,
    RunbookKind::BackupRestore,
    RunbookKind::Recovery,
];

fn has(f: &Flow, needle: &str) -> bool {
    validate(f).iter().any(|v| v.to_string().contains(needle))
}

fn step<'a>(f: &'a mut Flow, id: &str) -> &'a mut melt_runbook::Step {
    f.steps
        .iter_mut()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no step {id}"))
}

#[test]
fn one_valid_runbook_per_kind_passes() {
    for kind in RunbookKind::ALL {
        let f = exemplar(kind.name());
        assert_eq!(validate(&f), Vec::<Violation>::new(), "{}", kind.name());
        // Through YAML too, the way `melt runbook validate` reads a file.
        assert!(check(&to_yaml(&f).unwrap()).is_ok(), "{}", kind.name());
    }
    for kind in SINGLE_ENV_KINDS {
        for env in [Env::Dev, Env::Ci, Env::Stage] {
            let f = exemplar_of(kind, env, &format!("{}-host", kind.name()));
            assert_eq!(
                validate(&f),
                Vec::<Violation>::new(),
                "{} on {}",
                kind.name(),
                env.name()
            );
            assert!(f
                .steps
                .iter()
                .all(|s| s.runs_on == [format!("env:{}", env.name())]));
        }
    }
}

#[test]
fn each_kind_missing_a_required_step_fails_naming_it() {
    for kind in RunbookKind::ALL {
        let required = required_steps(kind, Env::Dev);
        // An operation's catalog is a gate and a check, with the app's own run steps between them.
        let least = if kind == RunbookKind::Operation { 2 } else { 4 };
        assert!(required.len() >= least, "{}", kind.name());
        for r in &required {
            let mut f = exemplar(kind.name());
            f.steps.retain(|s| s.id != r.id);
            for s in &mut f.steps {
                s.needs.retain(|n| n != &r.id);
            }
            assert!(
                has(&f, &format!("missing required step {}", r.id)),
                "{} without {}: {:?}",
                kind.name(),
                r.id,
                validate(&f)
            );
        }
    }
}

#[test]
fn the_required_steps_of_each_kind_are_the_ones_the_design_names() {
    let ids = |k: RunbookKind| -> Vec<String> {
        required_steps(k, Env::Dev)
            .into_iter()
            .map(|r| r.id)
            .collect()
    };
    assert_eq!(
        ids(RunbookKind::Initialization),
        [
            "dev:host-readiness",
            "dev:init-secrets",
            "dev:seed-database",
            "dev:verify-health"
        ]
    );
    assert_eq!(
        ids(RunbookKind::Deployment),
        [
            "dev:image-provenance",
            "dev:preflight",
            "dev:deploy",
            "dev:verify-postflight"
        ]
    );
    assert_eq!(
        ids(RunbookKind::Rebuild),
        [
            "dev:baseline",
            "dev:backup-snapshot",
            "dev:teardown",
            "dev:deploy",
            "dev:verify-postflight"
        ]
    );
    assert_eq!(
        ids(RunbookKind::BackupRestore),
        [
            "dev:baseline",
            "dev:backup-snapshot",
            "dev:authorize-restore",
            "dev:restore",
            "dev:verify-postflight"
        ]
    );
    assert_eq!(
        ids(RunbookKind::Recovery),
        [
            "dev:baseline",
            "dev:authorize-recovery",
            "dev:restore-known-good",
            "dev:verify-postflight",
            "dev:report"
        ]
    );
    assert_eq!(
        ids(RunbookKind::Operation),
        ["dev:authorize-operation", "dev:verify-operation"]
    );
    assert_eq!(ids(RunbookKind::Upgrade).len(), 20);
}

#[test]
fn a_dev_runbook_written_by_hand_passes() {
    let yaml = "\
name: deployment-dev-host
steps:
  - id: dev:image-provenance
    run: [\"melt runbook step dev:image-provenance\"]
    runs-on: [env:dev]
    env: {MELT_STEP_KIND: check, MELT_CMD: \"melt check image-provenance\"}
  - id: dev:preflight
    run: [\"melt runbook step dev:preflight\"]
    needs: [dev:image-provenance]
    runs-on: [env:dev]
    env: {MELT_STEP_KIND: check, MELT_CMD: \"melt deploy plan deploy/dev.yaml\", MELT_RETRY: \"3\"}
  - id: dev:deploy
    run: [\"melt runbook step dev:deploy\"]
    needs: [dev:preflight]
    runs-on: [env:dev]
    env: {MELT_STEP_KIND: run, MELT_CMD: \"melt deploy deploy/dev.yaml\"}
  - id: dev:verify-postflight
    run: [\"melt runbook step dev:verify-postflight\"]
    needs: [dev:deploy]
    runs-on: [env:dev]
    env: {MELT_STEP_KIND: check, MELT_CMD: \"melt deploy status deploy/dev.yaml\"}
  - id: dev:seed-demo-data
    run: [\"melt runbook step dev:seed-demo-data\"]
    needs: [dev:verify-postflight]
    runs-on: [env:dev]
    env: {MELT_STEP_KIND: run, MELT_CMD: \"melt migrate schema --file db/demo.json\"}
";
    let flow = check(yaml).unwrap_or_else(|v| panic!("{v:?}"));
    assert_eq!(RunbookKind::of_runbook(&flow.name), RunbookKind::Deployment);
}

#[test]
fn dev_comes_before_ci_in_promotion_order() {
    assert!(Env::Dev < Env::Ci);
    assert_eq!(Env::Ci.previous(), Some(Env::Dev));
    assert_eq!(Env::Dev.previous(), None);
    assert_eq!(Env::parse("dev"), Some(Env::Dev));

    // An upgrade that adds a dev step must run every ci step after it.
    let mut f = exemplar("upgrade-v2");
    let mut dev = f.steps[0].clone();
    dev.id = "dev:smoke".into();
    dev.run = vec!["melt runbook step dev:smoke".into()];
    dev.runs_on = vec!["env:dev".into()];
    dev.needs.clear();
    f.steps.insert(0, dev);
    assert!(has(&f, "skips dev"), "{:?}", validate(&f));
    step(&mut f, "ci:code-readiness")
        .needs
        .push("dev:smoke".into());
    assert_eq!(validate(&f), Vec::<Violation>::new());
}

#[test]
fn only_an_upgrade_may_touch_production() {
    let f = exemplar_of(RunbookKind::Deployment, Env::Prod, "deployment-prod");
    assert!(has(&f, "may not touch prod"), "{:?}", validate(&f));
}

#[test]
fn a_single_environment_kind_runs_in_one_environment() {
    let mut f = exemplar("rebuild");
    let last = f.steps.last_mut().unwrap();
    last.id = "ci:verify-postflight".into();
    last.run = vec!["melt runbook step ci:verify-postflight".into()];
    last.runs_on = vec!["env:ci".into()];
    assert!(has(&f, "runs in one environment"), "{:?}", validate(&f));
}

#[test]
fn a_kind_step_keeps_its_kind_and_its_order() {
    let mut f = exemplar("backup-restore");
    let s = step(&mut f, "dev:authorize-restore");
    s.env.insert("MELT_STEP_KIND".into(), "check".into());
    s.env.insert("MELT_CMD".into(), "true".into());
    s.run = vec!["melt runbook step dev:authorize-restore".into()];
    assert!(has(&f, "must be a gate step"), "{:?}", validate(&f));

    let mut f = exemplar("backup-restore");
    step(&mut f, "dev:restore").needs.clear();
    assert!(
        has(&f, "must come after dev:authorize-restore"),
        "{:?}",
        validate(&f)
    );
}

#[test]
fn a_kind_baseline_receipt_lives_at_most_two_hours() {
    let mut f = exemplar("recovery");
    step(&mut f, "dev:baseline")
        .env
        .insert("MELT_TTL_HOURS".into(), "3".into());
    assert!(has(&f, "MELT_TTL_HOURS from 1 to 2"), "{:?}", validate(&f));
}
