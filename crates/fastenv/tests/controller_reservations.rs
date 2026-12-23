// controller_reservations.rs — the deployment controller lease, its fenced
// epochs and the atomic replica reservations, driven end to end over a real
// unix socket (feature `fastenv-controller-reservations`).
//
// Canonical docs:
//   - docs/technical/runtime-architecture/06-scheduler.md ("One fenced controller")
//   - crates/fastenv/docs/service-seam.md ("The controller and replica
//     reservations, as implemented")
//
// What is real here: the daemon is a separate operating-system process, the
// socket is a unix socket with SO_PASSCRED on, every request line presents a
// signed job token and is bound to the kernel's view of the process that wrote
// it, the journal and both durable state files are fsynced to disk, the
// controller store takes its own flock, the second service client is another
// operating-system process racing on the same socket, the prepared service is
// a real `/bin/sh` held at a real pipe barrier, and the daemon is ended with
// SIGKILL so the next one reconciles from the journal and the host.
//
// What is a fixture: cgroup v2 delegation, exactly as in `wire_lifecycle.rs`
// (`wire_server::fixture`). An ordinary uid on a host with a read-only
// `/sys/fs/cgroup` cannot make a cgroup, so the fixture supplies the cgroup
// tree as ordinary files and reports membership in place of
// `/proc/<pid>/cgroup`. This run therefore proves the lease, the epoch fence,
// the atomic reservation, the durability and the refusals; it proves no
// containment and no profile, and it is developer-host (advisory) evidence,
// never grant-tier proof.
//
// One structural note the gate forces, and this file does not paper over: the
// socket grant enrols one host process per principal and one principal per
// host process (`socket_grant::Authority::enroll`), and the lease is per
// `(principal, deployment)` as chapter 6 says, because a deployment label is
// not authority. So two *processes* can never contend for one lease: they are
// two principals and therefore two deployments. The two races here are the two
// that exist:
//   - between two real client processes, for the ancestry budget they share
//     through one grant node (`two_real_clients_race_...`), and
//   - between two durable sessions of one principal — the predecessor
//     scheduler and its successor — for the one lease
//     (`one_controller_at_a_time_...`), raced on two concurrent connections.
//
// Defeat runs, at the end of this file:
//   - `defeat_run_counting_only_running_replicas_exceeds_the_same_max` counts
//     only running replicas. The same two slow starts then look like free
//     capacity and a ceiling of two is filled four times over.
//   - `defeat_run_without_epoch_fencing_a_resumed_controller_exceeds_the_same_max`
//     stops fencing epochs. The resumed predecessor frees a slot the successor
//     already owns, the slot is handed out again, and three replicas of a
//     worker type whose ceiling is two are in flight at once.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::backend::{Credentials, ImageRef, Limits, NetworkSpec, ServiceSpec};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

/// The principal the test process itself is enrolled as: the scheduler.
const A: &str = "scheduler-a";
/// The principal of the second real client process.
const B: &str = "scheduler-b";
const JOB: &str = "job-controller-reservations";
const DEPLOYMENT: &str = "shop";
const SERVICE: &str = "render";
/// The operator's replica ceiling for the `render` worker type.
const MAX: u64 = 2;
/// What one replica reservation asks for.
const REPLICA_BYTES: u64 = 64 << 20;
const REPLICA_PIDS: u64 = 32;

