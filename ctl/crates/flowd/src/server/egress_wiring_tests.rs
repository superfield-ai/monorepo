//! `egress-policy-proxy-wiring`: a step is bound to the listener of its own
//! policy digest, the firewall installer runs before the step and a failed
//! install refuses it. Listeners bind 127.0.0.1 port 0 and the firewall is a
//! recording runner, so nothing here touches a real network or firewall.

use super::*;
use crate::capability::ContainerCapability;
use crate::egress_policy::{EgressEnv, EgressPolicy, PolicyProxies};
use crate::egress_wiring::EgressWiring;
use forge_core::bound::wire;
use forge_sandbox::egress::CommandRunner;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<String>>,
    fail: bool,
}

impl CommandRunner for Recorder {
    fn run(&self, program: &str, args: &[String]) -> Result<(), String> {
        let line = format!("{program} {}", args.join(" "));
        self.calls.lock().unwrap().push(line.clone());
        if line.contains(" -C ") || self.fail {
            return Err("recorded failure".into());
        }
        Ok(())
    }
}

fn wiring(runner: Arc<dyn CommandRunner>) -> Arc<EgressWiring> {
    let proxies = PolicyProxies::new(IpAddr::V4(Ipv4Addr::LOCALHOST), EgressEnv::system());
    Arc::new(EgressWiring::new(
        proxies,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        (Ipv4Addr::new(172, 30, 0, 0), 24),
        runner,
    ))
}

fn grant(step: &str, allow: &[&str]) -> NetworkGrant {
    NetworkGrant {
        project: String::new(),
        step: step.to_string(),
        proxy: None,
        allow: allow.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn node(grants: Vec<NetworkGrant>) -> NodeGrants {
    NodeGrants {
        config_path: Default::default(),
        docker_api: Default::default(),
        oci_registry: None,
        capability_grants: vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        }],
        network_grants: grants,
        egress_network: "forge-egress-test".to_string(),
        secret_grants: vec![],
        host_registry: None,
    }
}

fn roots(egress: Option<Arc<EgressWiring>>, dir: &Path) -> ServerRoots {
    ServerRoots {
        run_root: dir.join("runs"),
        cache_root: dir.join("cache"),
        log_root: dir.join("log"),
        default_proxy: Some("http://shared-proxy:1".to_string()),
        egress,
        profile: Default::default(),
    }
}

fn request(step: &str, dry_run: bool) -> RunStepRequest {
    RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: step.to_string(),
        capabilities: vec!["network".to_string()],
        secrets: vec![],
        sandbox: Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..SandboxConfig::default()
        }),
        commands: vec!["true".to_string()],
        workdir: std::env::temp_dir().display().to_string(),
        env: vec![],
        cache: vec![],
        cache_root: None,
        run_id: format!("egress-wiring-{step}"),
        project: "ctl".to_string(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run,
        session_token: None,
        traceparent: None,
    }
}

fn proxy_env(sandbox: &SandboxConfig) -> String {
    sandbox
        .docker_args
        .iter()
        .find_map(|a| a.strip_prefix("HTTPS_PROXY=").map(String::from))
        .expect("HTTPS_PROXY in docker args")
}

fn would_run_sandbox(response: RunStepResponse) -> SandboxConfig {
    match response {
        RunStepResponse::WouldRun { sandbox, .. } => sandbox,
        other => panic!("expected WouldRun, got {other:?}"),
    }
}

