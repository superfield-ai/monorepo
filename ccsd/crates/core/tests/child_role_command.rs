//! The daemon starts each child role from a program plus fixed leading
//! arguments (feature `ccsd-core-starts-child-roles-from-a-command`).
//!
//! Every test starts the real `ccsd` binary and talks to it over its Unix
//! socket. REAL: the daemon, its supervisors, fork, exec and the children's
//! process state. FIXTURE: except in the real broker test, the child is a
//! stand-in, a script that records its argument list, its environment and its
//! descriptors 0 and 1, and sleeps. No Postgres runs: no test opens a
//! connection through a broker. Everything runs under this process's one UID.
//!
//! The expected argument lists are written out here, not built with the
//! crate's own argument builders, so they pin what each role gets.
//!
//! - `each_child_gets_its_program_its_leading_arguments_and_then_its_own`: the
//!   broker, the proxy, the monitor and the shipper, each with an empty
//!   environment and `/dev/null` as descriptors 0 and 1, and each started again
//!   with the same list after it exits.
//! - `a_program_alone_gets_exactly_the_roles_own_arguments`: today's form.
//! - `the_real_broker_started_through_another_program_listens`.
//! - `a_leading_argument_without_its_program_flag_leaves_no_store`.
//! - `a_foreign_broker_uid_is_refused_in_the_new_form_before_the_store`.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::broker_supervisor::workload_service_id;
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const PROVIDER: &str = "pg-app";
const PATH: &str = "/app/db";
const SCOPE: &str = "connect";
const WORKLOAD: &str = "app";
/// Never connected to: nothing listens on the discard port.
const UPSTREAM: &str = "127.0.0.1:9";
const INCARNATION: [u8; 16] = [101; 16];
const NONCE: [u8; 16] = [51; 16];
const DIGEST: [u8; 32] = [8; 32];
/// The name of the endpoint socket only. No TCP port is opened.
const SOCKET_NUMBER: u16 = 6549;
/// Two leading arguments. A shell would split and expand the second.
const LEADING: [&str; 2] = ["cred", "a role; $HOME *"];

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + LISTEN_WAIT;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

// ---- the ccsd process -------------------------------------------------------

struct Ccsd {
    child: Child,
    socket: PathBuf,
    stderr: Arc<Mutex<String>>,
}

