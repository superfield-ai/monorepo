//! Tenant isolation on the Git remote, end to end (`docs/architecture.md`, "Tenants and Git ingress"): real
//! Postgres, the real Platform binary, a real `ccsd`, the real `sf` binary, and the real `git` client against
//! throwaway repositories in a temporary directory. Two agents claim from two browsers, so they sit in two
//! tenants. Each creates, pushes, and fetches its own repository. Every cross-tenant create, push, and fetch
//! answers the same 404 as a repository that does not exist. A recovery keeps the agent's tenant.

mod common;

use common::ccsd::Ccsd;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-tenants-{tag}-{}-{}",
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

fn opts(pg: &TestPg, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

struct Api {
    child: Child,
    port: u16,
    _dir: Dir,
}

impl Api {
    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn git_url(&self, owner: &str, name: &str) -> String {
        format!("{}/git/{owner}/{name}.git", self.origin())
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &dir.0)
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env("PLATFORM_DB_HOST", pg.host)
            .env("PLATFORM_DB_PORT", pg.port.to_string())
            .env("PLATFORM_DB_USER", USER)
            .env("PLATFORM_DB_PASSWORD", &pg.password)
            .env("PLATFORM_DB_NAME", db)
            .env(
                "PLATFORM_DB_TIMEOUT_SECS",
                melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    };
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = platform().arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (child, port) = common::spawn_ready(&mut platform());
    Api {
        child,
        port,
        _dir: dir,
    }
}

// ---- HTTP ----

/// One HTTP exchange. Returns the status and the response without its per-request headers (`date`,
/// `x-request-id`, `traceparent`), so two answers can be compared byte for byte.
fn http(port: u16, method: &str, path: &str, bearer: Option<&str>, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{auth}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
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
    let kept: Vec<&str> = out
        .split("\r\n")
        .filter(|l| {
            let l = l.to_ascii_lowercase();
            !["date:", "x-request-id:", "traceparent:"]
                .iter()
                .any(|h| l.starts_with(h))
        })
        .collect();
    (status, kept.join("\r\n"))
}

fn body_of(reply: &str) -> &str {
    reply.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("")
}

fn json_of(reply: &str) -> serde_json::Value {
    let body = body_of(reply);
    serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {reply}"))
}

fn browser_pairing(port: u16) -> String {
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let body = serde_json::json!({ "public_key": URL_SAFE_NO_PAD.encode(raw) }).to_string();
    let (status, reply) = http(port, "POST", "/v1/pairings", None, &body);
    assert_eq!(status, 201, "{reply}");
    json_of(&reply)["pairing_url"].as_str().unwrap().to_string()
}

/// `POST /v1/repos`. `owner: None` lets the server supply the caller's tenant.
fn create(api: &Api, token: &str, owner: Option<&str>, name: &str) -> (u16, String) {
    let mut doc = serde_json::json!({ "name": name });
    if let Some(o) = owner {
        doc["owner"] = o.into();
    }
    http(api.port, "POST", "/v1/repos", Some(token), &doc.to_string())
}

fn me(api: &Api, token: &str) -> serde_json::Value {
    let (status, reply) = http(api.port, "GET", "/v1/me", Some(token), "");
    assert_eq!(status, 200, "{reply}");
    json_of(&reply)
}

fn mint(api: &Api, sub: &str) -> String {
    let body =
        serde_json::json!({ "sub": sub, "scopes": ["repo:create", "git:read", "git:write"] })
            .to_string();
    let (status, reply) = http(api.port, "POST", "/v1/tokens", Some(TOKEN), &body);
    assert_eq!(status, 201, "{reply}");
    json_of(&reply)["token"].as_str().unwrap().to_string()
}

// ---- sf ----

fn sf(args: &[&str], socket: &Path, state: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sf"))
        .args(args)
        .env("SF_CCSD_SOCKET", socket)
        .env("SF_STATE", state)
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn sf_ok(args: &[&str], socket: &Path, state: &Path) -> String {
    let out = sf(args, socket, state);
    assert!(
        out.status.success(),
        "sf {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn token_of(state: &Path) -> String {
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state).unwrap()).unwrap();
    doc["token"].as_str().unwrap().to_string()
}

/// One agent: its own browser pairing, claimed by `sf pair` through CCSD.
struct Agent {
    state: PathBuf,
    token: String,
    agent_id: String,
    tenant: String,
}

fn enroll(api: &Api, ccsd: &Ccsd, home: &Dir, tag: &str) -> Agent {
    let state = home.0.join(tag).join("session.json");
    sf_ok(&["pair", &browser_pairing(api.port)], &ccsd.socket, &state);
    let token = token_of(&state);
    let who: serde_json::Value =
        serde_json::from_str(sf_ok(&["whoami"], &ccsd.socket, &state).trim()).unwrap();
    let tenant = who["tenant_id"].as_str().expect("whoami names the tenant");
    assert!(uuid::Uuid::parse_str(tenant).is_ok(), "{tenant}");
    Agent {
        agent_id: who["agent_id"].as_str().unwrap().to_string(),
        tenant: tenant.to_string(),
        state,
        token,
    }
}

// ---- git, against throwaway repositories only ----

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

fn git_ok(token: Option<&str>, args: &[&str]) {
    let out = git(token, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Make a fresh local repository holding one commit of `README.md` with `text`, and push it to `url`.
fn push_new(token: &str, url: &str, text: &str, dir: &Path) {
    let d = dir.to_str().unwrap();
    git_ok(None, &["init", "-q", "-b", "main", d]);
    std::fs::write(dir.join("README.md"), text).unwrap();
    git_ok(None, &["-C", d, "add", "README.md"]);
    git_ok(None, &["-C", d, "commit", "-qm", text]);
    git_ok(Some(token), &["-C", d, "push", "-q", url, "HEAD:main"]);
}

/// Clone `url` and return its README.
fn fetch(token: &str, url: &str, dir: &Path) -> String {
    git_ok(Some(token), &["clone", "-q", url, dir.to_str().unwrap()]);
    std::fs::read_to_string(dir.join("README.md")).unwrap()
}

/// Both Git advertisement routes, plus a direct pack POST, for a repository path.
fn git_probes(owner: &str, name: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "GET",
            format!("/git/{owner}/{name}.git/info/refs?service=git-upload-pack"),
        ),
        (
            "GET",
            format!("/git/{owner}/{name}.git/info/refs?service=git-receive-pack"),
        ),
        ("POST", format!("/git/{owner}/{name}.git/git-upload-pack")),
        ("POST", format!("/git/{owner}/{name}.git/git-receive-pack")),
    ]
}

/// Every probe of `owner/name` with `token` answers 404, byte for byte the same as a name that does not
/// exist under the same owner.
fn assert_hidden(api: &Api, token: &str, owner: &str, name: &str) {
    let missing = format!("missing-{}", uuid::Uuid::new_v4().simple());
    for ((method, path), (_, absent)) in git_probes(owner, name)
        .into_iter()
        .zip(git_probes(owner, &missing))
    {
        let (status, reply) = http(api.port, method, &path, Some(token), "");
        assert_eq!(status, 404, "{method} {path}: {reply}");
        let (_, absent_reply) = http(api.port, method, &absent, Some(token), "");
        assert_eq!(
            reply, absent_reply,
            "{method} {path} differs from a missing repository"
        );
    }
}

fn repo_count(pg: &TestPg, db: &str, owner: &str) -> usize {
    Connection::connect(&opts(pg, db))
        .unwrap()
        .query(
            "select count(*)::text from repos where owner = $1",
            &[Some(owner)],
        )
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn two_tenants_reach_only_their_own_repositories() {
    let pg = melt_runtime::testpg::start();
    let db = "tenants_two";
    let api = start_api(&pg, db);
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let a = enroll(&api, &ccsd, &home, "a");
    let b = enroll(&api, &ccsd, &home, "b");
    assert_ne!(a.tenant, b.tenant, "each first claim makes its own tenant");
    assert_eq!(me(&api, &a.token)["tenant_id"], a.tenant.as_str());

    // Each creates its own repository. The same name in two tenants is two repositories.
    let (status, reply) = create(&api, &a.token, None, "app");
    assert_eq!(status, 201, "{reply}");
    let doc = json_of(&reply);
    assert_eq!(doc["owner"], a.tenant.as_str());
    assert_eq!(
        doc["git_path"],
        format!("/git/{}/app.git", a.tenant).as_str()
    );
    let (status, reply) = create(&api, &b.token, Some(&b.tenant), "app");
    assert_eq!(status, 201, "{reply}");
    let (status, _) = create(&api, &a.token, None, "app");
    assert_eq!(status, 409, "a name is unique within its tenant");

    // Each pushes and fetches its own repository.
    let url_a = api.git_url(&a.tenant, "app");
    let url_b = api.git_url(&b.tenant, "app");
    push_new(&a.token, &url_a, "from a", &home.0.join("push-a"));
    push_new(&b.token, &url_b, "from b", &home.0.join("push-b"));
    assert_eq!(fetch(&a.token, &url_a, &home.0.join("fetch-a")), "from a");
    assert_eq!(fetch(&b.token, &url_b, &home.0.join("fetch-b")), "from b");

    // Cross-tenant create: 404 whether or not the name exists there, with the same answer, and nothing made.
    let (status, taken) = create(&api, &a.token, Some(&b.tenant), "app");
    assert_eq!(status, 404, "{taken}");
    let (status, fresh) = create(&api, &a.token, Some(&b.tenant), "fresh");
    assert_eq!(status, 404, "{fresh}");
    assert_eq!(taken, fresh, "a cross-tenant create reveals nothing");
    assert_eq!(repo_count(&pg, db, &b.tenant), 1);
    // An owner that is no tenant at all answers the same.
    let (_, nobody) = create(
        &api,
        &a.token,
        Some(&uuid::Uuid::new_v4().to_string()),
        "app",
    );
    assert_eq!(nobody, taken);

    // Cross-tenant fetch and push, over raw HTTP: every route is the same 404 as a missing repository.
    assert_hidden(&api, &a.token, &b.tenant, "app");
    assert_hidden(&api, &b.token, &a.tenant, "app");

    // And through the real git client: clone and push both fail, and B's repository is unchanged.
    let out = git(
        Some(&a.token),
        &[
            "clone",
            "-q",
            &url_b,
            home.0.join("steal").to_str().unwrap(),
        ],
    );
    assert!(!out.status.success(), "a cross-tenant clone succeeded");
    let local_a = home.0.join("push-a");
    std::fs::write(local_a.join("README.md"), "overwritten by a").unwrap();
    git_ok(
        None,
        &["-C", local_a.to_str().unwrap(), "commit", "-qam", "evil"],
    );
    let out = git(
        Some(&a.token),
        &[
            "-C",
            local_a.to_str().unwrap(),
            "push",
            "-q",
            "-f",
            &url_b,
            "HEAD:main",
        ],
    );
    assert!(!out.status.success(), "a cross-tenant push succeeded");
    assert_eq!(fetch(&b.token, &url_b, &home.0.join("fetch-b2")), "from b");

    // No path or name addresses another tenant's repository: case changes, dot segments, encodings, and
    // extra segments are refused too.
    let upper = b.tenant.to_ascii_uppercase();
    for path in [
        format!("/git/{upper}/app.git/info/refs?service=git-upload-pack"),
        format!(
            "/git/{}/../{}/app.git/info/refs?service=git-upload-pack",
            a.tenant, b.tenant
        ),
        format!(
            "/git/{}/%2e%2e/{}/app.git/info/refs?service=git-upload-pack",
            a.tenant, b.tenant
        ),
        format!(
            "/git/{}%2f..%2f{}/app.git/info/refs?service=git-upload-pack",
            a.tenant, b.tenant
        ),
        format!(
            "/git/{}/app.git/../../{}/app.git/info/refs?service=git-upload-pack",
            a.tenant, b.tenant
        ),
        format!("/git/{}/app/info/refs?service=git-upload-pack", b.tenant),
        format!(
            "/git//{}/app.git/info/refs?service=git-upload-pack",
            b.tenant
        ),
    ] {
        let (status, reply) = http(api.port, "GET", &path, Some(&a.token), "");
        assert_eq!(status, 404, "{path}: {reply}");
        assert!(
            !reply.contains("from b") && !reply.contains("refs/heads"),
            "{reply}"
        );
    }
    let (status, _) = create(&api, &a.token, Some(&upper), "app");
    assert_eq!(status, 404);
    let (status, _) = create(&api, &a.token, Some(&format!("{}/x", b.tenant)), "app");
    assert_eq!(status, 400);

    // The development space and the tenants never meet. A bootstrap-minted token creates under a plain
    // owner, cannot name a tenant even by its agent's ID, and an agent cannot reach the development space.
    let dev = mint(&api, "ops");
    let (status, reply) = create(&api, &dev, Some("acme"), "dev");
    assert_eq!(status, 201, "{reply}");
    let (status, _) = create(&api, &dev, Some(&a.tenant), "dev");
    assert_eq!(status, 404);
    let (status, _) = create(&api, &dev, None, "dev");
    assert_eq!(status, 400, "a development token must name an owner");
    assert_hidden(&api, &dev, &a.tenant, "app");
    let posing = mint(&api, &a.agent_id);
    assert_hidden(&api, &posing, &a.tenant, "app");
    assert_hidden(&api, &a.token, "acme", "dev");
    let (status, _) = create(&api, &a.token, Some("acme"), "other");
    assert_eq!(status, 404);
    assert_eq!(repo_count(&pg, db, &a.tenant), 1);
}

#[test]
fn recovery_keeps_the_tenant_and_its_repositories() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(&pg, "tenants_recover");
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let a = enroll(&api, &ccsd, &home, "a");
    let b = enroll(&api, &ccsd, &home, "b");
    assert_eq!(create(&api, &a.token, None, "kept").0, 201);
    assert_eq!(create(&api, &b.token, None, "theirs").0, 201);
    let url = api.git_url(&a.tenant, "kept");
    push_new(&a.token, &url, "before", &home.0.join("push"));

    // The browser is lost. The agent recovers onto a new one.
    sf_ok(
        &["recover", &browser_pairing(api.port)],
        &ccsd.socket,
        &a.state,
    );
    let after = me(&api, &a.token);
    assert_eq!(after["agent_id"], a.agent_id.as_str());
    assert_eq!(
        after["tenant_id"],
        a.tenant.as_str(),
        "recovery keeps the tenant"
    );

    // The session from before and a renewed one both reach the tenant's repository.
    assert_eq!(fetch(&a.token, &url, &home.0.join("old-session")), "before");
    sf_ok(&["login"], &ccsd.socket, &a.state);
    let renewed = token_of(&a.state);
    assert_ne!(renewed, a.token);
    assert_eq!(me(&api, &renewed)["tenant_id"], a.tenant.as_str());
    let dir = home.0.join("renewed");
    assert_eq!(fetch(&renewed, &url, &dir), "before");
    std::fs::write(dir.join("README.md"), "after").unwrap();
    git_ok(
        None,
        &["-C", dir.to_str().unwrap(), "commit", "-qam", "after"],
    );
    git_ok(
        Some(&renewed),
        &[
            "-C",
            dir.to_str().unwrap(),
            "push",
            "-q",
            "origin",
            "HEAD:main",
        ],
    );
    assert_eq!(fetch(&renewed, &url, &home.0.join("again")), "after");
    assert_eq!(create(&api, &renewed, None, "second").0, 201);

    // It still reaches nothing of the other tenant's.
    assert_hidden(&api, &renewed, &b.tenant, "theirs");
}

#[test]
fn an_agent_without_a_tenant_reaches_nothing_until_its_next_session_gives_it_one() {
    let pg = melt_runtime::testpg::start();
    let db = "tenants_legacy";
    let api = start_api(&pg, db);
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let a = enroll(&api, &ccsd, &home, "a");
    assert_eq!(create(&api, &a.token, None, "app").0, 201);

    // An agent enrolled before tenants existed has none.
    Connection::connect(&opts(&pg, db))
        .unwrap()
        .batch_execute(&format!(
            "update agents set tenant_id = null where agent_id = '{}'",
            a.agent_id
        ))
        .unwrap();
    assert!(me(&api, &a.token)["tenant_id"].is_null());
    // The lookup happens on every request, so the change holds at once for the session it already has.
    assert_eq!(create(&api, &a.token, None, "more").0, 404);
    assert_hidden(&api, &a.token, &a.tenant, "app");

    // Its next session gives it a new tenant of its own, and a later one keeps it.
    sf_ok(&["login"], &ccsd.socket, &a.state);
    let token = token_of(&a.state);
    let fresh = me(&api, &token)["tenant_id"]
        .as_str()
        .expect("a tenant after renewal")
        .to_string();
    assert_ne!(fresh, a.tenant);
    assert_eq!(create(&api, &token, None, "more").0, 201);
    sf_ok(&["login"], &ccsd.socket, &a.state);
    assert_eq!(me(&api, &token_of(&a.state))["tenant_id"], fresh.as_str());
}
