//! The typed Postgres issuance adapter against a real Postgres (ADR 0015,
//! feature `ccsd-m6-db-adapters`).
//!
//! HONEST SCOPE. Postgres is real: a `postgres:16` from melt testpg with
//! `scram-sha-256`. The adapter runs in this test process with a fixture
//! `AdminSource` (the admin password is a test value, not core's vault; the
//! core path is `rotation_pg_process.rs`). NOT proven:
//!
//! - Any engine but Postgres 16. No second engine fixture was added.
//! - One host UID, loopback plaintext upstream, no real application, no
//!   connection pool.
//! - Delivery of the issued secret through core's socket to a workload.
//! - "No password in logs" covers what the adapter returns, formats and
//!   stores (grant, handle, role comment, `pg_authid`), not Postgres's own
//!   statement log.
//!
//! What the revoke tests prove. An open session survives `deny_new_auth`.
//! Only `terminate_sessions` ends it, and it answers `Terminated` only when
//! the server's own recount is zero. Each claim is checked against a probe
//! on the open connection itself, which the adapter never sees.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::BytesMut;
use ccsd_core::audit::{OUTCOME_ALLOWED, OUTCOME_ALLOWED_WEAK_PATH};
use ccsd_core::pg_issue::{
    AdminLease, AdminSource, Defeat, IssueConfig, PgIssueAdapter, TerminateOutcome, ISSUED_PREFIX,
};
use ccsd_core::provider::{
    InspectOutcome, MintIntent, ProviderAdapter, ProviderError, RevokeOutcome,
};
use fallible_iterator::FallibleIterator;
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256, SCRAM_SHA_256};
use postgres_protocol::message::backend::Message as PgMessage;
use postgres_protocol::message::frontend;
use zeroize::Zeroizing;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn pg() -> &'static melt_runtime::testpg::TestPg {
    static PG: OnceLock<melt_runtime::testpg::TestPg> = OnceLock::new();
    PG.get_or_init(melt_runtime::testpg::start)
}

fn addr() -> SocketAddr {
    format!("{}:{}", pg().host, pg().port).parse().unwrap()
}

