//! `melt deploy` on the unprivileged tier, as a real process: no root, no namespaces, and the same warning every
//! time. CI runs it as an ordinary user. As root it runs with `MELT_RUNTIME_TIER=unprivileged`, which is the same tier.
//! Never skips.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

use support::*;

struct Dirs {
    dir: PathBuf,
}

impl Dirs {
    fn new(tag: &str) -> Dirs {
        let home = std::env::var_os("HOME").expect("HOME");
        let dir = PathBuf::from(home)
            .join("tmp")
            .join(format!("melt-deploy-unpriv-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("cache")).unwrap();
        Dirs { dir }
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
            .arg("deploy")
            .args(args)
            .arg(self.dir.join("deploy.yaml"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("MELT_RUNTIME_TIER", "unprivileged")
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        self.run(&["stop"]);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn deploy_works_on_the_unprivileged_tier_warns_and_records_the_tier() {
    let d = Dirs::new("a");
    let port = TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let layout = d.dir.join("layout");
    let digest = write_image(&layout, &hello_image("v1")).digest;
    let spec = format!(
        "release: r1\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: hello@{digest}\n    layout: {layout}\n    env: {{PORT: '{port}'}}\n    ports: [0]\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\n",
        root = d.dir.join("runtime").display(),
        layout = layout.display()
    );
    fs::write(d.dir.join("deploy.yaml"), spec).unwrap();

    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("launcher tier: unprivileged"), "{out}");
    assert!(out.contains("isolation is weak"), "{out}");
    assert!(out.contains("not a security boundary"), "{out}");
    assert!(out.contains("release r1 is running"), "{out}");

    // The run record and the service state both name the tier.
    let log = fs::read_to_string(d.dir.join("runtime/deploy/deployments.jsonl")).unwrap();
    let line: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(line["tier"], "unprivileged", "{log}");
    assert_eq!(line["outcome"], "deployed");
    let state = fs::read_to_string(d.dir.join("runtime/services/web.json")).unwrap();
    assert!(state.contains("\"tier\": \"unprivileged\""), "{state}");

    // A second process adopts the service, and status shows the tier and the warning again.
    let (code, out, err) = d.run(&["status"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("launcher tier: unprivileged"), "{out}");
    assert!(out.contains("isolation is weak"), "{out}");
    let line = out.lines().find(|l| l.starts_with("web ")).unwrap();
    assert!(
        line.contains("healthy") && line.contains("tier=unprivileged"),
        "{out}"
    );

    // Running the same release again changes nothing, and still warns.
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("nothing to change"), "{out}");
    assert!(out.contains("isolation is weak"), "{out}");
}

/// A spec with one hello service and one job that records the health of that service when it starts. The job is
/// listed before the service, as the cockpit lists its seed job. `after` is the YAML line to add to the job.
fn probe_spec(d: &Dirs, port: u16, after: &str) -> String {
    let layout = d.dir.join("layout");
    let digest = write_image(&layout, &hello_image("v1")).digest;
    format!(
        "release: r1\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\n\
         jobs:\n  - name: probe\n    image: hello@{digest}\n    layout: {layout}\n{after}\
         \x20   network: host\n    ports: [{port}]\n    env: {{HELLO_PROBE: '{port}', HELLO_WRITE: /out/health, HELLO_EXIT: '0'}}\n    volumes: {{out: /out}}\n    timeout_secs: 30\n\
         services:\n  - name: web\n    image: hello@{digest}\n    layout: {layout}\n    env: {{PORT: '{port}'}}\n    ports: [0]\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\n",
        root = d.dir.join("runtime").display(),
        layout = layout.display()
    )
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn a_job_that_follows_a_service_runs_after_the_service_is_healthy() {
    let d = Dirs::new("after");
    let port = free_port();
    fs::write(
        d.dir.join("deploy.yaml"),
        probe_spec(&d, port, "    after: web\n"),
    )
    .unwrap();
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    let web = out.find("web: running").expect(&out);
    let job = out.find("job probe: done").expect(&out);
    assert!(
        web < job,
        "the job ran before the service it follows:\n{out}"
    );
    let seen = fs::read_to_string(d.dir.join("runtime/volumes/probe/out/health")).unwrap();
    assert_eq!(seen, "HTTP/1.1 200 OK", "the job did not see a healthy web");

    // The service is unchanged on a second run, so nothing runs, the job included.
    fs::remove_file(d.dir.join("runtime/volumes/probe/out/health")).unwrap();
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("nothing to change"), "{out}");
    assert!(!d.dir.join("runtime/volumes/probe/out/health").exists());
}

#[test]
fn without_after_the_same_job_still_runs_first_and_finds_no_service() {
    let d = Dirs::new("noafter");
    let port = free_port();
    fs::write(d.dir.join("deploy.yaml"), probe_spec(&d, port, "")).unwrap();
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    let job = out.find("job probe: done").expect(&out);
    let web = out.find("web: running").expect(&out);
    assert!(job < web, "the legacy order changed:\n{out}");
    let seen = fs::read_to_string(d.dir.join("runtime/volumes/probe/out/health")).unwrap();
    assert_eq!(seen, "refused");
}

#[test]
fn a_cycle_in_the_spec_is_refused_before_anything_runs() {
    let d = Dirs::new("cycle");
    let port = free_port();
    let spec = probe_spec(&d, port, "    after: web\n").replace(
        "services:\n  - name: web\n",
        "services:\n  - name: web\n    after: probe\n",
    );
    fs::write(d.dir.join("deploy.yaml"), spec).unwrap();
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 2, "{out}{err}");
    assert!(
        err.contains("cycle") && err.contains("probe") && err.contains("web"),
        "{out}{err}"
    );
    assert!(!d.dir.join("runtime/deploy").exists());
}

/// The `/info` text of the hello service on `port`.
fn info(port: u16) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET /info HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn a_job_that_fails_after_a_service_was_replaced_rolls_the_service_back() {
    let d = Dirs::new("jobroll");
    let port = free_port();
    let layout = d.dir.join("layout");
    let v1 = write_image(&layout, &hello_image("v1")).digest.to_string();
    let v2 = write_image(&layout, &hello_image("v2")).digest.to_string();
    let spec = |release: &str, digest: &str, jobs: &str| {
        format!(
            "release: {release}\nruntime:\n  root: {root}\n  cgroup: /sys/fs/cgroup/melt\n{jobs}\
             services:\n  - name: web\n    image: hello@{digest}\n    layout: {layout}\n    env: {{PORT: '{port}'}}\n    ports: [0]\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\n",
            root = d.dir.join("runtime").display(),
            layout = layout.display()
        )
    };
    let yaml = d.dir.join("deploy.yaml");
    fs::write(&yaml, spec("r1", &v1, "")).unwrap();
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(info(port).contains("version=v1"));

    // Release 2 replaces web, then its job (after web) fails.
    let job = format!(
        "jobs:\n  - name: seed\n    after: web\n    image: hello@{v2}\n    layout: {}\n    env: {{HELLO_EXIT: '3'}}\n    timeout_secs: 20\n",
        layout.display()
    );
    fs::write(&yaml, spec("r2", &v2, &job)).unwrap();
    let (code, out, err) = d.run(&[]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(
        out.contains("web: running"),
        "web was not replaced first:\n{out}"
    );
    assert!(out.contains("job seed ended with Code(3)"), "{out}");
    assert!(out.contains("web: rolled back to"), "{out}");
    assert!(!out.contains("no service was changed"), "{out}");

    assert!(
        info(port).contains("version=v1"),
        "the old behavior is not served"
    );
    let cur = fs::read_to_string(d.dir.join("runtime/deploy/current.json")).unwrap();
    assert!(cur.contains("\"r1\"") && !cur.contains("\"r2\""), "{cur}");
    let log = fs::read_to_string(d.dir.join("runtime/deploy/deployments.jsonl")).unwrap();
    let last: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    assert_eq!(last["outcome"], "rolled-back", "{log}");
    assert_eq!(last["release"], "r2");
    assert!(
        last["reason"]
            .as_str()
            .unwrap()
            .contains("job seed ended with Code(3)"),
        "{log}"
    );
}
