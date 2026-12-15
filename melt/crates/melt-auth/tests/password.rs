//! Passwords against real Postgres and a real CCSD (owner decision of 7 November 2026, `docs/decisions.md`): the first
//! administrator from CCSD, admin-issued one-time passwords, restricted sessions until rotation, own-subject passkey
//! registration, the rate limiter and the pre-issue hook on every sign-in path, and no plaintext anywhere.
//!
//! CCSD is a real `ccsd_core::runtime::Runtime` behind its real daemon socket, in the test process, with this UID as
//! administrator and as the workload the first administrator's Argon2id hash is released to (ccsd ADR 0012, "The
//! administrator's hash release"), as melt-cli's tests run it. The plaintext stays in CCSD.

use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config as RuntimeConfig, Runtime, PASSWORD_HASH_PROVIDER};
use melt_auth::authenticator::{self, AuthError, RevocationStore};
use melt_auth::passkey::{self, PasskeyConfig, PasskeyError, Passkeys};
use melt_auth::password::{
    self, Bootstrap, PasswordError, PasswordPolicy, Passwords, Refusal, Weakness,
};
use melt_auth::ratelimit::{BucketConfig, DelayConfig, LoginGuard};
use melt_auth::recovery::KdfParams;
use melt_auth::session::{
    is_restricted, PreIssue, RestrictedAction, SessionError, Sessions, RESTRICTED_SCOPE,
};
use melt_auth::token::{generate_signing_key, Claims, Issuer, Verifier};
use melt_core::Redacted;
use melt_cred::ccsd::CcsdClient;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool, Transaction};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_test::password::{assert_absent, generate, scan, store_rotated_admin};
use melt_test::webauthn::SoftAuthenticator;
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::time::Duration;

const NOW: u64 = 1_800_000_000;
const RP_ID: &str = "example.test";
const ORIGIN: &str = "https://app.example.test";
const IP: &str = "198.51.100.7";
const ADMIN: &str = "admin";
const ADMIN_PATH: &str = "/melt/app/first-admin";
const STORE_ID: [u8; 16] = [9; 16];
/// The tier of the first administrator's password entry: Tier 1, the production tier, since only its hash leaves CCSD.
const ADMIN_TIER: u8 = 1;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn red(s: &str) -> Redacted<String> {
    Redacted::new(s.to_string())
}

/// A short private directory under `TMPDIR`, removed on drop. A socket path must fit in 108 bytes.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let mut raw = [0u8; 4];
        getrandom::fill(&mut raw).unwrap();
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let p = std::env::temp_dir().join(format!("mau-{tag}-{hex}"));
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// CCSD core behind its daemon socket. This UID is the administrator, and policy releases exactly the Argon2id hash
/// of `ADMIN_PATH`, or the path given to [`TestCcsd::start_for`], to it over the socket (`argon2id-hash`, Tier 1),
/// never the plaintext.
struct TestCcsd {
    socket: PathBuf,
    path: String,
    _rt: Arc<Runtime>,
    _store: Dir,
    _sock: Dir,
    _tokio: tokio::runtime::Runtime,
}

impl TestCcsd {
    fn start() -> TestCcsd {
        TestCcsd::start_for(ADMIN_PATH)
    }

    fn start_for(path: &str) -> TestCcsd {
        let store = Dir::new("store");
        let sock = Dir::new("sock");
        let mut cfg = RuntimeConfig::new(&store.0, STORE_ID);
        cfg.admins = BTreeSet::from([me()]);
        let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
        let policy = Policy {
            store_id: STORE_ID,
            policy_epoch: 1,
            roster_epoch: 1,
            mode: Mode::Development,
            rules: vec![Rule {
                id: "first-admin".into(),
                kind: RuleKind::Allow,
                selectors: Selectors {
                    actions: BTreeSet::from([Action::Release]),
                    uids: BTreeSet::from([me()]),
                    paths: BTreeSet::from([path.to_string()]),
                    tiers: BTreeSet::from([ADMIN_TIER]),
                },
                constraints: Constraints {
                    delivery_modes: Some(BTreeSet::from([DeliveryMode::Argon2idHash])),
                    ..Default::default()
                },
            }],
            sources: Default::default(),
        };
        rt.apply_policy(me(), &policy.encode()).unwrap();
        let socket = sock.0.join("core.sock");
        let tokio = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        {
            let _g = tokio.enter();
            let daemon = Daemon::bind(DaemonConfig {
                socket_path: socket.clone(),
                allowed_uids: BTreeSet::from([me()]),
                frame_deadline: Duration::from_secs(5),
            })
            .unwrap()
            .with_runtime(Arc::clone(&rt))
            .with_log_sink(Arc::new(|_| {}));
            tokio.spawn(daemon.run());
        }
        TestCcsd {
            socket,
            path: path.to_string(),
            _rt: rt,
            _store: store,
            _sock: sock,
            _tokio: tokio,
        }
    }

    fn client(&self) -> CcsdClient {
        CcsdClient::connect(&self.socket, Duration::from_secs(10)).unwrap()
    }

    /// The CCSD administrator imports the first administrator's password, held for this UID under the password-hash
    /// provider, as `ccsd-ctl vault import --provider ccsd-password-hash` does (ADR 0012, "The administrator's hash
    /// release").
    fn store_admin_password(&self, password: &str) {
        match self.client().vault_init() {
            Ok(()) => {}
            Err(e) if e.is_vault_exists() => {}
            Err(e) => panic!("vault init: {e}"),
        }
        self.client()
            .vault_import(
                me(),
                &self.path,
                ADMIN_TIER,
                PASSWORD_HASH_PROVIDER,
                password.as_bytes(),
            )
            .unwrap();
    }
}

struct Env {
    pg: Scope,
    key: p256::ecdsa::SigningKey,
    clock: Arc<AtomicU64>,
}

impl Env {
    fn new() -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let mut app =
            Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap();
        authenticator::apply(&mut app).unwrap();
        passkey::apply(&mut app).unwrap();
        password::apply(&mut app).unwrap();
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        Env {
            pg,
            key: generate_signing_key().unwrap(),
            clock: Arc::new(AtomicU64::new(NOW)),
        }
    }

    fn pool(&self) -> Pool {
        Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            4,
        )
    }

    fn audit(&self) -> Arc<AuditLog> {
        Arc::new(AuditLog::new(
            Pool::new(
                opts(
                    &self.pg,
                    &self.pg.name("audit_w"),
                    "pw",
                    &self.pg.name("superfield_audit"),
                ),
                2,
            ),
            Arc::new(Kms::new(vec![(1, [6u8; 32])]).unwrap()),
        ))
    }

    fn sessions(&self) -> Sessions {
        let clock = self.clock.clone();
        Sessions::new(
            Issuer::new(self.key.clone(), "k1"),
            Verifier::new(vec![("k1".into(), *self.key.verifying_key())]),
            RevocationStore::new(self.pool()),
            900,
        )
        .unwrap()
        .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn policy() -> PasswordPolicy {
        PasswordPolicy {
            cost: KdfParams::FLOOR,
            ..PasswordPolicy::default()
        }
    }

    fn passwords_with(&self, guard: Arc<LoginGuard>, policy: PasswordPolicy) -> Passwords {
        let clock = self.clock.clone();
        Passwords::new(self.pool(), self.audit(), guard, policy)
            .unwrap()
            .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn passwords(&self) -> Passwords {
        self.passwords_with(Arc::new(LoginGuard::with_defaults()), Env::policy())
    }

    fn passkeys_with(&self, guard: Arc<LoginGuard>) -> Passkeys {
        let clock = self.clock.clone();
        Passkeys::new(
            self.pool(),
            self.audit(),
            guard,
            &PasskeyConfig {
                rp_id: RP_ID.into(),
                origin: ORIGIN.into(),
            },
        )
        .unwrap()
        .with_clock(move || clock.load(Ordering::SeqCst))
    }

    fn admin_conn(&self, db: &str) -> Connection {
        Connection::connect(&opts(&self.pg, USER, &self.pg.password, &self.pg.name(db))).unwrap()
    }

    /// Every row of `table` in `db`, as JSON text, for the plaintext scan.
    fn dump(&self, db: &str, table: &str) -> String {
        self.admin_conn(db)
            .query(
                &format!(
                    "select coalesce(string_agg(row_to_json(t)::text, '\n'), '') from {table} t"
                ),
                &[],
            )
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap_or_default()
    }

    fn audit_actions(&self) -> Vec<String> {
        self.admin_conn("superfield_audit")
            .query(
                "select action || ':' || resource_id || ':' || result from audit_log order by id",
                &[],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| r[0].clone().unwrap_or_default())
            .collect()
    }

    /// Bootstrap the administrator from a fresh CCSD and rotate its first password. Returns its full-session claims
    /// and its rotated password.
    fn rotated_admin(&self, pw: &Passwords, sessions: &Sessions) -> (Claims, String) {
        let ccsd = TestCcsd::start();
        let first = generate(24);
        ccsd.store_admin_password(&first);
        assert_eq!(
            pw.bootstrap_admin(ADMIN, &mut ccsd.client(), ADMIN_PATH)
                .unwrap(),
            Bootstrap::Created
        );
        let signed = pw.sign_in(sessions, ADMIN, &red(&first), IP, &[]).unwrap();
        assert!(signed.restricted);
        let restricted = sessions
            .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
            .unwrap();
        let second = generate(24);
        let full = pw
            .rotate(sessions, &restricted, &red(&first), &red(&second), IP, &[])
            .unwrap();
        (sessions.authenticate(&full.token).unwrap(), second)
    }
}

fn refusal(r: Result<impl std::fmt::Debug, PasswordError>) -> Refusal {
    match r {
        Err(PasswordError::Refused(why)) => why,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// ---- the whole flow ----

#[test]
fn admin_bootstraps_from_ccsd_creates_a_user_who_signs_in_restricted_adds_a_passkey_and_rotates() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();

    // The administrator, from CCSD, must rotate first. Until then it cannot create anyone.
    let ccsd = TestCcsd::start();
    let first = generate(24);
    ccsd.store_admin_password(&first);
    assert_eq!(
        pw.bootstrap_admin(ADMIN, &mut ccsd.client(), ADMIN_PATH)
            .unwrap(),
        Bootstrap::Created
    );
    let signed = pw.sign_in(&sessions, ADMIN, &red(&first), IP, &[]).unwrap();
    assert!(signed.restricted);
    let restricted_admin = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    assert_eq!(
        refusal(pw.create_user(&restricted_admin, "alice", &red(&generate(24)))),
        Refusal::NotAdmin
    );
    let admin_pw = generate(24);
    let full = pw
        .rotate(
            &sessions,
            &restricted_admin,
            &red(&first),
            &red(&admin_pw),
            IP,
            &[],
        )
        .unwrap();
    let admin = sessions.authenticate(&full.token).unwrap();
    assert!(!is_restricted(&admin));
    // The restricted session ended with the rotation.
    assert!(matches!(
        sessions.authenticate_for(&signed.session.token, RestrictedAction::RotatePassword),
        Err(AuthError::Revoked)
    ));
    // The first password from CCSD no longer signs in.
    assert_eq!(
        refusal(pw.sign_in(&sessions, ADMIN, &red(&first), "203.0.113.1", &[])),
        Refusal::WrongPassword
    );

    // The administrator creates alice with a one-time password.
    let one_time = password::generate_one_time().unwrap();
    pw.create_user(&admin, "alice", &one_time).unwrap();

    // Alice's first sign-in is restricted: the same hardened cookie, but only rotation and passkey registration.
    let signed = pw
        .sign_in(&sessions, "alice", &one_time, IP, &["orders:read"])
        .unwrap();
    assert!(signed.restricted);
    let cookie = sessions.set_cookie_header(&signed.session);
    for part in [
        "HttpOnly",
        "Secure",
        "SameSite=Strict",
        "Path=/",
        "__Host-melt-session=",
    ] {
        assert!(cookie.contains(part), "{cookie} lacks {part}");
    }
    assert_eq!(
        signed.session.claims.scopes,
        vec![RESTRICTED_SCOPE.to_string()]
    );
    assert!(matches!(
        sessions.authenticate(&signed.session.token),
        Err(AuthError::Unauthenticated)
    ));
    let alice = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RegisterPasskey)
        .unwrap();

    // Alice registers a passkey on her own subject, and it signs her in.
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let up = pw.step_up(&alice, &one_time, IP).unwrap();
    let options = pk
        .begin_own_registration(&alice, "alice", Some(&up))
        .unwrap();
    pk.finish_own_registration(&alice, "alice", a.register(&options).as_bytes())
        .unwrap();
    let options = pk.begin_assertion("alice", IP).unwrap();
    assert_eq!(
        pk.finish_assertion("alice", IP, a.assert(&options).as_bytes())
            .unwrap(),
        "alice"
    );

    // Alice rotates and gets a full session with the scopes asked for.
    let alice_pw = generate(24);
    let claims = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    let full = pw
        .rotate(
            &sessions,
            &claims,
            &one_time,
            &red(&alice_pw),
            IP,
            &["orders:read"],
        )
        .unwrap();
    let full = sessions.authenticate(&full.token).unwrap();
    assert_eq!(full.sub, "alice");
    assert_eq!(full.scopes, vec!["orders:read".to_string()]);
    // The next sign-in is a full session.
    let again = pw
        .sign_in(&sessions, "alice", &red(&alice_pw), IP, &["orders:read"])
        .unwrap();
    assert!(!again.restricted);
    assert!(sessions.authenticate(&again.session.token).is_ok());

    let actions = env.audit_actions();
    for want in [
        "password.bootstrap:admin:allowed",
        "password.create:alice:allowed",
        "password.rotate:alice:allowed",
        "passkey.register:alice:allowed",
    ] {
        assert!(
            actions.iter().any(|a| a == want),
            "{want} not in {actions:?}"
        );
    }
}

// ---- defeat runs ----

/// Defeat run: a restricted session reaching any route but rotation and passkey registration is refused.
#[test]
fn defeat_run_a_restricted_session_reaching_any_other_route_is_refused() {
    let env = Env::new();
    let pw = env.passwords();
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let one_time = red(&generate(24));
    pw.create_user(&admin, "alice", &one_time).unwrap();
    let signed = pw.sign_in(&sessions, "alice", &one_time, IP, &[]).unwrap();
    // `authenticate` is what every ordinary route (melt-http's `session_auth`) runs.
    assert!(matches!(
        sessions.authenticate(&signed.session.token),
        Err(AuthError::Unauthenticated)
    ));
    // Nobody can put the restricted scope on a full session, or take it off one.
    assert!(matches!(
        sessions.issue("alice", &[RESTRICTED_SCOPE]),
        Err(SessionError::Config(_))
    ));
    // A restricted session is no administrator, even the administrator's.
    let claims = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    assert_eq!(
        refusal(pw.create_user(&claims, "mallory", &red(&generate(24)))),
        Refusal::NotAdmin
    );
}

/// Defeat run: registering a passkey on another subject is refused, and nothing is stored for it.
#[test]
fn defeat_run_registering_a_passkey_on_another_subject_is_refused() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let one_time = red(&generate(24));
    pw.create_user(&admin, "alice", &one_time).unwrap();
    pw.create_user(&admin, "bob", &red(&generate(24))).unwrap();
    let signed = pw.sign_in(&sessions, "alice", &one_time, IP, &[]).unwrap();
    let alice = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RegisterPasskey)
        .unwrap();
    let not_own = |r: Result<String, PasskeyError>| {
        assert!(
            matches!(
                r,
                Err(PasskeyError::Refused(passkey::Refusal::NotOwnSubject))
            ),
            "{r:?}"
        )
    };
    not_own(pk.begin_own_registration(&alice, "bob", None));
    // A ceremony alice started for herself cannot finish on bob.
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let up = pw.step_up(&alice, &one_time, IP).unwrap();
    let options = pk
        .begin_own_registration(&alice, "alice", Some(&up))
        .unwrap();
    not_own(pk.finish_own_registration(&alice, "bob", a.register(&options).as_bytes()));
    assert_eq!(
        env.admin_conn("superfield_app")
            .query(
                "select count(*)::text from passkey_credentials where subject = 'bob'",
                &[]
            )
            .unwrap()
            .rows[0][0]
            .as_deref(),
        Some("0")
    );
    assert!(env
        .audit_actions()
        .iter()
        .any(|a| a == "passkey.register:bob:denied"));
}

