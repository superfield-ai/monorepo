//! Git quotas, end to end (`docs/architecture.md`, "Git quotas"): real Postgres, the real Platform binary, a
//! real `ccsd`, the real `sf` binary, and the real `git` client against throwaway repositories in a temporary
//! directory. Two agents claim from two browsers, so they sit in two tenants.
//!
//! - A push over the repository or tenant size cap is refused with a clear message. The repository's files
//!   are byte for byte as they were.
//! - Once a repository is over its cap, the push is refused at the advertisement, and Git shows the message.
//! - A burst of pushes over the rate cap is refused with 429 and `Retry-After`, before the worker sees it.
//! - The other tenant pushes as before throughout.

mod common;

use common::ccsd::Ccsd;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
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
            "platform-quotas-{tag}-{}-{}",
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
    dir: Dir,
    db: String,
}

impl Api {
    fn git_url(&self, owner: &str, name: &str) -> String {
        format!("http://127.0.0.1:{}/git/{owner}/{name}.git", self.port)
    }

    fn repo_dir(&self, owner: &str, name: &str) -> PathBuf {
        self.dir
            .0
            .join("repos")
            .join(owner)
            .join(format!("{name}.git"))
    }

    fn command(&self, pg: &TestPg, settings: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(
            &*std::env::var("CARGO_BIN_EXE_superfield-platform")
                .unwrap()
                .leak(),
        );
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &self.dir.0)
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env("MELT_DB_HOST", pg.host)
            .env("MELT_DB_PORT", pg.port.to_string())
            .env("MELT_DB_USER", USER)
            .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
            .env("MELT_DB_PASSWORD", &pg.password)
            .env("MELT_DB_NAME", &self.db)
            .env(
                "PLATFORM_DB_TIMEOUT_SECS",
                melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in settings {
            cmd.env(k, v);
        }
        cmd
    }

    /// Stop the server and start it again on the same database and data directory, with new settings.
    fn restart(&mut self, pg: &TestPg, settings: &[(&str, &str)]) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let (child, port) = common::spawn_ready(&mut self.command(pg, settings));
        self.child = child;
        self.port = port;
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_api(pg: &TestPg, db: &str, settings: &[(&str, &str)]) -> Api {
    Connection::connect(&opts(pg, DATABASE))
        .unwrap()
        .batch_execute(&format!("create database {db}"))
        .unwrap();
    let placeholder = Command::new("true").spawn().unwrap();
    let mut api = Api {
        child: placeholder,
        port: 0,
        dir: Dir::new("api"),
        db: db.to_string(),
    };
    let out = api
        .command(pg, &[])
        .arg("seed")
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    api.restart(pg, settings);
    api
}

// ---- HTTP ----

/// One HTTP exchange. Returns the status and the whole response, headers included.
fn http(port: u16, method: &str, path: &str, bearer: Option<&str>, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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
    (status, out)
}

fn header<'a>(reply: &'a str, name: &str) -> Option<&'a str> {
    let head = reply
        .split_once("\r\n\r\n")
        .map(|(h, _)| h)
        .unwrap_or(reply);
    head.split("\r\n").find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn browser_pairing(port: u16) -> String {
    let key = melt_auth::token::generate_signing_key().unwrap();
    let raw = key.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let body = serde_json::json!({ "public_key": URL_SAFE_NO_PAD.encode(raw) }).to_string();
    let (status, reply) = http(port, "POST", "/v1/pairings", None, &body);
    assert_eq!(status, 201, "{reply}");
    let body = reply.split_once("\r\n\r\n").unwrap().1;
    let doc: serde_json::Value = serde_json::from_str(body).unwrap();
    doc["pairing_url"].as_str().unwrap().to_string()
}

fn create(api: &Api, token: &str, name: &str) {
    let body = serde_json::json!({ "name": name }).to_string();
    let (status, reply) = http(api.port, "POST", "/v1/repos", Some(token), &body);
    assert_eq!(status, 201, "{reply}");
}

// ---- agents ----

/// One agent in its own tenant: its own browser pairing, claimed by `sf pair` through CCSD.
struct Agent {
    token: String,
    tenant: String,
}

