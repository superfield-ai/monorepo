//! SCRAM verifier release tests (ADR 0013, "The server's own bootstrap").
//!
//! The password is a synthetic marker. The first test hands the released
//! verifier to a real Postgres from melt testpg (`scram-sha-256` host
//! authentication) as a role's password, reads it back unchanged from
//! `pg_authid`, and logs in as that role over SCRAM-SHA-256 with the password
//! core kept. The others scan every file the store wrote, every audit record,
//! every refusal reason and every `Debug` output for the password and the
//! verifier. The defeat run turns the policy check off and shows the peer
//! whose rule does not name the mode then gets a verifier.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256, SCRAM_SHA_256};
use postgres_protocol::message::backend::Message as Backend;
use postgres_protocol::message::frontend;

use super::*;
use crate::audit::{AuditRecord, OUTCOME_DENIED_BASE};
use crate::policy::tests::policy;
use crate::policy::{Constraints, Rule, RuleKind, Selectors};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const OTHER: u32 = 1001;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const PROVIDER: &str = "melt-pg";
const PW: &[u8] = b"SYNTHETIC-ADMIN-PASSWORD-7d41c0-do-not-leak";
const ADMIN_PATH: &str = "/melt/db/postgres";

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.pg_providers = BTreeSet::from([PROVIDER.to_string()]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    /// A store whose policy is `rules`, with the vault initialized and the
    /// admin password imported for `APP` as a Tier 1 entry of the Postgres
    /// provider, as `melt init-host` imports it.
    fn stocked(&self, cfg: Config, rules: Vec<Rule>) -> Runtime {
        let rt = Runtime::bootstrap(cfg).unwrap();
        rt.apply_policy(ADMIN, &policy(rules).encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        let pw = Zeroizing::new(PW.to_vec());
        assert_eq!(
            rt.import_secret(ADMIN, APP, ADMIN_PATH, 1, PROVIDER, pw),
            Ok(1)
        );
        rt
    }
}

fn rule(id: &str, action: policy::Action, uid: u32, modes: Option<&[DeliveryMode]>) -> Rule {
    Rule {
        id: id.into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([action]),
            uids: BTreeSet::from([uid]),
            paths: BTreeSet::from([ADMIN_PATH.to_string()]),
            tiers: BTreeSet::from([1]),
        },
        constraints: Constraints {
            delivery_modes: modes.map(|m| m.iter().copied().collect()),
            ..Default::default()
        },
    }
}

/// The policy that lets `APP` have a verifier of the admin password, and
/// nothing else.
fn app_may_bootstrap() -> Vec<Rule> {
    vec![rule(
        "boot",
        policy::Action::Release,
        APP,
        Some(&[DeliveryMode::ScramVerifier]),
    )]
}

