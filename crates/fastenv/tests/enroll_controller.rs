// The operator enrolls a controller principal by pid (feature `fastenv-operator-enroll-controller-by-pid`).
//
// Canonical docs: "The controller enrollment, as implemented" in crates/fastenv/docs/service-seam.md, and
// runtime chapter 9, "Socket access and principal assignment".
//
// REAL: a `wire_server::Server` on a real journal, serving its real version 1 socket behind the real
// socket grant gate; the real operator socket (`watcher_token::bind`, `watcher_token::serve_record`)
// answering over a real Unix socket; the shipped `fastenv enroll-controller` binary as its own process;
// stand-in workers that are real processes (this test binary re-executed), started BEFORE they are
// enrolled, pinned through `/proc`. The server's own refusals (`token-audience-mismatch`,
// `operation-not-granted`) are what the assertions read.
//
// FIXTURE: the cgroup host (`wire_server::fixture::Host`). The server runs in this process. Advisory,
// development host. The shipped `fastenv serve` is exercised by
// `the_shipped_serve_enrolls_a_worker_that_started_first` where the host delegates a cgroup subtree.
//
// - `a_worker_that_started_first_is_enrolled_by_pid_and_only_it_is_admitted`
// - `a_refused_enrollment_names_its_reason_and_enrolls_nothing`
// - `re_enrolling_a_principal_replaces_only_its_own_enrollment`
// - `defeat_run_without_the_cgroup_check_a_workload_is_enrolled`
// - `the_fastenv_command_writes_the_token_private_and_refuses_an_unrecorded_principal`
// - `the_shipped_serve_enrolls_a_worker_that_started_first`
//
// Replica families and the token cap (feature `fastenv-grant-token-fits-long-holds`), through the
// shipped commands and the real operator file loader.
//
// - `an_oversized_controller_grant_is_refused_at_enrollment_by_size`
// - `a_controllers_entry_with_a_replica_family_admits_its_replicas`
//
// The native deploy token (feature `fastenv-operator-native-deploy-token`). REAL as above, plus the
// shipped `fastenv run-enrolled` and `fastenv unenroll-controller` binaries and, for the grant-tier job, the
// fixture launcher of `support/agent_rig.rs` (`CapturingHold`: a forked child held at the barrier, no
// namespace, no isolation). This test process is the deploy controller, enrolled by pid. The operator file
// record is parsed by the real `OperatorConfig`.
//
// - `a_controller_recorded_with_the_grant_tier_starts_a_grant_tier_job`
// - `a_controller_recorded_without_tiers_is_refused_the_grant_tier`
// - `defeat_run_dropping_the_recorded_tier_the_grant_tier_job_is_not_granted`
// - `run_enrolled_writes_the_token_before_the_command_runs_and_never_prints_it`
// - `run_enrolled_refused_never_runs_the_command`
// - `defeat_run_releasing_before_the_token_is_written_the_command_finds_no_token`
// - `unenroll_controller_refuses_the_principals_tokens_and_no_other`
// - `unenroll_controller_from_a_foreign_peer_is_refused`
//
// Renewal (feature `fastenv-run-enrolled-renews-its-token`), through the shipped command with this binary
// as the held command, except the defeat run, which calls the library.
//
// - `run_enrolled_renew_replaces_the_token_before_it_expires`
// - `run_enrolled_without_renew_expires_as_before`
// - `a_refused_renewal_is_logged_and_the_command_runs_on`
// - `a_renewal_issues_only_to_the_process_enrolled_now`
// - `defeat_run_renewal_writing_in_place_exposes_a_torn_token`
//
// The CCSD destination (feature `fastenv-deploy-token-from-ccsd`), through the shipped command. FIXTURE
// besides the above: the CCSD socket is a double in this process that speaks `ccsd-protocol` and answers
// `SecretStore` only. It keeps no store and applies no policy.
//
// - `run_enrolled_stores_the_token_in_ccsd_before_the_command_runs`
// - `run_enrolled_refused_store_never_runs_the_command`
// - `run_enrolled_renew_stores_each_new_token_in_ccsd`
// - `a_refused_renewal_store_is_logged_and_the_command_runs_on`
// - `run_enrolled_takes_exactly_one_token_destination`

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::{host_boot_id, HoldLauncher};
use fastenv::socket_grant::{Admit, Grant, Peer, PeerProof, StreamPeer};
use fastenv::watcher_token::{self, EnrollRequest, Record};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

#[path = "support/not_run.rs"]
mod not_run;

#[path = "support/agent_rig.rs"]
mod agent_rig;
use agent_rig::{digest, uuid, CapturingHold};

const WORKER: &str = "platform-worker";
const OTHER: &str = "second-worker";

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("fe-ec-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// The grant a recorded controller's token carries: the `operation` read and nothing else.
fn grant() -> Grant {
    Grant {
        ops: BTreeSet::from(["operation".to_owned()]),
        ..Grant::default()
    }
}

fn record() -> Record {
    Record {
        volumes: BTreeMap::new(),
        watchers: BTreeSet::new(),
        controllers: BTreeMap::from([(WORKER.to_owned(), grant()), (OTHER.to_owned(), grant())]),
        jobs: BTreeMap::new(),
    }
}

struct Rig {
    root: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    v1: PathBuf,
    operator: PathBuf,
}

fn rig(tag: &str, tweak: impl FnOnce(&mut wire_server::Config)) -> Rig {
    rig_full(
        tag,
        tweak,
        |dir| Arc::new(PlainHold { dir, defeat: None }),
        record(),
    )
}

fn rig_full(
    tag: &str,
    tweak: impl FnOnce(&mut wire_server::Config),
    hold: impl FnOnce(PathBuf) -> Arc<dyn HoldLauncher>,
    rec: Record,
) -> Rig {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let root = private_dir(tag);
    let host = fixture::Host::new(&root.path().join("host")).unwrap();
    let job = root.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        root.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    tweak(&mut cfg);
    let server = wire_server::Server::open(cfg, hold(job), Box::new(host.probe())).unwrap();
    let v1 = root.path().join("v1.sock");
    let listener = fastenv::service::bind(&v1).unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });
    let operator = root
        .path()
        .join("op")
        .join("operator")
        .join("operator.sock");
    let listener = watcher_token::bind(&operator).unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = watcher_token::serve_record(listener, serving, rec);
    });
    std::mem::forget(host);
    Rig {
        root,
        server,
        v1,
        operator,
    }
}

/// One request line on the version 1 socket, presenting `token`.
fn call_on(v1: &Path, token: &str, mut line: Value) -> Value {
    let s = UnixStream::connect(v1).unwrap();
    line["protocol"] = json!(1);
    line["token"] = json!(token);
    let mut w = s.try_clone().unwrap();
    writeln!(w, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s.take(1 << 20)).read_line(&mut out).unwrap();
    serde_json::from_str(&out).unwrap()
}

fn operation_query() -> Value {
    json!({"query": "operation", "request": "00000000-0000-4000-8000-000000000001"})
}

fn snapshot_query() -> Value {
    json!({"query": "attest_snapshot"})
}

fn text(v: &Value) -> String {
    v.to_string()
}

/// A reply the gate let through the token and grant checks: whatever else it says, it is not one of the
/// gate's refusals.
fn admitted(v: &Value) -> bool {
    let t = text(v);
    !t.contains("token-audience-mismatch")
        && !t.contains("token-invalid")
        && !t.contains("operation-not-granted")
        && !t.contains("token-expired")
        && !t.contains("grant-revoked")
}

impl Rig {
    fn enroll(&self, principal: &str, pid: u32) -> Result<watcher_token::IssuedToken, String> {
        watcher_token::request_enroll(&self.operator, principal, pid, None)
    }
    fn usable(&self, principal: &str) -> usize {
        self.server
            .authority()
            .usable_tokens_of_job(principal)
            .len()
    }
}

// ---- the stand-in worker ---------------------------------------------------------------------

