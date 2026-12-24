//! `melt deploy` sets up a Postgres password rotation (feature `melt-deploy-starts-pg-broker-in-rotation-mode`,
//! `docs/design/deploy.md`, "Rotating a database password", ccsd ADR 0014).
//!
//! REAL: Postgres from `melt_runtime::testpg`, the shipped `ccsd`, `ccsd-pg-broker` and `ccsd-ctl` binaries as
//! processes, `melt deploy` as a process, and a job on melt-runtime's unprivileged tier whose probe (`tests/fixtures/
//! db_probe.rs`) connects through the broker with no password and asks Postgres who it is. The spec declares
//! `pg_rotation:`. Nothing else starts the rotation-mode broker or makes the role pair: `melt deploy` does, as the
//! runbook's step 5 ceremony did by hand. The rotation is `ccsd-ctl rotation`.
//!
//! The session supervisor (feature `melt-deploy-pg-broker-session-renewal`): the broker's CCSD session lasts 60
//! seconds, and the supervisor `melt deploy` starts renews it and rebinds it after a core restart. The tests wait past
//! the bound, restart core, stop core for longer than the bound, and, as the defeat run, kill the supervisor.
//!
//! The administrator's broker runs under `ccsd-ctl session keep`, the operator's step (feature
//! `ccsd-hand-bound-db-session-renewal`). One test holds a deployment for three session lifetimes and restarts core,
//! and its defeat run starts that broker with `session bind` alone. One denies the rotation broker's session. One runs
//! the runbook's upgrade, recovery and hung-lock steps, read from `platform/docs/operator-runbook.md`.
//!
//! A host restart (feature `melt-pg-supervisor-survives-reboot`) is simulated by killing the supervisor, the broker,
//! the deploy's service, the administrator's broker and core, and `melt deploy resume` is the startup path. Its
//! defeat run turns that path off.
//!
//! NOT PROVEN (evidence tier: advisory): one host UID is CCSD administrator, broker, workload, deployer and test. One
//! Postgres version, a plaintext loopback upstream. The scheduled rotation on the daemon's timer is not run here. No
//! real host is rebooted, and nothing in this tree runs `melt deploy resume` at boot.
//!
//! Defeat run: a deploy whose role pair is missing leaves the rotation failed at stage, with the old login still
//! issued, and the broker's refusal is by name.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;
mod support_ccsd;
mod support_ccsd_proc;

use std::collections::BTreeMap;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use ccsd_core::journal::{replay_readonly, Event};
use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection};
use melt_runtime::testpg::{TestPg, USER};
use melt_runtime::{testreap, Digest, TIER_CAP};
use support::*;
use support_ccsd::{files_holding, me, Dir};
use support_ccsd_proc::{
    ccsd_args, ccsd_bin, ctl_cmd, hex, start_ccsd, text, unhex16, Proc, SealService,
};

const PATH: &str = "/melt/db/app_rw";
const ADMIN_PATH: &str = "/melt/db/postgres";
/// The rotation administrator's vault path: the default `<path>-rotation-admin`.
const ADMIN_ROTATION_PATH: &str = "/melt/db/app_rw-rotation-admin";
const PROV: &str = "melt-pg";
const SCOPE: &str = "connect";
/// The number in each endpoint's socket name. No TCP port is opened.
const SOCKET: u16 = 6571;
const ROLE: &str = "app_rw";

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// `name value` lines of one job, the first job of the output.
fn fields(out: &str) -> BTreeMap<String, String> {
    out.lines()
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_once(' '))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

// ---- the probe ---------------------------------------------------------------

/// The probe as one static binary, compiled once per test binary.
fn probe_binary() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let src = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("tests/fixtures/db_probe.rs");
        let out_dir = Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join(format!("pg-rot-probe-{}", std::process::id()));
        fs::create_dir_all(&out_dir).unwrap();
        let out = out_dir.join("probe");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let status = Command::new(&rustc)
            .args([
                "--edition",
                "2021",
                "-C",
                "opt-level=1",
                "-C",
                "panic=abort",
            ])
            .args(["-C", "target-feature=+crt-static", "-o"])
            .arg(&out)
            .arg(&src)
            .status()
            .unwrap_or_else(|e| panic!("cannot run {rustc} to build the probe: {e}"));
        assert!(status.success(), "building the static probe failed");
        out
    })
}

fn probe_image() -> Image {
    let bin = fs::read(probe_binary()).unwrap();
    let mut image = Image::new(vec![vec![
        Entry::Dir("bin"),
        file("bin/probe", &bin, 0o755),
        Entry::Dir("out"),
    ]]);
    image.entrypoint = vec!["/bin/probe".into()];
    image.env = vec!["PATH=/bin".into()];
    image
}

// ---- the host ----------------------------------------------------------------

/// A live process. A zombie's command line is empty, and a reaped process has none.
fn running(pid: i32) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| !c.is_empty())
}

fn runs_dir() -> PathBuf {
    PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("melt-deploy-pgrot")
}

fn stop_run(dir: &Path) {
    let file = dir.join("src/deploy.yaml");
    if file.exists() {
        let _ = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["deploy", "stop"])
            .arg(&file)
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            .output();
    }
}

struct Run {
    code: i32,
    text: String,
}

struct Names {
    group: String,
    blue: String,
    green: String,
    admin: String,
    db: String,
}

/// One host: a real Postgres with an empty application database, CCSD holding the Postgres administrator's password
/// with that administrator's broker running, and a deploy directory. No role pair, no rotation entry, no application
/// broker: `melt deploy` makes those.
struct Host {
    /// First, so the deploy's broker is stopped while CCSD and Postgres still answer.
    dir: PathBuf,
    n: Names,
    _pg: &'static TestPg,
    sock_dir: Dir,
    store: Dir,
    /// The application broker's endpoint, and the administrator broker's.
    app_ep: Dir,
    adm_ep: Dir,
    ccsd: Option<Proc>,
    ccsd_extra: Vec<String>,
    /// The seal service that holds the store's KEK, kept across core's restarts.
    seal: SealService,
    /// Core was killed, so its next start waits for a responder.
    crashed: bool,
    /// The operator's `ccsd-ctl session keep` command, whose child is the administrator's broker.
    _adm_broker: Option<Proc>,
}

fn pg() -> &'static TestPg {
    static PG: OnceLock<TestPg> = OnceLock::new();
    PG.get_or_init(melt_runtime::testpg::start)
}

fn su(sql: &str) -> String {
    pg().psql(sql).expect("superuser sql")
}

/// A direct login to the real server, never through a broker. `Err` is a refusal.
fn direct(db: &str, user: &str, password: &str) -> Result<String, String> {
    let mut c = Connection::connect(&ConnectOptions {
        host: pg().host.into(),
        port: pg().port,
        user: user.into(),
        password: Redacted::new(password.to_string()),
        database: db.into(),
        timeout: Some(Duration::from_secs(60)),
        statement_timeout: None,
    })
    .map_err(|e| e.to_string())?;
    let rows = c
        .query("select current_user", &[])
        .map_err(|e| e.to_string())?;
    Ok(rows.rows[0][0].clone().unwrap_or_default())
}

/// A passwordless login through the broker socket in `endpoint`. `Ok` is the login Postgres says it is.
fn login_at(endpoint: &Path, user: &str, db: &str) -> Result<String, String> {
    let mut c = Connection::connect(&ConnectOptions {
        host: endpoint.display().to_string(),
        port: SOCKET,
        user: user.into(),
        password: Redacted::new(String::new()),
        database: db.into(),
        timeout: Some(Duration::from_secs(20)),
        statement_timeout: None,
    })
    .map_err(|e| e.to_string())?;
    let rows = c
        .query("select current_user", &[])
        .map_err(|e| e.to_string())?;
    Ok(rows.rows[0][0].clone().unwrap_or_default())
}

fn policy_json(id: &[u8; 16], destination: &str) -> String {
    format!(
        r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"rot","kind":"allow","actions":["rotate"],"uids":[{u}],"paths":["{PATH}"],"tiers":[1]}},{{"id":"db","kind":"allow","actions":["authorize"],"uids":[{u}],"paths":["/melt/**"],"tiers":[1],"max_local_lifetime_secs":60,"scopes":["{SCOPE}"],"destinations":["{destination}"],"delivery_modes":["ccsd-proxy"]}}]}}"#,
        hex(id),
        u = me()
    )
}

