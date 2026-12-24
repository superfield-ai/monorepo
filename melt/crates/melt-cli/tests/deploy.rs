//! `melt deploy` as a real process, on melt-runtime's unprivileged tier, with the hello-service image from
//! melt-runtime's launcher tests.
//!
//! These tests run as an ordinary user, with no root, no namespace, and no admin setup. `melt` is capped to the
//! unprivileged tier (`MELT_RUNTIME_TIER`), so a host that cannot give the tier (Landlock ABI 4 and a seccomp filter)
//! fails them by name. They never skip. Each test keeps its runtime root, layer cache, image layout, and secrets in
//! its own directory, `<CARGO_TARGET_TMPDIR>/melt-deploy/<pid>-<tag>`, removed at the end. `melt deploy` runs as a
//! separate process each time and leaves its services running, so the next run has to adopt them, as it would on a
//! host. So a test process that is killed would leave them running: melt-runtime's `testreap` watchdog kills every
//! process that names a run of this process once it is gone, and a test process that starts sweeps the runs of
//! dead ones first.
//!
//! The tier has no network namespace: every service shares this host's loopback, so each service gets its own port
//! (`PORT`), and the test asks it over HTTP on `127.0.0.1`. A service on this tier is on the host network, so a
//! replacement stops the old container first, as a `network: host` service does on the root tier.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use melt_runtime::{testreap, Digest, TIER_CAP};
use support::*;

struct Host {
    dir: PathBuf,
    /// The port of each service, by name. A service keeps its port across releases.
    ports: RefCell<HashMap<String, u16>>,
}

struct Run {
    code: i32,
    out: String,
    err: String,
}

impl Run {
    fn all(&self) -> String {
        format!("{}{}", self.out, self.err)
    }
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
        Host {
            dir,
            ports: RefCell::new(HashMap::new()),
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.join("runtime")
    }

    fn layout(&self) -> PathBuf {
        self.dir.join("layout")
    }

    /// The port of the service `name`, picked the first time it is asked for.
    fn port(&self, name: &str) -> u16 {
        *self
            .ports
            .borrow_mut()
            .entry(name.to_string())
            .or_insert_with(free_port)
    }

    /// Add a hello-service image to the layout and return its digest.
    fn image(&self, version: &str) -> Digest {
        write_image(&self.layout(), &hello_image(version)).digest
    }

    fn secret(&self, name: &str, text: &str) -> PathBuf {
        let p = self.dir.join("src").join(name);
        fs::write(&p, text).unwrap();
        p
    }

    /// The deploy spec text. `services` and `jobs` are the YAML list items, already indented by two spaces.
    fn spec(&self, release: &str, jobs: &str, services: &str) -> String {
        let jobs = if jobs.is_empty() {
            String::new()
        } else {
            format!("jobs:\n{jobs}")
        };
        format!(
            "release: {release}\nruntime:\n  root: {}\n  cgroup: /sys/fs/cgroup/melt-deploy-test\n{jobs}services:\n{services}",
            self.root().display(),
        )
    }

    /// One workload entry on its own port. `env` is more `KEY: value` pairs. `extra` is more indented YAML lines
    /// (four spaces).
    fn entry(&self, name: &str, digest: &Digest, env: &str, extra: &str) -> String {
        format!(
            "  - name: {name}\n    image: hello@{digest}\n    layout: {}\n    env: {{PORT: '{}'{env}}}\n{extra}",
            self.layout().display(),
            self.port(name)
        )
    }

    /// A health check on the service's port that passes once it answers.
    fn healthy(&self, name: &str) -> String {
        format!(
            "    health: {{kind: http, port: {}, path: /healthz, deadline_secs: 20}}\n",
            self.port(name)
        )
    }

    /// A service that never becomes healthy: the hello-service answers 503 on /healthz with `HELLO_HEALTHY=0`.
    fn bad(&self, name: &str, digest: &Digest) -> String {
        format!(
            "{}    health: {{kind: http, port: {}, path: /healthz, deadline_secs: 2}}\n",
            self.entry(name, digest, ", HELLO_HEALTHY: '0'", ""),
            self.port(name)
        )
    }