/// A worker that is a real process: it starts, then for each line on its stdin it reads the token file
/// named on the line (it need not exist yet) and asks the server two questions. It is this test binary
/// re-executed, as `runtime_watchdog.rs` does.
#[test]
fn enroll_controller_worker_helper() {
    let Ok(v1) = std::env::var("FASTENV_EC_V1") else {
        return;
    };
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line.unwrap();
        let token = match std::fs::read_to_string(line.trim()) {
            Ok(t) => t.trim().to_owned(),
            Err(e) => {
                println!("{}", json!({"no_token_file": e.to_string()}));
                continue;
            }
        };
        let a = call_on(Path::new(&v1), &token, operation_query());
        let b = call_on(Path::new(&v1), &token, snapshot_query());
        println!("{}", json!({"operation": a, "snapshot": b}));
    }
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
}

impl Worker {
    /// Start a worker that knows the socket and nothing else: no token, no enrollment.
    fn start(v1: &Path) -> Worker {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "enroll_controller_worker_helper", "--nocapture"])
            .env("FASTENV_EC_V1", v1)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut w = Worker { child, stdin, out };
        // The test harness prints its own banner lines first: nothing to skip, the helper only answers lines.
        w.wait_ready();
        w
    }

    fn wait_ready(&mut self) {
        // Ask for a token file that cannot exist: the helper answers once it is running.
        let reply = self.ask(Path::new("/nonexistent-fastenv-ec-token"));
        assert!(reply.get("no_token_file").is_some(), "{reply}");
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The helper reads `token_file` and calls the server with what it holds.
    fn ask(&mut self, token_file: &Path) -> Value {
        writeln!(self.stdin, "{}", token_file.display()).unwrap();
        loop {
            let mut line = String::new();
            let n = self.out.read_line(&mut line).unwrap();
            assert!(n > 0, "the worker exited");
            if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                if v.get("operation").is_some() || v.get("no_token_file").is_some() {
                    return v;
                }
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn gone_pid() -> u32 {
    let mut c = Command::new("/bin/true").spawn().unwrap();
    let pid = c.id();
    c.wait().unwrap();
    pid
}

/// What a test needs that puts the job cgroup root at its own cgroup: the root `/` names no job root.
const NEEDS_OWN_CGROUP: &str =
    "the test process in a cgroup below the root: /proc/self/cgroup reads \
     `0::/` here, as in a container with its own cgroup namespace";

fn my_cgroup() -> String {
    let text = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .expect("a cgroup v2 line")
        .to_owned()
}

// ---- tests -----------------------------------------------------------------------------------

#[test]
fn a_worker_that_started_first_is_enrolled_by_pid_and_only_it_is_admitted() {
    let r = rig("ok", |_| {});
    let token_file = r.root.path().join("worker.token");
    let mut worker = Worker::start(&r.v1);

    // Before the operator acts there is no token file: the worker is told so, and nothing is enrolled.
    assert!(worker.ask(&token_file).get("no_token_file").is_some());
    assert_eq!(r.usable(WORKER), 0);

    // The worker's pid was unknown until it started. The operator names it now.
    let t = r.enroll(WORKER, worker.pid()).expect("enrolled");
    assert!(!format!("{t:?}").contains(t.token.expose()));
    watcher_token::write_token_file(&token_file, &t.token).unwrap();

    let seen = worker.ask(&token_file);
    assert!(
        admitted(&seen["operation"]),
        "the worker holds the grant its record names: {seen}"
    );
    // The grant is the record's, never wider: the watcher read is not in it.
    assert!(
        text(&seen["snapshot"]).contains("operation-not-granted"),
        "{seen}"
    );

    // The same token from a second process (this one) is refused: the token is bound to the pid.
    let second = call_on(&r.v1, t.token.expose(), operation_query());
    assert!(
        text(&second).contains("token-audience-mismatch"),
        "{second}"
    );
}

#[test]
fn a_refused_enrollment_names_its_reason_and_enrolls_nothing() {
    let r = rig("refused", |_| {});
    let reason = |res: Result<watcher_token::IssuedToken, String>| res.expect_err("refused");

    // A principal outside the controllers record.
    let why = reason(r.enroll("stranger", std::process::id()));
    assert!(
        why.contains(watcher_token::CONTROLLER_NOT_RECORDED),
        "{why}"
    );
    // A watcher is not a controller either.
    let why = reason(r.enroll("ccsd-watcher", std::process::id()));
    assert!(
        why.contains(watcher_token::CONTROLLER_NOT_RECORDED),
        "{why}"
    );

    // A pid that is gone.
    let why = reason(r.enroll(WORKER, gone_pid()));
    assert!(
        why.contains(watcher_token::CONTROLLER_PROCESS_REFUSED),
        "{why}"
    );

    // A pid of another uid, where the host has one (pid 1 on a plain host).
    let me = unsafe { libc::getuid() };
    let other_uid_pid = std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .find(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/status"))
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("Uid:"))
                        .and_then(|l| l.split_whitespace().next()?.parse::<u32>().ok())
                })
                .is_some_and(|u| u != me)
        });
    match other_uid_pid {
        Some(pid) => {
            let why = reason(r.enroll(WORKER, pid));
            assert!(why.contains("host-account-unauthorized"), "{why}");
        }
        None => eprintln!(
            "part of the test not run: another-uid refusal: this host shows no process of another uid"
        ),
    }

    // A malformed or unknown verb.
    let s = UnixStream::connect(&r.operator).unwrap();
    let mut w = s.try_clone().unwrap();
    writeln!(
        w,
        r#"{{"verb":"enroll-everyone","principal":"{WORKER}","pid":1}}"#
    )
    .unwrap();
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).unwrap();
    assert!(out.contains("request-malformed"), "{out}");

    assert_eq!(r.usable(WORKER), 0, "nothing was enrolled or issued");
}

#[test]
fn a_pid_inside_the_job_cgroup_root_is_refused_by_name() {
    // The server's job root is the cgroup this test process runs in, so this process stands where a
    // workload of the daemon would. In process, past the operator-peer check.
    let mine = my_cgroup();
    crate::not_run_without!(mine != "/", NEEDS_OWN_CGROUP);
    let r = rig("job", |c| c.reported_cgroup_root = mine.clone());
    let req = EnrollRequest {
        verb: watcher_token::ENROLL_CONTROLLER.into(),
        principal: WORKER.into(),
        pid: std::process::id(),
        ttl_secs: None,
        renew: false,
    };
    let why = watcher_token::enroll_controller(&r.server, &record().controllers, &req)
        .expect_err("refused");
    assert_eq!(why.reason, watcher_token::CONTROLLER_PROCESS_REFUSED);
    assert_eq!(r.usable(WORKER), 0);
}

#[test]
fn defeat_run_without_the_cgroup_check_a_workload_is_enrolled() {
    let mine = my_cgroup();
    crate::not_run_without!(mine != "/", NEEDS_OWN_CGROUP);
    let r = rig("defeat", |c| c.reported_cgroup_root = mine.clone());
    let req = EnrollRequest {
        verb: watcher_token::ENROLL_CONTROLLER.into(),
        principal: WORKER.into(),
        pid: std::process::id(),
        ttl_secs: None,
        renew: false,
    };
    let controllers = record().controllers;
    // Undefeated: refused, nothing issued.
    assert!(watcher_token::enroll_controller(&r.server, &controllers, &req).is_err());
    assert_eq!(r.usable(WORKER), 0);
    // Defeated: the workload is enrolled and its token admitted. The cgroup check is what refuses it.
    let t = watcher_token::enroll_controller_with_defeat(
        &r.server,
        &controllers,
        &req,
        watcher_token::Defeat::SkipCgroupCheck,
    )
    .expect("the defeated check enrolls a workload");
    assert!(admitted(&call_on(
        &r.v1,
        t.token.expose(),
        operation_query()
    )));
}