/// Every sign-in path honors must-rotate (`docs/decisions.md`, 2026-11-07, passkey sign-in honors must-rotate): a
/// passkey registered in the restricted session signs in restricted until the password is rotated, then full, and the
/// one-time password stops working at the rotation.
#[test]
fn passkey_sign_in_is_restricted_while_the_password_is_must_rotate_and_full_after_rotation() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let one_time = password::generate_one_time().unwrap();
    pw.create_user(&admin, "alice", &one_time).unwrap();
    assert!(pw.must_rotate("alice").unwrap());
    assert!(!pw.must_rotate(ADMIN).unwrap());
    assert!(!pw.must_rotate("nobody").unwrap());

    // One-time password sign-in, then a passkey registered in the restricted session.
    let signed = pw.sign_in(&sessions, "alice", &one_time, IP, &[]).unwrap();
    assert!(signed.restricted);
    let claims = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RegisterPasskey)
        .unwrap();
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let up = pw.step_up(&claims, &one_time, IP).unwrap();
    let options = pk
        .begin_own_registration(&claims, "alice", Some(&up))
        .unwrap();
    pk.finish_own_registration(&claims, "alice", a.register(&options).as_bytes())
        .unwrap();

    // Passkey sign-in while the password is must-rotate: restricted, whatever scopes the app asks for.
    let options = pk.begin_assertion("alice", IP).unwrap();
    let by_passkey = pw
        .passkey_sign_in(
            &sessions,
            &pk,
            "alice",
            IP,
            a.assert(&options).as_bytes(),
            &["orders:read"],
        )
        .unwrap();
    assert!(by_passkey.restricted);
    assert_eq!(
        by_passkey.session.claims.scopes,
        vec![RESTRICTED_SCOPE.to_string()]
    );
    assert!(matches!(
        sessions.authenticate(&by_passkey.session.token),
        Err(AuthError::Unauthenticated)
    ));

    // A failed assertion issues nothing.
    assert!(matches!(
        pw.passkey_sign_in(&sessions, &pk, "alice", IP, b"not json", &[]),
        Err(PasswordError::Passkey(PasskeyError::Refused(_)))
    ));

    // The passkey's restricted session may rotate the password, and gets a full session.
    let restricted = sessions
        .authenticate_for(&by_passkey.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    let alice_pw = generate(24);
    let full = pw
        .rotate(
            &sessions,
            &restricted,
            &one_time,
            &red(&alice_pw),
            IP,
            &["orders:read"],
        )
        .unwrap();
    assert!(sessions.authenticate(&full.token).is_ok());
    assert!(!pw.must_rotate("alice").unwrap());
    // The one-time password stops working once rotated.
    assert_eq!(
        refusal(pw.sign_in(&sessions, "alice", &one_time, "203.0.113.9", &[])),
        Refusal::WrongPassword
    );

    // After rotation, passkey sign-in is a full session with the scopes asked for.
    let options = pk.begin_assertion("alice", IP).unwrap();
    let by_passkey = pw
        .passkey_sign_in(
            &sessions,
            &pk,
            "alice",
            IP,
            a.assert(&options).as_bytes(),
            &["orders:read"],
        )
        .unwrap();
    assert!(!by_passkey.restricted);
    let claims = sessions.authenticate(&by_passkey.session.token).unwrap();
    assert_eq!(claims.sub, "alice");
    assert_eq!(claims.scopes, vec!["orders:read".to_string()]);

    let actions = env.audit_actions();
    assert_eq!(
        actions
            .iter()
            .filter(|a| *a == "password.passkey_sign_in:alice:allowed")
            .count(),
        2,
        "{actions:?}"
    );
}

/// Defeat run: a must-rotate subject who signs in with a passkey registered in the restricted session gets no session
/// any ordinary route accepts. With `Passwords::passkey_sign_in` issuing a full session regardless of must-rotate, it
/// fails because the passkey session authenticates.
#[test]
fn defeat_run_passkey_sign_in_of_a_must_rotate_subject_reaching_an_ordinary_route_is_refused() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let one_time = red(&generate(24));
    pw.create_user(&admin, "alice", &one_time).unwrap();
    let signed = pw.sign_in(&sessions, "alice", &one_time, IP, &[]).unwrap();
    let claims = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RegisterPasskey)
        .unwrap();
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let up = pw.step_up(&claims, &one_time, IP).unwrap();
    let options = pk
        .begin_own_registration(&claims, "alice", Some(&up))
        .unwrap();
    pk.finish_own_registration(&claims, "alice", a.register(&options).as_bytes())
        .unwrap();
    let options = pk.begin_assertion("alice", IP).unwrap();
    let by_passkey = pw
        .passkey_sign_in(
            &sessions,
            &pk,
            "alice",
            IP,
            a.assert(&options).as_bytes(),
            &["orders:read"],
        )
        .unwrap();
    assert!(
        matches!(
            sessions.authenticate(&by_passkey.session.token),
            Err(AuthError::Unauthenticated)
        ),
        "a must-rotate subject's passkey session reached an ordinary route"
    );
    // The one-time password still works until it is rotated: the passkey did not replace the rotation.
    assert!(
        pw.sign_in(&sessions, "alice", &one_time, IP, &[])
            .unwrap()
            .restricted
    );
}

/// Defeat run: a stored plaintext password fails the scan the no-plaintext test runs.
#[test]
fn defeat_run_a_stored_plaintext_password_fails_the_scan() {
    let env = Env::new();
    let pw = env.passwords();
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let one_time = generate(24);
    pw.create_user(&admin, "alice", &red(&one_time)).unwrap();
    assert!(scan(
        &env.dump("superfield_app", "password_credentials"),
        &one_time
    )
    .is_empty());
    // Store the plaintext beside the hash, as a careless schema would.
    env.admin_conn("superfield_app")
        .query(
            "update password_credentials set created_by = $1 where subject = 'alice'",
            &[Some(&one_time)],
        )
        .unwrap();
    let dump = env.dump("superfield_app", "password_credentials");
    assert!(scan(&dump, &one_time).contains(&"plaintext"));
    let caught =
        std::panic::catch_unwind(|| assert_absent("password_credentials", &dump, &one_time));
    assert!(caught.is_err());
    // The phc column refuses a plaintext outright.
    assert!(env
        .admin_conn("superfield_app")
        .query(
            "update password_credentials set phc = $1 where subject = 'alice'",
            &[Some(&one_time)],
        )
        .is_err());
}

