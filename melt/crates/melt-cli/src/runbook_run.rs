//! `melt runbook step|gate|attest|proof|status`. A step's command line carries only the step id, so the rest of the
//! context comes from settings the node is deployed with. A missing or bad setting is an error, never a default.
//!
//! Runbook state lives in Postgres when `MELT_RUNBOOK_DB_HOST` is set: receipts and attestations in
//! `runbook_records`, events in `runbook_events` and anomaly's `episodes`. Every node of one runbook points at the
//! same database. Without a database, `MELT_STATE_DIR` names a directory every node can reach, for offline use.

use melt_core::Redacted;
use melt_cred::keyfile;
use melt_pg::{ConnectOptions, Pool, TlsConfig};
use melt_runbook::catalog;
use melt_runbook::engine::{
    roots, system_clock, Attestor, Engine, EventSink, FileSink, Outcome, Tee,
};
use melt_runbook::model::Env;
use melt_runbook::pg::{check_schema, EpisodesSink, PgEventSink, PgStore};
use melt_runbook::store::{FileStore, RecordKind, RecordStore};
use melt_runbook::{check, Flow, Kind};
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-worker delete forces this use to change (see the melt-worker line in Cargo.toml).
use melt_worker::spawn::Limits;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The settings that point the runbook command at Postgres. Setting any of them means Postgres, and then the
/// required ones must all be set.
const DB_KEYS: [&str; 6] = [
    "MELT_RUNBOOK_DB_HOST",
    "MELT_RUNBOOK_DB_PORT",
    "MELT_RUNBOOK_DB_USER",
    "MELT_RUNBOOK_DB_PASSWORD",
    "MELT_RUNBOOK_DB_NAME",
    "MELT_RUNBOOK_DB_CA",
];

/// The database that holds runbook state. Every node of one runbook points at the same one.
#[derive(Debug)]
pub struct Database {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Redacted<String>,
    pub name: String,
    /// The certificate authority to verify the server against. Required unless the host is this machine.
    pub ca: Option<PathBuf>,
}

/// Where receipts, attestations, and events live.
#[derive(Debug)]
pub enum State {
    Postgres(Database),
    /// A directory every node can reach, for offline use.
    Files(PathBuf),
}

#[derive(Debug)]
pub struct Settings {
    pub runbook: PathBuf,
    pub env: Env,
    pub digest: String,
    pub keyfile: PathBuf,
    pub state: State,
    pub node: String,
    pub repos: BTreeMap<String, PathBuf>,
}

fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn read_database(get: &dyn Fn(&str) -> Option<String>) -> Result<Database, String> {
    let need = |k: &str| {
        get(k)
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| format!("{k} is not set, and a runbook database needs it"))
    };
    let host = need("MELT_RUNBOOK_DB_HOST")?;
    let port = need("MELT_RUNBOOK_DB_PORT")?
        .trim()
        .parse()
        .map_err(|_| "MELT_RUNBOOK_DB_PORT is not a port number".to_string())?;
    let ca = get("MELT_RUNBOOK_DB_CA")
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from);
    if ca.is_none() && !loopback(&host) {
        return Err(format!(
            "MELT_RUNBOOK_DB_CA is not set: the runbook database at {host} is not on this machine, so it is reached over TLS only"
        ));
    }
    Ok(Database {
        host,
        port,
        user: need("MELT_RUNBOOK_DB_USER")?,
        password: Redacted::new(need("MELT_RUNBOOK_DB_PASSWORD")?),
        name: need("MELT_RUNBOOK_DB_NAME")?,
        ca,
    })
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
            .ok_or_else(|| format!("MELT_ENV must be dev, ci, stage, or prod, not {env_name:?}"))?;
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
        let state = if DB_KEYS
            .iter()
            .any(|k| get(k).is_some_and(|v| !v.trim().is_empty()))
        {
            State::Postgres(read_database(get)?)
        } else {
            State::Files(need("MELT_STATE_DIR")?.into())
        };
        Ok(Settings {
            runbook: need("MELT_RUNBOOK")?.into(),
            env,
            digest,
            keyfile: need("MELT_KEYFILE")?.into(),
            state,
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

type Backend = (Box<dyn RecordStore>, Box<dyn EventSink>);

/// The record store and the event sink the settings name. A database without the runbook tables is refused here,
/// before any step starts.
fn backend(s: &Settings, kms: Arc<melt_cred::kms::Kms>) -> Result<Backend, String> {
    match &s.state {
        State::Files(dir) => Ok((
            Box::new(FileStore::new(&dir.join("records"), kms).map_err(|e| e.to_string())?),
            Box::new(FileSink(dir.join("events.jsonl"))),
        )),
        State::Postgres(db) => {
            let options = ConnectOptions {
                host: db.host.clone(),
                port: db.port,
                user: db.user.clone(),
                password: Redacted::new(db.password.expose().clone()),
                database: db.name.clone(),
                timeout: Some(Duration::from_secs(30)),
                statement_timeout: None,
            };
            let pool = match &db.ca {
                Some(path) => {
                    let pem = std::fs::read(path).map_err(|e| {
                        format!("MELT_RUNBOOK_DB_CA: cannot read {}: {e}", path.display())
                    })?;
                    let tls = TlsConfig::from_ca_pem(&pem)
                        .map_err(|e| format!("MELT_RUNBOOK_DB_CA: {e}"))?;
                    Pool::with_tls(options, tls, 2)
                }
                None => Pool::new(options, 2),
            };
            check_schema(&pool)?;
            Ok((
                Box::new(PgStore::new(pool.clone(), kms)),
                Box::new(Tee(vec![
                    Box::new(PgEventSink::new(pool.clone())),
                    Box::new(EpisodesSink::new(pool)),
                ])),
            ))
        }
    }
}

fn engine<'a>(
    s: &Settings,
    flow: &'a Flow,
    kms: Arc<melt_cred::kms::Kms>,
    operator: &str,
    get: &'a dyn Fn(&str) -> Option<String>,
) -> Result<Engine<'a>, String> {
    let pairs: Vec<(&str, &Path)> = s
        .repos
        .iter()
        .map(|(n, p)| (n.as_str(), p.as_path()))
        .collect();
    let (store, sink) = backend(s, kms)?;
    Ok(Engine {
        flow,
        node_env: s.env,
        node_name: s.node.clone(),
        digest: s.digest.clone(),
        store,
        roots: roots(&pairs),
        sink,
        clock: system_clock(),
        limits: Limits {
            timeout: std::time::Duration::from_secs(60 * 60),
            ..Limits::default()
        },
        operator: operator.to_string(),
        // The declared secrets and PATH, from the environment the settings come from.
        process_env: Box::new(get),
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

/// Skips the operator proof in `attest`, for the defeat tests of a test build only.
const INSECURE_AUTH: &str = "MELT_RUNBOOK_DEFEAT_INSECURE_AUTH";

/// What `attest` does about [`INSECURE_AUTH`]. `None`: it is not set to `1`, so the proof path runs. `Some(Ok)`: a
/// test build off prod skips the proof. `Some(Err)`: the reason to refuse, naming the variable.
fn insecure_auth(test_build: bool, env: Env, value: Option<&str>) -> Option<Result<(), String>> {
    if value != Some("1") {
        return None;
    }
    Some(if env == Env::Prod {
        Err(format!(
            "{INSECURE_AUTH} is set, and prod always refuses it: unset it"
        ))
    } else if !test_build {
        Err(format!(
            "{INSECURE_AUTH} is set, and it works in test builds only: unset it"
        ))
    } else {
        Ok(())
    })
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
            &engine(&settings, &flow, kms, &operator.id, get)?.run_step(id),
        )),
        ("gate", Some(id)) => Ok(report(
            &engine(&settings, &flow, kms, &operator.id, get)?.run_gate(id),
        )),
        ("attest", Some(id)) => {
            let note = args
                .iter()
                .position(|a| a == "--note")
                .and_then(|i| args.get(i + 1))
                .ok_or("attest needs --note <what you decided and why>")?;
            match insecure_auth(cfg!(test), settings.env, get(INSECURE_AUTH).as_deref()) {
                Some(Ok(())) => {
                    let by = Attestor {
                        id: operator.id.clone(),
                        human: operator.human,
                        scopes: operator.scopes.clone(),
                    };
                    return Ok(report(
                        &engine(&settings, &flow, kms, &operator.id, get)?.attest(id, &by, note),
                    ));
                }
                Some(Err(why)) => {
                    let outcome = Outcome::Refused(why);
                    engine(&settings, &flow, kms, &operator.id, get)?
                        .log_refusal("attest", id, &outcome);
                    return Ok(report(&outcome));
                }
                None => {}
            }

            let proof_env = get("MELT_OPERATOR_PROOF");
            let proof = args
                .iter()
                .position(|a| a == "--proof")
                .and_then(|i| args.get(i + 1))
                .map(String::as_str)
                .or(proof_env.as_deref());

            let verifier = melt_runbook::auth::OperatorVerifier::from_keyfile(&settings.keyfile)?;
            let target = melt_runbook::auth::ApprovalTarget {
                action: "attest".into(),
                runbook: flow.name.clone(),
                digest: settings.digest.clone(),
                step: id.to_string(),
                env: settings.env.name().to_string(),
            };
            let now = (system_clock())();
            match verifier.verify(proof, now, &target) {
                Ok(verified) => {
                    let by = Attestor {
                        id: verified.approver.clone(),
                        human: true,
                        scopes: verified.scopes.clone(),
                    };
                    let mut eng = engine(&settings, &flow, kms, &verified.approver, get)?;
                    Ok(report(&eng.attest_with_approval(
                        id,
                        &by,
                        note,
                        Some(&verified.approval_id),
                    )))
                }
                Err(refusal) => {
                    let mut eng = engine(
                        &settings,
                        &flow,
                        kms,
                        refusal
                            .verified_principal
                            .as_deref()
                            .unwrap_or(&operator.id),
                        get,
                    )?;
                    let outcome = Outcome::Refused(refusal.reason);
                    eng.log_refusal("attest", id, &outcome);
                    Ok(report(&outcome))
                }
            }
        }
        ("proof", Some(id)) => {
            let as_name = args
                .iter()
                .position(|a| a == "--as")
                .and_then(|i| args.get(i + 1))
                .map(String::as_str);
            let stdin = std::io::stdin();
            proof(
                &settings,
                &flow,
                id,
                as_name,
                operator.human,
                &mut stdin.lock(),
            )
        }
        ("status", None) => status(&settings, &flow, kms),
        _ => Err(
            "usage: melt runbook step|gate|attest <step-id> [--note <text>] | melt runbook proof <step-id> --as <name> | melt runbook status"
                .into(),
        ),
    }
}

