//! The Stage 3 acceptance scenarios (`docs/engineering-strategy.md`, Stage 3 exit). Each scenario takes a
//! [`Target`]: the base address of one running Platform, the authority its certificate is signed by, its
//! bootstrap token, its database, and where its log is written. The existing scenario tests start their own
//! Platform processes and pass them in. `stage3_acceptance.rs` passes in the `melt deploy` edge over TLS. The
//! same steps run in both places, so a deployed run proves the code the local tests prove.
//!
//! Everything here talks to the Platform the way a client does: HTTP, `sf`, and `git`. A scenario reads the
//! database only to check what the ledger and the registry recorded, never to change what Platform decided.

#![allow(dead_code)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub mod evidence;
pub mod fake_provider;
pub mod journey;
pub mod onboarding;
pub mod redelivery;
pub mod restore;
pub mod tenants;

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use serde_json::Value;

/// The database one Platform uses. The tests connect as the superuser the local Postgres was started with.
#[derive(Clone)]
pub struct Db {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
}

impl Db {
    pub fn options(&self, database: &str) -> ConnectOptions {
        ConnectOptions {
            host: self.host.clone(),
            port: self.port,
            user: self.user.clone(),
            password: Redacted::new(self.password.clone()),
            database: database.into(),
            timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
            statement_timeout: None,
        }
    }

    /// A connection to this Platform's own database.
    pub fn connect(&self) -> Connection {
        Connection::connect(&self.options(&self.database)).unwrap()
    }
}

/// Where one Platform writes its log, so a scenario can assert on what it logged.
#[derive(Clone)]
pub enum Log {
    /// The Platform's output is not captured.
    None,
    /// A pipe the test drains into this buffer.
    Pipe(Arc<Mutex<String>>),
    /// The files the runtime writes, such as a deployed service's container logs, read in order.
    Files(Vec<PathBuf>),
}

impl Log {
    pub fn text(&self) -> String {
        match self {
            Log::None => String::new(),
            Log::Pipe(buffer) => buffer.lock().unwrap().clone(),
            Log::Files(paths) => paths
                .iter()
                .map(|p| std::fs::read_to_string(p).unwrap_or_default())
                .collect(),
        }
    }
}

/// One running Platform, as a client sees it.
#[derive(Clone)]
pub struct Target {
    /// `http://127.0.0.1:port` for a plain server, `https://...` for the TLS edge.
    pub origin: String,
    /// The one private authority a client trusts. Required for `https`, unused for `http`.
    pub ca: Option<PathBuf>,
    /// The bootstrap token (`PLATFORM_TOKEN`), which mints agent tokens.
    pub token: String,
    /// The database, when the Platform has one. A Git-only Platform has none.
    pub db: Option<Db>,
    pub log: Log,
}

/// One HTTP answer.
pub struct Reply {
    pub status: u16,
    /// The response headers in the order the server sent them, without the per-request ones (`date`,
    /// `x-request-id`, `traceparent`), so two answers to one question compare equal.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl Target {
    /// The database this scenario reads. A scenario that needs one panics by name when there is none.
    pub fn db(&self) -> &Db {
        self.db
            .as_ref()
            .expect("this scenario needs the Platform's database, and the target has none")
    }

    /// A URL on this Platform.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    /// The HTTP URL of a Git repository on this Platform.
    pub fn git_url(&self, owner: &str, name: &str) -> String {
        format!("{}/git/{owner}/{name}.git", self.origin)
    }

    /// One HTTP exchange. An https target is checked against `ca` only, and verification is never off. The
    /// answer comes back whatever its status, so a scenario asserts on the refusal it expects.
    pub fn call(
        &self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&Value>,
    ) -> Reply {
        self.try_call(method, path, bearer, body)
            .unwrap_or_else(|e| panic!("{method} {}{path}: {e}", self.origin))
    }