/// Records the answer to the planner's open question: what a re-enrollment, or an unenroll, does to the
/// tokens of other live processes.
#[test]
fn re_enrolling_a_principal_replaces_only_its_own_enrollment() {
    let r = rig("reenroll", |_| {});
    let dir = r.root.path();
    let (fa, fb) = (dir.join("a.token"), dir.join("b.token"));
    let mut a = Worker::start(&r.v1);
    let mut b = Worker::start(&r.v1);
    let ta = r.enroll(WORKER, a.pid()).unwrap();
    watcher_token::write_token_file(&fa, &ta.token).unwrap();
    let tb = r.enroll(OTHER, b.pid()).unwrap();
    watcher_token::write_token_file(&fb, &tb.token).unwrap();
    assert!(admitted(&a.ask(&fa)["operation"]));
    assert!(admitted(&b.ask(&fb)["operation"]));

    // (1) The same principal, the same pid, again: the earlier token is still good, so is the new one.
    let ta2 = r.enroll(WORKER, a.pid()).unwrap();
    let fa2 = dir.join("a2.token");
    watcher_token::write_token_file(&fa2, &ta2.token).unwrap();
    assert!(admitted(&a.ask(&fa)["operation"]), "the old token lives");
    assert!(admitted(&a.ask(&fa2)["operation"]));

    // (2) A refused re-enrollment leaves the principal's enrollment as it was.
    assert!(r.enroll(WORKER, gone_pid()).is_err());
    assert!(admitted(&a.ask(&fa)["operation"]));

    // (3) The same principal at another pid: the earlier process loses it. The other principal's
    // process is untouched.
    let mut a_new = Worker::start(&r.v1);
    let _ = r.enroll(WORKER, a_new.pid()).unwrap();
    let why = a.ask(&fa);
    assert!(
        text(&why["operation"]).contains("token-audience-mismatch"),
        "the replaced process is refused: {why}"
    );
    assert!(
        admitted(&b.ask(&fb)["operation"]),
        "another principal's live token is not killed"
    );
    // The principal's earlier token is bound to the principal, so the new pid holds it too.
    assert!(
        admitted(&a_new.ask(&fa)["operation"]),
        "an earlier token of the principal is admitted from the newly enrolled pid"
    );

    // (4) Unenrolling one principal leaves the other's token alive. The unenrolled one is named so.
    r.server.authority().unenroll(WORKER);
    assert!(text(&a_new.ask(&fa)["operation"]).contains(fastenv::socket_grant::NOT_ENROLLED));
    assert!(admitted(&b.ask(&fb)["operation"]));
}

fn operator_file(r: &Rig) -> PathBuf {
    let f = r.root.path().join("operator.json");
    std::fs::write(
        &f,
        json!({
            "state_dir": r.root.path().join("op"),
            "controllers": {WORKER: {"ops": ["operation"]}, OTHER: {"ops": ["operation"]}},
        })
        .to_string(),
    )
    .unwrap();
    f
}

fn run_cli(cfg: &Path, principal: &str, pid: u32, out: &Path) -> std::process::Output {
    Command::new(fastenv_bin::path())
        .arg("enroll-controller")
        .arg("--wire-config")
        .arg(cfg)
        .args(["--principal", principal])
        .args(["--pid", &pid.to_string()])
        .arg("--out")
        .arg(out)
        .output()
        .unwrap()
}

#[test]
fn the_fastenv_command_writes_the_token_private_and_refuses_an_unrecorded_principal() {
    let r = rig("cli", |_| {});
    let cfg = operator_file(&r);
    let parsed =
        fastenv::wire_serve::OperatorConfig::parse(&std::fs::read_to_string(&cfg).unwrap())
            .unwrap();
    assert!(
        parsed.serves_operator_socket(),
        "controllers alone bind the socket"
    );
    assert!(parsed.ccsd.is_none());
    assert_eq!(fastenv::wire_serve::operator_socket(&parsed), r.operator);

    let mut worker = Worker::start(&r.v1);
    let out = r.root.path().join("worker.token");
    let o = run_cli(&cfg, WORKER, worker.pid(), &out);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let token = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let stdout = String::from_utf8_lossy(&o.stdout);
    assert!(stdout.starts_with("token_id "), "{stdout}");
    assert!(!stdout.contains(token.trim()));
    assert!(admitted(&worker.ask(&out)["operation"]));

    let bad = r.root.path().join("bad.token");
    let o = run_cli(&cfg, "stranger", worker.pid(), &bad);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains(watcher_token::CONTROLLER_NOT_RECORDED),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!bad.exists(), "a refusal writes nothing");
}