// ---- no self sign-up ----

#[test]
fn there_is_no_self_sign_up() {
    let env = Env::new();
    let pw = env.passwords();
    let sessions = env.sessions();
    // Before any administrator exists, nobody can create a subject.
    let stranger = sessions
        .authenticate(&sessions.issue("stranger", &[]).unwrap().token)
        .unwrap();
    assert_eq!(
        refusal(pw.create_user(&stranger, "stranger", &red(&generate(24)))),
        Refusal::NotAdmin
    );
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let alice_pw = red(&generate(24));
    pw.create_user(&admin, "alice", &alice_pw).unwrap();
    let signed = pw.sign_in(&sessions, "alice", &alice_pw, IP, &[]).unwrap();
    let claims = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    let alice_new = generate(24);
    let full = pw
        .rotate(&sessions, &claims, &alice_pw, &red(&alice_new), IP, &[])
        .unwrap();
    let alice = sessions.authenticate(&full.token).unwrap();
    // A signed-in user who is not the administrator creates nobody.
    assert_eq!(
        refusal(pw.create_user(&alice, "carol", &red(&generate(24)))),
        Refusal::NotAdmin
    );
    // The administrator cannot create a subject twice, or replace one's password that way.
    assert_eq!(
        refusal(pw.create_user(&admin, "alice", &red(&generate(24)))),
        Refusal::SubjectExists
    );
    assert!(
        !pw.sign_in(&sessions, "alice", &red(&alice_new), IP, &[])
            .unwrap()
            .restricted
    );
    // A second bootstrap asks CCSD nothing and creates nothing.
    let ccsd = TestCcsd::start();
    assert_eq!(
        pw.bootstrap_admin("admin2", &mut ccsd.client(), ADMIN_PATH)
            .unwrap(),
        Bootstrap::AlreadyDone
    );
    assert_eq!(
        refusal(pw.sign_in(&sessions, "admin2", &red(&generate(24)), IP, &[])),
        Refusal::UnknownSubject
    );
}

// ---- bootstrap ----

#[test]
fn bootstrap_reads_only_ccsd_and_a_refusal_creates_no_administrator() {
    let env = Env::new();
    let pw = env.passwords();
    // Nothing stored at the path: CCSD refuses, and no administrator exists.
    let ccsd = TestCcsd::start();
    match ccsd.client().vault_init() {
        Ok(()) => {}
        Err(e) if e.is_vault_exists() => {}
        Err(e) => panic!("vault init: {e}"),
    }
    let err = pw
        .bootstrap_admin(ADMIN, &mut ccsd.client(), ADMIN_PATH)
        .unwrap_err();
    assert!(matches!(err, PasswordError::Ccsd(_)), "{err:?}");
    assert_eq!(err.to_string(), "authentication unavailable");
    assert_eq!(env.dump("superfield_app", "password_credentials"), "");
    // A path the policy does not release is refused too.
    let first = generate(24);
    ccsd.store_admin_password(&first);
    assert!(matches!(
        pw.bootstrap_admin(ADMIN, &mut ccsd.client(), "/melt/app/other"),
        Err(PasswordError::Ccsd(_))
    ));
    // The plaintext never leaves CCSD: asking for it over the socket release gets nothing, not even in a
    // Development profile, because the entry is a password-hash entry.
    let err = ccsd.client().secret_release(ADMIN_PATH).unwrap_err();
    assert!(err.to_string().contains("unknown secret"), "{err}");
    assert_absent("the refusal", &format!("{err} {err:?}"), &first);
    assert_eq!(env.dump("superfield_app", "password_credentials"), "");
    // CCSD's Argon2id hash is stored as it came, at CCSD's cost, flagged must-rotate.
    assert_eq!(
        pw.bootstrap_admin(ADMIN, &mut ccsd.client(), ADMIN_PATH)
            .unwrap(),
        Bootstrap::Created
    );
    let row = env
        .admin_conn("superfield_app")
        .query(
            "select phc, must_rotate::text, admin::text, created_by from password_credentials",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(row.len(), 1);
    assert!(row[0][0]
        .as_deref()
        .unwrap()
        .starts_with("$argon2id$v=19$m=65536,t=3,p=1$"));
    assert_eq!(row[0][1].as_deref(), Some("true"));
    assert_eq!(row[0][2].as_deref(), Some("true"));
    assert_eq!(row[0][3].as_deref(), Some("ccsd:/melt/app/first-admin"));
    assert_absent("the stored row", row[0][0].as_deref().unwrap(), &first);
    // The stored hash verifies the operator's password, and only it.
    let sessions = env.sessions();
    assert_eq!(
        refusal(pw.sign_in(&sessions, ADMIN, &red(&generate(24)), IP, &[])),
        Refusal::WrongPassword
    );
    assert!(
        pw.sign_in(&sessions, ADMIN, &red(&first), IP, &[])
            .unwrap()
            .restricted
    );
    // The audit names CCSD's hash release, never the password or the hash.
    let audit = env.dump("superfield_audit", "audit_log");
    assert_absent("the audit", &audit, &first);
    assert!(!audit.contains(row[0][0].as_deref().unwrap()));
}

/// A stand-in CCSD that answers one `PasswordHashRelease` with `phc`, so the test controls what CCSD would release.
fn fake_ccsd_releasing(phc: String) -> (Dir, PathBuf, std::thread::JoinHandle<()>) {
    use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};
    let dir = Dir::new("fake");
    let socket = dir.0.join("core.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let served = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req = read_frame(&mut stream).unwrap();
        let Message::PasswordHashRelease { path } = req.message else {
            panic!("expected a PasswordHashRelease");
        };
        let reply = Frame {
            request_id: req.request_id,
            message: Message::PasswordHashReleased {
                path,
                version: 1,
                phc: SecretBytes::new(phc.into_bytes()),
            },
        };
        write_frame(&mut stream, &reply).unwrap();
    });
    (dir, socket, served)
}

#[test]
fn a_released_hash_below_the_cost_floor_or_not_argon2id_is_refused_by_name_and_stores_nothing() {
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::{Algorithm, Argon2, Params, Version};
    let env = Env::new();
    let pw = env.passwords();
    let first = generate(24);
    let at = |m: u32, t: u32, alg: Algorithm| {
        Argon2::new(alg, Version::V0x13, Params::new(m, t, 1, None).unwrap())
            .hash_password(
                first.as_bytes(),
                &SaltString::encode_b64(&[7u8; 16]).unwrap(),
            )
            .unwrap()
            .to_string()
    };
    let floor = KdfParams::FLOOR;
    for (what, phc) in [
        (
            "memory below the floor",
            at(floor.memory_kib - 1, floor.passes, Algorithm::Argon2id),
        ),
        (
            "passes below the floor",
            at(floor.memory_kib, floor.passes - 1, Algorithm::Argon2id),
        ),
        (
            "Argon2i",
            at(floor.memory_kib, floor.passes, Algorithm::Argon2i),
        ),
    ] {
        let (_dir, socket, served) = fake_ccsd_releasing(phc.clone());
        let mut client = CcsdClient::connect(&socket, Duration::from_secs(10)).unwrap();
        let err = pw
            .bootstrap_admin(ADMIN, &mut client, ADMIN_PATH)
            .unwrap_err();
        served.join().unwrap();
        match &err {
            PasswordError::Config(m) => assert_eq!(*m, password::RELEASED_HASH_REFUSED, "{what}"),
            // An Argon2i string is refused by the client before it reaches melt-auth.
            PasswordError::Ccsd(e) if what == "Argon2i" => {
                assert!(e.to_string().contains("not an Argon2id PHC string"), "{e}")
            }
            other => panic!("{what}: {other:?}"),
        }
        assert!(!format!("{err} {err:?}").contains(&phc), "{what}");
        assert_absent("the error", &format!("{err} {err:?}"), &first);
        assert_eq!(
            env.dump("superfield_app", "password_credentials"),
            "",
            "{what}"
        );
    }
    // At the floor it is admissible: the check refuses only what would never verify.
    assert!(password::released_hash_admissible(&at(
        floor.memory_kib,
        floor.passes,
        Algorithm::Argon2id
    )));
}

// ---- seeded people from a hash release, in `password/released_hash.rs` ----

#[path = "password/released_hash.rs"]
mod released_hash;

// ---- refusals, the rate limiter, and the pre-issue hook ----

