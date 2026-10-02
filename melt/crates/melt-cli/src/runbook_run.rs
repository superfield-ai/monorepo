//! `melt runbook step|gate|attest|status`. A step's command line carries only the step id, so the rest of the
//! context comes from settings the node is deployed with. A missing or bad setting is an error, never a default.

use melt_cred::keyfile;
use melt_runbook::catalog;
use melt_runbook::engine::{roots, system_clock, Attestor, Engine, FileSink, Outcome};
use melt_runbook::model::Env;
use melt_runbook::store::{FileStore, RecordKind};
use melt_runbook::{check, Flow, Kind};
use melt_worker::spawn::Limits;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq)]
pub struct Settings {
    pub runbook: PathBuf,
    pub env: Env,
    pub digest: String,
    pub keyfile: PathBuf,
    pub state_dir: PathBuf,
    pub node: String,
    pub repos: BTreeMap<String, PathBuf>,
}

impl Settings {
    /// Read the settings through `get`, so tests need not touch the process environment.
    pub fn read(get: &dyn Fn(&str) -> Option<String>) -> Result<Settings, String> {
        let need = |k: &str| {
            get(k)
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| format!("{k} is not set"))
        };
        let env_name = need("MELT_ENV")?;
        let env = Env::parse(&env_name)
            .ok_or_else(|| format!("MELT_ENV must be ci, stage, or prod, not {env_name:?}"))?;
        let mut repos = BTreeMap::new();
        for pair in get("MELT_REPOS")
            .unwrap_or_default()
            .split(',')
            .filter(|p| !p.trim().is_empty())
        {
            let (name, path) = pair
                .split_once('=')
                .ok_or_else(|| format!("MELT_REPOS entry {pair:?} must be name=path"))?;
            if name.trim().is_empty() || path.trim().is_empty() {
                return Err(format!("MELT_REPOS entry {pair:?} must be name=path"));
            }
            repos.insert(name.trim().to_string(), PathBuf::from(path.trim()));
        }
        let digest = need("MELT_DIGEST")?;
        if digest.strip_prefix("sha256:").is_none_or(|hex| {
            hex.len() != 64
                || !hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }) {
            return Err(
                "MELT_DIGEST must be sha256: followed by 64 lowercase hex characters".into(),
            );
        }
        Ok(Settings {
            runbook: need("MELT_RUNBOOK")?.into(),
            env,
            digest,
            keyfile: need("MELT_KEYFILE")?.into(),
            state_dir: need("MELT_STATE_DIR")?.into(),
            node: get("MELT_NODE")
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| format!("{}-node", env.name())),
            repos,
        })
    }
}

/// What the person at the terminal said. Only a person at a terminal is a human: an agent or a script has no tty.
pub struct Operator {
    pub id: String,
    pub scopes: Vec<String>,
    pub human: bool,
}

fn open(s: &Settings) -> Result<(Flow, Arc<melt_cred::kms::Kms>), String> {
    let text = std::fs::read_to_string(&s.runbook)
        .map_err(|e| format!("cannot read {}: {e}", s.runbook.display()))?;
    let flow = check(&text).map_err(|v| {
        v.iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    let kms = keyfile::load(&s.keyfile).map_err(|e| format!("key file: {e}"))?;
    Ok((flow, Arc::new(kms)))
}

fn engine<'a>(
    s: &Settings,
    flow: &'a Flow,
    kms: Arc<melt_cred::kms::Kms>,
    operator: &str,
) -> Result<Engine<'a>, String> {
    let pairs: Vec<(&str, &Path)> = s
        .repos
        .iter()
        .map(|(n, p)| (n.as_str(), p.as_path()))
        .collect();
    Ok(Engine {
        flow,
        node_env: s.env,
        node_name: s.node.clone(),
        digest: s.digest.clone(),
        store: FileStore::new(&s.state_dir.join("records"), kms).map_err(|e| e.to_string())?,
        roots: roots(&pairs),
        sink: Box::new(FileSink(s.state_dir.join("events.jsonl"))),
        clock: system_clock(),
        limits: Limits {
            timeout: std::time::Duration::from_secs(60 * 60),
            ..Limits::default()
        },
        operator: operator.to_string(),
    })
}

