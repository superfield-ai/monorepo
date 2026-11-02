//! Quota admission and teardown synchronization (review findings CTL-01 and
//! CTL-02), against a fake Engine that pauses a create on a barrier. No
//! docker is needed.
//!
//! Quota admission: a slot is taken under the lock before any Engine call,
//! so two concurrent creates at a cap of one forward exactly one. Teardown:
//! it closes admission and the accepted connections, drains the handlers
//! within a bound, and only then scans for the run's objects.

use super::create_policy::ISOLATED_GATEWAY_OPTION;
use super::create_policy_tests::{cli_body, scope};
use super::engine::Engine;
use super::server::{Proxy, ProxyConfig, Quotas};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A barrier a fake create waits on until the test opens it.
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn wait(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.cv.wait(open).unwrap();
        }
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

struct FakeState {
    /// Creates that reached the Engine, of any kind.
    creates: AtomicUsize,
    /// Objects that exist: (kind, id).
    objects: Mutex<Vec<(&'static str, String)>>,
    gate: Gate,
    /// The next create answers 500 and makes nothing.
    fail_next: AtomicBool,
}

struct Fake {
    state: Arc<FakeState>,
}

impl Fake {
    fn objects(&self) -> usize {
        self.state.objects.lock().unwrap().len()
    }

