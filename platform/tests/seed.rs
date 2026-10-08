//! The master seed and the Postgres registry, against a real Postgres in a throwaway container.
//! A missing Docker fails the run. These tests cannot be skipped.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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
        timeout: Some(Duration::from_secs(30)),
    })
    .expect("connect")
}

fn platform(pg: &TestPg, db: &str, arg: Option<&str>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
    cmd.args(arg)
        .env("PLATFORM_DB_HOST", pg.host)
        .env("PLATFORM_DB_PORT", pg.port.to_string())
        .env("PLATFORM_DB_USER", USER)
        .env("PLATFORM_DB_PASSWORD", &pg.password)
        .env("PLATFORM_DB_NAME", db);
    cmd
}

fn seed(pg: &TestPg, db: &str) -> std::process::Output {
    platform(pg, db, Some("seed")).output().expect("seed runs")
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
    for db in ["empty", "twice", "older"] {
        new_db(&pg, db);
    }

    assert!(seed(&pg, "empty").status.success());
    assert!(seed(&pg, "twice").status.success());
    assert!(seed(&pg, "twice").status.success(), "a second run succeeds");

    // A database left at an older shape: no created_at column, no checks, no version table.
    conn(&pg, "older")
        .batch_execute(
            "create table repos (owner text not null, name text not null, primary key (owner, name));
             insert into repos values ('acme', 'old')",
        )
        .unwrap();
    assert!(seed(&pg, "older").status.success());

    let empty = schema_dump(&pg, "empty");
    assert!(empty.contains("repos.created_at"), "{empty}");
    assert!(empty.contains("repos_owner_shape"), "{empty}");
    assert_eq!(
        empty,
        schema_dump(&pg, "twice"),
        "empty and seeded converge"
    );
    assert_eq!(empty, schema_dump(&pg, "older"), "an older shape converges");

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
    assert!(seed(&pg, "newer").status.success());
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

fn start_api(pg: &TestPg, db: &str) -> Option<Api> {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let dir = std::env::temp_dir().join(format!("platform-seed-{}-{port}", std::process::id()));
    let child = platform(pg, db, None)
        .env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_BIND", format!("127.0.0.1:{port}"))
        .env("PLATFORM_DATA_DIR", &dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut api = Api { child, port, dir };
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if api.child.try_wait().unwrap().is_some() {
            return None;
        }
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Some(api);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn request(port: u16, raw: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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

    assert!(seed(&pg, "seeded").status.success());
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
    assert!(seed(&pg, "pairing").status.success());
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
