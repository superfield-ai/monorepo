//! Which networks a `docker_api` job sits on
//! (`docker-api-job-keeps-granted-egress`, `docs/technical/ci-docker-proxy.md`,
//! "What a `docker_api` step gets").
//!
//! A job holding the `network` grant is created on its egress network and
//! the run network is connected before it starts, so it reaches the egress
//! proxy and the run network's children both, from the default `bridge` too.
//! A job without the grant sits on the run network only and reaches neither
//! the proxy nor the outside. A pairing docker cannot connect is refused by
//! name before the job starts.
//!
//! The reach tests start real containers on this host's docker: a stand-in
//! egress proxy listens on the docker0 gateway, where the node's real proxy
//! listens (`HTTPS_PROXY=http://172.17.0.1:<port>`), and a peer listens on
//! the run network. Everything carries `forge.test.jobnet=<pid>-<test>`.

use super::create_policy_tests::scope;
use super::engine::Engine;
use super::run_network::{create_run_network, remove_run_network};
use super::wiring::attach_job_networks;
use super::RunScope;
use crate::spawn::run_step_commands_connected;
use forge_core::bound::wire::RunStepRequest;
use forge_core::SandboxConfig;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};

fn granted_sandbox(network: &str) -> SandboxConfig {
    SandboxConfig {
        image: "alpine:3".into(),
        network: network.into(),
        ..Default::default()
    }
}

#[test]
fn a_granted_job_keeps_its_egress_network_and_gets_the_run_network_connected() {
    let mut sandbox = granted_sandbox("bridge");
    let connect = attach_job_networks(&mut sandbox, "forge-ci-r1", true).unwrap();
    assert_eq!(connect, vec!["forge-ci-r1".to_string()]);
    assert_eq!(forge_sandbox::effective_network(&sandbox), "bridge");
    assert!(
        !forge_sandbox::flag_supplied(&sandbox.docker_args, &["--network", "--net"]),
        "a second --network would replace the egress network: {:?}",
        sandbox.docker_args
    );
    let mut user_defined = granted_sandbox("forgectl-egress");
    let connect = attach_job_networks(&mut user_defined, "forge-ci-r1", true).unwrap();
    assert_eq!(connect, vec!["forge-ci-r1".to_string()]);
    assert_eq!(
        forge_sandbox::effective_network(&user_defined),
        "forgectl-egress"
    );
}

#[test]
fn a_job_without_the_grant_is_on_the_run_network_only() {
    let mut sandbox = granted_sandbox("");
    let connect = attach_job_networks(&mut sandbox, "forge-ci-r1", false).unwrap();
    assert!(connect.is_empty());
    assert_eq!(forge_sandbox::effective_network(&sandbox), "forge-ci-r1");
    // A network of the job's own does not get to replace the run network.
    let mut own = SandboxConfig {
        docker_args: vec!["--network=host".into()],
        ..granted_sandbox("")
    };
    let err = attach_job_networks(&mut own, "forge-ci-r1", false).unwrap_err();
    assert!(
        err.contains("\"host\"") && err.contains("forge-ci-r1"),
        "{err}"
    );
}

#[test]
fn a_pairing_docker_cannot_connect_is_refused_by_name() {
    for egress in ["none", "host", "container:other"] {
        let mut sandbox = granted_sandbox(egress);
        let err = attach_job_networks(&mut sandbox, "forge-ci-r1", true).unwrap_err();
        assert!(err.contains(egress) && err.contains("forge-ci-r1"), "{err}");
    }
}

// --- real docker ---

/// One label per test: the tests run in parallel, and one test's cleanup
/// must not remove another's peer.
fn test_label(tag: &str) -> String {
    format!("forge.test.jobnet={}-{tag}", std::process::id())
}