#[test]
fn a_wrong_password_and_the_rate_limit_are_refused_on_every_sign_in_path() {
    let env = Env::new();
    // A tight guard, shared by the password and passkey paths.
    let guard = Arc::new(LoginGuard::new(
        BucketConfig {
            capacity: 100,
            refill_per_sec: 1.0,
            max_keys: 100,
        },
        BucketConfig {
            capacity: 100,
            refill_per_sec: 1.0,
            max_keys: 100,
        },
        DelayConfig::default(),
        // A long first delay, so the account is still delayed when every path is tried, however slow the host.
        DelayConfig {
            base: Duration::from_secs(120),
            ..DelayConfig::default()
        },
    ));
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard.clone());
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let alice_pw = red(&generate(24));
    pw.create_user(&admin, "alice", &alice_pw).unwrap();

    let wrong = red(&generate(24));
    assert_eq!(
        refusal(pw.sign_in(&sessions, "alice", &wrong, "203.0.113.9", &[])),
        Refusal::WrongPassword
    );
    assert_eq!(
        refusal(pw.sign_in(&sessions, "nobody", &wrong, "203.0.113.10", &[])),
        Refusal::UnknownSubject
    );
    // Repeated failures on alice delay every path for alice: password sign-in, rotation, and passkey assertion.
    let mut limited = false;
    for i in 0..20 {
        match pw.sign_in(
            &sessions,
            "alice",
            &wrong,
            &format!("203.0.113.{}", 20 + i),
            &[],
        ) {
            Err(PasswordError::RateLimited(_)) => {
                limited = true;
                break;
            }
            Err(PasswordError::Refused(Refusal::WrongPassword)) => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(limited, "the account was never delayed");
    assert!(matches!(
        pw.sign_in(&sessions, "alice", &alice_pw, "203.0.113.99", &[]),
        Err(PasswordError::RateLimited(_))
    ));
    assert!(matches!(
        pk.begin_assertion("alice", "203.0.113.98"),
        Err(PasskeyError::RateLimited(_))
    ));
    let claims = sessions
        .authenticate(&sessions.issue("alice", &[]).unwrap().token)
        .unwrap();
    assert!(matches!(
        pw.rotate(
            &sessions,
            &claims,
            &alice_pw,
            &red(&generate(24)),
            "203.0.113.97",
            &[]
        ),
        Err(PasswordError::RateLimited(_))
    ));
    assert!(env
        .audit_actions()
        .iter()
        .any(|a| a == "password.sign_in:alice:denied"));
}

#[test]
fn the_pre_issue_hook_refuses_a_disabled_account_on_every_sign_in_path() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let open = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &open);
    let alice_pw = red(&generate(24));
    pw.create_user(&admin, "alice", &alice_pw).unwrap();
    // alice registers a passkey while she is enabled.
    let restricted = pw.sign_in(&open, "alice", &alice_pw, IP, &[]).unwrap();
    let claims = open
        .authenticate_for(&restricted.session.token, RestrictedAction::RegisterPasskey)
        .unwrap();
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let up = pw.step_up(&claims, &alice_pw, IP).unwrap();
    let options = pk
        .begin_own_registration(&claims, "alice", Some(&up))
        .unwrap();
    pk.finish_own_registration(&claims, "alice", a.register(&options).as_bytes())
        .unwrap();

    // Now the app disables alice.
    let disabled: Arc<HashSet<String>> = Arc::new(HashSet::from(["alice".to_string()]));
    let d = disabled.clone();
    let sessions = env.sessions().with_pre_issue(move |sub| {
        if d.contains(sub) {
            PreIssue::Refuse
        } else {
            PreIssue::Allow
        }
    });
    // Password sign-in, restricted: refused.
    let err = pw
        .sign_in(&sessions, "alice", &alice_pw, IP, &[])
        .unwrap_err();
    assert!(
        matches!(err, PasswordError::Session(SessionError::Refused)),
        "{err:?}"
    );
    assert_eq!(err.to_string(), "sign-in refused");
    // Passkey sign-in: the assertion passes, and the session it would get is refused.
    let options = pk.begin_assertion("alice", IP).unwrap();
    let sub = pk
        .finish_assertion("alice", IP, a.assert(&options).as_bytes())
        .unwrap();
    assert!(matches!(
        sessions.issue(&sub, &[]),
        Err(SessionError::Refused)
    ));
    // The passkey sign-in path runs the hook too, on the restricted session it would issue.
    let options = pk.begin_assertion("alice", IP).unwrap();
    assert!(matches!(
        pw.passkey_sign_in(
            &sessions,
            &pk,
            "alice",
            IP,
            a.assert(&options).as_bytes(),
            &[]
        ),
        Err(PasswordError::Session(SessionError::Refused))
    ));
    // Rotation: the password changes, and no session is issued.
    let claims = sessions
        .authenticate_for(&restricted.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    assert!(matches!(
        pw.rotate(&sessions, &claims, &alice_pw, &red(&generate(24)), IP, &[]),
        Err(PasswordError::Session(SessionError::Refused))
    ));
    // Others still sign in.
    assert!(sessions.issue(ADMIN, &[]).is_ok());
}

// ---- configuration ----

#[test]
fn password_rules_are_configuration() {
    let env = Env::new();
    let sessions = env.sessions();
    let pw = env.passwords();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let strict = env.passwords_with(
        Arc::new(LoginGuard::with_defaults()),
        PasswordPolicy {
            min_length: 20,
            max_length: 40,
            breached: Some(Arc::new(HashSet::from([
                "correct-horse-battery-staple".to_string()
            ]))),
            ..Env::policy()
        },
    );
    assert!(matches!(
        strict.create_user(&admin, "alice", &red(&generate(19))),
        Err(PasswordError::Weak(Weakness::TooShort { min: 20 }))
    ));
    assert!(matches!(
        strict.create_user(&admin, "alice", &red(&generate(41))),
        Err(PasswordError::Weak(Weakness::TooLong { max: 40 }))
    ));
    assert!(matches!(
        strict.create_user(&admin, "alice", &red("Correct-Horse-Battery-Staple")),
        Err(PasswordError::Weak(Weakness::Breached))
    ));
    strict
        .create_user(&admin, "alice", &red(&generate(20)))
        .unwrap();
    // The default policy is a different configuration: 15 characters pass there.
    pw.create_user(&admin, "bob", &red(&generate(15))).unwrap();
    // A policy below the floors is refused at construction.
    assert!(matches!(
        Passwords::new(
            env.pool(),
            env.audit(),
            LoginGuard::with_defaults(),
            PasswordPolicy {
                min_length: 4,
                ..Env::policy()
            }
        ),
        Err(PasswordError::Config(_))
    ));
}

// ---- no plaintext ----

#[test]
fn the_password_never_appears_in_the_store_the_audit_or_an_error() {
    let env = Env::new();
    let pw = env.passwords();
    let sessions = env.sessions();
    let ccsd = TestCcsd::start();
    let first = generate(24);
    ccsd.store_admin_password(&first);
    pw.bootstrap_admin(ADMIN, &mut ccsd.client(), ADMIN_PATH)
        .unwrap();
    let mut errors = String::new();
    let signed = pw.sign_in(&sessions, ADMIN, &red(&first), IP, &[]).unwrap();
    errors.push_str(&format!("{signed:?}"));
    let claims = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    let second = generate(24);
    // Every refusal on the way: a weak new password, the same password, a wrong current one.
    for (current, new) in [
        (first.as_str(), "short"),
        (first.as_str(), first.as_str()),
        (second.as_str(), second.as_str()),
    ] {
        let e = pw
            .rotate(&sessions, &claims, &red(current), &red(new), IP, &[])
            .unwrap_err();
        errors.push_str(&format!("{e} {e:?}\n"));
    }
    let full = pw
        .rotate(&sessions, &claims, &red(&first), &red(&second), IP, &[])
        .unwrap();
    let admin = sessions.authenticate(&full.token).unwrap();
    let one_time = password::generate_one_time().unwrap();
    errors.push_str(&format!("{one_time:?} {one_time}"));
    pw.create_user(&admin, "alice", &one_time).unwrap();
    let e = pw.create_user(&admin, "alice", &one_time).unwrap_err();
    errors.push_str(&format!("{e} {e:?}\n"));
    let e = pw
        .sign_in(
            &sessions,
            "alice",
            &red(&format!("{}x", one_time.expose())),
            IP,
            &[],
        )
        .unwrap_err();
    errors.push_str(&format!("{e} {e:?}\n"));

    let store = env.dump("superfield_app", "password_credentials");
    let audit = env.dump("superfield_audit", "audit_log");
    assert!(store.contains("$argon2id$"));
    assert!(audit.contains("password.sign_in"));
    for secret in [first.as_str(), second.as_str(), one_time.expose().as_str()] {
        assert_absent("password_credentials", &store, secret);
        assert_absent("the audit log", &audit, secret);
        assert_absent("the errors and debug output", &errors, secret);
    }
}

// ---- more administrators, and creating a subject in the app's transaction ----

/// Create `subject` with a one-time password, sign it in, rotate, and return its full-session claims.
fn created_and_rotated(
    pw: &Passwords,
    sessions: &Sessions,
    admin: &Claims,
    subject: &str,
) -> Claims {
    let one_time = password::generate_one_time().unwrap();
    pw.create_user(admin, subject, &one_time).unwrap();
    rotate_from(pw, sessions, subject, &one_time)
}

fn rotate_from(
    pw: &Passwords,
    sessions: &Sessions,
    subject: &str,
    current: &Redacted<String>,
) -> Claims {
    let signed = pw.sign_in(sessions, subject, current, IP, &[]).unwrap();
    assert!(signed.restricted);
    let restricted = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    let full = pw
        .rotate(sessions, &restricted, current, &red(&generate(24)), IP, &[])
        .unwrap();
    sessions.authenticate(&full.token).unwrap()
}

#[test]
fn an_admin_creates_a_second_admin_who_after_rotating_can_create_a_user() {
    let env = Env::new();
    let pw = env.passwords();
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);

    // The first administrator creates bob and makes him an administrator.
    let bob_first = password::generate_one_time().unwrap();
    pw.create_user(&admin, "bob", &bob_first).unwrap();
    pw.grant_admin(&admin, "bob").unwrap();

    // Until bob rotates, his restricted session cannot create anyone.
    let signed = pw.sign_in(&sessions, "bob", &bob_first, IP, &[]).unwrap();
    assert!(signed.restricted);
    let restricted_bob = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    assert_eq!(
        refusal(pw.create_user(&restricted_bob, "carol", &red(&generate(24)))),
        Refusal::NotAdmin
    );

    // After rotating, bob creates carol, and carol signs in with her one-time password.
    let bob = rotate_from(&pw, &sessions, "bob", &bob_first);
    let carol_first = password::generate_one_time().unwrap();
    pw.create_user(&bob, "carol", &carol_first).unwrap();
    assert!(
        pw.sign_in(&sessions, "carol", &carol_first, IP, &[])
            .unwrap()
            .restricted
    );

    // With bob able to act, the first administrator may be demoted, and then bob is the last one.
    pw.revoke_admin(&bob, ADMIN).unwrap();
    assert_eq!(
        refusal(pw.create_user(&admin, "dave", &red(&generate(24)))),
        Refusal::NotAdmin
    );
    assert_eq!(refusal(pw.refuse_if_last_admin("bob")), Refusal::LastAdmin);
    pw.refuse_if_last_admin(ADMIN).unwrap();
    pw.refuse_if_last_admin("carol").unwrap();
    // Granting a subject that has no credential is refused by name.
    assert_eq!(
        refusal(pw.grant_admin(&bob, "nobody")),
        Refusal::UnknownSubject
    );

    let audit = env.audit_actions();
    for row in [
        "password.grant_admin:bob:allowed",
        "password.create:carol:allowed",
        "password.revoke_admin:admin:allowed",
        "password.grant_admin:nobody:denied",
    ] {
        assert!(audit.iter().any(|a| a == row), "audit has {row}: {audit:?}");
    }
}

#[test]
fn defeat_run_a_non_admin_creating_an_admin_is_refused() {
    let env = Env::new();
    let pw = env.passwords();
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let alice = created_and_rotated(&pw, &sessions, &admin, "alice");
    let _ = created_and_rotated(&pw, &sessions, &admin, "mallory");

    // A full, rotated session that is not an administrator's may not grant, not even to itself.
    assert_eq!(
        refusal(pw.grant_admin(&alice, "mallory")),
        Refusal::NotAdmin
    );
    assert_eq!(refusal(pw.grant_admin(&alice, "alice")), Refusal::NotAdmin);
    assert_eq!(refusal(pw.revoke_admin(&alice, ADMIN)), Refusal::NotAdmin);
    assert_eq!(
        refusal(pw.create_user(&alice, "eve", &red(&generate(24)))),
        Refusal::NotAdmin
    );
    let audit = env.audit_actions();
    assert!(audit
        .iter()
        .any(|a| a == "password.grant_admin:mallory:denied"));
    assert!(audit
        .iter()
        .any(|a| a == "password.revoke_admin:admin:denied"));
}

