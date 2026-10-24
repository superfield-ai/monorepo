//! The proxy server against the real daemon, driven by the real docker CLI
//! with `DOCKER_HOST` pointed at the run's socket, as a job would.
//!
//! Run directories live under `$HOME/tmp` (a unix socket path must fit in
//! 108 bytes). Each test's objects carry its own run id, and teardown or the
//! test's own guard removes them by that label.

use super::create_policy_tests::scope;
use super::engine::Engine;
use super::server::{socket_path, sweep_orphans, Proxy, ProxyConfig, Quotas};
use super::{RunScope, LABEL_FLOWD, LABEL_RUN};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

fn docker_ready() -> bool {
    let ok = forge_sandbox::docker_available()
        && Command::new("docker")
            .args(["image", "inspect", "alpine:3"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    if !ok {
        forge_test_skip::skipping!("no docker, or no alpine:3, on this host");
    }
    ok
}

fn alpine_digest() -> String {
    let out = Command::new("docker")
        .args([
            "image",
            "inspect",
            "alpine:3",
            "--format",
            "{{index .RepoDigests 0}}",
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

struct Run {
    base: PathBuf,
    run_dir: PathBuf,
    tmp: PathBuf,
    scope: RunScope,
}

impl Drop for Run {
    fn drop(&mut self) {
        let label = format!("{LABEL_RUN}={}", self.scope.run_id);
        super::server::remove_run_objects(&Engine::from_env(), &label);
        let _ = std::fs::remove_dir_all(&self.base);
        // A container still labelled with this run fails the test by name
        // (`ctl-test-container-cleanup`). A panic already unwinding owns
        // the failure: panicking again would abort.
        if !std::thread::panicking() {
            if let Err(message) = crate::test_containers::leaks_under(&label) {
                panic!("{message}");
            }
        }
    }
}

fn run(tag: &str) -> Run {
    let base = PathBuf::from(std::env::var("HOME").unwrap())
        .join("tmp")
        .join(format!("fpx-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let run_dir = base.join("r");
    let tmp = base.join("t");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::create_dir_all(&tmp).unwrap();
    for p in [&base, &run_dir] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut s = scope();
    s.run_id = format!("px-{}-{tag}", std::process::id());
    // Per test: reconcile sweeps by flowd instance, and one test's sweep
    // must never reach another test's objects.
    s.flowd_instance = format!("flowd-test-{}-{tag}", std::process::id());
    s.images = [("alpine:3".to_string(), alpine_digest())].into();
    s.bind_root = tmp.clone();
    s.containers.clear();
    s.volumes.clear();
    s.networks.clear();
    Run {
        base,
        run_dir,
        tmp,
        scope: s,
    }
}

fn start(r: &Run, quotas: Quotas, job_uid: u32) -> Proxy {
    Proxy::start(ProxyConfig {
        run_dir: r.run_dir.clone(),
        scope: r.scope.clone(),
        job_uid,
        job_tmpdir: r.tmp.clone(),
        quotas,
        engine: Engine::from_env(),
        binds_dir: Some(r.run_dir.join("b")),
        egress_relay: None,
        ancestry_stop: Some(r.base.clone()),
        strip_isolation: false,
    })
    .expect("proxy starts")
}

/// The docker CLI as the job, bounded so a proxy bug cannot hang the suite.
/// 120 s, not less: under a loaded host a plain `docker run` has taken
/// over 20 s.
fn job(p: &Proxy, args: &[&str]) -> Output {
    Command::new("timeout")
        .arg("120")
        .arg("docker")
        .env("DOCKER_HOST", format!("unix://{}", p.socket().display()))
        .args(args)
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn a_job_runs_children_through_the_proxy_as_65534_and_sees_only_its_own() {
    if !docker_ready() {
        return;
    }
    let r = run("basic");
    let p = start(&r, Quotas::default(), me());
    assert!(
        job(&p, &["version"]).status.success(),
        "{}",
        text(&job(&p, &["version"]))
    );
    let ran = job(
        &p,
        &["run", "--rm", "--network", "none", "alpine:3", "id", "-u"],
    );
    assert!(ran.status.success(), "{}", text(&ran));
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "65534");
    let id = job(
        &p,
        &["run", "-d", "--network", "none", "alpine:3", "sleep", "60"],
    );
    assert!(id.status.success(), "{}", text(&id));
    let id = String::from_utf8_lossy(&id.stdout).trim().to_string();
    let ps = job(&p, &["ps", "-q", "--no-trunc"]);
    assert_eq!(String::from_utf8_lossy(&ps.stdout).trim(), id);
    assert!(job(&p, &["kill", &id]).status.success());
    assert!(job(&p, &["rm", "-f", &id]).status.success());
    let report = p.teardown();
    assert!(report.requests > 0);
    assert!(report.leaked.is_empty(), "{:?}", report.leaked);
}

#[test]
fn everything_off_the_allowlist_is_refused_by_name() {
    if !docker_ready() {
        return;
    }
    let r = run("refuse");
    let p = start(&r, Quotas::default(), me());
    let id = job(
        &p,
        &["run", "-d", "--network", "none", "alpine:3", "sleep", "60"],
    );
    let id = String::from_utf8_lossy(&id.stdout).trim().to_string();
    for (args, needle) in [
        (vec!["exec", id.as_str(), "true"], "not on the CI allowlist"),
        (vec!["pull", "busybox:latest"], "not on the CI allowlist"),
        (vec!["container", "prune", "-f"], "not on the CI allowlist"),
        (
            vec!["run", "--rm", "--privileged", "alpine:3", "true"],
            "privileged",
        ),
        (
            vec!["run", "--rm", "--user", "0", "alpine:3", "true"],
            "root",
        ),
        (
            vec!["run", "--rm", "busybox:latest", "true"],
            "busybox:latest",
        ),
        (
            vec!["run", "--rm", "-v", "/etc:/e", "alpine:3", "true"],
            "TMPDIR",
        ),
    ] {
        let out = job(&p, &args);
        assert!(!out.status.success(), "{args:?} must be refused");
        let t = text(&out);
        assert!(
            t.contains("forge docker proxy refuses") || t.contains("refuses"),
            "{args:?}: {t}"
        );
        assert!(t.contains(needle), "{args:?}: {t}");
    }
    let log = std::fs::read_to_string(r.run_dir.join("docker-api.log")).unwrap();
    assert!(log.contains("docker proxy refused POST"), "{log}");
    let info = job(&p, &["info", "--format", "{{json .}}"]);
    let t = text(&info);
    assert!(
        !t.contains("DockerRootDir\":\"/"),
        "the /info stub must not reveal host paths: {t}"
    );
    let report = p.teardown();
    assert!(report.refused >= 6, "{report:?}");
}

#[test]
fn a_peer_with_another_uid_is_not_served() {
    if !docker_ready() {
        return;
    }
    let r = run("peer");
    // The proxy serves only uid 12345; this test process is another uid.
    let p = start(&r, Quotas::default(), me().wrapping_add(12345));
    let out = job(&p, &["version"]);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("Server:"),
        "{}",
        text(&out)
    );
    let log = std::fs::read_to_string(r.run_dir.join("docker-api.log")).unwrap();
    assert!(log.contains("refused a connection from uid"), "{log}");
    p.teardown();
}

#[test]
fn another_local_uid_cannot_reach_the_socket() {
    if !docker_ready() {
        return;
    }
    let r = run("otheruid");
    let p = start(&r, Quotas::default(), me());
    let dir = socket_path(&r.run_dir).parent().unwrap().to_path_buf();
    let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    // uid 65534, with the socket directory in view, cannot enter it.
    let out = Command::new("docker")
        .args(["run", "--rm", "--network", "none", "--user", "65534:65534"])
        .args(["--label", &format!("{LABEL_RUN}={}", r.scope.run_id)])
        .args([
            "-v",
            &format!("{}:/s:ro", dir.display()),
            "alpine:3",
            "sh",
            "-c",
        ])
        .arg("ls /s/ 2>&1; test -S /s/docker-api.sock && echo REACHED || echo unreachable")
        .output()
        .unwrap();
    let t = text(&out);
    assert!(
        t.contains("Permission denied") && t.contains("unreachable"),
        "{t}"
    );
    p.teardown();
}

#[test]
fn binds_are_moved_for_the_child_and_back_before_the_job_sees_the_exit() {
    if !docker_ready() {
        return;
    }
    let r = run("binds");
    let wt = r.tmp.join("wt");
    std::fs::create_dir_all(wt.join("target")).unwrap();
    std::fs::write(wt.join("marker"), "opened").unwrap();
    let p = start(&r, Quotas::default(), me());
    let out = job(
        &p,
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            &format!("{}:/w", wt.display()),
            "alpine:3",
            "sh",
            "-c",
            "cat /w/marker && echo child > /w/target/out",
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "opened");
    assert_eq!(
        std::fs::read_to_string(wt.join("target/out")).unwrap(),
        "child\n"
    );
    let report = p.teardown();
    assert!(
        report.bind_problems.is_empty(),
        "{:?}",
        report.bind_problems
    );
}

#[test]
fn quotas_hold_and_peaks_are_recorded() {
    if !docker_ready() {
        return;
    }
    assert_eq!(
        Quotas::default(),
        Quotas {
            containers: 32,
            volumes: 16,
            networks: 8
        }
    );
    let r = run("quota");
    let q = Quotas {
        containers: 2,
        volumes: 1,
        networks: 1,
    };
    let p = start(&r, q, me());
    for _ in 0..2 {
        let o = job(&p, &["create", "--network", "none", "alpine:3", "true"]);
        assert!(o.status.success(), "{}", text(&o));
    }
    let third = job(&p, &["create", "--network", "none", "alpine:3", "true"]);
    assert!(text(&third).contains("quota"), "{}", text(&third));
    let v = format!("pxv-{}", std::process::id());
    assert!(job(&p, &["volume", "create", &v]).status.success());
    assert!(text(&job(&p, &["volume", "create", &format!("{v}-2")])).contains("quota"));
    let n = format!("pxn-{}", std::process::id());
    let created = job(&p, &["network", "create", &n]);
    assert!(created.status.success(), "{}", text(&created));
    assert!(text(&job(&p, &["network", "create", &format!("{n}-2")])).contains("quota"));
    let report = p.teardown();
    assert_eq!(
        (
            report.peak_containers,
            report.peak_volumes,
            report.peak_networks
        ),
        (2, 1, 1)
    );
    assert!(report.leaked.is_empty(), "{:?}", report.leaked);
}

fn objects_of(run_id: &str) -> usize {
    let label = format!("label={LABEL_RUN}={run_id}");
    [
        vec!["ps", "-aq", "--filter", &label],
        vec!["volume", "ls", "-q", "--filter", &label],
        vec!["network", "ls", "-q", "--filter", &label],
    ]
    .iter()
    .map(|a| {
        let o = Command::new("docker").args(a).output().unwrap();
        String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .count()
    })
    .sum()
}

#[test]
fn teardown_removes_everything_when_the_job_is_killed() {
    if !docker_ready() {
        return;
    }
    let r = run("killed");
    let p = start(&r, Quotas::default(), me());
    let host = format!("unix://{}", p.socket().display());
    let pid = std::process::id();
    let script = format!(
        "docker run -d --network none alpine:3 sleep 300 >/dev/null; \
         docker volume create pxk-{pid} >/dev/null; docker network create pxk-{pid} >/dev/null; \
         echo ready; sleep 120"
    );
    let mut child = Command::new("sh")
        .env("DOCKER_HOST", &host)
        .args(["-c", &script])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.as_mut().unwrap()),
        &mut line,
    )
    .unwrap();
    assert_eq!(line.trim(), "ready");
    assert_eq!(objects_of(&r.scope.run_id), 3);
    child.kill().unwrap();
    child.wait().unwrap();
    let report = p.teardown();
    assert!(report.leaked.is_empty(), "{:?}", report.leaked);
    assert_eq!(
        objects_of(&r.scope.run_id),
        0,
        "nothing of the run survives"
    );
}

#[test]
fn reconcile_sweeps_a_dead_flowds_objects_and_spares_another_flowds() {
    if !docker_ready() {
        return;
    }
    let r = run("sweep");
    let p = start(&r, Quotas::default(), me());
    assert!(job(
        &p,
        &["run", "-d", "--network", "none", "alpine:3", "sleep", "300"]
    )
    .status
    .success());
    assert!(job(
        &p,
        &["volume", "create", &format!("pxs-{}", std::process::id())]
    )
    .status
    .success());
    // flowd dies: no teardown.
    drop(p);
    // Another flowd's object, same run label shape, different instance.
    let other_run = format!("px-{}-other", std::process::id());
    struct RemoveVolume(String);
    impl Drop for RemoveVolume {
        fn drop(&mut self) {
            let _ = Command::new("docker")
                .args(["volume", "rm", &self.0])
                .output();
        }
    }
    let _other_guard = RemoveVolume(format!("pxo-{}", std::process::id()));
    let other = Command::new("docker")
        .args(["volume", "create", "--label", "forge.owned=1"])
        .args(["--label", &format!("{LABEL_FLOWD}=another-flowd")])
        .args(["--label", &format!("{LABEL_RUN}={other_run}")])
        .arg(format!("pxo-{}", std::process::id()))
        .output()
        .unwrap();
    assert!(other.status.success());
    assert_eq!(objects_of(&r.scope.run_id), 2);
    let leaked = sweep_orphans(
        &Engine::from_env(),
        &r.scope.flowd_instance,
        &BTreeSet::new(),
    );
    assert!(leaked.is_empty(), "{leaked:?}");
    assert_eq!(objects_of(&r.scope.run_id), 0);
    assert_eq!(objects_of(&other_run), 1, "another flowd's object survives");
}

/// A daemon that drops the isolated gateway option (simulated) gets the
/// job's internal network refused by name and removed.
#[test]
fn a_job_network_the_daemon_did_not_isolate_is_refused_and_removed() {
    if !docker_ready() {
        return;
    }
    let r = run("noiso");
    let p = Proxy::start(ProxyConfig {
        run_dir: r.run_dir.clone(),
        scope: r.scope.clone(),
        job_uid: me(),
        job_tmpdir: r.tmp.clone(),
        quotas: Quotas::default(),
        engine: Engine::from_env(),
        binds_dir: Some(r.run_dir.join("b")),
        egress_relay: None,
        ancestry_stop: Some(r.base.clone()),
        strip_isolation: true,
    })
    .unwrap();
    let name = format!("pxni-{}", std::process::id());
    let out = job(&p, &["network", "create", &name]);
    let t = text(&out);
    assert!(!out.status.success(), "{t}");
    assert!(
        t.contains("does not isolate") && t.contains("was removed"),
        "{t}"
    );
    assert_eq!(objects_of(&r.scope.run_id), 0, "the network must be gone");
    p.teardown();
}

/// A root flowd serving a job of another uid hands it the socket and
/// TMPDIR (`ci-skipped-tests-run-in-ci`); any other flowd leaves them alone,
/// since it cannot change an owner and the peer check guards the socket.
#[test]
fn a_root_flowd_gives_the_job_its_path_and_no_other_flowd_tries() {
    use std::os::unix::fs::MetadataExt;
    let dir = std::env::temp_dir().join(format!("pxgive-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("docker-api.sock");
    std::fs::write(&path, b"").unwrap();
    super::server::give_to_job(&path, me()).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().uid(), me());
    let other = 65534;
    super::server::give_to_job(&path, other).unwrap();
    let want = if me() == 0 { other } else { me() };
    assert_eq!(std::fs::metadata(&path).unwrap().uid(), want);
    if me() == 0 {
        // A path the job cannot be given is refused by name, never skipped.
        let gone = dir.join("absent");
        let why = super::server::give_to_job(&gone, other).unwrap_err();
        assert!(why.contains("job's uid 65534"), "{why}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
