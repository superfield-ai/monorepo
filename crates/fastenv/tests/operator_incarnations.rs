// The operator lists every incarnation of a running server and stops one by id, whatever principal started
// it (feature `fastenv-operator-lists-and-stops-any-incarnation`).
//
// Canonical docs: "The operator list and stop, as implemented" in crates/fastenv/docs/service-seam.md.
//
// REAL: a `wire_server::Server` on a real journal and the real admission ledger, the real operator socket
// (`watcher_token::bind`, `serve_record`), the shipped `fastenv list-incarnations` and `stop-incarnation`
// commands, one principal enrolled through the real `enroll-controller` verb and a second answered by `Server::answer`, each starting a real child
// process (`/bin/sh`) through the server's lifecycle frames with its own job token, and the pidfd identity
// check, signals and reaping of the server's stop.
//
// FIXTURE: the cgroup host and the launcher (`CapturingHold`: a forked child, no namespace and no
// isolation). Advisory, development host. NOT PROVEN HERE: a stop under the installed grant-tier launcher
// with a real cgroup (the stop code is the wire stop's, which `tests/grant_host.rs` runs there), and a
// `kill` of a job that the server adopted after a restart through this verb.
//
// - `the_operator_lists_both_principals_and_stops_one_by_id`
// - `a_job_token_cannot_list_or_stop_and_the_operator_socket_refuses_a_workload_peer` (defeat)
// - `the_fastenv_commands_list_and_stop_and_are_refused_without_the_operator_socket`

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::backend::{Cursor, IncarnationId, Lifecycle};
use fastenv::journal::EventPage;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::Grant;
use fastenv::watcher_token::{self, JobPolicy, Record};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

#[path = "support/agent_rig.rs"]
mod agent_rig;
use agent_rig::{digest, uuid, CapturingHold};

const WORKER: &str = "platform-worker";
const OTHER: &str = "second-worker";
const DEPLOYMENT: &str = "monorepo";

fn job_a() -> String {
    format!("op-{}", uuid(21))
}

fn job_b() -> String {
    format!("other-{}", uuid(22))
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("fe-oi-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn grant() -> Grant {
    Grant {
        ops: set(&[
            "create",
            "prepare",
            "activate",
            "stop",
            "remove",
            "status",
            "operation",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[]),
        images: set(&[&digest()]),
        profiles: set(&["native-agent"]),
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
        ..Grant::default()
    }
}

fn record() -> Record {
    let job = |p: &str| JobPolicy {
        prefix: p.into(),
        max_ttl_secs: 60,
    };
    Record {
        watchers: BTreeSet::new(),
        controllers: BTreeMap::from([(WORKER.to_owned(), grant()), (OTHER.to_owned(), grant())]),
        jobs: BTreeMap::from([
            (WORKER.to_owned(), job("op-")),
            (OTHER.to_owned(), job("other-")),
        ]),
        volumes: BTreeMap::new(),
    }
}

struct Rig {
    root: tempfile::TempDir,
    host: &'static fixture::Host,
    server: Arc<wire_server::Server>,
    v1: PathBuf,
    operator: PathBuf,
    next: std::cell::Cell<u64>,
}

fn rig(tag: &str) -> Rig {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let root = private_dir(tag);
    let host: &'static fixture::Host = Box::leak(Box::new(
        fixture::Host::new(&root.path().join("host")).unwrap(),
    ));
    let job = root.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        root.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec!["native-agent".into()];
    let server = wire_server::Server::open(
        cfg,
        Arc::new(CapturingHold {
            dir: job,
            binds: Arc::new(Mutex::new(Vec::new())),
        }),
        Box::new(host.probe()),
    )
    .unwrap();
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
        let _ = watcher_token::serve_record(listener, serving, record());
    });
    let r = Rig {
        root,
        host,
        server,
        v1,
        operator,
        next: std::cell::Cell::new(100),
    };
    // One peer process is one principal, so only WORKER is this test process. OTHER's requests are
    // handed to the server's own `answer` as OTHER, as the gate would after it verified OTHER's token.
    watcher_token::request_enroll(&r.operator, WORKER, std::process::id(), None)
        .expect("enroll the worker");
    r
}

fn call_on(v1: &Path, mut line: Value) -> Value {
    let s = UnixStream::connect(v1).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    line["protocol"] = json!(1);
    let mut w = s.try_clone().unwrap();
    writeln!(w, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s.take(1 << 20)).read_line(&mut out).unwrap();
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
}

