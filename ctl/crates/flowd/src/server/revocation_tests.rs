//! A revoked secret, or one whose lease ran out, is refused on the run path.

use super::*;

fn roots(name: &str) -> ServerRoots {
    let dir = std::env::temp_dir().join(format!("flowd-rev-run-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("log")).unwrap();
    ServerRoots {
        run_root: dir.join("runs"),
        cache_root: dir.join("cache"),
        log_root: dir.join("log"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    }
}

fn grants(dir: &std::path::Path) -> NodeGrants {
    let path = dir.join("tok");
    std::fs::write(&path, "s3cr3t").unwrap();
    NodeGrants {
        config_path: Default::default(),
        docker_api: Default::default(),
        oci_registry: None,
        capability_grants: vec![],
        network_grants: vec![],
        egress_network: "forgectl-egress".to_string(),
        secret_grants: vec![SecretGrant {
            name: "tok".to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: crate::secrets::SecretSource::File { file: path },
            expires_at: None,
        }],
        host_registry: None,
    }
}

fn request() -> RunStepRequest {
    RunStepRequest {
        protocol: forge_core::bound::wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: "s".to_string(),
        capabilities: vec![],
        secrets: vec!["tok".to_string()],
        sandbox: None,
        commands: vec!["true".to_string()],
        workdir: std::env::temp_dir().display().to_string(),
        env: vec![],
        cache: vec![],
        cache_root: None,
        run_id: "rev-run".to_string(),
        project: "ctl".to_string(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: false,
        session_token: None,
        traceparent: None,
    }
}

fn reason(r: RunStepResponse) -> String {
    match r {
        RunStepResponse::Refused { reason, .. } => reason,
        other => panic!("expected Refused, got {other:?}"),
    }
}

#[test]
fn a_revoked_secret_is_refused_before_its_source_is_read() {
    let roots = roots("revoked");
    let g = grants(&roots.log_root);
    // Control: without a revocation the request gets past the secret check
    // and stops at the later no-container refusal.
    let before = reason(resolve_run_step(request(), &g, &roots, 1000));
    assert!(before.contains("nothing to grant it in"), "{before}");
    let a = crate::revocation::Authority::new(
        roots.log_root.join(crate::revocation::STATE_FILE),
        Nobody,
    );
    a.apply(&forge_core::revocation::Order {
        id: "rev-1".into(),
        kind: "secret".into(),
        subject: "tok".into(),
        generation: 1,
        reason: String::new(),
    })
    .unwrap();
    let after = reason(resolve_run_step(request(), &g, &roots, 1000));
    assert!(after.contains("revoked"), "{after}");
}

#[test]
fn an_expired_lease_refuses_delivery_and_a_damaged_state_refuses_too() {
    let roots = roots("lease");
    let g = grants(&roots.log_root);
    let state = roots.log_root.join(crate::revocation::STATE_FILE);
    let a = crate::revocation::Authority::new(state.clone(), Nobody);
    a.grant_lease("secret", "tok", 1).unwrap(); // long expired
    assert!(reason(resolve_run_step(request(), &g, &roots, 1000)).contains("lease"));
    a.grant_lease("secret", "tok", u64::MAX).unwrap();
    assert!(reason(resolve_run_step(request(), &g, &roots, 1000)).contains("nothing to grant"));
    std::fs::write(&state, "garbage").unwrap();
    assert!(reason(resolve_run_step(request(), &g, &roots, 1000)).contains("unreadable"));
}

struct Nobody;
impl crate::revocation::Effects for Nobody {
    fn revoke_sessions(&self, _: &str, _: &str) -> Result<u32, String> {
        Ok(0)
    }
    fn cancel_runs(&self, _: &str, _: &str) -> Result<u32, String> {
        Ok(0)
    }
}

// ---- revoke-everywhere-wiring: the production authority and the registry ----

fn two_grants(dir: &std::path::Path, names: &[&str]) -> NodeGrants {
    let mut g = grants(dir);
    g.secret_grants.clear();
    for n in names {
        let path = dir.join(n);
        std::fs::write(&path, "v").unwrap();
        g.secret_grants.push(SecretGrant {
            name: n.to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: crate::secrets::SecretSource::File { file: path },
            expires_at: None,
        });
    }
    g
}

fn with_secret(name: &str, run_id: &str) -> RunStepRequest {
    let mut r = request();
    r.secrets = vec![name.to_string()];
    r.run_id = run_id.to_string();
    r
}

fn order_for(subject: &str, generation: u64) -> forge_core::revocation::Order {
    forge_core::revocation::Order {
        id: format!("rev-{generation}"),
        kind: "secret".into(),
        subject: subject.into(),
        generation,
        reason: String::new(),
    }
}

#[test]
fn an_order_applied_by_the_production_authority_refuses_the_next_run_for_that_secret() {
    let roots = roots("prod-authority");
    let g = two_grants(&roots.log_root, &["pa-tok", "pa-other"]);
    let auth = crate::revocation::Authority::new(
        roots.log_root.join(crate::revocation::STATE_FILE),
        crate::revocation::ProdEffects::new(None),
    );
    auth.apply(&order_for("pa-tok", 1)).unwrap();
    let revoked = reason(resolve_run_step(
        with_secret("pa-tok", "r1"),
        &g,
        &roots,
        1000,
    ));
    assert!(revoked.contains("revoked"), "{revoked}");
    // Another secret still gets past the secret check.
    let other = reason(resolve_run_step(
        with_secret("pa-other", "r2"),
        &g,
        &roots,
        1000,
    ));
    assert!(other.contains("nothing to grant it in"), "{other}");
}

#[cfg(unix)]
#[test]
fn a_run_is_registered_while_it_waits_for_its_secret_and_a_revocation_stops_it_before_spawn() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses a run without one before it reaches the check under test"
    );
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let roots = roots("registry");
    let dir = roots.log_root.clone();
    // The secret source is a FIFO: the run blocks reading it, mid-run, with
    // the run already registered.
    let fifo = dir.join("fifo-tok");
    let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let g = NodeGrants {
        config_path: Default::default(),
        docker_api: Default::default(),
        secret_grants: vec![SecretGrant {
            name: "reg-tok".to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: crate::secrets::SecretSource::File { file: fifo.clone() },
            expires_at: None,
        }],
        ..grants(&dir)
    };
    let mut req = with_secret("reg-tok", "reg-run");
    req.sandbox = Some(forge_core::SandboxConfig {
        image: "never-run:1".to_string(),
        ..Default::default()
    });
    let uid = unsafe { libc::getuid() };
    let (roots2, g2) = (roots.clone(), g.clone());
    let t = std::thread::spawn(move || resolve_run_step(req, &g2, &roots2, uid));
    let live = crate::revocation::live_runs();
    let started = std::time::Instant::now();
    while live.using_secret("reg-tok").is_empty() {
        assert!(started.elapsed().as_secs() < 20, "run never registered");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // Revoke while the run is live: it is found, counted and cancelled.
    let eff =
        crate::revocation::ProdEffects::new(None).with_runs(live.clone(), Box::new(|_| Ok(0)));
    let auth =
        crate::revocation::Authority::new(roots.log_root.join(crate::revocation::STATE_FILE), eff);
    assert_eq!(
        auth.apply(&order_for("reg-tok", 1)).unwrap().runs_cancelled,
        1
    );
    // Let the read finish. The run must not spawn.
    std::fs::write(&fifo, "v").unwrap();
    let r = t.join().unwrap();
    assert!(reason(r).contains("revoked before it started"));
    assert!(
        live.using_secret("reg-tok").is_empty(),
        "registry not cleared on exit"
    );
}