#[test]
fn the_shipped_serve_enrolls_a_worker_that_started_first() {
    let dir = private_dir("serve");
    let cfg = dir.path().join("operator.json");
    std::fs::write(
        &cfg,
        json!({
            "state_dir": dir.path().join("op"),
            "controllers": {WORKER: {"ops": ["operation"]}},
        })
        .to_string(),
    )
    .unwrap();
    let parsed =
        fastenv::wire_serve::OperatorConfig::parse(&std::fs::read_to_string(&cfg).unwrap())
            .unwrap();
    if fastenv::wire_serve::delegated_placement().is_err() {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "the_shipped_serve_enrolls_a_worker_that_started_first: needs a cgroup v2 subtree \
             delegated to this uid (user@UID.service), as `fastenv serve` does",
        );
        return;
    }
    let v1 = dir.path().join("v1.sock");
    let mut serve = Command::new(fastenv_bin::path())
        .arg("serve")
        .arg("--wire-config")
        .arg(&cfg)
        .arg("--wire-socket")
        .arg(&v1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let operator = fastenv::wire_serve::operator_socket(&parsed);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(operator.exists() && v1.exists()) {
        if let Some(st) = serve.try_wait().unwrap() {
            let mut err = String::new();
            let _ = serve.stderr.take().unwrap().read_to_string(&mut err);
            panic!("fastenv serve exited {st}: {err}");
        }
        assert!(
            Instant::now() < deadline,
            "fastenv serve did not open its sockets"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Recovery marks the authority ready a moment after the sockets open.
    std::thread::sleep(Duration::from_millis(500));

    let mut worker = Worker::start(&v1);
    let out = dir.path().join("worker.token");
    let o = run_cli(&cfg, WORKER, worker.pid(), &out);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let seen = worker.ask(&out);
    let stranger = call_on(
        &v1,
        std::fs::read_to_string(&out).unwrap().trim(),
        operation_query(),
    );
    let _ = serve.kill();
    let _ = serve.wait();
    assert!(admitted(&seen["operation"]), "{seen}");
    assert!(
        text(&stranger).contains("token-audience-mismatch"),
        "{stranger}"
    );
}

// ---- the native deploy token -----------------------------------------------------------------

const DEPLOYER: &str = "deployer";
const DEPLOYMENT: &str = "monorepo";
const SERVICE: &str = "web";

/// The deploy principal's record as the operator writes it, parsed by the real operator file loader:
/// the lifecycle of one service, its deployment, image, profile and ceilings, and `tiers`.
fn deploy_record(tiers: Value) -> Record {
    let text = json!({
        "state_dir": "/unused",
        "controllers": {DEPLOYER: {
            "ops": ["create", "prepare", "activate", "stop", "remove", "status", "operation"],
            "deployments": [DEPLOYMENT], "services": [SERVICE], "images": [digest()],
            "profiles": ["native-agent"], "tiers": tiers,
            "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                         "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
        }},
    })
    .to_string();
    let cfg = fastenv::wire_serve::OperatorConfig::parse(&text).expect("the record parses");
    Record {
        controllers: cfg.controller_grants(),
        ..Record::default()
    }
}

fn deploy_rig(tag: &str, tiers: Value) -> Rig {
    rig_full(
        tag,
        |c| c.profiles = vec!["native-agent".into()],
        |dir| {
            Arc::new(CapturingHold {
                dir,
                binds: Arc::new(std::sync::Mutex::new(Vec::new())),
            })
        },
        deploy_record(tiers),
    )
}

fn deploy_spec() -> Value {
    json!({
        "image": {"repository": "acme/web", "digest": digest()},
        "command": ["/bin/sh", "-c", "sleep 30"],
        "env": {}, "network": {"egress": [], "ingress": []},
        "limits": {"memory_bytes": 256u64 << 20, "cpus": 1.0, "pids": 64,
                   "disk_bytes": 64u64 << 20, "wall_clock_secs": 0},
        "tier": "grant", "profile": "native-agent",
        "credentials": {"mode": "none"}, "volumes": [], "files": [], "readiness": null,
    })
}

fn mutate(r: &Rig, token: &str, n: u64, gen: Option<u64>, inc: Option<&str>, body: Value) -> Value {
    let s = UnixStream::connect(&r.v1).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut w = s.try_clone().unwrap();
    let line = json!({
        "protocol": 1, "token": token, "session": uuid(1), "request": uuid(n),
        "scope": {"deployment_id": DEPLOYMENT, "service_id": SERVICE},
        "expected_generation": gen, "incarnation": inc, "body": body,
    });
    writeln!(w, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s.take(1 << 20)).read_line(&mut out).unwrap();
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
}

fn succeeded(v: &Value) -> bool {
    v["ok"] == json!(true) && v["result"]["state"] == json!("succeeded")
}

/// create, prepare and activate the deploy's service under `token`: the incarnation and the pid, or the
/// first reply that is not a success.
fn start_service(r: &Rig, token: &str, spec: Value) -> Result<(String, u32), Value> {
    let c = mutate(
        r,
        token,
        10,
        None,
        None,
        json!({"op": "create", "spec": spec}),
    );
    if !succeeded(&c) {
        return Err(c);
    }
    let p = mutate(r, token, 11, Some(1), None, json!({"op": "prepare"}));
    if !succeeded(&p) {
        return Err(p);
    }
    let inc = p["result"]["result"]["incarnation"]
        .as_str()
        .unwrap()
        .to_owned();
    let a = mutate(r, token, 12, Some(1), Some(&inc), json!({"op": "activate"}));
    if !succeeded(&a) {
        return Err(a);
    }
    Ok((inc, a["result"]["result"]["pid"].as_u64().unwrap() as u32))
}

fn stop_service(r: &Rig, token: &str, inc: &str) {
    let _ = mutate(r, token, 13, Some(1), Some(inc), json!({"op": "stop"}));
    let _ = mutate(r, token, 14, Some(1), Some(inc), json!({"op": "remove"}));
}

/// The gate's refusal of a grant item. The wire names only the reason.
fn not_granted(v: &Value) -> bool {
    v["ok"] == json!(false) && v["error"]["message"] == json!(fastenv::socket_grant::NOT_GRANTED)
}

#[test]
fn a_controller_recorded_with_the_grant_tier_starts_a_grant_tier_job() {
    let r = deploy_rig("tier", json!(["grant"]));
    // This process is the deploy, enrolled by pid through the real verb on the operator socket.
    let t = watcher_token::request_enroll(&r.operator, DEPLOYER, std::process::id(), None)
        .expect("enrolled");
    let held = r.server.authority().usable_tokens_of_job(DEPLOYER);
    assert_eq!(held[0].1.tiers, BTreeSet::from(["grant".to_owned()]));
    let (inc, pid) = start_service(&r, t.token.expose(), deploy_spec())
        .unwrap_or_else(|v| panic!("the grant-tier job did not start: {v}"));
    assert!(Path::new(&format!("/proc/{pid}")).exists(), "the job runs");
    stop_service(&r, t.token.expose(), &inc);
}

#[test]
fn a_controller_recorded_without_tiers_is_refused_the_grant_tier() {
    let r = deploy_rig("notier", json!([]));
    let t = watcher_token::request_enroll(&r.operator, DEPLOYER, std::process::id(), None)
        .expect("enrolled");
    let c = start_service(&r, t.token.expose(), deploy_spec()).expect_err("refused");
    assert!(not_granted(&c), "{c}");
    // The refusal is on the tier: the grant holds every other item the spec names, and the same create
    // without a tier passes the gate (the backend then refuses the incomplete spec on its own terms).
    let held = r.server.authority().usable_tokens_of_job(DEPLOYER);
    let g = &held[0].1;
    assert!(g.tiers.is_empty());
    assert!(g.images.contains(&digest()) && g.profiles.contains("native-agent"));
    let mut tierless = deploy_spec();
    tierless.as_object_mut().unwrap().remove("tier");
    let c = mutate(
        &r,
        t.token.expose(),
        20,
        None,
        None,
        json!({"op": "create", "spec": tierless}),
    );
    assert!(!not_granted(&c), "only the tier was not granted: {c}");
}

#[test]
fn defeat_run_dropping_the_recorded_tier_the_grant_tier_job_is_not_granted() {
    let r = deploy_rig("tierdefeat", json!(["grant"]));
    let record = deploy_record(json!(["grant"]));
    let req = EnrollRequest {
        verb: watcher_token::ENROLL_CONTROLLER.into(),
        principal: DEPLOYER.into(),
        pid: std::process::id(),
        ttl_secs: None,
        renew: false,
    };
    // Defeated: the recorded tier is dropped from the token, and the deploy's create is not granted.
    let t = watcher_token::enroll_controller_with_defeat(
        &r.server,
        &record.controllers,
        &req,
        watcher_token::Defeat::DropRecordedTiers,
    )
    .unwrap();
    let c = start_service(&r, t.token.expose(), deploy_spec()).expect_err("refused");
    assert!(not_granted(&c), "{c}");
    // Undefeated, the same record starts the job.
    let t = watcher_token::enroll_controller(&r.server, &record.controllers, &req).unwrap();
    let (inc, _) = start_service(&r, t.token.expose(), deploy_spec())
        .unwrap_or_else(|v| panic!("the control did not start: {v}"));
    stop_service(&r, t.token.expose(), &inc);
}

/// The held command: at its first instruction it looks for the token file, then copies its own
/// cmdline and environ out for the test to search. It never reads the token.
const PROBE: &str = r#"if [ -f "$1" ]; then echo present > "$2/seen"; stat -c %a "$1" > "$2/mode"; else echo absent > "$2/seen"; fi
cat /proc/$$/cmdline > "$2/cmdline"
cat /proc/$$/environ > "$2/environ"
exit 0"#;

fn probe_argv(token: &Path, report: &Path) -> Vec<String> {
    vec![
        "sh".into(),
        "-c".into(),
        PROBE.into(),
        "sh".into(),
        token.display().to_string(),
        report.display().to_string(),
    ]
}

fn run_enrolled_cli(
    cfg: &Path,
    principal: &str,
    out: &Path,
    argv: &[String],
) -> std::process::Output {
    Command::new(fastenv_bin::path())
        .arg("run-enrolled")
        .arg("--wire-config")
        .arg(cfg)
        .args(["--principal", principal])
        .arg("--out")
        .arg(out)
        .arg("--")
        .args(argv)
        .output()
        .unwrap()
}

fn contains_bytes(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[test]
fn run_enrolled_writes_the_token_before_the_command_runs_and_never_prints_it() {
    let r = rig("run", |_| {});
    let cfg = operator_file(&r);
    let out = r.root.path().join("deploy.token");
    let report = r.root.path().join("report");
    std::fs::create_dir_all(&report).unwrap();
    let o = run_enrolled_cli(&cfg, WORKER, &out, &probe_argv(&out, &report));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let seen = |f: &str| std::fs::read_to_string(report.join(f)).unwrap();
    assert_eq!(
        seen("seen").trim(),
        "present",
        "the token file is there at the first instruction"
    );
    assert_eq!(seen("mode").trim(), "600");
    let token = std::fs::read_to_string(&out).unwrap();
    let token = token.trim();
    assert!(token.len() > 32);
    // Only the token ID and the expiry are printed.
    let stdout = String::from_utf8_lossy(&o.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "{stdout}");
    let words: Vec<&str> = lines[0].split(' ').collect();
    assert_eq!(words.len(), 4, "{stdout}");
    assert_eq!((words[0], words[2]), ("token_id", "expires_ms"));
    assert!(words[3].parse::<u64>().is_ok(), "{stdout}");
    // The token is nowhere but the file.
    for (what, bytes) in [
        ("stdout", o.stdout.clone()),
        ("stderr", o.stderr.clone()),
        ("cmdline", std::fs::read(report.join("cmdline")).unwrap()),
        ("environ", std::fs::read(report.join("environ")).unwrap()),
    ] {
        assert!(!bytes.is_empty() || what == "stderr", "{what} was read");
        assert!(
            !contains_bytes(&bytes, token),
            "the token is in the command's {what}"
        );
    }
    // The token the command found is the principal's live one.
    assert_eq!(r.usable(WORKER), 1);
}

#[test]
fn run_enrolled_refused_never_runs_the_command() {
    let r = rig("runrefused", |_| {});
    let cfg = operator_file(&r);
    let out = r.root.path().join("deploy.token");
    let marker = r.root.path().join("ran");
    let argv: Vec<String> = vec![
        "sh".into(),
        "-c".into(),
        r#"echo ran > "$1""#.into(),
        "sh".into(),
        marker.display().to_string(),
    ];
    let o = run_enrolled_cli(&cfg, "stranger", &out, &argv);
    assert_eq!(o.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        stderr.contains(watcher_token::CONTROLLER_NOT_RECORDED),
        "{stderr}"
    );
    assert!(!marker.exists(), "the command never ran");
    assert!(!out.exists(), "a refusal writes no token");
    // The control: the same command for the recorded principal runs.
    let o = run_enrolled_cli(&cfg, WORKER, &out, &argv);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(marker.exists());
}

#[test]
fn defeat_run_releasing_before_the_token_is_written_the_command_finds_no_token() {
    let r = rig("rundefeat", |_| {});
    let run = |tag: &str, defeat| {
        let out = r.root.path().join(format!("{tag}.token"));
        let report = r.root.path().join(tag);
        std::fs::create_dir_all(&report).unwrap();
        let code = watcher_token::run_enrolled_with_defeat(
            &r.operator,
            WORKER,
            None,
            &watcher_token::TokenDestination::File(&out),
            &probe_argv(&out, &report),
            |_| {},
            defeat,
        )
        .expect("enrolled and run");
        assert_eq!(code, 0);
        std::fs::read_to_string(report.join("seen"))
            .unwrap()
            .trim()
            .to_owned()
    };
    assert_eq!(
        run("defeated", watcher_token::Defeat::ReleaseBeforeWrite),
        "absent",
        "released first, the command runs before its token exists"
    );
    assert_eq!(run("control", watcher_token::Defeat::None), "present");
}

fn unenroll_cli(cfg: &Path, principal: &str) -> std::process::Output {
    Command::new(fastenv_bin::path())
        .arg("unenroll-controller")
        .arg("--wire-config")
        .arg(cfg)
        .args(["--principal", principal])
        .output()
        .unwrap()
}

#[test]
fn unenroll_controller_refuses_the_principals_tokens_and_no_other() {
    let r = rig("unenroll", |_| {});
    let cfg = operator_file(&r);
    let dir = r.root.path();
    let (fa, fb) = (dir.join("a.token"), dir.join("b.token"));
    let mut a = Worker::start(&r.v1);
    let mut b = Worker::start(&r.v1);
    let ta = r.enroll(WORKER, a.pid()).unwrap();
    watcher_token::write_token_file(&fa, &ta.token).unwrap();
    let tb = r.enroll(OTHER, b.pid()).unwrap();
    watcher_token::write_token_file(&fb, &tb.token).unwrap();
    assert!(admitted(&a.ask(&fa)["operation"]));
    assert!(admitted(&b.ask(&fb)["operation"]));

    let o = unenroll_cli(&cfg, WORKER);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim(),
        format!("unenrolled {WORKER} was_enrolled true")
    );
    // Every call with the principal's earlier token is refused by name, from its own process or any.
    let seen = a.ask(&fa);
    for q in ["operation", "snapshot"] {
        assert!(
            text(&seen[q]).contains(fastenv::socket_grant::NOT_ENROLLED),
            "{q}: {seen}"
        );
    }
    let here = call_on(&r.v1, ta.token.expose(), operation_query());
    assert!(
        text(&here).contains(fastenv::socket_grant::NOT_ENROLLED),
        "{here}"
    );
    // Another principal's token is still admitted.
    assert!(
        admitted(&b.ask(&fb)["operation"]),
        "the other principal is untouched"
    );
    // Again is no error. An unrecorded principal is refused by name.
    assert_eq!(
        watcher_token::request_unenroll(&r.operator, WORKER),
        Ok(false)
    );
    let o = unenroll_cli(&cfg, "stranger");
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains(watcher_token::CONTROLLER_NOT_RECORDED));
    assert!(admitted(&b.ask(&fb)["operation"]));
}

#[test]
fn unenroll_controller_from_a_foreign_peer_is_refused() {
    let me = unsafe { libc::getuid() };
    // The rule every operator verb applies to the kernel's peer credentials, on a server whose job root is
    // the fixture host's: another uid, or a cgroup inside the job root, is refused. Its own uid outside the
    // root is the control. This host cannot connect as another uid, so that half is asked here.
    let r = rig("peerrule", |_| {});
    let root = r.server.config().reported_cgroup_root.clone();
    let inside = format!("{}/inc-workload", root.trim_end_matches('/'));
    let outside = "/fastenv-ec-outside-the-job-root";
    for (uid, cgroup) in [
        (me + 1, outside),
        (me + 1, inside.as_str()),
        (me, inside.as_str()),
    ] {
        let why = watcher_token::check_operator_peer(&r.server, uid, cgroup).expect_err("refused");
        assert_eq!(
            why.reason,
            watcher_token::OPERATOR_PEER_REFUSED,
            "{uid} {cgroup}"
        );
    }
    assert!(watcher_token::check_operator_peer(&r.server, me, outside).is_ok());

    // Over the real socket and through the shipped command: the job root is this process's own cgroup, so
    // this process asks from inside it.
    let mine = my_cgroup();
    if mine.trim_end_matches('/').is_empty() {
        eprintln!("part of the test not run: unenroll_controller_from_a_foreign_peer_is_refused, socket half: this process sits at \
             its cgroup namespace root, so no job root can hold it");
        return;
    }
    let r = rig("unenrollpeer", |c| c.reported_cgroup_root = mine.clone());
    let req = EnrollRequest {
        verb: watcher_token::ENROLL_CONTROLLER.into(),
        principal: WORKER.into(),
        pid: std::process::id(),
        ttl_secs: None,
        renew: false,
    };
    // Set up in process, past the cgroup check this rig would otherwise apply.
    watcher_token::enroll_controller_with_defeat(
        &r.server,
        &record().controllers,
        &req,
        watcher_token::Defeat::SkipCgroupCheck,
    )
    .unwrap();
    let why = watcher_token::request_unenroll(&r.operator, WORKER).expect_err("refused");
    assert!(why.contains(watcher_token::OPERATOR_PEER_REFUSED), "{why}");
    let o = unenroll_cli(&operator_file(&r), WORKER);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains(watcher_token::OPERATOR_PEER_REFUSED),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        r.server.authority().is_enrolled(WORKER),
        "nothing was unenrolled"
    );
}

