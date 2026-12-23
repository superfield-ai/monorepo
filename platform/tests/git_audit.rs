//! The Git audit record, end to end (`docs/architecture.md`, "Git audit records"): real Postgres, the real
//! Platform binary, a real `ccsd`, the real `sf` binary, and the real `git` client against throwaway
//! repositories in a temporary directory. A push and a fetch each leave an attempt row and an outcome row in
//! melt-data's audit log. A refused push and a failed push are recorded as such. When the audit store refuses
//! a row, the push or fetch does not report success. The application role cannot change or delete a row.

mod common;

use common::ccsd::Ccsd;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const ZERO: &str = "0000000000000000000000000000000000000000";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-git-audit-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The role the Platform server itself connects as: `MELT_DB_USER`.
fn app_role(pg: &TestPg, db: &str) -> Connection {
    Connection::connect(&ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    })
    .unwrap()
}

struct Api {
    child: Child,
    port: u16,
    dir: Dir,
}

impl Api {
    fn git_url(&self, owner: &str, name: &str) -> String {
        format!("http://127.0.0.1:{}/git/{owner}/{name}.git", self.port)
    }

    /// The bare repository on disk, for installing a hook.
    fn repo_dir(&self, owner: &str, name: &str) -> PathBuf {
        self.dir
            .0
            .join("repos")
            .join(owner)
            .join(format!("{name}.git"))
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_api(pg: &TestPg, db: &str) -> Api {
    let dir = Dir::new("api");
    let platform = || {
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        );
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &dir.0)
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env("MELT_DB_HOST", pg.host)
            .env("MELT_DB_PORT", pg.port.to_string())
            .env("MELT_DB_USER", USER)
            .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
            .env("MELT_DB_PASSWORD", &pg.password)
            .env("MELT_DB_NAME", db)
            .env(
                "PLATFORM_DB_TIMEOUT_SECS",
                melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    };
    app_role(pg, DATABASE)
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform().arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (child, port) = common::spawn_ready(&mut platform());
    Api { child, port, dir }
}

fn http(port: u16, method: &str, path: &str, bearer: Option<&str>, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(melt_runtime::testpg::CLIENT_TIMEOUT))
        .unwrap();
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(raw.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    let status = out
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = out.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, body.to_string())
}

fn browser_pairing(port: u16) -> String {
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let body = serde_json::json!({ "public_key": URL_SAFE_NO_PAD.encode(raw) }).to_string();
    let (status, reply) = http(port, "POST", "/v1/pairings", None, &body);
    assert_eq!(status, 201, "{reply}");
    let doc: serde_json::Value = serde_json::from_str(&reply).unwrap();
    doc["pairing_url"].as_str().unwrap().to_string()
}

