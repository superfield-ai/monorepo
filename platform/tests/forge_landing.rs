//! The hosted forge's landing path, end to end: a push, a ticket, the queue, the CI run, the receipt and the landing
//! (`platform/docs/architecture.md`, "Protected refs", "CI runs and flowd receipts" and "A landing that was cut off";
//! `docs/prototypes/forge-prototype-plan.md`, sections 4.5 and 4.9; feature `platform-forge-landing-path-tests`).
//!
//! Real here: Postgres, the shipped Platform binary with its worker, its dispatcher and its queue thread, the `git`
//! client, and ctl's own `forgectl`, `forgectl-hosted-plan` and `flowd_platform_executor`. Platform links no ctl crate,
//! so these tests build ctl's programs and start them as processes. Each command goes through the public API or
//! through `git push`. Trunk is read with `git rev-parse` in the bare repository.
//!
//! What stands in, and what these tests therefore do not prove. The evidence is advisory.
//!
//! - flowd is `ctl/crates/hosted-plan/examples/landing_test_flowd.rs`: flowd's real engine, sessions, signer and
//!   transport. Its steps run as plain local processes, and it is told its install profile. Nothing here proves a
//!   protected flowd install, a container around a step, or that a step cannot reach the host.
//! - The receipt key's seed is known to the test, so the test can sign one honest but old receipt.
//! - An operator's hand on the server is played by `git update-ref` in the bare repository (trunk moved by someone
//!   else), and by a lock file on trunk (the second half of a landing fails).
//! - [`Front`] forwards bytes only. It gives the plan's checkout one address across Platform restarts.

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use superfield_platform::ci_receipt::TrustedKeys;
use superfield_platform::forge::ci::{ManifestDigest, ProtectedGreen, RunRef, StoredGreen};
use superfield_platform::forge::queue::{Candidate, MergeEngine, SharpEngine};
use superfield_platform::forge::workflows::{ResolvedWorkflow, WorkflowDigest};
use superfield_platform::forge::{ForgeError, ProjectRef, RepoRef, ReposRoot};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const POLICY: &str = "ci-policy/1";
const INSTALLATION: &str = "inst-landing-test";
/// flowd's receipt key, and an installation's key that signed nothing here.
const SEED: [u8; 32] = [21u8; 32];
const STRANGER_SEED: [u8; 32] = [22u8; 32];
const KEY_ID: &str = "rk-00000000000000cc";
const STRANGER_KEY_ID: &str = "rk-00000000000000dd";
/// The queue thread looks at a line every 30 seconds, so a wait covers several looks.
const LONG: Duration = Duration::from_secs(180);
const TRUNK: &str = "refs/heads/main";
const NO_GREEN: &str = "forge_no_protected_green";
const MOVED: &str = "trunk is not where the candidate began, so compose the candidate again";
const NOT_GREEN: &str = "no run of this project with this id is green by a receipt";

