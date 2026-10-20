//! Network reachability (`ci-docker-test-lane` order (d)).
//!
//! A "job" container and a "child" container, both uid 65534, share the
//! per-run network that [`create_run_network`] builds. From each, nothing on
//! the host answers: not the run network's gateway, not the docker0
//! gateway, not the host's own address, on a port the test itself listens
//! on at `0.0.0.0`. Outside DNS fails. The host-side unix sockets (stand-ins
//! for flowd's and the proxy's, at host paths) are not visible. The job and
//! the child do reach each other, so the network is not simply dead.
//! Everything carries `forge.test.net=<pid>` and is removed by it.

use super::create_policy::{check_network_create, ISOLATED_GATEWAY_OPTION};
use super::create_policy_tests::scope;
use super::engine::Engine;
use super::run_network::{
    check_daemon_version, create_run_network, remove_run_network, run_network_name, startup_check,
    verify_isolated,
};
use super::{RunScope, LABEL_RUN};
use serde_json::json;
use std::net::{TcpListener, UdpSocket};
use std::process::Command;

#[test]
fn an_internal_network_gets_an_isolated_gateway_and_no_ipv6() {
    let n = check_network_create(&json!({"Name": "n"}), &scope()).unwrap();
    assert_eq!(n["Internal"], true);
    assert_eq!(n["Options"][ISOLATED_GATEWAY_OPTION], "isolated");
    assert_eq!(n["EnableIPv6"], false);
    let r = check_network_create(&json!({"Name": "n", "EnableIPv6": true}), &scope());
    assert_eq!(r.unwrap_err().rule, "network-option");
}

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

fn test_label() -> String {
    format!("forge.test.net={}", std::process::id())
}

struct Cleanup(RunScope);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let label = format!("label={}", test_label());
        if let Ok(out) = Command::new("docker")
            .args(["ps", "-aq", "--filter", &label])
            .output()
        {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = Command::new("docker").args(["rm", "-f", "-v", id]).output();
            }
        }
        let _ = remove_run_network(&Engine::from_env(), &self.0);
    }
}