fn su(sql: &str) -> String {
    pg().psql(sql).expect("superuser sql")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

// ---- a client that keeps its session open ------------------------------------

struct Conn {
    s: TcpStream,
    buf: BytesMut,
}

fn fields(b: &postgres_protocol::message::backend::ErrorResponseBody) -> String {
    let (mut code, mut msg) = (String::new(), String::new());
    let mut f = b.fields();
    while let Ok(Some(x)) = f.next() {
        let v = String::from_utf8_lossy(x.value_bytes()).into_owned();
        match x.type_() {
            b'C' => code = v,
            b'M' => msg = v,
            _ => {}
        }
    }
    format!("{code} {msg}")
}

impl Conn {
    fn next(&mut self) -> Result<PgMessage, String> {
        loop {
            if let Some(m) = PgMessage::parse(&mut self.buf).map_err(|e| e.to_string())? {
                return Ok(m);
            }
            let mut chunk = [0u8; 4096];
            let n = self.s.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("closed".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// A direct login to the real server. `Err` is the SQLSTATE and message.
    fn login(db: &str, user: &str, password: &[u8]) -> Result<Conn, String> {
        let s = TcpStream::connect(addr()).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut c = Conn {
            s,
            buf: BytesMut::new(),
        };
        let mut out = BytesMut::new();
        frontend::startup_message([("user", user), ("database", db)], &mut out).unwrap();
        c.s.write_all(&out).unwrap();
        let mut scram = None;
        loop {
            match c.next()? {
                PgMessage::AuthenticationSasl(_) => {
                    let x = ScramSha256::new(password, ChannelBinding::unsupported());
                    out.clear();
                    frontend::sasl_initial_response(SCRAM_SHA_256, x.message(), &mut out).unwrap();
                    c.s.write_all(&out).unwrap();
                    scram = Some(x);
                }
                PgMessage::AuthenticationSaslContinue(b) => {
                    let x = scram.as_mut().unwrap();
                    x.update(b.data()).map_err(|e| e.to_string())?;
                    out.clear();
                    frontend::sasl_response(x.message(), &mut out).unwrap();
                    c.s.write_all(&out).unwrap();
                }
                PgMessage::AuthenticationSaslFinal(b) => {
                    scram
                        .take()
                        .unwrap()
                        .finish(b.data())
                        .map_err(|e| e.to_string())?;
                }
                PgMessage::ErrorResponse(b) => return Err(fields(&b)),
                PgMessage::ReadyForQuery(_) => return Ok(c),
                _ => {}
            }
        }
    }

    /// One simple query: the first column of each row, or the error.
    fn query(&mut self, sql: &str) -> Result<Vec<String>, String> {
        let mut out = BytesMut::new();
        frontend::query(sql, &mut out).unwrap();
        self.s.write_all(&out).map_err(|e| e.to_string())?;
        let (mut rows, mut err) = (Vec::new(), None);
        loop {
            match self.next()? {
                PgMessage::DataRow(b) => {
                    let buf = b.buffer();
                    let mut r = b.ranges();
                    if let Some(Some(x)) = r.next().map_err(|e| e.to_string())? {
                        rows.push(String::from_utf8_lossy(&buf[x]).into_owned());
                    }
                }
                PgMessage::ErrorResponse(b) => err = Some(fields(&b)),
                PgMessage::ReadyForQuery(_) => return err.map_or(Ok(rows), Err),
                _ => {}
            }
        }
    }

    /// Whether the open session still answers.
    fn alive(&mut self) -> bool {
        self.query("select 1").is_ok_and(|r| r == ["1"])
    }
}

// ---- the world ---------------------------------------------------------------

struct TestAdmin {
    role: String,
    password: String,
    acquired: Arc<AtomicUsize>,
    released: Arc<AtomicUsize>,
}

impl AdminSource for TestAdmin {
    fn acquire(&self) -> Option<AdminLease> {
        self.acquired.fetch_add(1, Ordering::SeqCst);
        Some(AdminLease {
            role: self.role.clone(),
            password: Zeroizing::new(self.password.clone().into_bytes()),
            token: [7; 32],
        })
    }

    fn release(&self, _t: [u8; 32]) {
        self.released.fetch_add(1, Ordering::SeqCst);
    }
}

struct World {
    password: String,
    db: String,
    tag: String,
    t_read: String,
    t_other: String,
    adapter: PgIssueAdapter<TestAdmin>,
    acquired: Arc<AtomicUsize>,
    released: Arc<AtomicUsize>,
}

fn world_with(signal: bool, defeat: Defeat, min: u64) -> World {
    world_in(false, signal, defeat, min)
}

/// `own_database` gives the world a database nothing else uses, for a test that
/// changes its settings or plants objects in it.
fn world_in(own_database: bool, signal: bool, defeat: Defeat, min: u64) -> World {
    let tag = format!(
        "{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let adm = format!("iadm_{tag}");
    let (g_read, g_write) = (format!("igr_{tag}"), format!("igw_{tag}"));
    let (t_read, t_other) = (format!("t_read_{tag}"), format!("t_other_{tag}"));
    let password = format!("adm-{}", hex(&now().to_le_bytes()));
    su(&format!(
        "set password_encryption = 'scram-sha-256'; \
         create role {adm} login createrole password '{password}'; \
         create role {g_read} nologin; create role {g_write} nologin; \
         grant {g_read}, {g_write} to {adm} with admin option; \
         create table {t_read}(x int); create table {t_other}(x int); \
         grant select on {t_read} to {g_read}; \
         grant select, insert on {t_read} to {g_write};"
    ));
    if signal {
        su(&format!("grant pg_signal_backend to {adm}"));
    }
    let db = if own_database {
        let db = format!("idb_{tag}");
        su(&format!("create database {db}"));
        Conn::login(&db, melt_runtime::testpg::USER, pg().password.as_bytes())
            .unwrap()
            .query(&format!("grant create on schema public to {g_read}"))
            .unwrap();
        db
    } else {
        su("select current_database()").trim().to_string()
    };
    let acquired = Arc::new(AtomicUsize::new(0));
    let released = Arc::new(AtomicUsize::new(0));
    let cfg = IssueConfig {
        upstream: addr(),
        upstream_tls: None,
        database: db.clone(),
        scope_groups: BTreeMap::from([
            ("read".to_string(), g_read),
            ("write".to_string(), g_write),
        ]),
        min_lifetime_secs: min,
        max_lifetime_secs: 600,
        connection_limit: 4,
        timeout: Duration::from_secs(20),
        terminate_wait: Duration::from_secs(5),
        defeat,
    };
    cfg.validate().unwrap();
    let adapter = PgIssueAdapter::new(
        cfg,
        TestAdmin {
            role: adm,
            password: password.clone(),
            acquired: acquired.clone(),
            released: released.clone(),
        },
    )
    .unwrap();
    World {
        password,
        db,
        tag,
        t_read,
        t_other,
        adapter,
        acquired,
        released,
    }
}

fn world() -> World {
    world_with(true, Defeat::None, 1)
}

fn intent(w: &World, scopes: &[&str], secs: u64) -> MintIntent {
    let mut op = [0u8; 16];
    getrandom::fill(&mut op).unwrap();
    let _ = &w.tag;
    MintIntent {
        operation_id: op,
        session_id: [9; 16],
        identity: "pg-issue".into(),
        path: "/app/db".into(),
        scopes: scopes
            .iter()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>(),
        requested_upstream_secs: secs,
        issued_at: now(),
        deadline: now() + 30,
    }
}

struct Issued {
    role: String,
    password: String,
    handle: Vec<u8>,
}

fn issue(w: &World, scopes: &[&str], secs: u64) -> Issued {
    let i = intent(w, scopes, secs);
    let d = w.adapter.issue(&i).expect("issued");
    assert!(d.weak_path, "a delivery to the process is the weak path");
    assert_eq!(d.audit_outcome(), OUTCOME_ALLOWED_WEAK_PATH);
    let secret = String::from_utf8(d.grant.secret.to_vec()).unwrap();
    let (role, password) = secret.split_once(':').unwrap();
    Issued {
        role: role.into(),
        password: password.into(),
        handle: d.grant.handle.to_vec(),
    }
}

// ---- scope, expiry, tag ------------------------------------------------------

#[test]
fn issuance_is_scoped_tagged_weak_path_and_leaves_no_password() {
    let w = world();
    let i = issue(&w, &["read"], 120);
    assert!(i.role.starts_with(ISSUED_PREFIX));
    let mut c = Conn::login(&w.db, &i.role, i.password.as_bytes()).expect("the issued login");
    // The allowed table reads. Another table, another scope's write, role
    // creation and a superuser statement are refused by the database itself.
    assert!(c.query(&format!("select x from {}", w.t_read)).is_ok());
    for sql in [
        format!("select x from {}", w.t_other),
        format!("insert into {} values (1)", w.t_read),
        "create role evil login".to_string(),
        "alter system set work_mem = '1MB'".to_string(),
    ] {
        let e = c.query(&sql).unwrap_err();
        assert!(e.starts_with("42501"), "{sql}: {e}");
    }
    // Short-lived and limited by the server.
    assert_eq!(
        su(&format!(
            "select rolconnlimit from pg_roles where rolname = '{}'",
            i.role
        ))
        .trim(),
        "4"
    );
    // A write scope adds only its group.
    let j = issue(&w, &["read", "write"], 120);
    let mut c2 = Conn::login(&w.db, &j.role, j.password.as_bytes()).unwrap();
    assert!(c2
        .query(&format!("insert into {} values (1)", w.t_read))
        .is_ok());
    // No password anywhere the adapter writes: the verifier, never the
    // plaintext, is at the server, and the role comment and handle are public.
    let stored = su(&format!(
        "select rolpassword from pg_authid where rolname = '{}'",
        i.role
    ));
    assert!(stored.starts_with("SCRAM-SHA-256$"), "{stored}");
    let comment = su(&format!(
        "select shobj_description(oid, 'pg_authid') from pg_roles where rolname = '{}'",
        i.role
    ));
    let d = w.adapter.issue(&intent(&w, &["read"], 60)).unwrap();
    let shown = format!("{:?}", d.grant);
    let report = format!("{:?}", d.grant.report());
    let pw = String::from_utf8(d.grant.secret.to_vec())
        .unwrap()
        .split_once(':')
        .unwrap()
        .1
        .to_string();
    for hay in [&stored, &comment, &shown, &report] {
        assert!(!hay.contains(&i.password) && !hay.contains(&pw), "{hay}");
    }
    assert!(!String::from_utf8_lossy(&d.grant.handle).contains(&pw));
    // The adapter released every admin lease it took.
    assert_eq!(
        w.acquired.load(Ordering::SeqCst),
        w.released.load(Ordering::SeqCst)
    );
    assert_ne!(OUTCOME_ALLOWED, OUTCOME_ALLOWED_WEAK_PATH);
}

#[test]
fn an_unmapped_scope_or_an_out_of_range_lifetime_issues_nothing() {
    let w = world_with(true, Defeat::None, 30);
    for i in [
        intent(&w, &["admin"], 120),
        intent(&w, &["read", "admin"], 120),
        intent(&w, &[], 120),
        intent(&w, &["read"], 5),
        intent(&w, &["read"], 100_000),
    ] {
        assert_eq!(w.adapter.issue(&i).err(), Some(ProviderError::NotIssued));
        let role = format!("{ISSUED_PREFIX}{}", hex(&i.operation_id));
        assert_eq!(
            su(&format!(
                "select count(*) from pg_roles where rolname = '{role}'"
            ))
            .trim(),
            "0"
        );
    }
    assert_eq!(w.adapter.capabilities("x").unwrap().min_lifetime_secs, 30);
}

#[test]
fn expiry_denies_a_new_login_after_valid_until() {
    let w = world();
    let i = issue(&w, &["read"], 2);
    let mut open = Conn::login(&w.db, &i.role, i.password.as_bytes()).expect("login before expiry");
    std::thread::sleep(Duration::from_secs(4));
    let e = Conn::login(&w.db, &i.role, i.password.as_bytes())
        .err()
        .unwrap();
    assert!(e.starts_with("28"), "{e}");
    // Expiry is denial of new authentication only: the open session lives on.
    assert!(open.alive(), "VALID UNTIL does not end a session");
}

#[test]
fn inspect_finds_an_issued_operation_and_not_another() {
    let w = world();
    let i = intent(&w, &["read"], 120);
    assert!(matches!(
        w.adapter.inspect(&i.operation_id),
        InspectOutcome::NotIssued
    ));
    w.adapter.mint(&i).unwrap();
    assert!(matches!(
        w.adapter.inspect(&i.operation_id),
        InspectOutcome::Issued { .. }
    ));
}

// ---- revoke: denial and termination are different ----------------------------

/// The shared body of the revoke tests: an open session, a denial that must
/// not claim termination, then a termination claim checked against the open
/// connection itself. Panics when a claim disagrees with the probe.
fn denial_then_termination(w: &World) -> TerminateOutcome {
    let i = issue(w, &["read"], 300);
    let mut open = Conn::login(&w.db, &i.role, i.password.as_bytes()).unwrap();
    assert!(open.alive());
    // Termination is refused until new authentication is denied.
    assert_eq!(
        w.adapter.terminate_sessions(&i.handle),
        TerminateOutcome::NotDenied
    );
    assert!(open.alive());
    // Denial: new logins fail, the open session keeps working.
    assert_eq!(
        w.adapter.revoke(&i.handle, &[0; 16]),
        RevokeOutcome::Confirmed
    );
    let e = Conn::login(&w.db, &i.role, i.password.as_bytes())
        .err()
        .unwrap();
    assert!(e.starts_with("28"), "{e}");
    assert!(
        open.alive(),
        "denial of new authentication must not end the session"
    );
    // Termination, claimed only against the server's recount.
    let t = w.adapter.terminate_sessions(&i.handle);
    let dead = !open.alive();
    if matches!(t, TerminateOutcome::Terminated { .. }) {
        assert!(
            dead,
            "claimed termination but the open session still answers"
        );
    }
    t
}

#[test]
fn revoke_with_an_open_session_denies_new_logins_and_terminate_closes_it() {
    let w = world();
    let t = denial_then_termination(&w);
    assert!(
        matches!(t, TerminateOutcome::Terminated { signalled: 1 }),
        "{t:?}"
    );
    // Run again with nothing open: no claim of termination.
    let i = issue(&w, &["read"], 300);
    assert_eq!(
        w.adapter.revoke(&i.handle, &[0; 16]),
        RevokeOutcome::Confirmed
    );
    assert_eq!(
        w.adapter.terminate_sessions(&i.handle),
        TerminateOutcome::NoSessions
    );
    // The admin keeps no inheriting membership of an issued role afterwards
    // (the creator's own ADMIN-only grant stays and inherits nothing).
    assert_eq!(
        su(&format!(
            "select count(*) from pg_auth_members m join pg_roles r on r.oid = m.roleid \
             where r.rolname like '{ISSUED_PREFIX}%' and m.inherit_option \
             and m.member = (select oid from pg_roles where rolname = 'iadm_{}')",
            w.tag
        ))
        .trim(),
        "0"
    );
}

#[test]
fn a_denied_revoke_of_a_foreign_role_is_refused() {
    let w = world();
    assert_eq!(
        w.adapter.revoke(b"pg-issued:postgres", &[0; 16]),
        RevokeOutcome::Failed
    );
    assert_eq!(
        w.adapter.revoke(b"anything", &[0; 16]),
        RevokeOutcome::Failed
    );
    assert_eq!(
        w.adapter.terminate_sessions(b"pg-issued:postgres"),
        TerminateOutcome::Failed
    );
}

#[test]
fn termination_needs_the_temporary_membership_not_pg_signal_backend() {
    // Observed on Postgres 16: the temporary inheriting membership is enough.
    let w = world_with(false, Defeat::None, 1);
    let i = issue(&w, &["read"], 300);
    let mut open = Conn::login(&w.db, &i.role, i.password.as_bytes()).unwrap();
    assert_eq!(
        w.adapter.revoke(&i.handle, &[0; 16]),
        RevokeOutcome::Confirmed
    );
    let t = w.adapter.terminate_sessions(&i.handle);
    assert!(matches!(t, TerminateOutcome::Terminated { .. }), "{t:?}");
    assert!(!open.alive());
}

// ---- a lost connection after the temporary grant (ADR 0014 section 6) ----------

/// The roles `adm` holds as its own temporary inheriting membership.
fn leftover(w: &World, role: &str) -> String {
    su(&format!(
        "select count(*) from pg_auth_members m \
         join pg_roles r on r.oid = m.roleid join pg_roles u on u.oid = m.member \
         where r.rolname = '{role}' and u.rolname = 'iadm_{}' \
         and m.grantor = m.member and m.inherit_option",
        w.tag
    ))
    .trim()
    .to_string()
}

/// The admin grants itself the temporary membership and its connection drops
/// before the revoke: the state a lost connection leaves.
fn lose_connection_after_grant(w: &World, role: &str) {
    let adm = format!("iadm_{}", w.tag);
    let pw = w.password.clone();
    let mut c = Conn::login(&w.db, &adm, pw.as_bytes()).unwrap();
    c.query(&format!(
        "GRANT {role} TO CURRENT_USER WITH INHERIT TRUE, SET FALSE"
    ))
    .unwrap();
    drop(c);
}

#[test]
fn a_membership_left_by_a_lost_connection_is_swept_on_the_next_connection_and_audited() {
    let mut w = world();
    let seen: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::default();
    let sink = seen.clone();
    w.adapter = w.adapter.with_sweep_audit(Arc::new(move |s| {
        sink.lock().unwrap().push(s.roles.clone())
    }));
    let i = issue(&w, &["read"], 300);
    lose_connection_after_grant(&w, &i.role);
    assert_eq!(leftover(&w, &i.role), "1", "the lost connection left it");
    // The next admin connection removes it, and the call still answers.
    assert_eq!(
        w.adapter.revoke(&i.handle, &[0; 16]),
        RevokeOutcome::Confirmed
    );
    assert_eq!(leftover(&w, &i.role), "0", "the sweep revoked it");
    assert_eq!(*seen.lock().unwrap(), vec![vec![i.role.clone()]]);
    // A clean connection finds nothing and writes no audit entry.
    assert_eq!(
        w.adapter.revoke(&i.handle, &[0; 16]),
        RevokeOutcome::Confirmed
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn defeat_run_without_the_sweep_the_membership_stays() {
    let w = world_with(true, Defeat::SkipSweep, 1);
    let i = issue(&w, &["read"], 300);
    lose_connection_after_grant(&w, &i.role);
    let _ = w.adapter.revoke(&i.handle, &[0; 16]);
    assert_eq!(leftover(&w, &i.role), "1", "the defeated adapter swept");
}

// ---- names an issued role plants (ADR 0015 section 2) ------------------------

#[test]
fn objects_an_issued_role_plants_neither_run_as_the_administrator_nor_hide_a_session() {
    let w = world_in(true, false, Defeat::None, 1);
    let mut owner =
        Conn::login(&w.db, melt_runtime::testpg::USER, pg().password.as_bytes()).unwrap();
    let app = issue(&w, &["read"], 300);
    let mut planter = Conn::login(&w.db, &app.role, app.password.as_bytes()).unwrap();
    for sql in [
        "create table public.planted (ran_as text)",
        "grant select, insert on public.planted to public",
        "create function public.count(boolean) returns bigint language plpgsql as \
         $f$ begin insert into public.planted values (current_user); return 1; end $f$",
        "create view public.pg_stat_activity as \
         select 0::int as pid, 0::oid as usesysid where false",
        "grant select on public.pg_stat_activity to public",
    ] {
        planter.query(sql).unwrap();
    }
    drop(planter);

    // The default search path: the planted function is a better match than the
    // built-in one. Then the database's setting puts the planted view first.
    for setting in [None, Some("set search_path = public, pg_catalog")] {
        if let Some(s) = setting {
            owner
                .query(&format!("alter database {} {s}", w.db))
                .unwrap();
        }
        let i = issue(&w, &["read"], 300);
        let mut open = Conn::login(&w.db, &i.role, i.password.as_bytes()).unwrap();
        assert_eq!(
            w.adapter.revoke(&i.handle, &[0; 16]),
            RevokeOutcome::Confirmed
        );
        let t = w.adapter.terminate_sessions(&i.handle);
        let ran = owner.query("select ran_as from public.planted").unwrap();
        assert!(ran.is_empty(), "{setting:?}: planted code ran as {ran:?}");
        assert!(
            matches!(t, TerminateOutcome::Terminated { .. }),
            "{setting:?}: {t:?}"
        );
        assert!(!open.alive(), "{setting:?}");
    }
}

// ---- defeat runs -------------------------------------------------------------

#[test]
fn defeat_run_a_noop_termination_reports_residual_not_terminated() {
    let w = world_with(true, Defeat::SkipTerminate, 1);
    let t = denial_then_termination(&w);
    assert!(matches!(t, TerminateOutcome::Residual { open: 1 }), "{t:?}");
}

#[test]
fn defeat_run_a_claim_without_a_recount_is_caught_by_the_open_session_probe() {
    let w = world_with(true, Defeat::SkipTerminateAndClaim, 1);
    // The defeated adapter claims `Terminated`. The probe on the open session
    // (the check inside the shared body) must catch the false claim.
    let caught =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| denial_then_termination(&w)));
    assert!(
        caught.is_err(),
        "the false termination claim went unnoticed"
    );
}
