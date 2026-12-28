//! What the tests of the hosted forge share: one Platform with its database, ctl's programs built from this tree and
//! started as processes, `git`, and one HTTP call (`forge_landing.rs`, `forge_tenants.rs`).

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, DATABASE, USER};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// The queue thread looks at a line every 30 seconds, so a wait covers several looks.
const LONG: Duration = Duration::from_secs(180);

// ---- Scratch and processes ----

pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new(tag: &str) -> Dir {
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
pub struct Proc(pub Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The Platform API and its worker process. A worker whose API was killed lives on until its connection times out, about
/// a minute, and its dispatcher works on with the settings it was started with. So both are stopped here, and a Platform
/// that is started again is alone.
pub struct Platform(pub Child);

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
pub fn running(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| !matches!(s.rsplit(") ").next(), Some(rest) if rest.starts_with('Z')))
}

/// ctl's programs, built from this tree.
pub struct Programs {
    pub forgectl: PathBuf,
    pub plan: PathBuf,
    pub executor: PathBuf,
    pub flowd: PathBuf,
    /// The program that keeps the build stores.
    pub cache: PathBuf,
}

pub fn programs() -> &'static Programs {
    static BUILT: OnceLock<Programs> = OnceLock::new();
    BUILT.get_or_init(|| {
        let out = Command::new(env!("CARGO"))
            .args(["build", "-q", "--message-format=json"])
            .args(["-p", "forgectl", "--bin", "forgectl"])
            .args(["-p", "forge-ci", "--bin", "flowd_platform_executor"])
            .args(["-p", "forge-hosted-plan", "--bin", "forgectl-hosted-plan"])
            .args(["--example", "landing_test_flowd"])
            .args(["-p", "forge-rustc-cache", "--bin", "forge-rustc-cache"])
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
            cache: named("forge-rustc-cache"),
        }
    })
}

/// A ctl program with a home of its own. Nothing of the operator's can reach it.
pub fn ctl_command(program: &Path, home: &Path) -> Command {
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

pub fn make_home(home: &Path) {
    std::fs::create_dir_all(home.join("tmp")).unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[user]\n\tname = queue\n\temail = queue@example.invalid\n",
    )
    .unwrap();
}

/// Start `cmd` and wait for the line of its output that holds `mark`. Answers the word after it. The output that
/// `on_stderr` does not select goes to `log`, and everything read is appended there too.
pub fn start_until(cmd: &mut Command, log: &Path, mark: &str, on_stderr: bool) -> (Proc, String) {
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

pub fn public_key_hex(seed: &[u8; 32]) -> String {
    let pair = Ed25519KeyPair::from_seed_unchecked(seed).unwrap();
    hex::encode(pair.public_key().as_ref())
}

pub fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

// ---- HTTP, git and agents ----

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }

    #[track_caller]
    pub fn ok(self, status: u16) -> Value {
        assert_eq!(self.status, status, "{}", self.body);
        self.json()
    }
}

pub fn call(
    url: &str,
    method: &str,
    bearer: &str,
    key: Option<&str>,
    body: Option<&Value>,
) -> Reply {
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

pub fn git(token: Option<&str>, dir: &Path, args: &[&str]) -> Output {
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
pub fn git_ok(token: Option<&str>, dir: &Path, args: &[&str]) -> String {
    let out = git(token, dir, args);
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

pub fn wait_for<T>(what: &str, mut look: impl FnMut() -> Result<T, String>) -> T {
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

/// A flow file of one step, and its version.
pub fn flow(name: &str, command: &str) -> (String, String) {
    let text = format!(
        "name: {name}\nsteps:\n  - id: {name}\n    run: {}\n",
        serde_json::to_string(command).unwrap()
    );
    let version = sha256(text.as_bytes());
    (text, version)
}

// ---- One Platform ----

/// One Platform with a database and a data directory of its own.
pub struct Server {
    /// `None` only while Platform is being started again.
    platform: Option<Platform>,
    pub origin: String,
    pub db: Connection,
    db_name: String,
    /// `PLATFORM_EXECUTOR_URL`.
    pub executor: String,
    /// `PLATFORM_CI_RECEIPT_KEYS`.
    pub keys: String,
    /// The forge's file. `None` is the forge off.
    pub forge: Option<Value>,
    pub dir: Dir,
    pg: TestPg,
}

/// A browser, the agent it is paired with, and their organization.
#[derive(Debug, Clone)]
pub struct Paired {
    pub token: String,
    /// The cookie of the paired browser.
    pub cookie: String,
    pub tenant: String,
    pub agent: String,
}

impl Server {
    /// A seeded database with prices, and no Platform yet: [`Server::restart`] starts it.
    pub fn prepare(tag: &str, keys: String) -> Server {
        let pg = melt_runtime::testpg::start();
        let dir = Dir::new(tag);
        let db_name = format!("forge_{tag}");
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
                {"service": "build-store", "unit": "gb-month", "unit_price_minor": 1},
                {"service": "deployment", "unit": "deploy", "unit_price_minor": 20}]}"#,
        )
        .unwrap();
        let server = Server {
            platform: None,
            origin: String::new(),
            db: Connection::connect(&opts(&db_name)).unwrap(),
            db_name,
            // Nothing is dispatched before a test names an executor.
            executor: "http://127.0.0.1:9".into(),
            keys,
            forge: None,
            dir,
            pg,
        };
        for args in [
            vec!["seed"],
            vec!["prices", "load", prices.to_str().unwrap()],
        ] {
            let out = server.command().args(&args).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {err}");
        }
        server
    }

    fn command(&self) -> Command {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.0.join("platform.log"))
            .unwrap();
        let mut cmd = Command::new(super::defeat::shipped());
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

    /// Start Platform, or start it again with the settings as they are now. Answers its port.
    pub fn restart(&mut self) -> u16 {
        self.platform = None;
        let (child, port) = super::spawn_ready(&mut self.command());
        self.platform = Some(Platform(child));
        self.origin = format!("http://127.0.0.1:{port}");
        port
    }

    /// Pair a browser, claim its agent, and prepay for its runs.
    pub fn join(&mut self) -> Paired {
        let browser = super::browser::Browser::new();
        let (address, _) = browser.pair(&self.origin);
        let token = super::recovery::claim(&self.origin, &address).token;
        let cookie = browser
            .prove(&self.origin)
            .unwrap_or_else(|r| panic!("{}", r.body));
        let me = call(&format!("{}/v1/me", self.origin), "GET", &token, None, None).ok(200);
        let text = |key: &str| {
            me[key]
                .as_str()
                .unwrap_or_else(|| panic!("{me}"))
                .to_string()
        };
        let paired = Paired {
            token,
            cookie,
            tenant: text("tenant_id"),
            agent: text("agent_id"),
        };
        let payment = uuid::Uuid::new_v4().to_string();
        self.db
            .query(
                "insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor,
                    provider, provider_session)
                 values ($1::uuid, $2, 'USD', 0, 10000, 10000, 'mock', gen_random_uuid()::text)",
                &[Some(&payment), Some(&paired.tenant)],
            )
            .unwrap();
        self.db
            .query(
                "insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
                 values ($1, 'USD', 10000, 'payment', $2::uuid, gen_random_uuid()::text)",
                &[Some(&paired.tenant), Some(&payment)],
            )
            .unwrap();
        paired
    }
}

impl Drop for Server {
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