#[test]
fn defeat_run_demoting_the_last_admin_is_refused() {
    let env = Env::new();
    let pw = env.passwords();
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);

    // Alone, the administrator cannot demote itself, nor may an app disable it.
    assert_eq!(refusal(pw.revoke_admin(&admin, ADMIN)), Refusal::LastAdmin);
    assert_eq!(refusal(pw.refuse_if_last_admin(ADMIN)), Refusal::LastAdmin);

    // A second administrator who has not rotated cannot act, so it does not count.
    let bob_first = password::generate_one_time().unwrap();
    pw.create_user(&admin, "bob", &bob_first).unwrap();
    pw.grant_admin(&admin, "bob").unwrap();
    assert_eq!(refusal(pw.revoke_admin(&admin, ADMIN)), Refusal::LastAdmin);

    // Once bob rotates, the first administrator may step down, and bob may not.
    let bob = rotate_from(&pw, &sessions, "bob", &bob_first);
    pw.revoke_admin(&admin, ADMIN).unwrap();
    assert_eq!(refusal(pw.revoke_admin(&bob, "bob")), Refusal::LastAdmin);
    pw.create_user(&bob, "carol", &red(&generate(24))).unwrap();
    assert!(env
        .audit_actions()
        .iter()
        .any(|a| a == "password.revoke_admin:bob:denied"));
}

// ---- the keyless last-administrator check (`password::refuse_if_last_admin_in`) ----

/// The app's own account table, as an operator command that disables accounts keeps one, granted to the app role.
fn app_accounts(env: &Env) {
    let app_role = melt_pg::escape::quote_ident(&env.pg.name("app_rw")).unwrap();
    env.admin_conn("superfield_app")
        .batch_execute(&format!(
            "create table app_accounts (subject text primary key, disabled boolean not null);
             grant select, insert, update, delete on app_accounts to {app_role}"
        ))
        .unwrap();
}

/// The subjects the app holds disabled, read on the caller's transaction.
fn disabled_in_app(tx: &mut Transaction<'_>) -> Result<Vec<String>, PasswordError> {
    Ok(tx
        .query("select subject from app_accounts where disabled", &[])?
        .rows
        .into_iter()
        .filter_map(|row| row.into_iter().next().flatten())
        .collect())
}

/// What an operator command does with only the app role's settings: check `subject` with the keyless check, then
/// disable it in the app's table, on one transaction. `checked` runs between the check and the disable.
fn keyless_disable(
    pool: &Pool,
    subject: &str,
    checked: impl FnOnce(),
) -> Result<(), PasswordError> {
    let mut db = pool.get(Duration::from_secs(30))?;
    db.transaction(|tx| {
        password::refuse_if_last_admin_in(tx, subject, disabled_in_app)?;
        checked();
        tx.query(
            "insert into app_accounts (subject, disabled) values ($1, true) \
             on conflict (subject) do update set disabled = true",
            &[Some(subject)],
        )?;
        Ok(())
    })
}

fn disabled_subjects(env: &Env) -> Vec<String> {
    env.admin_conn("superfield_app")
        .query(
            "select subject from app_accounts where disabled order by subject",
            &[],
        )
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|row| row.into_iter().next().flatten())
        .collect()
}

/// Wait until `n` sessions on the app database are waiting for a lock.
fn wait_for_lock_waiters(env: &Env, n: i64) {
    let db = env.pg.name("superfield_app");
    let mut conn = env.admin_conn("superfield_app");
    for _ in 0..1500 {
        let r = conn
            .query(
                "select count(*)::text from pg_stat_activity where datname = $1 and wait_event_type = 'Lock'",
                &[Some(&db)],
            )
            .unwrap();
        let waiting: i64 = r.rows[0][0].as_deref().unwrap().parse().unwrap();
        if waiting >= n {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{n} sessions never waited for the administrator rows");
}

#[test]
fn the_keyless_check_needs_no_audit_log_and_refuses_only_the_last_rotated_admin() {
    let env = Env::new();
    let pool = env.pool();
    // No AuditLog, no audit pool, no KMS: only the app role's pool.
    store_rotated_admin(&pool, "alice").unwrap();
    store_rotated_admin(&pool, "bob").unwrap();
    store_rotated_admin(&pool, "carol").unwrap();
    env.admin_conn("superfield_app")
        .batch_execute(
            "update password_credentials set must_rotate = true where subject = 'bob';
             update password_credentials set admin = false where subject = 'carol'",
        )
        .unwrap();
    let before = env.dump("superfield_app", "password_credentials");
    let check = |subject: &str| -> Result<(), PasswordError> {
        pool.get(Duration::from_secs(10))?
            .transaction(|tx| password::refuse_if_last_admin_in(tx, subject, |_| Ok(Vec::new())))
    };

    // A non-administrator, an unknown subject, and an administrator who has not rotated pass.
    check("carol").unwrap();
    check("nobody").unwrap();
    check("bob").unwrap();
    // The lone rotated administrator is refused.
    assert_eq!(refusal(check("alice")), Refusal::LastAdmin);
    // Naming every administrator disabled leaves no able one, so alice is no longer the last able one.
    pool.get(Duration::from_secs(10))
        .unwrap()
        .transaction(|tx| {
            password::refuse_if_last_admin_in(tx, "alice", |_| Ok(vec!["alice".into()]))
        })
        .unwrap();

    // It wrote nothing and audited nothing.
    assert_eq!(env.dump("superfield_app", "password_credentials"), before);
    assert!(env.audit_actions().is_empty());
}

#[test]
fn two_concurrent_keyless_disables_of_the_only_two_rotated_admins_cannot_both_pass() {
    let env = Env::new();
    let pool = env.pool();
    app_accounts(&env);
    store_rotated_admin(&pool, "alice").unwrap();
    store_rotated_admin(&pool, "bob").unwrap();

    for round in 0..3 {
        env.admin_conn("superfield_app")
            .batch_execute("delete from app_accounts")
            .unwrap();
        // Both start together. A check that passes waits, up to two seconds, for the other check to pass too before
        // it disables and commits. With the lock, the other check waits for this commit, so the wait runs out.
        // Without it, both checks pass before either commits.
        let start = Barrier::new(2);
        let passed = (Mutex::new(0u32), Condvar::new());
        let race = |subject: &'static str| {
            start.wait();
            keyless_disable(&pool, subject, || {
                let (count, cv) = &passed;
                let mut n = count.lock().unwrap();
                *n += 1;
                cv.notify_all();
                let _ = cv
                    .wait_timeout_while(n, Duration::from_secs(2), |n| *n < 2)
                    .unwrap();
            })
        };
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(|| race("alice"));
            let b = s.spawn(|| race("bob"));
            (a.join().unwrap(), b.join().unwrap())
        });
        let outcomes = [a, b];
        assert_eq!(
            outcomes.iter().filter(|o| o.is_ok()).count(),
            1,
            "round {round}: exactly one disable commits: {outcomes:?}"
        );
        for o in outcomes {
            if o.is_err() {
                assert_eq!(refusal(o), Refusal::LastAdmin);
            }
        }
        assert_eq!(disabled_subjects(&env).len(), 1, "round {round}");
    }
}

#[test]
fn a_revoke_admin_and_a_keyless_disable_at_once_cannot_both_pass() {
    let env = Env::new();
    let pool = env.pool();
    app_accounts(&env);
    let alice_pw = store_rotated_admin(&pool, "alice").unwrap();
    store_rotated_admin(&pool, "bob").unwrap();
    let pw = env.passwords();
    let sessions = env.sessions();
    let signed = pw
        .sign_in(&sessions, "alice", &red(&alice_pw), IP, &[])
        .unwrap();
    assert!(!signed.restricted);
    let alice = sessions.authenticate(&signed.session.token).unwrap();

    // The administrator rows are held, so both calls queue on them: alice's demotion of herself first, then the
    // operator command's disable of bob. Both are attempted before either commits.
    let (revoked, disabled) = std::thread::scope(|s| {
        let mut holder = env.admin_conn("superfield_app");
        holder
            .batch_execute("begin; select subject from password_credentials where admin for update")
            .unwrap();
        let revoke = s.spawn(|| pw.revoke_admin(&alice, "alice"));
        wait_for_lock_waiters(&env, 1);
        let disable = s.spawn(|| keyless_disable(&pool, "bob", || {}));
        wait_for_lock_waiters(&env, 2);
        holder.batch_execute("commit").unwrap();
        (revoke.join().unwrap(), disable.join().unwrap())
    });

    // The demotion commits first, so bob is then the last able administrator, and his disable is refused.
    revoked.unwrap();
    assert_eq!(refusal(disabled), Refusal::LastAdmin);
    assert!(disabled_subjects(&env).is_empty());
}

#[test]
fn disabling_the_second_of_two_rotated_admins_one_at_a_time_is_refused() {
    let env = Env::new();
    let pool = env.pool();
    app_accounts(&env);
    store_rotated_admin(&pool, "alice").unwrap();
    store_rotated_admin(&pool, "bob").unwrap();

    keyless_disable(&pool, "alice", || {}).unwrap();
    assert_eq!(disabled_subjects(&env), vec!["alice".to_string()]);
    // Bob's check reads alice disabled after the lock, so bob is the last able administrator.
    assert_eq!(
        refusal(keyless_disable(&pool, "bob", || {})),
        Refusal::LastAdmin
    );
    assert_eq!(disabled_subjects(&env), vec!["alice".to_string()]);

    // Passwords::refuse_if_last_admin is unchanged: it reads no app table, so it still counts alice as able.
    env.passwords().refuse_if_last_admin("bob").unwrap();
}

