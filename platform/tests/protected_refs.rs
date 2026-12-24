//! Protected refs on the Git remote, end to end (`docs/architecture.md`, "Protected refs"). The real Platform
//! binary and the real `git` client push to throwaway repositories in a temporary directory. The worker
//! enforces the policy in its receive path, so the client is an ordinary `git push --force`.
//!
//! - Without a database, the default branch refuses force-push and deletion. A fast-forward lands. An
//!   unprotected branch can be force-pushed and deleted. A refused push changes no ref, even a ref it also
//!   updated legally.
//! - With Postgres, a real `ccsd`, and the real `sf` binary, a tenant names one more protected ref through the
//!   API. From then on that ref refuses force-push and deletion too. Another tenant cannot read or change
//!   the list.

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
            "platform-protected-refs-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Api {
    child: Child,
    port: u16,
    _dir: Dir,
}

impl Api {
    fn git_url(&self, owner: &str, name: &str) -> String {
        format!("http://127.0.0.1:{}/git/{owner}/{name}.git", self.port)
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn platform(dir: &Dir) -> Command {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    );
    cmd.env("PLATFORM_TOKEN", TOKEN)
        .env("PLATFORM_DATA_DIR", &dir.0)
        .env_remove("PLATFORM_PUBLIC_ORIGIN")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for key in melt_pg::CONFIG_KEYS {
        cmd.env_remove(key);
    }
    cmd
}

fn start_without_database() -> Api {
    let dir = Dir::new("api");
    let (child, port) = common::spawn_ready(&mut platform(&dir));
    Api {
        child,
        port,
        _dir: dir,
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

fn start_with_database(pg: &TestPg, db: &str) -> Api {
    let dir = Dir::new("api");
    let with_db = || {
        let mut cmd = platform(&dir);
        cmd.env("MELT_DB_HOST", pg.host)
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
    };
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let out = with_db().arg("seed").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (child, port) = common::spawn_ready(&mut with_db());
    Api {
        child,
        port,
        _dir: dir,
    }
}

// ---- HTTP ----

/// One HTTP exchange. Returns the status and the response without its per-request headers, so two answers
/// can be compared byte for byte.
fn http(port: u16, method: &str, path: &str, bearer: Option<&str>, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{auth}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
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

fn json_of(reply: &str) -> serde_json::Value {
    let body = reply.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {reply}"))
}

fn mint(port: u16) -> String {
    let body =
        serde_json::json!({ "sub": "refs", "scopes": ["repo:create", "git:read", "git:write"] })
            .to_string();
    let (status, reply) = http(port, "POST", "/v1/tokens", Some(TOKEN), &body);
    assert_eq!(status, 201, "{reply}");
    json_of(&reply)["token"].as_str().unwrap().to_string()
}

fn create(port: u16, token: &str, owner: Option<&str>, name: &str) {
    let mut doc = serde_json::json!({ "name": name });
    if let Some(o) = owner {
        doc["owner"] = o.into();
    }
    let (status, reply) = http(port, "POST", "/v1/repos", Some(token), &doc.to_string());
    assert_eq!(status, 201, "{reply}");
}

fn refs_path(owner: &str, name: &str) -> String {
    format!("/v1/repos/{owner}/{name}/protected-refs")
}

fn list_refs(port: u16, token: &str, owner: &str, name: &str) -> (u16, String) {
    http(port, "GET", &refs_path(owner, name), Some(token), "")
}

fn protect(port: u16, token: &str, owner: &str, name: &str, r: &str) -> (u16, String) {
    let body = serde_json::json!({ "ref": r }).to_string();
    http(port, "POST", &refs_path(owner, name), Some(token), &body)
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

fn git_ok(token: Option<&str>, args: &[&str]) -> String {
    let out = git(token, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A push that must be refused. Returns what the remote said.
fn git_refused(token: &str, args: &[&str]) -> String {
    let out = git(Some(token), args);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "git {args:?} was accepted: {said}");
    said
}

/// A local repository holding one commit on `main`.
fn local_repo(dir: &str) {
    git_ok(None, &["init", "-q", "-b", "main", dir]);
    commit(dir, "first");
}

/// Commit `text` to `README.md` on the current branch. Returns the new commit.
fn commit(dir: &str, text: &str) -> String {
    std::fs::write(Path::new(dir).join("README.md"), text).unwrap();
    git_ok(None, &["-C", dir, "add", "README.md"]);
    git_ok(None, &["-C", dir, "commit", "-qm", text]);
    git_ok(None, &["-C", dir, "rev-parse", "HEAD"])
}

/// Every ref on the remote, as `git ls-remote` reports it through the edge.
fn remote_refs(token: &str, url: &str) -> String {
    git_ok(Some(token), &["ls-remote", url])
}

fn remote_ref(token: &str, url: &str, name: &str) -> Option<String> {
    remote_refs(token, url).lines().find_map(|l| {
        let (oid, r) = l.split_once('\t')?;
        (r == name).then(|| oid.to_string())
    })
}

/// Reset the local `main` to its parent and commit something else. Pushing that is a force-update.
fn rewrite(dir: &str, text: &str) -> String {
    git_ok(None, &["-C", dir, "reset", "-q", "--hard", "HEAD~1"]);
    commit(dir, text)
}

#[test]
fn the_default_branch_refuses_force_push_and_deletion_without_a_database() {
    let api = start_without_database();
    let token = mint(api.port);
    create(api.port, &token, Some("acme"), "app");
    let url = api.git_url("acme", "app");
    let home = Dir::new("home");
    let d = home.path("work");
    local_repo(&d);
    git_ok(Some(&token), &["-C", &d, "push", "-q", &url, "HEAD:main"]);

    // A fast-forward of the default branch lands.
    let tip = commit(&d, "second");
    git_ok(Some(&token), &["-C", &d, "push", "-q", &url, "HEAD:main"]);
    assert_eq!(
        remote_ref(&token, &url, "refs/heads/main").as_deref(),
        Some(tip.as_str())
    );

    // An unprotected branch can be force-pushed and deleted.
    git_ok(Some(&token), &["-C", &d, "push", "-q", &url, "HEAD:topic"]);
    let forced = rewrite(&d, "rewritten topic");
    git_ok(
        Some(&token),
        &["-C", &d, "push", "-q", "--force", &url, "HEAD:topic"],
    );
    assert_eq!(
        remote_ref(&token, &url, "refs/heads/topic").as_deref(),
        Some(forced.as_str())
    );
    git_ok(Some(&token), &["-C", &d, "push", "-q", &url, ":topic"]);
    assert_eq!(remote_ref(&token, &url, "refs/heads/topic"), None);

    // The default branch refuses a force-push. The remote says why, and main stays where it was.
    let before = remote_refs(&token, &url);
    let said = git_refused(
        &token,
        &["-C", &d, "push", "--force", &url, &format!("{forced}:main")],
    );
    assert!(
        said.contains("refusing to force-update protected ref refs/heads/main"),
        "{said}"
    );
    assert_eq!(remote_refs(&token, &url), before);

    // It refuses deletion too.
    let said = git_refused(&token, &["-C", &d, "push", &url, ":main"]);
    assert!(
        said.contains("refusing to delete protected ref refs/heads/main"),
        "{said}"
    );
    assert_eq!(remote_refs(&token, &url), before);

    // One push that creates a branch, fast-forwards another, and forces main is refused whole. No ref
    // changes, not even the legal ones.
    git_ok(None, &["-C", &d, "checkout", "-q", "-B", "side", &tip]);
    git_ok(Some(&token), &["-C", &d, "push", "-q", &url, "side:side"]);
    let side_tip = commit(&d, "side moves on");
    let before = remote_refs(&token, &url);
    let said = git_refused(
        &token,
        &[
            "-C",
            &d,
            "push",
            "--force",
            &url,
            "side:side",
            "side:fresh",
            &format!("{forced}:main"),
        ],
    );
    assert!(said.contains("refs/heads/main"), "{said}");
    assert_eq!(remote_refs(&token, &url), before);
    assert_ne!(
        remote_ref(&token, &url, "refs/heads/side").as_deref(),
        Some(side_tip.as_str())
    );
    assert_eq!(remote_ref(&token, &url, "refs/heads/fresh"), None);

    // Without a database the default branch is the whole policy. Naming more needs the registry.
    let (status, reply) = list_refs(api.port, &token, "acme", "app");
    assert_eq!(status, 200, "{reply}");
    let doc = json_of(&reply);
    assert_eq!(doc["default_ref"], "refs/heads/main");
    assert_eq!(doc["named_refs"], serde_json::json!([]));
    let (status, reply) = protect(api.port, &token, "acme", "app", "refs/heads/side");
    assert_eq!(status, 501, "{reply}");
}

// ---- tenants, through a real ccsd and the real sf binary ----

fn browser_pairing(port: u16) -> String {
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let body = serde_json::json!({ "public_key": URL_SAFE_NO_PAD.encode(raw) }).to_string();
    let (status, reply) = http(port, "POST", "/v1/pairings", None, &body);
    assert_eq!(status, 201, "{reply}");
    json_of(&reply)["pairing_url"].as_str().unwrap().to_string()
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

/// Claim a fresh pairing through `sf pair`. Returns the session token and the agent's tenant ID.
fn enroll(api: &Api, ccsd: &Ccsd, home: &Dir, tag: &str) -> (String, String) {
    let state = home.0.join(tag).join("session.json");
    sf_ok(&["pair", &browser_pairing(api.port)], &ccsd.socket, &state);
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    let who: serde_json::Value =
        serde_json::from_str(sf_ok(&["whoami"], &ccsd.socket, &state).trim()).unwrap();
    (
        doc["token"].as_str().unwrap().to_string(),
        who["tenant_id"].as_str().unwrap().to_string(),
    )
}

/// The Git handler and the path checks read `x.git` as `x`, so a repository named `x.git` is refused at creation:
/// protected refs and size caps can never be read for `x` instead.
#[test]
fn a_repository_name_ending_in_dot_git_is_refused() {
    let pg = melt_runtime::testpg::start();
    let api = start_with_database(&pg, "dot_git_name");
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let (token, _) = enroll(&api, &ccsd, &home, "a");
    for name in ["x.git", "x.git.git"] {
        let doc = serde_json::json!({ "name": name }).to_string();
        let (status, reply) = http(api.port, "POST", "/v1/repos", Some(&token), &doc);
        assert_eq!(status, 400, "{name}: {reply}");
    }
    // A name that merely contains the suffix is an ordinary repository.
    create(api.port, &token, None, "x.github");
}

#[test]
fn a_tenant_names_more_protected_refs_through_the_api() {
    let pg = melt_runtime::testpg::start();
    let api = start_with_database(&pg, "protected_refs");
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let (token, tenant) = enroll(&api, &ccsd, &home, "a");
    let (other, other_tenant) = enroll(&api, &ccsd, &home, "b");
    create(api.port, &token, None, "app");
    let url = api.git_url(&tenant, "app");
    let d = home.path("work");
    local_repo(&d);
    git_ok(Some(&token), &["-C", &d, "push", "-q", &url, "HEAD:main"]);
    commit(&d, "release one");
    git_ok(
        Some(&token),
        &["-C", &d, "push", "-q", &url, "HEAD:main", "HEAD:release"],
    );

    // The default branch is protected for a tenant too.
    let forced = rewrite(&d, "rewritten");
    let said = git_refused(&token, &["-C", &d, "push", "--force", &url, "HEAD:main"]);
    assert!(said.contains("protected ref refs/heads/main"), "{said}");

    // Before it is named, release is an ordinary branch: a force-push lands.
    git_ok(
        Some(&token),
        &["-C", &d, "push", "-q", "--force", &url, "HEAD:release"],
    );
    assert_eq!(
        remote_ref(&token, &url, "refs/heads/release").as_deref(),
        Some(forced.as_str())
    );

    // The tenant names it. A second call changes nothing.
    let (status, reply) = list_refs(api.port, &token, &tenant, "app");
    assert_eq!(status, 200, "{reply}");
    assert_eq!(json_of(&reply)["named_refs"], serde_json::json!([]));
    let (status, reply) = protect(api.port, &token, &tenant, "app", "refs/heads/release");
    assert_eq!(status, 201, "{reply}");
    let doc = json_of(&reply);
    assert_eq!(doc["default_ref"], "refs/heads/main");
    assert_eq!(doc["named_refs"], serde_json::json!(["refs/heads/release"]));
    let (status, _) = protect(api.port, &token, &tenant, "app", "refs/heads/release");
    assert_eq!(status, 200);
    let (status, reply) = list_refs(api.port, &token, &tenant, "app");
    assert_eq!(status, 200);
    assert_eq!(
        json_of(&reply)["named_refs"],
        serde_json::json!(["refs/heads/release"])
    );

    // Now release refuses force-push and deletion. A fast-forward still lands.
    let before = remote_refs(&token, &url);
    rewrite(&d, "rewritten again");
    let said = git_refused(&token, &["-C", &d, "push", "--force", &url, "HEAD:release"]);
    assert!(
        said.contains("refusing to force-update protected ref refs/heads/release"),
        "{said}"
    );
    let said = git_refused(&token, &["-C", &d, "push", &url, ":release"]);
    assert!(
        said.contains("refusing to delete protected ref refs/heads/release"),
        "{said}"
    );
    assert_eq!(remote_refs(&token, &url), before);
    git_ok(None, &["-C", &d, "reset", "-q", "--hard", &forced]);
    let tip = commit(&d, "release two");
    git_ok(
        Some(&token),
        &["-C", &d, "push", "-q", &url, "HEAD:release"],
    );
    assert_eq!(
        remote_ref(&token, &url, "refs/heads/release").as_deref(),
        Some(tip.as_str())
    );

    // Only full ref names that Git accepts can be named.
    for bad in [
        "release",
        "refs/heads/bad..name",
        "refs/heads/a b",
        "refs/heads/x.lock",
    ] {
        let (status, reply) = protect(api.port, &token, &tenant, "app", bad);
        assert_eq!(status, 400, "{bad}: {reply}");
    }

    // Another tenant cannot read or change the list. It gets the same 404 as a repository that does not exist.
    let (status, hidden) = list_refs(api.port, &other, &tenant, "app");
    assert_eq!(status, 404, "{hidden}");
    let (_, missing) = list_refs(api.port, &other, &tenant, "missing");
    assert_eq!(hidden, missing);
    let (status, hidden) = protect(api.port, &other, &tenant, "app", "refs/heads/x");
    assert_eq!(status, 404, "{hidden}");
    let (_, missing) = protect(api.port, &other, &tenant, "missing", "refs/heads/x");
    assert_eq!(hidden, missing);
    let (status, _) = list_refs(api.port, &other, &other_tenant, "app");
    assert_eq!(status, 404, "the other tenant has no repository named app");
    let (_, reply) = list_refs(api.port, &token, &tenant, "app");
    assert_eq!(
        json_of(&reply)["named_refs"],
        serde_json::json!(["refs/heads/release"])
    );
}