fn alive(pid: u32) -> bool {
    // A zombie still has a /proc entry. Only a process the server has reaped is gone.
    Path::new(&format!("/proc/{pid}")).exists()
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Started {
    token: Option<String>,
    job: String,
    inc: String,
    pid: u32,
}

impl Started {
    fn token(&self) -> &str {
        self.token.as_deref().expect("the worker's job has a token")
    }
}

impl Rig {
    /// One lifecycle frame. With a token it goes over the wire socket. Without one it is answered as
    /// `principal` directly by the server.
    fn mutate(
        &self,
        who: (&str, Option<&str>),
        job: &str,
        gen: Option<u64>,
        inc: Option<&str>,
        body: Value,
    ) -> Value {
        let n = self.next.get();
        self.next.set(n + 1);
        let mut line = json!({
            "session": uuid(if who.0 == WORKER { 1 } else { 2 }), "request": uuid(n),
            "scope": {"deployment_id": DEPLOYMENT, "service_id": job},
            "expected_generation": gen, "incarnation": inc, "body": body,
        });
        match who {
            (_, Some(token)) => {
                line["token"] = json!(token);
                call_on(&self.v1, line)
            }
            (principal, None) => {
                line["protocol"] = json!(1);
                self.server.answer(principal, &line)
            }
        }
    }

    /// A job of `principal`, running `sleep`, started with its own job token.
    fn start(&self, principal: &str, job: &str) -> Started {
        let token = (principal == WORKER).then(|| {
            watcher_token::request_grant_job_with_volumes(&self.operator, principal, job, 60, &[])
                .expect("grant the job token")
                .token
                .expose()
                .to_owned()
        });
        let who = (principal, token.as_deref());
        let spec = json!({
            "image": {"repository": "acme/agent", "digest": digest()},
            "command": ["/bin/sh", "-c", "sleep 120"],
            "env": {}, "network": {"egress": [], "ingress": []},
            "limits": {"memory_bytes": 256u64 << 20, "cpus": 1.0, "pids": 64,
                       "disk_bytes": 64u64 << 20, "wall_clock_secs": 0},
            "tier": "grant", "profile": "native-agent",
            "credentials": {"mode": "none"}, "volumes": [], "files": [], "readiness": null,
        });
        let ok = |v: &Value| v["ok"] == json!(true) && v["result"]["state"] == json!("succeeded");
        let c = self.mutate(who, job, None, None, json!({"op": "create", "spec": spec}));
        assert!(ok(&c), "create: {c}");
        let p = self.mutate(who, job, Some(1), None, json!({"op": "prepare"}));
        assert!(ok(&p), "prepare: {p}");
        let inc = p["result"]["result"]["incarnation"]
            .as_str()
            .unwrap()
            .to_owned();
        let a = self.mutate(who, job, Some(1), Some(&inc), json!({"op": "activate"}));
        assert!(ok(&a), "activate: {a}");
        let pid = self
            .row(&inc)
            .pid
            .expect("a running incarnation lists its pid");
        Started {
            token,
            job: job.to_owned(),
            inc,
            pid,
        }
    }

    fn rows(&self) -> Vec<wire_server::OperatorIncarnation> {
        watcher_token::request_list_incarnations(&self.operator).expect("the operator list")
    }

    fn row(&self, inc: &str) -> wire_server::OperatorIncarnation {
        self.rows()
            .into_iter()
            .find(|r| r.id == inc)
            .unwrap_or_else(|| panic!("{inc} is not listed"))
    }

    fn events_text(&self, principal: &str, job: &str, inc: &str) -> String {
        let scope = fastenv::backend::Scope {
            deployment_id: serde_json::from_value(json!(DEPLOYMENT)).unwrap(),
            service_id: serde_json::from_value(json!(job)).unwrap(),
        };
        let id = IncarnationId::parse(inc).unwrap();
        match self
            .server
            .journal()
            .events_scoped(principal, Some(&scope), Some(&id), Cursor(0), 1000)
            .unwrap()
        {
            EventPage::Events { events, .. } => format!("{events:?}"),
            other => panic!("{other:?}"),
        }
    }

    fn reserved(&self, inc: &str) -> bool {
        self.server.ledger().reservation(inc).is_some()
    }
}

fn operator_file(root: &Path) -> PathBuf {
    let f = root.join("operator.json");
    std::fs::write(
        &f,
        json!({
            "state_dir": root.join("op"),
            "controllers": {WORKER: {
                "ops": ["create", "prepare", "activate", "stop", "remove", "status", "operation"],
                "deployments": [DEPLOYMENT], "profiles": ["native-worker"], "images": [digest()],
                "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8000, "pids": 4096,
                             "disk_bytes": 1u64 << 40, "wall_clock_secs": 86400},
                "job_prefix": "op-", "job_max_ttl_secs": 60,
            }},
        })
        .to_string(),
    )
    .unwrap();
    f
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(fastenv_bin::path())
        .args(args)
        .output()
        .unwrap()
}

// ---- tests -----------------------------------------------------------------------------------