#[test]
fn create_user_in_commits_or_rolls_back_with_the_callers_transaction() {
    let env = Env::new();
    let mut admin_db = env.admin_conn("superfield_app");
    melt_data::schema::apply_app(&mut admin_db).unwrap();
    let app_role = melt_pg::escape::quote_ident(&env.pg.name("app_rw")).unwrap();
    admin_db
        .batch_execute(&format!(
            "create table app_users (subject text primary key);
             grant select, insert on app_users to {app_role};
             grant select, insert, delete on audit_outbox to {app_role};
             grant usage on all sequences in schema public to {app_role}"
        ))
        .unwrap();
    let pw = env.passwords();
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let mut app = Connection::connect(&opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    let count = |sql: &str| -> String {
        env.admin_conn("superfield_app")
            .query(sql, &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap_or_default()
    };
    let creds = "select count(*)::text from password_credentials where subject = 'carol'";
    let users = "select count(*)::text from app_users where subject = 'carol'";
    let staged = "select count(*)::text from audit_outbox where resource_id = 'carol'";

    // The app's transaction fails after the credential is written: nothing of carol is left.
    let one_time = password::generate_one_time().unwrap();
    let r: Result<(), PasswordError> = app.transaction(|tx| {
        pw.create_user_in(tx, &admin, "carol", &one_time)?;
        tx.query("insert into app_users (subject) values ('carol')", &[])?;
        Err(PasswordError::Internal("the app's own write failed"))
    });
    assert!(matches!(r, Err(PasswordError::Internal(_))));
    assert_eq!(count(creds), "0", "the credential rolled back");
    assert_eq!(count(users), "0", "the app row rolled back");
    assert_eq!(count(staged), "0", "the audit entry rolled back");
    assert_eq!(
        refusal(pw.sign_in(&sessions, "carol", &one_time, IP, &[])),
        Refusal::UnknownSubject
    );

    // The retry is not refused as SubjectExists, and it commits all three together.
    app.transaction(|tx| {
        pw.create_user_in(tx, &admin, "carol", &one_time)?;
        tx.query("insert into app_users (subject) values ('carol')", &[])?;
        Ok::<_, PasswordError>(())
    })
    .unwrap();
    assert_eq!(count(creds), "1");
    assert_eq!(count(users), "1");
    assert_eq!(count(staged), "1");
    assert!(
        pw.sign_in(&sessions, "carol", &one_time, IP, &[])
            .unwrap()
            .restricted
    );
    env.audit().drain_outbox(&mut app).unwrap();
    assert!(env
        .audit_actions()
        .iter()
        .any(|a| a == "password.create:carol:allowed"));

    // Every existing check holds in the transaction too: a second create is refused, and a non-admin is refused.
    let r: Result<(), PasswordError> =
        app.transaction(|tx| pw.create_user_in(tx, &admin, "carol", &one_time));
    assert_eq!(refusal(r), Refusal::SubjectExists);
    let carol = rotate_from(&pw, &sessions, "carol", &one_time);
    let r: Result<(), PasswordError> =
        app.transaction(|tx| pw.create_user_in(tx, &carol, "dave", &red(&generate(24))));
    assert_eq!(refusal(r), Refusal::NotAdmin);
    let r: Result<(), PasswordError> =
        app.transaction(|tx| pw.create_user_in(tx, &admin, "dave", &red("short")));
    assert!(matches!(r, Err(PasswordError::Weak(_))));
}

// ---- passkey step-up, list, and remove (docs/decisions.md, 2026-11-12) ----

/// Create `subject`, rotate its one-time password, and return its full-session claims and its rotated password.
fn full_user(
    pw: &Passwords,
    sessions: &Sessions,
    admin: &Claims,
    subject: &str,
) -> (Claims, Redacted<String>) {
    let one_time = password::generate_one_time().unwrap();
    pw.create_user(admin, subject, &one_time).unwrap();
    let signed = pw.sign_in(sessions, subject, &one_time, IP, &[]).unwrap();
    let restricted = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    let new = red(&generate(24));
    let full = pw
        .rotate(sessions, &restricted, &one_time, &new, IP, &[])
        .unwrap();
    (sessions.authenticate(&full.token).unwrap(), new)
}

fn passkey_refusal(r: Result<impl std::fmt::Debug, PasskeyError>) -> passkey::Refusal {
    match r {
        Err(PasskeyError::Refused(why)) => why,
        other => panic!("expected a passkey refusal, got {other:?}"),
    }
}

/// Register one passkey on `subject` from its full session, with a fresh step-up. Returns its credential id.
fn register_own(
    pw: &Passwords,
    pk: &Passkeys,
    claims: &Claims,
    password: &Redacted<String>,
    a: &mut SoftAuthenticator,
) -> String {
    let up = pw.step_up(claims, password, IP).unwrap();
    let options = pk
        .begin_own_registration(claims, &claims.sub, Some(&up))
        .unwrap();
    pk.finish_own_registration(claims, &claims.sub, a.register(&options).as_bytes())
        .unwrap()
}

fn credentials_of(env: &Env, subject: &str) -> i64 {
    env.admin_conn("superfield_app")
        .query(
            "select count(*)::text from passkey_credentials where subject = $1",
            &[Some(subject)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

/// A session alone cannot add a passkey to a subject that has a password: `begin_own_registration` without a step-up,
/// with a stale one, or with one from another session is refused and audited, and nothing is stored. The defeat run
/// for this test drops the step-up check from `Passkeys::begin_own_registration` and `register` in a scratch change.
#[test]
fn begin_own_registration_without_a_fresh_step_up_is_refused() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let (alice, alice_pw) = full_user(&pw, &sessions, &admin, "alice");
    assert_eq!(pk.step_up_secs(), passkey::STEP_UP_WINDOW_SECS);
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);

    // No step-up at all.
    assert_eq!(
        passkey_refusal(pk.begin_own_registration(&alice, "alice", None)),
        passkey::Refusal::StepUpRequired
    );

    // A step-up older than the window.
    let up = pw.step_up(&alice, &alice_pw, IP).unwrap();
    env.clock
        .fetch_add(passkey::STEP_UP_WINDOW_SECS + 1, Ordering::SeqCst);
    assert_eq!(
        passkey_refusal(pk.begin_own_registration(&alice, "alice", Some(&up))),
        passkey::Refusal::StepUpStale
    );

    // A step-up from another session of the same subject.
    let other = pw.sign_in(&sessions, "alice", &alice_pw, IP, &[]).unwrap();
    let other = sessions.authenticate(&other.session.token).unwrap();
    let up = pw.step_up(&other, &alice_pw, IP).unwrap();
    assert_eq!(
        passkey_refusal(pk.begin_own_registration(&alice, "alice", Some(&up))),
        passkey::Refusal::StepUpNotThisSession
    );

    // A wrong password gives no step-up.
    assert!(matches!(
        pw.step_up(&alice, &red(&generate(24)), IP),
        Err(PasswordError::Refused(Refusal::WrongPassword))
    ));

    // A ceremony started with no step-up recorded cannot finish as an own registration.
    let options = pk.begin_registration("alice").unwrap();
    assert_eq!(
        passkey_refusal(pk.finish_own_registration(
            &alice,
            "alice",
            a.register(&options).as_bytes()
        )),
        passkey::Refusal::StepUpRequired
    );

    // A step-up that ages past a shorter window between the start and the finish is refused at the finish.
    let short = env
        .passkeys_with(Arc::new(LoginGuard::with_defaults()))
        .with_step_up_secs(60)
        .unwrap();
    let up = pw.step_up(&alice, &alice_pw, IP).unwrap();
    let options = short
        .begin_own_registration(&alice, "alice", Some(&up))
        .unwrap();
    env.clock.fetch_add(61, Ordering::SeqCst);
    assert_eq!(
        passkey_refusal(short.finish_own_registration(
            &alice,
            "alice",
            a.register(&options).as_bytes()
        )),
        passkey::Refusal::StepUpStale
    );
    assert_eq!(credentials_of(&env, "alice"), 0);

    // A fresh step-up in this session registers.
    register_own(&pw, &pk, &alice, &alice_pw, &mut a);
    assert_eq!(credentials_of(&env, "alice"), 1);

    let audit = env.audit_actions();
    assert!(audit.iter().any(|a| a == "password.step_up:alice:allowed"));
    assert!(audit.iter().any(|a| a == "password.step_up:alice:denied"));
    assert!(
        audit
            .iter()
            .filter(|a| *a == "passkey.register:alice:denied")
            .count()
            >= 5,
        "{audit:?}"
    );
    assert!(audit.iter().any(|a| a == "passkey.register:alice:allowed"));
}

#[test]
fn the_step_up_window_is_policy_with_a_ceiling() {
    let env = Env::new();
    let pk = env.passkeys_with(Arc::new(LoginGuard::with_defaults()));
    assert_eq!(pk.step_up_secs(), 300);
    assert!(matches!(
        env.passkeys_with(Arc::new(LoginGuard::with_defaults()))
            .with_step_up_secs(0),
        Err(PasskeyError::Config(_))
    ));
    let long = pk.with_step_up_secs(10_000).unwrap();
    assert_eq!(long.step_up_secs(), passkey::MAX_STEP_UP_WINDOW_SECS);
}

/// list shows only the signed-in subject's passkeys. remove of another subject's passkey is refused, audited, and
/// leaves it in place. remove of one's own needs the step-up, is audited, and the passkey no longer signs in.
#[test]
fn list_shows_only_the_subjects_passkeys_and_remove_of_another_subjects_is_refused_and_audited() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let (alice, alice_pw) = full_user(&pw, &sessions, &admin, "alice");
    let (bob, bob_pw) = full_user(&pw, &sessions, &admin, "bob");
    let mut a1 = SoftAuthenticator::new(ORIGIN, RP_ID);
    let mut a2 = SoftAuthenticator::new(ORIGIN, RP_ID);
    let mut b = SoftAuthenticator::new(ORIGIN, RP_ID);
    let first = register_own(&pw, &pk, &alice, &alice_pw, &mut a1);
    env.clock.fetch_add(10, Ordering::SeqCst);
    let second = register_own(&pw, &pk, &alice, &alice_pw, &mut a2);
    let bobs = register_own(&pw, &pk, &bob, &bob_pw, &mut b);

    // alice uses her first passkey once.
    env.clock.fetch_add(10, Ordering::SeqCst);
    let options = pk.begin_assertion("alice", IP).unwrap();
    pk.finish_assertion("alice", IP, a1.assert(&options).as_bytes())
        .unwrap();

    let listed = pk.list(&alice).unwrap();
    assert_eq!(
        listed,
        vec![
            passkey::PasskeySummary {
                credential_id: first.clone(),
                created_at: NOW,
                last_used_at: Some(NOW + 20),
            },
            passkey::PasskeySummary {
                credential_id: second.clone(),
                created_at: NOW + 10,
                last_used_at: None,
            },
        ]
    );
    assert!(listed.iter().all(|p| p.credential_id != bobs));
    assert_eq!(
        pk.list(&bob)
            .unwrap()
            .into_iter()
            .map(|p| p.credential_id)
            .collect::<Vec<_>>(),
        vec![bobs.clone()]
    );

    // alice cannot remove bob's passkey, even with her own fresh step-up.
    let up = pw.step_up(&alice, &alice_pw, IP).unwrap();
    assert_eq!(
        passkey_refusal(pk.remove(&alice, &bobs, Some(&up))),
        passkey::Refusal::CredentialOfAnotherUser
    );
    assert_eq!(credentials_of(&env, "bob"), 1);
    // Nor with bob's step-up, made in bob's session.
    let bob_up = pw.step_up(&bob, &bob_pw, IP).unwrap();
    assert_eq!(
        passkey_refusal(pk.remove(&alice, &bobs, Some(&bob_up))),
        passkey::Refusal::StepUpNotThisSession
    );
    assert_eq!(credentials_of(&env, "bob"), 1);

    // Removing her own needs the step-up.
    assert_eq!(
        passkey_refusal(pk.remove(&alice, &first, None)),
        passkey::Refusal::StepUpRequired
    );
    assert_eq!(credentials_of(&env, "alice"), 2);
    pk.remove(&alice, &first, Some(&up)).unwrap();
    assert_eq!(
        pk.list(&alice)
            .unwrap()
            .into_iter()
            .map(|p| p.credential_id)
            .collect::<Vec<_>>(),
        vec![second.clone()]
    );
    // A second removal of the same passkey finds nothing.
    assert_eq!(
        passkey_refusal(pk.remove(&alice, &first, Some(&up))),
        passkey::Refusal::UnknownCredential
    );
    // The removed passkey no longer signs in.
    let options = pk.begin_assertion("alice", IP).unwrap();
    assert!(pk
        .finish_assertion("alice", IP, a1.assert(&options).as_bytes())
        .is_err());

    // A restricted session can neither list nor remove.
    let one_time = password::generate_one_time().unwrap();
    pw.create_user(&admin, "carol", &one_time).unwrap();
    let signed = pw.sign_in(&sessions, "carol", &one_time, IP, &[]).unwrap();
    let carol = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RegisterPasskey)
        .unwrap();
    assert_eq!(
        passkey_refusal(pk.list(&carol)),
        passkey::Refusal::RestrictedSession
    );
    let carol_up = pw.step_up(&carol, &one_time, IP).unwrap();
    assert_eq!(
        passkey_refusal(pk.remove(&carol, &second, Some(&carol_up))),
        passkey::Refusal::RestrictedSession
    );

    let audit = env.audit_actions();
    assert!(
        audit
            .iter()
            .filter(|a| **a == format!("passkey.remove:{bobs}:denied"))
            .count()
            == 2,
        "{audit:?}"
    );
    assert!(audit.contains(&format!("passkey.remove:{first}:allowed")));
    assert!(audit.contains(&format!("passkey.remove:{first}:denied")));
    assert!(audit.contains(&format!("passkey.remove:{second}:denied")));
}

// ---- an administrator removes a person's passkeys ----

fn admin_passkey_refusal(r: Result<impl std::fmt::Debug, PasswordError>) -> passkey::Refusal {
    match r {
        Err(PasswordError::Passkey(PasskeyError::Refused(why))) => why,
        other => panic!("expected a passkey refusal, got {other:?}"),
    }
}

/// Every `passkey.admin_remove` audit row, as `actor:resource:result`.
fn admin_removals(env: &Env) -> Vec<String> {
    env.admin_conn("superfield_audit")
        .query(
            "select actor_id || ':' || resource_id || ':' || result from audit_log \
             where action = 'passkey.admin_remove' order by id",
            &[],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r[0].clone().unwrap_or_default())
        .collect()
}

/// Whether `subject` signs in with the passkey `a` holds. Each check gets its own login guard, so the delay a refused
/// check earns does not refuse the next one.
fn signs_in(env: &Env, subject: &str, a: &mut SoftAuthenticator) -> bool {
    let pk = env.passkeys_with(Arc::new(LoginGuard::with_defaults()));
    let options = pk.begin_assertion(subject, IP).unwrap();
    pk.finish_assertion(subject, IP, a.assert(&options).as_bytes())
        .is_ok()
}

/// An administrator with a fresh step-up removes one of bob's passkeys, then the rest. bob's removed passkeys no
/// longer sign in, alice's stays, and each removal writes one audit row naming the administrator and bob.
#[test]
fn an_administrator_with_a_fresh_step_up_removes_a_persons_passkeys() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, admin_pw) = env.rotated_admin(&pw, &sessions);
    let (alice, alice_pw) = full_user(&pw, &sessions, &admin, "alice");
    let (bob, bob_pw) = full_user(&pw, &sessions, &admin, "bob");
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let mut b1 = SoftAuthenticator::new(ORIGIN, RP_ID);
    let mut b2 = SoftAuthenticator::new(ORIGIN, RP_ID);
    let alices = register_own(&pw, &pk, &alice, &alice_pw, &mut a);
    let first = register_own(&pw, &pk, &bob, &bob_pw, &mut b1);
    let second = register_own(&pw, &pk, &bob, &bob_pw, &mut b2);
    assert!(signs_in(&env, "bob", &mut b1));

    let up = pw.step_up(&admin, &red(&admin_pw), IP).unwrap();
    assert_eq!(
        pw.remove_passkeys_of(&pk, &admin, "bob", Some(&first), Some(&up))
            .unwrap(),
        vec![first.clone()]
    );
    assert_eq!(credentials_of(&env, "bob"), 1);
    assert!(!signs_in(&env, "bob", &mut b1));
    assert!(signs_in(&env, "bob", &mut b2));

    assert_eq!(
        pw.remove_passkeys_of(&pk, &admin, "bob", None, Some(&up))
            .unwrap(),
        vec![second.clone()]
    );
    assert_eq!(credentials_of(&env, "bob"), 0);
    assert!(!signs_in(&env, "bob", &mut b2));
    assert_eq!(credentials_of(&env, "alice"), 1);
    assert!(signs_in(&env, "alice", &mut a));
    assert_eq!(
        pk.list(&alice)
            .unwrap()
            .into_iter()
            .map(|p| p.credential_id)
            .collect::<Vec<_>>(),
        vec![alices]
    );

    assert_eq!(
        admin_removals(&env),
        vec![
            format!("{ADMIN}:bob/{first}:allowed"),
            format!("{ADMIN}:bob/{second}:allowed"),
        ]
    );
}