fn docker_ready() -> bool {
    let ok = forge_sandbox::docker_available()
        && Command::new("docker")
            .args(["image", "inspect", "alpine:3"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    if !ok {
        forge_test_skip::record(
            env!("CARGO_CRATE_NAME"),
            "no docker, or no alpine:3, on this host",
        );
        return false;
    }
    if forge_sandbox::backend::docker_api_child()
        .ok()
        .flatten()
        .is_some()
    {
        // Inside the docker_api lane the job's docker is the proxy, which
        // serves no `network connect`. Listed in ci/not-run-in-ci.tsv.
        forge_test_skip::record(
            env!("CARGO_CRATE_NAME"),
            "inside the docker_api lane, which cannot connect networks",
        );
        return false;
    }
    true
}

struct Cleanup {
    tag: String,
    scope: RunScope,
    run_label: String,
    dir: std::path::PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for label in [test_label(&self.tag), self.run_label.clone()] {
            if let Ok(out) = Command::new("docker")
                .args(["ps", "-aq", "--filter", &format!("label={label}")])
                .output()
            {
                for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                    let _ = Command::new("docker").args(["rm", "-f", "-v", id]).output();
                }
            }
        }
        let _ = remove_run_network(&Engine::from_env(), &self.scope);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A stand-in for the node's egress proxy on the docker0 gateway: it answers
/// every request with `proxy-ok` and records each request line.
struct FakeProxy {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

fn fake_proxy() -> Option<FakeProxy> {
    let gw = crate::spawn::network_gateway("bridge").ok()?;
    let listener = match TcpListener::bind((gw, 0)) {
        Ok(l) => l,
        Err(e) => {
            forge_test_skip::record(
                env!("CARGO_CRATE_NAME"),
                &format!("cannot listen on the docker0 gateway {gw}: {e}"),
            );
            return None;
        }
    };
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let n = conn.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]);
            log.lock()
                .unwrap()
                .push(head.lines().next().unwrap_or_default().to_string());
            let _ = conn.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 9\r\n\r\nproxy-ok\n");
        }
    });
    Some(FakeProxy { url, seen })
}

/// The run network, a peer listening on it, and a workspace for the job.
fn run_setup(tag: &str) -> Option<(String, String, Cleanup)> {
    let mut s = scope();
    s.run_id = format!("jobnet-{}-{tag}", std::process::id());
    let dir = std::env::temp_dir().join(format!("flowd-jobnet-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cleanup = Cleanup {
        tag: tag.to_string(),
        scope: s.clone(),
        run_label: format!("flowd.run={}", s.run_id),
        dir: dir.clone(),
    };
    let network = match create_run_network(&Engine::from_env(), &s) {
        Ok(n) => n,
        Err(refused) => {
            // run_network_tests.rs proves the refusal on such a daemon.
            forge_test_skip::record(
                env!("CARGO_CRATE_NAME"),
                &format!("this daemon cannot isolate a run network: {refused}"),
            );
            return None;
        }
    };
    let me = Command::new("id").arg("-u").output().unwrap();
    if String::from_utf8_lossy(&me.stdout).trim() == "0" {
        // A root-owned workspace is refused by name; hand it to `nobody`.
        let ok = Command::new("chown")
            .args(["-R", "65534:65534"])
            .arg(&dir)
            .status()
            .unwrap();
        assert!(ok.success());
    }
    let peer = format!("jobnet-peer-{}-{tag}", std::process::id());
    let out = Command::new("docker")
        .args(["run", "-d", "--label", &test_label(tag), "--network", &network])
        .args(["--user", "65534:65534", "--name", &peer, "alpine:3", "sh", "-c"])
        .arg("while true; do printf 'HTTP/1.0 200 OK\\r\\n\\r\\nrun-network-ok\\n' | nc -l -p 8080; done")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some((network, peer, cleanup))
}

fn request(run_id: &str, dir: &std::path::Path, command: String) -> RunStepRequest {
    RunStepRequest {
        protocol: 1,
        kind: "run_step".to_string(),
        step_id: "ci".to_string(),
        capabilities: Vec::new(),
        secrets: Vec::new(),
        sandbox: None,
        commands: vec![command],
        workdir: dir.display().to_string(),
        env: Vec::new(),
        cache: Vec::new(),
        cache_root: None,
        run_id: run_id.to_string(),
        project: String::new(),
        sha: String::new(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: false,
        session_token: None,
        traceparent: None,
    }
}

/// What the job prints: its interfaces, one fetch through the proxy, one
/// from the peer on the run network (retried while the peer starts
/// listening), one straight to the outside.
fn probe(proxy: &str, peer: &str) -> String {
    format!(
        "ip -o -4 addr show | while read -r _ ifname _ addr _; do echo \"IF $ifname $addr\"; done; \
         http_proxy={proxy} wget -q -O- -T 5 http://static.crates.io/probe || echo PROXY-FAILED; \
         peer=PEER-FAILED; for i in 1 2 3 4 5 6 7 8 9 10; do \
           wget -q -O- -T 2 http://{peer}:8080/ && peer= && break; sleep 0.5; done; \
         [ -n \"$peer\" ] && echo $peer; \
         wget -q -O- -T 3 http://1.1.1.1/ >/dev/null 2>&1 && echo OUTSIDE-REACHED || echo outside-failed"
    )
}

fn interfaces(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter(|l| l.starts_with("IF ") && !l.starts_with("IF lo "))
        .collect()
}

/// Test plan item 1: a granted job prints two interfaces and reaches both
/// the stand-in proxy on its egress network (the default `bridge`, as on
/// this node) and the peer on its run network. The defeat run puts the old
/// argv back (a second `--network` in `docker_args`), and this fails with
/// the job unable to connect to the proxy.
#[test]
fn a_granted_job_on_the_default_bridge_reaches_its_proxy_and_its_run_network() {
    if !docker_ready() {
        return;
    }
    let Some(proxy) = fake_proxy() else { return };
    let Some((network, peer, cleanup)) = run_setup("granted") else {
        return;
    };
    let mut sandbox = granted_sandbox("bridge");
    let connect = attach_job_networks(&mut sandbox, &network, true).unwrap();
    let result = run_step_commands_connected(
        &request(
            &cleanup.scope.run_id,
            &cleanup.dir,
            probe(&proxy.url, &peer),
        ),
        &sandbox,
        &cleanup.dir,
        &cleanup.run_label,
        1 << 20,
        &connect,
    )
    .expect("spawn");
    let out = &result.stdout;
    eprintln!("stdout:\n{out}\nstderr:\n{}", result.stderr);
    assert_eq!(result.exit_code, Some(0), "{}", result.stderr);
    assert_eq!(
        interfaces(out).len(),
        2,
        "the job must sit on its egress network and its run network: {out}"
    );
    assert!(
        out.contains("proxy-ok") && !out.contains("PROXY-FAILED"),
        "{out}"
    );
    assert!(
        out.contains("run-network-ok") && !out.contains("PEER-FAILED"),
        "{out}"
    );
    let seen = proxy.seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|l| l.starts_with("GET http://static.crates.io/probe")),
        "the fetch must go through the proxy: {seen:?}"
    );
}