#[test]
fn two_steps_under_two_policies_get_two_different_proxy_addresses() {
    let dir = tempfile::tempdir().unwrap();
    let w = wiring(Arc::new(Recorder::default()));
    let grants = node(vec![
        grant("alpha", &["a.test"]),
        grant("beta", &["b.test"]),
    ]);
    w.refresh(&grants.network_grants).unwrap();
    let r = roots(Some(w.clone()), dir.path());

    let a = would_run_sandbox(resolve_run_step(request("alpha", true), &grants, &r, 1000));
    let b = would_run_sandbox(resolve_run_step(request("beta", true), &grants, &r, 1000));

    let a_addr = w
        .proxies()
        .addr_of(&EgressPolicy::from_grant(&grants.network_grants[0]).digest())
        .unwrap();
    let b_addr = w
        .proxies()
        .addr_of(&EgressPolicy::from_grant(&grants.network_grants[1]).digest())
        .unwrap();
    assert_ne!(a_addr, b_addr);
    assert_eq!(proxy_env(&a), format!("http://{a_addr}"));
    assert_eq!(proxy_env(&b), format!("http://{b_addr}"));
    // Never the shared listener.
    for s in [&a, &b] {
        assert!(!s.docker_args.join(" ").contains("shared-proxy"));
        assert_eq!(s.network, "forge-egress-test");
    }
}

#[test]
fn an_explicit_proxy_grant_keeps_the_old_path() {
    let dir = tempfile::tempdir().unwrap();
    let w = wiring(Arc::new(Recorder::default()));
    let mut g = grant("alpha", &["a.test"]);
    g.proxy = Some("http://operator:3128".to_string());
    let grants = node(vec![g]);
    w.refresh(&grants.network_grants).unwrap();
    assert!(w.proxies().active_digests().is_empty());
    let r = roots(Some(w), dir.path());
    let s = would_run_sandbox(resolve_run_step(request("alpha", true), &grants, &r, 1000));
    assert_eq!(proxy_env(&s), "http://operator:3128");
}