/// A non-administrator, a restricted administrator session, no step-up, a stale step-up, and a step-up of another
/// session are each refused by name, audited, and remove nothing. The defeat runs for this test drop the
/// administrator check, then the step-up check, from `Passwords::remove_passkeys_of` in a scratch change.
#[test]
fn defeat_run_an_administrator_removal_needs_a_rotated_admin_and_its_own_fresh_step_up() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, admin_pw) = env.rotated_admin(&pw, &sessions);
    let admin_pw = red(&admin_pw);
    let (alice, alice_pw) = full_user(&pw, &sessions, &admin, "alice");
    let (bob, bob_pw) = full_user(&pw, &sessions, &admin, "bob");
    let mut b = SoftAuthenticator::new(ORIGIN, RP_ID);
    let bobs = register_own(&pw, &pk, &bob, &bob_pw, &mut b);

    // alice is no administrator, even with her own fresh step-up.
    let alice_up = pw.step_up(&alice, &alice_pw, IP).unwrap();
    assert_eq!(
        refusal(pw.remove_passkeys_of(&pk, &alice, "bob", None, Some(&alice_up))),
        Refusal::NotAdmin
    );
    assert_eq!(credentials_of(&env, "bob"), 1);

    // dave is an administrator who has not rotated: his session is restricted.
    let dave_first = password::generate_one_time().unwrap();
    pw.create_user(&admin, "dave", &dave_first).unwrap();
    pw.grant_admin(&admin, "dave").unwrap();
    let signed = pw.sign_in(&sessions, "dave", &dave_first, IP, &[]).unwrap();
    let dave = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RegisterPasskey)
        .unwrap();
    let dave_up = pw.step_up(&dave, &dave_first, IP).unwrap();
    assert_eq!(
        refusal(pw.remove_passkeys_of(&pk, &dave, "bob", Some(&bobs), Some(&dave_up))),
        Refusal::NotAdmin
    );
    assert_eq!(credentials_of(&env, "bob"), 1);

    // The administrator with no step-up.
    assert_eq!(
        admin_passkey_refusal(pw.remove_passkeys_of(&pk, &admin, "bob", None, None)),
        passkey::Refusal::StepUpRequired
    );

    // A step-up older than the window.
    let up = pw.step_up(&admin, &admin_pw, IP).unwrap();
    env.clock
        .fetch_add(passkey::STEP_UP_WINDOW_SECS + 1, Ordering::SeqCst);
    assert_eq!(
        admin_passkey_refusal(pw.remove_passkeys_of(&pk, &admin, "bob", None, Some(&up))),
        passkey::Refusal::StepUpStale
    );
    assert_eq!(credentials_of(&env, "bob"), 1);

    // A step-up of another session of the same administrator.
    let other = pw.sign_in(&sessions, ADMIN, &admin_pw, IP, &[]).unwrap();
    let other = sessions.authenticate(&other.session.token).unwrap();
    let other_up = pw.step_up(&other, &admin_pw, IP).unwrap();
    assert_eq!(
        admin_passkey_refusal(pw.remove_passkeys_of(
            &pk,
            &admin,
            "bob",
            Some(&bobs),
            Some(&other_up)
        )),
        passkey::Refusal::StepUpNotThisSession
    );
    // bob's own step-up is not the administrator's either.
    let bob_up = pw.step_up(&bob, &bob_pw, IP).unwrap();
    assert_eq!(
        admin_passkey_refusal(pw.remove_passkeys_of(
            &pk,
            &admin,
            "bob",
            Some(&bobs),
            Some(&bob_up)
        )),
        passkey::Refusal::StepUpNotThisSession
    );
    assert_eq!(credentials_of(&env, "bob"), 1);
    assert!(signs_in(&env, "bob", &mut b));

    assert_eq!(
        admin_removals(&env),
        vec![
            "alice:bob/*:denied".to_string(),
            format!("dave:bob/{bobs}:denied"),
            format!("{ADMIN}:bob/*:denied"),
            format!("{ADMIN}:bob/*:denied"),
            format!("{ADMIN}:bob/{bobs}:denied"),
            format!("{ADMIN}:bob/{bobs}:denied"),
        ]
    );
}

/// A credential id of carol named under bob is refused, audited, and carol's passkey stays and signs in.
#[test]
fn a_credential_of_another_subject_named_under_the_subject_is_refused_and_stays() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, admin_pw) = env.rotated_admin(&pw, &sessions);
    let (bob, bob_pw) = full_user(&pw, &sessions, &admin, "bob");
    let (carol, carol_pw) = full_user(&pw, &sessions, &admin, "carol");
    let mut b = SoftAuthenticator::new(ORIGIN, RP_ID);
    let mut c = SoftAuthenticator::new(ORIGIN, RP_ID);
    register_own(&pw, &pk, &bob, &bob_pw, &mut b);
    let carols = register_own(&pw, &pk, &carol, &carol_pw, &mut c);

    let up = pw.step_up(&admin, &red(&admin_pw), IP).unwrap();
    assert_eq!(
        admin_passkey_refusal(pw.remove_passkeys_of(&pk, &admin, "bob", Some(&carols), Some(&up))),
        passkey::Refusal::CredentialOfAnotherUser
    );
    assert_eq!(
        admin_passkey_refusal(pw.remove_passkeys_of(&pk, &admin, "bob", Some("nope"), Some(&up))),
        passkey::Refusal::UnknownCredential
    );
    assert_eq!(credentials_of(&env, "carol"), 1);
    assert_eq!(credentials_of(&env, "bob"), 1);
    assert!(signs_in(&env, "carol", &mut c));
    assert_eq!(
        admin_removals(&env),
        vec![
            format!("{ADMIN}:bob/{carols}:denied"),
            format!("{ADMIN}:bob/nope:denied"),
        ]
    );
}

/// With the audit store down, an administrator's removal is refused and nothing is removed.
#[test]
fn if_the_audit_store_is_down_an_administrator_removes_no_passkey() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard.clone());
    let sessions = env.sessions();
    let (admin, admin_pw) = env.rotated_admin(&pw, &sessions);
    let (bob, bob_pw) = full_user(&pw, &sessions, &admin, "bob");
    let mut b = SoftAuthenticator::new(ORIGIN, RP_ID);
    let bobs = register_own(&pw, &pk, &bob, &bob_pw, &mut b);

    let mut dead = opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    );
    dead.port = 1;
    let clock = env.clock.clone();
    let blind = Passkeys::new(
        env.pool(),
        Arc::new(AuditLog::new(
            Pool::new(dead, 1),
            Arc::new(Kms::new(vec![(1, [2u8; 32])]).unwrap()),
        )),
        guard,
        &PasskeyConfig {
            rp_id: RP_ID.into(),
            origin: ORIGIN.into(),
        },
    )
    .unwrap()
    .with_clock(move || clock.load(Ordering::SeqCst));

    let up = pw.step_up(&admin, &red(&admin_pw), IP).unwrap();
    assert!(matches!(
        pw.remove_passkeys_of(&blind, &admin, "bob", Some(&bobs), Some(&up)),
        Err(PasswordError::Passkey(PasskeyError::AuditUnavailable(_)))
    ));
    assert!(matches!(
        pw.remove_passkeys_of(&blind, &admin, "bob", None, Some(&up)),
        Err(PasswordError::Passkey(PasskeyError::AuditUnavailable(_)))
    ));
    assert_eq!(credentials_of(&env, "bob"), 1);
    assert!(signs_in(&env, "bob", &mut b));
    assert!(admin_removals(&env).is_empty());
}

