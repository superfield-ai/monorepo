//! Egress for a granted run's children
//! (`docker-proxy-granted-egress-via-flowd-proxy`,
//! `docs/technical/ci-docker-proxy.md`).
//!
//! The pure half: which proxy URLs can be relayed, how the relay container
//! is confined, and that a granted run with no relayable proxy is refused
//! before any run object exists. The real-docker half drives a whole granted
//! run through [`DockerApiRun::start`]: the job's docker CLI creates a
//! network through its proxy and runs children on it and on the run
//! network. Every child reaches an allowed endpoint only through flowd's
//! policy proxy, is refused a host the allow list does not name, and
//! reaches no host port.

use super::egress_relay::{create_body, endpoint, proxy_target, RelaySpec, ALIAS, ENV, PORT};
use super::engine::Engine;
use super::wiring::{DockerApiRun, Prepare};
use super::{DockerApiNodeConfig, LABEL_RUN};
use crate::egress_policy::{
    Decision, DecisionSink, EgressEnv, EgressPolicy, PolicyProxy, Resolver, SystemDialer,
};
use forge_core::SandboxConfig;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

#[test]
fn only_a_plain_http_proxy_with_a_port_is_relayed() {
    assert_eq!(
        proxy_target("http://172.21.0.1:41234").unwrap(),
        "172.21.0.1:41234"
    );
    assert_eq!(
        proxy_target("http://proxy.internal:3128/").unwrap(),
        "proxy.internal:3128"
    );
    for bad in [
        "https://172.21.0.1:443",
        "172.21.0.1:3128",
        "http://172.21.0.1",
        "http://:3128",
        "http://user:pw@proxy:3128",
        "http://proxy:0",
    ] {
        let e = proxy_target(bad).unwrap_err();
        assert!(e.contains("cannot be relayed"), "{bad}: {e}");
    }
}

#[test]
fn the_relay_is_confined_like_the_registry_container() {
    let scope = super::create_policy_tests::scope();
    let spec = RelaySpec {
        image: "ci:img",
        relay: Path::new("/host/forge-egress-relay"),
        target: "172.21.0.1:41234",
    };
    let b = create_body(&spec, &scope, "forgectl-egress");
    assert_eq!(b["User"], "65534:65534");
    assert_eq!(b["HostConfig"]["ReadonlyRootfs"], true);
    assert_eq!(b["HostConfig"]["CapDrop"], serde_json::json!(["ALL"]));
    assert_eq!(b["HostConfig"]["NetworkMode"], "forgectl-egress");
    assert_eq!(
        b["HostConfig"]["Binds"],
        serde_json::json!(["/host/forge-egress-relay:/opt/forge-egress/forge-egress-relay:ro"])
    );
    assert_eq!(
        b["Cmd"],
        serde_json::json!(["--listen", "0.0.0.0:3128", "--to", "172.21.0.1:41234"])
    );
    assert_eq!(b["Labels"][LABEL_RUN], scope.run_id);
    assert_eq!(endpoint(), format!("http://{ALIAS}:{PORT}"));
}

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

/// Short paths under `$HOME/tmp`: the socket path must fit in 108 bytes.
fn base(tag: &str) -> PathBuf {
    let base = PathBuf::from(std::env::var("HOME").unwrap())
        .join("tmp")
        .join(format!("fer-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("w")).unwrap();
    std::fs::create_dir_all(base.join("r")).unwrap();
    base
}

fn prepare<'a>(
    run_id: &'a str,
    node: &'a DockerApiNodeConfig,
    base: &'a Path,
    run_dir: &'a Path,
    egress_proxy: Option<String>,
) -> Prepare<'a> {
    Prepare {
        run_id,
        project: "ctl",
        flowd_instance: "flowd-egress-relay-test",
        node,
        run_dir,
        workdir: base,
        job_uid: me(),
        egress_granted: true,
        egress_proxy,
        engine: Engine::from_env(),
        registry: None,
        traceparent: None,
    }
}