#[test]
fn the_operator_lists_both_principals_and_stops_one_by_id() {
    let r = rig("flow");
    let a = r.start(WORKER, &job_a());
    let b = r.start(OTHER, &job_b());

    // The list shows both, with principal, scope, image, state and pid.
    let rows = r.rows();
    let (ra, rb) = (
        rows.iter().find(|x| x.id == a.inc).expect("a listed"),
        rows.iter().find(|x| x.id == b.inc).expect("b listed"),
    );
    assert_eq!(ra.principal, WORKER);
    assert_eq!(rb.principal, OTHER);
    assert_eq!(
        (ra.deployment.as_str(), ra.service.as_str()),
        (DEPLOYMENT, job_a().as_str())
    );
    assert_eq!(rb.service, job_b());
    assert_eq!(
        ra.image.as_deref(),
        Some(&*format!("acme/agent@{}", digest()))
    );
    assert_eq!(ra.state, Lifecycle::Running);
    assert_eq!(rb.state, Lifecycle::Running);
    assert_eq!(ra.pid, Some(a.pid));
    assert_eq!(rb.pid, Some(b.pid));
    assert!(alive(a.pid) && alive(b.pid));
    assert!(r.reserved(&a.inc) && r.reserved(&b.inc));

    // A malformed and an unknown id are refused by name and touch nothing.
    let e =
        watcher_token::request_stop_incarnation(&r.operator, "not-a-uuid", Some(1)).unwrap_err();
    assert!(e.contains(watcher_token::INCARNATION_ID_MALFORMED), "{e}");
    let e = watcher_token::request_stop_incarnation(&r.operator, &uuid(9999), Some(1)).unwrap_err();
    assert!(e.contains("unknown-incarnation"), "{e}");
    assert!(alive(a.pid) && alive(b.pid));

    // Stop the first by id, as the operator.
    let done = watcher_token::request_stop_incarnation(&r.operator, &a.inc, Some(2))
        .expect("the operator stop");
    assert_eq!(done.incarnation, a.inc);
    wait_for("the stopped job's process to be gone", || !alive(a.pid));

    // It is over, its reservation is released, the journal says who ended it.
    let ra = r.row(&a.inc);
    assert_eq!(ra.state, Lifecycle::Exited);
    assert_eq!(ra.pid, None, "an ended incarnation lists no pid");
    assert!(!r.reserved(&a.inc), "the reservation is released");
    let ev = r.events_text(WORKER, &a.job, &a.inc);
    assert!(ev.contains("stopped by the operator"), "{ev}");
    assert!(
        ev.contains(&format!("uid {}", unsafe { libc::getuid() })),
        "{ev}"
    );
    assert!(ev.contains(" pid "), "{ev}");
    let cg = r.host.cgroup_root().join(format!("inc-{}", a.inc));
    assert!(
        !cg.join("cgroup.procs").exists()
            || std::fs::read_to_string(cg.join("cgroup.procs"))
                .unwrap()
                .trim()
                .is_empty(),
        "the incarnation's cgroup has no member left"
    );

    // The other principal's job is untouched.
    let rb = r.row(&b.inc);
    assert_eq!(rb.state, Lifecycle::Running);
    assert!(alive(b.pid));
    assert!(r.reserved(&b.inc));
    assert!(!r
        .events_text(OTHER, &b.job, &b.inc)
        .contains("stopped by the operator"));

    // A second stop of the same incarnation is the wire stop's own refusal.
    let e = watcher_token::request_stop_incarnation(&r.operator, &a.inc, Some(1)).unwrap_err();
    assert!(e.contains("incarnation-state"), "{e}");
    assert!(alive(b.pid));

    // The operator may stop the second as well, and no wire request of its owner is needed.
    watcher_token::request_stop_incarnation(&r.operator, &b.inc, Some(2)).expect("stop the other");
    wait_for("the second process to be gone", || !alive(b.pid));
    assert_eq!(r.row(&b.inc).state, Lifecycle::Exited);
    assert!(r
        .events_text(OTHER, &b.job, &b.inc)
        .contains("stopped by the operator"));
}

