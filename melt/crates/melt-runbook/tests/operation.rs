//! The operation kind (docs/design/runbooks.md, "Runbook kinds" and "Runbooks run remotely"): a gate, the app's run
//! steps, then a check, on one environment, prod included. A host step reaches the host only over ssh, with the host
//! and the identity from the node's configuration. No test here reaches a real host: `ssh` is a stub on `PATH` that
//! records its arguments and runs nothing.

use melt_cred::kms::Kms;
use melt_runbook::catalog::{required_steps, RunbookKind};
use melt_runbook::engine::{roots, Attestor, Engine, FileSink, Outcome, SshTarget};
use melt_runbook::store::FileStore;
use melt_runbook::{check, exemplar, exemplar_of, to_yaml, validate, Env, Flow, Step, Violation};
use melt_worker::spawn::Limits;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const DIGEST: &str = "sha256:bbbbbbbb";

fn messages(f: &Flow) -> Vec<String> {
    validate(f).iter().map(|v| v.to_string()).collect()
}

fn step<'a>(f: &'a mut Flow, id: &str) -> &'a mut Step {
    f.steps
        .iter_mut()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no step {id}"))
}

fn added(id: &str, kind: &str, cmd: &str) -> Step {
    let env = id.split(':').next().unwrap();
    Step {
        id: id.into(),
        run: vec![format!("melt runbook step {id}")],
        runs_on: vec![format!("env:{env}")],
        env: BTreeMap::from([
            ("MELT_STEP_KIND".to_string(), kind.to_string()),
            ("MELT_CMD".to_string(), cmd.to_string()),
        ]),
        ..Step::default()
    }
}

#[test]
fn the_operation_catalog_is_a_gate_then_a_check_and_its_name_declares_it() {
    let ids: Vec<String> = required_steps(RunbookKind::Operation, Env::Prod)
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, ["prod:authorize-operation", "prod:verify-operation"]);
    assert_eq!(RunbookKind::of_runbook("operation"), RunbookKind::Operation);
    assert_eq!(
        RunbookKind::of_runbook("operation-disable-user"),
        RunbookKind::Operation
    );
    assert_eq!(RunbookKind::of_runbook("operations"), RunbookKind::Upgrade);
}