impl Host {
    fn new(tag: &str) -> Host {
        let runs = runs_dir();
        fs::create_dir_all(&runs).unwrap();
        testreap::sweep(&runs, stop_run);
        testreap::guard(&runs);
        let dir = runs.join(format!("{}-{tag}", std::process::id()));
        testreap::remove_tree(&dir);
        for d in ["cache", "layout", "src"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let t = format!("{}_{id}", std::process::id());
        let n = Names {
            group: format!("g_{t}"),
            blue: format!("b_{t}"),
            green: format!("n_{t}"),
            admin: format!("a_{t}"),
            db: format!("pdb_{t}"),
        };
        su(&format!("create database {}", n.db));

        let (sock_dir, store, app_ep, adm_ep) = (
            Dir::new("sock"),
            Dir::new("store"),
            Dir::new("app"),
            Dir::new("adm"),
        );
        let upstream = format!("{}:{}", pg().host, pg().port);
        let sock = sock_dir.0.join("core.sock");
        // No software seal is left: the store's KEK lives in a seal service (feature `ccsd-software-seal-retired`).
        let seal = SealService::start(&store.0);
        let mut first = start_ccsd(
            &sock,
            &ccsd_args(
                &store.0,
                &seal,
                &["--create-store".into(), "--admin".into(), me().to_string()],
            ),
        );
        let line = first.log();
        let created = line
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {line}"));
        let store_id = unhex16(created.rsplit(' ').next().unwrap());
        let s = sock.to_str().unwrap();
        let pf = store.0.join("policy.json");
        fs::write(&pf, policy_json(&store_id, &upstream)).unwrap();
        let applied = ctl_cmd(
            &["--socket", s, "policy", "apply", pf.to_str().unwrap()],
            b"",
        );
        assert!(applied.status.success(), "{:?}", text(&applied));
        fs::remove_file(&pf).unwrap();
        // The Postgres administrator's password goes in on standard input, never as an argument.
        let imported = ctl_cmd(
            &[
                "--socket",
                s,
                "vault",
                "import",
                "--path",
                ADMIN_PATH,
                "--owner-uid",
                &me().to_string(),
                "--tier",
                "1",
                "--provider",
                PROV,
            ],
            format!("{}\n", pg().password).as_bytes(),
        );
        assert!(imported.status.success(), "{:?}", text(&imported));
        first.stop();

        let extra = vec![
            "--store-id".to_string(),
            hex(&store_id),
            "--admin".to_string(),
            me().to_string(),
            "--pg-broker".to_string(),
            format!("{}={PROV}", me()),
            "--rotation-provider".to_string(),
            PROV.to_string(),
            // An unclean store starts in reconcile-required until a responder confirms it.
            "--responder".to_string(),
            me().to_string(),
        ];
        let ccsd = start_ccsd(&sock, &ccsd_args(&store.0, &seal, &extra));
        let ccsd_extra = extra;
        let mut h = Host {
            dir,
            n,
            _pg: pg(),
            sock_dir,
            store,
            app_ep,
            adm_ep,
            ccsd: Some(ccsd),
            ccsd_extra,
            seal,
            crashed: false,
            _adm_broker: None,
        };
        h._adm_broker = Some(h.start_admin_broker());
        h
    }

    fn socket(&self) -> PathBuf {
        self.sock_dir.0.join("core.sock")
    }

    /// Stops core, as a crash or an upgrade would. Its sessions are gone when it comes back.
    fn stop_ccsd(&mut self) {
        self.ccsd.take().expect("core runs").stop();
    }

    /// Kills core with SIGKILL, an unclean stop. Core's restart rule then invalidates every session (ccsd ADR 0010),
    /// where a clean stop keeps them.
    fn crash_ccsd(&mut self) {
        let mut p = self.ccsd.take().expect("core runs");
        let _ = p.child.kill();
        let _ = p.child.wait();
        self.crashed = true;
    }

    /// Starts core again on the same store and socket.
    fn start_ccsd_again(&mut self) {
        let _ = fs::remove_file(self.socket());
        let args = ccsd_args(&self.store.0, &self.seal, &self.ccsd_extra);
        self.ccsd = Some(start_ccsd(&self.socket(), &args));
        if std::mem::take(&mut self.crashed) {
            // The responder confirms the unclean store, so core grants again.
            let mut s = std::os::unix::net::UnixStream::connect(self.socket()).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            ccsd_protocol::write_frame(
                &mut s,
                &ccsd_protocol::Frame {
                    request_id: [8; 16],
                    message: ccsd_protocol::Message::ConfirmReconcile,
                },
            )
            .unwrap();
            let reply = ccsd_protocol::read_frame(&mut s).unwrap().message;
            assert!(
                matches!(reply, ccsd_protocol::Message::ControlOk),
                "confirm reconcile: {reply:?}"
            );
        }
    }

    /// What a workload does: a login through the application broker's socket with no password. `Ok` is the login
    /// Postgres says it is.
    fn through_broker(&self) -> Result<String, String> {
        login_at(&self.app_ep.0, ROLE, &self.n.db)
    }

    /// `melt deploy status` for the last deployed spec.
    fn status(&self) -> String {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(["deploy", "status"])
            .arg(self.dir.join("src/deploy.yaml"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            .output()
            .unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    /// Polls `melt deploy status` until a pg_rotation line satisfies `want`, or panics with the last status.
    fn status_until(&self, what: &str, secs: u64, want: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let st = self.status();
            if st
                .lines()
                .filter(|l| l.starts_with("pg_rotation"))
                .any(&want)
            {
                return st;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; status:\n{st}\nsupervisor log: {}",
                self.supervisor_log()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// A responder denies one session.
    fn deny(&self, session: [u8; 16]) {
        let mut s = std::os::unix::net::UnixStream::connect(self.socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        ccsd_protocol::write_frame(
            &mut s,
            &ccsd_protocol::Frame {
                request_id: [6; 16],
                message: ccsd_protocol::Message::SessionDeny {
                    scope_kind: 2,
                    scope_id: session.to_vec(),
                },
            },
        )
        .unwrap();
        let reply = ccsd_protocol::read_frame(&mut s).unwrap().message;
        assert!(
            matches!(reply, ccsd_protocol::Message::ControlOk),
            "deny: {reply:?}"
        );
    }

    fn supervisor_log(&self) -> String {
        fs::read_to_string(self.root().join("pg-rotation/app_rw.supervisor.log"))
            .unwrap_or_default()
    }

    fn supervisor_pid(&self) -> i32 {
        self.pid_in("pg-rotation/app_rw.supervisor.pid")
    }

    fn broker_pid(&self) -> i32 {
        self.pid_in("pg-rotation/app_rw.pid")
    }

    fn pid_in(&self, file: &str) -> i32 {
        fs::read_to_string(self.root().join(file))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// A simulated host restart: every process of the deploy dies at once with SIGKILL, core among them. The files
    /// stay, as they would on disk. Returns the `(supervisor, broker)` pids that ran before.
    fn power_off(&mut self) -> (i32, i32) {
        let (supervisor, broker) = (self.supervisor_pid(), self.broker_pid());
        // The supervisor first, so it cannot start the broker again.
        for pid in [supervisor, broker] {
            assert!(running(pid), "pid {pid} of this deploy does not run");
            // SAFETY: kill on a process this test's deploy started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            let deadline = Instant::now() + Duration::from_secs(10);
            while running(pid) {
                assert!(Instant::now() < deadline, "pid {pid} did not die");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        // The deploy's service, and anything else that names the run directory.
        testreap::reap(&format!("{}/", self.dir.display())).expect("reap the deploy");
        self._adm_broker = None;
        self.crash_ccsd();
        assert!(self.through_broker().is_err(), "a broker still serves");
        (supervisor, broker)
    }

    /// `melt deploy <sub>` for the last deployed spec, not yet run.
    fn melt(&self, sub: &str) -> Command {
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
        cmd.args(["deploy", sub])
            .arg(self.dir.join("src/deploy.yaml"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env(TIER_CAP, "unprivileged");
        cmd
    }

    /// Every running session supervisor and rotation broker of this deploy, found by command line and not by any
    /// pid file: a supervisor names a spec under this run's directory, and a broker listens in the application's
    /// endpoint.
    fn rotation_processes(&self) -> Vec<i32> {
        let spec = fs::canonicalize(self.dir.join("src/deploy.yaml")).unwrap();
        let (spec, endpoint) = (
            spec.display().to_string(),
            self.app_ep.0.display().to_string(),
        );
        fs::read_dir("/proc")
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .filter(|pid| {
                let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let args: Vec<&[u8]> = cmd.split(|b| *b == 0).collect();
                let pair = |a: &[u8], b: &[u8]| args.windows(2).any(|w| w[0] == a && w[1] == b);
                pair(b"pg-supervise", spec.as_bytes()) || pair(b"--socket-dir", endpoint.as_bytes())
            })
            .collect()
    }

    /// `melt deploy resume`, the startup path. `disabled` is the defeat run's switch.
    fn resume(&self, disabled: bool) -> Run {
        let mut cmd = self.melt("resume");
        if disabled {
            cmd.env("MELT_TEST_NO_PG_RESUME", "1");
        }
        // Files, not pipes: nothing the command starts can hold this call open.
        let (out, err) = (self.dir.join("resume.out"), self.dir.join("resume.err"));
        let status = cmd
            .stdout(fs::File::create(&out).unwrap())
            .stderr(fs::File::create(&err).unwrap())
            .status()
            .unwrap();
        Run {
            code: status.code().unwrap(),
            text: format!(
                "{}{}",
                fs::read_to_string(out).unwrap(),
                fs::read_to_string(err).unwrap()
            ),
        }
    }

    /// The workload logs in through the broker within `secs`.
    fn login_until_ok(&self, secs: u64) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            match self.through_broker() {
                Ok(u) => return u,
                Err(e) => assert!(
                    Instant::now() < deadline,
                    "the workload never connected again: {e}\nstatus:\n{}\nsupervisor log: {}",
                    self.status(),
                    self.supervisor_log()
                ),
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn ctl(&self, args: &[&str]) -> Output {
        let sock = self.socket();
        let mut full = vec!["--socket", sock.to_str().unwrap()];
        full.extend_from_slice(args);
        ctl_cmd(&full, b"")
    }

    /// Binds a session for this UID on `path`: `(session, incarnation)`.
    fn bind(&self, path: &str, workload: &str) -> ([u8; 16], [u8; 16]) {
        let digest = format!("sha256:{}", hex(&[7u8; 32]));
        let dest = format!("{}:{}", pg().host, pg().port);
        let o = self.ctl(&[
            "session",
            "bind",
            "--workload",
            workload,
            "--uid",
            &me().to_string(),
            "--path",
            path,
            "--destination",
            &dest,
            "--digest",
            &digest,
            "--scope",
            SCOPE,
            "--lifetime-secs",
            "60",
        ]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "session bind: {out}{err}");
        let words: Vec<&str> = out.split_whitespace().collect();
        let [_, s, _, i] = words.as_slice() else {
            panic!("unexpected bind output {out:?}")
        };
        (unhex16(s), unhex16(i))
    }

    /// The Postgres administrator's own broker on the application database: the one thing the operator runs before
    /// `melt deploy`, as for `melt init-host`. `ccsd-ctl session keep` binds its session and keeps it.
    fn start_admin_broker(&self) -> Proc {
        let upstream = format!("{}:{}", pg().host, pg().port);
        let mut cmd = Command::new(ccsd_bin("ccsd-ctl"));
        cmd.arg("--socket")
            .arg(self.socket())
            .args(["session", "keep", "--workload", "pg-admin"])
            .args(["--uid", &me().to_string(), "--path", ADMIN_PATH])
            .args(["--destination", &upstream])
            .args(["--digest", &format!("sha256:{}", hex(&[7u8; 32]))])
            .args(["--scope", SCOPE, "--"])
            .arg(ccsd_bin("ccsd-pg-broker"));
        self.admin_broker_flags(&mut cmd);
        Proc::spawn(cmd, "listening on")
    }

    /// The flags of the administrator's `ccsd-pg-broker`, without the two that name its session.
    fn admin_broker_flags(&self, cmd: &mut Command) {
        cmd.arg("--core-socket")
            .arg(self.socket())
            .args(["--broker-uid", &me().to_string()])
            .arg("--socket-dir")
            .arg(&self.adm_ep.0)
            .args(["--socket-number", &SOCKET.to_string()])
            .args(["--upstream", &format!("{}:{}", pg().host, pg().port)])
            .args(["--path", ADMIN_PATH, "--database", &self.n.db])
            .args(["--role", USER, "--scope", SCOPE]);
    }

    /// The administrator's broker as the operator started it before `session keep`: `session bind`, then the broker
    /// with the two flags it printed. Nothing renews that session.
    fn start_unrenewed_admin_broker(&self) -> Proc {
        let (session, incarnation) = self.bind(ADMIN_PATH, "pg-admin");
        let mut cmd = Command::new(ccsd_bin("ccsd-pg-broker"));
        cmd.args(["--session-id", &hex(&session)])
            .args(["--incarnation-id", &hex(&incarnation)]);
        self.admin_broker_flags(&mut cmd);
        Proc::spawn(cmd, "listening on")
    }

    /// A login as the Postgres administrator through its broker, with no password.
    fn through_admin_broker(&self) -> Result<String, String> {
        login_at(&self.adm_ep.0, USER, &self.n.db)
    }

    /// The sessions the administrator's `session keep` command said it bound, in order.
    fn admin_sessions(&self) -> Vec<[u8; 16]> {
        let log = self._adm_broker.as_ref().expect("the command runs").log();
        log.lines()
            .filter_map(|l| l.split_once("bound a 60-second session "))
            .map(|(_, rest)| unhex16(rest.split(' ').next().unwrap()))
            .collect()
    }

    /// The session the deploy state records for the rotation broker.
    fn rotation_session(&self) -> [u8; 16] {
        let record = fs::read_to_string(self.root().join("pg-rotation/app_rw.session")).unwrap();
        unhex16(record.split_whitespace().next().unwrap())
    }

    /// How many bind records core's audit holds, refusals included.
    fn binds(&self) -> usize {
        let mut binds = 0;
        replay_readonly(&self.store.0.join("s/journal.log"), |_, a| {
            if let Some(a) = a {
                let record = AuditRecord::decode(&a.bytes).unwrap();
                binds += usize::from(record.action == AuditAction::SessionBind as u8);
            }
            Ok(())
        })
        .unwrap();
        binds
    }

    /// Core renewed `session` at least `least` times, each time before it ended and with an audit record, and never
    /// closed it.
    fn assert_kept(&self, what: &str, session: [u8; 16], least: usize) {
        let mut renewals = Vec::new();
        let mut audited = 0;
        replay_readonly(&self.store.0.join("s/journal.log"), |e, a| {
            match e {
                Event::SessionRenewed { id, expiry, time } if *id == session => {
                    renewals.push((*expiry, *time));
                }
                Event::SessionClosed { id, reason, .. } => {
                    assert!(*id != session, "{what}: core closed it: {reason:?}");
                }
                _ => {}
            }
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                audited += usize::from(
                    r.session_id == session
                        && r.action == AuditAction::SessionRenew as u8
                        && r.outcome == OUTCOME_ALLOWED,
                );
            }
            Ok(())
        })
        .unwrap();
        assert!(renewals.len() >= least, "{what}: {renewals:?}");
        for pair in renewals.windows(2) {
            assert!(pair[1].1 < pair[0].0, "{what}: renewed late: {renewals:?}");
        }
        assert_eq!(audited, renewals.len(), "{what}: unaudited renewals");
    }

    /// The probe job, a hello service at `version`, and the `pg_rotation:` entry. `declare` false is a spec with no
    /// declaration at all.
    fn spec(&self, release: &str, version: &str, declare: bool) -> String {
        let layout = self.dir.join("layout");
        let probe: Digest = write_image(&layout, &probe_image()).digest;
        let hello: Digest = write_image(&layout, &hello_image(version)).digest;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut spec = format!(
            "release: {release}\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt-deploy-test\njobs:\n  - name: probe\n    image: probe@{probe}\n    layout: {layout}\n    volumes: {{out: /out}}\n    timeout_secs: 60\n    env: {{PROBE_ANY_USER: '1'}}\n    database: {{role: {ROLE}, name: {db}, endpoint: {ep}, socket: {SOCKET}}}\nservices:\n  - name: web\n    image: hello@{hello}\n    layout: {layout}\n    env: {{PORT: '{port}'}}\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\n",
            root = self.root().display(),
            layout = layout.display(),
            db = self.n.db,
            ep = self.app_ep.0.display(),
        );
        if declare {
            spec.push_str(&format!(
                "pg_rotation:\n  - role: {ROLE}\n    database: {db}\n    broker: {{endpoint: {ep}, socket: {SOCKET}}}\n    admin: {{role: {USER}, endpoint: {adm}, socket: {SOCKET}}}\n    ccsd_socket: {sock}\n    upstream: '{host}:{port}'\n    path: {PATH}\n    admin_path: {admin_path}\n    group: {g}\n    blue: {b}\n    green: {n}\n    rotation_admin: {a}\n    broker_bin: {bin}\n",
                db = self.n.db,
                ep = self.app_ep.0.display(),
                adm = self.adm_ep.0.display(),
                sock = self.socket().display(),
                host = pg().host,
                port = pg().port,
                admin_path = ADMIN_ROTATION_PATH,
                g = self.n.group,
                b = self.n.blue,
                n = self.n.green,
                a = self.n.admin,
                bin = ccsd_bin("ccsd-pg-broker").display(),
            ));
        }
        spec
    }

    /// [`Host::spec`] with the declaration and no `broker_bin`.
    fn spec_with_the_default_broker(&self) -> String {
        let spec = self.spec("r1", "v1", true);
        let kept: Vec<&str> = spec
            .lines()
            .filter(|l| !l.starts_with("    broker_bin: "))
            .collect();
        assert_eq!(kept.len() + 1, spec.lines().count(), "{spec}");
        kept.join("\n") + "\n"
    }

    /// The words of the command line of the broker the deploy recorded.
    fn broker_words(&self) -> Vec<String> {
        let raw = fs::read(format!("/proc/{}/cmdline", self.broker_pid())).unwrap();
        String::from_utf8(raw)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    }

    fn root(&self) -> PathBuf {
        self.dir.join("runtime")
    }

    fn deploy(&self, spec: &str) -> Run {
        let file = self.dir.join("src/deploy.yaml");
        fs::write(&file, spec).unwrap();
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .arg("deploy")
            .arg(&file)
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            .output()
            .unwrap();
        Run {
            code: out.status.code().unwrap(),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        }
    }

    fn probe_result(&self) -> String {
        String::from_utf8_lossy(
            &fs::read(self.root().join("volumes/probe/out/result")).unwrap_or_default(),
        )
        .into_owned()
    }

    fn can_login(&self, role: &str) -> String {
        su(&format!(
            "select rolcanlogin::text from pg_roles where rolname = '{role}'"
        ))
    }

    fn roles_present(&self) -> String {
        su(&format!(
            "select count(*) from pg_roles where rolname in ('{}', '{}', '{}', '{}')",
            self.n.group, self.n.blue, self.n.green, self.n.admin
        ))
    }

    // ---- the runbook's rotation commands ----

    fn start_job(&self) -> String {
        let o = self.ctl(&[
            "rotation",
            "start",
            PATH,
            "--deadline-secs",
            "600",
            "--overlap-secs",
            "3600",
        ]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "rotation start: {out}{err}");
        fields(&out)["job"].clone()
    }

    fn advance(&self, job: &str, step: &str) -> BTreeMap<String, String> {
        let o = self.ctl(&["rotation", "advance", job, step]);
        let (out, err) = text(&o);
        assert!(o.status.success(), "rotation advance {step}: {out}{err}");
        fields(&out)
    }

    fn wait(
        &self,
        job: &str,
        what: &str,
        done: impl Fn(&BTreeMap<String, String>) -> bool,
    ) -> BTreeMap<String, String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let o = self.ctl(&["rotation", "show", job]);
            let (out, err) = text(&o);
            assert!(o.status.success(), "rotation show: {out}{err}");
            let f = fields(&out);
            if done(&f) {
                return f;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {f:?}\nbroker log: {}",
                fs::read_to_string(self.root().join("pg-rotation/app_rw.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// What core issues for [`PATH`] now, as `(login, password)`, by the same call the broker makes.
    fn issued(&self) -> (String, String) {
        use std::os::unix::net::UnixStream;
        let (session, incarnation) = self.bind(PATH, "issued");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut s = UnixStream::connect(self.socket()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        ccsd_protocol::write_frame(
            &mut s,
            &ccsd_protocol::Frame {
                request_id: [9; 16],
                message: ccsd_protocol::Message::ReleaseToBroker {
                    session_id: session,
                    path: PATH.into(),
                    scopes: vec![SCOPE.into()],
                    destination: Some(format!("{}:{}", pg().host, pg().port)),
                    incarnation_id: incarnation,
                    observed_at: now,
                },
            },
        )
        .unwrap();
        match ccsd_protocol::read_frame(&mut s).unwrap().message {
            ccsd_protocol::Message::BrokerRelease { secret, .. } => {
                let t = String::from_utf8(secret).unwrap();
                let (l, p) = t.split_once(':').expect("login:password");
                (l.to_string(), p.to_string())
            }
            other => panic!("release refused: {other:?}"),
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // Stops the broker `melt deploy` started, by its pid file, while CCSD still runs.
        stop_run(&self.dir);
        if let Err(e) = testreap::reap(&format!("{}/", self.dir.display())) {
            eprintln!("{e}");
        }
        testreap::remove_tree(&self.dir);
    }
}

// ---- the tests ---------------------------------------------------------------

/// Criteria 1 and 2: one `melt deploy` of a spec that declares `pg_rotation:` makes the role pair and starts the
/// broker in rotation mode, the app serves through it, one rotation through `ccsd-ctl` changes the login, and the app
/// serves again. A second deploy provisions nothing and resets no password.
#[test]
fn deploy_provisions_the_pair_starts_the_rotation_broker_and_the_app_serves_before_and_after_a_rotation(
) {
    let h = Host::new("ok");
    assert_eq!(h.roles_present(), "0", "the host starts with no role pair");
    assert!(!h.app_ep.0.join(format!(".s.PGSQL.{SOCKET}")).exists());

    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("pg_rotation app_rw: provisioned"),
        "{}",
        run.text
    );
    assert!(
        run.text.contains("started ccsd-pg-broker in rotation mode"),
        "{}",
        run.text
    );
    // The pair, its group and the administrator exist, and exactly the blue login is active.
    assert_eq!(h.roles_present(), "4");
    assert_eq!(h.can_login(&h.n.blue), "true");
    assert_eq!(h.can_login(&h.n.green), "false");
    assert_eq!(
        su(&format!(
            "select shobj_description(oid, 'pg_authid') from pg_roles where rolname = '{}'",
            h.n.blue
        )),
        "ccsd v1 active"
    );
    assert_eq!(
        su(&format!(
            "select count(*) from pg_roles where rolname = '{}' and rolsuper",
            h.n.admin
        )),
        "0",
        "the rotation administrator is never a superuser"
    );
    // Before: the workload reached Postgres through the broker with no password, as the blue login.
    assert_eq!(h.probe_result(), format!("user={}", h.n.blue));
    let (login, old_pw) = h.issued();
    assert_eq!(login, h.n.blue);
    assert_eq!(direct(&h.n.db, &login, &old_pw), Ok(h.n.blue.clone()));

    // A second deploy finds the roles and the broker. It resets no password and starts nothing.
    let again = h.deploy(&h.spec("r1b", "v1b", true));
    assert_eq!(again.code, 0, "{}", again.text);
    assert!(
        again.text.contains("so nothing was provisioned"),
        "{}",
        again.text
    );
    assert!(
        again.text.contains("a broker already listens"),
        "{}",
        again.text
    );
    assert_eq!(direct(&h.n.db, &login, &old_pw), Ok(h.n.blue.clone()));

    // One rotation, the runbook's commands.
    let job = h.start_job();
    h.advance(&job, "stage");
    h.wait(&job, "staged", |f| {
        f["state"] == "staged" && f["in_flight"] == "none"
    });
    h.advance(&job, "canary");
    h.wait(&job, "canary_passed", |f| f["state"] == "canary_passed");
    assert_eq!(h.advance(&job, "activate")["state"], "active");
    h.advance(&job, "retire");
    let f = h.wait(&job, "complete", |f| f["state"] == "complete");
    assert_eq!(f["provider_status"], "confirmed");
    assert_eq!(f["cleanup_unconfirmed"], "false");

    // After: the old password is refused, blue cannot log in, and the workload serves as the green login.
    let old = direct(&h.n.db, &h.n.blue, &old_pw);
    assert!(old.is_err(), "the old password still logs in: {old:?}");
    assert_eq!(h.can_login(&h.n.blue), "false");
    assert_eq!(h.can_login(&h.n.green), "true");
    let (login, new_pw) = h.issued();
    assert_eq!(login, h.n.green);
    assert_ne!(new_pw, old_pw);
    let run = h.deploy(&h.spec("r2", "v2", true));
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.probe_result(), format!("user={}", h.n.green));

    // No file under the deploy, CCSD's store, the endpoints or the sockets holds a password: not the old, the new or
    // the administrator's. The broker's argv and environment hold none either.
    let admin_pw = pg().password.clone();
    let mut dirs: Vec<&Path> = vec![&h.dir, &h.store.0, &h.app_ep.0, &h.adm_ep.0];
    dirs.push(&h.sock_dir.0);
    for (what, pw) in [("old", &old_pw), ("new", &new_pw), ("admin", &admin_pw)] {
        let mut found: Vec<PathBuf> = Vec::new();
        for d in &dirs {
            found.extend(files_holding(d, pw.as_bytes()));
        }
        // CCSD's store holds the vault's sealed entries, never a password in the clear.
        assert!(found.is_empty(), "the {what} password is in {found:?}");
    }
    let pid: i32 = fs::read_to_string(h.root().join("pg-rotation/app_rw.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    for part in ["cmdline", "environ"] {
        let bytes = fs::read(format!("/proc/{pid}/{part}")).unwrap_or_default();
        for pw in [&old_pw, &new_pw, &admin_pw] {
            assert!(
                !bytes.windows(pw.len()).any(|w| w == pw.as_bytes()),
                "the broker's {part} holds a password"
            );
        }
    }
    // Positive control: the scan finds a planted value.
    let planted = "planted-control-value-0042";
    fs::write(h.app_ep.0.join("planted"), planted).unwrap();
    assert_eq!(files_holding(&h.app_ep.0, planted.as_bytes()).len(), 1);
}

/// An entry with no `broker_bin` starts the broker as the `melt` program itself (feature
/// `melt-dev-starts-ccsd-from-the-melt-program`). `status` knows it and `stop` ends it.
#[test]
fn the_default_broker_is_the_melt_program() {
    let h = Host::new("own");
    let run = h.deploy(&h.spec_with_the_default_broker());
    assert_eq!(run.code, 0, "{}", run.text);
    // First, so a `status` that does not know this broker fails here. Its supervisor would not know it either, and would
    // replace the recorded pid.
    h.status_until("the broker serving", 60, |l| l.contains("broker serving"));
    let words = h.broker_words();
    let melt = fs::canonicalize(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak()).unwrap();
    assert_eq!(
        words[..5],
        [
            &*melt.to_string_lossy(),
            "cred",
            "--no-settings",
            "pg-broker",
            "--core-socket"
        ],
        "{words:?}"
    );
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    let pid = h.broker_pid();
    let stopped = h.melt("stop").output().unwrap();
    assert!(stopped.status.success(), "{:?}", text(&stopped));
    assert!(!running(pid), "the broker still runs");
    assert!(h.rotation_processes().is_empty(), "{:?}", text(&stopped));
}

/// An entry that names CCSD's own `ccsd-pg-broker` as `broker_bin` starts that program, with no leading word.
#[test]
fn a_named_broker_bin_still_starts_that_program() {
    let h = Host::new("named");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    let words = h.broker_words();
    assert_eq!(
        words[..2],
        [
            &*ccsd_bin("ccsd-pg-broker").to_string_lossy(),
            "--core-socket"
        ],
        "{words:?}"
    );
    h.status_until("the broker serving", 60, |l| l.contains("broker serving"));
}

/// Criterion 3: a spec without `pg_rotation:` is unchanged. It makes no role, starts no broker of its own and leaves
/// no state directory, and the workload fails on the missing broker as before.
#[test]
fn a_deploy_without_the_declaration_provisions_nothing_and_starts_no_broker() {
    let h = Host::new("none");
    let run = h.deploy(&h.spec("r1", "v1", false));
    assert_ne!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("no CCSD Postgres broker listens at"),
        "{}",
        run.text
    );
    assert!(!run.text.contains("pg_rotation"), "{}", run.text);
    assert_eq!(h.roles_present(), "0");
    assert!(!h.root().join("pg-rotation").exists());
    assert!(!h.app_ep.0.join(format!(".s.PGSQL.{SOCKET}")).exists());
}

/// Defeat run: a deploy that skips the role pair (here, the green login is gone) leaves the rotation failed at stage
/// with no candidate. The old login is still the one core issues and it still logs in, so the app serves. A deploy
/// then refuses the broken set by the name of the missing role.
#[test]
fn defeat_run_a_missing_role_pair_leaves_the_rotation_failed_and_the_old_login_serving() {
    let h = Host::new("defeat");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    let (login, old_pw) = h.issued();
    assert_eq!(login, h.n.blue);
    // The pair is skipped: the candidate's slot does not exist.
    su(&format!("drop role {}", h.n.green));
    let job = h.start_job();
    h.advance(&job, "stage");
    let f = h.wait(&job, "failed", |f| f["state"] == "failed");
    assert_eq!(f["activated"], "false");
    assert_eq!(f["candidate"], "none");
    assert_eq!(f["provider_status"], "none");
    let (login, pw) = h.issued();
    assert_eq!(login, h.n.blue, "the old login is still issued");
    assert_eq!(pw, old_pw);
    assert_eq!(direct(&h.n.db, &login, &pw), Ok(h.n.blue.clone()));
    // The deploy refuses the broken set by the name of the role that is missing, and changes nothing.
    let again = h.deploy(&h.spec("r2", "v2", true));
    assert_ne!(again.code, 0, "{}", again.text);
    assert!(
        again
            .text
            .contains(&format!("part is missing ({})", h.n.green)),
        "{}",
        again.text
    );
    assert_eq!(h.roles_present(), "3");
}

// ---- the session supervisor (feature `melt-deploy-pg-broker-session-renewal`) ------------------------------------

/// Criterion 1: a broker `melt deploy` started serves past the 60 second session bound, and a restart of core
/// rebinds it with no manual step. The workload is a passwordless login through the broker's socket.
#[test]
fn the_broker_serves_past_the_session_bound_and_a_core_restart_rebinds_it() {
    let mut h = Host::new("renew");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("started the session supervisor"),
        "{}",
        run.text
    );
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    h.status_until("a serving broker", 20, |l| l.contains("broker serving"));

    // Past the bound: 60 seconds plus a margin. Without renewal core refuses the session by then.
    std::thread::sleep(Duration::from_secs(75));
    assert_eq!(
        h.through_broker(),
        Ok(h.n.blue.clone()),
        "the broker stopped serving after the bound: {}",
        h.supervisor_log()
    );
    let st = h.status();
    assert!(st.contains("broker serving"), "{st}");

    // Core crashes and restarts: every session is invalidated. The supervisor binds a new one and restarts the
    // broker.
    let old_pid: i32 = fs::read_to_string(h.root().join("pg-rotation/app_rw.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    h.crash_ccsd();
    h.start_ccsd_again();
    let deadline = Instant::now() + Duration::from_secs(60);
    let served = loop {
        match h.through_broker() {
            Ok(u) => break u,
            Err(e) => assert!(
                Instant::now() < deadline,
                "the broker never served again after a core restart: {e}\nstatus:\n{}\nsupervisor log: {}",
                h.status(),
                h.supervisor_log()
            ),
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    assert_eq!(served, h.n.blue);
    let new_pid: i32 = fs::read_to_string(h.root().join("pg-rotation/app_rw.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(old_pid, new_pid, "a rebound broker is a new process");
    h.status_until("a serving broker after the restart", 20, |l| {
        l.contains("broker serving")
    });
    // And it keeps serving past the new session's bound.
    std::thread::sleep(Duration::from_secs(70));
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
}

/// Criterion 2: when the session cannot be renewed or rebound, the broker stops serving and `melt deploy status`
/// names the failure. Here core is down for longer than the bound. When core comes back, it serves again.
#[test]
fn a_session_that_cannot_be_renewed_stops_the_broker_and_the_status_names_it() {
    let mut h = Host::new("fail");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    h.stop_ccsd();
    let st = h.status_until("a named failure", 120, |l| {
        l.contains("FAILED")
            && l.contains("broker is stopped")
            && l.contains("cannot reach the CCSD")
    });
    assert!(st.contains("app_rw"), "{st}");
    assert!(
        h.through_broker().is_err(),
        "a broker whose session cannot be renewed still serves"
    );
    assert!(
        !h.app_ep.0.join(format!(".s.PGSQL.{SOCKET}")).exists()
            || std::os::unix::net::UnixStream::connect(
                h.app_ep.0.join(format!(".s.PGSQL.{SOCKET}"))
            )
            .is_err(),
        "the broker still listens"
    );
    h.start_ccsd_again();
    let deadline = Instant::now() + Duration::from_secs(60);
    while h.through_broker().is_err() {
        assert!(
            Instant::now() < deadline,
            "no recovery after core returned:\n{}\n{}",
            h.status(),
            h.supervisor_log()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    h.status_until("a serving broker", 20, |l| l.contains("broker serving"));
}

/// Defeat run: with the renewal gone (the supervisor killed) the workload's login fails after the bound, and status
/// names the missing supervisor. This shows the other tests pass because of the supervisor and nothing else.
#[test]
fn defeat_run_without_the_supervisor_the_workload_login_fails_after_the_bound() {
    let h = Host::new("defeat_sup");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    let pid = h.supervisor_pid();
    // SAFETY: kill on the pid of the supervisor this test's deploy started.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    std::thread::sleep(Duration::from_secs(75));
    let after = h.through_broker();
    assert!(
        after.is_err(),
        "the broker served past the bound with no renewal: {after:?}"
    );
    let st = h.status();
    assert!(
        st.contains("FAILED: the session supervisor is not running"),
        "{st}"
    );
}

// ---- a host restart (feature `melt-pg-supervisor-survives-reboot`) -----------------------------------------------

/// Criterion 1: after a simulated host restart, with core started again, `melt deploy resume` brings the supervisor
/// and the broker back from the deploy state, and the workload connects. No redeploy runs: the administrator's broker,
/// which a deploy needs, stays down. A second resume starts nothing, and a stopped deploy is not resumed.
#[test]
fn after_a_simulated_host_restart_resume_brings_the_broker_back_with_no_redeploy() {
    let mut h = Host::new("reboot");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    let (old_supervisor, old_broker) = h.power_off();
    // The endpoint directory goes too, as one on a memory file system would.
    fs::remove_dir_all(&h.app_ep.0).unwrap();
    let st = h.status();
    assert!(
        st.contains("pg_rotation app_rw: FAILED: the session supervisor is not running"),
        "{st}"
    );

    h.start_ccsd_again();
    let resumed = h.resume(false);
    assert_eq!(resumed.code, 0, "{}", resumed.text);
    assert!(
        resumed.text.contains("started the session supervisor"),
        "{}",
        resumed.text
    );
    assert!(!resumed.text.contains("provisioned"), "{}", resumed.text);
    assert_eq!(h.login_until_ok(60), h.n.blue);
    h.status_until("a serving broker after the host restart", 20, |l| {
        l.contains("broker serving")
    });
    let (supervisor, broker) = (h.supervisor_pid(), h.broker_pid());
    assert_ne!(supervisor, old_supervisor);
    assert_ne!(broker, old_broker);

    let again = h.resume(false);
    assert_eq!(again.code, 0, "{}", again.text);
    assert!(
        again.text.contains("session supervisor already runs"),
        "{}",
        again.text
    );
    assert_eq!((h.supervisor_pid(), h.broker_pid()), (supervisor, broker));
    // The resumed supervisor renews: the broker still serves past the session bound.
    std::thread::sleep(Duration::from_secs(70));
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    assert_eq!(h.broker_pid(), broker, "{}", h.supervisor_log());

    // `melt deploy stop` removes the deploy state, so nothing comes back.
    stop_run(&h.dir);
    let stopped = h.resume(false);
    assert_eq!(stopped.code, 0, "{}", stopped.text);
    assert!(
        stopped.text.contains("nothing to resume"),
        "{}",
        stopped.text
    );
    assert!(h.through_broker().is_err(), "a stopped broker came back");
}

/// `resume` and `stop` at once (feature `melt-deploy-resume-serialized-and-documented`): `resume` is paused after the
/// session record is read, by the supervisor it started and still waits for, and `stop` runs meanwhile. Once both
/// exit, no supervisor and no broker of this deploy runs. Needs a debug build, which has the pause point. Defeat run:
/// with the deploy lock off, `stop` finds no supervisor and removes the records, and the paused supervisor then
/// starts a broker that this test finds running.
#[test]
fn resume_and_stop_at_once_leave_no_broker() {
    let mut h = Host::new("race");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    // The control: the scan finds both processes of a deploy, and neither holds the deploy lock's file.
    let (supervisor, broker) = (h.supervisor_pid(), h.broker_pid());
    let mut found = h.rotation_processes();
    found.sort_unstable();
    let mut want = vec![supervisor, broker];
    want.sort_unstable();
    assert_eq!(found, want);
    let lock = h.root().join("pg-rotation.lock");
    for pid in found {
        let held: Vec<PathBuf> = fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .filter_map(|e| fs::read_link(e.ok()?.path()).ok())
            .filter(|t| t.ends_with("pg-rotation.lock"))
            .collect();
        assert!(held.is_empty(), "pid {pid} inherited {held:?}");
    }
    let file = fs::File::open(&lock).unwrap();
    // SAFETY: a non-blocking flock on a descriptor this test owns, released when it is dropped.
    let free = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(free, 0, "the deploy lock is still held after the deploy");
    drop(file);

    h.power_off();
    h.start_ccsd_again();
    let go = h.dir.join("resume.go");
    let spawn = |sub: &str| {
        let mut cmd = h.melt(sub);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if sub == "resume" {
            cmd.env("MELT_TEST_PG_RESUME_PAUSE", &go);
        }
        cmd.spawn().unwrap()
    };
    let resume = spawn("resume");
    let paused = go.with_extension("paused");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !paused.exists() {
        assert!(
            Instant::now() < deadline,
            "resume never reached the pause point: {}",
            h.supervisor_log()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut stop = spawn("stop");
    // Long enough for a stop that does not wait to finish. The pause itself ends after 10 seconds.
    let until = Instant::now() + Duration::from_secs(5);
    while stop.try_wait().unwrap().is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    let stop_ran_through = stop.try_wait().unwrap().is_some();
    fs::write(&go, "").unwrap();
    let resumed = resume.wait_with_output().unwrap();
    let stopped = stop.wait_with_output().unwrap();
    // Many times what a supervisor left behind takes to start a broker.
    std::thread::sleep(Duration::from_secs(5));
    let left: Vec<String> = h
        .rotation_processes()
        .into_iter()
        .map(|p| {
            let cmd = fs::read(format!("/proc/{p}/cmdline")).unwrap_or_default();
            format!("{p}: {}", String::from_utf8_lossy(&cmd).replace('\0', " "))
        })
        .collect();
    assert!(
        left.is_empty(),
        "left running after resume and stop exited (stop finished while resume was paused: {stop_ran_through}): {left:#?}\nresume: {:?}\nstop: {:?}",
        text(&resumed),
        text(&stopped)
    );
    assert!(resumed.status.success(), "{:?}", text(&resumed));
    assert!(stopped.status.success(), "{:?}", text(&stopped));
    assert!(!stop_ran_through, "stop did not wait for resume");
    let out = text(&stopped).0;
    assert!(out.contains("stopped the session supervisor"), "{out}");
    assert!(!h.root().join("pg-rotation/app_rw.session").exists());
    assert!(h.through_broker().is_err(), "a stopped broker serves");
}

/// Criterion 2: `melt deploy status` says `DEGRADED` while a restart is in progress and `FAILED` by name when the
/// supervisor cannot start or cannot get a serving broker. Core coming back then serves with no further step.
#[test]
fn a_restart_in_progress_is_degraded_and_a_restart_that_fails_is_failed_by_name() {
    let mut h = Host::new("restart_fail");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    h.power_off();

    // A supervisor that cannot start: its session record is damaged.
    let record = h.root().join("pg-rotation/app_rw.session");
    let good = fs::read(&record).unwrap();
    fs::write(&record, "damaged\n").unwrap();
    let broken = h.resume(false);
    assert_eq!(broken.code, 1, "{}", broken.text);
    let st = h.status();
    assert!(
        st.contains("pg_rotation app_rw: FAILED: the session supervisor restart failed")
            && st.contains("is malformed"),
        "{st}"
    );
    fs::write(&record, good).unwrap();

    // Core is still down, so the restart is in progress, and then it has failed.
    let resumed = h.resume(false);
    assert_eq!(resumed.code, 0, "{}", resumed.text);
    let st = h.status();
    assert!(
        st.contains("pg_rotation app_rw: DEGRADED: restart in progress"),
        "{st}"
    );
    h.status_until("a named restart failure", 120, |l| {
        l.contains("FAILED: the restart failed") && l.contains("cannot reach the CCSD")
    });
    assert!(h.through_broker().is_err());

    h.start_ccsd_again();
    assert_eq!(h.login_until_ok(60), h.n.blue);
    h.status_until("a serving broker", 20, |l| l.contains("broker serving"));
}

/// Defeat run: with the restart path off, the same host restart leaves status `FAILED` and the workload's login fails,
/// with core back. So the test above passes because of the restart path and nothing else.
#[test]
fn defeat_run_without_the_restart_path_status_says_failed_and_the_login_fails() {
    let mut h = Host::new("defeat_reboot");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    let (old_supervisor, _) = h.power_off();
    h.start_ccsd_again();
    let resumed = h.resume(true);
    assert_eq!(resumed.code, 1, "{}", resumed.text);
    assert!(
        resumed.text.contains("the restart path is disabled"),
        "{}",
        resumed.text
    );
    // The time the working path takes to serve many times over.
    std::thread::sleep(Duration::from_secs(10));
    let login = h.through_broker();
    assert!(login.is_err(), "the workload connected: {login:?}");
    let st = h.status();
    assert!(
        st.contains("pg_rotation app_rw: FAILED: the session supervisor is not running"),
        "{st}"
    );
    assert_eq!(h.supervisor_pid(), old_supervisor, "no supervisor started");
}

// ---- hand-bound and supervised sessions that stay alive (feature `ccsd-hand-bound-db-session-renewal`) ------------

/// Criterion 5: a deployment is held for three session lifetimes with no one touching it. The administrator's broker,
/// bound by `ccsd-ctl session keep`, and the rotation broker `melt deploy` bound both stay serving on the same
/// session, renewed before it ends, and every renewal is audited. Core then crashes and a responder confirms the
/// reconcile: both bind a new session and a login through each works at the end.
#[test]
fn a_deployment_held_for_three_session_lifetimes_keeps_serving_and_rebinds_after_a_core_restart() {
    const LIFETIME: Duration = Duration::from_secs(60);
    let mut h = Host::new("hold");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    let held = Instant::now();
    let (app, admin) = (h.rotation_session(), h.admin_sessions()[0]);
    let brokers = h.broker_pid();

    std::thread::sleep(3 * LIFETIME);
    assert!(held.elapsed() >= 3 * LIFETIME);
    assert_eq!(h.through_admin_broker(), Ok(USER.to_string()));
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    assert_eq!(h.rotation_session(), app, "{}", h.supervisor_log());
    assert_eq!(h.admin_sessions(), [admin]);
    assert_eq!(h.broker_pid(), brokers, "{}", h.supervisor_log());
    // One renewal every 20 seconds, with room for a slow host.
    h.assert_kept("the rotation broker's session", app, 7);
    h.assert_kept("the administrator's session", admin, 7);

    h.crash_ccsd();
    h.start_ccsd_again();
    let deadline = Instant::now() + Duration::from_secs(90);
    while h.rotation_session() == app
        || h.admin_sessions().len() < 2
        || h.through_broker().is_err()
        || h.through_admin_broker().is_err()
    {
        assert!(
            Instant::now() < deadline,
            "not both rebound after the core restart:\n{}\n{}\n{}",
            h.status(),
            h.supervisor_log(),
            h._adm_broker.as_ref().unwrap().log()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    // Past the new sessions' first window.
    std::thread::sleep(LIFETIME + Duration::from_secs(10));
    assert_eq!(h.through_admin_broker(), Ok(USER.to_string()));
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    h.assert_kept("the new rotation session", h.rotation_session(), 2);
    h.assert_kept("the new administrator's session", h.admin_sessions()[1], 2);
    // A deploy reaches Postgres through the administrator's broker.
    let again = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(again.code, 0, "{}", again.text);
    assert!(
        again.text.contains("so nothing was provisioned"),
        "{}",
        again.text
    );
}

/// Defeat run for the held deployment above and the runbook's steps below: the administrator's broker started with
/// `session bind`, which nothing renews. Past the session bound its login is refused and so is a deploy, which reaches
/// Postgres through it. So those two tests pass because `session keep` renews the session.
#[test]
fn defeat_run_an_admin_broker_nothing_renews_refuses_the_login_and_the_deploy_after_the_bound() {
    let mut h = Host::new("defeat_adm");
    // The kept broker ends with its command, and its socket stops answering.
    h._adm_broker = None;
    let socket = h.adm_ep.0.join(format!(".s.PGSQL.{SOCKET}"));
    wait_until("ended the kept broker", 20, || {
        std::os::unix::net::UnixStream::connect(&socket).is_err()
    });
    let bound = Instant::now();
    let _broker = h.start_unrenewed_admin_broker();
    // The control, inside the session's first window: the broker serves.
    assert_eq!(h.through_admin_broker(), Ok(USER.to_string()));
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    std::thread::sleep(Duration::from_secs(75).saturating_sub(bound.elapsed()));
    assert!(bound.elapsed() >= Duration::from_secs(75));
    let login = h
        .through_admin_broker()
        .expect_err("the unrenewed session served");
    assert!(login.contains("refusal 14"), "{login}");
    let again = h.deploy(&h.spec("r2", "v2", true));
    assert_ne!(again.code, 0, "{}", again.text);
    assert!(again.text.contains("cannot log in as"), "{}", again.text);
}

/// A responder's denial of the rotation broker's session ends the broker and is named by the status. Neither the
/// supervisor, nor a `resume` after the supervisor was killed, binds a new session. A person who deploys again does.
#[test]
fn a_denied_session_is_not_rebound_by_the_supervisor_or_by_resume() {
    let h = Host::new("denied");
    let run = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    let (session, broker) = (h.rotation_session(), h.broker_pid());
    let binds = h.binds();
    assert!(running(broker), "no broker runs before the denial");
    h.deny(session);
    let named = |l: &str| l.contains("FAILED") && l.contains("no new session is bound");
    h.status_until("the named denial", 60, named);
    assert!(h.through_broker().is_err(), "a denied broker still serves");
    assert!(!running(broker), "the denied broker still runs");
    // Longer than the supervisor's retry and renewal times together.
    std::thread::sleep(Duration::from_secs(25));
    assert_eq!(h.binds(), binds, "{}", h.supervisor_log());
    assert_eq!(h.rotation_session(), session);

    // The supervisor is gone, as after a reboot. The resumed one asks core and gets the same answer.
    let supervisor = h.supervisor_pid();
    // SAFETY: kill on the pid of the supervisor this test's deploy started.
    unsafe { libc::kill(supervisor, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(10);
    while running(supervisor) {
        assert!(Instant::now() < deadline, "the supervisor did not die");
        std::thread::sleep(Duration::from_millis(20));
    }
    let resumed = h.resume(false);
    assert_eq!(resumed.code, 0, "{}", resumed.text);
    h.status_until("the denial after resume", 60, named);
    assert_ne!(h.supervisor_pid(), supervisor);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(h.binds(), binds, "{}", h.supervisor_log());
    assert!(h.through_broker().is_err(), "a resume gave the access back");

    // The control: a person deploys again, and core binds a new session.
    let again = h.deploy(&h.spec("r1", "v1", true));
    assert_eq!(again.code, 0, "{}", again.text);
    assert_ne!(h.rotation_session(), session);
    assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
}

// ---- the runbook's own steps -------------------------------------------------------------------------------------

static RUNBOOK: std::sync::LazyLock<&str> = std::sync::LazyLock::new(|| {
    &*format!(
        "{}{}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap(),
        "/../../../platform/docs/operator-runbook.md"
    )
    .leak()
});

/// The host tools the two procedures give in running text rather than in a `sh` block.
const HOST_TOOLS: [&str; 3] = ["kill ", "lslocks ", "ps "];

/// One numbered step of a runbook procedure: its text, and the commands it gives, in order.
#[derive(Debug, Default)]
struct Step {
    text: String,
    commands: Vec<String>,
}

/// The numbered steps under the heading `### title` of the runbook. A command is a line of a `sh` block, with a line
/// that ends in a backslash joined to the next one, or an inline code span that runs one of [`HOST_TOOLS`].
fn runbook_steps(runbook: &str, title: &str) -> Vec<Step> {
    let section = runbook
        .split(&format!("\n### {title}\n"))
        .nth(1)
        .unwrap_or_else(|| panic!("the runbook has no procedure {title:?}"));
    let mut steps: Vec<Step> = Vec::new();
    let (mut fence, mut sh, mut joined) = (false, false, String::new());
    for line in section.lines() {
        if line.starts_with("```") {
            sh = !fence && line == "```sh";
            fence = !fence;
            continue;
        }
        if !fence {
            if line.starts_with("##") {
                break;
            }
            let number = line.split_once(". ").map(|(n, _)| n.parse::<usize>());
            if number == Some(Ok(steps.len() + 1)) {
                steps.push(Step::default());
            }
        }
        let Some(step) = steps.last_mut() else {
            continue;
        };
        step.text.push_str(line);
        step.text.push('\n');
        if !fence {
            let spans = line.split('`').skip(1).step_by(2);
            let tools = spans.filter(|s| HOST_TOOLS.iter().any(|t| s.starts_with(t)));
            step.commands.extend(tools.map(str::to_string));
        } else if sh {
            match line.strip_suffix('\\') {
                Some(part) => joined.push_str(part),
                None => {
                    joined.push_str(line);
                    let command = joined.trim();
                    if !command.is_empty() && !command.starts_with('#') {
                        step.commands.push(command.to_string());
                    }
                    joined.clear();
                }
            }
        }
    }
    steps
}

/// The operator's shell: the runbook's parameters, and the installed programs first on `PATH`. A parameter a command
/// names and this shell does not set fails it.
struct Shell(BTreeMap<String, String>);

impl Shell {
    fn command(&self, line: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-u", "-c", line]).env_clear().envs(&self.0);
        cmd
    }

    /// Runs `line`, which must succeed, and returns what it printed.
    fn run(&self, line: &str) -> String {
        let o = self.command(line).stdin(Stdio::null()).output().unwrap();
        let (out, err) = text(&o);
        assert!(o.status.success(), "{line}\n{}\n{out}{err}", o.status);
        format!("{out}{err}")
    }

    fn set(&mut self, name: &str, value: impl ToString) {
        self.0.insert(name.to_string(), value.to_string());
    }
}

/// Puts the four programs into `bin`, over the ones there. `cp` writes them, so no thread of this process holds one
/// open for writing while another starts it.
fn install(bin: &Path) {
    fs::create_dir_all(bin).unwrap();
    let melt = PathBuf::from(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    let mut programs = vec![melt];
    programs.extend(["ccsd", "ccsd-ctl", "ccsd-pg-broker"].map(ccsd_bin));
    for program in programs {
        let to = bin.join(program.file_name().unwrap());
        let _ = fs::remove_file(&to);
        let copied = Command::new("cp").arg(&program).arg(&to).status().unwrap();
        assert!(
            copied.success(),
            "cp {} {}",
            program.display(),
            to.display()
        );
    }
}

fn wait_until(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "never {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A `melt` command this test stopped on purpose. It is ended when the test ends, even when an assertion failed first:
/// a stopped holder of the deploy lock would otherwise make the `melt deploy stop` of the host's cleanup wait for it
/// forever.
struct Hung(Child);

impl std::ops::Deref for Hung {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Hung {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Hung {
    fn drop(&mut self) {
        // SIGKILL ends a stopped process. A holder that already ended is only reaped.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The step says `evidence`, in code marks, and `output` holds it.
fn evidence(step: &Step, quoted: &str, output: &str, printed: &str) {
    let marked = format!("`{quoted}`");
    assert!(step.text.contains(&marked), "the step lacks {marked}");
    assert!(output.contains(printed), "no {printed:?} in:\n{output}");
}

/// `(pid, mode)` of each row step 1's command lists for the deploy lock `lock`.
fn lock_rows(sh: &Shell, command: &str, lock: &str) -> Vec<(i32, String)> {
    // `grep` exits 1 when no row is left.
    let o = sh.command(command).output().unwrap();
    text(&o)
        .0
        .lines()
        .filter(|l| l.split_whitespace().last() == Some(lock))
        .map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            (w[0].parse().unwrap(), w[2].to_string())
        })
        .collect()
}

/// Steps 1 to 3 of the hung-lock procedure on the stopped `holder`: step 1 lists it as the one writer, step 2 shows
/// it stopped and running `named`, and step 3's first command leaves it while its second ends it.
fn end_hung_holder(sh: &mut Shell, hung: &[Step], lock: &str, holder: &mut Child, named: &str) {
    let pid = holder.id() as i32;
    let seen = lock_rows(sh, &hung[0].commands[0], lock);
    let writers: Vec<i32> = seen
        .iter()
        .filter(|r| r.1 == "WRITE")
        .map(|r| r.0)
        .collect();
    assert_eq!(writers, [pid], "{seen:?}");
    sh.set("HOLDER_PID", writers[0]);
    // A process told to stop is still in state `D` while it finishes a disk call, so ask again until it shows `T`.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut looked = sh.run(&hung[1].commands[0]);
    let state = |looked: &str| {
        looked
            .lines()
            .nth(1)
            .and_then(|l| l.split_whitespace().nth(1).map(str::to_owned))
            .unwrap_or_default()
    };
    while !state(&looked).starts_with('T') && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        looked = sh.run(&hung[1].commands[0]);
    }
    assert!(state(&looked).starts_with('T'), "not stopped: {looked}");
    assert!(looked.contains(named), "no {named:?}: {looked}");
    assert!(hung[2].text.contains("after 15 seconds"));
    sh.run(&hung[2].commands[0]);
    std::thread::sleep(Duration::from_secs(15));
    assert!(
        lock_rows(sh, &hung[0].commands[0], lock).contains(&(pid, "WRITE".into())),
        "a stopped holder ended on the first command"
    );
    sh.run(&hung[2].commands[1]);
    wait_until("ended the holder", 15, || {
        holder.try_wait().unwrap().is_some()
    });
    assert!(Path::new(lock).exists());
}

/// Runs `command` while the deploy's process `slow` is stopped, so that `command` waits for it to end with the deploy
/// lock held, and stops `command` there: a holder that hangs.
fn hang(sh: &Shell, first_step: &str, lock: &str, command: &str, slow: i32) -> Hung {
    assert!(running(slow), "pid {slow} of this deploy does not run");
    // SAFETY: a signal to a process this test's deploy started.
    unsafe { libc::kill(slow, libc::SIGSTOP) };
    let child = Hung(
        sh.command(&format!("exec {command}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = child.id() as i32;
    wait_until("took the deploy lock", 60, || {
        lock_rows(sh, first_step, lock).contains(&(pid, "WRITE".into()))
    });
    // SAFETY: kill on the pid of our own child.
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    child
}

/// Criterion 4: "Redeploy after an upgrade" and "Clear a hung deploy lock holder" run as the runbook writes them. The
/// commands are read from `platform/docs/operator-runbook.md` and run in a shell that holds only its parameters.
///
/// The upgrade runs twice: with a clean stop of core, and with the branch of its step 4, where core ends uncleanly
/// (`SIGKILL`) and the reconcile of "Recover after a host restart or a power loss" is confirmed. Step 3 copies the
/// same build over the installed programs. The hung-lock steps run on three holders, each stopped with `SIGSTOP` while
/// it holds the deploy lock: a `melt deploy resume` (at the debug build's pause point), a `melt deploy` and a `melt
/// deploy stop`, and the last two are run again as step 4 says.
///
/// Not run: step 6, which is for a spec that runs the database itself. This test's Postgres runs outside the spec, so
/// it skips the step as the step says.
///
/// Not run: step 1 and step 7 for a spec that uses `melt deploy scheduler` or `melt deploy backup-worker`. Both run on
/// the native provider alone, which the test checks they say of this spec, and the runbook gives no command for the
/// operator's own process supervisor.
#[test]
fn the_runbook_upgrade_and_hung_lock_steps_run_as_written() {
    let runbook = fs::read_to_string(*RUNBOOK).unwrap();
    let upgrade = runbook_steps(&runbook, "Redeploy after an upgrade");
    let recover = runbook_steps(&runbook, "Recover after a host restart or a power loss");
    let hung = runbook_steps(&runbook, "Clear a hung deploy lock holder");
    let shape = |s: &[Step]| s.iter().map(|s| s.commands.len()).collect::<Vec<_>>();
    assert_eq!(shape(&upgrade), [1, 2, 0, 0, 1, 1, 2], "{upgrade:#?}");
    assert!(upgrade[5]
        .text
        .contains("Skip this step when the database runs outside the spec."));
    assert_eq!(shape(&recover), [0, 0, 1, 1], "{recover:#?}");
    assert_eq!(shape(&hung), [1, 1, 2, 2], "{hung:#?}");

    let mut h = Host::new("runbook");
    // The operator's own command starts the administrator's broker below.
    h._adm_broker = None;
    let bin = h.dir.join("bin");
    install(&bin);
    let start_core = |h: &Host| {
        let _ = fs::remove_file(h.socket());
        let mut cmd = Command::new(bin.join("ccsd"));
        cmd.arg("--socket")
            .arg(h.socket())
            .args(ccsd_args(&h.store.0, &h.seal, &h.ccsd_extra));
        Proc::spawn(cmd, "listening on")
    };
    h.stop_ccsd();
    h.ccsd = Some(start_core(&h));

    let spec_file = h.dir.join("src/deploy.yaml");
    let spec = h.spec("r1", "v1", true).replace(
        &ccsd_bin("ccsd-pg-broker").display().to_string(),
        &bin.join("ccsd-pg-broker").display().to_string(),
    );
    fs::write(&spec_file, spec).unwrap();
    let mut sh = Shell(BTreeMap::new());
    sh.set("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    sh.set("XDG_CACHE_HOME", h.dir.join("cache").display());
    sh.set(TIER_CAP, "unprivileged");
    sh.set("SPEC", spec_file.display());
    sh.set("RUNTIME_ROOT", h.root().display());
    sh.set("CCSD_SOCKET", h.socket().display());
    sh.set("PATH_PG_ADMIN", ADMIN_PATH);
    sh.set("PG_DATABASE", &h.n.db);
    sh.set("PG_ADMIN_ROLE", USER);
    sh.set("ADMIN_ENDPOINT", h.adm_ep.0.display());
    sh.set("ADMIN_SOCKET", SOCKET);
    // Step 5 gives a value or a way to find each of the four flags that name the session.
    let step5 = &upgrade[4];
    for flag in ["--workload", "--uid", "--destination", "--digest"] {
        assert!(step5.commands[0].contains(flag), "{flag}: {step5:#?}");
        assert!(step5.text.contains(&format!("- `{flag}`: ")), "{flag}");
    }
    let find = "grep upstream $SPEC";
    assert!(step5.text.contains(&format!("`{find}`")), "{step5:#?}");
    let upstream = sh.run(find);
    sh.set("PG_ADDR", upstream.split('\'').nth(1).expect(&upstream));
    // The administrator's broker, started as step 5 writes it, then a first deploy.
    let keep = |sh: &Shell| {
        let line = format!("exec {}", step5.commands[0]);
        Proc::spawn_with_env(sh.command(&line), "listening on")
    };
    h._adm_broker = Some(keep(&sh));
    sh.run(&upgrade[6].commands[0]);

    // Steps 1 and 7 name the scheduler and the backup worker "if the spec uses them". This spec cannot: both commands
    // run on the native provider alone, and say so.
    assert!(upgrade[0].text.contains("if the spec uses them"));
    for sub in ["scheduler", "backup-worker"] {
        let o = sh
            .command(&format!("melt deploy {sub} $SPEC"))
            .output()
            .unwrap();
        let (out, err) = text(&o);
        assert!(!o.status.success(), "{sub}: {out}{err}");
        assert!(
            format!("{out}{err}").contains("runs on the native provider"),
            "{sub}: {out}{err}"
        );
    }

    let admin_socket = h.adm_ep.0.join(format!(".s.PGSQL.{SOCKET}"));
    for unclean in [false, true] {
        // Step 1.
        let out = sh.run(&upgrade[0].commands[0]);
        assert!(out.contains("stopped the session supervisor"), "{out}");
        assert!(h.rotation_processes().is_empty(), "{out}");
        // Step 2.
        let mut keeper = h._adm_broker.take().expect("the administrator's command");
        sh.set("KEEP_PID", keeper.child.id());
        sh.set("CCSD_PID", h.ccsd.as_ref().unwrap().child.id());
        sh.run(&upgrade[1].commands[0]);
        wait_until("ended the administrator's broker", 20, || {
            keeper.child.try_wait().unwrap().is_some()
                && std::os::unix::net::UnixStream::connect(&admin_socket).is_err()
        });
        let mut core = h.ccsd.take().unwrap();
        if unclean {
            // Core ends with no clean stop, as in a power loss.
            core.child.kill().unwrap();
            core.child.wait().unwrap();
        } else {
            sh.run(&upgrade[1].commands[1]);
            let mut status = None;
            wait_until("stopped core", 30, || {
                status = core.child.try_wait().unwrap();
                status.is_some()
            });
            assert!(upgrade[1].text.contains("`ccsd` exits 0"));
            assert_eq!(status.unwrap().code(), Some(0), "{}", core.log());
        }
        // Step 3, with the same build, and step 4.
        install(&bin);
        h.ccsd = Some(start_core(&h));
        if unclean {
            // "If it asks for a reconcile, follow steps 2 and 3" of the recovery.
            assert!(upgrade[3].text.contains("follow steps 2 and 3 of"));
            let asks = "a responder must run ccsd-ctl reconcile confirm";
            let core = h.ccsd.as_ref().unwrap();
            wait_until("asked for a reconcile", 30, || {
                core.log().contains(asks) && core.log().contains("unclean shutdown")
            });
            evidence(&recover[0], asks, &core.log(), asks);
            evidence(
                &recover[0],
                "unclean shutdown",
                &core.log(),
                "unclean shutdown",
            );
            let confirmed = sh.run(&recover[2].commands[0]);
            let said = "reconcile confirmed. No session was revived and no denial was lifted.";
            evidence(&recover[2], said, &confirmed, said);
        }
        // Step 5.
        let kept = keep(&sh);
        wait_until("renewed the administrator's session", 40, || {
            kept.log().contains("renewed session")
        });
        for said in ["bound a 60-second session", "renewed session"] {
            evidence(step5, said, &kept.log(), said);
        }
        h._adm_broker = Some(kept);
        // Step 7.
        let deployed = sh.run(&upgrade[6].commands[0]);
        for (quoted, printed) in [
            ("so nothing was provisioned", "so nothing was provisioned"),
            (
                "started ccsd-pg-broker in rotation mode",
                "started ccsd-pg-broker in rotation mode",
            ),
            ("release <label> is running", "release r1 is running"),
        ] {
            evidence(&upgrade[6], quoted, &deployed, printed);
        }
        let status = sh.run(&upgrade[6].commands[1]);
        evidence(&upgrade[6], "broker serving", &status, "broker serving");
        assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    }

    // A holder that hangs: the supervisor and the broker die, as after a crash, and the `resume` that starts them
    // again is stopped while it holds the lock. The supervisor it started then waits for the lock.
    for pid in [h.supervisor_pid(), h.broker_pid()] {
        assert!(running(pid), "pid {pid} of this deploy does not run");
        // SAFETY: kill on a process this test's deploy started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        wait_until("killed a process of the deploy", 10, || !running(pid));
    }
    let go = h.dir.join("resume.go");
    let mut resume = Hung(
        Command::new(bin.join("melt"))
            .args(["deploy", "resume"])
            .arg(&spec_file)
            .env_clear()
            .envs(&sh.0)
            .env("MELT_TEST_PG_RESUME_PAUSE", &go)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until("paused the resume", 30, || {
        go.with_extension("paused").exists()
    });
    // SAFETY: kill on the pid of our own child.
    unsafe { libc::kill(resume.id() as i32, libc::SIGSTOP) };
    fs::write(&go, "").unwrap();
    let lock = h.root().join("pg-rotation.lock").display().to_string();
    wait_until("listed a waiter", 30, || {
        lock_rows(&sh, &hung[0].commands[0], &lock)
            .iter()
            .any(|r| r.1 == "WRITE*")
    });
    end_hung_holder(&mut sh, &hung, &lock, &mut resume, "deploy resume");
    // Step 4: the waiter takes the lock, and `resume` is run again.
    let ended = resume.id() as i32;
    wait_until("let the waiter take the lock", 60, || {
        lock_rows(&sh, &hung[0].commands[0], &lock)
            .iter()
            .all(|r| r.0 != ended && r.1 != "WRITE*")
    });
    let serves = |sh: &Shell, h: &Host| {
        let mut status = String::new();
        wait_until("served again", 60, || {
            status = sh.run(&hung[3].commands[1]);
            status.contains("broker serving")
        });
        evidence(&hung[3], "broker serving", &status, "broker serving");
        assert_eq!(h.through_broker(), Ok(h.n.blue.clone()));
    };
    sh.run(&hung[3].commands[0]);
    serves(&sh, &h);

    // Step 4 for a `melt deploy` and a `melt deploy stop` that hang: each is ended by steps 1 to 3 and run again.
    // The first waits for a supervisor that is stopped, the second for a broker that is.
    assert!(hung[3].text.contains("run that command again"));
    let first = &hung[0].commands[0];
    let deploy = &upgrade[6].commands[0];
    let mut hung_deploy = hang(&sh, first, &lock, deploy, h.supervisor_pid());
    end_hung_holder(&mut sh, &hung, &lock, &mut hung_deploy, "deploy ");
    let again = sh.run(deploy);
    assert!(
        again.contains("release r1: nothing to change, every service runs"),
        "{again}"
    );
    serves(&sh, &h);
    let stop = &upgrade[0].commands[0];
    let mut hung_stop = hang(&sh, first, &lock, stop, h.broker_pid());
    end_hung_holder(&mut sh, &hung, &lock, &mut hung_stop, "deploy stop");
    let again = sh.run(stop);
    assert!(again.contains("broker"), "{again}");
    assert!(h.rotation_processes().is_empty(), "{again}");
    assert!(h.through_broker().is_err(), "a stopped broker serves");
}
