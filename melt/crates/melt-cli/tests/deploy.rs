//! `melt deploy` as a real process, on a real runtime, with the hello-service image from melt-runtime's launcher tests.
//!
//! These tests need root with CAP_SYS_ADMIN, cgroup v2, and overlayfs, like the launcher's. They fail loudly as an
//! ordinary user and never skip. Each test has its own tmpfs runtime root and its own cgroup. `melt deploy` runs as a
//! separate process each time and leaves its containers running, so the next run has to adopt them, as it would on a
//! host.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use melt_runtime::{Digest, Runtime, RuntimeConfig};
use support::*;

struct Host {
    fs: Tmpfs,
    cgroup: TestCgroup,
    layout: TempDir,
    src: TempDir,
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
        require_root();
        Host {
            fs: Tmpfs::new(tag),
            cgroup: TestCgroup::new(tag),
            layout: TempDir::new(&format!("{tag}-layout")),
            src: TempDir::new(&format!("{tag}-src")),
        }
    }

    fn root(&self) -> PathBuf {
        self.fs.0.join("runtime")
    }

    /// Add a hello-service image to the layout and return its digest.
    fn image(&self, version: &str) -> Digest {
        write_image(self.layout.path(), &hello_image(version)).digest
    }

    fn secret(&self, name: &str, text: &str) -> PathBuf {
        let p = self.src.path().join(name);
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
            "release: {release}\nruntime:\n  root: {}\n  cgroup: {}\n{jobs}services:\n{services}",
            self.root().display(),
            self.cgroup.0.display()
        )
    }

    /// One workload entry. `extra` is more indented YAML lines (four spaces).
    fn entry(&self, name: &str, digest: &Digest, extra: &str) -> String {
        format!(
            "  - name: {name}\n    image: hello@{digest}\n    layout: {}\n{extra}",
            self.layout.path().display()
        )
    }

    fn run(&self, args: &[&str], spec: &str) -> Run {
        let file = self.src.path().join("deploy.yaml");
        fs::write(&file, spec).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_melt"))
            .arg("deploy")
            .args(args)
            .arg(&file)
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

    /// The `status` line of one service, as `key=value` pairs and its health word.
    fn service(
        &self,
        spec: &str,
        name: &str,
    ) -> (String, std::collections::HashMap<String, String>) {
        let r = self.status(spec);
        assert_eq!(r.code, 0, "{}", r.all());
        let line = r
            .out
            .lines()
            .find(|l| l.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("no status line for {name}: {}", r.out));
        let mut words = line.split_whitespace().skip(1);
        let health = words.next().unwrap().to_string();
        let kv = words
            .filter_map(|w| w.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        (health, kv)
    }

    /// Ask a running service over HTTP, from inside its network namespace, the way the launcher's own tests do.
    /// The runtime this opens adopts the containers a `melt deploy` left behind, and detaches again.
    fn get(&self, name: &str, port: u16, path: &str) -> String {
        let rt = Runtime::open(RuntimeConfig {
            root: self.root(),
            cgroup_root: self.cgroup.0.clone(),
        })
        .unwrap();
        let answer = rt
            .with_container(name, |c| c.http_get(port, path, Duration::from_secs(5)))
            .unwrap()
            .unwrap();
        rt.detach();
        assert_eq!(answer.0, 200, "{path}: {}", answer.1);
        answer.1
    }

    fn version(&self, name: &str) -> String {
        self.get(name, 8080, "/info")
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

const HEALTHY: &str = "    health: {kind: http, port: 8080, path: /healthz, deadline_secs: 20}\n";
/// The hello-service answers 503 on /healthz with this set, so its release never becomes healthy.
const BAD: &str = "    env: {HELLO_HEALTHY: '0'}\n    health: {kind: http, port: 8080, path: /healthz, deadline_secs: 2}\n";

#[test]
fn a_release_runs_with_a_read_only_secret_and_a_volume_and_running_it_again_changes_nothing() {
    let h = Host::new("dep-idem");
    let v1 = h.image("v1");
    let token = h.secret("token", "s3cret\n");
    let svc = format!(
        "{}{HEALTHY}    secrets: {{token: {}}}\n    volumes: {{vol: /data/vol}}\n",
        h.entry("web", &v1, ""),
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

    // The secret is a read-only file. The volume is writable and lives on the host.
    assert_eq!(h.get("web", 8080, "/read/run/secrets/token"), "s3cret");
    assert_eq!(h.get("web", 8080, "/write/run/secrets/token"), "error 30");
    assert_eq!(h.get("web", 8080, "/write/data/vol/kept"), "ok");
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
    let release = |name: &str, d: &Digest| {
        h.spec(
            name,
            "",
            &format!("{}{HEALTHY}{volume}", h.entry("web", d, "")),
        )
    };
    let r1 = release("r1", &v1);
    assert_eq!(h.deploy(&r1).code, 0);
    assert_eq!(h.get("web", 8080, "/write/data/vol/kept"), "ok");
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
    assert_eq!(h.get("web", 8080, "/exists/data/vol/kept"), "yes");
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
        &format!(
            "{}{HEALTHY}{}{HEALTHY}",
            h.entry("a", &v1, ""),
            h.entry("b", &v1, "")
        ),
    );
    assert_eq!(h.deploy(&good).code, 0);
    let pid_b = h.service(&good, "b").1["pid"].clone();

    // `a` upgrades fine, then `b` never becomes healthy. The whole release is undone.
    let bad = h.spec(
        "r2",
        "",
        &format!(
            "{}{HEALTHY}{}{BAD}",
            h.entry("a", &v2, ""),
            h.entry("b", &v3, "")
        ),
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
    // `b` never stopped: its replacement was refused while the old container kept serving.
    assert_eq!(h.service(&good, "b").1["pid"], pid_b);
    assert_eq!(h.recorded_release(), "r1");
    let log = h.log();
    assert_eq!(log.last().unwrap()["outcome"], "rolled-back");

    // The same bad release again fails the same way. Deploying never leaves a half release.
    assert_eq!(h.deploy(&bad).code, 1);
    // Fixing it goes through.
    let fixed = h.spec(
        "r3",
        "",
        &format!(
            "{}{HEALTHY}{}{HEALTHY}",
            h.entry("a", &v2, ""),
            h.entry("b", &v3, "")
        ),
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
        &format!(
            "{}{HEALTHY}{}{BAD}",
            h.entry("a", &v1, ""),
            h.entry("b", &v1, "")
        ),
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
    let spec = h.spec("r1", "", &format!("{}{HEALTHY}", h.entry("web", &v1, "")));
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
            "{}{HEALTHY}    secrets: {{token: {}}}\n",
            h.entry("web", &v1, ""),
            token.display()
        ),
    );
    assert_eq!(h.deploy(&spec).code, 0);
    assert_eq!(h.get("web", 8080, "/read/run/secrets/token"), "one");
    let pid = h.service(&spec, "web").1["pid"].clone();
    fs::write(&token, "two\n").unwrap();
    let run = h.deploy(&spec);
    assert_eq!(run.code, 0, "{}", run.all());
    assert!(run.out.contains("its configuration changed"), "{}", run.out);
    assert_eq!(h.get("web", 8080, "/read/run/secrets/token"), "two");
    assert_ne!(h.service(&spec, "web").1["pid"], pid);
    h.stop(&spec);
}

#[test]
fn a_job_runs_to_completion_before_the_services_and_a_failed_job_stops_the_release() {
    let h = Host::new("dep-job");
    let v1 = h.image("v1");
    let service = format!("{}{HEALTHY}", h.entry("web", &v1, ""));
    let seed = |code: u32| {
        h.entry(
            "seed",
            &v1,
            &format!(
                "    env: {{HELLO_WRITE: /out/ran, HELLO_EXIT: '{code}'}}\n    volumes: {{out: /out}}\n    timeout_secs: 20\n"
            ),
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
        &h.entry("seed", &v1, "    timeout_secs: 2\n"),
        &format!("{}{HEALTHY}", h.entry("web", &v1, "")),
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

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn a_host_network_service_stops_first_and_a_bad_release_gets_its_old_container_back() {
    let h = Host::new("dep-host");
    let (v1, v2, v3) = (h.image("v1"), h.image("v2"), h.image("v3"));
    let port = free_port();
    let host_net = |d: &Digest, extra_env: &str| {
        let env = format!("    env: {{PORT: '{port}'{extra_env}}}\n");
        let deadline = if extra_env.is_empty() { 20 } else { 2 };
        format!(
            "{}    network: host\n{env}    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: {deadline}}}\n",
            h.entry("web", d, "")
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
    let info = |h: &Host| h.get("web", port, "/info");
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
    let svc = |extra: &str| {
        h.spec(
            "r1",
            "",
            &format!("{}{HEALTHY}{extra}", h.entry("web", &v1, "")),
        )
    };
    check(
        svc("    env: {DB_PASSWORD: hunter2}\n"),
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