/// How long a proof from `melt runbook proof` lives, in seconds. Both the token and the approval expire then.
const PROOF_LIFETIME_SECS: u64 = 600;

/// `melt runbook proof <step-id> --as <name>`: the signed operator proof `attest` needs for one gate, for the
/// non-prod environments. The authority is the runner's key file, which already derives the signing key. The name is
/// declared, never verified. The terminal check and the typed step id guard against accidents and prove no identity
/// (design: `melt/docs/design/runbooks.md`, Attestation). Every refusal is an `Err`, so nothing reaches standard output.
/// `human` is whether standard input is a terminal.
fn proof(
    s: &Settings,
    flow: &Flow,
    id: &str,
    as_name: Option<&str>,
    human: bool,
    typed: &mut dyn std::io::BufRead,
) -> Result<i32, String> {
    let name = as_name
        .filter(|n| !n.trim().is_empty())
        .ok_or("proof needs --as <name>, a non-blank name")?;
    if name.len() > 256 || name.chars().any(char::is_control) {
        return Err("--as must be at most 256 bytes with no control characters".into());
    }
    if s.env == Env::Prod {
        return Err("no proof is made for prod: production needs another issuer".into());
    }
    let step = flow
        .steps
        .iter()
        .find(|st| st.id == id)
        .ok_or_else(|| format!("{id} is not a step of this runbook"))?;
    if step.env.get("MELT_STEP_KIND").and_then(|k| Kind::parse(k)) != Some(Kind::Gate) {
        return Err(format!("{id} is not a gate"));
    }
    let gate_env = step
        .runs_on
        .iter()
        .find_map(|l| l.strip_prefix("env:"))
        .and_then(Env::parse);
    if gate_env == Some(Env::Prod) {
        return Err("no proof is made for a prod gate".into());
    }
    if gate_env != Some(s.env) {
        return Err(format!(
            "this is a {} node and the gate belongs to {}",
            s.env.name(),
            gate_env.map(Env::name).unwrap_or("?")
        ));
    }
    if step.runs_on.iter().any(|l| l == "role:cutover") {
        return Err("no proof is made for a gate that runs on role:cutover".into());
    }
    if !human {
        return Err("proof needs a person at a terminal: standard input is not a terminal".into());
    }
    let authority = melt_runbook::auth::OperatorAuthority::from_keyfile(&s.keyfile)?;
    let now = (system_clock())();
    let expires = now + PROOF_LIFETIME_SECS;
    eprintln!("runbook:  {}", flow.name);
    eprintln!("digest:   {}", s.digest);
    eprintln!("step:     {id}");
    eprintln!("env:      {}", s.env.name());
    eprintln!("approver: {name} (declared, not verified)");
    eprintln!("expires:  {expires} (unix seconds, {PROOF_LIFETIME_SECS} seconds from now)");
    eprint!("type the step id to make the proof: ");
    let mut line = String::new();
    typed
        .read_line(&mut line)
        .map_err(|e| format!("reading the step id: {e}"))?;
    if line.trim_end_matches(['\n', '\r']) != id {
        return Err("the typed text is not the step id: no proof made".into());
    }
    let proof = authority
        .issue_approval(&melt_runbook::auth::ApprovalIssueRequest {
            approval_id: melt_cred::policy::random_password()?,
            sub: name.to_string(),
            kind: melt_auth::token::TokenKind::User,
            scopes: vec![],
            iat: now,
            token_exp: expires,
            approval_exp: expires,
            target: melt_runbook::auth::ApprovalTarget {
                action: "attest".into(),
                runbook: flow.name.clone(),
                digest: s.digest.clone(),
                step: id.to_string(),
                env: s.env.name().to_string(),
            },
            task_id: None,
            on_behalf_of: None,
            twin: None,
        })
        .map_err(|e| format!("issuing the proof: {e:?}"))?;
    println!("{proof}");
    Ok(0)
}