fn report(o: &Outcome) -> i32 {
    match o {
        Outcome::Passed => println!("passed"),
        Outcome::SkippedByReceipt => println!("skipped: a valid receipt exists"),
        Outcome::Parked => println!("parked: waiting for a person to attest"),
        Outcome::Failed(m) | Outcome::RolledBack(m) | Outcome::Blocked(m) | Outcome::Refused(m) => {
            eprintln!("{}: {m}", label(o))
        }
    }
    o.exit_code()
}

fn label(o: &Outcome) -> &'static str {
    match o {
        Outcome::Failed(_) => "failed",
        Outcome::RolledBack(_) => "rolled back",
        Outcome::Blocked(_) => "blocked, a person is needed now",
        _ => "refused",
    }
}

/// Run one subcommand. Returns the process exit code.
pub fn execute(
    args: &[String],
    get: &dyn Fn(&str) -> Option<String>,
    operator: &Operator,
) -> Result<i32, String> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let step = args.get(1).map(String::as_str);
    let settings = Settings::read(get)?;
    let (flow, kms) = open(&settings)?;
    match (sub, step) {
        ("step", Some(id)) => Ok(report(
            &engine(&settings, &flow, kms, &operator.id)?.run_step(id),
        )),
        ("gate", Some(id)) => Ok(report(
            &engine(&settings, &flow, kms, &operator.id)?.run_gate(id),
        )),
        ("attest", Some(id)) => {
            let note = args
                .iter()
                .position(|a| a == "--note")
                .and_then(|i| args.get(i + 1))
                .ok_or("attest needs --note <what you decided and why>")?;
            let by = Attestor {
                id: operator.id.clone(),
                human: operator.human,
                scopes: operator.scopes.clone(),
            };
            Ok(report(
                &engine(&settings, &flow, kms, &operator.id)?.attest(id, &by, note),
            ))
        }
        ("status", None) => status(&settings, &flow, kms),
        _ => Err(
            "usage: melt runbook step|gate|attest <step-id> [--note <text>] | melt runbook status"
                .into(),
        ),
    }
}