fn gateway(network: &str) -> String {
    let out = Command::new("docker")
        .args(["network", "inspect", network, "--format"])
        .arg("{{range .IPAM.Config}}{{.Gateway}}{{end}}")
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The host's own outward address (no packet is sent).
fn host_ip() -> String {
    let s = UdpSocket::bind("0.0.0.0:0").unwrap();
    s.connect("192.0.2.1:9").unwrap();
    s.local_addr().unwrap().ip().to_string()
}

fn sh_on(network: &str, name: &str, script: &str, detach: bool) -> String {
    let mut cmd = Command::new("docker");
    cmd.arg("run");
    if detach {
        cmd.arg("-d");
    } else {
        cmd.arg("--rm");
    }
    let out = cmd
        .args([
            "--label",
            &test_label(),
            "--network",
            network,
            "--user",
            "65534:65534",
        ])
        .args(["--name", name, "alpine:3", "sh", "-c", script])
        .output()
        .unwrap();
    assert!(
        out.status.success() || !detach,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn the_job_and_a_child_reach_nothing_on_the_host() {
    if !docker_ready() {
        return;
    }
    let mut s = scope();
    s.run_id = format!("net-{}", std::process::id());
    let _c = Cleanup(s.clone());
    let engine = Engine::from_env();
    let network = match create_run_network(&engine, &s) {
        Ok(network) => network,
        Err(refused) => {
            // Only a daemon older than docker 28 may refuse here: it cannot
            // isolate an internal network's gateway (ctl's CI nested
            // docker.io before 2026-10-15). On a daemon that passes the
            // startup check, a refusal is a regression, not a skip.
            assert!(
                startup_check(&engine).is_err(),
                "a daemon that passes the docker 28 startup check refused an isolated network: {refused}"
            );
            // The reachability claim cannot hold there, so the test verifies
            // the refusal instead: by name, naming the daemon, network
            // removed. It says so loudly; it never passes silently.
            eprintln!("LOUD: this daemon cannot isolate; verifying the refusal instead: {refused}");
            assert!(refused.contains("does not isolate"), "{refused}");
            assert!(refused.contains("Docker daemon "), "{refused}");
            assert!(refused.contains("was removed"), "{refused}");
            let gone = Command::new("docker")
                .args(["network", "inspect", &run_network_name(&s.run_id)])
                .output()
                .map(|o| !o.status.success())
                .unwrap_or(false);
            assert!(gone, "a refused network must not be left behind");
            return;
        }
    };
    assert_eq!(network, run_network_name(&s.run_id));
    let labels = Command::new("docker")
        .args(["network", "inspect", &network, "--format"])
        .arg(format!("{{{{index .Labels \"{LABEL_RUN}\"}}}}"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&labels.stdout).trim(), s.run_id);

    // A host service on every address, on a port only this test uses.
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Host-side unix sockets: stand-ins for flowd's and the proxy's.
    // Under `$HOME/tmp`, not `target/test-scratch`: a unix socket path must
    // fit in 108 bytes, and the worktree path alone nearly fills it.
    let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap())
        .join("tmp")
        .join(format!("fnet-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let flowd_sock = dir.join("flowd.sock");
    let proxy_sock = dir.join("docker-api.sock");
    let _ = std::fs::remove_file(&flowd_sock);
    let _ = std::fs::remove_file(&proxy_sock);
    let _l1 = std::os::unix::net::UnixListener::bind(&flowd_sock).unwrap();
    let _l2 = std::os::unix::net::UnixListener::bind(&proxy_sock).unwrap();

    let run_gw = gateway(&network);
    let docker0 = gateway("bridge");
    let mut targets = vec![docker0.clone(), host_ip()];
    if !run_gw.is_empty() && run_gw.parse::<std::net::IpAddr>().is_ok() {
        targets.push(run_gw.clone());
    }
    let probe = format!(
        "for ip in {}; do nc -z -w 2 $ip {port} && echo REACHED-$ip || echo blocked-$ip; done; \
         nslookup example.com >/dev/null 2>&1 && echo DNS-RESOLVED || echo dns-failed; \
         for p in {} {}; do test -e $p && echo SOCKET-VISIBLE-$p || echo socket-absent; done",
        targets.join(" "),
        flowd_sock.display(),
        proxy_sock.display(),
    );
    let pid = std::process::id();
    // The job: listens for the child, then probes.
    let job = format!("net-job-{pid}");
    sh_on(
        &network,
        &job,
        "nc -l -p 8080 -e echo from-job & sleep 30",
        true,
    );
    for who in ["job", "child"] {
        let out = if who == "job" {
            let o = Command::new("docker")
                .args(["exec", &job, "sh", "-c", &probe])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).to_string()
        } else {
            sh_on(&network, &format!("net-child-{pid}"), &probe, false)
        };
        eprintln!("[{who}] {out}");
        assert!(
            !out.contains("REACHED"),
            "{who} reached a host address: {out}"
        );
        assert!(
            out.contains("dns-failed"),
            "{who} resolved outside DNS: {out}"
        );
        assert!(
            !out.contains("SOCKET-VISIBLE"),
            "{who} saw a host socket: {out}"
        );
        assert_eq!(out.matches("blocked-").count(), targets.len(), "{out}");
    }
    // The network is alive: the child reaches the job.
    let alive = sh_on(
        &network,
        &format!("net-alive-{pid}"),
        &format!("nc -w 3 {job} 8080"),
        false,
    );
    assert!(
        alive.contains("from-job"),
        "the child must reach the job: {alive:?}"
    );
    drop(listener);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The refusal path, reproduced on a daemon that does isolate: a network
/// created internal but without the isolated gateway option (what a daemon
/// that ignores the option leaves behind) is refused by name, naming the
/// daemon version, and removed.
#[test]
fn a_network_the_daemon_did_not_isolate_is_refused_and_removed() {
    if !docker_ready() {
        return;
    }
    let engine = Engine::from_env();
    let name = format!("forge-test-noiso-{}", std::process::id());
    let r = engine
        .request(
            "POST",
            "/networks/create",
            Some(&json!({"Name": name, "Internal": true, "Labels": {"forge.test.net": std::process::id().to_string()}})),
        )
        .unwrap();
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    struct RemoveNet(String);
    impl Drop for RemoveNet {
        fn drop(&mut self) {
            let _ = Command::new("docker")
                .args(["network", "rm", &self.0])
                .output();
        }
    }
    let _guard = RemoveNet(name.clone());
    let err = verify_isolated(&engine, &name).unwrap_err();
    assert!(err.contains("does not isolate"), "{err}");
    assert!(err.contains("Docker daemon "), "{err}");
    assert!(err.contains("was removed"), "{err}");
    let gone = Command::new("docker")
        .args(["network", "inspect", &name])
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(false);
    assert!(gone, "the unisolated network must be removed");
}

#[test]
fn the_daemon_version_check_refuses_docker_before_28() {
    let err = check_daemon_version("26.1.5+dfsg1", "1.45").unwrap_err();
    assert!(
        err.contains("26.1.5+dfsg1") && err.contains("API 1.45"),
        "{err}"
    );
    assert!(err.contains("docker 28 or later is required"), "{err}");
    assert!(check_daemon_version("27.5.1", "1.47").is_err());
    assert!(check_daemon_version("dev", "1.52").is_err());
    assert!(check_daemon_version("", "").is_err());
    assert!(check_daemon_version("28.0.0", "1.48").is_ok());
    assert!(check_daemon_version("29.1.3", "1.52").is_ok());
}

/// This host's daemon (29.1.3 when written) passes the real startup check.
#[test]
fn this_hosts_daemon_passes_the_startup_check_or_is_refused_by_name() {
    if !docker_ready() {
        return;
    }
    match startup_check(&Engine::from_env()) {
        Ok(()) => {}
        Err(e) => assert!(e.contains("docker 28 or later is required"), "{e}"),
    }
}