#[test]
fn a_valid_prod_operation_passes() {
    for env in [Env::Dev, Env::Ci, Env::Stage, Env::Prod] {
        let f = exemplar_of(RunbookKind::Operation, env, "operation-add-user");
        assert_eq!(validate(&f), Vec::<Violation>::new(), "{}", env.name());
        assert!(check(&to_yaml(&f).unwrap()).is_ok(), "{}", env.name());
    }
    let f = exemplar_of(RunbookKind::Operation, Env::Prod, "operation-add-user");
    let ids: Vec<&str> = f.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "prod:authorize-operation",
            "prod:operate",
            "prod:verify-operation"
        ]
    );
    // Approving a prod operation needs the cutover role, and its run step runs on it, on the host.
    let gate = &f.steps[0];
    assert!(gate.runs_on.contains(&"role:cutover".to_string()));
    assert!(f.steps[1].on_host());

    // A prod operation with app-defined run steps, written by hand.
    let yaml = "\
name: operation-disable-user
steps:
  - id: prod:authorize-operation
    run: [\"melt runbook gate prod:authorize-operation\"]
    runs-on: [env:prod, role:cutover]
    secrets: [cutover-token]
    capabilities: [cutover]
    env: {MELT_STEP_KIND: gate}
  - id: prod:disable-user
    run: [\"melt runbook step prod:disable-user\"]
    needs: [prod:authorize-operation]
    runs-on: [env:prod, role:cutover]
    secrets: [cutover-token]
    capabilities: [cutover]
    env: {MELT_STEP_KIND: run, MELT_TARGET: host, MELT_CMD: \"app-admin user disable alice\", USER_EMAIL: alice@example.com}
  - id: prod:verify-operation
    run: [\"melt runbook step prod:verify-operation\"]
    needs: [prod:disable-user]
    runs-on: [env:prod]
    env: {MELT_STEP_KIND: check, MELT_TARGET: host, MELT_CMD: \"app-admin user show alice --disabled\"}
";
    check(yaml).unwrap_or_else(|v| panic!("{v:?}"));
}

#[test]
fn melt_runbook_emit_operation_prints_a_valid_exemplar() {
    let f = exemplar("operation");
    assert_eq!(validate(&f), Vec::<Violation>::new());
    let text = to_yaml(&f).unwrap();
    assert!(check(&text).is_ok());
    assert!(text.contains("dev:authorize-operation"), "{text}");
    assert!(text.contains("MELT_TARGET: host"), "{text}");
}

/// The gate-order test the defeat run breaks: on prod, a step that reaches the host before the gate is refused.
#[test]
fn a_host_step_before_the_gate_is_refused() {
    let mut f = exemplar_of(RunbookKind::Operation, Env::Prod, "operation-add-user");
    let mut probe = added("prod:user-count", "check", "app-admin user count");
    probe.env.insert("MELT_TARGET".into(), "host".into());
    f.steps.insert(0, probe.clone());
    assert_eq!(
        messages(&f),
        ["step prod:user-count: a prod step that reaches the host must come after prod:authorize-operation, so a person approves first"]
    );
    // The same probe after the gate passes.
    f.steps[0].needs = vec!["prod:authorize-operation".into()];
    assert_eq!(validate(&f), Vec::<Violation>::new());

    // A run step before the gate is refused on every environment, on the host or not.
    for env in [Env::Dev, Env::Prod] {
        let mut f = exemplar_of(RunbookKind::Operation, env, "operation-add-user");
        step(&mut f, &format!("{}:operate", env.name()))
            .needs
            .clear();
        assert!(
            messages(&f).iter().any(|m| m.contains(&format!(
                "an operation's run step must come after {}:authorize-operation",
                env.name()
            ))),
            "{:?}",
            messages(&f)
        );
    }
}

#[test]
fn the_check_comes_after_every_run_step_and_an_operation_needs_one() {
    let mut f = exemplar_of(RunbookKind::Operation, Env::Stage, "operation-x");
    let mut extra = added("stage:second", "run", "app-admin x");
    extra.needs = vec!["stage:authorize-operation".into()];
    f.steps.insert(2, extra);
    assert!(
        messages(&f)
            .iter()
            .any(|m| m.contains("must come after the run step stage:second")),
        "{:?}",
        messages(&f)
    );

    let mut f = exemplar_of(RunbookKind::Operation, Env::Stage, "operation-x");
    f.steps.retain(|s| s.id != "stage:operate");
    step(&mut f, "stage:verify-operation").needs = vec!["stage:authorize-operation".into()];
    assert!(
        messages(&f)
            .iter()
            .any(|m| m.contains("needs at least one run step")),
        "{:?}",
        messages(&f)
    );
}

#[test]
fn a_two_environment_operation_is_refused() {
    let mut f = exemplar_of(RunbookKind::Operation, Env::Prod, "operation-add-user");
    let mut stage = added("stage:warm-up", "check", "true");
    stage.needs.clear();
    f.steps.insert(0, stage);
    step(&mut f, "prod:authorize-operation")
        .needs
        .push("stage:warm-up".into());
    assert!(
        messages(&f).iter().any(|m| m.contains(
            "a operation runbook runs in one environment, but its steps name stage, prod"
        )),
        "{:?}",
        messages(&f)
    );
}

#[test]
fn an_upgrade_still_needs_its_full_chain() {
    // A prod-only runbook whose name does not declare operation is an upgrade, and misses ci and stage.
    let mut f = exemplar_of(RunbookKind::Operation, Env::Prod, "add-user");
    f.name = "app-add-user".into();
    let m = messages(&f);
    assert!(
        m.iter()
            .any(|m| m == "missing required step ci:code-readiness"),
        "{m:?}"
    );
    assert!(
        m.iter().any(|m| m == "missing required step stage:report"),
        "{m:?}"
    );
    // And an upgrade's added prod step still waits for the cutover gate, not an operation gate.
    let mut f = exemplar("app-upgrade");
    let mut extra = added("prod:extra", "check", "true");
    extra.needs = vec!["prod:baseline".into()];
    f.steps.push(extra);
    assert!(
        messages(&f)
            .iter()
            .any(|m| m.contains("added production steps must come after prod:authorize-cutover")),
        "{:?}",
        messages(&f)
    );
    // The other kinds still may not touch prod.
    let f = exemplar_of(RunbookKind::Rebuild, Env::Prod, "rebuild-prod");
    assert!(messages(&f)
        .iter()
        .any(|m| m.contains("may not touch prod")));
}

#[test]
fn the_host_comes_from_configuration_never_from_the_runbook() {
    let base = exemplar_of(RunbookKind::Operation, Env::Dev, "operation-x");
    let mut f = base.clone();
    step(&mut f, "dev:operate")
        .env
        .insert("MELT_RUNBOOK_SSH_HOST".into(), "evil-host".into());
    assert!(
        messages(&f)
            .iter()
            .any(|m| m.contains("unknown melt setting MELT_RUNBOOK_SSH_HOST")),
        "{:?}",
        messages(&f)
    );
    for cmd in ["ssh root@prod-host app-admin", "/usr/bin/scp a b"] {
        let mut f = base.clone();
        step(&mut f, "dev:operate")
            .env
            .insert("MELT_CMD".into(), cmd.into());
        assert!(
            messages(&f)
                .iter()
                .any(|m| m.contains("may not call ssh itself")),
            "{cmd}: {:?}",
            messages(&f)
        );
    }
    let mut f = base.clone();
    step(&mut f, "dev:operate")
        .env
        .insert("MELT_TARGET".into(), "prod-host".into());
    assert!(messages(&f)
        .iter()
        .any(|m| m.contains("MELT_TARGET must be runner or host")));
    let mut f = base.clone();
    step(&mut f, "dev:authorize-operation")
        .env
        .insert("MELT_TARGET".into(), "host".into());
    assert!(messages(&f)
        .iter()
        .any(|m| m.contains("a gate waits for a person")));

    let read = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };
    assert!(SshTarget::from_config(&read(&[])).is_err());
    assert!(SshTarget::from_config(&read(&[
        ("MELT_RUNBOOK_SSH_HOST", "-oProxyCommand=x"),
        ("MELT_RUNBOOK_SSH_IDENTITY", "/k")
    ]))
    .is_err());
    assert!(SshTarget::from_config(&read(&[
        ("MELT_RUNBOOK_SSH_HOST", "ops@h"),
        ("MELT_RUNBOOK_SSH_IDENTITY", "relative/key")
    ]))
    .is_err());
    let t = SshTarget::from_config(&read(&[
        ("MELT_RUNBOOK_SSH_HOST", "ops@h"),
        ("MELT_RUNBOOK_SSH_IDENTITY", "/k"),
        ("MELT_RUNBOOK_SSH_PORT", "2222"),
    ]))
    .unwrap();
    assert_eq!(t.port, Some(2222));
}

#[test]
fn the_remote_command_quotes_every_word_for_the_remote_shell() {
    let t = SshTarget {
        host: "h".into(),
        identity: "/k".into(),
        port: None,
        known_hosts: None,
    };
    let words: Vec<String> = ["printf", "%s|", "it's", "a b", "$(id)", ";", "\\"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let args = t.args(&[], &words);
    let remote = args.last().unwrap();
    // A local POSIX shell stands in for the remote one, to read the quoted command back. It runs printf only.
    let out = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(remote)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "it's|a b|$(id)|;|\\|"
    );
}

struct Lab {
    dir: PathBuf,
    vars: BTreeMap<String, String>,
}

impl Lab {
    fn new(tag: &str) -> Lab {
        let dir = std::env::temp_dir().join(format!("melt-rb-op-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        // The ssh test double: it records its arguments, NUL separated, and runs nothing.
        let log = dir.join("ssh.args");
        let stub = dir.join("bin/ssh");
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\0' \"$a\"; done > '{}'\nexit 0\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let vars = BTreeMap::from([
            (
                "PATH".to_string(),
                format!("{}:/usr/bin:/bin", dir.join("bin").display()),
            ),
            (
                "CUTOVER_TOKEN".to_string(),
                "test-cutover-secret".to_string(),
            ),
        ]);
        Lab { dir, vars }
    }

    fn engine<'a>(&self, flow: &'a Flow, env: Env) -> Engine<'a> {
        let vars = self.vars.clone();
        Engine {
            flow,
            node_env: env,
            node_name: format!("{}-runner", env.name()),
            digest: DIGEST.into(),
            store: Box::new(
                FileStore::new(
                    &self.dir.join("records"),
                    Arc::new(Kms::new(vec![(1, [7u8; 32])]).unwrap()),
                )
                .unwrap(),
            ),
            roots: roots(&[]),
            sink: Box::new(FileSink(self.dir.join("events.jsonl"))),
            clock: Arc::new(|| 1_800_000_000),
            limits: Limits {
                timeout: Duration::from_secs(20),
                max_output: 4096,
            },
            operator: "test-operator".into(),
            process_env: Box::new(move |k| vars.get(k).cloned()),
        }
    }

    fn ssh_args(&self) -> Option<Vec<String>> {
        let bytes = fs::read(self.dir.join("ssh.args")).ok()?;
        Some(
            bytes
                .split(|b| *b == 0)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8(a.to_vec()).unwrap())
                .collect(),
        )
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn approve(lab: &Lab, flow: &Flow, env: Env) {
    let gate = format!("{}:authorize-operation", env.name());
    assert_eq!(lab.engine(flow, env).run_gate(&gate), Outcome::Parked);
    let person = Attestor {
        id: "alice".into(),
        human: true,
        scopes: vec!["cutover".into()],
    };
    assert_eq!(
        lab.engine(flow, env)
            .attest(&gate, &person, "approved adding a user"),
        Outcome::Passed
    );
    assert_eq!(lab.engine(flow, env).run_gate(&gate), Outcome::Passed);
}

#[test]
fn a_host_step_runs_its_command_over_ssh_and_never_locally() {
    let mut lab = Lab::new("ssh");
    lab.vars
        .insert("MELT_RUNBOOK_SSH_HOST".into(), "ops@prod-host".into());
    lab.vars.insert(
        "MELT_RUNBOOK_SSH_IDENTITY".into(),
        "/etc/melt/ops-key".into(),
    );
    let marker = lab.dir.join("ran-here");
    let mut flow = exemplar_of(RunbookKind::Operation, Env::Prod, "operation-add-user");
    let op = step(&mut flow, "prod:operate");
    op.env
        .insert("MELT_CMD".into(), format!("touch {}", marker.display()));
    op.env
        .insert("USER_EMAIL".into(), "alice@example.com".into());
    step(&mut flow, "prod:verify-operation")
        .env
        .insert("MELT_CMD".into(), "true".into());

    // Nothing reaches the host before a person approves.
    assert!(matches!(
        lab.engine(&flow, Env::Prod).run_step("prod:operate"),
        Outcome::Refused(m) if m.contains("prod:authorize-operation")
    ));
    assert_eq!(lab.ssh_args(), None);

    approve(&lab, &flow, Env::Prod);
    assert_eq!(
        lab.engine(&flow, Env::Prod).run_step("prod:operate"),
        Outcome::Passed
    );
    assert!(
        !marker.exists(),
        "the command ran on the runner, not the host"
    );
    let args = lab.ssh_args().expect("ssh was called");
    let at = |flag: &str| args.iter().position(|a| a == flag).unwrap();
    assert_eq!(args[at("-i") + 1], "/etc/melt/ops-key");
    assert!(args.contains(&"BatchMode=yes".to_string()), "{args:?}");
    assert_eq!(args[at("--") + 1], "ops@prod-host");
    let remote = &args[at("--") + 2];
    assert_eq!(at("--") + 3, args.len(), "one remote command: {args:?}");
    assert!(
        remote.ends_with(&format!("'touch' '{}'", marker.display())),
        "{remote}"
    );
    assert!(
        remote.contains(&format!("'TARGET_DIGEST={DIGEST}'")),
        "{remote}"
    );
    assert!(
        remote.contains("'USER_EMAIL=alice@example.com'"),
        "{remote}"
    );
    assert!(
        !args.iter().any(|a| a.contains("test-cutover-secret")),
        "a secret never goes on the ssh command line: {args:?}"
    );

    // The check runs on the runner, as a check with no MELT_TARGET does.
    assert_eq!(
        lab.engine(&flow, Env::Prod)
            .run_step("prod:verify-operation"),
        Outcome::Passed
    );
}

#[test]
fn a_host_step_without_ssh_configuration_fails_and_runs_nothing() {
    let lab = Lab::new("noconf");
    let marker = lab.dir.join("ran-here");
    let mut flow = exemplar_of(RunbookKind::Operation, Env::Dev, "operation-add-user");
    step(&mut flow, "dev:operate")
        .env
        .insert("MELT_CMD".into(), format!("touch {}", marker.display()));
    approve(&lab, &flow, Env::Dev);
    match lab.engine(&flow, Env::Dev).run_step("dev:operate") {
        Outcome::Failed(m) => assert!(m.contains("MELT_RUNBOOK_SSH_HOST"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(!marker.exists());
    assert_eq!(lab.ssh_args(), None);
}

/// A lab whose `ssh` stub stands in for the app on the host: it appends each remote command to `ssh.log`, one line
/// each, and runs nothing. A command naming `step-two` fails once while the file `fail-once` exists.
fn host_lab(tag: &str) -> Lab {
    let mut lab = Lab::new(tag);
    lab.vars
        .insert("MELT_RUNBOOK_SSH_HOST".into(), "ops@dev-host".into());
    lab.vars.insert(
        "MELT_RUNBOOK_SSH_IDENTITY".into(),
        "/etc/melt/ops-key".into(),
    );
    let log = lab.dir.join("ssh.log");
    let fail_once = lab.dir.join("fail-once");
    let stub = lab.dir.join("bin/ssh");
    fs::write(
        &stub,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do last=\"$a\"; done\nprintf '%s\\n' \"$last\" >> '{log}'\n\
             case \"$last\" in *step-two*) if [ -e '{fail}' ]; then rm '{fail}'; exit 1; fi;; esac\nexit 0\n",
            log = log.display(),
            fail = fail_once.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    lab
}

fn host_log(lab: &Lab) -> Vec<String> {
    fs::read_to_string(lab.dir.join("ssh.log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// A dev operation whose one run step runs `cmd` on the host, and whose check runs on the runner.
fn host_operation(name: &str, cmd: &str) -> Flow {
    let mut f = exemplar_of(RunbookKind::Operation, Env::Dev, name);
    step(&mut f, "dev:operate")
        .env
        .insert("MELT_CMD".into(), cmd.into());
    step(&mut f, "dev:verify-operation")
        .env
        .insert("MELT_CMD".into(), "true".into());
    assert_eq!(validate(&f), Vec::<Violation>::new());
    f
}

/// A person approves the operation again. The gate may already pass on an earlier approval: a new one replaces it.
fn approve_now(lab: &Lab, flow: &Flow, note: &str) {
    let person = Attestor {
        id: "alice".into(),
        human: true,
        scopes: vec![],
    };
    assert_eq!(
        lab.engine(flow, Env::Dev)
            .attest("dev:authorize-operation", &person, note),
        Outcome::Passed
    );
    assert_eq!(
        lab.engine(flow, Env::Dev)
            .run_gate("dev:authorize-operation"),
        Outcome::Passed
    );
}

/// The test the defeat run breaks: disable, enable, then disable the same user, each under its own approval. Every
/// approval runs its run step, so the user ends disabled. With the approval binding dropped, the second disable is
/// skipped by the first one's record and the user is left enabled.
#[test]
fn each_approval_of_an_operation_runs_its_run_steps() {
    let lab = host_lab("repeat");
    let disable = host_operation("operation-disable-user", "app-admin user disable alice");
    let enable = host_operation("operation-enable-user", "app-admin user enable alice");
    let mut outcomes = Vec::new();
    for (flow, note) in [
        (&disable, "disable alice"),
        (&enable, "enable alice again"),
        (&disable, "disable alice again"),
    ] {
        approve_now(&lab, flow, note);
        outcomes.push(lab.engine(flow, Env::Dev).run_step("dev:operate"));
        assert_eq!(
            lab.engine(flow, Env::Dev).run_step("dev:verify-operation"),
            Outcome::Passed
        );
    }
    let log = host_log(&lab);
    assert!(
        log.last().is_some_and(|l| l.ends_with("'disable' 'alice'")),
        "the user was left enabled: the host saw {log:?}"
    );
    assert_eq!(log.len(), 3, "{log:?}");
    assert_eq!(
        outcomes,
        [Outcome::Passed, Outcome::Passed, Outcome::Passed]
    );

    // Without a new approval, rerunning the flow is a resume under the third approval: nothing reaches the host again.
    assert_eq!(
        lab.engine(&disable, Env::Dev).run_step("dev:operate"),
        Outcome::SkippedByReceipt
    );
    assert_eq!(host_log(&lab).len(), 3);
}

/// A resume within one approval still skips the run steps that finished, and a later approval runs them all again.
#[test]
fn a_resume_under_the_same_approval_skips_the_finished_run_steps() {
    let lab = host_lab("resume");
    let mut flow = host_operation("operation-two-steps", "app-admin step-one");
    let mut two = added("dev:step-two", "run", "app-admin step-two");
    two.needs = vec!["dev:operate".into()];
    two.env.insert("MELT_TARGET".into(), "host".into());
    flow.steps.insert(2, two);
    step(&mut flow, "dev:verify-operation").needs = vec!["dev:step-two".into()];
    assert_eq!(validate(&flow), Vec::<Violation>::new());
    fs::write(lab.dir.join("fail-once"), "").unwrap();

    approve_now(&lab, &flow, "run both steps");
    let run = |id: &str| lab.engine(&flow, Env::Dev).run_step(id);
    assert_eq!(run("dev:operate"), Outcome::Passed);
    assert!(matches!(run("dev:step-two"), Outcome::Failed(_)));
    // The flow is rerun under the same approval: the finished step is skipped, the failed one runs.
    assert_eq!(run("dev:operate"), Outcome::SkippedByReceipt);
    assert_eq!(run("dev:step-two"), Outcome::Passed);
    assert_eq!(run("dev:verify-operation"), Outcome::Passed);
    let log = host_log(&lab);
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(log[0].ends_with("'app-admin' 'step-one'"), "{log:?}");
    assert!(log[1].ends_with("'app-admin' 'step-two'"), "{log:?}");
    assert!(log[2].ends_with("'app-admin' 'step-two'"), "{log:?}");

    // A later approval: no step counts as done until it runs under it, so the second step waits for the first.
    approve_now(&lab, &flow, "run both steps again");
    assert!(matches!(
        run("dev:step-two"),
        Outcome::Refused(m) if m.contains("dev:operate has not passed")
    ));
    assert_eq!(run("dev:operate"), Outcome::Passed);
    assert_eq!(run("dev:step-two"), Outcome::Passed);
    assert_eq!(host_log(&lab).len(), 5);
}
