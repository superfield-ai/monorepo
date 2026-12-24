//! The daemon runs scheduled rotation (ADR 0007, "Scheduled rotation"; feature
//! `ccsd-daemon-runs-scheduled-rotation`; wire types 160 and 161).
//!
//! HONEST SCOPE. The provider is a FIXTURE: a thread of this test that speaks
//! a plain TCP line protocol on a loopback address (the same one
//! `rotation_process.rs` uses). No real provider, key, host or credential
//! rotation API was used. What runs for real: the shipped `ccsd` daemon with
//! its own timer thread and the system clock, the real `ccsd-provider-broker`
//! binary in its test-only fixture rotation mode, and the real `ccsd-ctl`
//! binary, as child processes over core's Unix socket. Every process runs as
//! this test's UID, so the one administrator and the one broker are the same
//! kernel UID. Not proven: a separation between an administrator account and
//! a broker account, a real provider, a timer across a host suspend, and a
//! Tier 2 schedule through the real daemon (a Tier 2 secret cannot be
//! imported on this development vault, and the refusal is proven in
//! `rotation_schedule_tests.rs`).
//!
//! - `a_real_daemon_rotates_on_schedule_survives_a_restart_and_ctl_lists_it`:
//!   the schedule starts one job on its own, a restart mid-job starts no
//!   second job, the broker finishes it, and many more ticks start nothing.
//! - `defeat_run_a_daemon_that_forgets_finished_windows_starts_a_second_job`:
//!   the same run with `--test-defeat-schedule-window` must fail.
//! - `an_unsupported_schedule_is_refused_shown_by_ctl_and_audited_once`
//! - `the_daemon_refuses_a_bad_schedule_flag_at_start_naming_it`

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::audit::{Action as AuditAction, AuditRecord};

const PATH: &str = "/db/app_rw";
const PROV: &str = "fixture-prov";
const SECRET: &str = "plantedScheduleSecret-4Qx90z-do-not-leak";
const CANDIDATE: &[u8] = b"CANDIDATE-SCHEDULE-MARK-31bd-0001";
const INTERVAL: u64 = 3600;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::Builder::new().prefix("rs").tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

// ---- the fixture provider ---------------------------------------------------

