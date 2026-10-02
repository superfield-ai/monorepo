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
        profile: Default::default(),
    }
}

fn grants(dir: &std::path::Path) -> NodeGrants {
    let path = dir.join("tok");
    std::fs::write(&path, "s3cr3t").unwrap();
    NodeGrants {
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
        sha: String::new(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        dry_run: false,
        session_token: None,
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