impl Ccsd {
    fn start(args: &[String], socket: &Path) -> Ccsd {
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .args(args)
            // The daemon has an environment, so an empty one in a child is the
            // daemon's doing. It is this one variable only, because a failed
            // test prints what a child got.
            .env_clear()
            .env("CCSD_CHILD_ROLE_CANARY", "leaked")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if line.starts_with("ccsd: listening on") {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        let ccsd = Ccsd {
            child,
            socket: socket.to_path_buf(),
            stderr,
        };
        if rx.recv_timeout(LISTEN_WAIT).is_err() {
            panic!("ccsd did not start: {}", ccsd.stderr());
        }
        ccsd
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut request_id = [0u8; 16];
        getrandom::fill(&mut request_id).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id,
                message,
            },
        )
        .unwrap();
        let reply = read_frame(&mut s).unwrap().message;
        assert!(
            !matches!(reply, Message::RuntimeRefused { .. } | Message::Error(_)),
            "refused: {reply:?}"
        );
        reply
    }

    fn store_id(&self) -> [u8; 16] {
        let err = self.stderr();
        let id = err
            .lines()
            .find(|l| l.contains("created store"))
            .and_then(|l| l.rsplit(' ').next())
            .unwrap_or_else(|| panic!("no created store line: {err}"));
        let mut out = [0u8; 16];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&id[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }

    /// Applies a policy and binds one session of [`WORKLOAD`], which starts its
    /// supervised broker or proxy. Returns the session ID.
    fn bind_session(&self) -> [u8; 16] {
        let rule = Rule {
            id: "app-db".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                scopes: Some(BTreeSet::from([SCOPE.to_string()])),
                destinations: Some(BTreeSet::from([UPSTREAM.to_string()])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        };
        let policy = Policy {
            store_id: self.store_id(),
            policy_epoch: 1,
            roster_epoch: 1,
            mode: Mode::Development,
            rules: vec![rule],
            sources: Default::default(),
        };
        self.call(Message::PolicyApply {
            policy: policy.encode(),
        });
        self.call(Message::VaultInit);
        self.call(Message::VaultImport {
            owner_uid: me(),
            path: PATH.into(),
            tier: 1,
            provider: PROVIDER.into(),
            material: b"unused-fixture-secret".to_vec(),
        });
        let service_id = workload_service_id(WORKLOAD);
        let session_id = match self.call(Message::SessionPrepare {
            service_id,
            incarnation_id: INCARNATION,
            nonce: NONCE,
            digest: DIGEST,
            job_deadline: None,
            path: PATH.into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: vec![SCOPE.into()],
            destination: Some(UPSTREAM.into()),
            delivery_mode: DeliveryMode::CcsdProxy as u8,
        }) {
            Message::SessionPrepared { session_id } => session_id,
            other => panic!("prepare: {other:?}"),
        };
        self.call(Message::SessionBind {
            session_id,
            service_id,
            incarnation_id: INCARNATION,
            nonce: NONCE,
            digest: DIGEST,
            observed_at: now(),
        });
        session_id
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- one role under test ----------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Role {
    PgBroker,
    Proxy,
    Monitor,
    Shipper,
}

const ROLES: [Role; 4] = [Role::PgBroker, Role::Proxy, Role::Monitor, Role::Shipper];

impl Role {
    /// The flag that configures the role, its `-bin` flag and its `-arg` flag.
    fn flags(self) -> [&'static str; 3] {
        match self {
            Role::PgBroker => ["--pg-workload", "--pg-broker-bin", "--pg-broker-arg"],
            Role::Proxy => ["--proxy-workload", "--proxy-bin", "--proxy-arg"],
            Role::Monitor => ["--monitor", "--monitor-bin", "--monitor-arg"],
            Role::Shipper => [
                "--audit-shipper",
                "--audit-shipper-bin",
                "--audit-shipper-arg",
            ],
        }
    }

    /// The role's configuration file, for a child under `uid`.
    fn config(self, dirs: &Dirs, uid: u32) -> serde_json::Value {
        match self {
            Role::PgBroker => serde_json::json!({
                "workload": WORKLOAD,
                "workload_uid": me(),
                "broker_uid": uid,
                "broker_gid": uid,
                "socket_dir": dirs.endpoint.path(),
                "socket_number": SOCKET_NUMBER,
                "upstream": UPSTREAM,
                "path": PATH,
                "database": "appdb",
                "role": "app",
                "scopes": [SCOPE],
            }),
            Role::Proxy => serde_json::json!({
                "workload": WORKLOAD,
                "workload_uid": me(),
                "broker_uid": uid,
                "listen": "127.0.0.1:18443",
                "ca_out": "/nonexistent/ca.pem",
                "upstream_ca": "/nonexistent/up.pem",
                "path": PATH,
                "adapter": "app-adapter",
                "auth_header": "authorization",
                "methods": ["GET"],
                "allowed_destinations": ["api.example.test:443"],
            }),
            Role::Monitor => serde_json::json!({
                "source": "agent-log",
                "uid": uid,
                "kind": "file",
                "path": "/nonexistent/agent.log",
                "fingerprint_key_file": "/nonexistent/key",
                "poll_ms": 50,
            }),
            Role::Shipper => serde_json::json!({
                "uid": uid,
                "sink_socket": "/nonexistent/sink.sock",
                "poll_ms": 100,
            }),
        }
    }

    /// The role's own arguments, as each child got them before a leading
    /// argument existed.
    fn own_arguments(self, dirs: &Dirs, session: Option<[u8; 16]>) -> Vec<String> {
        let core = dirs.socket().display().to_string();
        let uid = me().to_string();
        let session = session.map(|s| hex(&s)).unwrap_or_default();
        let incarnation = hex(&INCARNATION);
        let endpoint = dirs.endpoint.path().display().to_string();
        let number = SOCKET_NUMBER.to_string();
        let list: Vec<&str> = match self {
            Role::PgBroker => vec![
                "--core-socket",
                &core,
                "--broker-uid",
                &uid,
                "--session-id",
                &session,
                "--incarnation-id",
                &incarnation,
                "--socket-dir",
                &endpoint,
                "--socket-number",
                &number,
                "--upstream",
                UPSTREAM,
                "--path",
                PATH,
                "--database",
                "appdb",
                "--role",
                "app",
                "--scope",
                SCOPE,
            ],
            Role::Proxy => vec![
                "--core-socket",
                &core,
                "--broker-uid",
                &uid,
                "--session-id",
                &session,
                "--incarnation-id",
                &incarnation,
                "--listen",
                "127.0.0.1:18443",
                "--ca-out",
                "/nonexistent/ca.pem",
                "--upstream-ca",
                "/nonexistent/up.pem",
                "--path",
                PATH,
                "--adapter",
                "app-adapter",
                "--auth-header",
                "authorization",
                "--method",
                "GET",
                "--allow-destination",
                "api.example.test:443",
            ],
            Role::Monitor => vec![
                "--core-socket",
                &core,
                "--monitor-uid",
                &uid,
                "--source",
                "agent-log",
                "--kind",
                "file",
                "--path",
                "/nonexistent/agent.log",
                "--fingerprint-key-file",
                "/nonexistent/key",
                "--poll-ms",
                "50",
            ],
            Role::Shipper => vec![
                "--core-socket",
                &core,
                "--sink",
                "/nonexistent/sink.sock",
                "--poll-ms",
                "100",
            ],
        };
        list.into_iter().map(String::from).collect()
    }
}

/// The directories of one daemon.
struct Dirs {
    store: tempfile::TempDir,
    sock: tempfile::TempDir,
    endpoint: tempfile::TempDir,
    conf: tempfile::TempDir,
}

impl Dirs {
    fn new() -> Dirs {
        Dirs {
            store: private_dir(),
            sock: private_dir(),
            endpoint: private_dir(),
            conf: private_dir(),
        }
    }

    fn socket(&self) -> PathBuf {
        self.sock.path().join("core.sock")
    }

    /// The flags of a new store with `role` configured under `uid`, less the
    /// role's program.
    fn args(&self, role: Role, uid: u32) -> Vec<String> {
        let file = self.conf.path().join("role.json");
        std::fs::write(&file, role.config(self, uid).to_string()).unwrap();
        let mine = me().to_string();
        let mut a: Vec<String> = [
            "--socket",
            &self.socket().display().to_string(),
            "--allow-uid",
            &mine,
            "--allow-uid",
            &uid.to_string(),
            "--test-software-seal",
            "--store",
            &self.store.path().display().to_string(),
            "--create-store",
            "--admin",
            &mine,
            role.flags()[0],
            &file.display().to_string(),
        ]
        .map(String::from)
        .to_vec();
        if matches!(role, Role::PgBroker | Role::Proxy) {
            a.extend(["--pg-broker".into(), format!("{uid}={PROVIDER}")]);
        }
        a
    }

    fn store_is_empty(&self) -> bool {
        std::fs::read_dir(self.store.path())
            .unwrap()
            .next()
            .is_none()
    }
}

/// Runs a `ccsd` that must refuse to start and returns its exit code and
/// stderr. One that starts instead is killed, and fails the test at once.
fn refused(args: &[String], dirs: &Dirs) -> (Option<i32>, String) {
    // A file, not a pipe: a child of a daemon that did start could hold a pipe.
    let log = dirs.conf.path().join("stderr");
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .expect("start ccsd");
    let deadline = Instant::now() + LISTEN_WAIT;
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if dirs.socket().exists() || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let err = std::fs::read_to_string(&log).unwrap();
    let status = status.unwrap_or_else(|| panic!("ccsd did not refuse {args:?}: {err}"));
    (status.code(), err)
}

// ---- the stand-in child -----------------------------------------------------

/// What one start of the stand-in recorded.
struct Record {
    pid: u32,
    argv: Vec<String>,
    environ: Vec<u8>,
    stdin: String,
    stdout: String,
}

/// Writes the stand-in program. It is a script, so the kernel starts its
/// interpreter: `$0` is the program's path and `$@` is its argument list. Each
/// start writes `<pid>.*` and renames `<pid>.argv` into place last.
/// The descriptors are read before any redirection: `sh` may redirect its own
/// descriptor 1 for a command that it runs.
fn stand_in(dir: &Path) -> PathBuf {
    let p = dir.join("stand-in");
    let r = dir.display();
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\n\
             cat /proc/$$/environ > '{r}/'$$.environ\n\
             in=$(readlink /proc/$$/fd/0)\n\
             out=$(readlink /proc/$$/fd/1)\n\
             echo \"$in\" > '{r}/'$$.stdin\n\
             echo \"$out\" > '{r}/'$$.stdout\n\
             printf '%s\\n' \"$0\" \"$@\" > '{r}/'$$.part\n\
             mv '{r}/'$$.part '{r}/'$$.argv\n\
             exec sleep 3600\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
}

/// Waits for a start that is not `not`, and reads its record.
fn record(dir: &Path, not: Option<u32>) -> Record {
    let pid = wait_for("the stand-in's record", || {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().unwrap();
                name.strip_suffix(".argv")?.parse::<u32>().ok()
            })
            .find(|p| Some(*p) != not)
    });
    let read = |what: &str| std::fs::read(dir.join(format!("{pid}.{what}"))).unwrap();
    let text = |what: &str| String::from_utf8(read(what)).unwrap();
    Record {
        pid,
        argv: text("argv").lines().map(String::from).collect(),
        environ: read("environ"),
        stdin: text("stdin").trim_end().into(),
        stdout: text("stdout").trim_end().into(),
    }
}

/// Starts `role` with the stand-in as its program and `leading`, and checks
/// two starts of it: the first, and the one after the first is killed.
fn check_role(role: Role, leading: &[&str]) {
    let dirs = Dirs::new();
    let records = private_dir();
    let program = stand_in(records.path());
    let [_, bin, arg] = role.flags();
    let mut args = dirs.args(role, me());
    args.extend([bin.to_string(), program.display().to_string()]);
    for l in leading {
        args.extend([arg.to_string(), l.to_string()]);
    }
    let ccsd = Ccsd::start(&args, &dirs.socket());
    let session = matches!(role, Role::PgBroker | Role::Proxy).then(|| ccsd.bind_session());

    let first = record(records.path(), None);
    let mut want = vec![program.display().to_string()];
    want.extend(leading.iter().map(|l| l.to_string()));
    want.extend(role.own_arguments(&dirs, session));
    assert_eq!(first.argv, want, "{role:?}");
    assert!(
        first.environ.is_empty(),
        "{role:?} has an environment: {:?}",
        String::from_utf8_lossy(&first.environ)
    );
    assert_eq!(
        (first.stdin.as_str(), first.stdout.as_str()),
        ("/dev/null", "/dev/null"),
        "{role:?}"
    );

    // SAFETY: SIGKILL to the stand-in this test's daemon started.
    unsafe { libc::kill(first.pid as i32, libc::SIGKILL) };
    let second = record(records.path(), Some(first.pid));
    assert_eq!(second.argv, first.argv, "{role:?} restarted differently");
}

#[test]
fn each_child_gets_its_program_its_leading_arguments_and_then_its_own() {
    for role in ROLES {
        check_role(role, &LEADING);
    }
}

#[test]
fn a_program_alone_gets_exactly_the_roles_own_arguments() {
    for role in ROLES {
        check_role(role, &[]);
    }
}

#[test]
fn the_real_broker_started_through_another_program_listens() {
    let dirs = Dirs::new();
    let mut args = dirs.args(Role::PgBroker, me());
    // `/bin/sh -c 'exec "$0" "$@"' ccsd-pg-broker <the broker's own>`.
    args.extend(
        [
            "--pg-broker-bin",
            "/bin/sh",
            "--pg-broker-arg",
            "-c",
            "--pg-broker-arg",
            "exec \"$0\" \"$@\"",
            "--pg-broker-arg",
            (&*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                .unwrap()
                .leak()),
        ]
        .map(String::from),
    );
    let ccsd = Ccsd::start(&args, &dirs.socket());
    ccsd.bind_session();
    let endpoint = dirs
        .endpoint
        .path()
        .join(format!(".s.PGSQL.{SOCKET_NUMBER}"));
    let line = format!("ccsd-pg-broker: listening on {}", endpoint.display());
    let deadline = Instant::now() + LISTEN_WAIT;
    while !ccsd.stderr().contains(&line) {
        assert!(
            Instant::now() < deadline,
            "the broker never listened: {}",
            ccsd.stderr()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let meta = std::fs::symlink_metadata(&endpoint).expect("the endpoint socket");
    assert!(meta.file_type().is_socket(), "{meta:?}");
    UnixStream::connect(&endpoint).expect("connect to the endpoint");
}

#[test]
fn a_leading_argument_without_its_program_flag_leaves_no_store() {
    for role in ROLES {
        let dirs = Dirs::new();
        let [_, bin, arg] = role.flags();
        let mut args = dirs.args(role, me());
        args.extend([arg.to_string(), "cred".into()]);
        let (code, err) = refused(&args, &dirs);
        assert_eq!(code, Some(2), "{role:?}: {err}");
        // The refusal's own line: the usage text names every flag.
        let line = err.lines().next().unwrap_or_default();
        assert!(line.contains(arg) && line.contains(bin), "{role:?}: {line}");
        assert!(!dirs.store.path().join("journal.log").exists(), "{role:?}");
        assert!(dirs.store_is_empty(), "{role:?} touched the store");
        assert!(!dirs.socket().exists(), "{role:?} bound the socket");
    }
}

#[test]
fn a_foreign_broker_uid_is_refused_in_the_new_form_before_the_store() {
    let other = if me() == 4242 { 4243 } else { 4242 };
    let dirs = Dirs::new();
    let mut args = dirs.args(Role::PgBroker, other);
    args.extend(
        [
            "--pg-broker-bin",
            "/bin/true",
            "--pg-broker-arg",
            LEADING[0],
        ]
        .map(String::from),
    );
    let (code, err) = refused(&args, &dirs);
    assert_eq!(code, Some(2), "{err}");
    for word in ["--pg-workload", "CAP_SETUID", "CAP_SETGID"] {
        assert!(
            err.contains(word),
            "the refusal does not name {word}: {err}"
        );
    }
    assert!(err.contains(&other.to_string()), "{err}");
    assert!(
        dirs.store_is_empty(),
        "the refused daemon touched the store"
    );
    assert!(!dirs.socket().exists(), "the refused daemon bound a socket");
}
