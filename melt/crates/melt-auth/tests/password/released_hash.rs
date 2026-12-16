//! Seeded people from a CCSD hash release (`docs/decisions.md`, 2026-12-15): a deploy seed job, with no session,
//! creates a non-administrator subject from the Argon2id PHC string CCSD releases for a Tier 1 `ccsd-password-hash`
//! entry, with `Passwords::create_user_from_released_hash_in`. Part of the `password` test target, beside the
//! `bootstrap_admin` tests, against the same real CCSD and real Postgres.

use super::*;

// This test uses Postgres through melt_runtime::testpg (Env::new() / shared()). Referenced so the
// containers_only guard sees the dependency in this file.
use melt_auth::password::Seeded;
use melt_runtime::testpg as _;

/// The seed file's entry for one person, as carbonext's release seed names it.
const SEED_PATH: &str = "/x/staging/people/engineer";
const ENGINEER: &str = "engineer";
/// The caller's named system actor.
const SEED_ACTOR: &str = "seed:release";

/// An env whose app database has melt-data's `audit_outbox`, writable by the app role, and an app-role connection
/// for the seed job's own transaction. No administrator exists: setup runs with no person.
fn seed_env() -> (Env, Connection) {
    let env = Env::new();
    let mut admin_db = env.admin_conn("superfield_app");
    melt_data::schema::apply_app(&mut admin_db).unwrap();
    let app_role = melt_pg::escape::quote_ident(&env.pg.name("app_rw")).unwrap();
    admin_db
        .batch_execute(&format!(
            "grant select, insert, delete on audit_outbox to {app_role};
             grant usage on all sequences in schema public to {app_role}"
        ))
        .unwrap();
    let app = Connection::connect(&opts(
        &env.pg,
        &env.pg.name("app_rw"),
        "pw",
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    (env, app)
}

/// A real CCSD holding `password` at `SEED_PATH` as a Tier 1 `ccsd-password-hash` entry, released to this UID only
/// as its Argon2id hash.
fn seed_ccsd(password: &str) -> TestCcsd {
    let ccsd = TestCcsd::start_for(SEED_PATH);
    ccsd.store_admin_password(password);
    ccsd
}

fn one(env: &Env, db: &str, sql: &str) -> String {
    env.admin_conn(db).query(sql, &[]).unwrap().rows[0][0]
        .clone()
        .unwrap_or_default()
}

fn seed(
    pw: &Passwords,
    app: &mut Connection,
    client: &mut CcsdClient,
    path: &str,
) -> Result<Seeded, PasswordError> {
    app.transaction(|tx| {
        pw.create_user_from_released_hash_in(tx, SEED_ACTOR, ENGINEER, client, path)
    })
}

#[test]
fn a_seeded_person_from_a_real_ccsd_hash_release_is_stored_must_rotate_and_not_an_administrator() {
    let (env, mut app) = seed_env();
    let pw = env.passwords();
    let first = generate(24);
    let ccsd = seed_ccsd(&first);
    // No session and no administrator: the call takes only a system actor, a subject, CCSD and the entry path.
    assert_eq!(env.dump("superfield_app", "password_credentials"), "");
    assert_eq!(
        seed(&pw, &mut app, &mut ccsd.client(), SEED_PATH).unwrap(),
        Seeded::Created
    );
    let row = env
        .admin_conn("superfield_app")
        .query(
            "select phc, must_rotate::text, admin::text, bootstrap::text, created_by from password_credentials \
             where subject = 'engineer'",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(row.len(), 1);
    let phc = row[0][0].as_deref().unwrap();
    // CCSD's string, as it came, at CCSD's cost.
    assert!(phc.starts_with("$argon2id$v=19$m=65536,t=3,p=1$"), "{phc}");
    assert_eq!(row[0][1].as_deref(), Some("true"), "must rotate");
    assert_eq!(row[0][2].as_deref(), Some("false"), "not an administrator");
    assert_eq!(row[0][3].as_deref(), Some("false"), "not the bootstrap row");
    assert_eq!(row[0][4].as_deref(), Some(SEED_ACTOR));
    assert_absent("the stored row", phc, &first);
    // The plaintext never left CCSD: the socket release of the entry gets nothing.
    let err = ccsd.client().secret_release(SEED_PATH).unwrap_err();
    assert_absent("the refusal", &format!("{err} {err:?}"), &first);
    // The person cannot create anyone: it is no administrator, and has not rotated.
    let sessions = env.sessions();
    let signed = pw
        .sign_in(&sessions, ENGINEER, &red(&first), IP, &[])
        .unwrap();
    let claims = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    assert_eq!(
        refusal(pw.create_user(&claims, "alice", &red(&generate(24)))),
        Refusal::NotAdmin
    );
}

#[test]
fn a_seeded_person_must_rotate_at_first_sign_in_and_the_policy_checks_the_new_password() {
    let (env, mut app) = seed_env();
    let pw = env.passwords();
    let sessions = env.sessions();
    let first = generate(24);
    let ccsd = seed_ccsd(&first);
    seed(&pw, &mut app, &mut ccsd.client(), SEED_PATH).unwrap();
    assert!(pw.must_rotate(ENGINEER).unwrap());

    // The released hash verifies the operator's password, and only it.
    assert_eq!(
        refusal(pw.sign_in(&sessions, ENGINEER, &red(&generate(24)), IP, &[])),
        Refusal::WrongPassword
    );
    // The first sign-in is restricted: no ordinary route takes it.
    let signed = pw
        .sign_in(&sessions, ENGINEER, &red(&first), IP, &["orders:read"])
        .unwrap();
    assert!(signed.restricted, "the first sign-in must be restricted");
    assert!(matches!(
        sessions.authenticate(&signed.session.token),
        Err(AuthError::Unauthenticated)
    ));
    let claims = sessions
        .authenticate_for(&signed.session.token, RestrictedAction::RotatePassword)
        .unwrap();
    // The policy checks the new password, as for the bootstrap administrator.
    assert!(matches!(
        pw.rotate(&sessions, &claims, &red(&first), &red("short"), IP, &[]),
        Err(PasswordError::Weak(Weakness::TooShort { .. }))
    ));
    assert!(matches!(
        pw.rotate(&sessions, &claims, &red(&first), &red(ENGINEER), IP, &[]),
        Err(PasswordError::Weak(_))
    ));
    let next = generate(24);
    let full = pw
        .rotate(
            &sessions,
            &claims,
            &red(&first),
            &red(&next),
            IP,
            &["orders:read"],
        )
        .unwrap();
    let full = sessions.authenticate(&full.token).unwrap();
    assert_eq!(full.sub, ENGINEER);
    assert!(!pw.must_rotate(ENGINEER).unwrap());
    // The released password stops working, and the next sign-in is full.
    assert_eq!(
        refusal(pw.sign_in(&sessions, ENGINEER, &red(&first), "203.0.113.1", &[])),
        Refusal::WrongPassword
    );
    assert!(
        !pw.sign_in(&sessions, ENGINEER, &red(&next), IP, &[])
            .unwrap()
            .restricted
    );
}

#[test]
fn an_inadmissible_released_hash_is_refused_by_name_and_seeds_nothing() {
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::{Algorithm, Argon2, Params, Version};
    let (env, mut app) = seed_env();
    let pw = env.passwords();
    let first = generate(24);
    let at = |m: u32, t: u32| {
        Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            Params::new(m, t, 1, None).unwrap(),
        )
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
            at(floor.memory_kib - 1, floor.passes),
        ),
        (
            "passes below the floor",
            at(floor.memory_kib, floor.passes - 1),
        ),
    ] {
        assert!(!password::released_hash_admissible(&phc), "{what}");
        let (_dir, socket, served) = fake_ccsd_releasing(phc.clone());
        let mut client = CcsdClient::connect(&socket, Duration::from_secs(10)).unwrap();
        // The refusal leaves the caller's transaction usable: its own later write commits.
        let mut refused_with = None;
        app.transaction(|tx| {
            refused_with = Some(pw.create_user_from_released_hash_in(
                tx,
                SEED_ACTOR,
                ENGINEER,
                &mut client,
                SEED_PATH,
            ));
            tx.query("select 1", &[])?;
            Ok::<_, PasswordError>(())
        })
        .unwrap();
        served.join().unwrap();
        let err = refused_with.unwrap().unwrap_err();
        match &err {
            PasswordError::Config(m) => {
                assert_eq!(*m, password::RELEASED_SEED_HASH_REFUSED, "{what}")
            }
            other => panic!("{what}: expected the refusal by name, got {other:?}"),
        }
        assert!(!format!("{err} {err:?}").contains(&phc), "{what}");
        assert_absent("the error", &format!("{err} {err:?}"), &first);
        assert_eq!(
            env.dump("superfield_app", "password_credentials"),
            "",
            "{what}: nothing stored"
        );
        assert_eq!(
            env.dump("superfield_app", "audit_outbox"),
            "",
            "{what}: nothing staged"
        );
    }
    // Each refusal is audited directly as denied, by the system actor, and never holds the string.
    let denied = one(
        &env,
        "superfield_audit",
        "select count(*)::text from audit_log where action = 'password.seed' and actor_id = 'seed:release' \
         and actor_kind = 'system' and resource_id = 'engineer' and result = 'denied'",
    );
    assert_eq!(denied, "2");
}

#[test]
fn a_second_seed_of_a_subject_with_a_credential_changes_nothing_and_writes_no_audit_entry() {
    let (env, mut app) = seed_env();
    let pw = env.passwords();
    let first = generate(24);
    let ccsd = seed_ccsd(&first);
    assert_eq!(
        seed(&pw, &mut app, &mut ccsd.client(), SEED_PATH).unwrap(),
        Seeded::Created
    );
    let before = env.dump("superfield_app", "password_credentials");
    let staged = "select count(*)::text from audit_outbox where resource_id = 'engineer'";
    assert_eq!(one(&env, "superfield_app", staged), "1");

    // The second call does not ask CCSD: its socket is bound and never answered, so a request would hang and fail.
    let dir = Dir::new("mute");
    let socket = dir.0.join("core.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut mute = CcsdClient::connect(&socket, Duration::from_secs(2)).unwrap();
    assert_eq!(
        seed(&pw, &mut app, &mut mute, SEED_PATH).unwrap(),
        Seeded::AlreadyExists
    );
    // A real CCSD that would release a fresh hash changes nothing either, even after the person rotated.
    let sessions = env.sessions();
    rotate_from(&pw, &sessions, ENGINEER, &red(&first));
    let rotated = env.dump("superfield_app", "password_credentials");
    assert_ne!(rotated, before);
    assert_eq!(
        seed(&pw, &mut app, &mut ccsd.client(), SEED_PATH).unwrap(),
        Seeded::AlreadyExists
    );
    assert_eq!(env.dump("superfield_app", "password_credentials"), rotated);
    assert!(!pw.must_rotate(ENGINEER).unwrap());
    // No audit entry for either call: one staged, none written directly.
    assert_eq!(one(&env, "superfield_app", staged), "1");
    assert_eq!(
        one(
            &env,
            "superfield_audit",
            "select count(*)::text from audit_log where action = 'password.seed'"
        ),
        "0"
    );
}

#[test]
fn the_seed_audit_entry_is_staged_on_the_callers_transaction_names_the_system_actor_and_holds_no_hash(
) {
    let (env, mut app) = seed_env();
    let pw = env.passwords();
    let first = generate(24);
    let ccsd = seed_ccsd(&first);
    let creds = "select count(*)::text from password_credentials where subject = 'engineer'";
    let staged = "select count(*)::text from audit_outbox where resource_id = 'engineer'";

    // The caller's transaction fails after the call: neither the credential nor its audit entry is left.
    let r: Result<(), PasswordError> = app.transaction(|tx| {
        pw.create_user_from_released_hash_in(
            tx,
            SEED_ACTOR,
            ENGINEER,
            &mut ccsd.client(),
            SEED_PATH,
        )?;
        Err(PasswordError::Internal("the seed job's own write failed"))
    });
    assert!(matches!(r, Err(PasswordError::Internal(_))));
    assert_eq!(
        one(&env, "superfield_app", creds),
        "0",
        "the credential rolled back"
    );
    assert_eq!(
        one(&env, "superfield_app", staged),
        "0",
        "the audit entry rolled back"
    );

    // The retry commits both together.
    assert_eq!(
        seed(&pw, &mut app, &mut ccsd.client(), SEED_PATH).unwrap(),
        Seeded::Created
    );
    assert_eq!(one(&env, "superfield_app", creds), "1");
    assert_eq!(one(&env, "superfield_app", staged), "1");
    let phc = one(
        &env,
        "superfield_app",
        "select phc from password_credentials where subject = 'engineer'",
    );
    let digest = phc.rsplit('$').next().unwrap().to_string();
    assert!(digest.len() >= 22, "{phc}");
    for (what, text) in [
        (
            "the staged entry",
            env.dump("superfield_app", "audit_outbox"),
        ),
        ("the audit log", env.dump("superfield_audit", "audit_log")),
    ] {
        assert!(
            !text.contains(&phc) && !text.contains(&digest),
            "{what} holds the hash"
        );
        assert_absent(what, &text, &first);
    }
    let audit = env.audit();
    audit.drain_outbox(&mut app).unwrap();
    let rows = env
        .admin_conn("superfield_audit")
        .query(
            "select action, actor_id, actor_kind, resource_type, resource_id, result, justification, \
             coalesce(detail::text, '') from audit_log where action = 'password.seed'",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1);
    let f = |i: usize| rows[0][i].clone().unwrap_or_default();
    assert_eq!(f(0), "password.seed");
    assert_eq!(f(1), SEED_ACTOR, "the caller's system actor");
    assert_eq!(f(2), "system");
    assert_eq!(f(3), "password");
    assert_eq!(f(4), ENGINEER);
    assert_eq!(f(5), "allowed");
    assert_eq!(f(7), "", "no detail");
    let note = audit
        .open_justification(&f(6), &f(0), &f(1), &f(3), &f(4))
        .unwrap();
    assert!(note.contains(SEED_PATH), "{note}");
    assert!(
        !note.contains(&phc) && !note.contains(&digest),
        "the note holds the hash: {note}"
    );
    assert!(!note.contains("$argon2"), "{note}");
    assert_absent("the note", &note, &first);
    let log = env.dump("superfield_audit", "audit_log");
    assert!(
        !log.contains(&phc) && !log.contains(&digest),
        "the audit log holds the hash"
    );
}

#[test]
fn a_malformed_actor_or_subject_is_refused_before_ccsd_is_asked() {
    let (env, mut app) = seed_env();
    let pw = env.passwords();
    let dir = Dir::new("mute");
    let socket = dir.0.join("core.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut mute = CcsdClient::connect(&socket, Duration::from_secs(2)).unwrap();
    let r: Result<Seeded, PasswordError> = app.transaction(|tx| {
        pw.create_user_from_released_hash_in(tx, "", ENGINEER, &mut mute, SEED_PATH)
    });
    assert!(matches!(
        r,
        Err(PasswordError::Config(m)) if m == password::SEED_ACTOR_REFUSED
    ));
    let r: Result<Seeded, PasswordError> = app.transaction(|tx| {
        pw.create_user_from_released_hash_in(tx, SEED_ACTOR, " engineer", &mut mute, SEED_PATH)
    });
    assert_eq!(refusal(r), Refusal::BadSubject);
    assert_eq!(env.dump("superfield_app", "password_credentials"), "");
}
