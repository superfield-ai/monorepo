//! The world the hosted plan tests run in: a real git repository, a real plan store and the real
//! `forgectl-hosted-plan` program, each under a directory of its own. Nothing here is the operator's: the test
//! process runs under a scratch `HOME`, and the program gets its own `HOME`, XDG directories and flowd socket.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use forge_core::config::Config;
use forge_core::Database;
use serde_json::{json, Value};

pub const PROJECT: &str = "0d0c7a52-5a1c-4c55-8f0a-6c2f6d1f3a11";
pub const MEMBER: &str = "5e0f3c1e-94c5-4b53-9f13-2a3a1a4b7c01";
const LONG: Duration = Duration::from_secs(60);

fn unique() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::SeqCst)
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + LONG;
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < deadline, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub struct World {
    pub root: PathBuf,
    pub repo: PathBuf,
    pub store: PathBuf,
    socket: PathBuf,
}

impl World {
    /// A repository whose `main` holds one commit, beside an empty plan. No flowd answers.
    pub fn new(name: &str) -> World {
        let root = std::env::temp_dir().join(format!(
            "forge-hosted-{}-{}-{name}",
            std::process::id(),
            unique()
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(root.join("home/config/forgectl")).unwrap();
        std::fs::write(
            root.join("home/.gitconfig"),
            "[user]\n\tname = t\n\temail = t@t\n",
        )
        .unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let world = World {
            store: root.join("proj.plan"),
            socket: root.join("no-flowd.sock"),
            repo,
            root,
        };
        world.point_at_flowd();
        world.database().save(&world.store).unwrap();
        world
    }

    fn point_at_flowd(&self) {
        std::fs::write(
            self.root.join("home/config/forgectl/config.yaml"),
            format!("flowd:\n  socket: {}\n", self.socket.display()),
        )
        .unwrap();
    }

    /// Start a real flowd whose policy grants `commands` to this uid, and point the program at it.
    pub fn with_flowd(mut self, commands: &[&str]) -> World {
        let dir = self.root.join("flowd");
        std::fs::create_dir_all(&dir).unwrap();
        self.socket = dir.join("flowd.sock");
        self.point_at_flowd();
        let listener = forge_flowd::server::bind(&self.socket).unwrap();
        let roots = forge_flowd::server::ServerRoots {
            run_root: dir.join("run"),
            cache_root: dir.join("cache"),
            log_root: dir.join("log"),
            default_proxy: None,
            egress: None,
            profile: Default::default(),
        };
        let gate = forge_flowd::gate::GateContext {
            policy: vec![forge_flowd::policy::PolicyEntry {
                // SAFETY: getuid cannot fail and touches no memory.
                uid: unsafe { libc::getuid() },
                project: "*".to_string(),
                commands: commands.iter().map(|c| c.to_string()).collect(),
                expires_at: None,
                features: vec!["*".to_string()],
            }],
            repos_root: dir.join("repos"),
            ..forge_flowd::gate::GateContext::default()
        };
        let socket = self.socket.clone();
        std::thread::spawn(move || {
            forge_flowd::server::serve(
                listener,
                &socket,
                Duration::ZERO,
                &roots,
                forge_flowd::server::NodeGrants::default,
                move || gate.clone(),
            )
        });
        self
    }

    /// The line flowd's own ledger holds after a run on `sha` ended with `exit_code`.
    pub fn ledger_line(&self, sha: &str, exit_code: i32) {
        let line = forge_flowd::ledger::RunLedgerLine {
            ts: forge_flowd::ledger::now_ts(),
            run_id: format!("test-run-{}", unique()),
            // SAFETY: getuid cannot fail and touches no memory.
            uid: unsafe { libc::getuid() },
            project: "proj".into(),
            sha: sha.into(),
            workflow_hash: forge_core::config::ci_cost_workflow_hash_of(None).unwrap(),
            step_id: "ci".into(),
            exit_code: Some(exit_code),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: forge_flowd::profile_limits::DEFAULT_PROFILE_NAME.into(),
            workflow_source: None,
            group: None,
            stopped_by: None,
        };
        forge_flowd::ledger::append(&self.root.join("flowd/log"), &line).unwrap();
    }

    /// The store as any forgectl on this node reads it.
    pub fn database(&self) -> Database {
        Database::load_with_config(&self.store, Config::default()).unwrap()
    }

    /// The program, not started: its whole environment is this world's.
    pub fn program(&self, listen: &str) -> Command {
        let home = self.root.join("home");
        let mut command = Command::new(
            &*std::env::var("CARGO_BIN_EXE_forgectl-hosted-plan")
                .unwrap()
                .leak(),
        );
        command
            .env_clear()
            // No flowd and no forgectl of the operator's can be found on it.
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("TMPDIR", &self.root)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_RUNTIME_DIR", home.join("runtime"))
            .args(["--listen", listen, "--project", PROJECT])
            .arg("--repo")
            .arg(&self.repo)
            .arg("--db")
            .arg(&self.store)
            .stdin(Stdio::null());
        command
    }

    /// The program on a plan whose queue and batch records are shared.
    pub fn start(&self) -> Adapter {
        self.start_with(&["--share-records"])
    }

    pub fn start_with(&self, extra: &[&str]) -> Adapter {
        let log = self.root.join(format!("adapter-{}.log", unique()));
        let file = std::fs::File::create(&log).unwrap();
        let mut child = self
            .program("127.0.0.1:0")
            .args(extra)
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .unwrap();
        let addr = wait_for("the listener", || {
            let text = std::fs::read_to_string(&log).unwrap();
            if let Some(status) = child.try_wait().unwrap() {
                panic!("the program ended with {status}: {text}");
            }
            let line = text.lines().find(|l| l.contains("listening on "))?;
            let rest = line.split("listening on ").nth(1)?;
            line.contains(", plan ")
                .then(|| rest.split(',').next().unwrap().to_string())
        });
        Adapter { child, addr, log }
    }

    /// Commit `file` on `branch`, cut from `main`, and return its id. `main` stays checked out.
    pub fn commit_on(&self, branch: &str, file: &str, text: &str) -> String {
        git(&self.repo, &["checkout", "-q", "-B", branch, "main"]);
        std::fs::write(self.repo.join(file), text).unwrap();
        git(&self.repo, &["add", "-A"]);
        git(
            &self.repo,
            &["commit", "-q", "-m", &format!("{branch}: {file}")],
        );
        let sha = git(&self.repo, &["rev-parse", "HEAD"]);
        git(&self.repo, &["checkout", "-q", "main"]);
        sha
    }

    pub fn plan_commits(&self) -> usize {
        git(&self.store, &["rev-list", "--count", "HEAD"])
            .parse()
            .unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// One running program.
pub struct Adapter {
    pub child: Child,
    pub addr: String,
    pub log: PathBuf,
}

impl Drop for Adapter {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The status and the JSON body of one answer.
#[derive(Debug, Clone)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
}

impl Answer {
    pub fn reply(&self) -> &Value {
        assert_eq!(self.status, 200, "{self:?}");
        &self.body["reply"]
    }

    pub fn ticket(&self) -> &Value {
        &self.reply()["ticket"]
    }

    pub fn error(&self) -> &str {
        self.body["error"].as_str().unwrap_or("")
    }

    #[track_caller]
    pub fn refused(&self, status: u16, error: &str, retryable: bool) {
        assert_eq!(
            (self.status, self.error(), &self.body["retryable"]),
            (status, error, &json!(retryable)),
            "{self:?}"
        );
    }
}

pub fn request(call_id: &str, call: Value) -> Value {
    json!({ "schema": "forgectl.hosted-plan.v0", "call_id": call_id, "project": PROJECT, "call": call })
}

impl Adapter {
    /// The bytes the program answers `sent` with, over one real connection.
    pub fn raw(&self, sent: &[u8]) -> Vec<u8> {
        let mut stream = TcpStream::connect(&self.addr).unwrap();
        stream.set_read_timeout(Some(LONG * 2)).unwrap();
        stream.write_all(sent).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut got = Vec::new();
        stream.read_to_end(&mut got).unwrap();
        got
    }

    pub fn http(&self, method: &str, path: &str, extra: &str, body: &str) -> Answer {
        let sent = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            self.addr,
            body.len()
        );
        let got = String::from_utf8(self.raw(sent.as_bytes())).unwrap();
        let (head, body) = got.split_once("\r\n\r\n").expect(&got);
        Answer {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            body: serde_json::from_str(body).unwrap(),
        }
    }

    pub fn call(&self, call_id: &str, call: Value) -> Answer {
        self.http(
            "POST",
            "/plan/calls",
            "",
            &request(call_id, call).to_string(),
        )
    }

    pub fn open(&self, call_id: &str, ticket: &str) -> Answer {
        self.call(
            call_id,
            json!({ "call": "open-ticket", "ticket": ticket, "branch": format!("ticket/{ticket}"),
                    "fields": { "problem": format!("the work of {ticket}") }, "member": MEMBER }),
        )
    }

    pub fn read(&self, ticket: &str) -> Answer {
        self.call(
            &format!("read-{}", unique()),
            json!({ "call": "read-ticket", "ticket": ticket }),
        )
    }

    pub fn edit(&self, call_id: &str, ticket: &str, revision: &str, fields: Value) -> Answer {
        self.call(
            call_id,
            json!({ "call": "edit-ticket", "ticket": ticket, "revision": revision,
                    "fields": fields, "member": MEMBER }),
        )
    }

    pub fn close(&self, call_id: &str, ticket: &str) -> Answer {
        let revision = self.read(ticket).ticket()["revision"].clone();
        self.call(
            call_id,
            json!({ "call": "close-ticket", "ticket": ticket, "revision": revision, "member": MEMBER }),
        )
    }
}