fn sf_ok(args: &[&str], socket: &Path, state: &Path) -> String {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
        .args(args)
        .env("SF_CCSD_SOCKET", socket)
        .env("SF_STATE", state)
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sf {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// One agent in its own tenant, with a repository named `app`.
struct Agent {
    token: String,
    agent_id: String,
    tenant: String,
}

fn enroll(api: &Api, ccsd: &Ccsd, home: &Dir, tag: &str) -> Agent {
    let state = home.0.join(tag).join("session.json");
    sf_ok(&["pair", &browser_pairing(api.port)], &ccsd.socket, &state);
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    let token = doc["token"].as_str().unwrap().to_string();
    let who: serde_json::Value =
        serde_json::from_str(sf_ok(&["whoami"], &ccsd.socket, &state).trim()).unwrap();
    let (status, reply) = http(
        api.port,
        "POST",
        "/v1/repos",
        Some(&token),
        r#"{"name":"app"}"#,
    );
    assert_eq!(status, 201, "{reply}");
    Agent {
        token,
        agent_id: who["agent_id"].as_str().unwrap().to_string(),
        tenant: who["tenant_id"].as_str().unwrap().to_string(),
    }
}

fn git(token: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    if let Some(t) = token {
        cmd.arg("-c")
            .arg(format!("http.extraHeader=Authorization: Bearer {t}"));
    }
    cmd.args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn git_ok(token: Option<&str>, args: &[&str]) -> String {
    let out = git(token, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A fresh local repository at `dir` with one commit. Returns the commit's SHA.
fn commit_new(dir: &Path, text: &str) -> String {
    let d = dir.to_str().unwrap();
    git_ok(None, &["init", "-q", "-b", "main", d]);
    commit_more(dir, text)
}

/// One more commit in the local repository at `dir`. Returns its SHA.
fn commit_more(dir: &Path, text: &str) -> String {
    let d = dir.to_str().unwrap();
    std::fs::write(dir.join("README.md"), text).unwrap();
    git_ok(None, &["-C", d, "add", "README.md"]);
    git_ok(None, &["-C", d, "commit", "-qm", text]);
    git_ok(None, &["-C", d, "rev-parse", "HEAD"])
}

fn push(token: &str, dir: &Path, url: &str) -> Output {
    git(
        Some(token),
        &["-C", dir.to_str().unwrap(), "push", "-q", url, "HEAD:main"],
    )
}

/// One Git audit row: its action, actor, kind, resource, result, and detail.
#[derive(Debug)]
struct Row {
    action: String,
    actor_id: String,
    actor_kind: String,
    resource_id: String,
    result: String,
    detail: serde_json::Value,
}

/// The Git audit rows for `resource_id`, oldest first. Each row's time is set by the database's clock.
fn rows(pg: &TestPg, db: &str, resource_id: &str) -> Vec<Row> {
    app_role(pg, db)
        .query(
            "select action, actor_id, actor_kind, resource_id, result, detail::text from audit_log
             where resource_type = 'git_repository' and resource_id = $1 and at is not null order by id",
            &[Some(resource_id)],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| {
            let text = |i: usize| r[i].clone().unwrap_or_default();
            Row {
                action: text(0),
                actor_id: text(1),
                actor_kind: text(2),
                resource_id: text(3),
                result: text(4),
                detail: serde_json::from_str(&text(5)).unwrap(),
            }
        })
        .collect()
}

fn actions(rows: &[Row]) -> Vec<&str> {
    rows.iter().map(|r| r.action.as_str()).collect()
}

#[test]
fn a_push_and_a_fetch_each_leave_a_record_the_app_role_cannot_change() {
    let pg = melt_runtime::testpg::start();
    let db = "git_audit_records";
    let api = start_api(&pg, db);
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let a = enroll(&api, &ccsd, &home, "a");
    let repo = format!("{}/app", a.tenant);
    let url = api.git_url(&a.tenant, "app");

    let local = home.0.join("local");
    let sha = commit_new(&local, "first");
    let out = push(&a.token, &local, &url);
    assert!(out.status.success(), "{out:?}");
    git_ok(
        Some(&a.token),
        &["clone", "-q", &url, home.0.join("clone").to_str().unwrap()],
    );

    let rows = rows(&pg, db, &repo);
    assert_eq!(
        actions(&rows),
        [
            "git.push.attempt",
            "git.push",
            "git.fetch.attempt",
            "git.fetch"
        ],
        "{rows:#?}"
    );
    for r in &rows {
        assert_eq!(r.actor_id, format!("agent:{}", a.agent_id));
        assert_eq!(r.actor_kind, "agent");
        assert_eq!(r.resource_id, repo);
        assert_eq!(r.result, "allowed");
        assert_eq!(r.detail["tenant"], a.tenant.as_str());
        assert_eq!(r.detail["repository"], repo.as_str());
        assert_eq!(r.detail["partial"], false);
    }
    let pushed = &rows[1].detail;
    assert_eq!(pushed["operation"], "push");
    assert_eq!(pushed["outcome"], "succeeded");
    assert_eq!(pushed["http_status"], 200);
    assert_eq!(pushed["unpack"], "ok");
    assert_eq!(
        pushed["refs"],
        serde_json::json!([{ "ref": "refs/heads/main", "old": ZERO, "new": sha, "status": "ok" }])
    );
    assert_eq!(
        rows[0].detail["refs"],
        serde_json::json!([{ "ref": "refs/heads/main", "old": ZERO, "new": sha }]),
        "the attempt names the update before it runs"
    );
    assert!(rows[0].detail.get("outcome").is_none());
    let fetched = &rows[3].detail;
    assert_eq!(fetched["operation"], "fetch");
    assert_eq!(fetched["outcome"], "succeeded");
    assert_eq!(fetched["wants"], serde_json::json!([sha]));

    // A second push names the ref's old and new SHA.
    let next = commit_more(&local, "second");
    let out = push(&a.token, &local, &url);
    assert!(out.status.success(), "{out:?}");
    let all = self::rows(&pg, db, &repo);
    let last = &all.last().unwrap().detail;
    assert_eq!(
        last["refs"],
        serde_json::json!([{ "ref": "refs/heads/main", "old": sha, "new": next, "status": "ok" }])
    );

    // The role the server runs as cannot change, delete, or truncate a row.
    let mut c = app_role(&pg, db);
    for sql in [
        "update audit_log set actor_id = 'someone-else'",
        "update audit_log set detail = null where action = 'git.push'",
        "delete from audit_log",
        "delete from audit_log where action = 'git.fetch'",
        "truncate audit_log",
    ] {
        let err = c
            .query(sql, &[])
            .err()
            .unwrap_or_else(|| panic!("{sql} ran"));
        assert_eq!(err.sqlstate(), Some("42501"), "{sql}: {err}");
    }
    assert_eq!(
        self::rows(&pg, db, &repo).len(),
        all.len(),
        "the log is intact"
    );
}

#[test]
fn a_refused_push_a_failed_push_and_a_lost_record_are_never_success() {
    let pg = melt_runtime::testpg::start();
    let db = "git_audit_failures";
    let api = start_api(&pg, db);
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let a = enroll(&api, &ccsd, &home, "a");
    let b = enroll(&api, &ccsd, &home, "b");
    let repo = format!("{}/app", a.tenant);
    let url = api.git_url(&a.tenant, "app");
    let local = home.0.join("local");
    let first = commit_new(&local, "first");
    let out = push(&a.token, &local, &url);
    assert!(
        out.status.success(),
        "{out:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // B pushes to A's repository. The worker refuses it, and the refusal is recorded against B.
    let theirs = home.0.join("theirs");
    commit_new(&theirs, "from b");
    assert!(!push(&b.token, &theirs, &url).status.success());
    let refused = rows(&pg, db, &repo).pop().unwrap();
    assert_eq!(refused.action, "git.push");
    assert_eq!(refused.result, "denied");
    assert_eq!(refused.actor_id, format!("agent:{}", b.agent_id));
    assert_eq!(refused.detail["tenant"], b.tenant.as_str());
    assert_eq!(refused.detail["outcome"], "refused");
    assert_eq!(refused.detail["http_status"], 404);

    // A pre-receive hook declines A's next push. It is recorded as failed, with the hook's reason.
    let hook = api.repo_dir(&a.tenant, "app").join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let second = commit_more(&local, "second");
    assert!(!push(&a.token, &local, &url).status.success());
    let all = rows(&pg, db, &repo);
    let failed = &all.last().unwrap();
    assert_eq!(failed.action, "git.push");
    assert_eq!(failed.result, "allowed");
    assert_eq!(failed.detail["outcome"], "failed");
    assert_eq!(
        failed.detail["refs"],
        serde_json::json!([{
            "ref": "refs/heads/main", "old": first, "new": second,
            "status": "rejected", "reason": "pre-receive hook declined"
        }])
    );
    std::fs::remove_file(&hook).unwrap();

    // The audit store refuses the push's outcome row. The push has run, but it does not report success. Its
    // attempt row stands with no outcome row, which reads as unknown.
    let mut c = app_role(&pg, db);
    c.batch_execute(
        "create function refuse_audit() returns trigger language plpgsql as $$
         begin raise exception 'audit store down'; end $$;
         create trigger refuse_push before insert on audit_log for each row
             when (new.action = 'git.push') execute function refuse_audit();",
    )
    .unwrap();
    let before = rows(&pg, db, &repo).len();
    let out = push(&a.token, &local, &url);
    assert!(
        !out.status.success(),
        "a push whose outcome was not recorded reported success"
    );
    let after = rows(&pg, db, &repo);
    assert_eq!(actions(&after[before..]), ["git.push.attempt"]);
    assert_eq!(after[before].detail["refs"][0]["new"], second.as_str());
    c.batch_execute("drop trigger refuse_push on audit_log")
        .unwrap();

    // The audit store refuses a fetch's attempt row. Nothing is served.
    c.batch_execute(
        "create trigger refuse_fetch before insert on audit_log for each row
             when (new.action = 'git.fetch.attempt') execute function refuse_audit();",
    )
    .unwrap();
    let out = git(
        Some(&a.token),
        &["clone", "-q", &url, home.0.join("clone").to_str().unwrap()],
    );
    assert!(!out.status.success(), "a fetch ran with no attempt row");
    assert!(!home.0.join("clone/README.md").exists());
    c.batch_execute("drop trigger refuse_fetch on audit_log")
        .unwrap();
    assert_eq!(
        rows(&pg, db, &repo).len(),
        after.len(),
        "the refused fetch left no row"
    );
}

/// One `edge.refused` row: actor, resource, result, and detail.
fn edge_rows(pg: &TestPg, db: &str) -> Vec<(String, String, String, String, serde_json::Value)> {
    app_role(pg, db)
        .query(
            "select actor_id, resource_type, resource_id, result, detail::text from audit_log
             where action = 'edge.refused' and at is not null order by id",
            &[],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| {
            let text = |i: usize| r[i].clone().unwrap_or_default();
            (
                text(0),
                text(1),
                text(2),
                text(3),
                serde_json::from_str(&text(4)).unwrap(),
            )
        })
        .collect()
}

/// A token revoked in melt-auth's revocation store stops working at once: the edge's next request with it answers
/// 401, the same as a forged token, and the audit row records it as refused (MELT-N-2). Defeat: hand
/// `edge::auth_layer` and `melt_http::bearer_auth` the bare `Verifier` again, and the revoked token still reads.
#[test]
fn a_revoked_token_is_refused_at_the_edge() {
    let pg = melt_runtime::testpg::start();
    let db = "git_audit_revoked";
    let api = start_api(&pg, db);
    let body = r#"{"sub":"reader","scopes":["git:read"]}"#;
    let (status, reply) = http(api.port, "POST", "/v1/tokens", Some(TOKEN), body);
    assert_eq!(status, 201, "{reply}");
    let doc: serde_json::Value = serde_json::from_str(&reply).unwrap();
    let token = doc["token"].as_str().unwrap().to_string();
    let route = "/git/acme/none.git/info/refs?service=git-upload-pack";
    let (live, _) = http(api.port, "GET", route, Some(&token), "");
    assert!(
        live != 401 && live != 503,
        "a live token passes the edge: {live}"
    );
    assert!(edge_rows(&pg, db).is_empty());

    // Revoke it through melt-auth's revocation store, as the app role, in the app database.
    let key = std::fs::read_to_string(api.dir.0.join("signing.key")).unwrap();
    let key = p256::ecdsa::SigningKey::from_slice(&hex::decode(key.trim()).unwrap()).unwrap();
    let claims = melt_auth::token::Verifier::new(vec![("platform-1".into(), *key.verifying_key())])
        .verify(&token, doc["expires_at"].as_u64().unwrap() - 1)
        .unwrap();
    let store = melt_auth::authenticator::RevocationStore::new(melt_pg::Pool::new(
        ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: USER.into(),
            password: Redacted::new(pg.password.clone()),
            database: db.into(),
            timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
            statement_timeout: None,
        },
        1,
    ));
    store.revoke(&claims.jti, claims.exp, "test").unwrap();

    let (status, reply) = http(api.port, "GET", route, Some(&token), "");
    assert_eq!(status, 401, "{reply}");
    let (forged, forged_reply) = http(api.port, "GET", route, Some("not-a-token"), "");
    assert_eq!(forged, 401);
    assert_eq!(reply, forged_reply, "the same refusal");
    let rows = edge_rows(&pg, db);
    assert_eq!(rows.len(), 2, "{rows:#?}");
    assert_eq!(rows[0].0, "anonymous");
    assert_eq!(rows[0].4["reason"], "token_invalid_or_expired");
    assert_eq!(rows[0].4["http_status"], 401);
}

#[test]
fn an_edge_refusal_leaves_a_denied_row_and_an_audit_failure_never_blocks_it() {
    let pg = melt_runtime::testpg::start();
    let db = "git_audit_edge";
    let api = start_api(&pg, db);
    let mint = |scopes: &str| {
        let body = format!(r#"{{"sub":"reader","scopes":{scopes}}}"#);
        let (status, reply) = http(api.port, "POST", "/v1/tokens", Some(TOKEN), &body);
        assert_eq!(status, 201, "{reply}");
        let doc: serde_json::Value = serde_json::from_str(&reply).unwrap();
        doc["token"].as_str().unwrap().to_string()
    };
    let reader = mint(r#"["git:read"]"#);

    // No token: the edge refuses a Git request. The row names the route and no principal.
    let route = "/git/acme/app.git/info/refs?service=git-upload-pack";
    let (status, _) = http(api.port, "GET", route, None, "");
    assert_eq!(status, 401);
    // A token with the wrong scope: a push needs git:write. The row names the presented principal.
    let (status, _) = http(
        api.port,
        "POST",
        "/git/acme/app.git/git-receive-pack",
        Some(&reader),
        "",
    );
    assert_eq!(status, 403);
    // An API route, with a token that is not valid.
    let (status, _) = http(api.port, "POST", "/v1/repos", Some("not-a-token"), "{}");
    assert_eq!(status, 401);
    // A bad bootstrap token.
    let (status, _) = http(api.port, "POST", "/v1/tokens", Some("wrong"), "{}");
    assert_eq!(status, 401);

    let rows = edge_rows(&pg, db);
    assert_eq!(rows.len(), 4, "{rows:#?}");
    let (actor, kind, id, result, d) = &rows[0];
    assert_eq!(
        (actor.as_str(), kind.as_str(), id.as_str(), result.as_str()),
        ("anonymous", "git_repository", "acme/app", "denied")
    );
    assert_eq!(d["reason"], "token_missing");
    assert_eq!(d["http_status"], 401);
    assert_eq!(d["route"], "/git/acme/app.git/info/refs");
    let (actor, kind, id, result, d) = &rows[1];
    assert_eq!(
        (actor.as_str(), kind.as_str(), id.as_str(), result.as_str()),
        ("dev:reader", "git_repository", "acme/app", "denied")
    );
    assert_eq!(d["reason"], "missing_scope:git:write");
    assert_eq!(d["http_status"], 403);
    assert_eq!(d["operation"], "push");
    let (actor, kind, id, _, d) = &rows[2];
    assert_eq!(
        (actor.as_str(), kind.as_str(), id.as_str()),
        ("anonymous", "api_route", "/v1/repos")
    );
    assert_eq!(d["reason"], "token_invalid_or_expired");
    assert_eq!(rows[3].4["reason"], "bootstrap_token_required");

    // The audit store refuses the row. The refusal still answers, and soon.
    let t = std::time::Instant::now();
    let (status, _) = http(api.port, "GET", route, None, "");
    assert_eq!(status, 401);
    let baseline = t.elapsed();
    let mut c = app_role(&pg, db);
    c.batch_execute(
        "create function refuse_audit() returns trigger language plpgsql as $$
         begin raise exception 'audit store down'; end $$;
         create trigger refuse_edge before insert on audit_log for each row
             when (new.action = 'edge.refused') execute function refuse_audit();",
    )
    .unwrap();
    let started = std::time::Instant::now();
    let (status, _) = http(api.port, "GET", route, None, "");
    assert_eq!(status, 401);
    // The bound is measured, not fixed: a refusal whose audit write hangs would wait out the statement timeout,
    // far above twenty healthy refusals, and a loaded host slows the baseline and the bound together.
    let bound = (baseline * 20).max(Duration::from_secs(1));
    assert!(
        started.elapsed() < bound,
        "{:?} vs {bound:?}",
        started.elapsed()
    );
    assert_eq!(edge_rows(&pg, db).len(), 5, "the failed write left no row");
}