fn digest() -> String {
    format!("sha256:{}", "d".repeat(64))
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn scope() -> Value {
    json!({"deployment_id": DEPLOYMENT, "service_id": SERVICE})
}

/// The grant the operator issues to one enrolled scheduler. Every operation,
/// scope and per-request ceiling is named: the gate checks `body.limits`
/// against the ceilings before the daemon sees the line.
fn grant() -> Grant {
    let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
    Grant {
        ops: set(&[
            "capabilities",
            "create",
            "prepare",
            "activate",
            "status",
            "operation",
            "stop",
            "remove",
            "acquire_controller",
            "renew_controller",
            "reserve_replica",
            "replica_state",
            "release_replica",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[SERVICE]),
        replica_families: Default::default(),
        images: set(&[&digest()]),
        endpoints: BTreeSet::new(),
        mounts: BTreeSet::new(),
        tiers: set(&["grant"]),
        profiles: set(&["native-worker"]),
        ceilings: [
            ("memory_bytes", 1u64 << 40),
            ("cpus", 8_000),
            ("pids", 4_096),
            ("disk_bytes", 1 << 40),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        mutation_budget: None,
    }
}

/// One compatible service: a shell that execs a long sleep, so the held pid is
/// the pid that runs the entrypoint.
fn spec(job_dir: &Path) -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: digest(),
        },
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("echo ran >> {}/ran; exec sleep 300", job_dir.display()),
        ],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits {
            memory_bytes: Some(256 << 20),
            cpus: Some(1.0),
            pids: Some(64),
            disk_bytes: Some(64 << 20),
            wall_clock_secs: Some(0),
        },
        tier: "grant".into(),
        profile: "native-worker".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

// ---- lines -------------------------------------------------------------------

fn envelope(session: u64, request: u64, generation: Option<u64>, body: Value) -> Value {
    let mut v = json!({
        "protocol": 1,
        "session": uuid(session),
        "request": uuid(request),
        "scope": scope(),
        "body": body,
    });
    if let Some(g) = generation {
        v["expected_generation"] = json!(g);
    }
    v
}

/// A lifecycle mutation. `Capabilities::admit` refuses `activate`, `stop` and
/// `remove` unless the envelope itself names the incarnation.
fn lifecycle(
    session: u64,
    request: u64,
    generation: Option<u64>,
    incarnation: Option<&str>,
    body: Value,
) -> Value {
    let mut v = envelope(session, request, generation, body);
    if let Some(i) = incarnation {
        v["incarnation"] = json!(i);
    }
    v
}

fn acquire(session: u64, request: u64) -> Value {
    envelope(session, request, None, json!({"op": "acquire_controller"}))
}

fn renew(session: u64, request: u64, epoch: u64) -> Value {
    envelope(
        session,
        request,
        None,
        json!({"op": "renew_controller", "epoch": epoch}),
    )
}

fn reserve(session: u64, request: u64, epoch: u64) -> Value {
    reserve_max(session, request, epoch, MAX)
}

/// The controller's own `max`. The operator's ceiling binds whenever it is
/// smaller, so a controller that asks for more cannot raise it.
fn reserve_max(session: u64, request: u64, epoch: u64, max: u64) -> Value {
    envelope(
        session,
        request,
        Some(1),
        json!({
            "op": "reserve_replica",
            "epoch": epoch,
            "max_replicas": max,
            "limits": {"memory_bytes": REPLICA_BYTES, "pids": REPLICA_PIDS},
        }),
    )
}

fn replica_state(
    session: u64,
    request: u64,
    epoch: u64,
    replica: &str,
    state: &str,
    incarnation: Option<&str>,
) -> Value {
    let mut body = json!({
        "op": "replica_state",
        "epoch": epoch,
        "replica": replica,
        "state": state,
    });
    if let Some(i) = incarnation {
        body["incarnation"] = json!(i);
    }
    envelope(session, request, None, body)
}

fn release(session: u64, request: u64, epoch: u64, replica: &str) -> Value {
    envelope(
        session,
        request,
        None,
        json!({"op": "release_replica", "epoch": epoch, "replica": replica}),
    )
}

// ---- the fixture -------------------------------------------------------------

struct Fixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    job: PathBuf,
    sock: PathBuf,
    generation: std::cell::Cell<u64>,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        // A short base: a unix socket path is bounded well under PATH_MAX.
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix(&format!("fe-cres-{tag}-"))
            .tempdir_in(&base)
            .unwrap();
        let dir = tmp.path().to_path_buf();
        let job = dir.join("job");
        std::fs::create_dir_all(&job).unwrap();
        Fixture {
            _tmp: tmp,
            sock: dir.join("s"),
            dir,
            job,
            generation: std::cell::Cell::new(0),
        }
    }

    fn token_path(&self, principal: &str, generation: u64) -> PathBuf {
        self.dir.join(format!("token-{principal}.{generation}"))
    }

    /// Start a daemon over this fixture's state and wait until it has bound
    /// the socket and issued this generation's token to the test process. Each
    /// daemon has its own token authority, so each generation writes its own
    /// token file and no client can present the previous daemon's token.
    fn daemon(&self, extra: &[(&str, &str)]) -> Daemon {
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        let token = self.token_path(A, generation);
        let exe = std::env::current_exe().unwrap();
        let mut cmd = Command::new(exe);
        cmd.args([
            "--exact",
            "controller_reservations_daemon_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_CR_DAEMON", "1")
        .env("FASTENV_CR_DIR", &self.dir)
        .env("FASTENV_CR_JOB", &self.job)
        .env("FASTENV_CR_SOCKET", &self.sock)
        .env("FASTENV_CR_GENERATION", generation.to_string())
        .env("FASTENV_CR_PID_A", std::process::id().to_string())
        .stdin(Stdio::null());
        for (k, v) in extra {
            cmd.env(k, v);
        }
        // Guarded from the moment it exists: a token that never appears
        // panics below, and the guard still ends the helper.
        let mut d = Daemon {
            helper: Helper::spawn(&mut cmd, "the daemon"),
            token: String::new(),
            sock: self.sock.clone(),
        };
        d.token = wait_for_file(&token, Duration::from_secs(30), "the daemon's token");
        d
    }

    /// Start the second real service client: another operating-system process
    /// with its own principal, its own token and its own connection. It waits
    /// for `<dir>/go` before its first request, so both clients hit the daemon
    /// together.
    fn second_client(&self, script: &[Value]) -> Helper {
        let generation = self.generation.get();
        let pid_file = self.dir.join("client-b.pid");
        let script_file = self.dir.join("client-b.script");
        let _ = std::fs::remove_file(&pid_file);
        let _ = std::fs::remove_file(self.dir.join("client-b.replies"));
        write_atomic(&script_file, &serde_json::to_string(script).unwrap());
        let child = Helper::spawn(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "controller_reservations_second_client_helper",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("FASTENV_CR_CLIENT", "1")
                .env("FASTENV_CR_DIR", &self.dir)
                .env("FASTENV_CR_SOCKET", &self.sock)
                .env("FASTENV_CR_TOKEN", self.token_path(B, generation))
                .env("FASTENV_CR_PID_FILE", &pid_file)
                .env("FASTENV_CR_SCRIPT", &script_file)
                .env("FASTENV_CR_REPLIES", self.dir.join("client-b.replies"))
                .env("FASTENV_CR_GO", self.dir.join("go"))
                .stdin(Stdio::null()),
            "the second client",
        );
        // Its pid before the daemon is asked to enrol it.
        wait_for_file(
            &pid_file,
            Duration::from_secs(30),
            "the second client's pid",
        );
        child
    }

    /// Ask the running daemon to enrol the second client and issue its token.
    fn enrol_second_client(&self) {
        write_atomic(&self.dir.join("enrol-b"), "1");
        wait_for_file(
            &self.token_path(B, self.generation.get()),
            Duration::from_secs(30),
            "the second client's token",
        );
    }

    fn start_both(&self) {
        write_atomic(&self.dir.join("go"), "1");
    }

    fn second_client_replies(&self) -> Vec<Value> {
        let text = wait_for_file(
            &self.dir.join("client-b.replies"),
            Duration::from_secs(60),
            "the second client's replies",
        );
        serde_json::from_str(&text).expect("the second client's replies are JSON")
    }
}

