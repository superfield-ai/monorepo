// A job started through the installed fastenv-ns launcher has its stdout and stderr captured, and the
// controller reads them through the version 1 `logs` stream (feature `fastenv-ns-job-output-capture`).
//
// Canonical docs: "Not in this seam" and "The job output capture" in crates/fastenv/docs/service-seam.md.
//
// REAL: the shipped `fastenv serve --wire-config` binary with the INSTALLED launcher
// (`/usr/local/libexec/fastenv/fastenv-ns`, its AppArmor userns grant), an `images` block over the local
// authorized registry stand-in serving one pinned layer (`/bin/sh`), the real operator socket, real job
// tokens that name one job, and the real version 1 socket. The program under test is `/bin/sh` in the
// pinned tree. These tests run only with `FASTENV_HOST_GRANT=1` on a host with a delegated cgroup v2
// subtree, and print "not run" otherwise.
//
// NOT PROVEN here: the redaction of a planted secret (`wire_streams.rs`, fixture launcher), a monitor
// reading the protected raw spool (CCSD), output of a job that has several processes writing at once, and
// any host other than this one.
//
// - `a_jobs_stdout_and_stderr_are_read_through_logs_by_its_own_token_and_no_other`
// - `output_over_the_spool_bound_is_a_counted_gap_and_the_job_exits_normally`
// - `defeat_run_a_launcher_with_no_capture_pipe_serves_no_output`
// - `defeat_run_a_config_with_no_capture_section_serves_no_logs`

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fastenv::conformance::registry_stand_in::{job_root_layer, RegistryStandIn};
use fastenv::watcher_token;
use serde_json::{json, Value};

const PRINCIPAL: &str = "capture-worker";
const OTHER: &str = "capture-other";
const DEPLOYMENT: &str = "capture-tasks";

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn job_name(n: u64) -> String {
    format!("op-{}", uuid(n))
}

fn other_job_name(n: u64) -> String {
    format!("zz-{}", uuid(n))
}

/// True when the grant-host runs should run.
fn host_ready(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "{test}: needs the installed fastenv-ns with its AppArmor userns grant, \
             set FASTENV_HOST_GRANT=1 on a grant host"
            ),
        );
        return false;
    }
    if let Err(e) = fastenv::grant::probe() {
        panic!("FASTENV_HOST_GRANT=1, yet the probe refuses: {e}");
    }
    if fastenv::wire_serve::delegated_placement().is_err() {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("{test}: needs a cgroup v2 subtree delegated to this uid"),
        );
        return false;
    }
    true
}

struct Harness {
    child: Child,
    watchdog: Child,
    sleeper: Child,
    dir: PathBuf,
    v1: PathBuf,
    operator: PathBuf,
    served: String,
    _registry: RegistryStandIn,
}