// ---- renewal (feature `fastenv-run-enrolled-renews-its-token`) --------------------------------

/// The command `run-enrolled` holds in the renewal tests: this binary re-executed. At each second of
/// `FASTENV_EC_AT` it reads the token file, asks the server with what it read, and appends one line to
/// the report. It exits with `FASTENV_EC_EXIT`. In an ordinary run it returns at once.
#[test]
fn renewing_command_helper() {
    let Ok(at) = std::env::var("FASTENV_EC_AT") else {
        return;
    };
    let var = |n: &str| std::env::var(n).expect(n);
    let started = Instant::now();
    let mut report = std::fs::File::create(var("FASTENV_EC_REPORT")).unwrap();
    for secs in at.split(',').map(|s| s.parse::<u64>().unwrap()) {
        std::thread::sleep(Duration::from_secs(secs).saturating_sub(started.elapsed()));
        let token = std::fs::read_to_string(var("FASTENV_EC_TOKEN")).unwrap();
        let reply = call_on(
            Path::new(&var("FASTENV_EC_V1")),
            token.trim(),
            operation_query(),
        );
        writeln!(report, "{}", json!({"token": token.trim(), "reply": reply})).unwrap();
    }
    std::process::exit(var("FASTENV_EC_EXIT").parse().unwrap());
}