fn write_atomic(path: &Path, text: &str) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

fn wait_for_file(path: &Path, limit: Duration, what: &str) -> String {
    let deadline = Instant::now() + limit;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.trim().is_empty() {
                return text.trim().to_owned();
            }
        }
        assert!(
            Instant::now() < deadline,
            "{what} never appeared at {}; see the output above",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A helper process this test binary re-executed from itself. Both helpers
/// loop forever, so the guard ends and reaps the exact child it spawned when
/// it is dropped — on a normal return and on a panic alike — and no helper
/// outlives the test that started it. Feature
/// `fastenv-controller-reservations-daemon-leak`.
struct Helper {
    child: Child,
    /// The defeat run's switch: when false, drop leaves the helper running, as
    /// the guard-free fixture did.
    reap_on_drop: bool,
}

impl Helper {
    /// Spawn the helper with SIGKILL as its parent-death signal, so even a
    /// test binary that is itself killed — and so never runs a destructor —
    /// takes its helpers with it. The signal is tied to the spawning thread,
    /// which is the test's own thread and outlives the helper it guards.
    fn spawn(cmd: &mut Command, what: &str) -> Helper {
        use std::os::unix::process::CommandExt;
        // SAFETY: getpid cannot fail.
        let parent = unsafe { libc::getpid() };
        // SAFETY: the closure runs between fork and exec and calls only the
        // async-signal-safe prctl and getppid.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent may have died before the signal was armed.
                if libc::getppid() != parent {
                    return Err(std::io::Error::other("the test binary is gone"));
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap_or_else(|e| panic!("spawn {what}: {e}"));
        Helper {
            child,
            reap_on_drop: true,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// SIGKILL the exact child and wait for it, so no zombie is left either.
    fn reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if self.reap_on_drop {
            self.reap();
        }
    }
}

struct Daemon {
    helper: Helper,
    token: String,
    sock: PathBuf,
}

impl Daemon {
    /// A line client on its own connection. The gate pins the process that
    /// wrote each line, which is this test process.
    fn client(&self) -> Line {
        let s = UnixStream::connect(&self.sock).expect("connect to the daemon");
        Line {
            w: s.try_clone().unwrap(),
            r: BufReader::new(s),
            token: self.token.clone(),
        }
    }

    /// End the daemon the way a machine does: SIGKILL, no shutdown.
    fn kill(mut self) {
        self.helper.reap();
    }
}

struct Line {
    w: UnixStream,
    r: BufReader<UnixStream>,
    token: String,
}

impl Line {
    fn call(&mut self, mut v: Value) -> Value {
        v["token"] = Value::String(self.token.clone());
        let mut line = v.to_string();
        line.push('\n');
        self.w.write_all(line.as_bytes()).expect("write a request");
        self.w.flush().unwrap();
        let mut reply = String::new();
        self.r.read_line(&mut reply).expect("read a reply");
        serde_json::from_str(&reply).expect("a JSON reply")
    }

    fn ok(&mut self, v: Value) -> Value {
        let r = self.call(v);
        assert_eq!(r["ok"], json!(true), "expected success, got {r}");
        r["result"].clone()
    }

    fn refusal(&mut self, v: Value) -> String {
        let r = self.call(v);
        assert_eq!(r["ok"], json!(false), "expected a refusal, got {r}");
        r["error"]["refusal"]["reason"]
            .as_str()
            .or_else(|| r["error"]["message"].as_str())
            .unwrap_or("")
            .to_owned()
    }
}

/// Success is only success when the operation succeeded, not when the request
/// was merely accepted: a lifecycle mutation's result is an `Operation`.
fn operation_result(v: &Value) -> Value {
    assert_eq!(
        v["state"],
        json!("succeeded"),
        "expected a succeeded operation, got {v}"
    );
    v["result"].clone()
}

/// Create generation 1 of the service, so `reserve_replica` has a current
/// deployment generation to be validated against.
fn create(c: &mut Line, request: u64, job: &Path) -> u64 {
    let r = c.ok(envelope(
        1,
        request,
        None,
        json!({"op": "create", "spec": spec(job)}),
    ));
    operation_result(&r)["generation"]
        .as_u64()
        .expect("a generation")
}

// ---- the races ---------------------------------------------------------------

/// Two real client processes, each the one enrolled host process of its own
/// principal, race on the same socket. Each gets its own epoch 1, because the
/// lease is per `(principal, deployment)` and a deployment label is not
/// authority — and neither can touch the other's lease or replica. What they
/// do share is the one grant node every reservation is charged to, so their
/// `reserve_replica` calls race for the ancestry budget: it holds three
/// replicas of this size while the two worker-type ceilings would allow four,
/// and exactly three reservations are admitted.
#[test]
fn two_real_clients_race_the_controller_lease_and_the_ancestry_budget() {
    let f = Fixture::new("race");
    // Three replicas of 64 MiB fit in 200 MiB; a fourth does not.
    let d = f.daemon(&[
        ("FASTENV_CR_MAX", &MAX.to_string()),
        ("FASTENV_CR_GRANT_MEM", &(200u64 << 20).to_string()),
    ]);
    let client_b = f.second_client(&[
        envelope(
            11,
            1101,
            None,
            json!({"op": "create", "spec": spec(&f.job)}),
        ),
        acquire(11, 1102),
        reserve(11, 1103, 1),
        reserve(11, 1104, 1),
    ]);
    f.enrol_second_client();

    let mut a = d.client();
    assert_eq!(create(&mut a, 1001, &f.job), 1);
    // Both clients are now ready. Release them together.
    f.start_both();
    let mine = a.ok(acquire(1, 1002));
    assert_eq!(mine["epoch"], json!(1), "the first epoch of this principal");
    assert_eq!(
        mine["replicas"],
        json!([]),
        "a fresh deployment has nothing to account for"
    );
    let mut admitted = vec![];
    let mut refused = vec![];
    for request in [1003u64, 1004] {
        let r = a.call(reserve(1, request, 1));
        if r["ok"] == json!(true) {
            admitted.push(r["result"]["replica"].as_str().unwrap().to_owned());
        } else {
            refused.push(
                r["error"]["refusal"]["reason"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            );
        }
    }

    let theirs = f.second_client_replies();
    assert_eq!(theirs.len(), 4, "the second client answered every line");
    assert_eq!(
        theirs[1]["result"]["epoch"],
        json!(1),
        "the other principal's own first epoch: {}",
        theirs[1]
    );
    for r in &theirs[2..] {
        if r["ok"] == json!(true) {
            admitted.push(r["result"]["replica"].as_str().unwrap().to_owned());
        } else {
            refused.push(
                r["error"]["refusal"]["reason"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            );
        }
    }
    // The race is atomic: the shared grant admitted exactly what it holds, and
    // the one refusal names the exhausted dimension and the node.
    assert_eq!(
        admitted.len(),
        3,
        "admitted {admitted:?}, refused {refused:?}"
    );
    assert_eq!(refused.len(), 1, "refused {refused:?}");
    assert!(
        refused[0].contains("memory_bytes") && refused[0].contains("exhausted"),
        "the refusal must name the exhausted budget: {}",
        refused[0]
    );
    // A deployment label is not authority: neither client reaches the other.
    let other = theirs[2]["result"]["replica"]
        .as_str()
        .or_else(|| theirs[3]["result"]["replica"].as_str())
        .expect("the second client reserved at least one replica");
    let reason = a.refusal(release(1, 1005, 1, other));
    assert!(
        reason.contains("unknown-replica"),
        "a replica of another principal is not ours: {reason}"
    );

    end_client(client_b);
    d.kill();
}

/// One controller at a time. Two durable sessions of the one enrolled
/// scheduler principal — the predecessor and its successor — race for the
/// lease on two concurrent connections. Exactly one wins; the other is refused
/// by name and gets nothing. When the lease runs out the loser acquires a
/// strictly greater epoch, and the predecessor is fenced from then on even
/// though its process is alive and its token is valid.
#[test]
fn one_controller_at_a_time_and_a_successor_fences_the_predecessor() {
    let f = Fixture::new("one");
    let d = f.daemon(&[
        ("FASTENV_CR_MAX", &MAX.to_string()),
        // Far longer than the steps that must land inside it, even on a loaded host.
        ("FASTENV_CR_LEASE_MS", "6000"),
    ]);
    let mut first = d.client();
    assert_eq!(create(&mut first, 2001, &f.job), 1);

    // Two connections, two sessions, one lease. They are released together.
    let (tx, rx) = std::sync::mpsc::channel();
    let gate = Arc::new(std::sync::Barrier::new(2));
    let mut second = d.client();
    let g2 = Arc::clone(&gate);
    let other = std::thread::spawn(move || {
        g2.wait();
        let r = second.call(acquire(3, 2003));
        tx.send(r).unwrap();
        second
    });
    gate.wait();
    let mine = first.call(acquire(2, 2002));
    let theirs = rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let second = other.join().unwrap();

    let won: Vec<&Value> = [&mine, &theirs]
        .into_iter()
        .filter(|r| r["ok"] == json!(true))
        .collect();
    assert_eq!(
        won.len(),
        1,
        "exactly one session holds the lease: {mine} / {theirs}"
    );
    assert_eq!(won[0]["result"]["epoch"], json!(1));
    let lost: Vec<&Value> = [&mine, &theirs]
        .into_iter()
        .filter(|r| r["ok"] == json!(false))
        .collect();
    let reason = lost[0]["error"]["refusal"]["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("controller-held"),
        "the loser is refused by name: {reason}"
    );

    // Order the two by who won, so the rest of the test reads plainly.
    let (mut winner, mut loser, winner_session, loser_session) = if mine["ok"] == json!(true) {
        (first, second, 2u64, 3u64)
    } else {
        (second, first, 3u64, 2u64)
    };
    // The loser's reserve under the epoch it does not hold gets nothing.
    let reason = loser.refusal(reserve(loser_session, 2004, 1));
    assert!(
        reason.contains("controller-held"),
        "a session that lost the lease reserves nothing: {reason}"
    );
    // The winner renews and reserves.
    let renewed = winner.ok(renew(winner_session, 2005, 1));
    assert_eq!(renewed["epoch"], json!(1));
    let replica = winner.ok(reserve(winner_session, 2006, 1))["replica"]
        .as_str()
        .unwrap()
        .to_owned();

    // The lease runs out. The successor takes a strictly greater epoch and
    // inherits the outstanding reservation it must account for.
    // Wait for the real expiry by retrying the acquire until the daemon grants it, never a
    // fixed sleep: the lease is much longer than the steps above, and the wait is bounded.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut attempt = 0u64;
    let next = loop {
        let r = loser.call(acquire(loser_session, 2007 + attempt * 100));
        if r["ok"] == json!(true) {
            break r["result"].clone();
        }
        let reason = r["error"]["refusal"]["reason"].as_str().unwrap_or("");
        assert!(
            reason.contains("controller-held"),
            "until expiry the lease is held, nothing else: {r}"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "the lease never expired: {r}"
        );
        attempt += 1;
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(next["epoch"], json!(2), "epochs only ever increase");
    assert_eq!(
        next["replicas"].as_array().map(Vec::len),
        Some(1),
        "the successor adopts the scoped snapshot: {next}"
    );
    assert_eq!(next["replicas"][0]["id"], json!(replica));

    // The predecessor's process is alive and its token is valid. Its epoch is
    // not: nothing it asks for is admitted.
    for line in [
        renew(winner_session, 2008, 1),
        reserve(winner_session, 2009, 1),
        release(winner_session, 2010, 1, &replica),
    ] {
        let reason = winner.refusal(line);
        assert!(
            reason.contains("epoch-stale"),
            "the fenced predecessor is refused by name: {reason}"
        );
    }
    d.kill();
}

// ---- slow starts, the restart, and the resumed controller --------------------

/// Reserve the whole `render` ceiling as slow starts: one bound to a real
/// prepared-and-activated incarnation, one reserved with its launch still in
/// flight. Neither is idle and neither is cleaned up, so both hold their
/// capacity; the third reservation is refused by name. Then the service is
/// SIGKILLed. The next daemon expires the lease and preserves both
/// reservations, so the controller that resumes under the old epoch is fenced
/// and the successor — which inherits both — still cannot exceed the ceiling.
#[test]
fn a_restarted_service_fences_a_resumed_controller_and_keeps_its_reservations() {
    let f = Fixture::new("restart");
    let env = [("FASTENV_CR_MAX", MAX.to_string())];
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let d = f.daemon(&env);
    let mut c = d.client();
    assert_eq!(create(&mut c, 3001, &f.job), 1);
    let lease = c.ok(acquire(1, 3002));
    assert_eq!(lease["epoch"], json!(1));

    // The first slow start: reserved, launched, held at the barrier, released
    // into the entrypoint. It is a real process this daemon owns.
    let running = c.ok(reserve(1, 3003, 1))["replica"]
        .as_str()
        .unwrap()
        .to_owned();
    let prepared = operation_result(&c.ok(envelope(1, 3004, Some(1), json!({"op": "prepare"}))));
    let incarnation = prepared["incarnation"].as_str().unwrap().to_owned();
    let pid = prepared["pid"].as_u64().unwrap() as u32;
    c.ok(lifecycle(
        1,
        3005,
        Some(1),
        Some(&incarnation),
        json!({"op": "activate"}),
    ));
    let moved = c.ok(replica_state(
        1,
        3006,
        1,
        &running,
        "running",
        Some(&incarnation),
    ));
    assert_eq!(moved["incarnation"], json!(incarnation));

    // The second slow start: reserved, its launch still in flight. Chapter 6's
    // "already reserved starts count as capacity".
    let starting = c.ok(reserve(1, 3007, 1))["replica"]
        .as_str()
        .unwrap()
        .to_owned();
    let reason = c.refusal(reserve(1, 3008, 1));
    assert!(
        reason.contains("worker-type-max") && reason.contains("2 of 2"),
        "the ceiling counts both: {reason}"
    );

    // The machine stops.
    d.kill();
    assert!(alive(pid), "the activated service outlives its daemon");

    let d = f.daemon(&env);
    let mut c = d.client();
    // The controller that was alive across the restart resumes under epoch 1.
    for line in [renew(1, 3009, 1), reserve(1, 3010, 1)] {
        let reason = c.refusal(line);
        assert!(
            reason.contains("lease-expired"),
            "a restart expires the lease conservatively: {reason}"
        );
    }
    // Its successor gets a greater epoch and the two reservations the restart
    // preserved, and cannot add a third.
    let next = c.ok(acquire(2, 3011));
    assert_eq!(next["epoch"], json!(2));
    let adopted: BTreeSet<String> = next["replicas"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        adopted,
        [running.clone(), starting.clone()].into_iter().collect(),
        "every live or uncertain reservation is accounted for"
    );
    let reason = c.refusal(reserve(2, 3012, 2));
    assert!(
        reason.contains("worker-type-max"),
        "a restart-overlapping acquisition cannot exceed the ceiling: {reason}"
    );

    // Cleanup is reconciled against the journal, not claimed by the caller.
    let reason = c.refusal(release(2, 3013, 2, &running));
    assert!(
        reason.contains("cleanup-not-reconciled"),
        "a live incarnation keeps its capacity: {reason}"
    );
    c.ok(lifecycle(
        2,
        3014,
        Some(1),
        Some(&incarnation),
        json!({"op": "stop", "grace_secs": 1}),
    ));
    assert!(wait_gone(pid, Duration::from_secs(10)), "the service ended");
    let freed = c.ok(release(2, 3015, 2, &running));
    assert_eq!(
        freed["counted"],
        json!(1),
        "one slow start still holds: {freed}"
    );
    // The freed slot is usable again, and the ceiling binds once more.
    c.ok(reserve(2, 3016, 2));
    let reason = c.refusal(reserve(2, 3017, 2));
    assert!(reason.contains("worker-type-max"), "{reason}");
    d.kill();
}

/// The ancestry charge of a preserved replica survives the restart too. The
/// grant node here holds two replicas of this size while the worker-type
/// ceiling would allow four, so the budget is what refuses the third — before
/// the restart and after it. A restart that reconciled the admission ledger
/// against the journal's incarnations alone would free every replica's charge
/// and admit the third, which is the over-capacity this feature exists to stop.
#[test]
fn a_restart_keeps_the_ancestry_charge_of_every_preserved_replica() {
    let f = Fixture::new("charge");
    let env = [
        ("FASTENV_CR_MAX", "4".to_owned()),
        ("FASTENV_CR_GRANT_MEM", (140u64 << 20).to_string()),
    ];
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let d = f.daemon(&env);
    let mut c = d.client();
    assert_eq!(create(&mut c, 6001, &f.job), 1);
    c.ok(acquire(1, 6002));
    for request in [6003u64, 6004] {
        c.ok(reserve_max(1, request, 1, 4));
    }
    let reason = c.refusal(reserve_max(1, 6005, 1, 4));
    assert!(
        reason.contains("memory_bytes") && reason.contains("exhausted"),
        "the grant holds two of this size: {reason}"
    );
    d.kill();

    let d = f.daemon(&env);
    let mut c = d.client();
    let next = c.ok(acquire(2, 6006));
    assert_eq!(next["epoch"], json!(2));
    assert_eq!(next["replicas"].as_array().map(Vec::len), Some(2));
    let reason = c.refusal(reserve_max(2, 6007, 2, 4));
    assert!(
        reason.contains("memory_bytes") && reason.contains("exhausted"),
        "the preserved replicas are still charged to the grant: {reason}"
    );
    d.kill();
}

// ---- the defeat runs ---------------------------------------------------------

/// The same sequence against a daemon that counts only running replicas, the
/// way a scheduler that reads "healthy replicas" from a status API counts.
/// Undefeated, two slow starts fill the ceiling of two. Defeated, they look
/// like free capacity and four replicas are reserved for the same ceiling.
#[test]
fn defeat_run_counting_only_running_replicas_exceeds_the_same_max() {
    fn reserve_four(tag: &str, defeat: Option<&str>) -> (usize, Vec<String>) {
        let f = Fixture::new(tag);
        let mut env = vec![("FASTENV_CR_MAX", MAX.to_string())];
        if let Some(d) = defeat {
            env.push(("FASTENV_CR_DEFEAT", d.to_owned()));
        }
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let d = f.daemon(&env);
        let mut c = d.client();
        assert_eq!(create(&mut c, 4001, &f.job), 1);
        c.ok(acquire(1, 4002));
        // The first slow start is a real process: reserved, launched, held at
        // the barrier, and reported `starting`. The journal allows one live
        // incarnation per service, so it is the only one.
        let first = c.ok(reserve(1, 4003, 1))["replica"]
            .as_str()
            .unwrap()
            .to_owned();
        let prepared =
            operation_result(&c.ok(envelope(1, 4004, Some(1), json!({"op": "prepare"}))));
        let inc = prepared["incarnation"].as_str().unwrap().to_owned();
        let pid = prepared["pid"].as_u64().unwrap() as u32;
        c.ok(replica_state(1, 4005, 1, &first, "starting", Some(&inc)));
        // The second is a reservation whose launch is still in flight:
        // chapter 6's "already reserved starts count as capacity".
        c.ok(reserve(1, 4006, 1));
        // Two more, past the ceiling of two.
        let mut admitted = 2;
        let mut refusals = vec![];
        for request in [4010u64, 4011] {
            let r = c.call(reserve(1, request, 1));
            if r["ok"] == json!(true) {
                admitted += 1;
            } else {
                refusals.push(
                    r["error"]["refusal"]["reason"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                );
            }
        }
        d.kill();
        // The prepared job dies with its daemon's barrier: it ran no image code.
        assert!(
            wait_gone(pid, Duration::from_secs(10)),
            "the held job ended"
        );
        (admitted, refusals)
    }

    let (admitted, refusals) = reserve_four("def-count-off", None);
    assert_eq!(admitted, 2, "two slow starts fill a ceiling of two");
    assert_eq!(refusals.len(), 2, "{refusals:?}");
    for r in &refusals {
        assert!(r.contains("worker-type-max"), "{r}");
    }

    let (admitted, refusals) = reserve_four("def-count-on", Some("count-running-only"));
    assert!(
        refusals.is_empty(),
        "the defeated count admits everything: {refusals:?}"
    );
    assert_eq!(
        admitted, 4,
        "counting only running replicas reserved four for a ceiling of {MAX}"
    );
}

/// The same restart sequence against a daemon that does not fence epochs. The
/// predecessor resumes, decides its own slow start timed out, and frees the
/// slot the successor already owns; the slot is handed out again, so three
/// replicas of a worker type whose ceiling is two are in flight at once.
/// Fenced, the predecessor's release is refused and no third slot exists.
#[test]
fn defeat_run_without_epoch_fencing_a_resumed_controller_exceeds_the_same_max() {
    fn stale_sequence(tag: &str, defeat: Option<&str>) -> (Vec<String>, bool) {
        let f = Fixture::new(tag);
        let mut env = vec![("FASTENV_CR_MAX", MAX.to_string())];
        if let Some(d) = defeat {
            env.push(("FASTENV_CR_DEFEAT", d.to_owned()));
        }
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let d = f.daemon(&env);
        let mut c = d.client();
        assert_eq!(create(&mut c, 5001, &f.job), 1);
        c.ok(acquire(1, 5002));
        let mut slots = vec![c.ok(reserve(1, 5003, 1))["replica"]
            .as_str()
            .unwrap()
            .to_owned()];
        // The machine stops with that slow start in flight.
        d.kill();

        let d = f.daemon(&env);
        let mut c = d.client();
        // The successor adopts the reservation and fills the ceiling.
        let next = c.ok(acquire(2, 5004));
        assert_eq!(next["epoch"], json!(2));
        assert_eq!(next["replicas"].as_array().map(Vec::len), Some(1));
        slots.push(
            c.ok(reserve(2, 5005, 2))["replica"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
        // The predecessor resumes and frees the slot it still believes is its
        // own, under the epoch it still holds.
        let freed = c.call(release(1, 5006, 1, &slots[0]));
        let released = freed["ok"] == json!(true);
        if released {
            slots.push(
                c.ok(reserve(2, 5007, 2))["replica"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        d.kill();
        (slots, released)
    }

    let (slots, released) = stale_sequence("def-fence-on", None);
    assert!(!released, "the fenced predecessor frees nothing");
    assert_eq!(
        slots.len(),
        2,
        "two slots for a ceiling of {MAX}: {slots:?}"
    );

    let (slots, released) = stale_sequence("def-fence-off", Some("no-epoch-fence"));
    assert!(released, "the unfenced predecessor's release is admitted");
    assert_eq!(
        slots.len(),
        3,
        "three slots were handed out for a ceiling of {MAX}: {slots:?}"
    );
    let distinct: BTreeSet<&String> = slots.iter().collect();
    assert_eq!(
        distinct.len(),
        3,
        "and every one of them is a distinct replica"
    );
}

// ---- no helper outlives its test ---------------------------------------------

/// Start a daemon, then fail the test body the way a load-induced connect
/// failure does. Returns the helper's exact pid once the panic has unwound
/// through the daemon's guard.
fn panic_after_starting_the_daemon(f: &Fixture, reap_on_drop: bool) -> u32 {
    let pid = std::cell::Cell::new(0u32);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut d = f.daemon(&[]);
        d.helper.reap_on_drop = reap_on_drop;
        pid.set(d.helper.pid());
        assert!(alive(pid.get()), "the daemon helper is running");
        panic!("a test body fails after its daemon started");
    }));
    assert!(unwound.is_err(), "the test body panicked");
    pid.get()
}

/// A test that panics after starting its daemon leaves no helper behind: the
/// guard kills and reaps the exact child on the unwind, so its pid is gone at
/// once — not a zombie, not a 26-minute straggler.
#[test]
fn a_panicking_test_leaves_no_daemon_helper_running() {
    let f = Fixture::new("leak");
    let pid = panic_after_starting_the_daemon(&f, true);
    assert!(
        !alive(pid),
        "the daemon helper {pid} outlived the panicking test"
    );
}

/// Defeat run: the same panic with the guard's drop switched off, as the
/// fixture was before this feature. The helper is still running after the
/// test body has unwound, so the leak test above would fail. The run then
/// ends that exact pid itself.
#[test]
fn defeat_run_without_the_guard_the_daemon_helper_outlives_the_panic() {
    let f = Fixture::new("leakdef");
    let pid = panic_after_starting_the_daemon(&f, false);
    let leaked = alive(pid);
    // Stop only the exact child this run started, and reap it.
    // SAFETY: pid is this process's own unreaped child.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
        libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), 0);
    }
    assert!(
        leaked,
        "without the guard the daemon helper {pid} survives the panic"
    );
}

// ---- process helpers --------------------------------------------------------

fn alive(pid: u32) -> bool {
    matches!(
        fastenv::recovery::observe_proc(Path::new("/proc"), pid),
        Ok(Some(_))
    )
}

fn wait_gone(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !alive(pid)
}

fn end_client(mut c: Helper) {
    c.reap();
}

// ---- the daemon and the second client, re-executed from this binary ---------

/// Enrol one pinned host process as `principal` and write it a job-scoped
/// token. The operator does this; authority never comes from a request field.
fn enrol_and_issue(
    server: &Arc<wire_server::Server>,
    dir: &Path,
    boot: &str,
    uid: u32,
    generation: u64,
    principal: &str,
    pid: u32,
) {
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .expect("observe the client")
        .expect("the client is gone");
    let peer = Peer {
        uid,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(Enrollment::controller(principal, &peer, boot))
        .expect("enrol the client");
    let issued = server
        .authority()
        .issue_root(principal, JOB, grant(), None, None)
        .expect("issue the client's token");
    let path = dir.join(format!("token-{principal}.{generation}"));
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, issued.token.expose()).unwrap();
    std::fs::rename(&tmp, &path).unwrap();
}

/// The daemon. It is not a test: it runs only when a fixture above starts this
/// binary again with FASTENV_CR_DAEMON=1, and it never returns.
#[test]
fn controller_reservations_daemon_helper() {
    if std::env::var("FASTENV_CR_DAEMON").as_deref() != Ok("1") {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("FASTENV_CR_DIR").unwrap());
    let job = PathBuf::from(std::env::var_os("FASTENV_CR_JOB").unwrap());
    let sock = PathBuf::from(std::env::var_os("FASTENV_CR_SOCKET").unwrap());
    let generation: u64 = std::env::var("FASTENV_CR_GENERATION")
        .unwrap()
        .parse()
        .unwrap();
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    assert_ne!(uid, 0, "the version 1 server never runs as host root");

    let host = fixture::Host::new(&dir.join("host")).expect("the fixture host");
    let boot = host_boot_id().expect("boot id");
    let mut cfg = wire_server::Config::new(
        dir.join("state"),
        &boot,
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    // The operator's replica ceiling. A worker type with none has no
    // reservation authority at all.
    if let Ok(max) = std::env::var("FASTENV_CR_MAX") {
        cfg.worker_max
            .insert(SERVICE.to_owned(), max.parse().expect("a ceiling"));
    }
    if let Ok(ms) = std::env::var("FASTENV_CR_LEASE_MS") {
        cfg.lease_ms = ms.parse().expect("a lease");
    }
    // A narrower grant than the work budget, so the ancestry budget binds
    // before the worker-type ceiling does.
    if let Ok(bytes) = std::env::var("FASTENV_CR_GRANT_MEM") {
        cfg.grant_limits.memory_bytes = bytes.parse().expect("a byte count");
    }
    #[cfg(debug_assertions)]
    {
        cfg.defeat = match std::env::var("FASTENV_CR_DEFEAT").as_deref() {
            Ok("count-running-only") => wire_server::Defeat::CountRunningReplicasOnly,
            Ok("no-epoch-fence") => wire_server::Defeat::NoEpochFence,
            _ => wire_server::Defeat::None,
        };
    }
    let launcher = Arc::new(PlainHold {
        dir: job.clone(),
        defeat: None,
    });
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe()))
        .expect("open the version 1 server");
    eprintln!("daemon {generation}: recovery {:?}", server.recovery());

    // Bound before any token is published: a client connects as soon as it
    // reads one. A successor also finds the killed daemon's stale socket file,
    // which refuses every connection until this bind replaces it.
    let listener = fastenv::service::bind(&sock).expect("bind the socket");

    // The operator enrols one pinned host process per principal and issues it
    // one job-scoped token. Authority never comes from a request field.
    let pid_a: u32 = std::env::var("FASTENV_CR_PID_A").unwrap().parse().unwrap();
    enrol_and_issue(&server, &dir, &boot, uid, generation, A, pid_a);
    // The second client, when the fixture has one and has asked for it. Its
    // pid file is written by that process itself.
    let (bg, dir_b, boot_b) = (Arc::clone(&server), dir.clone(), boot.clone());
    std::thread::spawn(move || loop {
        if dir_b.join("enrol-b").exists() {
            if let Ok(text) = std::fs::read_to_string(dir_b.join("client-b.pid")) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    enrol_and_issue(&bg, &dir_b, &boot_b, uid, generation, B, pid);
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    });

    server.serve(listener).expect("serve");
}

/// The second real service client. It publishes its own pid for the operator
/// to enrol, waits for its token and for the start gate, sends every line of
/// its script on one connection, and writes the replies.
#[test]
fn controller_reservations_second_client_helper() {
    if std::env::var("FASTENV_CR_CLIENT").as_deref() != Ok("1") {
        return;
    }
    let sock = PathBuf::from(std::env::var_os("FASTENV_CR_SOCKET").unwrap());
    let token_path = PathBuf::from(std::env::var_os("FASTENV_CR_TOKEN").unwrap());
    let pid_path = PathBuf::from(std::env::var_os("FASTENV_CR_PID_FILE").unwrap());
    let script_path = PathBuf::from(std::env::var_os("FASTENV_CR_SCRIPT").unwrap());
    let replies_path = PathBuf::from(std::env::var_os("FASTENV_CR_REPLIES").unwrap());
    let go = PathBuf::from(std::env::var_os("FASTENV_CR_GO").unwrap());
    write_atomic(&pid_path, &std::process::id().to_string());
    let token = wait_for_file(&token_path, Duration::from_secs(60), "this client's token");
    let script: Vec<Value> = serde_json::from_str(&wait_for_file(
        &script_path,
        Duration::from_secs(60),
        "a script",
    ))
    .expect("the script is JSON");
    let s = UnixStream::connect(&sock).expect("connect to the daemon");
    let mut w = s.try_clone().unwrap();
    let mut r = BufReader::new(s);
    // Both clients start together.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !go.exists() {
        assert!(Instant::now() < deadline, "the start gate never opened");
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut replies = vec![];
    for mut line in script {
        line["token"] = Value::String(token.clone());
        let mut out = line.to_string();
        out.push('\n');
        w.write_all(out.as_bytes()).expect("write a request");
        w.flush().unwrap();
        let mut reply = String::new();
        r.read_line(&mut reply).expect("read a reply");
        replies.push(serde_json::from_str::<Value>(&reply).expect("a JSON reply"));
    }
    write_atomic(&replies_path, &serde_json::to_string(&replies).unwrap());
    // The test ends this process.
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}