fn enroll(api: &Api, ccsd: &Ccsd, home: &Dir, tag: &str) -> Agent {
    let state = home.0.join(tag).join("session.json");
    let sf = |args: &[&str]| {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak())
            .args(args)
            .env("SF_CCSD_SOCKET", &ccsd.socket)
            .env("SF_STATE", &state)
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
    };
    sf(&["pair", &browser_pairing(api.port)]);
    let who: serde_json::Value = serde_json::from_str(sf(&["whoami"]).trim()).unwrap();
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    Agent {
        token: doc["token"].as_str().unwrap().to_string(),
        tenant: who["tenant_id"].as_str().unwrap().to_string(),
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

fn git_ok(token: Option<&str>, args: &[&str]) -> String {
    let out = git(token, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A local repository for one remote, with no commits yet.
struct Local {
    dir: PathBuf,
    url: String,
    token: String,
}

impl Local {
    fn new(home: &Dir, tag: &str, url: String, token: &str) -> Local {
        let dir = home.0.join(tag);
        git_ok(None, &["init", "-q", "-b", "main", dir.to_str().unwrap()]);
        Local {
            dir,
            url,
            token: token.to_string(),
        }
    }

    fn path(&self) -> &str {
        self.dir.to_str().unwrap()
    }

    /// Commit a file of `bytes` bytes that do not compress, so the pack is about that large.
    fn commit(&self, name: &str, bytes: usize) {
        let mut data = Vec::with_capacity(bytes + 32);
        let mut block = Sha256::digest(format!("{}/{name}", self.path()).as_bytes());
        while data.len() < bytes {
            data.extend_from_slice(&block);
            block = Sha256::digest(block);
        }
        data.truncate(bytes);
        std::fs::write(self.dir.join(name), data).unwrap();
        git_ok(None, &["-C", self.path(), "add", name]);
        git_ok(None, &["-C", self.path(), "commit", "-qm", name]);
    }

    fn push(&self) -> Output {
        git(
            Some(&self.token),
            &["-C", self.path(), "push", &self.url, "HEAD:main"],
        )
    }

    fn push_ok(&self) {
        let out = self.push();
        assert!(
            out.status.success(),
            "push to {}: {}",
            self.url,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Drop the last local commit, after the remote refused it.
    fn undo(&self) {
        git_ok(
            None,
            &["-C", self.path(), "reset", "-q", "--hard", "HEAD~1"],
        );
    }
}

/// The remote's `main`, or an empty string when it has none.
fn remote_main(token: &str, url: &str) -> String {
    git_ok(Some(token), &["ls-remote", url, "refs/heads/main"])
}

/// Every file in a bare repository with its contents, so two snapshots show any change at all.
fn snapshot(repo: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![repo.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p.strip_prefix(repo).unwrap().to_string_lossy().into_owned();
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

fn assert_refused_unchanged(out: &Output, repo: &Path, before: &BTreeMap<String, Vec<u8>>) {
    assert!(!out.status.success(), "the push was accepted");
    assert_eq!(
        &snapshot(repo),
        before,
        "a refused push changed the repository's files"
    );
}

#[test]
fn a_push_over_the_size_cap_is_refused_and_changes_nothing() {
    let pg = melt_runtime::testpg::start();
    let caps = [
        ("PLATFORM_GIT_REPO_MAX_BYTES", "200000"),
        ("PLATFORM_GIT_TENANT_MAX_BYTES", "280000"),
    ];
    let mut api = start_api(&pg, "quotas_size", &caps);
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let a = enroll(&api, &ccsd, &home, "a");
    let b = enroll(&api, &ccsd, &home, "b");
    create(&api, &a.token, "app");
    create(&api, &b.token, "app");
    let app = Local::new(&home, "a-app", api.git_url(&a.tenant, "app"), &a.token);
    app.commit("first", 100);
    app.push_ok();
    let first = remote_main(&a.token, &app.url);
    let app_dir = api.repo_dir(&a.tenant, "app");

    // A pack bigger than the repository cap is refused as it streams in. Git names the reason, and the
    // repository's files are as they were.
    let before = snapshot(&app_dir);
    app.commit("too-big", 250_000);
    let out = app.push();
    assert_refused_unchanged(&out, &app_dir, &before);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("pack exceeds maximum allowed size"),
        "the refusal does not say why: {stderr}"
    );
    assert_eq!(remote_main(&a.token, &app.url), first);

    // The other tenant is unaffected: it pushes into its own room.
    let theirs = Local::new(&home, "b-app", api.git_url(&b.tenant, "app"), &b.token);
    theirs.commit("big", 50_000);
    theirs.push_ok();

    // A push that fits is accepted.
    app.undo();
    app.commit("fits", 150_000);
    app.push_ok();

    // The tenant cap counts every repository of the tenant. A second repository has its own repository
    // room, but the tenant has less than this push left.
    create(&api, &a.token, "second");
    let second_dir = api.repo_dir(&a.tenant, "second");
    let second = Local::new(
        &home,
        "a-second",
        api.git_url(&a.tenant, "second"),
        &a.token,
    );
    let before = snapshot(&second_dir);
    second.commit("big", 150_000);
    assert_refused_unchanged(&second.push(), &second_dir, &before);
    assert_eq!(remote_main(&a.token, &second.url), "");
    second.undo_all();
    second.commit("small", 1_000);
    second.push_ok();

    // An operator lowers the cap below what the repository holds. A push is now refused at the
    // advertisement, before any pack is sent, and Git shows Platform's message.
    api.restart(
        &pg,
        &[
            ("PLATFORM_GIT_REPO_MAX_BYTES", "100000"),
            ("PLATFORM_GIT_TENANT_MAX_BYTES", "280000"),
        ],
    );
    let app = Local {
        url: api.git_url(&a.tenant, "app"),
        ..app
    };
    let before = snapshot(&app_dir);
    app.commit("tiny", 10);
    let out = app.push();
    assert_refused_unchanged(&out, &app_dir, &before);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("push refused: the size cap is reached")
            && stderr.contains("of 100000 bytes"),
        "Git does not show the size cap message: {stderr}"
    );
    // Fetching still works, and the other tenant still pushes.
    git_ok(
        Some(&a.token),
        &[
            "clone",
            "-q",
            &app.url,
            home.0.join("a-clone").to_str().unwrap(),
        ],
    );
    let theirs = Local {
        url: api.git_url(&b.tenant, "app"),
        ..theirs
    };
    theirs.commit("small", 1_000);
    theirs.push_ok();
}

impl Local {
    /// Forget every local commit, after the remote refused the first one.
    fn undo_all(&self) {
        git_ok(None, &["-C", self.path(), "update-ref", "-d", "HEAD"]);
        git_ok(
            None,
            &["-C", self.path(), "rm", "-q", "-r", "--cached", "."],
        );
    }
}

#[test]
fn a_burst_over_the_push_rate_is_refused_with_retry_after() {
    let pg = melt_runtime::testpg::start();
    let api = start_api(
        &pg,
        "quotas_rate",
        &[
            ("PLATFORM_GIT_PUSH_BURST", "3"),
            ("PLATFORM_GIT_PUSHES_PER_MINUTE", "1"),
        ],
    );
    let ccsd = Ccsd::start();
    let home = Dir::new("home");
    let a = enroll(&api, &ccsd, &home, "a");
    let b = enroll(&api, &ccsd, &home, "b");
    create(&api, &a.token, "app");
    create(&api, &b.token, "app");
    let app = Local::new(&home, "a-app", api.git_url(&a.tenant, "app"), &a.token);
    let app_dir = api.repo_dir(&a.tenant, "app");

    // The burst is three pushes.
    for n in 0..3 {
        app.commit(&format!("c{n}"), 100);
        app.push_ok();
    }
    let last = remote_main(&a.token, &app.url);

    // The fourth push is refused, and the repository is unchanged.
    let before = snapshot(&app_dir);
    app.commit("c3", 100);
    let out = app.push();
    assert_refused_unchanged(&out, &app_dir, &before);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("429"), "{stderr}");
    assert_eq!(remote_main(&a.token, &app.url), last);

    // The refusal carries a retry hint: `Retry-After` in whole seconds, and the same in the body.
    let path = format!("/git/{}/app.git/git-receive-pack", a.tenant);
    let (status, reply) = http(api.port, "POST", &path, Some(&a.token), "");
    assert_eq!(status, 429, "{reply}");
    let secs: u64 = header(&reply, "retry-after")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no Retry-After: {reply}"));
    assert!((1..=60).contains(&secs), "{secs}");
    assert!(
        reply.contains("push refused: the push rate cap is 3 pushes at once and 1 per minute"),
        "{reply}"
    );
    assert_eq!(snapshot(&app_dir), before);

    // Reading is not a push, so the agent still fetches.
    git_ok(
        Some(&a.token),
        &[
            "clone",
            "-q",
            &app.url,
            home.0.join("a-clone").to_str().unwrap(),
        ],
    );

    // The other tenant has its own budget.
    let theirs = Local::new(&home, "b-app", api.git_url(&b.tenant, "app"), &b.token);
    for n in 0..3 {
        theirs.commit(&format!("c{n}"), 100);
        theirs.push_ok();
    }
}