/// The shipped `fastenv run-enrolled --ttl-secs 6 [--renew]` around [`renewing_command_helper`].
fn renewing_command(r: &Rig, renew: bool, at: &str, exit: i32) -> (Command, PathBuf) {
    let token = r.root.path().join("run.token");
    let report = r.root.path().join("report.jsonl");
    let mut c = Command::new(fastenv_bin::path());
    c.arg("run-enrolled")
        .arg("--wire-config")
        .arg(operator_file(r))
        .args(["--principal", WORKER, "--ttl-secs", "6"])
        .arg("--out")
        .arg(&token);
    if renew {
        c.arg("--renew");
    }
    c.args(["--", "env"])
        .arg(format!("FASTENV_EC_AT={at}"))
        .arg(format!("FASTENV_EC_EXIT={exit}"))
        .arg(format!("FASTENV_EC_V1={}", r.v1.display()))
        .arg(format!("FASTENV_EC_TOKEN={}", token.display()))
        .arg(format!("FASTENV_EC_REPORT={}", report.display()))
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "renewing_command_helper", "--nocapture"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    (c, report)
}

fn report_lines(report: &Path) -> Vec<Value> {
    std::fs::read_to_string(report)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[test]
fn run_enrolled_renew_replaces_the_token_before_it_expires() {
    let r = rig("renew", |_| {});
    let (mut c, report) = renewing_command(&r, true, "1,9", 0);
    let o = c.output().unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{stderr}");
    let seen = report_lines(&report);
    assert_eq!(seen.len(), 2, "{seen:?} {stderr}");
    assert_ne!(seen[0]["token"], seen[1]["token"]);
    for s in &seen {
        assert!(admitted(&s["reply"]), "{s}");
        assert!(
            !text(&s["reply"]).contains(fastenv::socket_grant::GRANT_EXPIRED),
            "{s}"
        );
    }
    // Two renewals in nine seconds of a six second lifetime, each named by its ID and nothing else.
    let ids: BTreeSet<&str> = stderr
        .lines()
        .filter_map(|l| l.strip_prefix("fastenv: run-enrolled: renewed token_id "))
        .filter_map(|l| l.split(' ').next())
        .collect();
    assert_eq!(ids.len(), 2, "{stderr}");
    let last = std::fs::read_to_string(r.root.path().join("run.token")).unwrap();
    for token in [
        seen[0]["token"].as_str().unwrap(),
        seen[1]["token"].as_str().unwrap(),
        last.trim(),
    ] {
        assert!(!contains_bytes(&o.stderr, token), "a token is on stderr");
        assert!(!contains_bytes(&o.stdout, token), "a token is on stdout");
    }
    assert_eq!(
        std::fs::metadata(r.root.path().join("run.token"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn run_enrolled_without_renew_expires_as_before() {
    let r = rig("norenew", |_| {});
    let (mut c, report) = renewing_command(&r, false, "1,9", 0);
    let o = c.output().unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{stderr}");
    let seen = report_lines(&report);
    assert_eq!(seen.len(), 2, "{seen:?} {stderr}");
    assert_eq!(seen[0]["token"], seen[1]["token"]);
    assert!(admitted(&seen[0]["reply"]), "{}", seen[0]);
    assert_eq!(
        seen[1]["reply"]["error"]["message"],
        json!(fastenv::socket_grant::GRANT_EXPIRED),
        "{}",
        seen[1]
    );
    assert!(!stderr.contains("renew"), "{stderr}");
}

#[test]
fn a_refused_renewal_is_logged_and_the_command_runs_on() {
    let r = rig("renewrefused", |_| {});
    // The first renewal is due at 4 s. The command reads at 1 s and at 5 s, and exits 7.
    let (mut c, report) = renewing_command(&r, true, "1,5", 7);
    let child = c.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while report_lines(&report).is_empty() {
        assert!(Instant::now() < deadline, "the command did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        watcher_token::request_unenroll(&r.operator, WORKER),
        Ok(true)
    );
    let o = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(7), "{stderr}");
    let refused: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("renewal failed"))
        .collect();
    assert_eq!(
        refused.len(),
        1,
        "not retried before the next interval: {stderr}"
    );
    assert!(
        refused[0].contains(fastenv::socket_grant::NOT_ENROLLED),
        "{stderr}"
    );
    assert!(!stderr.contains("renewed token_id"), "{stderr}");
    let seen = report_lines(&report);
    assert_eq!(seen.len(), 2, "the command ran on: {seen:?}");
    assert_eq!(seen[0]["token"], seen[1]["token"], "it holds what it had");
    assert!(
        !r.server.authority().is_enrolled(WORKER),
        "a renewal never enrolls"
    );
}

/// A renewal issues only to the process that is enrolled now. It never takes the principal back from a
/// later enrollment, and never enrolls a principal that has none.
#[test]
fn a_renewal_issues_only_to_the_process_enrolled_now() {
    let r = rig("renewrule", |_| {});
    let renew = |pid| watcher_token::request_renew(&r.operator, WORKER, pid, None);
    let not_enrolled = |pid| {
        let why = renew(pid).expect_err("refused");
        assert!(why.contains(fastenv::socket_grant::NOT_ENROLLED), "{why}");
    };
    let a = Worker::start(&r.v1);
    let b = Worker::start(&r.v1);
    not_enrolled(a.pid());
    r.enroll(WORKER, a.pid()).unwrap();
    renew(a.pid()).expect("the enrolled process renews");
    r.enroll(WORKER, b.pid()).unwrap();
    not_enrolled(a.pid());
    renew(b.pid()).expect("the later enrollment stands");
    let why = renew(gone_pid()).expect_err("refused");
    assert!(
        why.contains(watcher_token::CONTROLLER_PROCESS_REFUSED),
        "{why}"
    );
    let why =
        watcher_token::request_renew(&r.operator, "stranger", b.pid(), None).expect_err("refused");
    assert!(
        why.contains(watcher_token::CONTROLLER_NOT_RECORDED),
        "{why}"
    );
}

#[test]
fn defeat_run_renewal_writing_in_place_exposes_a_torn_token() {
    let r = rig("torn", |_| {});
    // How many reads of the token file, over a run with a renewal, saw less than a whole token line.
    let torn = |tag: &str, defeat| {
        let out = r.root.path().join(format!("{tag}.token"));
        let done = std::sync::atomic::AtomicBool::new(false);
        let (mut torn, mut whole, mut renewals) = (0, BTreeSet::new(), 0);
        std::thread::scope(|s| {
            let run = s.spawn(|| {
                let mut count = 0;
                let code = watcher_token::run_enrolled_renewing_with_defeat(
                    &r.operator,
                    WORKER,
                    Some(3),
                    &watcher_token::TokenDestination::File(&out),
                    &["sleep".to_owned(), "3".to_owned()],
                    |_| {},
                    &mut |res| {
                        res.expect("renewed");
                        count += 1;
                    },
                    defeat,
                );
                done.store(true, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(code, Ok(0));
                count
            });
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                match std::fs::read_to_string(&out) {
                    Ok(t) if t.ends_with('\n') => {
                        whole.insert(t);
                    }
                    Ok(_) => torn += 1,
                    Err(_) => {}
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            renewals = run.join().unwrap();
        });
        assert!(renewals >= 1, "{tag}: no renewal ran");
        assert!(!whole.is_empty(), "{tag}: no token was read");
        torn
    };
    assert!(
        torn("defeated", watcher_token::Defeat::WriteInPlace) > 0,
        "written in place, a reader sees a partial token"
    );
    assert_eq!(
        torn("control", watcher_token::Defeat::None),
        0,
        "the rename never shows one"
    );
}

// ---- replica families and the token cap -------------------------------------------------------

/// A server whose operator record is what the real loader reads from `controllers`, and the operator
/// file the shipped commands are given.
fn rig_from_file(tag: &str, controllers: Value) -> (Rig, PathBuf) {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let file = |state: &Path| json!({"state_dir": state, "controllers": controllers}).to_string();
    let parsed = fastenv::wire_serve::OperatorConfig::parse(&file(Path::new("/nonexistent")))
        .expect("the operator file loads");
    let mut rec = record();
    rec.controllers = parsed
        .controllers
        .iter()
        .map(|(p, c)| (p.clone(), c.grant()))
        .collect();
    let r = rig_full(
        tag,
        |_| {},
        |dir| Arc::new(PlainHold { dir, defeat: None }),
        rec,
    );
    let cfg = r.root.path().join("operator.json");
    std::fs::write(&cfg, file(&r.root.path().join("op"))).unwrap();
    (r, cfg)
}

#[test]
fn an_oversized_controller_grant_is_refused_at_enrollment_by_size() {
    let names: Vec<String> = (0..400)
        .map(|i| format!("scheduled-worker-service-r{i:05}"))
        .collect();
    assert!(names.iter().all(|n| n.len() >= 30));
    let (r, cfg) = rig_from_file(
        "oversized",
        json!({
            WORKER: {"ops": ["operation"], "services": names},
            OTHER: {"ops": ["operation"]},
        }),
    );
    let mut worker = Worker::start(&r.v1);
    let out = r.root.path().join("worker.token");
    let refused = |o: std::process::Output| {
        assert_eq!(o.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&o.stderr).into_owned();
        for want in ["token-too-large", "16384", "replica_families"] {
            assert!(stderr.contains(want), "{want}: {stderr}");
        }
    };
    refused(run_cli(&cfg, WORKER, worker.pid(), &out));
    assert!(!out.exists(), "a refusal writes no token");
    assert!(
        !r.server.authority().is_enrolled(WORKER),
        "a refused enrollment enrolls nothing"
    );
    let marker = r.root.path().join("ran");
    let argv: Vec<String> = vec![
        "sh".into(),
        "-c".into(),
        r#"echo ran > "$1""#.into(),
        "sh".into(),
        marker.display().to_string(),
    ];
    refused(run_enrolled_cli(&cfg, WORKER, &out, &argv));
    assert!(!marker.exists(), "the command never ran");
    assert!(!out.exists());
    // The control: another principal of the same file enrolls.
    let o = run_cli(&cfg, OTHER, worker.pid(), &out);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(admitted(&worker.ask(&out)["operation"]));
}

#[test]
fn a_controllers_entry_with_a_replica_family_admits_its_replicas() {
    let (r, cfg) = rig_from_file(
        "family",
        json!({WORKER: {"ops": ["status"], "deployments": ["d"], "replica_families": ["worker"]}}),
    );
    // This process is the controller.
    let out = r.root.path().join("controller.token");
    let o = run_cli(&cfg, WORKER, std::process::id(), &out);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let token = std::fs::read_to_string(&out).unwrap();
    let snap = |service: &str| {
        call_on(
            &r.v1,
            token.trim(),
            json!({"query": "snapshot", "scope": {"deployment_id": "d", "service_id": service}}),
        )
    };
    let v = snap("worker-r92");
    assert_eq!(v["ok"], json!(true), "{v}");
    let v = snap("worker-r092");
    assert!(text(&v).contains("scope-denied"), "{v}");
}

// ---- the CCSD destination ----------------------------------------------------------------------

const TOKEN_PATH: &str = "/melt/fastenv/deploy-token";
/// How long the double holds each store before it records and answers it. A command released before the
/// reply starts well inside this, so it finds no record.
const STORE_DELAY: Duration = Duration::from_secs(1);

/// One `SecretStore` the double received.
#[derive(Clone)]
struct Stored {
    owner_uid: u32,
    path: String,
    token: String,
    /// Whether the server's gate admitted the token, presented as the process `run-enrolled` holds,
    /// while the store was being answered.
    admitted: bool,
    after: Duration,
}

struct CcsdDouble {
    socket: PathBuf,
    /// Made when a store is accepted, before its reply. It holds no token.
    marker: PathBuf,
    stores: Arc<Mutex<Vec<Stored>>>,
}

/// The command the `fastenv run-enrolled` on the other end of `stream` holds: that process's one child,
/// read from `/proc`. The version 1 socket would pin the sender itself, so the double gives the gate the
/// proof instead.
struct Held(Peer);

impl PeerProof for Held {
    fn now(&self) -> std::io::Result<Option<Peer>> {
        Ok(Some(self.0.clone()))
    }
}

fn held_command(stream: &UnixStream) -> Option<Held> {
    let parent = StreamPeer::of(stream).ok()?.now().ok()??;
    let children =
        std::fs::read_to_string(format!("/proc/{0}/task/{0}/children", parent.pid)).ok()?;
    let pid: u32 = children.split_whitespace().next()?.parse().ok()?;
    // `None` when the command has already ended.
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid).ok()??;
    Some(Held(Peer {
        uid: parent.uid,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    }))
}

/// A CCSD socket double on `r`'s directory. It accepts the first `accept` stores as versions 1, 2 and so
/// on, and refuses every later one as CCSD refuses a peer that is not an administrator.
fn ccsd_double(r: &Rig, accept: usize) -> CcsdDouble {
    use ccsd_protocol::{read_frame, write_frame, Frame, Message};
    let socket = r.root.path().join("ccsd.sock");
    let marker = r.root.path().join("stored");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let stores = Arc::new(Mutex::new(Vec::<Stored>::new()));
    let (kept, made) = (Arc::clone(&stores), marker.clone());
    let authority = Arc::clone(r.server.authority());
    let started = Instant::now();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let Ok(frame) = read_frame(&mut stream) else {
                continue;
            };
            let Message::SecretStore {
                owner_uid,
                path,
                secret,
            } = frame.message
            else {
                panic!("the double answers SecretStore only");
            };
            let token = String::from_utf8(secret.expose().to_vec()).unwrap();
            std::thread::sleep(STORE_DELAY);
            let seen = held_command(&stream).is_some_and(|held| {
                let mut gate = authority.connect(Box::new(held), None);
                let mut line = operation_query();
                line["protocol"] = json!(1);
                line["token"] = json!(token);
                matches!(gate.admit(&line.to_string()), Admit::Admitted(_))
            });
            let n = {
                let mut g = kept.lock().unwrap();
                g.push(Stored {
                    owner_uid,
                    path,
                    token,
                    admitted: seen,
                    after: started.elapsed(),
                });
                g.len()
            };
            let message = if n <= accept {
                std::fs::write(&made, "stored\n").unwrap();
                Message::VaultVersion { version: n as u64 }
            } else {
                Message::RuntimeRefused {
                    code: 1,
                    reason: "unauthorized peer: not an administrator".into(),
                }
            };
            let _ = write_frame(
                &mut stream,
                &Frame {
                    request_id: frame.request_id,
                    message,
                },
            );
        }
    });
    CcsdDouble {
        socket,
        marker,
        stores,
    }
}

/// The shipped `fastenv run-enrolled --out-ccsd TOKEN_PATH` against the double.
fn run_enrolled_ccsd(r: &Rig, ccsd: &CcsdDouble, flags: &[&str], argv: &[String]) -> Command {
    let mut c = Command::new(fastenv_bin::path());
    c.arg("run-enrolled")
        .arg("--wire-config")
        .arg(operator_file(r))
        .args(["--principal", WORKER])
        .args(["--out-ccsd", TOKEN_PATH])
        .arg("--ccsd-socket")
        .arg(&ccsd.socket)
        .args(flags)
        .arg("--")
        .args(argv)
        .stdin(Stdio::null());
    c
}

/// Every regular file under `dir` that holds `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let kind = e.file_type().unwrap();
            if kind.is_dir() {
                todo.push(e.path());
            } else if kind.is_file()
                && contains_bytes(&std::fs::read(e.path()).unwrap_or_default(), needle)
            {
                found.push(e.path());
            }
        }
    }
    found
}

