//! The master seed and the Postgres registry, against a real Postgres in a throwaway container.
//! A missing launcher (root with cgroup v2) fails the run. These tests cannot be skipped.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, USER};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn conn(pg: &TestPg, db: &str) -> Connection {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .expect("connect")
}

fn platform(pg: &TestPg, db: &str, arg: Option<&str>) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.args(arg)
        .env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", USER)
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", &pg.password)
        .env("MELT_DB_NAME", db)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        );
    cmd
}

fn seed(pg: &TestPg, db: &str) -> std::process::Output {
    platform(pg, db, Some("seed")).output().expect("seed runs")
}

/// Seed a database and fail with the command's own stderr when it does not succeed.
fn seed_ok(pg: &TestPg, db: &str) {
    let out = seed(pg, db);
    assert!(
        out.status.success(),
        "seed of {db} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn new_db(pg: &TestPg, name: &str) {
    pg.psql(&format!("create database {name}")).unwrap();
}

/// Everything about the public schema that a seed is meant to make equal.
fn schema_dump(pg: &TestPg, db: &str) -> String {
    let mut c = conn(pg, db);
    let columns = c
        .query(
            "select table_name||'.'||column_name||' '||data_type||' null='||is_nullable||' default='||coalesce(column_default,'')
             from information_schema.columns where table_schema = 'public' order by 1",
            &[],
        )
        .unwrap();
    let constraints = c
        .query(
            "select conrelid::regclass::text||' '||conname||' '||pg_get_constraintdef(oid)
             from pg_constraint where connamespace = 'public'::regnamespace order by 1",
            &[],
        )
        .unwrap();
    let version = c
        .query("select version::text from schema_meta", &[])
        .unwrap();
    [columns.rows, constraints.rows, version.rows]
        .concat()
        .into_iter()
        .map(|r| r[0].clone().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn seed_converges_empty_seeded_and_older_databases_and_never_touches_rows() {
    let pg = melt_runtime::testpg::start();
    for db in ["empty", "twice", "older", "v24"] {
        new_db(&pg, db);
    }

    seed_ok(&pg, "empty");
    seed_ok(&pg, "twice");
    seed_ok(&pg, "twice"); // a second run succeeds

    // A database left at an older shape: no created_at column, no checks, no version table.
    conn(&pg, "older")
        .batch_execute(
            "create table repos (owner text not null, name text not null, primary key (owner, name));
             insert into repos values ('acme', 'old')",
        )
        .unwrap();
    seed_ok(&pg, "older");

    let empty = schema_dump(&pg, "empty");
    assert!(empty.contains("repos.created_at"), "{empty}");
    assert!(empty.contains("repos_owner_shape"), "{empty}");
    assert_eq!(
        empty,
        schema_dump(&pg, "twice"),
        "empty and seeded converge"
    );
    assert_eq!(empty, schema_dump(&pg, "older"), "an older shape converges");

    // A database at schema version 24, before datasets and models carried a tenant
    // (platform-dataset-admit-tenant-scope), holding one dataset row.
    seed_ok(&pg, "v24");
    conn(&pg, "v24")
        .batch_execute(
            "drop index trained_models_tenant_idx;
             drop index dataset_manifests_tenant_idx;
             alter table trained_models drop column tenant_id;
             alter table dataset_manifests drop column tenant_id;
             update schema_meta set version = 24;
             insert into dataset_manifests (dataset_id, name, run_type, manifest_sha256)
             values ('00000000-0000-4000-8000-000000000024', 'old', 'training', 'digest')",
        )
        .unwrap();
    assert!(!schema_dump(&pg, "v24").contains("dataset_manifests.tenant_id"));
    seed_ok(&pg, "v24");
    assert_eq!(
        empty,
        schema_dump(&pg, "v24"),
        "a version 24 database converges"
    );
    let rows = conn(&pg, "v24")
        .query("select name, tenant_id is null from dataset_manifests", &[])
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![vec![Some("old".into()), Some("t".into())]],
        "the old dataset survives with no tenant, so no caller reaches it"
    );

    // The seed is schema only: the existing row survives, and gains the new column's default.
    let rows = conn(&pg, "older")
        .query("select owner, name, created_at is not null from repos", &[])
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![vec![
            Some("acme".into()),
            Some("old".into()),
            Some("t".into())
        ]]
    );
}

#[test]
fn seed_refuses_a_database_newer_than_the_source_and_changes_nothing() {
    let pg = melt_runtime::testpg::start();
    new_db(&pg, "newer");
    seed_ok(&pg, "newer");
    let before = schema_dump(&pg, "newer");
    conn(&pg, "newer")
        .batch_execute(
            "update schema_meta set version = 99; alter table repos add column extra text",
        )
        .unwrap();
    let out = seed(&pg, "newer");
    assert!(!out.status.success(), "must refuse");
    assert!(String::from_utf8_lossy(&out.stderr).contains("newer"));
    let mut c = conn(&pg, "newer");
    let version = c
        .query("select version::text from schema_meta", &[])
        .unwrap();
    assert_eq!(version.rows[0][0].as_deref(), Some("99"));
    let extra = c
        .query(
            "select count(*) from information_schema.columns where column_name = 'extra'",
            &[],
        )
        .unwrap();
    assert_eq!(
        extra.rows[0][0].as_deref(),
        Some("1"),
        "the refused seed did not drop it"
    );
    assert_ne!(before, schema_dump(&pg, "newer"));
}

struct Api {
    child: Child,
    port: u16,
    dir: std::path::PathBuf,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The API, or `None` when it exits before its ready line, as it does for a database it refuses.
fn start_api(pg: &TestPg, db: &str) -> Option<Api> {
    let dir = std::env::temp_dir().join(format!(
        "platform-seed-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let started = common::try_spawn_ready(
        platform(pg, db, None)
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &dir)
            .stderr(Stdio::null()),
    );
    match started {
        Ok((child, port)) => Some(Api { child, port, dir }),
        Err(_) => {
            let _ = std::fs::remove_dir_all(&dir);
            None
        }
    }
}

fn request(port: u16, raw: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(melt_runtime::testpg::CLIENT_TIMEOUT))
        .unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

/// Mint an agent token with the bootstrap token, over the real edge.
fn mint(port: u16, scopes: &str) -> String {
    let body = format!("{{\"sub\":\"tester\",\"scopes\":[{scopes}]}}");
    let res = request(
        port,
        &format!(
            "POST /v1/tokens HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(res.starts_with("HTTP/1.1 201"), "{res}");
    let start = res.find("\"token\":\"").expect("a token in the reply") + 9;
    res[start..].split('"').next().unwrap().to_string()
}

const ALL_SCOPES: &str = "\"repo:create\",\"git:read\",\"git:write\"";

fn create(port: u16, name: &str) -> String {
    let token = mint(port, ALL_SCOPES);
    let body = format!("{{\"owner\":\"acme\",\"name\":\"{name}\"}}");
    request(
        port,
        &format!(
            "POST /v1/repos HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
}

fn refs(port: u16, name: &str) -> String {
    let token = mint(port, ALL_SCOPES);
    request(
        port,
        &format!(
            "GET /git/acme/{name}.git/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    )
}

#[test]
fn registry_lives_in_postgres_and_the_worker_refuses_an_unseeded_database() {
    let pg = melt_runtime::testpg::start();
    new_db(&pg, "unseeded");
    new_db(&pg, "seeded");
    assert!(
        start_api(&pg, "unseeded").is_none(),
        "an unseeded database must stop the worker"
    );

    seed_ok(&pg, "seeded");
    let api = start_api(&pg, "seeded").expect("API starts on a seeded database");
    assert!(create(api.port, "one").starts_with("HTTP/1.1 201"));
    assert!(
        create(api.port, "one").starts_with("HTTP/1.1 409"),
        "the registry rejects a duplicate"
    );
    let rows = conn(&pg, "seeded")
        .query("select owner||'/'||name from repos", &[])
        .unwrap()
        .rows;
    assert_eq!(rows, vec![vec![Some("acme/one".to_string())]]);
    assert!(refs(api.port, "one").starts_with("HTTP/1.1 200"));

    // A directory on disk that the registry does not know is not served.
    let stray = api.dir.join("repos/acme/stray.git");
    let init = Command::new("git")
        .args(["init", "--bare", "-q"])
        .arg(&stray)
        .status()
        .unwrap();
    assert!(init.success());
    let stray_reply = refs(api.port, "stray");
    assert!(stray_reply.starts_with("HTTP/1.1 404"), "{stray_reply}");

    // A version mismatch also stops the worker.
    drop(api);
    conn(&pg, "seeded")
        .batch_execute("update schema_meta set version = 999")
        .unwrap();
    assert!(start_api(&pg, "seeded").is_none());
}

#[test]
fn pairings_live_in_postgres_and_keep_their_first_expiry() {
    use base64::Engine as _;
    let pg = melt_runtime::testpg::start();
    new_db(&pg, "pairing");
    seed_ok(&pg, "pairing");
    let api = start_api(&pg, "pairing").expect("API starts on a seeded database");
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let public = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&raw);
    let body = format!("{{\"public_key\":\"{public}\"}}");
    let post = || {
        request(
            api.port,
            &format!(
                "POST /v1/pairings HTTP/1.1\r\nHost: t\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
    };
    let first = post();
    assert!(first.starts_with("HTTP/1.1 201"), "{first}");
    let second = post();
    assert!(second.starts_with("HTTP/1.1 200"), "{second}");
    let rows = conn(&pg, "pairing")
        .query("select address, expires_at from pairings", &[])
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1);
    let address = rows[0][0].clone().unwrap();
    let expires_at = rows[0][1].clone().unwrap();
    assert!(
        first.contains(&address) && second.contains(&expires_at),
        "{second}"
    );
    // The page is served from the row.
    let page = request(
        api.port,
        &format!("GET /{address} HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAccept: application/json\r\n\r\n"),
    );
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    // Once expired in the store, the address is refused.
    conn(&pg, "pairing")
        .batch_execute("update pairings set expires_at = 1")
        .unwrap();
    let gone = request(
        api.port,
        &format!("GET /{address} HTTP/1.1\r\nHost: t\r\nConnection: close\r\nAccept: application/json\r\n\r\n"),
    );
    assert!(gone.starts_with("HTTP/1.1 410"), "{gone}");
    assert!(post().starts_with("HTTP/1.1 410"));
}

/// A login role with a password, on the test cluster.
fn login(pg: &TestPg, role: &str, attrs: &str) {
    pg.psql(&format!(
        "create role {role} login {attrs} password '{}'",
        pg.password
    ))
    .unwrap();
}

fn connect_as(pg: &TestPg, role: &str, db: &str) -> Connection {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: role.into(),
        password: Redacted::new(pg.password.clone()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .expect("connect")
}

/// Every statement the application role must not be able to run against the audit log.
const FORBIDDEN: &[&str] = &[
    "update audit_log set actor_id = 'x'",
    "delete from audit_log",
    "truncate audit_log",
    "alter table audit_log add column extra text",
    "alter table audit_log disable trigger all",
    "alter table audit_log owner to app_login",
    "drop trigger audit_log_no_change on audit_log",
    "drop table audit_log",
    "set role platform_audit_owner",
];

/// The forbidden statements that ran, and the allowed ones that failed. Both lists must be empty.
fn audit_authority_faults(app: &mut Connection) -> Vec<String> {
    let mut faults = Vec::new();
    // A grant by a non-owner is only a warning, so read the privileges back instead.
    let _ = app.query("grant all on audit_log to app_login", &[]);
    for p in ["UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER"] {
        let r = app
            .query(
                &format!("select has_table_privilege('audit_log', '{p}')"),
                &[],
            )
            .unwrap();
        if r.rows[0][0].as_deref() != Some("f") {
            faults.push(format!("holds {p}"));
        }
    }
    for sql in FORBIDDEN {
        match app.query(sql, &[]) {
            Ok(_) => faults.push(format!("ran: {sql}")),
            Err(e) if e.sqlstate() == Some("42501") => {}
            Err(e) => faults.push(format!("{sql} failed for another reason: {e}")),
        }
    }
    for sql in [
        "insert into audit_log (action, actor_id, actor_kind, resource_type, resource_id, result)
         values ('test', 'a', 'agent', 'repo', 'o/n', 'allowed')",
        "select count(*) from audit_log",
    ] {
        if let Err(e) = app.query(sql, &[]) {
            faults.push(format!("refused: {sql}: {e}"));
        }
    }
    faults
}

/// The seed runs as an admin that is not a superuser. The application is a member of `platform_app`.
fn seeded_for_app(pg: &TestPg, db: &str) -> Connection {
    login(pg, "seed_admin", "createrole");
    login(pg, "app_login", "");
    pg.psql(&format!("create database {db} owner seed_admin"))
        .unwrap();
    for _ in 0..2 {
        let out = platform(pg, db, Some("seed"))
            .env("MELT_DB_USER", "seed_admin")
            .output()
            .expect("seed runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    pg.psql("grant platform_app to app_login").unwrap();
    connect_as(pg, "app_login", db)
}

#[test]
fn the_app_role_cannot_change_the_audit_log_it_writes() {
    let pg = melt_runtime::testpg::start();
    let mut app = seeded_for_app(&pg, "audit_roles");
    let owner = conn(&pg, "audit_roles")
        .query(
            "select pg_get_userbyid(relowner) from pg_class where relname = 'audit_log'",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(owner[0][0].as_deref(), Some("platform_audit_owner"));
    assert_eq!(audit_authority_faults(&mut app), Vec::<String>::new());
}

/// `melt init-host` made `app_rw` before the seed runs. The seed, run by an admin that is not a superuser, makes it a
/// member of `platform_app`, so the telemetry collector can use the `episodes` store with no manual grant. A seed on
/// a host with no `app_rw` still succeeds and grants nothing.
#[test]
fn the_seed_makes_the_init_host_login_a_member_of_platform_app() {
    let pg = melt_runtime::testpg::start();
    login(&pg, "seed_admin", "createrole");
    pg.psql("create database no_login owner seed_admin")
        .unwrap();
    for _ in 0..2 {
        let out = platform(&pg, "no_login", Some("seed"))
            .env("MELT_DB_USER", "seed_admin")
            .output()
            .expect("seed runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let none = conn(&pg, "no_login")
        .query("select 1 from pg_roles where rolname = 'app_rw'", &[])
        .unwrap()
        .rows;
    assert!(none.is_empty(), "the test needs a cluster with no app_rw");

    login(&pg, "app_rw", "");
    pg.psql("create database with_login owner seed_admin")
        .unwrap();
    for _ in 0..2 {
        let out = platform(&pg, "with_login", Some("seed"))
            .env("MELT_DB_USER", "seed_admin")
            .output()
            .expect("seed runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let member = conn(&pg, "with_login")
        .query(
            "select pg_has_role('app_rw', 'platform_app', 'member')::text",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(member[0][0].as_deref(), Some("true"));
    let mut app = connect_as(&pg, "app_rw", "with_login");
    app.query("select count(*) from episodes.spans", &[])
        .expect("app_rw reads the telemetry store");
}

#[test]
fn defeat_run_giving_ownership_back_to_the_app_role_fails_the_check() {
    let pg = melt_runtime::testpg::start();
    let mut app = seeded_for_app(&pg, "audit_defeat");
    pg.psql("grant platform_audit_owner to app_login").unwrap();
    let faults = audit_authority_faults(&mut app);
    assert!(
        faults
            .iter()
            .any(|f| f.contains("alter table audit_log add column")),
        "the check missed an owner: {faults:?}"
    );
    assert!(!faults.is_empty());
}

/// The two audit roles as the cluster holds them: attributes, and every membership that names either one.
fn audit_roles(pg: &TestPg) -> String {
    let mut c = conn(pg, "postgres");
    let roles = c
        .query(
            "select rolname||' login='||rolcanlogin||' super='||rolsuper||' inherit='||rolinherit
                ||' createrole='||rolcreaterole||' createdb='||rolcreatedb||' replication='||rolreplication
                ||' bypassrls='||rolbypassrls
             from pg_roles where rolname in ('platform_audit_owner', 'platform_app') order by 1",
            &[],
        )
        .unwrap();
    let members = c
        .query(
            "select pg_get_userbyid(roleid)||' has member '||pg_get_userbyid(member)
             from pg_auth_members
             where pg_get_userbyid(roleid) in ('platform_audit_owner', 'platform_app')
                or pg_get_userbyid(member) in ('platform_audit_owner', 'platform_app')
             order by 1",
            &[],
        )
        .unwrap();
    [roles.rows, members.rows]
        .concat()
        .into_iter()
        .map(|r| r[0].clone().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Drop the given databases and then the cluster-wide audit roles, so the next seed creates them again.
fn drop_dbs_and_roles(pg: &TestPg, dbs: &[&str]) {
    for db in dbs {
        pg.psql(&format!("drop database {db}")).unwrap();
    }
    pg.psql("drop role platform_app").unwrap();
    pg.psql("drop role platform_audit_owner").unwrap();
}

/// Two seeds of two databases on one cluster, started at once. Both create the cluster-wide audit roles,
/// and the per-database advisory lock does not order them. Before the fix, the later `create role` failed
/// with 23505 on `pg_authid_rolname_index` and that seed rolled back. Each round starts with no audit roles.
#[test]
fn two_seeds_at_once_on_one_cluster_both_succeed_and_leave_what_one_seed_leaves() {
    let pg = melt_runtime::testpg::start();

    // What one seed alone leaves: the schema of its database and the audit roles.
    new_db(&pg, "alone");
    seed_ok(&pg, "alone");
    let one_schema = schema_dump(&pg, "alone");
    let one_roles = audit_roles(&pg);
    assert!(
        one_roles.contains("platform_audit_owner login=false"),
        "{one_roles}"
    );
    assert!(
        one_roles.contains("platform_app login=false"),
        "{one_roles}"
    );
    drop_dbs_and_roles(&pg, &["alone"]);

    const ROUNDS: usize = 5;
    for round in 0..ROUNDS {
        let (a, b) = (format!("race_a_{round}"), format!("race_b_{round}"));
        new_db(&pg, &a);
        new_db(&pg, &b);
        let first = platform(&pg, &a, Some("seed"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("seed starts");
        let second = platform(&pg, &b, Some("seed"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("seed starts");
        for (db, child) in [(&a, first), (&b, second)] {
            let out = child.wait_with_output().expect("seed runs");
            assert!(
                out.status.success(),
                "round {round}: seed of {db} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert_eq!(audit_roles(&pg), one_roles, "round {round}: the roles");
        for db in [&a, &b] {
            assert_eq!(schema_dump(&pg, db), one_schema, "round {round}: {db}");
            let owner = conn(&pg, db)
                .query(
                    "select pg_get_userbyid(relowner) from pg_class where relname = 'audit_log'",
                    &[],
                )
                .unwrap()
                .rows;
            assert_eq!(
                owner[0][0].as_deref(),
                Some("platform_audit_owner"),
                "round {round}: {db}"
            );
        }
        drop_dbs_and_roles(&pg, &[&a, &b]);
    }
}

/// A schema ahead of `pg_catalog` on the database's search path holds views named like the catalogs the seed's
/// admin statements read. The application's group can plant them (ccsd ADR 0014, "Search path"). They claim the
/// two audit roles and both triggers exist. A seed that reads them skips the `create role` and the `create trigger`.
/// The seed must read the real catalogs: the roles exist and so do both triggers.
#[test]
fn the_admin_statements_of_the_seed_ignore_catalog_names_planted_ahead_on_the_search_path() {
    let pg = melt_runtime::testpg::start();
    new_db(&pg, "planted");
    conn(&pg, "planted")
        .batch_execute(
            "create schema shadow;
             create view shadow.pg_roles as
                 select 'platform_audit_owner'::name as rolname union all select 'platform_app'::name;
             create view shadow.pg_trigger as
                 select 'audit_log_no_change'::name as tgname, 0::oid as tgrelid
                 union all select 'audit_log_no_truncate'::name, 0::oid;
             alter database planted set search_path = shadow, pg_catalog, public",
        )
        .expect("plant the shadow schema");
    seed_ok(&pg, "planted");
    let roles = audit_roles(&pg);
    assert!(
        roles.contains("platform_audit_owner login=false"),
        "{roles}"
    );
    assert!(roles.contains("platform_app login=false"), "{roles}");
    let triggers = conn(&pg, "planted")
        .query(
            "select count(*) from pg_catalog.pg_trigger
             where tgname in ('audit_log_no_change', 'audit_log_no_truncate')",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(triggers[0][0].as_deref(), Some("2"));
}