/// A full session for a subject with no password, as a grant-enrolled person has: `sessions.issue` directly.
fn passkey_only_session(sessions: &Sessions, subject: &str) -> Claims {
    let s = sessions.issue(subject, &[]).unwrap();
    sessions.authenticate(&s.token).unwrap()
}

/// A passkey step-up of `claims`' session with `a`.
fn passkey_step_up(
    pk: &Passkeys,
    claims: &Claims,
    a: &mut SoftAuthenticator,
) -> Result<password::StepUp, PasskeyError> {
    let options = pk.begin_step_up(claims, IP)?;
    pk.finish_step_up(claims, IP, a.assert(&options).as_bytes())
}

/// A passkey-only subject adds and removes a passkey only with a passkey step-up of this session within the window.
/// The first enrolment (no password, no passkey) needs none. The last passkey of a subject with no password cannot be
/// removed by the subject, and the administrator removal still works. The defeat run puts back the early `Ok(None)`
/// for "no password" in `Passkeys::check_step_up` and `register`, and the no-step-up removal then succeeds.
#[test]
fn a_passkey_only_subject_needs_a_passkey_step_up_to_add_or_remove_a_passkey() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, admin_pw) = env.rotated_admin(&pw, &sessions);
    let dave = passkey_only_session(&sessions, "dave");
    let mut a1 = SoftAuthenticator::new(ORIGIN, RP_ID);
    let mut a2 = SoftAuthenticator::new(ORIGIN, RP_ID);

    // Nothing to step up with: no password, no passkey. No step-up begins, and the first registration needs none.
    assert_eq!(
        passkey_refusal(pk.begin_step_up(&dave, IP)),
        passkey::Refusal::NoCredentials
    );
    let options = pk.begin_own_registration(&dave, "dave", None).unwrap();
    let first = pk
        .finish_own_registration(&dave, "dave", a1.register(&options).as_bytes())
        .unwrap();
    assert_eq!(credentials_of(&env, "dave"), 1);

    // It ends once dave holds a credential: no step-up, no second registration, no removal.
    assert_eq!(
        passkey_refusal(pk.begin_own_registration(&dave, "dave", None)),
        passkey::Refusal::StepUpRequired
    );
    assert_eq!(
        passkey_refusal(pk.remove(&dave, &first, None)),
        passkey::Refusal::StepUpRequired
    );
    assert_eq!(credentials_of(&env, "dave"), 1);

    // A ceremony begun while dave had no passkey cannot finish as an own registration once he holds one.
    let mut late = SoftAuthenticator::new(ORIGIN, RP_ID);
    let up = passkey_step_up(&pk, &dave, &mut a1).unwrap();
    assert_eq!(up.subject(), "dave");
    assert_eq!(up.verified_at(), NOW);

    // A stale step-up.
    env.clock
        .fetch_add(passkey::STEP_UP_WINDOW_SECS + 1, Ordering::SeqCst);
    assert_eq!(
        passkey_refusal(pk.begin_own_registration(&dave, "dave", Some(&up))),
        passkey::Refusal::StepUpStale
    );
    assert_eq!(
        passkey_refusal(pk.remove(&dave, &first, Some(&up))),
        passkey::Refusal::StepUpStale
    );

    // A step-up of another session of the same subject.
    let other = passkey_only_session(&sessions, "dave");
    let up_other = passkey_step_up(&pk, &other, &mut a1).unwrap();
    assert_eq!(
        passkey_refusal(pk.begin_own_registration(&dave, "dave", Some(&up_other))),
        passkey::Refusal::StepUpNotThisSession
    );
    assert_eq!(
        passkey_refusal(pk.remove(&dave, &first, Some(&up_other))),
        passkey::Refusal::StepUpNotThisSession
    );

    // A fresh passkey step-up of this session adds a second passkey.
    let up = passkey_step_up(&pk, &dave, &mut a1).unwrap();
    let options = pk.begin_own_registration(&dave, "dave", Some(&up)).unwrap();
    // The ceremony records the step-up time, so a finish after the window is refused.
    let second = pk
        .finish_own_registration(&dave, "dave", a2.register(&options).as_bytes())
        .unwrap();
    assert_eq!(credentials_of(&env, "dave"), 2);
    let _ = &mut late;

    // With two passkeys, one is removed with a fresh step-up. The last one is refused by name.
    let up = passkey_step_up(&pk, &dave, &mut a2).unwrap();
    pk.remove(&dave, &first, Some(&up)).unwrap();
    assert_eq!(credentials_of(&env, "dave"), 1);
    assert_eq!(
        passkey_refusal(pk.remove(&dave, &second, Some(&up))),
        passkey::Refusal::LastCredential
    );
    assert_eq!(credentials_of(&env, "dave"), 1);

    // The administrator removal is unchanged.
    let admin_up = pw.step_up(&admin, &red(&admin_pw), IP).unwrap();
    pw.remove_passkeys_of(&pk, &admin, "dave", None, Some(&admin_up))
        .unwrap();
    assert_eq!(credentials_of(&env, "dave"), 0);

    let audit = env.audit_actions();
    assert!(audit.iter().any(|a| a == "passkey.step_up:dave:allowed"));
    assert!(audit
        .iter()
        .any(|a| a.starts_with("passkey.remove:") && a.ends_with(":denied")));
}

/// A subject with a password and a passkey can use either kind of step-up. A subject with a password and no passkey
/// may remove nothing, and may remove its last passkey (it still signs in with the password).
#[test]
fn a_subject_with_a_password_accepts_a_password_or_a_passkey_step_up_and_may_remove_its_last_passkey(
) {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard);
    let sessions = env.sessions();
    let (admin, _) = env.rotated_admin(&pw, &sessions);
    let (alice, alice_pw) = full_user(&pw, &sessions, &admin, "alice");
    let mut a1 = SoftAuthenticator::new(ORIGIN, RP_ID);
    let mut a2 = SoftAuthenticator::new(ORIGIN, RP_ID);
    let first = register_own(&pw, &pk, &alice, &alice_pw, &mut a1);

    // A passkey step-up registers the second passkey.
    let up = passkey_step_up(&pk, &alice, &mut a1).unwrap();
    let options = pk
        .begin_own_registration(&alice, "alice", Some(&up))
        .unwrap();
    let second = pk
        .finish_own_registration(&alice, "alice", a2.register(&options).as_bytes())
        .unwrap();
    // A password step-up removes one, and the last may go because the password remains.
    let up = pw.step_up(&alice, &alice_pw, IP).unwrap();
    pk.remove(&alice, &first, Some(&up)).unwrap();
    pk.remove(&alice, &second, Some(&up)).unwrap();
    assert_eq!(credentials_of(&env, "alice"), 0);
}

/// An assertion begun for step-up in session A is refused in session B. A sign-in assertion is no step-up, and a
/// step-up assertion is no sign-in. A step-up whose audit row cannot be written is refused.
#[test]
fn a_passkey_step_up_is_tied_to_its_session_and_refused_when_it_cannot_be_audited() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pw = env.passwords_with(guard.clone(), Env::policy());
    let pk = env.passkeys_with(guard.clone());
    let sessions = env.sessions();
    let _ = env.rotated_admin(&pw, &sessions);
    let dave = passkey_only_session(&sessions, "dave");
    let dave_b = passkey_only_session(&sessions, "dave");
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let options = pk.begin_own_registration(&dave, "dave", None).unwrap();
    pk.finish_own_registration(&dave, "dave", a.register(&options).as_bytes())
        .unwrap();

    // Begun in session A, finished in session B.
    let options = pk.begin_step_up(&dave, IP).unwrap();
    let response = a.assert(&options);
    assert_eq!(
        passkey_refusal(pk.finish_step_up(&dave_b, IP, response.as_bytes())),
        passkey::Refusal::ChallengeForAnotherSession
    );
    // The challenge was single-use: session A cannot finish it now either.
    assert!(pk.finish_step_up(&dave, IP, response.as_bytes()).is_err());

    // The refusals above count against this address, so the rest come from others.
    // A sign-in assertion is no step-up, and a step-up assertion is no sign-in.
    let options = pk.begin_assertion("dave", "10.0.0.2").unwrap();
    assert_eq!(
        passkey_refusal(pk.finish_step_up(&dave, "10.0.0.2", a.assert(&options).as_bytes())),
        passkey::Refusal::ChallengeForAnotherSession
    );
    let options = pk.begin_step_up(&dave, "10.0.0.3").unwrap();
    assert_eq!(
        passkey_refusal(pk.finish_assertion("dave", "10.0.0.3", a.assert(&options).as_bytes())),
        passkey::Refusal::ChallengeForAnotherSession
    );

    let audit = env.audit_actions();
    assert!(audit.iter().any(|a| a == "passkey.step_up:dave:denied"));
}

/// A step-up whose audit row cannot be written is refused, though the assertion verified.
#[test]
fn a_passkey_step_up_that_cannot_be_audited_is_refused() {
    let env = Env::new();
    let guard = Arc::new(LoginGuard::with_defaults());
    let pk = env.passkeys_with(guard.clone());
    let sessions = env.sessions();
    let dave = passkey_only_session(&sessions, "dave");
    let mut a = SoftAuthenticator::new(ORIGIN, RP_ID);
    let options = pk.begin_own_registration(&dave, "dave", None).unwrap();
    pk.finish_own_registration(&dave, "dave", a.register(&options).as_bytes())
        .unwrap();

    // The audit store is down: the assertion verifies and the step-up is refused.
    let mut dead = opts(
        &env.pg,
        &env.pg.name("audit_w"),
        "pw",
        &env.pg.name("superfield_audit"),
    );
    dead.port = 1;
    let clock = env.clock.clone();
    let blind = Passkeys::new(
        env.pool(),
        Arc::new(AuditLog::new(
            Pool::new(dead, 1),
            Arc::new(Kms::new(vec![(1, [2u8; 32])]).unwrap()),
        )),
        guard,
        &PasskeyConfig {
            rp_id: RP_ID.into(),
            origin: ORIGIN.into(),
        },
    )
    .unwrap()
    .with_clock(move || clock.load(Ordering::SeqCst));
    let options = pk.begin_step_up(&dave, IP).unwrap();
    assert!(matches!(
        blind.finish_step_up(&dave, IP, a.assert(&options).as_bytes()),
        Err(PasskeyError::AuditUnavailable(_))
    ));
    assert_eq!(
        env.audit_actions()
            .iter()
            .filter(|a| *a == "passkey.step_up:dave:allowed")
            .count(),
        0
    );
}