fn files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            out.extend(files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn audit_records(e: &Env) -> Vec<AuditRecord> {
    let mut out = Vec::new();
    crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |_, a| {
        if let Some(sa) = a {
            out.push(AuditRecord::decode(&sa.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    out
}

/// One SCRAM-SHA-256 login as `user` to `host:port` with `password`.
/// `Ok` only after the server proved itself and sent `AuthenticationOk`.
fn scram_login(host: &str, port: u16, user: &str, password: &[u8]) -> Result<(), String> {
    let mut s = TcpStream::connect((host, port)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut out = BytesMut::new();
    frontend::startup_message([("user", user), ("database", "postgres")], &mut out)
        .map_err(|e| e.to_string())?;
    s.write_all(&out).map_err(|e| e.to_string())?;
    let mut inbuf = BytesMut::new();
    let mut scram: Option<ScramSha256> = None;
    loop {
        let msg = loop {
            if let Some(m) = Backend::parse(&mut inbuf).map_err(|e| e.to_string())? {
                break m;
            }
            let mut chunk = [0u8; 4096];
            let n = s.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("the server closed the connection".into());
            }
            inbuf.extend_from_slice(&chunk[..n]);
        };
        let mut out = BytesMut::new();
        match msg {
            Backend::AuthenticationSasl(body) => {
                let offered: Vec<String> = body
                    .mechanisms()
                    .map(|m| Ok(m.to_string()))
                    .collect()
                    .map_err(|e: std::io::Error| e.to_string())?;
                if !offered.iter().any(|m| m == SCRAM_SHA_256) {
                    return Err(format!("no SCRAM-SHA-256 in {offered:?}"));
                }
                let c = ScramSha256::new(password, ChannelBinding::unsupported());
                frontend::sasl_initial_response(SCRAM_SHA_256, c.message(), &mut out)
                    .map_err(|e| e.to_string())?;
                scram = Some(c);
            }
            Backend::AuthenticationSaslContinue(body) => {
                let c = scram.as_mut().ok_or("continue before start")?;
                c.update(body.data()).map_err(|e| e.to_string())?;
                frontend::sasl_response(c.message(), &mut out).map_err(|e| e.to_string())?;
            }
            Backend::AuthenticationSaslFinal(body) => {
                let c = scram.as_mut().ok_or("final before start")?;
                c.finish(body.data()).map_err(|e| e.to_string())?;
            }
            Backend::AuthenticationOk => {
                return if scram.is_some() {
                    Ok(())
                } else {
                    Err("AuthenticationOk without SCRAM".into())
                };
            }
            Backend::ErrorResponse(body) => {
                let fields: Vec<String> = body
                    .fields()
                    .map(|f| Ok(String::from_utf8_lossy(f.value_bytes()).into_owned()))
                    .collect()
                    .map_err(|e: std::io::Error| e.to_string())?;
                return Err(fields.join(" "));
            }
            _ => return Err("unexpected message during authentication".into()),
        }
        if !out.is_empty() {
            s.write_all(&out).map_err(|e| e.to_string())?;
        }
    }
}

#[test]
fn postgres_stores_the_released_verifier_unchanged_and_the_password_core_kept_logs_in() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_bootstrap());
    let got = rt.release_scram_verifier(APP, ADMIN_PATH).unwrap();
    assert_eq!((got.path.as_str(), got.version), (ADMIN_PATH, 1));
    let verifier = got.expose().to_string();
    assert!(verifier.starts_with("SCRAM-SHA-256$4096:"), "{verifier:?}");
    assert!(!contains(verifier.as_bytes(), PW));
    // Each release has a fresh salt.
    let again = rt.release_scram_verifier(APP, ADMIN_PATH).unwrap();
    assert_ne!(again.expose(), verifier);

    let pg = melt_runtime::testpg::start();
    // What initdb does with `--pwfile`: `ALTER ROLE ... PASSWORD '<line>'`.
    // The verifier has no quote or backslash ("the client may assume the
    // returned string doesn't contain any special characters").
    pg.psql(&format!("create role boot login password '{verifier}'"))
        .expect("create the role from the verifier");
    let stored = pg
        .psql("select rolpassword from pg_authid where rolname = 'boot'")
        .unwrap();
    assert_eq!(stored, verifier, "Postgres stored the verifier unchanged");
    // The password core kept logs in, so the verifier is the password's.
    scram_login(pg.host, pg.port, "boot", PW).expect("SCRAM login with the vault's password");
    // The verifier itself is not a password: offered as one, it is refused.
    let e2 = scram_login(pg.host, pg.port, "boot", verifier.as_bytes()).unwrap_err();
    assert!(e2.contains("28P01") || e2.contains("password"), "{e2}");
}

#[test]
fn only_the_owner_whose_rule_names_the_mode_gets_a_verifier() {
    let e = env();
    // OTHER has a rule naming the mode, but the entry is held for APP.
    let mut rules = app_may_bootstrap();
    rules.push(rule(
        "other",
        policy::Action::Release,
        OTHER,
        Some(&[DeliveryMode::ScramVerifier]),
    ));
    let rt = e.stocked(e.cfg(), rules);
    let r = rt.release_scram_verifier(OTHER, ADMIN_PATH).unwrap_err();
    assert_eq!(r, Refusal::Vault(VaultFault::NoSuchSecret));
    assert_eq!(release_refusal_reason(&r), "unknown secret");
    let r = rt
        .release_scram_verifier(APP, "/melt/db/missing")
        .unwrap_err();
    assert_eq!(release_refusal_reason(&r), "unknown secret");
    assert!(rt.release_scram_verifier(APP, ADMIN_PATH).is_ok());
}

#[test]
fn a_rule_that_does_not_name_the_mode_grants_nothing() {
    let cases: [(&str, policy::Action, Option<&[DeliveryMode]>); 4] = [
        // Unbounded delivery modes: explicit only, as for the environment.
        ("unbounded", policy::Action::Release, None),
        (
            "socket-release",
            policy::Action::Release,
            Some(&[DeliveryMode::SocketRelease]),
        ),
        (
            "environment",
            policy::Action::Release,
            Some(&[DeliveryMode::Environment]),
        ),
        // The broker's own rule never grants a verifier.
        (
            "authorize",
            policy::Action::Authorize,
            Some(&[DeliveryMode::CcsdProxy, DeliveryMode::ScramVerifier]),
        ),
    ];
    for (id, action, modes) in cases {
        let e = env();
        let rt = e.stocked(e.cfg(), vec![rule(id, action, APP, modes)]);
        let r = rt.release_scram_verifier(APP, ADMIN_PATH).unwrap_err();
        assert!(
            matches!(r, Refusal::Policy(_)),
            "{id}: {r:?} should be a policy refusal"
        );
        let reason = release_refusal_reason(&r);
        assert!(reason.starts_with("unauthorized peer"), "{id}: {reason}");
    }
}

#[test]
fn defeat_run_without_the_policy_check_an_unbounded_rule_yields_a_verifier() {
    let e = env();
    let mut cfg = e.cfg();
    cfg.defeat_verifier_policy = true;
    // The same unbounded rule the test above refuses. Only the policy check
    // and its explicit opt-in stood between the peer and the verifier.
    let rt = e.stocked(
        cfg,
        vec![rule("unbounded", policy::Action::Release, APP, None)],
    );
    let got = rt.release_scram_verifier(APP, ADMIN_PATH).unwrap();
    assert!(got.expose().starts_with("SCRAM-SHA-256$"));
}

#[test]
fn only_a_postgres_providers_entry_has_a_verifier_and_a_denial_stops_it() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_bootstrap());
    // A static secret of ADR 0012 at a path the rule names is not a broker's
    // role password.
    let rules = vec![Rule {
        selectors: Selectors {
            paths: BTreeSet::from(["/melt/db-env/postgres".to_string()]),
            tiers: BTreeSet::from([0]),
            ..app_may_bootstrap()[0].selectors.clone()
        },
        ..app_may_bootstrap()[0].clone()
    }];
    let e2 = env();
    let rt2 = Runtime::bootstrap(e2.cfg()).unwrap();
    rt2.apply_policy(ADMIN, &policy(rules).encode()).unwrap();
    rt2.init_vault(ADMIN).unwrap();
    rt2.store_static_secret(
        ADMIN,
        APP,
        "/melt/db-env/postgres",
        Zeroizing::new(PW.to_vec()),
    )
    .unwrap();
    assert_eq!(
        rt2.release_scram_verifier(APP, "/melt/db-env/postgres")
            .unwrap_err(),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
    // An entry of a provider that is not a Postgres provider has none either.
    rt.import_secret(
        ADMIN,
        APP,
        "/melt/db/http",
        1,
        "http-app",
        Zeroizing::new(PW.to_vec()),
    )
    .unwrap();
    assert_eq!(
        rt.release_scram_verifier(APP, "/melt/db/http").unwrap_err(),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
    // A standing denial of the principal stops the release.
    rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    let r = rt.release_scram_verifier(APP, ADMIN_PATH).unwrap_err();
    assert_eq!(r, Refusal::Denied);
}

#[test]
fn every_release_is_audited_by_name_digest_and_nothing_holds_the_password_or_verifier() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_bootstrap());
    let got = rt.release_scram_verifier(APP, ADMIN_PATH).unwrap();
    let verifier = got.expose().to_string();
    assert!(!format!("{got:?}").contains("SCRAM"));
    assert!(!format!("{got:?}").contains("SYNTHETIC"));
    let refused = rt.release_scram_verifier(OTHER, ADMIN_PATH).unwrap_err();
    assert!(!release_refusal_reason(&refused).contains("SYNTHETIC"));
    drop(got);
    rt.verify_audit().unwrap();
    rt.shutdown_clean().unwrap();

    let records = audit_records(&e);
    let digest = secret_name_digest(ADMIN_PATH);
    let releases: Vec<&AuditRecord> = records
        .iter()
        .filter(|r| r.action == AuditAction::ScramVerifierRelease as u8)
        .collect();
    assert_eq!(releases.len(), 2);
    assert_eq!(
        (
            releases[0].principal_uid,
            releases[0].outcome,
            releases[0].detail
        ),
        (APP, OUTCOME_ALLOWED, digest)
    );
    assert_eq!(releases[1].principal_uid, OTHER);
    assert!(releases[1].outcome > OUTCOME_DENIED_BASE);
    assert_eq!(releases[1].detail, digest);
    // A verifier release is never recorded as a plaintext release.
    assert!(records
        .iter()
        .all(|r| r.action != AuditAction::SecretRelease as u8));
    // No file the store wrote holds the password or the verifier.
    let stored_key = verifier.split('$').nth(2).unwrap().to_string();
    for f in files(e.dir.path()) {
        let bytes = std::fs::read(&f).unwrap();
        assert!(!contains(&bytes, PW), "{} holds the password", f.display());
        assert!(
            !contains(&bytes, stored_key.as_bytes()),
            "{} holds the verifier",
            f.display()
        );
    }
}