    /// A service that becomes healthy.
    fn good(&self, name: &str, digest: &Digest) -> String {
        format!("{}{}", self.entry(name, digest, "", ""), self.healthy(name))
    }

    fn run(&self, args: &[&str], spec: &str) -> Run {
        let file = self.dir.join("src/deploy.yaml");
        fs::write(&file, spec).unwrap();
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .arg("deploy")
            .args(args)
            .arg(&file)
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env(TIER_CAP, "unprivileged")
            .output()
            .unwrap();
        Run {
            code: out.status.code().unwrap(),
            out: String::from_utf8_lossy(&out.stdout).into_owned(),
            err: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn deploy(&self, spec: &str) -> Run {
        self.run(&[], spec)
    }

    fn status(&self, spec: &str) -> Run {
        self.run(&["status"], spec)
    }

    fn stop(&self, spec: &str) {
        self.run(&["stop"], spec);
    }

    /// The `status` line of one service, as `key=value` pairs and its health word. A service that has a container
    /// must be on the unprivileged tier.
    fn service(
        &self,
        spec: &str,
        name: &str,
    ) -> (String, std::collections::HashMap<String, String>) {
        let r = self.status(spec);
        assert_eq!(r.code, 0, "{}", r.all());
        assert!(
            r.out.contains("launcher tier: unprivileged"),
            "melt did not use the unprivileged tier: {}",
            r.all()
        );
        let line = r
            .out
            .lines()
            .find(|l| l.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("no status line for {name}: {}", r.out));
        let mut words = line.split_whitespace().skip(1);
        let health = words.next().unwrap().to_string();
        let kv: HashMap<String, String> = words
            .filter_map(|w| w.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if let Some(tier) = kv.get("tier").filter(|t| *t != "-") {
            assert_eq!(tier, "unprivileged", "{name}: {line}");
        }
        (health, kv)
    }

    /// Ask a running service over HTTP on this host's loopback. The tier has no network namespace.
    fn get(&self, name: &str, path: &str) -> String {
        self.get_on(self.port(name), path)
    }

    fn get_on(&self, port: u16, path: &str) -> String {
        let (status, body) = http_get(port, path);
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    fn version(&self, name: &str) -> String {
        self.get(name, "/info")
            .lines()
            .find_map(|l| l.strip_prefix("version="))
            .unwrap()
            .to_string()
    }

    fn log(&self) -> Vec<serde_json::Value> {
        fs::read_to_string(self.root().join("deploy/deployments.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn recorded_release(&self) -> String {
        let text = fs::read_to_string(self.root().join("deploy/current.json")).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        doc["release"].as_str().unwrap().to_string()
    }
}

impl Drop for Host {
    /// Stop whatever the last spec left running, kill any process that still names the run, then remove the
    /// directory.
    fn drop(&mut self) {
        stop_run(&self.dir);
        if let Err(e) = testreap::reap(&format!("{}/", self.dir.display())) {
            eprintln!("{e}");
        }
        testreap::remove_tree(&self.dir);
    }
}

/// Where each test keeps its run, `<pid>-<tag>`: under this build's target directory, so a sweep never reaches
/// another checkout's runs.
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
    .join("melt-deploy")
}

/// `melt deploy stop` on the last spec of the run in `dir`.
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

/// One HTTP GET on `127.0.0.1:<port>`: the status and the body.
fn http_get(port: u16, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("connect 127.0.0.1:{port}: {e}"));
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut text = String::new();
    s.read_to_string(&mut text).unwrap();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("GET {path}: no HTTP answer: {text:?}"));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("GET {path}: bad status line: {head:?}"));
    (status, body.to_string())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn a_release_runs_with_a_read_only_secret_and_a_volume_and_running_it_again_changes_nothing() {
    let h = Host::new("dep-idem");
    let v1 = h.image("v1");
    let token = h.secret("token", "s3cret\n");
    let svc = format!(
        "{}    secrets: {{token: {}}}\n    volumes: {{vol: /data/vol}}\n",
        h.good("web", &v1),
        token.display()
    );
    let spec = h.spec("r1", "", &svc);
    let first = h.deploy(&spec);
    assert_eq!(first.code, 0, "{}", first.all());
    assert!(first.out.contains("release r1 is running"), "{}", first.out);
    let (state, kv) = h.service(&spec, "web");
    assert_eq!(state, "healthy");
    assert_eq!(kv["current"], v1.to_string());
    assert_eq!(h.version("web"), "v1");

    // The secret is a read-only file: Landlock refuses the write (EACCES), where the root tier's read-only bind
    // mount answers EROFS. The volume is writable and lives on the host.
    assert_eq!(h.get("web", "/read/run/secrets/token"), "s3cret");
    assert_eq!(h.get("web", "/write/run/secrets/token"), "error 13");
    assert_eq!(h.get("web", "/write/data/vol/kept"), "ok");
    assert_eq!(
        fs::read_to_string(h.root().join("volumes/web/vol/kept")).unwrap(),
        "x"
    );
    // The state files hold no secret.
    for f in [
        "deploy/current.json",
        "deploy/deployments.jsonl",
        "services/web.json",
    ] {
        let text = fs::read_to_string(h.root().join(f)).unwrap();
        assert!(!text.contains("s3cret"), "{f} holds the secret");
    }

    // The same release again: nothing changes. Same process, same container, no new record.
    let pid = kv["pid"].clone();
    let again = h.deploy(&spec);
    assert_eq!(again.code, 0, "{}", again.all());
    assert!(again.out.contains("nothing to change"), "{}", again.out);
    let (state, kv) = h.service(&spec, "web");
    assert_eq!(
        (state.as_str(), kv["pid"].as_str()),
        ("healthy", pid.as_str())
    );
    assert_eq!(
        h.log().len(),
        1,
        "a run that changed nothing wrote a record"
    );
    h.stop(&spec);
}

#[test]
fn a_new_digest_replaces_the_service_and_keeps_its_volume() {
    let h = Host::new("dep-new");
    let (v1, v2) = (h.image("v1"), h.image("v2"));
    let volume = "    volumes: {vol: /data/vol}\n";
    let release =
        |name: &str, d: &Digest| h.spec(name, "", &format!("{}{volume}", h.good("web", d)));
    let r1 = release("r1", &v1);
    assert_eq!(h.deploy(&r1).code, 0);
    assert_eq!(h.get("web", "/write/data/vol/kept"), "ok");
    let before = h.service(&r1, "web").1["pid"].clone();

    let r2 = release("r2", &v2);
    let run = h.deploy(&r2);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(
        run.out
            .contains("web: will deploy (its configuration changed)"),
        "{}",
        run.out
    );
    let (state, kv) = h.service(&r2, "web");
    assert_eq!(state, "healthy");
    assert_ne!(kv["pid"], before);
    assert_eq!(
        (kv["current"].as_str(), kv["previous"].as_str()),
        (v2.to_string().as_str(), v1.to_string().as_str())
    );
    assert_eq!(h.version("web"), "v2");
    assert_eq!(h.get("web", "/exists/data/vol/kept"), "yes");
    assert_eq!(h.recorded_release(), "r2");
    let log = h.log();
    assert_eq!(log.len(), 2);
    assert_eq!(log[1]["outcome"], "deployed");
    h.stop(&r2);
}

#[test]
fn a_bad_release_is_rolled_back_by_the_health_check_and_the_old_one_keeps_serving() {
    let h = Host::new("dep-bad");
    let (v1, v2, v3) = (h.image("v1"), h.image("v2"), h.image("v3"));
    let good = h.spec(
        "r1",
        "",
        &format!("{}{}", h.good("a", &v1), h.good("b", &v1)),
    );
    assert_eq!(h.deploy(&good).code, 0);
    let pid_b = h.service(&good, "b").1["pid"].clone();

    // `a` upgrades fine, then `b` never becomes healthy. The whole release is undone.
    let bad = h.spec(
        "r2",
        "",
        &format!("{}{}", h.good("a", &v2), h.bad("b", &v3)),
    );
    let run = h.deploy(&bad);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(run.out.contains("error: b:"), "{}", run.out);
    assert!(run.out.contains("a: rolled back to"), "{}", run.out);
    assert!(
        run.out.contains("release r1 is back in place"),
        "{}",
        run.out
    );
    assert_eq!(h.version("a"), "v1");
    assert_eq!(h.version("b"), "v1");
    let (state, kv) = h.service(&good, "a");
    assert_eq!(
        (state.as_str(), kv["current"].as_str()),
        ("healthy", v1.to_string().as_str())
    );
    // The tier has no network namespace, so `b` stopped before its replacement started. Its old container came
    // back from the recorded release, and it serves v1 healthy again.
    assert!(run.out.contains("b: rolled back to"), "{}", run.out);
    let (state, kv) = h.service(&good, "b");
    assert_eq!(
        (state.as_str(), kv["current"].as_str()),
        ("healthy", v1.to_string().as_str())
    );
    assert_ne!(
        kv["pid"], pid_b,
        "b was replaced, so it runs in a new process"
    );
    assert_eq!(h.recorded_release(), "r1");
    let log = h.log();
    assert_eq!(log.last().unwrap()["outcome"], "rolled-back");

    // The same bad release again fails the same way. Deploying never leaves a half release.
    assert_eq!(h.deploy(&bad).code, 1);
    // Fixing it goes through.
    let fixed = h.spec(
        "r3",
        "",
        &format!("{}{}", h.good("a", &v2), h.good("b", &v3)),
    );
    let ok = h.deploy(&fixed);
    assert_eq!(ok.code, 0, "{}", ok.all());
    assert_eq!((h.version("a"), h.version("b")), ("v2".into(), "v3".into()));
    h.stop(&fixed);
}

#[test]
fn a_first_release_that_fails_leaves_nothing_running() {
    let h = Host::new("dep-first");
    let v1 = h.image("v1");
    let spec = h.spec(
        "r1",
        "",
        &format!("{}{}", h.good("a", &v1), h.bad("b", &v1)),
    );
    let run = h.deploy(&spec);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(
        run.out.contains("a: stopped, it was new in this release"),
        "{}",
        run.out
    );
    assert!(run.out.contains("nothing runs now"), "{}", run.out);
    for name in ["a", "b"] {
        assert_eq!(h.service(&spec, name).0, "stopped");
    }
    assert!(!h.root().join("deploy/current.json").exists());
    assert_eq!(h.log()[0]["outcome"], "rolled-back");
}

#[test]
fn a_service_that_died_is_repaired_by_running_the_same_release_again() {
    let h = Host::new("dep-heal");
    let v1 = h.image("v1");
    let spec = h.spec("r1", "", &h.good("web", &v1));
    assert_eq!(h.deploy(&spec).code, 0);
    let pid: i32 = h.service(&spec, "web").1["pid"].parse().unwrap();
    // SAFETY: a signal to a process this test started through melt deploy.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(h.service(&spec, "web").0, "stopped");
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(
        run.out.contains("web: will deploy (it is not healthy)"),
        "{}",
        run.out
    );
    let (state, kv) = h.service(&spec, "web");
    assert_eq!(state, "healthy");
    assert_ne!(kv["pid"], pid.to_string());
    h.stop(&spec);
}

#[test]
fn a_rotated_secret_redeploys_the_service_and_a_new_one_reads_it() {
    let h = Host::new("dep-rotate");
    let v1 = h.image("v1");
    let token = h.secret("token", "one\n");
    let spec = h.spec(
        "r1",
        "",
        &format!(
            "{}    secrets: {{token: {}}}\n",
            h.good("web", &v1),
            token.display()
        ),
    );
    assert_eq!(h.deploy(&spec).code, 0);
    assert_eq!(h.get("web", "/read/run/secrets/token"), "one");
    let pid = h.service(&spec, "web").1["pid"].clone();
    fs::write(&token, "two\n").unwrap();
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(run.out.contains("its configuration changed"), "{}", run.out);
    assert_eq!(h.get("web", "/read/run/secrets/token"), "two");
    assert_ne!(h.service(&spec, "web").1["pid"], pid);
    h.stop(&spec);
}

#[test]
fn a_job_runs_to_completion_before_the_services_and_a_failed_job_stops_the_release() {
    let h = Host::new("dep-job");
    let v1 = h.image("v1");
    let service = h.good("web", &v1);
    let seed = |code: u32| {
        h.entry(
            "seed",
            &v1,
            &format!(", HELLO_WRITE: /out/ran, HELLO_EXIT: '{code}'"),
            "    volumes: {out: /out}\n    timeout_secs: 20\n",
        )
    };
    // A failing job: no service is touched, and nothing is recorded as the current release.
    let failing = h.spec("r1", &seed(3), &service);
    let run = h.deploy(&failing);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(
        run.out.contains("job seed ended with Code(3)"),
        "{}",
        run.out
    );
    assert!(run.out.contains("no service was changed"), "{}", run.out);
    assert_eq!(h.service(&failing, "web").0, "stopped");
    assert!(!h.root().join("deploy/current.json").exists());
    assert_eq!(h.log()[0]["outcome"], "failed");

    // A passing job runs first, and its volume holds what it wrote.
    let passing = h.spec("r1", &seed(0), &service);
    let ok = h.deploy(&passing);
    assert_eq!(ok.code, 0, "{}", ok.all());
    assert!(ok.out.contains("job seed: done"), "{}", ok.out);
    assert!(h.root().join("volumes/seed/out/ran").is_file());
    assert_eq!(h.service(&passing, "web").0, "healthy");
    // Nothing changed on the second run, so the job does not run again.
    fs::remove_file(h.root().join("volumes/seed/out/ran")).unwrap();
    let again = h.deploy(&passing);
    assert_eq!(again.code, 0, "{}", again.all());
    assert!(
        !h.root().join("volumes/seed/out/ran").exists(),
        "the job ran for a release that changed nothing"
    );
    h.stop(&passing);
}

#[test]
fn a_job_that_never_ends_is_stopped_at_its_time_limit() {
    let h = Host::new("dep-job-slow");
    let v1 = h.image("v1");
    let spec = h.spec(
        "r1",
        // The job is the hello-service with no exit: it listens on its port until the time limit stops it.
        &h.entry(
            "seed",
            &v1,
            "",
            &format!("    ports: [{}]\n    timeout_secs: 2\n", h.port("seed")),
        ),
        &h.good("web", &v1),
    );
    let run = h.deploy(&spec);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(
        run.out.contains("did not finish in 2 seconds"),
        "{}",
        run.out
    );
    assert_eq!(h.service(&spec, "web").0, "stopped");
}

#[test]
fn a_host_network_service_stops_first_and_a_bad_release_gets_its_old_container_back() {
    let h = Host::new("dep-host");
    let (v1, v2, v3) = (h.image("v1"), h.image("v2"), h.image("v3"));
    let port = h.port("web");
    let host_net = |d: &Digest, extra_env: &str| {
        let deadline = if extra_env.is_empty() { 20 } else { 2 };
        format!(
            "{}    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: {deadline}}}\n",
            h.entry("web", d, extra_env, "    network: host\n")
        )
    };
    let r1 = h.spec("r1", "", &host_net(&v1, ""));
    let run = h.deploy(&r1);
    assert_eq!(run.code, 0, "{}", run.all());
    // The new container would fight the old one for the port, so the old one stops first.
    let r2 = h.spec("r2", "", &host_net(&v2, ""));
    let run = h.deploy(&r2);
    assert_eq!(run.code, 0, "{}", run.all());
    assert_eq!(h.service(&r2, "web").1["current"], v2.to_string());
    let info = |h: &Host| h.get_on(port, "/info");
    assert!(info(&h).contains("version=v2"));
    // A bad release stops the good one, fails, and brings the good one back.
    let r3 = h.spec("r3", "", &host_net(&v3, ", HELLO_HEALTHY: '0'"));
    let run = h.deploy(&r3);
    assert_eq!(run.code, 1, "{}", run.all());
    assert!(run.out.contains("web: rolled back to"), "{}", run.out);
    let (state, kv) = h.service(&r2, "web");
    assert_eq!(
        (state.as_str(), kv["current"].as_str()),
        ("healthy", v2.to_string().as_str())
    );
    assert!(info(&h).contains("version=v2"));
    assert_eq!(h.recorded_release(), "r2");
    h.stop(&r2);
}

/// The unprivileged tier cannot make a bridge. A release that names one is refused by name before any service is
/// touched: a first release starts nothing, and a later one leaves the running release serving on its old pid.
#[test]
fn a_bridge_on_the_unprivileged_tier_is_refused_by_name_before_any_service_is_touched() {
    let h = Host::new("dep-bridge");
    let (v1, v2) = (h.image("v1"), h.image("v2"));
    let bridged = |d: &Digest, peers: &str| {
        format!(
            "{}{}",
            h.entry("web", d, "", &format!("    network: bridge\n{peers}")),
            h.healthy("web")
        )
    };
    let reason = "network: bridge needs the root tier, and this host gives the unprivileged tier";

    // A first release that names the bridge starts nothing and records nothing.
    let first = h.spec("r0", "", &bridged(&v1, ""));
    let run = h.deploy(&first);
    assert_eq!(run.code, 2, "{}", run.all());
    assert!(run.err.contains(reason), "{}", run.all());
    assert!(run.err.contains("bridged: web"), "{}", run.all());
    assert!(
        !h.root().join("deploy").exists(),
        "a refused bridge wrote a release record"
    );
    assert_eq!(h.service(&first, "web").0, "stopped");

    // A running release is left alone: same digest, same pid, still serving, still the recorded release.
    let r1 = h.spec("r1", "", &h.good("web", &v1));
    let run = h.deploy(&r1);
    assert_eq!(run.code, 0, "{}", run.all());
    let pid = h.service(&r1, "web").1["pid"].clone();
    let worker = format!(
        "  - name: worker\n    image: hello@{v2}\n    layout: {}\n    env: {{PORT: '{}'}}\n    network: bridge\n    peers: [web]\n{}",
        h.layout().display(),
        h.port("worker"),
        h.healthy("worker")
    );
    let r2 = h.spec("r2", "", &format!("{}{worker}", bridged(&v2, "")));
    let run = h.deploy(&r2);
    assert_eq!(run.code, 2, "{}", run.all());
    assert!(run.err.contains(reason), "{}", run.all());
    assert!(run.err.contains("bridged: web, worker"), "{}", run.all());
    let (state, kv) = h.service(&r1, "web");
    assert_eq!(state, "healthy");
    assert_eq!(kv["current"], v1.to_string());
    assert_eq!(kv["pid"], pid, "the running service was touched");
    assert_eq!(h.version("web"), "v1");
    assert_eq!(h.recorded_release(), "r1");
    assert!(
        h.log().iter().all(|l| l["release"] != "r2"),
        "a refused run is not a run that did something"
    );
    h.stop(&r1);
}

#[test]
fn a_bad_spec_is_refused_before_anything_is_touched() {
    let h = Host::new("dep-refuse");
    let v1 = h.image("v1");
    let check = |text: String, why: &str| {
        let run = h.deploy(&text);
        assert_eq!(run.code, 2, "{why}: {}", run.all());
        assert!(run.err.contains(why), "{why}: {}", run.err);
        assert!(!h.root().join("deploy").exists(), "{why}: touched the host");
    };
    let svc = |extra: &str| h.spec("r1", "", &format!("{}{extra}", h.good("web", &v1)));
    check(
        h.spec(
            "r1",
            "",
            &format!(
                "{}{}",
                h.entry("web", &v1, ", DB_PASSWORD: hunter2", ""),
                h.healthy("web")
            ),
        ),
        "looks like a secret",
    );
    check(svc("    surprise: 1\n"), "unknown field surprise");
    check(svc("").replace(&format!("@{v1}"), ":latest"), "no digest");
    check(svc("    secrets: {t: relative}\n"), "absolute path");
    // A secret file that is missing stops the run at its service, before the runtime starts anything.
    let missing = h.deploy(&svc("    secrets: {t: /nonexistent/secret}\n"));
    assert_eq!(missing.code, 2, "{}", missing.all());
    assert!(
        missing.err.contains("cannot read /nonexistent/secret"),
        "{}",
        missing.err
    );
    assert_eq!(h.service(&svc(""), "web").0, "stopped");
}

/// `melt deploy` creates no schedule (plan: melt-queue-schedule-sweep, blueprint TQ-P-006 and TQ-X-007). A
/// schedule is a row a person writes through the queue schedule API, and the API server's sweep fires it. So
/// a `schedule` or `schedules` key is an unknown field, refused before the host is touched, and a valid deploy
/// leaves the app database's `cron_schedules` and `task_queue` empty.
#[test]
fn deploy_creates_no_schedule() {
    use melt_runtime::testpg::shared;

    let h = Host::new("dep-nosched");
    let v1 = h.image("v1");
    let spec = h.spec("r1", "", &h.good("web", &v1));
    for (key, extra) in [
        (
            "schedules",
            "schedules:\n  - {job_type: nightly, cron_expr: 'daily 03:00', created_by: user-a}\n",
        ),
        ("schedule", "schedule: 'every 300s'\n"),
    ] {
        let run = h.deploy(&format!("{spec}{extra}"));
        assert_eq!(run.code, 2, "{key}: {}", run.all());
        assert!(
            run.err.contains(&format!("unknown field {key}")),
            "{key}: {}",
            run.err
        );
        assert!(!h.root().join("deploy").exists(), "{key}: touched the host");
    }

    // The app database, with the queue schema a Melt app's API server applies. A database of its own on the
    // shared cluster: no roles are needed to count rows.
    let db = shared().database();
    let app = || db.connect();
    melt_queue::apply(&mut app()).unwrap();

    let first = h.deploy(&spec);
    assert_eq!(first.code, 0, "{}", first.all());
    for table in ["cron_schedules", "task_queue"] {
        let n = app()
            .query(&format!("select count(*)::text from {table}"), &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap();
        assert_eq!(n, "0", "{table} after a deploy");
    }
    h.stop(&spec);
}

/// `melt deploy --help` lists every host-restart step an operator needs: `resume` has its own line, and the top-level
/// usage names it too. No spec is read.
#[test]
fn deploy_help_lists_resume() {
    let melt = |args: &[&str]| {
        Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .args(args)
            .output()
            .unwrap()
    };
    let help = melt(&["deploy", "--help"]);
    let out = String::from_utf8_lossy(&help.stdout);
    assert_eq!(help.status.code(), Some(0), "{help:?}");
    assert!(out.contains("melt deploy resume <spec.yaml>"), "{out}");
    assert!(out.lines().any(|l| l.starts_with("resume: ")), "{out}");
    let top = melt(&[]);
    let err = String::from_utf8_lossy(&top.stderr);
    assert!(
        err.contains("melt deploy [plan|status|stop|resume|"),
        "{err}"
    );
}