    /// As [`Target::call`], but a transport failure, such as an untrusted certificate, is an `Err`.
    pub fn try_call(
        &self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Reply, String> {
        // No redirects: a credential is never carried to a place the document did not name.
        let mut builder = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(30))
            .redirects(0);
        if let Some(ca) = &self.ca {
            let config = super::trust::client_config(ca).unwrap_or_else(|e| panic!("{e}"));
            builder = builder.tls_config(config);
        }
        let mut req = builder
            .build()
            .request(method, &self.url(path))
            .set("Accept", "application/json");
        if let Some(t) = bearer {
            req = req.set("Authorization", &format!("Bearer {t}"));
        }
        let res = match body {
            Some(b) => req
                .set("Content-Type", "application/json")
                .send_string(&b.to_string()),
            None => req.call(),
        };
        let res = match res {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r,
            Err(e) => return Err(e.to_string()),
        };
        let status = res.status();
        let mut headers = Vec::new();
        for name in res.headers_names() {
            if ["date", "x-request-id", "traceparent"]
                .iter()
                .any(|h| name.eq_ignore_ascii_case(h))
            {
                continue;
            }
            for value in res.all(&name) {
                headers.push((name.clone(), value.to_string()));
            }
        }
        let mut body = Vec::new();
        std::io::Read::read_to_end(&mut res.into_reader(), &mut body).map_err(|e| e.to_string())?;
        Ok(Reply {
            status,
            headers,
            body,
        })
    }

    /// Mint an agent token with `scopes`. The bootstrap token is the only credential that may do this.
    pub fn mint(&self, sub: &str, scopes: &[&str]) -> String {
        let r = self.call(
            "POST",
            "/v1/tokens",
            Some(&self.token),
            Some(&serde_json::json!({ "sub": sub, "scopes": scopes })),
        );
        assert!(
            (200..300).contains(&r.status),
            "mint {sub}: {} {}",
            r.status,
            r.text()
        );
        r.json()["token"].as_str().unwrap().to_string()
    }

    /// Create `owner/name` as an agent holding `token`.
    pub fn create_repo(&self, token: &str, owner: &str, name: &str) {
        let r = self.call(
            "POST",
            "/v1/repos",
            Some(token),
            Some(&serde_json::json!({ "owner": owner, "name": name })),
        );
        assert!(
            (200..300).contains(&r.status),
            "create {owner}/{name}: {} {}",
            r.status,
            r.text()
        );
    }

    /// `git` against this Platform's Git edge, with the agent's token as the bearer header and the trusted
    /// authority named by `http.sslCAInfo`.
    pub fn git(&self, token: Option<&str>, dir: &Path, args: &[&str]) -> Output {
        git_at(self.ca.as_deref(), token, dir, args)
    }

    /// As [`Target::git`], and the command must succeed. Returns its stdout.
    pub fn git_ok(&self, token: Option<&str>, dir: &Path, args: &[&str]) -> String {
        git_ok_at(self.ca.as_deref(), token, dir, args)
    }
}

/// Keep a client's traffic to the local edge off any proxy. The docker_api CI lane sets `HTTP_PROXY` and
/// `HTTPS_PROXY` to an egress proxy the job cannot reach, so every client that talks to loopback must skip it.
pub fn loopback_only(cmd: &mut Command) -> &mut Command {
    for var in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
}

/// `git` in `dir` with an optional bearer token and an optional trusted authority. Verification stays on.
pub fn git_at(ca: Option<&Path>, token: Option<&str>, dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    if let Some(ca) = ca {
        cmd.arg("-c")
            .arg(format!("http.sslCAInfo={}", ca.display()));
    }
    if let Some(t) = token {
        cmd.arg("-c")
            .arg(format!("http.extraHeader=Authorization: Bearer {t}"));
    }
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    loopback_only(&mut cmd).output().unwrap()
}

/// As [`git_at`], and the command must succeed. Returns its stdout.
pub fn git_ok_at(ca: Option<&Path>, token: Option<&str>, dir: &Path, args: &[&str]) -> String {
    let out = git_at(ca, token, dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `sf` from `bin`, with its state file, its CCSD socket, and the trusted authority when the target is https.
/// The CLI reads the authority from `SF_CA_FILE` (`platform/src/trust.rs`).
pub fn sf_command(target: &Target, bin: &Path, socket: &Path, state: &Path) -> Command {
    let mut cmd = Command::new(bin);
    loopback_only(&mut cmd);
    cmd.env("SF_CCSD_SOCKET", socket)
        .env("SF_STATE", state)
        .env_remove("XDG_STATE_HOME")
        .env_remove("SF_CA_FILE")
        .stdin(Stdio::null());
    if let Some(ca) = &target.ca {
        cmd.env("SF_CA_FILE", ca);
    }
    cmd
}

/// Write `text` to `path`, creating its directory first.
pub fn write_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(text.as_bytes()).unwrap();
}

/// Copy the directory tree at `from` into `to`. Used to put a restored data directory where a deployed volume
/// expects it.
pub fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}