/// One line per step of this runbook: passed, attested, expired, or waiting. Exit 0 when the runbook's last step is done.
fn status(s: &Settings, flow: &Flow, kms: Arc<melt_cred::kms::Kms>) -> Result<i32, String> {
    let store = FileStore::new(&s.state_dir.join("records"), kms).map_err(|e| e.to_string())?;
    let now = (system_clock())();
    let mut all = true;
    for step in &flow.steps {
        if catalog::find(&step.id).is_some_and(|c| c.on_failure) {
            println!("{:<28} not needed", step.id);
            continue;
        }
        let kind = match step.env.get("MELT_STEP_KIND").and_then(|k| Kind::parse(k)) {
            Some(Kind::Gate) => RecordKind::Attestation,
            _ => RecordKind::Completion,
        };
        let state = match store.get(kind, &flow.name, &s.digest, &step.id) {
            Ok(Some(r)) if r.is_live(now) => match r.who {
                Some(w) => format!("attested by {w}"),
                None => "passed".into(),
            },
            Ok(Some(_)) => "expired".into(),
            Ok(None) => "waiting".into(),
            Err(e) => format!("unreadable ({e})"),
        };
        all &= state == "passed" || state.starts_with("attested");
        println!("{:<28} {state}", step.id);
    }
    Ok(if all { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use melt_runbook::{exemplar, to_yaml};
    use std::fs;

    struct Rig {
        dir: PathBuf,
    }

    impl Rig {
        fn new(tag: &str) -> Rig {
            // The cutover steps declare `cutover-token`, which the node's secret store would put in the environment.
            static SECRETS: std::sync::Once = std::sync::Once::new();
            SECRETS.call_once(|| std::env::set_var("CUTOVER_TOKEN", "test-cutover-secret"));
            let dir = std::env::temp_dir().join(format!("melt-run-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let mut f = exemplar("app-upgrade");
            for s in &mut f.steps {
                if s.env.contains_key("MELT_CMD") {
                    s.env.insert("MELT_CMD".into(), "true".into());
                }
            }
            fs::write(dir.join("rb.yaml"), to_yaml(&f).unwrap()).unwrap();
            fs::create_dir_all(dir.join("app/crates")).unwrap();
            fs::write(dir.join("app/crates/a.txt"), "one").unwrap();
            fs::write(dir.join("app/Cargo.lock"), "lock").unwrap();
            keyfile::generate(&dir.join("keys"), 1).unwrap();
            Rig { dir }
        }

        fn get(&self, env: &'static str) -> impl Fn(&str) -> Option<String> + '_ {
            move |k| {
                let d = &self.dir;
                match k {
                    "MELT_ENV" => Some(env.into()),
                    "MELT_RUNBOOK" => Some(d.join("rb.yaml").display().to_string()),
                    "MELT_DIGEST" => Some(format!("sha256:{}", "a".repeat(64))),
                    "MELT_KEYFILE" => Some(d.join("keys").display().to_string()),
                    "MELT_STATE_DIR" => Some(d.join("state").display().to_string()),
                    "MELT_REPOS" => Some(format!("app={}", d.join("app").display())),
                    _ => None,
                }
            }
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn a(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    fn person(human: bool) -> Operator {
        Operator {
            id: "alice".into(),
            scopes: vec![],
            human,
        }
    }

    #[test]
    fn a_missing_or_bad_setting_is_an_error_naming_it() {
        let rig = Rig::new("settings");
        let good = Settings::read(&rig.get("ci")).unwrap();
        assert_eq!(good.node, "ci-node");
        for missing in [
            "MELT_ENV",
            "MELT_RUNBOOK",
            "MELT_DIGEST",
            "MELT_KEYFILE",
            "MELT_STATE_DIR",
        ] {
            let g = rig.get("ci");
            let e = Settings::read(&|k| if k == missing { None } else { g(k) }).unwrap_err();
            assert!(e.contains(missing), "{e}");
        }
        let g = rig.get("ci");
        let e = Settings::read(&|k| {
            if k == "MELT_DIGEST" {
                Some("  ".into())
            } else {
                g(k)
            }
        })
        .unwrap_err();
        assert!(
            e.contains("MELT_DIGEST"),
            "an empty setting counts as missing: {e}"
        );
        for bad in [
            "latest",
            "sha256:abc",
            "sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        ] {
            let g = rig.get("ci");
            assert!(Settings::read(&|k| if k == "MELT_DIGEST" {
                Some(bad.into())
            } else {
                g(k)
            })
            .unwrap_err()
            .contains("MELT_DIGEST"));
        }
        assert!(Settings::read(&rig.get("dev"))
            .unwrap_err()
            .contains("ci, stage, or prod"));
        let g = rig.get("ci");
        let e = Settings::read(&|k| {
            if k == "MELT_REPOS" {
                Some("app".into())
            } else {
                g(k)
            }
        })
        .unwrap_err();
        assert!(e.contains("name=path"), "{e}");
    }

    #[test]
    fn a_step_runs_and_status_shows_it_passed() {
        let rig = Rig::new("step");
        let get = rig.get("ci");
        assert_eq!(
            execute(&a(&["step", "ci:code-readiness"]), &get, &person(true)),
            Ok(0)
        );
        assert_eq!(execute(&a(&["status"]), &get, &person(true)), Ok(1));
        let events = fs::read_to_string(rig.dir.join("state/events.jsonl")).unwrap();
        assert!(events.contains("ci:code-readiness"));
    }

    #[test]
    fn a_node_refuses_a_step_of_another_environment_with_exit_three() {
        let rig = Rig::new("wrongnode");
        assert_eq!(
            execute(
                &a(&["step", "prod:baseline"]),
                &rig.get("ci"),
                &person(true)
            ),
            Ok(3)
        );
    }

    #[test]
    fn a_gate_parks_until_a_human_attests_and_an_agent_cannot() {
        let rig = Rig::new("gate");
        let ci = rig.get("ci");
        for id in [
            "ci:code-readiness",
            "ci:image-provenance",
            "ci:migration-review",
            "ci:compat-fixtures",
            "ci:rehearse",
        ] {
            assert_eq!(
                execute(&a(&["step", id]), &ci, &person(true)),
                Ok(0),
                "{id}"
            );
        }
        let stage = rig.get("stage");
        for id in [
            "stage:baseline",
            "stage:backup-restore-proof",
            "stage:preflight-live",
            "stage:rehearse-twin",
            "stage:rehearse-rollback",
        ] {
            assert_eq!(
                execute(&a(&["step", id]), &stage, &person(true)),
                Ok(0),
                "{id}"
            );
        }
        let gate = a(&["gate", "stage:report"]);
        assert_eq!(execute(&gate, &stage, &person(true)), Ok(75));
        let attest = a(&["attest", "stage:report", "--note", "reviewed the rehearsal"]);
        assert_eq!(
            execute(&attest, &stage, &person(false)),
            Ok(3),
            "no tty, no attest"
        );
        assert_eq!(
            execute(&gate, &stage, &person(true)),
            Ok(75),
            "still parked"
        );
        assert_eq!(
            execute(&a(&["attest", "stage:report"]), &stage, &person(true)).unwrap_err(),
            "attest needs --note <what you decided and why>"
        );
        assert_eq!(execute(&attest, &stage, &person(true)), Ok(0));
        assert_eq!(execute(&gate, &stage, &person(true)), Ok(0));
    }

    #[test]
    fn a_key_file_open_to_others_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let rig = Rig::new("keymode");
        fs::set_permissions(rig.dir.join("keys"), fs::Permissions::from_mode(0o644)).unwrap();
        let e = execute(&a(&["status"]), &rig.get("ci"), &person(true)).unwrap_err();
        assert!(e.contains("key file"), "{e}");
    }

    #[test]
    fn an_invalid_runbook_or_unknown_command_is_an_error() {
        let rig = Rig::new("bad");
        fs::write(rig.dir.join("rb.yaml"), "name: x\nsteps: []\n").unwrap();
        assert!(execute(&a(&["status"]), &rig.get("ci"), &person(true)).is_err());
        let rig = Rig::new("cmd");
        assert!(execute(&a(&["frobnicate"]), &rig.get("ci"), &person(true)).is_err());
    }

    #[test]
    fn the_cutover_gate_needs_the_cutover_scope_from_the_operator() {
        let rig = Rig::new("cutover");
        let run = |env: &'static str, ids: &[&str]| {
            for id in ids {
                let code = execute(&a(&["step", id]), &rig.get(env), &person(true));
                assert_eq!(code, Ok(0), "{id}");
            }
        };
        run(
            "ci",
            &[
                "ci:code-readiness",
                "ci:image-provenance",
                "ci:migration-review",
                "ci:compat-fixtures",
                "ci:rehearse",
            ],
        );
        run(
            "stage",
            &[
                "stage:baseline",
                "stage:backup-restore-proof",
                "stage:preflight-live",
                "stage:rehearse-twin",
                "stage:rehearse-rollback",
            ],
        );
        let note = ["--note", "ok"];
        let attest = |id: &str, env: &'static str, op: &Operator| {
            execute(&a(&["attest", id, note[0], note[1]]), &rig.get(env), op)
        };
        assert_eq!(attest("stage:report", "stage", &person(true)), Ok(0));
        run(
            "prod",
            &[
                "prod:baseline",
                "prod:backup-snapshot",
                "prod:preflight-live",
            ],
        );
        assert_eq!(
            attest("prod:authorize-cutover", "prod", &person(true)),
            Ok(3)
        );
        let cutover = Operator {
            scopes: vec!["cutover".into()],
            ..person(true)
        };
        assert_eq!(attest("prod:authorize-cutover", "prod", &cutover), Ok(0));
        run(
            "prod",
            &[
                "prod:execute-migrate",
                "prod:execute-rollout",
                "prod:verify-postflight",
            ],
        );
        assert_eq!(attest("prod:report", "prod", &person(true)), Ok(0));
        assert_eq!(
            execute(&a(&["status"]), &rig.get("prod"), &person(true)),
            Ok(0)
        );
    }
}