// ---- Scratch and processes ----

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let target = std::env::current_exe().unwrap();
        let target = target.ancestors().nth(3).unwrap().join("tmp");
        let dir = target.join(format!("fl-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A child that dies with its owner.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The Platform API and its worker process. A worker whose API was killed lives on until its connection times out, about
/// a minute, and its dispatcher works on with the settings it was started with. So both are stopped here, and a Platform
/// that is started again is alone.
struct Platform(Child);

impl Drop for Platform {
    fn drop(&mut self) {
        let mut workers: Vec<i32> = Vec::new();
        for task in std::fs::read_dir(format!("/proc/{}/task", self.0.id()))
            .into_iter()
            .flatten()
            .flatten()
        {
            let children = std::fs::read_to_string(task.path().join("children"));
            let children = children.unwrap_or_default();
            workers.extend(
                children
                    .split_whitespace()
                    .filter_map(|p| p.parse::<i32>().ok()),
            );
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
        for worker in &workers {
            // SAFETY: kill only sends a signal. The process was this API's own child a moment ago.
            unsafe { libc::kill(*worker, libc::SIGKILL) };
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while workers.iter().any(|w| running(*w)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Whether the process still runs. A dead one that nobody has reaped yet does not.
fn running(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| !matches!(s.rsplit(") ").next(), Some(rest) if rest.starts_with('Z')))
}

/// ctl's programs, built from this tree.
struct Programs {
    forgectl: PathBuf,
    plan: PathBuf,
    executor: PathBuf,
    flowd: PathBuf,
}

fn programs() -> &'static Programs {
    static BUILT: OnceLock<Programs> = OnceLock::new();
    BUILT.get_or_init(|| {
        let out = Command::new(env!("CARGO"))
            .args(["build", "-q", "--message-format=json"])
            .args(["-p", "forgectl", "--bin", "forgectl"])
            .args(["-p", "forge-ci", "--bin", "flowd_platform_executor"])
            .args(["-p", "forge-hosted-plan", "--bin", "forgectl-hosted-plan"])
            .args(["--example", "landing_test_flowd"])
            .current_dir(std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for ctl's programs");
        assert!(out.status.success(), "cargo build of ctl's programs failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let built: Vec<PathBuf> = stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|m| m["executable"].as_str().map(PathBuf::from))
            .collect();
        let named = |name: &str| {
            let found = built.iter().find(|p| p.file_name().unwrap() == name);
            found
                .unwrap_or_else(|| panic!("cargo reported no {name}"))
                .clone()
        };
        Programs {
            forgectl: named("forgectl"),
            plan: named("forgectl-hosted-plan"),
            executor: named("flowd_platform_executor"),
            flowd: named("landing_test_flowd"),
        }
    })
}

/// A ctl program with a home of its own. Nothing of the operator's can reach it.
fn ctl_command(program: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"))
        .env("TMPDIR", home.join("tmp"));
    cmd
}

fn make_home(home: &Path) {
    std::fs::create_dir_all(home.join("tmp")).unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[user]\n\tname = queue\n\temail = queue@example.invalid\n",
    )
    .unwrap();
}

/// Start `cmd` and wait for the line of its output that holds `mark`. Answers the word after it. The output that
/// `on_stderr` does not select goes to `log`, and everything read is appended there too.
fn start_until(cmd: &mut Command, log: &Path, mark: &str, on_stderr: bool) -> (Proc, String) {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    if on_stderr {
        cmd.stderr(Stdio::piped()).stdout(file);
    } else {
        cmd.stdout(Stdio::piped()).stderr(file);
    }
    let mut child = cmd.spawn().unwrap();
    let pipe: Box<dyn std::io::Read + Send> = if on_stderr {
        Box::new(child.stderr.take().unwrap())
    } else {
        Box::new(child.stdout.take().unwrap())
    };
    let child = Proc(child);
    let (tx, rx) = std::sync::mpsc::channel();
    let (mark, copy) = (mark.to_string(), log.to_path_buf());
    // It keeps reading after the line, so a later write never meets a closed pipe.
    std::thread::spawn(move || {
        use std::io::Write;
        let mut copy = std::fs::OpenOptions::new().append(true).open(copy).unwrap();
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            let _ = writeln!(copy, "{line}");
            if let Some((_, rest)) = line.split_once(&mark) {
                let word = rest.split([',', ' ']).next().unwrap_or("").to_string();
                let _ = tx.send(word);
            }
        }
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(word) => (child, word),
        Err(_) => panic!(
            "{} sent no ready line: {}",
            log.display(),
            std::fs::read_to_string(log).unwrap_or_default()
        ),
    }
}

/// One loopback address for a Platform that is started again on another port. A connection made while Platform is down
/// waits for it.
struct Front {
    address: String,
    to: Arc<(Mutex<Option<u16>>, Condvar)>,
}

impl Front {
    fn start() -> Front {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let to: Arc<(Mutex<Option<u16>>, Condvar)> = Arc::default();
        let shared = to.clone();
        std::thread::spawn(move || {
            for from in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || {
                    let guard = shared.0.lock().unwrap();
                    let (port, _) = shared
                        .1
                        .wait_timeout_while(guard, Duration::from_secs(30), |p| p.is_none())
                        .unwrap();
                    let Some(port) = *port else { return };
                    if let Ok(there) = TcpStream::connect(("127.0.0.1", port)) {
                        pump(from, there);
                    }
                });
            }
        });
        Front { address, to }
    }

    fn point(&self, port: Option<u16>) {
        *self.to.0.lock().unwrap() = port;
        self.to.1.notify_all();
    }
}

fn pump(a: TcpStream, b: TcpStream) {
    let (mut from, mut to) = (a.try_clone().unwrap(), b.try_clone().unwrap());
    let back = std::thread::spawn(move || {
        let (mut from, mut to) = (b, a);
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut from, &mut to);
    let _ = to.shutdown(std::net::Shutdown::Write);
    let _ = back.join();
}

// ---- Keys and receipts, signed the way flowd signs them ----

fn public_key_hex(seed: &[u8; 32]) -> String {
    let pair = Ed25519KeyPair::from_seed_unchecked(seed).unwrap();
    hex::encode(pair.public_key().as_ref())
}

fn trusted_keys() -> String {
    format!("{KEY_ID}:{}", public_key_hex(&SEED))
}

/// RFC 8785 canonical JSON for what a receipt holds, written apart from Platform's verifier and from flowd's signer.
fn jcs(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let sorted: BTreeMap<&String, &Value> = m.iter().collect();
            let parts: Vec<String> = sorted
                .iter()
                .map(|(k, v)| format!("{}:{}", serde_json::to_string(k).unwrap(), jcs(v)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(jcs).collect::<Vec<_>>().join(",")),
        other => serde_json::to_string(other).unwrap(),
    }
}

fn sign(payload: &Value) -> Value {
    let pair = Ed25519KeyPair::from_seed_unchecked(&SEED).unwrap();
    let mut msg = b"flowd.execution-receipt.v2\0".to_vec();
    msg.extend_from_slice(jcs(payload).as_bytes());
    json!({ "payload": payload, "signature": hex::encode(pair.sign(&msg).as_ref()) })
}

fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

// ---- HTTP, git and agents ----

#[derive(Debug)]
struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }

    #[track_caller]
    fn ok(self, status: u16) -> Value {
        assert_eq!(self.status, status, "{}", self.body);
        self.json()
    }
}

fn call(url: &str, method: &str, bearer: &str, key: Option<&str>, body: Option<&Value>) -> Reply {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build();
    let mut req = agent
        .request(method, url)
        .set("Accept", "application/json")
        .set("Authorization", &format!("Bearer {bearer}"));
    if let Some(k) = key {
        req = req.set("Idempotency-Key", k);
    }
    let res = match body {
        Some(b) => req
            .set("Content-Type", "application/json")
            .send_string(&b.to_string()),
        None => req.call(),
    };
    let res = match res {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {url}: {e}"),
    };
    Reply {
        status: res.status(),
        body: res.into_string().unwrap_or_default(),
    }
}

fn git(token: Option<&str>, dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    if let Some(t) = token {
        cmd.arg("-c")
            .arg(format!("http.extraHeader=Authorization: Bearer {t}"));
    }
    cmd.arg("-C")
        .arg(dir)
        .args(["-c", "user.email=test@example.com", "-c", "user.name=Test"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[track_caller]
fn git_ok(token: Option<&str>, dir: &Path, args: &[&str]) -> String {
    let out = git(token, dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn wait_for<T>(what: &str, mut look: impl FnMut() -> Result<T, String>) -> T {
    let deadline = Instant::now() + LONG;
    loop {
        let last = match look() {
            Ok(found) => return found,
            Err(last) => last,
        };
        assert!(
            Instant::now() < deadline,
            "waited too long for {what}: {last}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---- One Platform ----

struct Host {
    /// `None` only while Platform is being started again.
    platform: Option<Platform>,
    front: Front,
    origin: String,
    db: Connection,
    db_name: String,
    executor: String,
    keys: String,
    forge: Option<Value>,
    token: String,
    /// The cookie of the paired browser.
    cookie: String,
    tenant: String,
    project: String,
    /// The agent's clone.
    clone: PathBuf,
    /// The Superfield remote's bare repository.
    bare: PathBuf,
    dir: Dir,
    pg: TestPg,
}

impl Host {
    /// A Platform with the forge off, one agent, and its project whose repository `app` holds the commit `files` make.
    fn start(tag: &str, files: &[(&str, &str)]) -> Host {
        let pg = melt_runtime::testpg::start();
        let dir = Dir::new(tag);
        let db_name = format!("landing_{tag}");
        let opts = |db: &str| ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: USER.into(),
            password: Redacted::new(pg.password.clone()),
            database: db.into(),
            timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
            statement_timeout: None,
        };
        Connection::connect(&opts(DATABASE))
            .unwrap()
            .batch_execute(&format!("create database {db_name}"))
            .unwrap();
        let prices = dir.0.join("prices.json");
        std::fs::write(
            &prices,
            r#"{"version": 1, "currency": "USD", "prices": [
                {"service": "audit", "unit": "run", "unit_price_minor": 5},
                {"service": "ci", "unit": "run", "unit_price_minor": 10},
                {"service": "task", "unit": "run", "unit_price_minor": 15},
                {"service": "deployment", "unit": "deploy", "unit_price_minor": 20}]}"#,
        )
        .unwrap();
        let mut host = Host {
            platform: None,
            front: Front::start(),
            origin: String::new(),
            db: Connection::connect(&opts(&db_name)).unwrap(),
            db_name,
            // Nothing is dispatched before the forge is on.
            executor: "http://127.0.0.1:9".into(),
            keys: trusted_keys(),
            forge: None,
            token: String::new(),
            cookie: String::new(),
            tenant: String::new(),
            project: String::new(),
            clone: dir.0.join("clone"),
            bare: PathBuf::new(),
            dir,
            pg,
        };
        for args in [
            vec!["seed"],
            vec!["prices", "load", prices.to_str().unwrap()],
        ] {
            let out = host.command().args(&args).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {err}");
        }
        host.restart();
        host.join();
        host.first_commit(files);
        host
    }

    fn command(&self) -> Command {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.0.join("platform.log"))
            .unwrap();
        let mut cmd = Command::new(common::defeat::shipped());
        cmd.env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", self.dir.0.join("data"))
            .env_remove("PLATFORM_PUBLIC_ORIGIN")
            .env_remove("PLATFORM_FORGE_CONFIG")
            .env("MELT_DB_HOST", self.pg.host)
            .env("MELT_DB_PORT", self.pg.port.to_string())
            .env("MELT_DB_USER", USER)
            .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
            .env("MELT_DB_PASSWORD", &self.pg.password)
            .env("MELT_DB_NAME", &self.db_name)
            .env(
                "PLATFORM_DB_TIMEOUT_SECS",
                melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
            )
            .env("PLATFORM_EXECUTOR_URL", &self.executor)
            .env("PLATFORM_EXECUTOR_TIMEOUT_SECS", "10")
            .env("PLATFORM_DISPATCH_CLAIM_TTL_SECS", "15")
            // Platform's own dispatcher takes every step.
            .env("PLATFORM_DISPATCH_INTERVAL_SECS", "1")
            .env("PLATFORM_CI_RECEIPT_KEYS", &self.keys)
            .stderr(log);
        if let Some(forge) = &self.forge {
            let file = self.dir.0.join("forge.json");
            std::fs::write(&file, forge.to_string()).unwrap();
            cmd.env("PLATFORM_FORGE_CONFIG", file);
        }
        cmd
    }

    /// Start Platform, or start it again with the settings as they are now.
    fn restart(&mut self) {
        self.front.point(None);
        self.platform = None;
        let (child, port) = common::spawn_ready(&mut self.command());
        self.platform = Some(Platform(child));
        self.origin = format!("http://127.0.0.1:{port}");
        self.front.point(Some(port));
    }

    /// Pair a browser, claim its agent, and prepay for its runs.
    fn join(&mut self) {
        let browser = common::browser::Browser::new();
        let (address, _) = browser.pair(&self.origin);
        self.token = common::recovery::claim(&self.origin, &address).token;
        self.cookie = browser
            .prove(&self.origin)
            .unwrap_or_else(|r| panic!("{}", r.body));
        let me = self.get("/v1/me").ok(200);
        self.tenant = me["tenant_id"].as_str().unwrap().to_string();
        let payment = uuid::Uuid::new_v4().to_string();
        self.db
            .query(
                "insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor,
                    provider, provider_session)
                 values ($1::uuid, $2, 'USD', 0, 10000, 10000, 'mock', gen_random_uuid()::text)",
                &[Some(&payment), Some(&self.tenant)],
            )
            .unwrap();
        self.db
            .query(
                "insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
                 values ($1, 'USD', 10000, 'payment', $2::uuid, gen_random_uuid()::text)",
                &[Some(&self.tenant), Some(&payment)],
            )
            .unwrap();
    }

    fn first_commit(&mut self, files: &[(&str, &str)]) {
        let project = self
            .post("/v1/projects", &json!({ "name": "app-project" }))
            .ok(201);
        self.project = project["project_id"].as_str().unwrap().to_string();
        let repo = json!({ "name": "app" });
        self.post("/v1/repos", &repo).ok(201);
        let at = format!("/v1/projects/{}", self.project);
        self.post(&format!("{at}/repos"), &json!({ "repository": "app" }))
            .ok(200);
        self.post(
            &format!("{at}/services/ci/enable"),
            &json!({ "service": "ci" }),
        )
        .ok(200);
        self.bare = self
            .dir
            .0
            .join("data/repos")
            .join(&self.tenant)
            .join("app.git");
        std::fs::create_dir_all(&self.clone).unwrap();
        git_ok(None, &self.clone, &["init", "-q", "-b", "main"]);
        self.commit(files);
        // An empty repository begins with a push of its trunk.
        self.push("HEAD:refs/heads/main").unwrap();
    }

    fn get(&self, path: &str) -> Reply {
        call(
            &format!("{}{path}", self.origin),
            "GET",
            &self.token,
            None,
            None,
        )
    }

    /// A command under a new idempotency key.
    fn post(&self, path: &str, body: &Value) -> Reply {
        self.post_as(path, body, &uuid::Uuid::new_v4().to_string())
    }

    fn post_as(&self, path: &str, body: &Value, key: &str) -> Reply {
        let url = format!("{}{path}", self.origin);
        call(&url, "POST", &self.token, Some(key), Some(body))
    }

    /// A path of the project.
    fn at(&self, path: &str) -> String {
        format!("/v1/projects/{}/{path}", self.project)
    }

    /// Commit `files` on the branch the clone stands on.
    fn commit(&self, files: &[(&str, &str)]) -> String {
        for (name, text) in files {
            let file = self.clone.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        git_ok(None, &self.clone, &["add", "-A"]);
        git_ok(None, &self.clone, &["commit", "-qm", files[0].0]);
        git_ok(None, &self.clone, &["rev-parse", "HEAD"])
    }

    /// `git push` of `refspecs` by the agent. `Err` holds what git said.
    fn push_all(&self, refspecs: &[&str]) -> Result<(), String> {
        let url = format!("{}/git/{}/app.git", self.origin, self.tenant);
        let mut args = vec!["push", "-q", url.as_str()];
        args.extend(refspecs);
        let out = git(Some(&self.token), &self.clone, &args);
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned())
        }
    }

    fn push(&self, refspec: &str) -> Result<(), String> {
        self.push_all(&[refspec])
    }

    /// The Superfield remote's trunk.
    fn trunk(&self) -> String {
        git_ok(None, &self.bare, &["rev-parse", TRUNK])
    }

    fn refs(&self) -> String {
        git_ok(None, &self.bare, &["for-each-ref"])
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for name in [
                "platform.log",
                "plan.log",
                "executor.log",
                "flowd/flowd.log",
            ] {
                let text = std::fs::read_to_string(self.dir.0.join(name)).unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                let tail = lines[lines.len().saturating_sub(25)..].join("\n");
                eprintln!("---- {name}\n{tail}");
            }
        }
    }
}

// ---- The whole forge ----

/// A candidate, as `queue.candidate` answers it to the agent.
#[derive(Debug, Clone)]
struct Composed {
    oid: String,
    /// The trunk it was composed on.
    on: String,
}

struct Forge {
    // Fields drop in this order: the plan service, the adapter and flowd before Platform's scratch and database.
    _plan: Proc,
    _executor: Proc,
    _flowd: Proc,
    host: Host,
    /// The plan service's checkout.
    checkout: PathBuf,
    /// The version of the workflow whose green lands a candidate.
    landing: String,
    /// While this file is there, the landing workflow's check passes.
    checks_pass: PathBuf,
}

impl std::ops::Deref for Forge {
    type Target = Host;
    fn deref(&self) -> &Host {
        &self.host
    }
}

/// A flow file of one step, and its version.
fn flow(name: &str, command: &str) -> (String, String) {
    let text = format!(
        "name: {name}\nsteps:\n  - id: {name}\n    run: {}\n",
        serde_json::to_string(command).unwrap()
    );
    let version = sha256(text.as_bytes());
    (text, version)
}

impl Forge {
    /// The forge on for one project, whose flowd has `profile`. The landing workflow is registered.
    fn start(tag: &str, profile: &str) -> Forge {
        let programs = programs();
        let (gate, gate_version) = flow("gate", "test -f README.md");
        let host = Host::start(
            tag,
            &[("README.md", "one\n"), (".forgectl/gate.yaml", &gate)],
        );
        let root = host.dir.0.clone();
        let checks_pass = root.join("checks-pass");
        let (landing_file, landing) = flow(
            "landing",
            &format!("test -f README.md && test -e {}", checks_pass.display()),
        );
        let home = root.join("home");
        make_home(&home);

        let flowd_dir = root.join("flowd");
        std::fs::create_dir_all(&flowd_dir).unwrap();
        std::fs::write(flowd_dir.join("seed"), SEED).unwrap();
        // An operator registers the project, and lets the plan service register workflows and read attempts.
        let policy = format!(
            "projects:\n  - project_id: {id}\n    repository: {repo}\n    protected_destination: {TRUNK}\n    \
             gate_flow: {{name: gate, path: .forgectl/gate.yaml, digest: \"{gate_version}\"}}\n    \
             image: ci@sha256:{image}\n    builder_image: docker:27\n    policy_version: {POLICY}\n    \
             trusted_executors:\n      - key_id: {KEY_ID}\n        public_key: \"{public}\"\n\
             workflow_registration:\n  - project_id: {id}\n    sessions: [plan]\n\
             attempt_readers:\n  - project_id: {id}\n    sessions: [plan]\n",
            id = host.project,
            repo = host.bare.display(),
            image = "1".repeat(64),
            public = public_key_hex(&SEED),
        );
        std::fs::write(flowd_dir.join("policy.yaml"), policy).unwrap();
        let (flowd, endpoint) = start_until(
            ctl_command(&programs.flowd, &home)
                .arg("--dir")
                .arg(&flowd_dir)
                .arg("--policy")
                .arg(flowd_dir.join("policy.yaml"))
                .arg("--seed-file")
                .arg(flowd_dir.join("seed"))
                .args(["--key-id", KEY_ID, "--profile", profile])
                .args(["--project", &host.project])
                // It ends when this pipe closes.
                .stdin(Stdio::piped()),
            &flowd_dir.join("flowd.log"),
            "ready ",
            false,
        );
        let (executor, executor_address) = start_until(
            ctl_command(&programs.executor, &home)
                .env("FLOWD_ENDPOINT", &endpoint)
                .env("FLOWD_INSTALLATION", INSTALLATION)
                .env("FLOWD_TRUST_FILE", flowd_dir.join("ca.crt"))
                .env("FLOWD_CREDENTIAL_FILE", flowd_dir.join("executor.token"))
                .env("FLOWD_TLS_DOMAIN", "localhost")
                .args(["--listen", "127.0.0.1:0", "--state-dir"])
                .arg(root.join("executor"))
                .stdin(Stdio::null()),
            &root.join("executor.log"),
            "listening on ",
            true,
        );

        // The plan service's checkout reads and writes the Superfield remote as the agent, over HTTP.
        let checkout = root.join("checkout");
        let remote = format!("http://{}/git/{}/app.git", host.front.address, host.tenant);
        let header = format!("http.extraHeader=Authorization: Bearer {}", host.token);
        git_ok(
            None,
            &root,
            &[
                "clone",
                "-q",
                "-o",
                "superfield",
                "-c",
                &header,
                &remote,
                checkout.to_str().unwrap(),
            ],
        );
        let store = root.join("store.plan");
        let made = ctl_command(&programs.forgectl, &home)
            .current_dir(&checkout)
            .arg("--db")
            .arg(&store)
            .args(["add-group", "tickets", "--name", "Tickets"])
            .args(["--goal", "The tickets of this project"])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let secret = root.join("plan-secret");
        std::fs::write(&secret, uuid::Uuid::new_v4().simple().to_string().repeat(2)).unwrap();
        std::fs::set_permissions(&secret, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let mut plan = ctl_command(&programs.plan, &home);
        plan.env("FLOWD_SOCKET", flowd_dir.join("gate.sock"))
            .args(["--listen", "127.0.0.1:0", "--project", &host.project])
            .arg("--repo")
            .arg(&checkout)
            .arg("--db")
            .arg(&store)
            .arg("--credential-file")
            .arg(&secret)
            .args(["--share-records", "--remote", "superfield"])
            .args(["--flowd", &endpoint, "--flowd-installation", INSTALLATION])
            .args(["--flowd-tls-domain", "localhost", "--flowd-trust"])
            .arg(flowd_dir.join("ca.crt"))
            .arg("--flowd-credential")
            .arg(flowd_dir.join("plan.token"))
            .args(["--landing-workflow", &landing])
            .args(["--landing-receipt-keys", &trusted_keys()])
            .stdin(Stdio::null());
        if profile != "protected" {
            // ctl has a setting of its own for the same receipt, and a landing needs both.
            plan.args(["--prototype-only-landing-unprotected-key", KEY_ID]);
        }
        let (plan, plan_address) =
            start_until(&mut plan, &root.join("plan.log"), "listening on ", true);

        let mut forge = Forge {
            _plan: plan,
            _executor: executor,
            _flowd: flowd,
            host,
            checkout,
            landing: landing.clone(),
            checks_pass,
        };
        forge.host.executor = format!("http://{executor_address}");
        forge.host.forge = Some(json!({ "projects": [{
            "project": forge.host.project,
            "repository": "app",
            "plan": format!("http://{plan_address}"),
            "plan_credential_file": secret,
            "landing_workflow": landing,
            "one_run": true,
            "runs_queue": true,
        }] }));
        forge.host.restart();
        assert_eq!(forge.register("landing", &landing_file), landing);
        forge
    }

    /// Register a workflow through the API. Answers its version.
    fn register(&self, name: &str, file: &str) -> String {
        let path = format!(".forgectl/{name}.yaml");
        let body = json!({ "name": name, "path": path, "file": file });
        let said = self.post(&self.at("workflows"), &body).ok(201);
        let listed = self.get(&self.at("workflows")).ok(200);
        let version = sha256(file.as_bytes());
        assert!(listed.to_string().contains(&version), "{said} {listed}");
        version
    }

    fn let_checks_pass(&self, pass: bool) {
        if pass {
            std::fs::write(&self.checks_pass, "").unwrap();
        } else {
            std::fs::remove_file(&self.checks_pass).unwrap();
        }
    }

    /// A ticket in the line, as [`Forge::enter`], with its criterion ticked. Answers its head.
    fn ticket(&self, name: &str, base: &str, file: &str) -> String {
        let head = self.enter(name, base, file);
        self.tick(name);
        head
    }

    /// Commit `file` on a branch cut from `base`, push it, open a ticket for it and enter the queue. Answers its head.
    fn enter(&self, name: &str, base: &str, file: &str) -> String {
        let branch = format!("ticket/{name}");
        git_ok(None, &self.clone, &["checkout", "-q", "-B", &branch, base]);
        let head = self.commit(&[(file, name)]);
        self.push(&format!("HEAD:refs/heads/{branch}")).unwrap();
        let open = json!({ "ticket": name, "branch": branch, "fields": {
            "problem": format!("the work of {name}"), "criteria": format!("{file} is on trunk") } });
        self.post(&self.at("tickets"), &open).ok(201);
        let enter = json!({ "ticket": name, "head_oid": head });
        self.post(&self.at("queue"), &enter).ok(200);
        head
    }

    /// Tick every criterion of `ticket`. The plan takes no candidate of a ticket with an open one.
    fn tick(&self, ticket: &str) {
        loop {
            let said = self.get(&self.at(&format!("tickets/{ticket}"))).ok(200);
            let said = &said["ticket"];
            let criteria = said["criteria"].as_array().unwrap();
            assert!(!criteria.is_empty(), "{said}");
            let Some(open) = criteria.iter().find(|c| c["done"] == false) else {
                return;
            };
            self.post(
                &self.at(&format!("tickets/{ticket}/criteria/complete")),
                &json!({ "revision": said["revision"], "group": open["group"], "item": open["item"],
                    "evidence": "the landing workflow is green" }),
            )
            .ok(200);
        }
    }

    /// Wait until the queue composed `ticket` on the trunk `on`.
    fn composed(&self, ticket: &str, on: &str) -> Composed {
        wait_for(&format!("the candidate of {ticket}"), || {
            let said = self
                .get(&self.at(&format!("queue/candidates/{ticket}")))
                .ok(200);
            let c = &said["candidate"];
            match (c["candidate_oid"].as_str(), c["trunk_oid"].as_str()) {
                (Some(oid), Some(trunk)) if trunk == on && c["stale"] != true => Ok(Composed {
                    oid: oid.to_string(),
                    on: trunk.to_string(),
                }),
                _ => Err(said.to_string()),
            }
        })
    }

    /// Wait for the end of the run the queue filed for `candidate`. Answers the run and its status.
    fn queue_run(&self, ticket: &str, candidate: &Composed) -> (String, String) {
        wait_for(&format!("the queue's run of {ticket}"), || {
            let said = self
                .get(&self.at(&format!("queue/candidates/{ticket}")))
                .ok(200);
            assert_eq!(said["candidate"]["candidate_oid"], candidate.oid.as_str());
            let run = &said["candidate"]["runs"][0];
            match (run["request_id"].as_str(), run["status"].as_str()) {
                (Some(id), Some(status @ ("succeeded" | "failed"))) => {
                    Ok((id.to_string(), status.to_string()))
                }
                _ => Err(said.to_string()),
            }
        })
    }

    /// The queue's run of `candidate`, which has to be green.
    fn green(&self, ticket: &str, candidate: &Composed) -> String {
        let (run, status) = self.queue_run(ticket, candidate);
        assert_eq!(
            status,
            "succeeded",
            "{}",
            self.get(&format!("/v1/requests/{run}")).body
        );
        run
    }

    /// File a run as the agent, wait for its end, and answer it with its document.
    fn run(&self, commit: &str, workflow: &str) -> (String, Value) {
        let body = json!({ "repository": "app", "commit_sha": commit, "operation": "test",
            "workflow_version": workflow });
        let filed = self.post("/v1/ci/runs", &body).ok(201);
        let id = filed["request_id"].as_str().unwrap().to_string();
        let doc = wait_for("the agent's run", || {
            let doc = self.get(&format!("/v1/requests/{id}")).ok(200);
            match doc["status"].as_str() {
                Some("succeeded" | "failed" | "cancelled") => Ok(doc),
                _ => Err(doc.to_string()),
            }
        });
        assert_eq!(doc["source"]["commit_sha"], commit, "{doc}");
        (id, doc)
    }

    fn land_as(&self, ticket: &str, candidate: &str, run: &str, key: &str) -> Reply {
        self.post_as(
            &self.at(&format!("queue/{ticket}/land")),
            &json!({ "candidate_oid": candidate, "request_id": run }),
            key,
        )
    }

    fn land(&self, ticket: &str, candidate: &str, run: &str) -> Reply {
        self.land_as(ticket, candidate, run, &uuid::Uuid::new_v4().to_string())
    }

    fn finish(&self, ticket: &str, candidate: &str) -> Reply {
        let path = self.at(&format!("queue/{ticket}/finish-landing"));
        self.post(&path, &json!({ "candidate_oid": candidate }))
    }

    /// The trunk of the plan service's checkout.
    fn plan_trunk(&self) -> String {
        git_ok(None, &self.checkout, &["rev-parse", TRUNK])
    }

    fn landings(&self) -> Vec<Value> {
        let said = self.get(&self.at("queue/landings")).ok(200);
        said["landings"].as_array().unwrap().clone()
    }

    /// Run `attempt`, and hold it to one named refusal that moves neither trunk and records no landing.
    #[track_caller]
    fn refused(&self, attempt: impl FnOnce() -> Reply, status: u16, error: &str, why: &str) {
        let before = (self.trunk(), self.plan_trunk(), self.landings());
        let reply = attempt();
        let said = reply.json();
        assert_eq!(
            (
                reply.status,
                said["error"].as_str(),
                said["detail"].as_str()
            ),
            (status, Some(error), Some(why).filter(|w| !w.is_empty())),
            "{said}"
        );
        assert_eq!((self.trunk(), self.plan_trunk(), self.landings()), before);
    }

    /// The stored receipt of `run`, with its digest and its age mark.
    fn stored(&mut self, run: &str) -> (Value, String, String) {
        let found = self
            .host
            .db
            .query(
                "select receipt::text, receipt_digest, receipt_created_at::text from ci_receipts
                 where request_id = $1::uuid",
                &[Some(run)],
            )
            .unwrap();
        let text = |i: usize| found.rows[0][i].clone().unwrap();
        (serde_json::from_str(&text(0)).unwrap(), text(1), text(2))
    }

    /// Put another receipt in the place of the stored one of `run`.
    fn store(&mut self, run: &str, receipt: &Value, digest: &str, created_at: &str) {
        self.host
            .db
            .query(
                "update ci_receipts set receipt = $2::jsonb, receipt_digest = $3, receipt_created_at = $4::bigint
                 where request_id = $1::uuid",
                &[
                    Some(run),
                    Some(&receipt.to_string()),
                    Some(digest),
                    Some(created_at),
                ],
            )
            .unwrap();
    }

    fn project_ref(&self) -> ProjectRef {
        ProjectRef {
            tenant: self.tenant.parse().unwrap(),
            project: self.project.parse().unwrap(),
        }
    }

    /// `ProtectedGreen::prove` itself, for the stored green of `run` on `candidate`, when the run was of `commit`.
    fn prove(
        &mut self,
        run: &str,
        candidate: &str,
        commit: &str,
    ) -> Result<ProtectedGreen, ForgeError> {
        let (receipt, digest, _) = self.stored(run);
        let manifest = receipt["payload"]["manifest_digest"].as_str().unwrap();
        ProtectedGreen::prove(
            &self.project_ref(),
            &ResolvedWorkflow {
                version: WorkflowDigest::parse(&self.landing).unwrap(),
                commit_oid: candidate.to_string(),
                manifest: ManifestDigest::parse(manifest).unwrap(),
                required_step_ids: Vec::new(),
                policy_version: POLICY.into(),
            },
            &StoredGreen {
                run: RunRef {
                    request_id: run.parse().unwrap(),
                },
                commit_oid: commit,
                manifest,
                policy_version: POLICY,
                receipt_digest: &digest,
                receipt: &receipt,
            },
            &TrustedKeys::parse(&trusted_keys()).unwrap(),
            now_secs(),
            false,
        )
    }
}

fn short(oid: &str) -> &str {
    &oid[..12]
}

// ---- The criteria ----

/// Criterion 1.
#[test]
fn an_agents_ticket_lands_the_very_commit_its_green_run_tested() {
    let f = Forge::start("lands", "protected");
    f.let_checks_pass(true);
    let base = f.trunk();
    let head = f.ticket("one", &base, "one.txt");
    let candidate = f.composed("one", &base);
    let run = f.green("one", &candidate);
    // The run tested the candidate: Platform pinned that commit, and flowd ended green on it.
    let doc = f.get(&format!("/v1/requests/{run}")).ok(200);
    assert_eq!(doc["source"]["commit_sha"], candidate.oid.as_str(), "{doc}");
    assert_eq!(
        doc["ci"]["receipt"]["source_oid"],
        candidate.oid.as_str(),
        "{doc}"
    );
    assert_eq!(doc["ci"]["green"], true, "{doc}");
    assert_eq!(f.trunk(), base, "nothing but the landing moves trunk");
    assert_eq!(f.landings(), Vec::<Value>::new());

    let landed = f.land("one", &candidate.oid, &run).ok(200);
    assert_eq!(landed["run"], run.as_str(), "{landed}");
    assert_eq!(landed["tickets"], json!(["one"]), "{landed}");
    assert_eq!(landed["receipt_install_profile"], "protected", "{landed}");
    assert_eq!(landed["unprotected"], false, "{landed}");
    assert_eq!(f.trunk(), candidate.oid);
    assert_eq!(f.plan_trunk(), candidate.oid);
    // Trunk holds the work of the ticket, and the trunk before it.
    git_ok(
        None,
        &f.bare,
        &["merge-base", "--is-ancestor", &head, TRUNK],
    );
    git_ok(
        None,
        &f.bare,
        &["merge-base", "--is-ancestor", &base, TRUNK],
    );
    assert_eq!(
        git_ok(None, &f.bare, &["show", "refs/heads/main:one.txt"]),
        "one"
    );
    let landings = f.landings();
    assert_eq!(landings.len(), 1, "{landings:?}");
    assert_eq!(landings[0]["ticket"], "one");
    assert_eq!(landings[0]["trunk"], short(&candidate.oid));
    assert_eq!(landings[0]["run"], run.as_str());
    assert_eq!(landings[0]["unprotected"], false);
}

/// Criterion 2.
#[test]
fn a_push_never_moves_a_trunk_the_forge_governs() {
    let mut host = Host::start("push", &[("README.md", "one\n")]);
    // The control: the same kind of push lands while the forge is off, so the refusal below is the forge's.
    let second = host.commit(&[("README.md", "two\n")]);
    host.push("HEAD:refs/heads/main").unwrap();
    assert_eq!(host.trunk(), second);

    host.forge = Some(json!({ "projects": [{ "project": host.project, "repository": "app" }] }));
    host.restart();
    let third = host.commit(&[("README.md", "three\n")]);
    let refs = host.refs();
    for refspecs in [
        vec!["HEAD:refs/heads/main"],
        vec!["+HEAD:refs/heads/main"],
        // A push that also moves another branch moves neither.
        vec!["HEAD:refs/heads/side", "HEAD:refs/heads/main"],
    ] {
        let why = host.push_all(&refspecs).unwrap_err();
        assert!(
            why.contains("trunk_moves_only_by_queue_landing"),
            "{refspecs:?}: {why}"
        );
        assert_eq!(host.refs(), refs, "{refspecs:?}");
    }
    assert_eq!(host.trunk(), second);

    host.push("HEAD:refs/heads/side").unwrap();
    let side = git_ok(None, &host.bare, &["rev-parse", "refs/heads/side"]);
    assert_eq!(side, third);
    assert_eq!(host.trunk(), second);
}

/// Criterion 3. One candidate and one landing that would pass. Each refusal changes one thing about it, and the same
/// landing passes at the end.
#[test]
fn a_landing_without_the_candidates_own_fresh_trusted_green_is_refused() {
    let mut f = Forge::start("refused", "protected");
    let base = f.trunk();
    let head = f.ticket("one", &base, "one.txt");
    let c = f.composed("one", &base);

    // No run.
    let nobody = uuid::Uuid::new_v4().to_string();
    f.refused(|| f.land("one", &c.oid, &nobody), 409, NO_GREEN, NOT_GREEN);

    // A failed run: of this candidate, of the landing workflow. The green one below differs in its outcome alone.
    let (failed, status) = f.queue_run("one", &c);
    assert_eq!(status, "failed");
    f.refused(|| f.land("one", &c.oid, &failed), 409, NO_GREEN, NOT_GREEN);

    f.let_checks_pass(true);
    let landing = f.landing.clone();
    let (green, doc) = f.run(&c.oid, &landing);
    assert_eq!(doc["status"], "succeeded", "{doc}");

    // A run of another commit: the ticket's own head, green under the landing workflow.
    let (other_commit, doc) = f.run(&head, &landing);
    assert_eq!(doc["status"], "succeeded", "{doc}");
    f.refused(
        || f.land("one", &c.oid, &other_commit),
        409,
        NO_GREEN,
        "run_of_another_commit",
    );
    // The proof refuses it by itself, when everything but the commit fits.
    f.prove(&green, &c.oid, &c.oid).unwrap();
    let said = f.prove(&green, &c.oid, &head).unwrap_err();
    assert!(
        matches!(&said, ForgeError::Failed { code, detail }
            if *code == NO_GREEN && detail == "run_of_another_commit"),
        "{said:?}"
    );

    // A run of another workflow: green on the very candidate, and any agent may register one.
    let (file, _) = flow("easy", "true");
    let easy = f.register("easy", &file);
    let (other_workflow, doc) = f.run(&c.oid, &easy);
    assert_eq!(doc["status"], "succeeded", "{doc}");
    f.refused(
        || f.land("one", &c.oid, &other_workflow),
        409,
        NO_GREEN,
        "run_of_another_workflow",
    );

    // An altered receipt: one field of the stored payload changed after flowd signed it.
    let (receipt, digest, created_at) = f.stored(&green);
    let mut altered = receipt.clone();
    altered["payload"]["issuer"] = "someone-else".into();
    f.store(&green, &altered, &digest, &created_at);
    f.refused(
        || f.land("one", &c.oid, &green),
        409,
        NO_GREEN,
        "receipt_bad_signature",
    );

    // A stale receipt: flowd's key signed the same payload a day and a minute ago. Signing the untouched payload here
    // gives flowd's own signature, so nothing but the time differs.
    assert_eq!(
        sign(&receipt["payload"])["signature"],
        receipt["signature"],
        "the test signs as flowd does"
    );
    let mut old = receipt["payload"].clone();
    let then = now_secs() - 24 * 60 * 60 - 60;
    old["created_at"] = then.into();
    let old_digest = sha256(jcs(&old).as_bytes());
    f.store(&green, &sign(&old), &old_digest, &then.to_string());
    f.refused(
        || f.land("one", &c.oid, &green),
        409,
        NO_GREEN,
        "receipt_stale",
    );
    f.store(&green, &receipt, &digest, &created_at);

    // An untrusted key: the receipt is flowd's own again, and Platform trusts another installation's key.
    f.host.keys = format!("{STRANGER_KEY_ID}:{}", public_key_hex(&STRANGER_SEED));
    f.host.restart();
    f.refused(
        || f.land("one", &c.oid, &green),
        409,
        NO_GREEN,
        "receipt_untrusted_key",
    );
    f.host.keys = trusted_keys();
    f.host.restart();

    // The control: with every one of those things undone, the landing passes.
    assert_eq!(f.trunk(), base);
    f.land("one", &c.oid, &green).ok(200);
    assert_eq!(f.trunk(), c.oid);
}

/// Criterion 4.
#[test]
fn an_unprotected_receipt_lands_only_with_the_prototype_setting_and_says_so() {
    let mut f = Forge::start("unprotected", "developer");
    f.let_checks_pass(true);
    let base = f.trunk();
    f.ticket("one", &base, "one.txt");
    let c = f.composed("one", &base);

    // By default the receipt makes no run green, though every check passed.
    let (run, status) = f.queue_run("one", &c);
    assert_eq!(status, "failed");
    let doc = f.get(&format!("/v1/requests/{run}/results")).ok(200);
    assert_eq!(
        doc["summary"], "ci_receipt_refused: receipt_developer_profile",
        "{doc}"
    );
    f.refused(|| f.land("one", &c.oid, &run), 409, NO_GREEN, NOT_GREEN);

    const SETTING: &str = "prototype_only_accept_unprotected_flowd_receipt";
    let set = |f: &mut Forge, on: bool| {
        f.host.forge.as_mut().unwrap()["projects"][0][SETTING] = on.into();
        f.host.restart();
    };
    set(&mut f, true);
    let landing = f.landing.clone();
    let (run, doc) = f.run(&c.oid, &landing);
    assert_eq!(doc["status"], "succeeded", "{doc}");
    // The green is stored now. With the setting off again it still lands nothing.
    set(&mut f, false);
    f.refused(
        || f.land("one", &c.oid, &run),
        409,
        NO_GREEN,
        "receipt_developer_profile",
    );
    set(&mut f, true);
    let landed = f.land("one", &c.oid, &run).ok(200);
    assert_eq!(f.trunk(), c.oid);

    // The reply, the audit record, the API's list and the QUEUE page all call it unprotected.
    assert_eq!(landed["unprotected"], true, "{landed}");
    assert_eq!(landed["receipt_install_profile"], "developer", "{landed}");
    let landings = f.landings();
    assert_eq!(landings.len(), 1, "{landings:?}");
    assert_eq!(landings[0]["ticket"], "one");
    assert_eq!(landings[0]["trunk"], short(&c.oid));
    assert_eq!(landings[0]["unprotected"], true);
    assert_eq!(landings[0]["receipt_install_profile"], "developer");
    let project = f.project.clone();
    let recorded = f
        .host
        .db
        .query(
            "select detail->>'unprotected', detail->>'receipt_install_profile', detail->>'trunk_oid' from audit_log
             where action = 'forge.queue.landed' and resource_id = $1",
            &[Some(&project)],
        )
        .unwrap();
    assert_eq!(
        recorded.rows,
        vec![vec![
            Some("true".to_string()),
            Some("developer".to_string()),
            Some(c.oid.clone())
        ]]
    );
    let page = ureq::get(&format!("{}/projects/{project}/queue", f.origin))
        .set("Cookie", &f.cookie)
        .set("Accept", "text/html")
        .call()
        .unwrap()
        .into_string()
        .unwrap();
    assert!(
        page.contains("UNPROTECTED (developer, prototype only)"),
        "{page}"
    );
}

/// Criterion 5.
#[test]
fn a_green_from_before_trunk_moved_lands_nothing() {
    let mut f = Forge::start("moved", "protected");
    f.let_checks_pass(true);
    let base = f.trunk();
    f.ticket("one", &base, "one.txt");
    let old = f.composed("one", &base);
    let old_run = f.green("one", &old);
    let green = f.prove(&old_run, &old.oid, &old.oid).unwrap();

    // Trunk moves on the server: an operator puts another agent's commit on it.
    git_ok(None, &f.clone, &["checkout", "-q", "-B", "other", &base]);
    let moved = f.commit(&[("other.txt", "other\n")]);
    f.push("HEAD:refs/heads/other").unwrap();
    git_ok(None, &f.bare, &["update-ref", TRUNK, &moved, &base]);

    f.refused(
        || f.land("one", &old.oid, &old_run),
        409,
        "forge_trunk_moved",
        MOVED,
    );
    // The last step holds by itself, when trunk moves after the earlier checks saw it in place.
    let engine = SharpEngine {
        repos: ReposRoot(f.dir.0.join("data/repos")),
    };
    let repo = RepoRef {
        tenant: f.tenant.parse().unwrap(),
        name: "app".into(),
    };
    let candidate = Candidate {
        trunk_oid: old.on.clone(),
        candidate_oid: Some(old.oid.clone()),
        merged: vec!["one".into()],
        questions: Vec::new(),
        moved: Vec::new(),
        unrelated: Vec::new(),
        gated: false,
    };
    let said = engine.land(&repo, &candidate, &green);
    assert!(
        matches!(&said, Err(ForgeError::Failed { code, .. }) if *code == "forge_trunk_moved"),
        "{said:?}"
    );
    assert_eq!(f.trunk(), moved);

    // The operator brings the plan's trunk in step. The queue then makes a new candidate and runs it.
    git_ok(
        None,
        &f.checkout,
        &["pull", "-q", "--ff-only", "superfield", "main"],
    );
    assert_eq!(f.plan_trunk(), moved);
    let new = f.composed("one", &moved);
    assert_ne!(new.oid, old.oid);
    let run = f.green("one", &new);
    assert_ne!(run, old_run);
    f.refused(
        || f.land("one", &old.oid, &old_run),
        409,
        "forge_candidate_replaced",
        "",
    );
    f.refused(
        || f.land("one", &new.oid, &old_run),
        409,
        NO_GREEN,
        "run_of_another_commit",
    );
    f.land("one", &new.oid, &run).ok(200);
    assert_eq!(f.trunk(), new.oid);
    for file in ["one.txt", "other.txt"] {
        git_ok(
            None,
            &f.bare,
            &["cat-file", "-e", &format!("{TRUNK}:{file}")],
        );
    }
}

/// Criterion 6.
#[test]
fn two_tickets_land_in_queue_order_and_a_repeated_landing_moves_nothing() {
    let f = Forge::start("order", "protected");
    f.let_checks_pass(true);
    let base = f.trunk();
    f.ticket("first", &base, "first.txt");
    let second_head = f.ticket("second", &base, "second.txt");
    let line = f.get(&f.at("queue")).ok(200);
    let places: Vec<(&str, u64)> = line["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["ticket"].as_str().unwrap(),
                e["position"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(places, [("first", 1), ("second", 2)]);

    let a = f.composed("first", &base);
    let a_run = f.green("first", &a);
    // The second has no candidate while the first is ahead, so it cannot land, not even on a green of its own head.
    let landing = f.landing.clone();
    let (own, doc) = f.run(&second_head, &landing);
    assert_eq!(doc["status"], "succeeded", "{doc}");
    f.refused(
        || f.land("second", &second_head, &own),
        409,
        "forge_candidate_replaced",
        "",
    );

    let key = uuid::Uuid::new_v4().to_string();
    f.land_as("first", &a.oid, &a_run, &key).ok(200);
    assert_eq!(f.trunk(), a.oid);
    // Sent again under its own key and under a new one, the landing answers as done and is still one landing.
    for key in [key.clone(), uuid::Uuid::new_v4().to_string()] {
        let again = f.land_as("first", &a.oid, &a_run, &key).ok(200);
        assert_eq!(again["trunk"], short(&a.oid), "{again}");
        assert_eq!((f.trunk(), f.plan_trunk()), (a.oid.clone(), a.oid.clone()));
        assert_eq!(f.landings().len(), 1);
    }

    // The second's candidate stands on the first's landing.
    let b = f.composed("second", &a.oid);
    let b_run = f.green("second", &b);
    f.land("second", &b.oid, &b_run).ok(200);
    assert_eq!(f.trunk(), b.oid);
    // Trunk has moved on, so the first landing sent again takes it nowhere back.
    for key in [key.clone(), uuid::Uuid::new_v4().to_string()] {
        f.refused(
            || f.land_as("first", &a.oid, &a_run, &key),
            409,
            "forge_trunk_moved",
            MOVED,
        );
    }
    for file in ["first.txt", "second.txt"] {
        git_ok(
            None,
            &f.bare,
            &["cat-file", "-e", &format!("{TRUNK}:{file}")],
        );
    }
    // Newest first, and each once.
    let landings: Vec<(Value, Value)> = f
        .landings()
        .iter()
        .map(|l| (l["ticket"].clone(), l["trunk"].clone()))
        .collect();
    assert_eq!(
        landings,
        [
            (json!("second"), json!(short(&b.oid))),
            (json!("first"), json!(short(&a.oid)))
        ]
    );
}

/// Criterion 7.
#[test]
fn a_landing_cut_off_between_the_two_trunks_is_finished_and_none_is_begun_by_finishing() {
    let mut f = Forge::start("cut", "protected");
    f.let_checks_pass(true);
    let base = f.trunk();
    f.enter("one", &base, "one.txt");
    let c = f.composed("one", &base);
    let run = f.green("one", &c);
    f.refused(
        || f.finish("one", &c.oid),
        409,
        "forge_no_interrupted_landing",
        "no landing of this candidate is recorded, so send queue.land",
    );
    // Platform proved this landing and ctl did not take it, because the ticket's criterion is open. Platform has a
    // record of it now, and still nothing began.
    f.refused(
        || f.land("one", &c.oid, &run),
        409,
        "candidate_not_ready",
        "one: NOT ready — open-criteria: 1 open checklist item(s)",
    );
    f.refused(
        || f.finish("one", &c.oid),
        409,
        "landing_not_begun",
        &format!(
            "main does not hold {}, so no landing of it was cut off here",
            c.oid
        ),
    );
    f.tick("one");

    // The plan's trunk takes the candidate, and the remote's cannot.
    let lock = f.bare.join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    let cut = f.land("one", &c.oid, &run).ok(502);
    assert_eq!(cut["error"], "forge_landed_in_the_plan_only", "{cut}");
    assert_eq!((f.trunk(), f.plan_trunk()), (base, c.oid.clone()));
    assert_eq!(f.landings(), Vec::<Value>::new());
    std::fs::remove_file(&lock).unwrap();

    // Another Platform process finishes it from the record alone.
    f.host.restart();
    let done = f.finish("one", &c.oid).ok(200);
    assert_eq!(done["run"], run.as_str(), "{done}");
    assert_eq!((f.trunk(), f.plan_trunk()), (c.oid.clone(), c.oid.clone()));
    let landings = f.landings();
    assert_eq!(landings.len(), 1, "{landings:?}");
    assert_eq!(landings[0]["ticket"], "one");
    assert_eq!(landings[0]["trunk"], short(&c.oid));
}