    fn creates(&self) -> usize {
        self.state.creates.load(Ordering::SeqCst)
    }
}

fn reply(conn: &mut std::os::unix::net::UnixStream, status: u16, body: &Value) {
    let body = body.to_string();
    let _ = write!(
        conn,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn read_http(conn: &mut std::os::unix::net::UnixStream) -> Option<(String, String, Value)> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if conn.read(&mut byte).ok()? == 0 {
            return None;
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf).to_string();
    let mut first = head.lines().next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let len: usize = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0);
    let mut body = vec![0; len];
    conn.read_exact(&mut body).ok()?;
    Some((
        method,
        target,
        serde_json::from_slice(&body).unwrap_or(Value::Null),
    ))
}

fn fake_engine(dir: &Path) -> (Fake, Engine) {
    let sock = dir.join("engine.sock");
    let listener = forge_uds::bind(&sock).unwrap();
    let state = Arc::new(FakeState {
        creates: AtomicUsize::new(0),
        objects: Mutex::new(Vec::new()),
        gate: Gate {
            open: Mutex::new(false),
            cv: Condvar::new(),
        },
        fail_next: AtomicBool::new(false),
    });
    let st = state.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let st = st.clone();
            std::thread::spawn(move || {
                let Some((method, target, body)) = read_http(&mut conn) else {
                    return;
                };
                let path = target.split('?').next().unwrap_or("").to_string();
                let mut parts = path.trim_start_matches('/').split('/');
                let (coll, id) = (parts.next().unwrap_or(""), parts.next());
                let kind = match coll {
                    "containers" => "container",
                    "volumes" => "volume",
                    "networks" => "network",
                    _ => "",
                };
                match (method.as_str(), coll, id) {
                    ("GET", "version", _) => reply(
                        &mut conn,
                        200,
                        &json!({"Version": "28.0.0", "ApiVersion": "1.48"}),
                    ),
                    ("POST", _, Some("create")) => {
                        let n = st.creates.fetch_add(1, Ordering::SeqCst);
                        st.gate.wait();
                        if st.fail_next.swap(false, Ordering::SeqCst) {
                            reply(&mut conn, 500, &json!({"message": "engine says no"}));
                            return;
                        }
                        let name = body["Name"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("{kind}-{n}"));
                        st.objects.lock().unwrap().push((
                            match kind {
                                "container" => "container",
                                "volume" => "volume",
                                _ => "network",
                            },
                            name.clone(),
                        ));
                        let answer = if kind == "volume" {
                            json!({ "Name": name })
                        } else {
                            json!({ "Id": name })
                        };
                        reply(&mut conn, 201, &answer);
                    }
                    ("GET", "networks", Some(_)) => reply(
                        &mut conn,
                        200,
                        &json!({"Options": {ISOLATED_GATEWAY_OPTION: "isolated"}, "IPAM": {"Config": []}}),
                    ),
                    ("GET", _, id) if id.is_none() || id == Some("json") => {
                        let items: Vec<Value> = st
                            .objects
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|(k, _)| *k == kind)
                            .map(|(_, i)| json!({ "Id": i, "Name": i }))
                            .collect();
                        if kind == "volume" {
                            reply(&mut conn, 200, &json!({ "Volumes": items }));
                        } else {
                            reply(&mut conn, 200, &Value::Array(items));
                        }
                    }
                    ("DELETE", _, Some(id)) => {
                        let id = id.to_string();
                        st.objects
                            .lock()
                            .unwrap()
                            .retain(|(k, i)| !(*k == kind && *i == id));
                        reply(&mut conn, 204, &json!({}));
                    }
                    _ => reply(&mut conn, 404, &json!({"message": "fake: no route"})),
                }
            });
        }
    });
    (Fake { state }, Engine { socket: sock })
}

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir(tag: &str) -> Dir {
    let d = PathBuf::from(std::env::var("HOME").unwrap())
        .join("tmp")
        .join(format!("fpa-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn start(d: &Dir, engine: Engine, quotas: Quotas) -> Proxy {
    // SAFETY: getuid cannot fail.
    let me = unsafe { libc::getuid() };
    let run_dir = d.0.join("r");
    std::fs::create_dir_all(&run_dir).unwrap();
    Proxy::start(ProxyConfig {
        run_dir,
        scope: scope(),
        job_uid: me,
        job_tmpdir: d.0.join("t"),
        quotas,
        engine,
        binds_dir: None,
        egress_relay: None,
        ancestry_stop: None,
        strip_isolation: false,
    })
    .expect("proxy starts against the fake engine")
}

/// One request to the proxy. Returns the status and the body.
fn call(sock: &Path, method: &str, path: &str, body: &Value) -> (u16, String) {
    let mut c = forge_uds::connect(sock).unwrap();
    let payload = body.to_string();
    write!(
        c,
        "{method} {path} HTTP/1.1\r\nHost: d\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    )
    .unwrap();
    let mut out = String::new();
    let _ = c.read_to_string(&mut out);
    let status = out
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, out)
}

/// The create path and a body the policy accepts, for each kind.
fn create_of(kind: &str, n: usize) -> (&'static str, Value) {
    match kind {
        "container" => ("/containers/create", cli_body()),
        "volume" => ("/volumes/create", json!({ "Name": format!("v{n}") })),
        _ => ("/networks/create", json!({ "Name": format!("n{n}") })),
    }
}

fn quotas_of_one() -> Quotas {
    Quotas {
        containers: 1,
        volumes: 1,
        networks: 1,
    }
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn two_concurrent_creates_at_cap_one_forward_exactly_one() {
    for kind in ["container", "volume", "network"] {
        let d = dir(&format!("cap-{kind}"));
        let (fake, engine) = fake_engine(&d.0);
        let p = start(&d, engine, quotas_of_one());
        let sock = p.socket().to_path_buf();
        let threads: Vec<_> = (0..2)
            .map(|n| {
                let sock = sock.clone();
                std::thread::spawn(move || {
                    let (path, body) = create_of(kind, n);
                    call(&sock, "POST", path, &body)
                })
            })
            .collect();
        wait_until("a create to reach the engine", || fake.creates() >= 1);
        // The second create has had time to reach the engine if it was
        // admitted. It must not have been.
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(
            fake.creates(),
            1,
            "{kind}: both creates reached the engine at a cap of one"
        );
        fake.state.gate.open();
        let mut statuses: Vec<u16> = threads.into_iter().map(|t| t.join().unwrap().0).collect();
        statuses.sort();
        assert_eq!(statuses, vec![201, 403], "{kind}");
        assert_eq!(fake.creates(), 1, "{kind}");
        let report = p.teardown();
        assert!(report.leaked.is_empty(), "{kind}: {:?}", report.leaked);
        assert_eq!(fake.objects(), 0, "{kind}");
    }
}

#[test]
fn a_failed_or_refused_create_gives_its_slot_back() {
    for kind in ["container", "volume", "network"] {
        let d = dir(&format!("slot-{kind}"));
        let (fake, engine) = fake_engine(&d.0);
        fake.state.gate.open();
        let p = start(&d, engine, quotas_of_one());
        // The engine answers non-201: the slot returns.
        fake.state.fail_next.store(true, Ordering::SeqCst);
        let (path, body) = create_of(kind, 0);
        assert_eq!(call(p.socket(), "POST", path, &body).0, 500, "{kind}");
        // A body the policy refuses after the slot was taken: the slot
        // returns. (A container with an unknown field; a volume with a
        // foreign driver; a network with a foreign driver.)
        let mut bad = body.clone();
        match kind {
            "container" => bad["Surprise"] = json!(1),
            _ => bad["Driver"] = json!("overlay"),
        }
        assert_eq!(call(p.socket(), "POST", path, &bad).0, 403, "{kind}");
        let (path, body) = create_of(kind, 1);
        let (status, text) = call(p.socket(), "POST", path, &body);
        assert_eq!(status, 201, "{kind}: the slot was not returned: {text}");
        let (path, body) = create_of(kind, 2);
        let (status, text) = call(p.socket(), "POST", path, &body);
        assert_eq!(status, 403, "{kind}: the cap did not hold: {text}");
        assert!(text.contains("quota"), "{kind}: {text}");
        let report = p.teardown();
        assert!(report.leaked.is_empty(), "{kind}: {:?}", report.leaked);
        assert_eq!(fake.objects(), 0, "{kind}");
    }
}

#[test]
fn a_create_paused_until_teardown_begins_leaves_no_resource() {
    let d = dir("late");
    let (fake, engine) = fake_engine(&d.0);
    let p = start(&d, engine, Quotas::default());
    let sock = p.socket().to_path_buf();
    let create = std::thread::spawn(move || {
        let (path, body) = create_of("container", 0);
        call(&sock, "POST", path, &body)
    });
    wait_until("the create to reach the engine", || fake.creates() == 1);
    let teardown = std::thread::spawn(move || p.teardown());
    // Teardown is draining: it must not scan, and return, while the create
    // is still in the engine.
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        !teardown.is_finished(),
        "teardown returned while a create was inside the engine"
    );
    fake.state.gate.open();
    let report = teardown.join().unwrap();
    let _ = create.join().unwrap();
    assert!(report.leaked.is_empty(), "{:?}", report.leaked);
    assert_eq!(fake.objects(), 0, "an object outlived teardown");
}

#[test]
fn a_stalled_body_does_not_hold_teardown() {
    let d = dir("stall");
    let (_fake, engine) = fake_engine(&d.0);
    let p = start(&d, engine, Quotas::default());
    let mut c = forge_uds::connect(p.socket()).unwrap();
    // The head promises 100 bytes. One arrives. The handler waits for more.
    write!(
        c,
        "POST /containers/create HTTP/1.1\r\nHost: d\r\nContent-Length: 100\r\n\r\n{{"
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let start = Instant::now();
    let report = p.teardown_within(Duration::from_secs(30));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "a stalled body held teardown for {:?}",
        start.elapsed()
    );
    assert!(report.leaked.is_empty(), "{:?}", report.leaked);
    // The connection was closed by the proxy.
    let mut rest = String::new();
    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = c.read_to_string(&mut rest);
}

#[test]
fn a_handler_stuck_in_the_engine_cannot_hang_teardown_past_its_bound() {
    let d = dir("stuck");
    let (fake, engine) = fake_engine(&d.0);
    let p = start(&d, engine, Quotas::default());
    let sock = p.socket().to_path_buf();
    let create = std::thread::spawn(move || {
        let (path, body) = create_of("container", 0);
        call(&sock, "POST", path, &body)
    });
    wait_until("the create to reach the engine", || fake.creates() == 1);
    let start = Instant::now();
    let report = p.teardown_within(Duration::from_millis(300));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "teardown ran {:?} past a 300 ms bound",
        start.elapsed()
    );
    assert!(
        report
            .leaked
            .iter()
            .any(|l| l.contains("handlers still running")),
        "the stuck handler is not named: {:?}",
        report.leaked
    );
    fake.state.gate.open();
    let _ = create.join();
}