struct Provider {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Provider {
    fn start() -> Provider {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (s, st) = (Arc::clone(&seen), Arc::clone(&stop));
        std::thread::spawn(move || {
            while !st.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let s = Arc::clone(&s);
                        std::thread::spawn(move || serve(conn, &s));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Provider { addr, seen, stop }
    }

    /// How many times the provider was asked for `verb`.
    fn asked(&self, verb: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with(verb))
            .count()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn serve(conn: std::net::TcpStream, seen: &Mutex<Vec<String>>) {
    conn.set_nonblocking(false).unwrap();
    let mut line = String::new();
    let mut r = BufReader::new(conn.try_clone().unwrap());
    if r.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let line = line.trim().to_string();
    seen.lock().unwrap().push(line.clone());
    let reply = match line.split(' ').next().unwrap_or("") {
        "STAGE" => format!("STAGED {}", hex(CANDIDATE)),
        "CANARY" => "PASS".to_string(),
        "RETIRE" => "DONE".to_string(),
        _ => "FAIL".to_string(),
    };
    let mut w = conn;
    let _ = w.write_all(format!("{reply}\n").as_bytes());
}

// ---- processes --------------------------------------------------------------

struct Proc {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Proc {
    fn spawn(mut cmd: Command, ready: Option<&str>) -> Proc {
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        let wants = ready.is_some();
        let ready = ready.map(str::to_string);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if ready.as_deref().is_some_and(|r| line.contains(r)) {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if wants && rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("did not start: {}", stderr.lock().unwrap());
        }
        Proc { child, stderr }
    }

    fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn stop(&mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "a child did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Let the stderr reader drain.
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn ctl_cmd(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ccsd-ctl");
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(stdin);
    drop(input);
    child.wait_with_output().unwrap()
}

fn out_of(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// `name value` blocks, split on blank lines.
fn blocks(out: &str) -> Vec<BTreeMap<String, String>> {
    out.split("\n\n")
        .map(|b| {
            b.lines()
                .filter_map(|l| l.split_once(' '))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>()
        })
        .filter(|m| !m.is_empty())
        .collect()
}

// ---- the world --------------------------------------------------------------

struct World {
    sock_dir: tempfile::TempDir,
    store: tempfile::TempDir,
    ccsd: Proc,
    broker: Option<Proc>,
    provider: Provider,
    args: Vec<String>,
    /// What the daemon logged before its restart.
    earlier: String,
}

fn policy_json(id: &[u8; 16]) -> String {
    format!(
        r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"rot","kind":"allow","actions":["rotate"],"uids":[{}],"paths":["{PATH}"],"tiers":[1]}}]}}"#,
        hex(id),
        me()
    )
}

fn start_ccsd(sock: &Path, args: &[String]) -> Proc {
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
    cmd.arg("--socket").arg(sock).args(args);
    Proc::spawn(cmd, Some("listening on"))
}

fn spawn_broker(sock: &Path, provider: SocketAddr) -> Proc {
    let mut cmd = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-provider-broker")
            .unwrap()
            .leak(),
    );
    cmd.arg("--core-socket")
        .arg(sock)
        .arg("--broker-uid")
        .arg(me().to_string())
        .arg("--rotation-fixture-addr")
        .arg(provider.to_string())
        .arg("--poll-ms")
        .arg("50");
    let b = Proc::spawn(cmd, None);
    std::thread::sleep(Duration::from_millis(300));
    b
}

fn schedule_json(id: &str, path: &str) -> String {
    format!(
        r#"{{"id":"{id}","path":"{path}","actor_uid":{},"anchor":{},"interval_secs":{INTERVAL},"window_secs":{INTERVAL},"max_retries":1,"job_deadline_secs":600,"overlap_secs":5}}"#,
        me(),
        now() - 1
    )
}

impl World {
    /// Phase one imports the secret and applies the policy. Phase two is the
    /// daemon under test. `adapter` names the rotation adapter of the
    /// provider, or none.
    fn new(adapter: bool, defeat: bool, schedule: Option<String>) -> World {
        let (sock_dir, store) = (private_dir(), private_dir());
        let sock = sock_dir.path().join("c.sock");
        let base = |extra: &[String]| {
            let mut a = vec![
                "--allow-uid".to_string(),
                me().to_string(),
                "--test-software-seal".to_string(),
                "--store".to_string(),
                store.path().join("s").display().to_string(),
            ];
            a.extend(extra.iter().cloned());
            a
        };
        let mut first = start_ccsd(
            &sock,
            &base(&["--create-store".into(), "--admin".into(), me().to_string()]),
        );
        let line = first.log();
        let created = line.lines().find(|l| l.contains("created store")).unwrap();
        let id_hex = created.rsplit(' ').next().unwrap().to_string();
        let mut id = [0u8; 16];
        for (i, b) in id.iter_mut().enumerate() {
            *b = u8::from_str_radix(&id_hex[2 * i..2 * i + 2], 16).unwrap();
        }
        let s = sock.to_str().unwrap();
        let pf = store.path().join("policy.json");
        std::fs::write(&pf, policy_json(&id)).unwrap();
        let applied = ctl_cmd(
            &["--socket", s, "policy", "apply", pf.to_str().unwrap()],
            b"",
        );
        assert!(applied.status.success(), "{}", out_of(&applied));
        let imported = ctl_cmd(
            &[
                "--socket",
                s,
                "vault",
                "import",
                "--path",
                PATH,
                "--owner-uid",
                &me().to_string(),
                "--tier",
                "1",
                "--provider",
                PROV,
            ],
            format!("{SECRET}\n").as_bytes(),
        );
        assert!(imported.status.success(), "{}", out_of(&imported));
        first.stop();

        let mut extra = vec![
            "--store-id".to_string(),
            id_hex,
            "--admin".into(),
            me().to_string(),
            "--pg-broker".into(),
            format!("{}={PROV}", me()),
            "--rotation-provider".into(),
            PROV.into(),
            "--rotation-tick-ms".into(),
            "200".into(),
        ];
        if adapter {
            extra.push("--rotation-adapter".into());
            extra.push(format!("{PROV}=fixture-rotation"));
        }
        if let Some(j) = schedule {
            let f = store.path().join("schedule.json");
            std::fs::write(&f, j).unwrap();
            extra.push("--rotation-schedule".into());
            extra.push(f.display().to_string());
        }
        if defeat {
            extra.push("--test-defeat-schedule-window".into());
        }
        let args = base(&extra);
        let ccsd = start_ccsd(&sock, &args);
        World {
            sock_dir,
            store,
            ccsd,
            broker: None,
            provider: Provider::start(),
            args,
            earlier: String::new(),
        }
    }