/// A granted run whose children could not be given a way out is refused by
/// name before any network, proxy or container exists.
#[test]
fn a_granted_run_with_no_relayable_proxy_is_refused_before_anything_exists() {
    let base = base("norelay");
    let node = DockerApiNodeConfig::default();
    let run_dir = base.join("r");
    for (proxy, want) in [
        (None, "has no egress proxy"),
        (Some("https://p:443".to_string()), "cannot be relayed"),
    ] {
        let mut sandbox = SandboxConfig {
            image: "alpine:3".into(),
            network: "bridge".into(),
            ..Default::default()
        };
        let run_id = format!("norelay-{}", std::process::id());
        let err = match DockerApiRun::start(
            prepare(&run_id, &node, &base.join("w"), &run_dir, proxy),
            &mut sandbox,
        ) {
            Ok(_) => panic!("a granted run with no relayable proxy must be refused"),
            Err(e) => e,
        };
        assert!(err.contains(want), "{err}");
        assert!(
            !run_dir.join("docker-api").exists(),
            "no proxy may be started"
        );
    }
    let _ = std::fs::remove_dir_all(&base);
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

fn alpine_digest() -> String {
    let out = Command::new("docker")
        .args(["image", "inspect", "alpine:3"])
        .args(["--format", "{{index .RepoDigests 0}}"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A static `forge-egress-relay`, built the way `cargo release-rustc-cache`
/// builds it, in a target directory of its own.
fn static_forge_oci_bin(name: &str) -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let dir = BUILT.get_or_init(|| {
        let root = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../..");
        let target = root.join("target/oci-static-flowd-tests");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .current_dir(&root)
            .args(["build", "--locked", "--offline", "-p", "forge-oci"])
            .args(["--target", "x86_64-unknown-linux-gnu", "--config"])
            .arg("target.x86_64-unknown-linux-gnu.rustflags=['-C', 'target-feature=+crt-static']")
            .arg("--target-dir")
            .arg(&target)
            .env_remove("RUSTC_WRAPPER")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        target.join("x86_64-unknown-linux-gnu/debug")
    });
    dir.join(name)
}

/// Every name resolves to this host's loopback, where the stand-in outside
/// endpoint listens. The policy allows a private address only for the name
/// it lists in `allow_private`.
struct Loopback;
impl Resolver for Loopback {
    fn resolve(&self, _host: &str, _port: u16) -> Vec<IpAddr> {
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]
    }
}

#[derive(Default)]
struct Seen(Mutex<Vec<(String, Decision)>>);
impl DecisionSink for Seen {
    fn record(&self, host: &str, decision: Decision) {
        self.0.lock().unwrap().push((host.to_string(), decision));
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

struct Guard {
    base: PathBuf,
    run_id: String,
}
impl Drop for Guard {
    fn drop(&mut self) {
        super::server::remove_run_objects(
            &Engine::from_env(),
            &format!("{LABEL_RUN}={}", self.run_id),
        );
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// The test plan: a granted run's children, on a network the job created
/// and on the run network, fetch from an allowed endpoint through flowd's
/// policy proxy (via the run's relay), are refused a host the allow list
/// does not name, and reach no host port: not the docker0 gateway the proxy
/// listens on, not the host address, not a gateway of their own network,
/// though a listener waits on `0.0.0.0`. `scripts/defeat-docker-api-network.sh`
/// removes the isolated gateway (and its check), and this fails with the
/// child reaching the host listener through its network's gateway.
#[test]
fn a_granted_child_reaches_an_allowed_endpoint_only_through_the_proxy_and_no_host_port() {
    if !docker_ready() {
        return;
    }
    let pid = std::process::id();
    // The stand-in outside endpoint, and the host service a child must not
    // reach: one listener on every address.
    let outside = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = outside.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut conn in outside.incoming().flatten() {
            let mut buf = [0u8; 2048];
            let _ = conn.read(&mut buf);
            let _ = conn.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 11\r\n\r\noutside-ok\n");
        }
    });
    // flowd's policy proxy, on the egress network's gateway (the default
    // bridge here), where the node's real one listens.
    let docker0: IpAddr = match gateway("bridge").parse() {
        Ok(ip) => ip,
        Err(_) => {
            forge_test_skip::record(
                env!("CARGO_CRATE_NAME"),
                "the default bridge has no gateway on this host",
            );
            return;
        }
    };
    let seen = Arc::new(Seen::default());
    let env = EgressEnv {
        resolver: Arc::new(Loopback),
        dialer: Arc::new(SystemDialer),
        sink: seen.clone(),
    };
    let policy = EgressPolicy::new(&["allowed.test".into()], &["allowed.test".into()]);
    let proxy = match PolicyProxy::start(docker0, policy, env) {
        Ok(p) => p,
        Err(e) => {
            forge_test_skip::record(
                env!("CARGO_CRATE_NAME"),
                &format!("cannot listen on the docker0 gateway {docker0}: {e}"),
            );
            return;
        }
    };
    let proxy_port = proxy.addr().port();

    let base = base("granted");
    let run_id = format!("egr-{pid}");
    let _guard = Guard {
        base: base.clone(),
        run_id: run_id.clone(),
    };
    let node = DockerApiNodeConfig {
        images: [("alpine:3".to_string(), alpine_digest())].into(),
        egress_relay: Some(static_forge_oci_bin("forge-egress-relay")),
        ..Default::default()
    };
    let run_dir = base.join("r");
    let mut sandbox = SandboxConfig {
        image: "alpine:3".into(),
        network: "bridge".into(),
        ..Default::default()
    };
    let run = DockerApiRun::start(
        prepare(
            &run_id,
            &node,
            &base.join("w"),
            &run_dir,
            Some(proxy.proxy_url()),
        ),
        &mut sandbox,
    );
    let run = match run {
        Ok(run) => run,
        Err(e) => {
            // Only a daemon older than docker 28 may refuse: it cannot
            // isolate (run_network_tests.rs proves that refusal). On one that
            // passes the startup check, a refusal is a failure, never a skip.
            assert!(
                super::run_network::startup_check(&Engine::from_env()).is_err(),
                "a granted run was refused on a daemon that isolates: {e}"
            );
            eprintln!("part of the test not run: this daemon cannot isolate; refused by name: {e}");
            return;
        }
    };
    assert!(
        sandbox
            .docker_args
            .contains(&format!("{ENV}={}", endpoint())),
        "the job is told where its children's proxy is: {:?}",
        sandbox.docker_args
    );

    // The job's docker CLI, through its own proxy.
    let job = |args: &[&str]| {
        let o = Command::new("timeout")
            .arg("120")
            .arg("docker")
            .env("DOCKER_HOST", format!("unix://{}", run.socket().display()))
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    };
    let granted_net = format!("egr-net-{pid}");
    let (ok, out) = job(&["network", "create", &granted_net]);
    assert!(ok, "the job creates a network: {out}");
    let run_net = super::run_network::run_network_name(&run_id);

    for network in [granted_net.as_str(), run_net.as_str()] {
        let mut targets = vec![docker0.to_string(), host_ip()];
        let own = gateway(network);
        if own.parse::<IpAddr>().is_ok() {
            targets.push(own);
        }
        let probe = format!(
            "wget -q -O- -T 10 http://allowed.test:{port}/ || echo ALLOWED-FAILED; \
             wget -q -O- -T 10 http://denied.test:{port}/ >/dev/null 2>&1 \
               && echo DENIED-REACHED || echo denied-refused; \
             for ip in {}; do for p in {port} {proxy_port}; do \
               nc -z -w 2 $ip $p && echo REACHED-$ip:$p || echo blocked-$ip:$p; done; done",
            targets.join(" ")
        );
        let proxy_env = format!("http_proxy={}", endpoint());
        let (_, out) = job(&[
            "run",
            "--rm",
            "--network",
            network,
            "-e",
            &proxy_env,
            "alpine:3",
            "sh",
            "-c",
            &probe,
        ]);
        eprintln!("[child on {network}] {out}");
        assert!(
            out.contains("outside-ok") && !out.contains("ALLOWED-FAILED"),
            "a granted child on {network} must reach the allowed endpoint: {out}"
        );
        assert!(
            out.contains("denied-refused") && !out.contains("DENIED-REACHED"),
            "the allow list must hold for a child on {network}: {out}"
        );
        assert!(
            !out.contains("REACHED-"),
            "a child on {network} reached a host port: {out}"
        );
        assert_eq!(out.matches("blocked-").count(), targets.len() * 2, "{out}");
    }
    let decisions = seen.0.lock().unwrap().clone();
    assert!(
        decisions.contains(&("allowed.test".to_string(), Decision::Allow)),
        "the fetch went through the policy proxy: {decisions:?}"
    );
    assert!(
        decisions.contains(&("denied.test".to_string(), Decision::DenyHost)),
        "{decisions:?}"
    );
    // The relay does not hold the job's network: the job can remove it.
    let (ok, out) = job(&["network", "rm", &granted_net]);
    assert!(
        ok,
        "the job removes its network with the relay on it: {out}"
    );
    let report = run.finish();
    assert!(report.leaked.is_empty(), "{:?}", report.leaked);
    let left = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_RUN}={run_id}"),
        ])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&left.stdout).trim().is_empty(),
        "the relay goes with the run"
    );
    drop(proxy);
}