impl Drop for Harness {
    fn drop(&mut self) {
        for c in [&mut self.child, &mut self.watchdog, &mut self.sleeper] {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn controller(images: &[&str], job_prefix: &str) -> Value {
    json!({
        "ops": ["create","prepare","activate","stop","remove","status","operation","capabilities","events","logs","snapshot"],
        "deployments": [DEPLOYMENT],
        "images": images,
        "profiles": ["native-worker"],
        "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                     "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
        "job_prefix": job_prefix, "job_max_ttl_secs": 3600,
    })
}

/// A real `fastenv serve` with the installed launcher. `capture` is the spool byte bound, or `None` for a
/// config with no capture section. `defeat_pipe` runs the daemon with the capture pipe removed.
fn start(tag: &str, capture: Option<u64>, defeat_pipe: bool) -> Harness {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let dir = base.join(format!("nc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    // A short directory: a socket address holds 107 bytes.
    let rd = base.join(format!("ncr-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&rd);
    std::fs::create_dir_all(&rd).unwrap();
    let mut registry = RegistryStandIn::start(&rd).unwrap();
    registry.remove_on_drop(rd);
    let layer = job_root_layer(&["/bin/sh"]).unwrap();
    let served = registry.serve("r/t", &layer).unwrap();
    let mut config = json!({
        "state_dir": dir.join("op"),
        "images": {
            "cache_dir": dir.join("cache"), "registry_socket": registry.socket(), "policy_revision": 1,
            "principals": {PRINCIPAL: ["r/t"], OTHER: ["r/t"]},
            "max_bytes": 1u64 << 30, "max_files": 100_000, "max_secs": 120,
        },
        "controllers": {
            PRINCIPAL: controller(&[&served], "op-"),
            OTHER: controller(&[&served], "zz-"),
        },
    });
    if let Some(bound) = capture {
        config["capture"] = json!({"max_raw_bytes": bound});
    }
    let cfg = dir.join("operator.json");
    std::fs::write(&cfg, config.to_string()).unwrap();
    let fastenv = fastenv_bin::path();
    let watchdog = Command::new(fastenv)
        .arg("watchdog")
        .arg("--wire-config")
        .arg(&cfg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let v1 = dir.join("v1.sock");
    let mut serve = Command::new(fastenv);
    serve
        .arg("serve")
        .arg("--wire-config")
        .arg(&cfg)
        .arg("--wire-socket")
        .arg(&v1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if defeat_pipe {
        serve.env("FASTENV_DEFEAT_NS_NO_CAPTURE_PIPE", "1");
    }
    let mut child = serve.spawn().unwrap();
    let parsed =
        fastenv::wire_serve::OperatorConfig::parse(&std::fs::read_to_string(&cfg).unwrap())
            .unwrap();
    let operator = fastenv::wire_serve::operator_socket(&parsed);
    let until = Instant::now() + Duration::from_secs(30);
    while !(operator.exists() && v1.exists()) {
        if let Some(st) = child.try_wait().unwrap() {
            let mut err = String::new();
            let _ = child.stderr.take().unwrap().read_to_string(&mut err);
            panic!("fastenv serve exited {st}: {err}");
        }
        assert!(Instant::now() < until, "fastenv serve opened no sockets");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    // This test process is the first controller. A second process stands in for the other principal.
    let sleeper = Command::new("sleep")
        .arg("600")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    watcher_token::request_enroll(&operator, PRINCIPAL, std::process::id(), None).unwrap();
    watcher_token::request_enroll(&operator, OTHER, sleeper.id(), None).unwrap();
    Harness {
        child,
        watchdog,
        sleeper,
        dir,
        v1,
        operator,
        served,
        _registry: registry,
    }
}

fn call(h: &Harness, token: &str, mut line: Value) -> Value {
    let s = UnixStream::connect(&h.v1).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    line["protocol"] = json!(1);
    line["token"] = json!(token);
    let mut w = s.try_clone().unwrap();
    writeln!(w, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s.take(1 << 20)).read_line(&mut out).unwrap();
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
}

/// The capabilities the daemon advertises in its hello.
fn hello(h: &Harness, token: &str) -> Value {
    let s = UnixStream::connect(&h.v1).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut w = s.try_clone().unwrap();
    writeln!(
        w,
        "{}",
        json!({"op": "capabilities", "hello": {"versions": [1]}, "token": token})
    )
    .unwrap();
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).unwrap();
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("hello {out:?}: {e}"))
}

fn mutate(
    h: &Harness,
    token: &str,
    job: &str,
    n: u64,
    generation: Option<u64>,
    incarnation: Option<&str>,
    body: Value,
) -> Value {
    call(
        h,
        token,
        json!({
            "session": uuid(1), "request": uuid(n),
            "scope": {"deployment_id": DEPLOYMENT, "service_id": job},
            "expected_generation": generation, "incarnation": incarnation, "body": body,
        }),
    )
}

fn spec(h: &Harness, script: &str) -> Value {
    json!({
        "image": {"repository": "r/t", "digest": h.served},
        "command": ["/bin/sh", "-c", script],
        "env": {}, "network": {"egress": [], "ingress": []},
        "limits": {"memory_bytes": 256u64 << 20, "cpus": 1.0, "pids": 64,
                   "disk_bytes": 64u64 << 20, "wall_clock_secs": 120},
        "tier": "grant", "profile": "native-worker",
        "credentials": {"mode": "none"}, "volumes": [], "files": [], "readiness": null,
    })
}

/// create, prepare and activate `job` under its own `token`. Returns the incarnation.
fn start_job(h: &Harness, token: &str, job: &str, script: &str) -> String {
    let ok = |v: &Value| v["ok"] == json!(true) && v["result"]["state"] == json!("succeeded");
    let c = mutate(
        h,
        token,
        job,
        1,
        None,
        None,
        json!({"op": "create", "spec": spec(h, script)}),
    );
    assert!(ok(&c), "create: {c}");
    let p = mutate(h, token, job, 2, Some(1), None, json!({"op": "prepare"}));
    assert!(ok(&p), "prepare: {p}");
    let inc = p["result"]["result"]["incarnation"]
        .as_str()
        .unwrap()
        .to_owned();
    let a = mutate(
        h,
        token,
        job,
        3,
        Some(1),
        Some(&inc),
        json!({"op": "activate"}),
    );
    assert!(ok(&a), "activate: {a}");
    inc
}

/// Open the `logs` stream of `inc` under `token`. The open reply and every frame up to the end frame.
fn read_logs(h: &Harness, token: &str, inc: &str) -> (Value, Vec<Value>) {
    let s = UnixStream::connect(&h.v1).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
    let mut w = s.try_clone().unwrap();
    let open = json!({"protocol": 1, "query": "logs", "incarnation": inc, "token": token,
                      "from": {"segment": 0, "offset": 0},
                      "stream": {"buffer": 8, "deadline_ms": 30_000}});
    writeln!(w, "{open}").unwrap();
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{line:?}: {e}"));
    let mut frames = Vec::new();
    if reply["ok"] != json!(true) {
        return (reply, frames);
    }
    loop {
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let v: Value = serde_json::from_str(&line).unwrap();
                let end = v.get("end").is_some();
                frames.push(v);
                if end {
                    break;
                }
            }
        }
    }
    (reply, frames)
}

fn text_of(frames: &[Value]) -> String {
    frames
        .iter()
        .filter_map(|f| f["item"]["text"].as_str())
        .collect()
}

fn ended_with(frames: &[Value]) -> String {
    frames
        .iter()
        .find_map(|f| {
            f.get("end")
                .map(|e| e["reason"].as_str().unwrap().to_owned())
        })
        .unwrap_or_default()
}

fn grant(h: &Harness, principal: &str, job: &str) -> String {
    watcher_token::request_grant_job(&h.operator, principal, job, 600)
        .unwrap_or_else(|e| panic!("grant {job}: {e}"))
        .token
        .expose()
        .to_owned()
}

/// Wait until the job's snapshot says it exited, and return its row.
fn exited(h: &Harness, token: &str, job: &str) -> Value {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let v = call(
            h,
            token,
            json!({"query": "snapshot", "scope": {"deployment_id": DEPLOYMENT, "service_id": job}}),
        );
        if v["result"]["services"][0]["lifecycle"] == json!("exited") {
            return v;
        }
        assert!(Instant::now() < until, "the job never exited: {v}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

const SCRIPT: &str = "echo OUT-capture-marker; echo ERR-capture-marker >&2; exit 0";

/// The marker test, shared by the proof and its defeat runs: what the job's own token reads.
fn print_and_read(h: &Harness) -> (String, String, Value, Vec<Value>) {
    let (a, b) = (job_name(1), job_name(2));
    let (ta, tb) = (grant(h, PRINCIPAL, &a), grant(h, PRINCIPAL, &b));
    let inc = start_job(h, &ta, &a, SCRIPT);
    let (reply, frames) = read_logs(h, &ta, &inc);
    let _ = tb;
    (inc, a, reply, frames)
}

#[test]
fn a_jobs_stdout_and_stderr_are_read_through_logs_by_its_own_token_and_no_other() {
    let name = "a_jobs_stdout_and_stderr_are_read_through_logs_by_its_own_token_and_no_other";
    if !host_ready(name) {
        return;
    }
    let h = start("marker", Some(1 << 20), false);
    // The daemon advertises the stream.
    let (a, b, o) = (job_name(1), job_name(2), other_job_name(3));
    let (ta, tb, to) = (
        grant(&h, PRINCIPAL, &a),
        grant(&h, PRINCIPAL, &b),
        grant(&h, OTHER, &o),
    );
    let caps = hello(&h, &ta);
    assert!(
        caps["result"]["capabilities"]["logs"] == json!(true),
        "the daemon advertises the logs stream: {caps}"
    );
    let inc = start_job(&h, &ta, &a, SCRIPT);
    let (reply, frames) = read_logs(&h, &ta, &inc);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let text = text_of(&frames);
    assert!(
        text.contains("OUT-capture-marker"),
        "stdout: {text:?} {frames:?}"
    );
    assert!(
        text.contains("ERR-capture-marker"),
        "stderr: {text:?} {frames:?}"
    );
    assert_eq!(ended_with(&frames), "closed", "{frames:?}");
    let row = exited(&h, &ta, &a);
    assert_eq!(
        row["result"]["services"][0]["exit"]["code"],
        json!(0),
        "{row}"
    );

    // Another job's token (same principal) is scope-denied for this incarnation.
    let (reply, frames) = read_logs(&h, &tb, &inc);
    assert!(
        reply.to_string().contains("scope-denied"),
        "another job's token read this job's logs: {reply} {frames:?}"
    );
    assert!(frames.is_empty(), "{frames:?}");
    // Another principal's token is refused too. It is enrolled as a different process, so the gate
    // refuses it at the token (`token-audience-mismatch`) before any scope is read. Either is a refusal.
    let (reply, frames) = read_logs(&h, &to, &inc);
    let shown = reply.to_string();
    assert!(
        shown.contains("scope-denied") || shown.contains("token-audience-mismatch"),
        "another principal read this job's logs: {reply} {frames:?}"
    );
    assert!(frames.is_empty(), "{frames:?}");
    // No token at all.
    let (reply, _) = read_logs(&h, "not-a-token", &inc);
    assert_ne!(reply["ok"], json!(true), "{reply}");
}

/// The bytes of one line the bound script prints, without its newline.
const LINE: usize = 96;

/// The output a stream served with every loss marker taken out, and the bytes the markers count.
fn kept_and_dropped(text: &str) -> (String, u64) {
    let (mut kept, mut dropped) = (String::new(), 0);
    for line in text.split_inclusive('\n') {
        match line.find("[fastenv: gap spool-full") {
            Some(at) => {
                kept.push_str(&line[..at]);
                let count = line
                    .rsplit(", ")
                    .next()
                    .and_then(|t| t.split_whitespace().next())
                    .and_then(|n| n.parse::<u64>().ok());
                dropped += count.unwrap_or_else(|| panic!("a gap with no count: {line:?}"));
            }
            None => kept.push_str(line),
        }
    }
    (kept, dropped)
}

#[test]
fn output_over_the_spool_bound_is_a_counted_gap_and_the_job_exits_normally() {
    let name = "output_over_the_spool_bound_is_a_counted_gap_and_the_job_exits_normally";
    if !host_ready(name) {
        return;
    }
    let bound: u64 = 16 * 1024;
    let h = start("bound", Some(bound), false);
    let a = job_name(11);
    let ta = grant(&h, PRINCIPAL, &a);
    // About 400 KB, more than twenty times the bound, written by the shell's own echo.
    let script = "i=0; while [ $i -lt 4000 ]; do \
        echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; \
        i=$((i+1)); done; echo BOUND-DONE >&2; exit 0";
    let began = Instant::now();
    let inc = start_job(&h, &ta, &a, script);
    // One stream is open while the job runs, and one is opened only after it reads ended.
    let live = read_logs(&h, &ta, &inc);
    let row = exited(&h, &ta, &a);
    assert!(
        began.elapsed() < Duration::from_secs(60),
        "the job was held up past the bound"
    );
    let after = read_logs(&h, &ta, &inc);
    for (when, (reply, frames)) in [("live", live), ("after the end", after)] {
        assert_eq!(reply["ok"], json!(true), "{when}: {reply}");
        assert_eq!(ended_with(&frames), "closed", "{when}: {frames:?}");
        let text = text_of(&frames);
        assert!(
            (text.len() as u64) < bound * 4,
            "{when}: the public stream is bounded: {} bytes",
            text.len()
        );
        let (kept, dropped) = kept_and_dropped(&text);
        // Up to the bound: the first output, to within the line the cut fell in.
        let line = "x".repeat(LINE) + "\n";
        let whole = (bound as usize) / line.len();
        assert!(
            kept.starts_with(&line.repeat(whole)),
            "{when}: the output up to the bound is kept: {} bytes in {text:?}",
            kept.len()
        );
        assert!(
            dropped > 100_000,
            "{when}: a gap record counts the dropped bytes: {dropped}"
        );
        // Every byte the job printed is either served or counted as dropped.
        assert_eq!(
            kept.len() as u64 + dropped,
            4000 * line.len() as u64 + "BOUND-DONE\n".len() as u64,
            "{when}: {} bytes kept and {dropped} counted",
            kept.len()
        );
    }
    // The job was not killed: it ran to its own exit 0.
    assert_eq!(
        row["result"]["services"][0]["exit"]["code"],
        json!(0),
        "{row}"
    );
}

/// Defeat run: with the capture pipe removed from the launcher (debug-only switch in `NsHold`), the same
/// marker run reads no output, so the proof test above would fail.
#[test]
fn defeat_run_a_launcher_with_no_capture_pipe_serves_no_output() {
    let name = "defeat_run_a_launcher_with_no_capture_pipe_serves_no_output";
    if !host_ready(name) {
        return;
    }
    let h = start("nopipe", Some(1 << 20), true);
    let (_inc, _job, _reply, frames) = print_and_read(&h);
    // With no pipe the daemon opens no capture, so the open is refused by name, or serves no marker.
    let text = text_of(&frames);
    assert!(
        !text.contains("OUT-capture-marker") && !text.contains("ERR-capture-marker"),
        "the defeat run still read output, so the capture pipe is not what served it: {text:?}"
    );
}

/// Defeat run: a config with no capture section advertises no `logs` stream and refuses to open one.
#[test]
fn defeat_run_a_config_with_no_capture_section_serves_no_logs() {
    let name = "defeat_run_a_config_with_no_capture_section_serves_no_logs";
    if !host_ready(name) {
        return;
    }
    let h = start("nocap", None, false);
    let a = job_name(21);
    let ta = grant(&h, PRINCIPAL, &a);
    let caps = hello(&h, &ta);
    assert!(
        caps["result"]["capabilities"]["logs"] == json!(false),
        "logs is not advertised without a capture section: {caps}"
    );
    let inc = start_job(&h, &ta, &a, SCRIPT);
    let (reply, frames) = read_logs(&h, &ta, &inc);
    assert!(
        reply.to_string().contains("stream-not-served") || reply["ok"] != json!(true),
        "{reply}"
    );
    assert!(frames.is_empty(), "{frames:?}");
    // The job itself still ran: its output was drained and discarded, and it was not blocked.
    let row = exited(&h, &ta, &a);
    assert_eq!(
        row["result"]["services"][0]["exit"]["code"],
        json!(0),
        "{row}"
    );
}

#[allow(dead_code)]
fn unused(_: &Path) {}