#[test]
fn a_policy_without_a_running_listener_is_refused_not_given_another() {
    let dir = tempfile::tempdir().unwrap();
    let w = wiring(Arc::new(Recorder::default()));
    // Only beta's policy is running; alpha's was never synced.
    w.refresh(&[grant("beta", &["b.test"])]).unwrap();
    let grants = node(vec![grant("alpha", &["a.test"])]);
    let r = roots(Some(w), dir.path());
    match resolve_run_step(request("alpha", true), &grants, &r, 1000) {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("no egress proxy is running"), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

#[test]
fn a_failed_firewall_install_refuses_the_step_and_nothing_runs() {
    if !forge_sandbox::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let rec = Arc::new(Recorder {
        fail: true,
        ..Default::default()
    });
    let w = wiring(rec.clone());
    let grants = node(vec![grant("alpha", &["a.test"])]);
    w.refresh(&grants.network_grants).unwrap();
    let r = roots(Some(w), dir.path());
    match resolve_run_step(request("alpha", false), &grants, &r, 1000) {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("could not be installed"), "{reason}");
            assert!(
                reason.contains("egress_enforcement"),
                "names the setting: {reason}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    assert!(!rec.calls.lock().unwrap().is_empty(), "install was tried");
    assert!(
        !r.log_root.join("runs.jsonl").exists(),
        "a refused step must not reach the run ledger"
    );
}

#[test]
fn install_pins_an_address_in_the_subnet_and_removes_the_rules_on_drop() {
    let rec = Arc::new(Recorder::default());
    let w = wiring(rec.clone());
    let grants = vec![grant("alpha", &["a.test"])];
    w.refresh(&grants).unwrap();
    let (mut cfg, plan) = w
        .bind(
            SandboxConfig {
                image: "ci:1".into(),
                network: "forge-egress-test".into(),
                ..Default::default()
            },
            &grants[0],
            "forge-egress-test",
        )
        .unwrap();
    let guard = w.install(&plan, &mut cfg).unwrap();
    let ip: Ipv4Addr = cfg
        .docker_args
        .iter()
        .find_map(|a| a.strip_prefix("--ip="))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(ip.octets()[..3], [172, 30, 0]);
    assert!(
        ip.octets()[3] > 100,
        "{ip}: kept away from docker's low range"
    );
    let calls = rec.calls.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|c| c.contains(&format!("-A FORGE-EGRESS -s {ip}"))
                && c.contains(&format!("-d 127.0.0.1 --dport {}", plan.proxy.port()))),
        "{calls:?}"
    );
    let before = calls.len();
    drop(guard);
    let calls = rec.calls.lock().unwrap().clone();
    assert!(calls.len() > before);
    assert!(calls[before..]
        .iter()
        .all(|c| c.contains(" -D FORGE-EGRESS ")));
    // A second step gets a different address.
    let (mut cfg2, plan2) = w
        .bind(
            SandboxConfig {
                image: "ci:1".into(),
                network: "forge-egress-test".into(),
                ..Default::default()
            },
            &grants[0],
            "forge-egress-test",
        )
        .unwrap();
    let _g2 = w.install(&plan2, &mut cfg2).unwrap();
    let ip2 = cfg2
        .docker_args
        .iter()
        .find_map(|a| a.strip_prefix("--ip="))
        .unwrap()
        .to_string();
    assert_ne!(ip2, ip.to_string());
}

#[test]
fn a_step_that_picks_another_network_or_its_own_address_is_refused() {
    let w = wiring(Arc::new(Recorder::default()));
    let grants = vec![grant("alpha", &["a.test"])];
    w.refresh(&grants).unwrap();
    for arg in [vec!["--network=other-net"], vec!["--ip=172.30.0.5"]] {
        let cfg = SandboxConfig {
            image: "ci:1".into(),
            network: "forge-egress-test".into(),
            docker_args: arg.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert!(
            w.bind(cfg, &grants[0], "forge-egress-test").is_err(),
            "{arg:?}"
        );
    }
}

#[test]
fn a_grants_reload_starts_the_new_listener_stops_the_old_and_shares_equal_policies() {
    let w = wiring(Arc::new(Recorder::default()));
    let digest = |g: &NetworkGrant| EgressPolicy::from_grant(g).digest();
    let a = grant("one", &["a.test"]);
    let a_twin = grant("two", &["a.test"]);
    let live = w.refresh(&[a.clone(), a_twin]).unwrap();
    assert_eq!(live, vec![digest(&a)], "equal policies share one listener");
    assert_eq!(w.proxies().active_digests().len(), 1);
    let a_addr = w.proxies().addr_of(&digest(&a)).unwrap();

    // The allowlist changes on re-read: a new listener, the old one gone.
    let changed = grant("one", &["a.test", "c.test"]);
    w.refresh(std::slice::from_ref(&changed)).unwrap();
    assert_eq!(w.proxies().active_digests(), vec![digest(&changed)]);
    assert_eq!(w.proxies().addr_of(&digest(&a)), None);
    assert_ne!(w.proxies().addr_of(&digest(&changed)), Some(a_addr));
}

#[test]
fn default_mode_keeps_the_shared_proxy_and_never_needs_firewall_rights() {
    // `egress_enforcement` unset: `main.rs` builds roots with no wiring, so
    // a grant with no `proxy:` gets the shared proxy and no installer or
    // docker inspection is ever involved, even for a real (non-dry) path up
    // to the docker check.
    let dir = tempfile::tempdir().unwrap();
    let grants = node(vec![grant("alpha", &["a.test"])]);
    let r = roots(None, dir.path());
    let s = would_run_sandbox(resolve_run_step(request("alpha", true), &grants, &r, 1000));
    assert_eq!(proxy_env(&s), "http://shared-proxy:1");
    assert!(!s.docker_args.iter().any(|a| a.starts_with("--ip=")));
    assert!(!s.docker_args.join(" ").contains("forge.egress-policy"));
}

#[test]
fn refusals_in_policy_mode_name_the_setting() {
    let dir = tempfile::tempdir().unwrap();
    let w = wiring(Arc::new(Recorder::default()));
    let grants = node(vec![grant("alpha", &["a.test"])]);
    // Never synced: no listener for the policy.
    let r = roots(Some(w), dir.path());
    match resolve_run_step(request("alpha", true), &grants, &r, 1000) {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("egress_enforcement"), "{reason}")
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}