#[test]
fn a_job_token_cannot_list_or_stop_and_the_operator_socket_refuses_a_workload_peer() {
    let r = rig("defeat");
    let a = r.start(WORKER, &job_a());
    let b = r.start(OTHER, &job_b());

    // A principal's job token, on the wire socket, asks for the operator verbs in every shape the
    // wire could read: each is refused and nothing runs.
    for line in [
        json!({"token": a.token(), "query": "list-incarnations"}),
        json!({"token": a.token(), "op": "list-incarnations"}),
        json!({"token": a.token(), "verb": "list-incarnations"}),
        json!({"token": a.token(), "op": "stop-incarnation", "incarnation": b.inc}),
        json!({"token": a.token(), "verb": "stop-incarnation", "id": b.inc}),
        json!({"token": a.token(), "session": uuid(1), "request": uuid(7001),
               "scope": {"deployment_id": DEPLOYMENT, "service_id": &job_b()},
               "incarnation": b.inc, "body": {"op": "stop-incarnation", "grace_secs": 1}}),
    ] {
        let v = call_on(&r.v1, line.clone());
        assert_eq!(v["ok"], json!(false), "{line} was answered: {v}");
        assert!(
            v.get("incarnations").is_none() && v["result"]["state"] != json!("succeeded"),
            "{line}: {v}"
        );
    }

    // The ordinary stop of a token naming an incarnation it does not own is refused too: the token
    // names one job, and the other principal's job is outside it.
    let v = r.mutate(
        (WORKER, Some(a.token())),
        &job_b(),
        Some(1),
        Some(&b.inc),
        json!({"op": "stop", "grace_secs": 1}),
    );
    assert_eq!(v["ok"], json!(false), "{v}");
    assert!(
        alive(b.pid),
        "the refused stop ended the other principal's job"
    );
    assert_eq!(r.row(&a.inc).state, Lifecycle::Running);
    assert_eq!(r.row(&b.inc).state, Lifecycle::Running);

    // The operator socket refuses a peer inside the job cgroup root and a peer of another uid, so a
    // workload that reaches the socket cannot list or stop.
    let uid = unsafe { libc::getuid() };
    let inside = format!("{}/inc-{}", r.host.reported_root(), a.inc);
    let e = watcher_token::check_operator_peer(&r.server, uid, &inside).unwrap_err();
    assert_eq!(e.reason, watcher_token::OPERATOR_PEER_REFUSED);
    let e = watcher_token::check_operator_peer(&r.server, uid + 1, "/").unwrap_err();
    assert_eq!(e.reason, watcher_token::OPERATOR_PEER_REFUSED);

    // A request the operator socket does not read as its own verb is refused, never as a stop.
    let raw = |line: Value| -> String {
        let mut s = UnixStream::connect(&r.operator).unwrap();
        writeln!(s, "{line}").unwrap();
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out).unwrap();
        out
    };
    let m = raw(json!({"verb": "stop-incarnation", "id": b.inc, "principal": OTHER}));
    assert!(m.contains("request-malformed"), "{m}");
    let m = raw(json!({"verb": "list-incarnations", "principal": OTHER}));
    assert!(m.contains("request-malformed"), "{m}");
    assert!(alive(a.pid) && alive(b.pid));
}

#[test]
fn the_fastenv_commands_list_and_stop_and_are_refused_without_the_operator_socket() {
    let r = rig("cli");
    let cfg = operator_file(r.root.path());
    let cfg = cfg.to_str().unwrap();
    let a = r.start(WORKER, &job_a());
    let b = r.start(OTHER, &job_b());

    let o = run(&["list-incarnations", "--wire-config", cfg]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    for (inc, who, svc, pid) in [
        (&a.inc, WORKER, job_a(), a.pid),
        (&b.inc, OTHER, job_b(), b.pid),
    ] {
        let line = out
            .lines()
            .find(|l| l.starts_with(inc.as_str()))
            .unwrap_or_else(|| panic!("{inc} not printed: {out}"));
        assert!(line.contains(&format!("principal {who}")), "{line}");
        assert!(
            line.contains(&format!("scope {DEPLOYMENT}/{svc}")),
            "{line}"
        );
        assert!(
            line.contains(&format!("image acme/agent@{}", digest())),
            "{line}"
        );
        assert!(line.contains("state running"), "{line}");
        assert!(line.ends_with(&format!("pid {pid}")), "{line}");
    }

    let o = run(&[
        "stop-incarnation",
        "--wire-config",
        cfg,
        "--id",
        &a.inc,
        "--grace-secs",
        "2",
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains(&format!("stopped {}", a.inc)));
    wait_for("the stopped process", || !alive(a.pid));
    assert!(alive(b.pid));
    let o = run(&["stop-incarnation", "--wire-config", cfg, "--id", &a.inc]);
    assert_eq!(o.status.code(), Some(1));

    // No operator socket behind the config: both are refused, and nothing is stopped.
    let other = private_dir("nosock");
    let cfg2 = operator_file(other.path());
    let cfg2 = cfg2.to_str().unwrap();
    for args in [
        vec!["list-incarnations", "--wire-config", cfg2],
        vec!["stop-incarnation", "--wire-config", cfg2, "--id", &b.inc],
    ] {
        let o = run(&args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("operator.sock"),
            "{}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    // No config at all: the command does not parse.
    for args in [
        vec!["list-incarnations"],
        vec!["stop-incarnation", "--id", &b.inc],
    ] {
        let o = run(&args);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
    }
    assert!(alive(b.pid));
    assert_eq!(r.row(&b.inc).state, Lifecycle::Running);
}