fn my_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").unwrap().uid()
}

#[test]
fn run_enrolled_stores_the_token_in_ccsd_before_the_command_runs() {
    let r = rig("ccsd", |_| {});
    let ccsd = ccsd_double(&r, usize::MAX);
    let report = r.root.path().join("report");
    std::fs::create_dir_all(&report).unwrap();
    let o = run_enrolled_ccsd(&r, &ccsd, &[], &probe_argv(&ccsd.marker, &report))
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let seen = |f: &str| std::fs::read_to_string(report.join(f)).unwrap();
    assert_eq!(
        seen("seen").trim(),
        "present",
        "CCSD holds the token at the command's first instruction"
    );
    let stores = ccsd.stores.lock().unwrap().clone();
    assert_eq!(stores.len(), 1);
    let stored = &stores[0];
    assert_eq!(
        (stored.owner_uid, stored.path.as_str()),
        (my_uid(), TOKEN_PATH)
    );
    assert!(stored.token.len() > 32);
    assert!(stored.admitted, "the stored token is the server's live one");
    for (what, bytes) in [
        ("stdout", o.stdout.clone()),
        ("stderr", o.stderr.clone()),
        ("cmdline", std::fs::read(report.join("cmdline")).unwrap()),
        ("environ", std::fs::read(report.join("environ")).unwrap()),
    ] {
        assert!(!bytes.is_empty() || what == "stderr", "{what} was read");
        assert!(
            !contains_bytes(&bytes, &stored.token),
            "the token is in the command's {what}"
        );
    }
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("token_id "));
    assert_eq!(
        files_holding(r.root.path(), &stored.token),
        Vec::<PathBuf>::new()
    );
    // The scan finds a file that does hold it, so its empty answer means something.
    let planted = report.join("planted");
    std::fs::write(&planted, &stored.token).unwrap();
    assert_eq!(files_holding(r.root.path(), &stored.token), vec![planted]);
    assert_eq!(r.usable(WORKER), 1);
}