/// One line per step of this runbook: passed, attested, expired, or waiting. Exit 0 when the runbook's last step is done.
fn status(s: &Settings, flow: &Flow, kms: Arc<melt_cred::kms::Kms>) -> Result<i32, String> {
    let (store, _) = backend(s, kms)?;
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
                    // The cutover steps declare `cutover-token`, which the node's secret store would put in the
                    // environment. The steps' programs are found on this process's PATH.
                    "CUTOVER_TOKEN" => Some("test-cutover-secret".into()),
                    "PATH" => std::env::var("PATH").ok(),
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

    fn next_approval_id() -> String {
        static APPR_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        format!(
            "appr-{}",
            APPR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }

    fn issue_proof(
        rig: &Rig,
        sub: &str,
        kind: melt_auth::token::TokenKind,
        scopes: &[&str],
        step: &str,
        env: &str,
    ) -> String {
        let auth =
            melt_runbook::auth::OperatorAuthority::from_keyfile(&rig.dir.join("keys")).unwrap();
        let now = (system_clock())();
        auth.issue_approval(&melt_runbook::auth::ApprovalIssueRequest {
            approval_id: next_approval_id(),
            sub: sub.to_string(),
            kind,
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            iat: now,
            token_exp: now + 3600,
            approval_exp: now + 3600,
            target: melt_runbook::auth::ApprovalTarget {
                action: "attest".into(),
                runbook: "app-upgrade".into(),
                digest: format!("sha256:{}", "a".repeat(64)),
                step: step.into(),
                env: env.into(),
            },
            task_id: None,
            on_behalf_of: None,
            twin: None,
        })
        .unwrap()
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
        assert!(Settings::read(&rig.get("qa"))
            .unwrap_err()
            .contains("dev, ci, stage, or prod"));
        // dev is an environment, before ci in promotion order.
        assert_eq!(Settings::read(&rig.get("dev")).unwrap().env, Env::Dev);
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
        let attest_no_proof = a(&["attest", "stage:report", "--note", "reviewed the rehearsal"]);
        assert_eq!(
            execute(&attest_no_proof, &stage, &person(true)),
            Ok(3),
            "no proof, no attest"
        );
        let agent_proof = issue_proof(
            &rig,
            "bot",
            melt_auth::token::TokenKind::Agent,
            &[],
            "stage:report",
            "stage",
        );
        let attest_agent = a(&[
            "attest",
            "stage:report",
            "--note",
            "reviewed the rehearsal",
            "--proof",
            &agent_proof,
        ]);
        assert_eq!(
            execute(&attest_agent, &stage, &person(true)),
            Ok(3),
            "agent token cannot attest"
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
        let human_proof = issue_proof(
            &rig,
            "alice",
            melt_auth::token::TokenKind::User,
            &[],
            "stage:report",
            "stage",
        );
        let attest_human = a(&[
            "attest",
            "stage:report",
            "--note",
            "reviewed the rehearsal",
            "--proof",
            &human_proof,
        ]);
        assert_eq!(execute(&attest_human, &stage, &person(true)), Ok(0));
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
        let stage_proof = issue_proof(
            &rig,
            "alice",
            melt_auth::token::TokenKind::User,
            &[],
            "stage:report",
            "stage",
        );
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "stage:report",
                    note[0],
                    note[1],
                    "--proof",
                    &stage_proof
                ]),
                &rig.get("stage"),
                &person(true)
            ),
            Ok(0)
        );
        run(
            "prod",
            &[
                "prod:baseline",
                "prod:backup-snapshot",
                "prod:preflight-live",
            ],
        );
        let no_cutover_proof = issue_proof(
            &rig,
            "alice",
            melt_auth::token::TokenKind::User,
            &[],
            "prod:authorize-cutover",
            "prod",
        );
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "prod:authorize-cutover",
                    note[0],
                    note[1],
                    "--proof",
                    &no_cutover_proof
                ]),
                &rig.get("prod"),
                &person(true)
            ),
            Ok(3),
            "proof without cutover scope refused"
        );
        let cutover_proof = issue_proof(
            &rig,
            "alice",
            melt_auth::token::TokenKind::User,
            &["cutover"],
            "prod:authorize-cutover",
            "prod",
        );
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "prod:authorize-cutover",
                    note[0],
                    note[1],
                    "--proof",
                    &cutover_proof
                ]),
                &rig.get("prod"),
                &person(true)
            ),
            Ok(0)
        );
        run(
            "prod",
            &[
                "prod:execute-migrate",
                "prod:execute-rollout",
                "prod:verify-postflight",
            ],
        );
        let report_proof = issue_proof(
            &rig,
            "alice",
            melt_auth::token::TokenKind::User,
            &[],
            "prod:report",
            "prod",
        );
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "prod:report",
                    note[0],
                    note[1],
                    "--proof",
                    &report_proof
                ]),
                &rig.get("prod"),
                &person(true)
            ),
            Ok(0)
        );
        assert_eq!(
            execute(&a(&["status"]), &rig.get("prod"), &person(true)),
            Ok(0)
        );
    }

    #[test]
    fn cli_15_invoke_actual_runbook_cli_with_operator_proof_and_defeat_run() {
        let rig = Rig::new("cli15");
        let run = |env: &'static str, ids: &[&str]| {
            for id in ids {
                assert_eq!(
                    execute(&a(&["step", id]), &rig.get(env), &person(true)),
                    Ok(0),
                    "{id}"
                );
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
        let stage_proof = issue_proof(
            &rig,
            "alice",
            melt_auth::token::TokenKind::User,
            &[],
            "stage:report",
            "stage",
        );
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "stage:report",
                    "--note",
                    "stage ok",
                    "--proof",
                    &stage_proof
                ]),
                &rig.get("stage"),
                &person(true)
            ),
            Ok(0)
        );
        run(
            "prod",
            &[
                "prod:baseline",
                "prod:backup-snapshot",
                "prod:preflight-live",
            ],
        );
        // Gate is parked
        assert_eq!(
            execute(
                &a(&["gate", "prod:authorize-cutover"]),
                &rig.get("prod"),
                &person(true)
            ),
            Ok(75)
        );

        // 1. Attack: Pseudo-terminal canary (`human: true`) + forged `MELT_OPERATOR_SCOPES=cutover` WITHOUT proof is REFUSED
        let forged_env = |k: &str| {
            if k == "MELT_OPERATOR_SCOPES" {
                Some("cutover".into())
            } else if k == "MELT_OPERATOR" {
                Some("mallory".into())
            } else {
                rig.get("prod")(k)
            }
        };
        let pty_canary = Operator {
            id: "mallory".into(),
            scopes: vec!["cutover".into()],
            human: true, // Pseudo-terminal canary
        };
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "prod:authorize-cutover",
                    "--note",
                    "adversary attack"
                ]),
                &forged_env,
                &pty_canary
            ),
            Ok(3),
            "forged env scopes + pseudo-terminal canary cannot authorize without proof"
        );
        // Gate is still parked
        assert_eq!(
            execute(
                &a(&["gate", "prod:authorize-cutover"]),
                &rig.get("prod"),
                &person(true)
            ),
            Ok(75)
        );

        // 2. Attack: Delegated agent proof cannot authorize
        let agent_proof = issue_proof(
            &rig,
            "bot-worker",
            melt_auth::token::TokenKind::Agent,
            &["cutover"],
            "prod:authorize-cutover",
            "prod",
        );
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "prod:authorize-cutover",
                    "--note",
                    "agent",
                    "--proof",
                    &agent_proof
                ]),
                &forged_env,
                &pty_canary
            ),
            Ok(3),
            "agent token refused"
        );

        // 3. Attack: Foreign artifact approval
        let foreign_proof = {
            let auth =
                melt_runbook::auth::OperatorAuthority::from_keyfile(&rig.dir.join("keys")).unwrap();
            let now = (system_clock())();
            auth.issue_approval(&melt_runbook::auth::ApprovalIssueRequest {
                approval_id: next_approval_id(),
                sub: "alice".to_string(),
                kind: melt_auth::token::TokenKind::User,
                scopes: vec!["cutover".into()],
                iat: now,
                token_exp: now + 3600,
                approval_exp: now + 3600,
                target: melt_runbook::auth::ApprovalTarget {
                    action: "attest".into(),
                    runbook: "app-upgrade".into(),
                    digest:
                        "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                            .into(),
                    step: "prod:authorize-cutover".into(),
                    env: "prod".into(),
                },
                task_id: None,
                on_behalf_of: None,
                twin: None,
            })
            .unwrap()
        };
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "prod:authorize-cutover",
                    "--note",
                    "foreign",
                    "--proof",
                    &foreign_proof
                ]),
                &forged_env,
                &pty_canary
            ),
            Ok(3),
            "foreign artifact proof refused"
        );

        // 4. Attack: Stale / expired proof
        let stale_proof = {
            let auth =
                melt_runbook::auth::OperatorAuthority::from_keyfile(&rig.dir.join("keys")).unwrap();
            let now = (system_clock())();
            auth.issue_approval(&melt_runbook::auth::ApprovalIssueRequest {
                approval_id: next_approval_id(),
                sub: "alice".to_string(),
                kind: melt_auth::token::TokenKind::User,
                scopes: vec!["cutover".into()],
                iat: now.saturating_sub(2000),
                token_exp: now.saturating_sub(500),
                approval_exp: now.saturating_sub(500),
                target: melt_runbook::auth::ApprovalTarget {
                    action: "attest".into(),
                    runbook: "app-upgrade".into(),
                    digest: format!("sha256:{}", "a".repeat(64)),
                    step: "prod:authorize-cutover".into(),
                    env: "prod".into(),
                },
                task_id: None,
                on_behalf_of: None,
                twin: None,
            })
            .unwrap()
        };
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "prod:authorize-cutover",
                    "--note",
                    "stale",
                    "--proof",
                    &stale_proof
                ]),
                &forged_env,
                &pty_canary
            ),
            Ok(3),
            "stale proof refused"
        );

        // 5. Valid operator proof succeeds and audits verified approver
        let valid_proof = issue_proof(
            &rig,
            "alice",
            melt_auth::token::TokenKind::User,
            &["cutover"],
            "prod:authorize-cutover",
            "prod",
        );
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "prod:authorize-cutover",
                    "--note",
                    "authorized by operator",
                    "--proof",
                    &valid_proof
                ]),
                &forged_env,
                &pty_canary
            ),
            Ok(0),
            "valid operator proof succeeds"
        );
        // Gate now passes
        assert_eq!(
            execute(
                &a(&["gate", "prod:authorize-cutover"]),
                &rig.get("prod"),
                &person(true)
            ),
            Ok(0)
        );

        // Verify audit log
        let events = fs::read_to_string(rig.dir.join("state/events.jsonl")).unwrap();
        assert!(events.contains("refused"), "audit log contains refusals");
        assert!(
            events.contains("missing operator approval proof"),
            "audit log records missing proof refusal"
        );
        assert!(
            events.contains("prod:authorize-cutover"),
            "audit log records gate step"
        );
        assert!(
            events.contains("alice: authorized by operator"),
            "audit log records verified approver and note"
        );

        // 6. Attack: Replay attack (reusing the exact same valid proof)
        assert_eq!(
            execute(
                &a(&[
                    "attest",
                    "prod:authorize-cutover",
                    "--note",
                    "replay",
                    "--proof",
                    &valid_proof
                ]),
                &forged_env,
                &pty_canary
            ),
            Ok(3),
            "replayed proof refused"
        );

        // 7. Defeat run: restore is_terminal plus environment scopes as authority and show pseudo-terminal canary bypasses human gate
        let defeat_rig = Rig::new("cli15defeat");
        for id in [
            "ci:code-readiness",
            "ci:image-provenance",
            "ci:migration-review",
            "ci:compat-fixtures",
            "ci:rehearse",
        ] {
            execute(&a(&["step", id]), &defeat_rig.get("ci"), &person(true)).unwrap();
        }
        for id in [
            "stage:baseline",
            "stage:backup-restore-proof",
            "stage:preflight-live",
            "stage:rehearse-twin",
            "stage:rehearse-rollback",
        ] {
            execute(&a(&["step", id]), &defeat_rig.get("stage"), &person(true)).unwrap();
        }
        let defeat_stage_env = |k: &str| {
            if k == "MELT_RUNBOOK_DEFEAT_INSECURE_AUTH" {
                Some("1".into())
            } else if k == "MELT_OPERATOR_SCOPES" {
                Some("cutover".into())
            } else if k == "MELT_OPERATOR" {
                Some("canary-operator".into())
            } else {
                defeat_rig.get("stage")(k)
            }
        };
        assert_eq!(
            execute(
                &a(&["attest", "stage:report", "--note", "defeat stage"]),
                &defeat_stage_env,
                &pty_canary
            ),
            Ok(0),
            "defeat run attests stage without proof"
        );
        let defeat_prod_env = |k: &str| {
            if k == "MELT_RUNBOOK_DEFEAT_INSECURE_AUTH" {
                Some("1".into())
            } else if k == "MELT_OPERATOR_SCOPES" {
                Some("cutover".into())
            } else if k == "MELT_OPERATOR" {
                Some("canary-operator".into())
            } else {
                defeat_rig.get("prod")(k)
            }
        };
        for id in [
            "prod:baseline",
            "prod:backup-snapshot",
            "prod:preflight-live",
        ] {
            execute(&a(&["step", id]), &defeat_prod_env, &person(true)).unwrap();
        }
        // Prod refuses the variable even in a test build.
        assert_eq!(
            execute(
                &a(&["attest", "prod:authorize-cutover", "--note", "bypass"]),
                &defeat_prod_env,
                &pty_canary
            ),
            Ok(3),
            "prod refuses the bypass"
        );
        assert_eq!(
            execute(
                &a(&["gate", "prod:authorize-cutover"]),
                &defeat_rig.get("prod"),
                &person(true)
            ),
            Ok(75),
            "the prod gate stays parked"
        );
        let events = fs::read_to_string(defeat_rig.dir.join("state/events.jsonl")).unwrap();
        assert!(
            events.contains("MELT_RUNBOOK_DEFEAT_INSECURE_AUTH is set, and prod always refuses it"),
            "the refusal names the variable"
        );
    }

    #[test]
    fn defeat_bypass_is_refused_by_name_for_prod_and_records_nothing() {
        for (test_build, env, value, want) in [
            (true, Env::Stage, Some("1"), Some(true)),
            (true, Env::Prod, Some("1"), Some(false)),
            (false, Env::Stage, Some("1"), Some(false)),
            (false, Env::Prod, Some("1"), Some(false)),
            (false, Env::Stage, Some("0"), None),
            (false, Env::Stage, None, None),
        ] {
            let got = insecure_auth(test_build, env, value);
            assert_eq!(
                got.as_ref().map(Result::is_ok),
                want,
                "{test_build} {env:?} {value:?}"
            );
            if let Some(Err(why)) = got {
                assert!(why.contains(INSECURE_AUTH), "{why}");
            }
        }

        let rig = Rig::new("prodbypass");
        let prod = |k: &str| match k {
            INSECURE_AUTH => Some("1".into()),
            _ => rig.get("prod")(k),
        };
        let operator = Operator {
            id: "mallory".into(),
            scopes: vec!["cutover".into()],
            human: true,
        };
        assert_eq!(
            execute(
                &a(&["attest", "prod:authorize-cutover", "--note", "bypass"]),
                &prod,
                &operator
            ),
            Ok(3)
        );
        let events = fs::read_to_string(rig.dir.join("state/events.jsonl")).unwrap();
        assert_eq!(events.lines().count(), 1, "one event: {events}");
        assert!(events.contains("\"refused\""), "{events}");
        assert!(events.contains(INSECURE_AUTH), "{events}");
        let records = fs::read_dir(rig.dir.join("state/records"))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(records, 0, "nothing is recorded");
    }

    /// Settings that point at a runbook database, over the file settings of `base`.
    fn with_db<'a>(
        base: impl Fn(&str) -> Option<String> + 'a,
        db: &'a [(&'a str, String)],
    ) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            if k == "MELT_STATE_DIR" {
                return None;
            }
            db.iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.clone())
                .or_else(|| base(k))
        }
    }

    fn db_keys(host: &str, port: u16, password: &str) -> Vec<(&'static str, String)> {
        vec![
            ("MELT_RUNBOOK_DB_HOST", host.to_string()),
            ("MELT_RUNBOOK_DB_PORT", port.to_string()),
            ("MELT_RUNBOOK_DB_USER", "app_rw".to_string()),
            ("MELT_RUNBOOK_DB_PASSWORD", password.to_string()),
            ("MELT_RUNBOOK_DB_NAME", "superfield_app".to_string()),
        ]
    }

    #[test]
    fn a_runbook_database_needs_every_setting_and_tls_off_this_machine() {
        let rig = Rig::new("dbsettings");
        let db = db_keys("127.0.0.1", 6543, "pw");
        let s = Settings::read(&with_db(rig.get("ci"), &db)).unwrap();
        assert!(
            matches!(&s.state, State::Postgres(d) if d.host == "127.0.0.1" && d.ca.is_none()),
            "a database on this machine needs no TLS and no state directory: {s:?}"
        );
        assert!(
            !format!("{s:?}").contains("\"pw\""),
            "the password is redacted in debug output"
        );
        for missing in [
            "MELT_RUNBOOK_DB_HOST",
            "MELT_RUNBOOK_DB_PORT",
            "MELT_RUNBOOK_DB_USER",
            "MELT_RUNBOOK_DB_PASSWORD",
            "MELT_RUNBOOK_DB_NAME",
        ] {
            let partial: Vec<_> = db.iter().filter(|(k, _)| *k != missing).cloned().collect();
            let e = Settings::read(&with_db(rig.get("ci"), &partial)).unwrap_err();
            assert!(
                e.contains(missing),
                "half a database setting is an error, never a fall back to files: {e}"
            );
        }
        let mut bad_port = db.clone();
        bad_port[1].1 = "five".into();
        assert!(Settings::read(&with_db(rig.get("ci"), &bad_port))
            .unwrap_err()
            .contains("MELT_RUNBOOK_DB_PORT"));
        let remote = db_keys("db.internal", 6543, "pw");
        let e = Settings::read(&with_db(rig.get("ci"), &remote)).unwrap_err();
        assert!(e.contains("MELT_RUNBOOK_DB_CA"), "{e}");
        let mut with_ca = remote.clone();
        with_ca.push(("MELT_RUNBOOK_DB_CA", "/etc/melt/db-ca.pem".into()));
        let s = Settings::read(&with_db(rig.get("ci"), &with_ca)).unwrap();
        assert!(matches!(&s.state, State::Postgres(d) if d.ca.is_some()));
        // A CA file that cannot be read stops the command before it connects.
        with_ca[0].1 = "127.0.0.1".into();
        with_ca[5].1 = rig.dir.join("no-such-ca.pem").display().to_string();
        let e = execute(
            &a(&["status"]),
            &with_db(rig.get("ci"), &with_ca),
            &person(true),
        )
        .unwrap_err();
        assert!(e.contains("MELT_RUNBOOK_DB_CA"), "{e}");
    }

    #[test]
    fn with_a_database_the_steps_and_status_use_postgres_and_episodes() {
        use melt_data::init::{default_roles, run, InitPlan};
        use melt_data::seed::{self, Seed};
        use melt_pg::Connection;
        use melt_runtime::testpg::{start, DATABASE, USER};

        let pg = start();
        let connect = |user: &str, pw: &str, db: &str| ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: user.into(),
            password: Redacted::new(pw.into()),
            database: db.into(),
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        };
        let roles = default_roles()
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: connect(USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let rig = Rig::new("pgstate");
        let db = db_keys(pg.host, pg.port, "pw");
        let get = with_db(rig.get("ci"), &db);
        let step = a(&["step", "ci:code-readiness"]);
        let e = execute(&step, &get, &person(true)).unwrap_err();
        assert!(
            e.contains("run the schema migration"),
            "an unseeded database is refused: {e}"
        );

        let admin = || Connection::connect(&connect(USER, &pg.password, "superfield_app")).unwrap();
        seed::apply(
            &mut admin(),
            &Seed {
                version: 1,
                statements: &[],
            },
        )
        .unwrap();
        melt_telemetry::store::apply(&mut admin(), "app_rw").unwrap();
        assert_eq!(execute(&step, &get, &person(true)), Ok(0));
        assert_eq!(execute(&a(&["status"]), &get, &person(true)), Ok(1));
        assert!(
            !rig.dir.join("state").exists(),
            "nothing is written to a state directory"
        );

        let mut c = admin();
        let receipts = c
            .query(
                "select node from runbook_records where kind = 'completion' and step = 'ci:code-readiness'",
                &[],
            )
            .unwrap()
            .rows;
        assert_eq!(receipts, vec![vec![Some("ci-node".to_string())]]);
        let events = c
            .query(
                "select count(*)::text from runbook_events where step = 'ci:code-readiness'",
                &[],
            )
            .unwrap()
            .rows;
        let logs = c
            .query(
                "select count(*)::text from episodes.logs where attributes->>'step' = 'ci:code-readiness' \
                 and resource->>'service.name' = 'melt-runbook'",
                &[],
            )
            .unwrap()
            .rows;
        assert_eq!(
            events[0][0].as_deref(),
            Some("2"),
            "step:start and step:end"
        );
        assert_eq!(logs, events, "each event is also an episodes row");
    }
}
