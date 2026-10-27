//! `revoke-everywhere-leases-and-binding`: a session_routed run_step binds
//! its session to `secret/<name>`, so revoking that secret revokes the session.

use super::*;
use crate::revocation::Effects;
use forge_core::bound::wire;

struct Fx {
    grants: NodeGrants,
    roots: ServerRoots,
    _dir: tempfile::TempDir,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("tok");
    std::fs::write(&secret, "fake").unwrap();
    std::fs::create_dir_all(dir.path().join("log")).unwrap();
    let grants = NodeGrants {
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
            source: crate::secrets::SecretSource::File { file: secret },
            expires_at: None,
        }],
        host_registry: None,
    };
    let roots = ServerRoots {
        run_root: dir.path().join("runs"),
        cache_root: dir.path().join("cache"),
        log_root: dir.path().join("log"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    Fx {
        grants,
        roots,
        _dir: dir,
    }
}

fn request(token: &str, secrets: &[&str]) -> RunStepRequest {
    RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: "s".to_string(),
        capabilities: vec![],
        secrets: secrets.iter().map(|s| s.to_string()).collect(),
        sandbox: None,
        commands: vec!["true".to_string()],
        workdir: std::env::temp_dir().display().to_string(),
        env: vec![],
        cache: vec![],
        cache_root: None,
        run_id: "bind-run".to_string(),
        project: "ctl".to_string(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: false,
        session_token: Some(token.to_string()),
        traceparent: None,
    }
}

/// One run_step through the real connection handler.
fn send(
    f: &Fx,
    mode: Option<crate::config::LegacyListenerMode>,
    store: &forge_flowd_proto_grpc::SessionStore,
    req: RunStepRequest,
) -> RunStepResponse {
    let ctx = crate::gate::GateContext {
        legacy_listener_mode: mode,
        session_store: Some(store.clone()),
        ..Default::default()
    };
    let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
    let (grants, roots) = (f.grants.clone(), f.roots.clone());
    let h = std::thread::spawn(move || {
        handle_connection(server_side, &grants, &roots, &ctx).unwrap();
    });
    wire::write_frame(&mut client, &serde_json::to_vec(&req).unwrap()).unwrap();
    let resp = serde_json::from_slice(&wire::read_frame(&mut client).unwrap()).unwrap();
    h.join().unwrap();
    resp
}

fn reason(r: RunStepResponse) -> String {
    match r {
        RunStepResponse::Refused { reason, .. } => reason,
        other => panic!("expected Refused, got {other:?}"),
    }
}

const ROUTED: Option<crate::config::LegacyListenerMode> =
    Some(crate::config::LegacyListenerMode::SessionRouted);

struct Nobody;
impl Effects for Nobody {
    fn revoke_sessions(&self, _: &str, _: &str) -> Result<u32, String> {
        Ok(0)
    }
    fn cancel_runs(&self, _: &str, _: &str) -> Result<u32, String> {
        Ok(0)
    }
}

#[test]
fn a_run_with_a_secret_binds_its_session_and_revoking_the_secret_revokes_it() {
    let f = fx();
    let (store, boot) = crate::bootstrap::bootstrap_operator("sb-bind", "op");
    let token = boot.bearer_token.as_str().to_string();
    let r = send(&f, ROUTED, &store, request(&token, &["tok"]));
    // Past the secret check, stopped only by the later no-container refusal.
    assert!(reason(r).contains("nothing to grant it in"));
    assert_eq!(store.durable().sessions_bound_to("secret/tok"), ["op"]);

    let eff = crate::revocation::ProdEffects::new(Some(store.durable_arc()));
    assert_eq!(eff.revoke_sessions("secret", "tok"), Ok(1));
    assert!(
        store
            .authenticate_and_authorize(&token, "run.submit", None)
            .is_err(),
        "the revoked session must be refused on its next request"
    );
    let r = send(&f, ROUTED, &store, request(&token, &["tok"]));
    assert!(reason(r).contains("missing or invalid session token"));
}

#[test]
fn a_run_without_secrets_binds_nothing() {
    let f = fx();
    let (store, boot) = crate::bootstrap::bootstrap_operator("sb-none", "op");
    let token = boot.bearer_token.as_str();
    let _ = send(&f, ROUTED, &store, request(token, &[]));
    assert!(store.durable().sessions_bound_to("secret/tok").is_empty());
    let eff = crate::revocation::ProdEffects::new(Some(store.durable_arc()));
    assert_eq!(eff.revoke_sessions("secret", "tok"), Ok(0));
    assert!(store
        .authenticate_and_authorize(token, "run.submit", None)
        .is_ok());
}

#[test]
fn legacy_uid_mode_has_no_session_and_binds_nothing() {
    let f = fx();
    let (store, boot) = crate::bootstrap::bootstrap_operator("sb-legacy", "op");
    let token = boot.bearer_token.as_str();
    let mode = Some(crate::config::LegacyListenerMode::LegacyUid);
    let r = send(&f, mode, &store, request(token, &["tok"]));
    assert!(reason(r).contains("nothing to grant it in"));
    assert!(store.durable().sessions_bound_to("secret/tok").is_empty());
}

#[test]
fn binding_does_not_weaken_a_denied_secret() {
    let f = fx();
    let (store, boot) = crate::bootstrap::bootstrap_operator("sb-denied", "op");
    let auth = crate::revocation::Authority::new(
        f.roots.log_root.join(crate::revocation::STATE_FILE),
        Nobody,
    );
    auth.apply(&forge_core::revocation::Order {
        id: "o1".into(),
        kind: "secret".into(),
        subject: "tok".into(),
        generation: 1,
        reason: String::new(),
    })
    .unwrap();
    let r = send(
        &f,
        ROUTED,
        &store,
        request(boot.bearer_token.as_str(), &["tok"]),
    );
    assert!(reason(r).contains("revoked"));
}

#[test]
fn binding_for_an_unknown_or_revoked_session_is_refused() {
    let (store, boot) = crate::bootstrap::bootstrap_operator("sb-fail", "op");
    let names = vec!["tok".to_string()];
    assert!(bind_run_secrets(&store, "not-a-token", &names).is_err());
    store
        .durable()
        .revoke_session_as_authority("op", false)
        .unwrap();
    assert!(bind_run_secrets(&store, boot.bearer_token.as_str(), &names).is_err());
    assert!(store.durable().sessions_bound_to("secret/tok").is_empty());
}