#[test]
fn run_enrolled_refused_store_never_runs_the_command() {
    let r = rig("ccsdrefused", |_| {});
    let ccsd = ccsd_double(&r, 0);
    let ran = r.root.path().join("ran");
    let argv: Vec<String> = vec![
        "sh".into(),
        "-c".into(),
        r#"echo ran > "$1""#.into(),
        "sh".into(),
        ran.display().to_string(),
    ];
    let o = run_enrolled_ccsd(&r, &ccsd, &[], &argv).output().unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("ccsd refused to store the token at /melt/fastenv/deploy-token")
            && stderr.contains("unauthorized peer: not an administrator"),
        "{stderr}"
    );
    assert!(!ran.exists(), "the command never ran");
    let stores = ccsd.stores.lock().unwrap().clone();
    assert_eq!(stores.len(), 1);
    assert!(!contains_bytes(&o.stderr, &stores[0].token));
    assert!(!contains_bytes(&o.stdout, &stores[0].token));
    assert_eq!(
        files_holding(r.root.path(), &stores[0].token),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn run_enrolled_renew_stores_each_new_token_in_ccsd() {
    let r = rig("ccsdrenew", |_| {});
    let ccsd = ccsd_double(&r, usize::MAX);
    let argv = ["sleep".to_owned(), "10".to_owned()];
    let o = run_enrolled_ccsd(&r, &ccsd, &["--ttl-secs", "6", "--renew"], &argv)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{stderr}");
    let stores = ccsd.stores.lock().unwrap().clone();
    let by_nine: Vec<&Stored> = stores
        .iter()
        .filter(|s| s.after < Duration::from_secs(9))
        .collect();
    let distinct: BTreeSet<&str> = by_nine.iter().map(|s| s.token.as_str()).collect();
    assert!(
        distinct.len() >= 2,
        "{} versions by 9 s: {stderr}",
        distinct.len()
    );
    for s in &stores {
        assert_eq!((s.owner_uid, s.path.as_str()), (my_uid(), TOKEN_PATH));
        assert!(s.admitted, "the server admits the token as it is stored");
        assert!(!contains_bytes(&o.stderr, &s.token), "a token is on stderr");
        assert!(!contains_bytes(&o.stdout, &s.token), "a token is on stdout");
        assert_eq!(
            files_holding(r.root.path(), &s.token),
            Vec::<PathBuf>::new()
        );
    }
    assert!(
        stderr.contains("fastenv: run-enrolled: renewed token_id "),
        "{stderr}"
    );
}

#[test]
fn a_refused_renewal_store_is_logged_and_the_command_runs_on() {
    let r = rig("ccsdrenewrefused", |_| {});
    let ccsd = ccsd_double(&r, 1);
    // The first renewal is due 4 s into the 6 s lifetime, and the next one 4 s after it.
    let argv: Vec<String> = ["sh", "-c", "sleep 7; exit 7"].map(String::from).to_vec();
    let o = run_enrolled_ccsd(&r, &ccsd, &["--ttl-secs", "6", "--renew"], &argv)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(7), "the command ran on: {stderr}");
    assert!(
        stderr
            .contains("renewal failed, the command keeps running: ccsd refused to store the token"),
        "{stderr}"
    );
    assert!(!stderr.contains("renewed token_id"), "{stderr}");
    for s in ccsd.stores.lock().unwrap().iter() {
        assert!(!contains_bytes(&o.stderr, &s.token), "a token is on stderr");
    }
}

#[test]
fn run_enrolled_takes_exactly_one_token_destination() {
    let r = rig("ccsdflags", |_| {});
    let cfg = operator_file(&r);
    let ran = r.root.path().join("ran");
    let file = r.root.path().join("deploy.token");
    let socket = r.root.path().join("ccsd.sock");
    let (file, socket) = (file.to_str().unwrap(), socket.to_str().unwrap());
    let cases: [(&str, Vec<&str>, &[&str]); 5] = [
        (
            "both",
            vec![
                "--out",
                file,
                "--out-ccsd",
                TOKEN_PATH,
                "--ccsd-socket",
                socket,
            ],
            &["--out", "--out-ccsd"],
        ),
        ("neither", vec![], &["--out", "--out-ccsd"]),
        (
            "no socket",
            vec!["--out-ccsd", TOKEN_PATH],
            &["--ccsd-socket"],
        ),
        (
            "a socket alone",
            vec!["--ccsd-socket", socket],
            &["--out-ccsd"],
        ),
        (
            "a socket with a file",
            vec!["--out", file, "--ccsd-socket", socket],
            &["--out", "--ccsd-socket"],
        ),
    ];
    for (what, flags, named) in cases {
        let o = Command::new(fastenv_bin::path())
            .arg("run-enrolled")
            .arg("--wire-config")
            .arg(&cfg)
            .args(["--principal", WORKER])
            .args(&flags)
            .args(["--", "touch"])
            .arg(&ran)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success(), "{what}: {stderr}");
        // The usage line names every flag, so only the error above it counts.
        let error = stderr.split("Usage:").next().unwrap();
        for flag in named {
            assert!(error.contains(flag), "{what} names {flag}: {stderr}");
        }
        assert!(!ran.exists(), "{what}: the command ran");
    }
    assert_eq!(r.usable(WORKER), 0, "nothing was enrolled");
}