/// Test plan item 3: without the grant the job is on the run network only
/// and reaches neither the proxy nor the outside.
#[test]
fn a_job_without_the_grant_reaches_neither_the_proxy_nor_the_outside() {
    if !docker_ready() {
        return;
    }
    let Some(proxy) = fake_proxy() else { return };
    let Some((network, peer, cleanup)) = run_setup("plain") else {
        return;
    };
    let mut sandbox = granted_sandbox("");
    let connect = attach_job_networks(&mut sandbox, &network, false).unwrap();
    let result = run_step_commands_connected(
        &request(
            &cleanup.scope.run_id,
            &cleanup.dir,
            probe(&proxy.url, &peer),
        ),
        &sandbox,
        &cleanup.dir,
        &cleanup.run_label,
        1 << 20,
        &connect,
    )
    .expect("spawn");
    let out = &result.stdout;
    eprintln!("stdout:\n{out}\nstderr:\n{}", result.stderr);
    assert_eq!(interfaces(out).len(), 1, "run network only: {out}");
    assert!(out.contains("PROXY-FAILED"), "{out}");
    assert!(out.contains("outside-failed"), "{out}");
    assert!(
        out.contains("run-network-ok"),
        "the run network still works: {out}"
    );
    assert!(proxy.seen.lock().unwrap().is_empty());
}

/// A network that will not connect fails the step by name, and the job's
/// container is removed without ever having run.
#[test]
fn a_network_that_will_not_connect_stops_the_job_before_it_starts() {
    if !docker_ready() {
        return;
    }
    let Some((_network, _peer, cleanup)) = run_setup("refused") else {
        return;
    };
    let missing = format!("forge-ci-absent-{}", std::process::id());
    let sandbox = granted_sandbox("bridge");
    let err = run_step_commands_connected(
        &request(
            &cleanup.scope.run_id,
            &cleanup.dir,
            "touch ran.txt".to_string(),
        ),
        &sandbox,
        &cleanup.dir,
        &cleanup.run_label,
        1 << 20,
        std::slice::from_ref(&missing),
    )
    .map(|r| {
        format!(
            "exit {:?}\nstdout {}\nstderr {}",
            r.exit_code, r.stdout, r.stderr
        )
    });
    let err = match err {
        Err(e) => e,
        Ok(ran) => panic!("a network that will not connect must fail the step, it ran: {ran}"),
    };
    assert!(
        err.contains(&missing) && err.contains("before it started"),
        "{err}"
    );
    assert!(
        !cleanup.dir.join("ran.txt").exists(),
        "the job must not run"
    );
    let left = crate::spawn::containers_with_label(&cleanup.run_label).unwrap();
    assert!(
        left.is_empty(),
        "the created container must be removed: {left:?}"
    );
}