    fn socket(&self) -> PathBuf {
        self.sock_dir.path().join("c.sock")
    }

    fn ctl(&self, args: &[&str]) -> String {
        let sock = self.socket();
        let mut full = vec!["--socket", sock.to_str().unwrap()];
        full.extend_from_slice(args);
        out_of(&ctl_cmd(&full, b""))
    }

    fn schedule(&self) -> BTreeMap<String, String> {
        blocks(&self.ctl(&["rotation", "schedules"]))
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    fn jobs(&self) -> Vec<BTreeMap<String, String>> {
        blocks(&self.ctl(&["rotation", "show"]))
            .into_iter()
            .filter(|b| b.contains_key("job"))
            .collect()
    }

    fn wait(&self, what: &str, done: impl Fn(&World) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}\nschedule {:?}\njobs {:?}\nccsd: {}",
                self.schedule(),
                self.jobs(),
                self.ccsd.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn restart(&mut self) {
        self.ccsd.stop();
        let log = self.ccsd.log();
        assert!(log.contains("store closed cleanly"), "{log}");
        self.earlier = log;
        self.ccsd = start_ccsd(&self.socket(), &self.args);
    }

    fn audits(&self) -> Vec<AuditRecord> {
        let mut out = Vec::new();
        ccsd_core::journal::replay_readonly(&self.store.path().join("s/journal.log"), |_, a| {
            if let Some(sa) = a {
                out.push(AuditRecord::decode(&sa.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        out
    }
}

// ---- the tests --------------------------------------------------------------

fn scheduled_run(defeat: bool) -> Result<(), String> {
    let mut w = World::new(true, defeat, Some(schedule_json("nightly", PATH)));
    // The broker carries out the orders. The daemon's own timer starts the
    // one job and orders each step: the test never calls `rotation start` or
    // `rotation advance`.
    w.broker = Some(spawn_broker(&w.socket(), w.provider.addr));
    w.wait("a started job", |w| w.jobs().len() == 1);
    let job = w.jobs()[0]["job"].clone();
    let s = w.schedule();
    assert_eq!(s["schedule"], "nightly");
    assert_eq!(s["path"], PATH);
    assert_eq!(s["refusal"], "none", "{s:?}");
    assert!(s["next_due"].parse::<u64>().unwrap() > now(), "{s:?}");
    // The job activates, and the old version stays until the overlap cap ends.
    w.wait("the overlap", |w| {
        w.schedule().get("last_result").map(String::as_str) == Some("overlapping")
    });
    // A restart in the middle of the window, with the job active.
    w.restart();
    w.wait("the schedule after the restart", |w| {
        w.schedule().get("last_result").is_some_and(|r| r != "none")
    });
    let after = w.jobs();
    if after.len() != 1 || after[0]["job"] != job {
        return Err(format!("a restart changed the jobs: {after:?}"));
    }
    // Done, or a second job: either ends the wait.
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let jobs = w.jobs();
        if jobs.len() > 1 {
            return Err(format!("a second job started in the window: {jobs:?}"));
        }
        if w.schedule().get("last_result").map(String::as_str) == Some("complete") {
            break;
        }
        assert!(Instant::now() < deadline, "timed out: {jobs:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let done = w.jobs();
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0]["rotated"], "true", "{:?}", done[0]);
    assert_eq!(w.schedule()["last_job"], job);
    // Many more ticks in the same window. A daemon that forgets a finished
    // window starts a second job here.
    std::thread::sleep(Duration::from_millis(2500));
    let later = w.jobs();
    if later.len() != 1 {
        return Err(format!("a second job started in the window: {later:?}"));
    }
    for verb in ["STAGE", "CANARY", "RETIRE"] {
        if w.provider.asked(verb) != 1 {
            return Err(format!("the provider was asked {verb} more than once"));
        }
    }
    assert!(
        !w.audits()
            .iter()
            .any(|a| a.action == AuditAction::ScheduleRefused as u8),
        "a healthy schedule was refused"
    );
    // The new root never reaches a log or an output.
    let seen = w.ccsd.log();
    assert!(!seen.contains(SECRET) && !seen.contains(&hex(CANDIDATE)));
    // Every timer line was a change, never a per-tick repeat.
    let started = seen.matches("started (job").count();
    assert_eq!(started, 0, "a restart started a job: {seen}");
    assert_eq!(
        w.earlier.matches("started (job").count(),
        1,
        "{}",
        w.earlier
    );
    Ok(())
}

#[test]
fn a_real_daemon_rotates_on_schedule_survives_a_restart_and_ctl_lists_it() {
    scheduled_run(false).unwrap();
}

#[test]
fn defeat_run_a_daemon_that_forgets_finished_windows_starts_a_second_job() {
    let err = scheduled_run(true).expect_err("the defeat run must fail the test");
    assert!(err.contains("second job"), "{err}");
}

#[test]
fn an_unsupported_schedule_is_refused_shown_by_ctl_and_audited_once() {
    // No `--rotation-adapter`: the provider's adapter is unnamed, so the
    // schedule is refused by name on every tick and starts nothing.
    let w = World::new(false, false, Some(schedule_json("nightly", PATH)));
    w.wait("the refusal", |w| {
        w.schedule()
            .get("refusal")
            .is_some_and(|r| r.contains("unsupported_adapter"))
    });
    let s = w.schedule();
    assert_eq!(s["last_result"], "refused", "{s:?}");
    // Many ticks later: still refused, still no job, and one audit record.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(w.jobs().is_empty());
    let n = w
        .audits()
        .iter()
        .filter(|a| a.action == AuditAction::ScheduleRefused as u8)
        .count();
    assert_eq!(n, 1, "a standing refusal fills the journal");
}

#[test]
fn the_daemon_refuses_a_bad_schedule_flag_at_start_naming_it() {
    let dir = private_dir();
    let f = dir.path().join("s.json");
    let run = |extra: &[&str]| {
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(dir.path().join("x.sock"))
            .args(["--allow-uid", &me().to_string()])
            .args(["--test-software-seal", "--store"])
            .arg(dir.path().join("st"))
            .arg("--create-store")
            .args(["--admin", &me().to_string()])
            .args(extra)
            .env_clear()
            .stdin(Stdio::null());
        let o = cmd.output().unwrap();
        (
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let fp = f.to_str().unwrap();
    // An actor that is not an administrator.
    std::fs::write(
        &f,
        schedule_json("n", PATH).replace(&format!("\"actor_uid\":{}", me()), "\"actor_uid\":4242"),
    )
    .unwrap();
    let (code, err) = run(&["--rotation-schedule", fp]);
    assert_eq!(code, Some(2), "{err}");
    assert!(
        err.contains("--rotation-schedule") && err.contains("--admin"),
        "{err}"
    );
    // An interval below the minimum.
    std::fs::write(
        &f,
        schedule_json("n", PATH).replace("3600,\"window", "10,\"window"),
    )
    .unwrap();
    let (code, err) = run(&["--rotation-schedule", fp]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--rotation-schedule"), "{err}");
    // An adapter no coverage list names, and one for a provider not allowed.
    let (code, err) = run(&["--rotation-adapter", "p=nope"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(
        err.contains("--rotation-adapter") && err.contains("nope"),
        "{err}"
    );
    let (code, err) = run(&["--rotation-adapter", "p=fixture-rotation"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("not a --rotation-provider"), "{err}");
    let (code, err) = run(&["--rotation-tick-ms", "5"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--rotation-tick-ms"), "{err}");
}
