//! `secret-identity-delivery-wiring`: the v1 `run_step` path checks network
//! plus secrets on the combined request against the unprofiled default.
//! Fake secrets in temp dirs only. Dry-run requests keep these hermetic: they
//! reach every check without needing docker.

use super::*;
use crate::capability::ContainerCapability;
use forge_core::bound::wire;

struct Fx {
    grants: NodeGrants,
    roots: ServerRoots,
    secret_source: PathBuf,
    dir: tempfile::TempDir,
}

fn fx(source_exists: bool) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let secret_source = dir.path().join("tok-source");
    if source_exists {
        std::fs::write(&secret_source, "fake-value").unwrap();
    }
    let grants = NodeGrants {
        config_path: Default::default(),
        docker_api: Default::default(),
        oci_registry: None,
        capability_grants: vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        }],
        network_grants: vec![NetworkGrant {
            project: String::new(),
            step: String::new(),
            proxy: Some("http://proxy:3128".to_string()),
            allow: vec![],
            ..Default::default()
        }],
        egress_network: "forgectl-egress".to_string(),
        secret_grants: vec![SecretGrant {
            name: "tok".to_string(),
            step: String::new(),
            project: "ctl".to_string(),
            source: crate::secrets::SecretSource::File {
                file: secret_source.clone(),
            },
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
        secret_source,
        dir,
    }
}

fn request(network: bool, secrets: &[&str]) -> RunStepRequest {
    RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: "s".to_string(),
        capabilities: if network {
            vec!["network".to_string()]
        } else {
            vec![]
        },
        secrets: secrets.iter().map(|s| s.to_string()).collect(),
        sandbox: Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..SandboxConfig::default()
        }),
        commands: vec!["true".to_string()],
        workdir: std::env::temp_dir().display().to_string(),
        env: vec![],
        cache: vec![],
        cache_root: None,
        run_id: "net-secret-run".to_string(),
        project: "ctl".to_string(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: true,
        session_token: None,
        traceparent: None,
    }
}

#[test]
fn network_with_secrets_is_refused_before_any_source_is_read_or_directory_written() {
    // The source file does not exist: had it been read, the answer would be
    // an internal error, not this refusal.
    let f = fx(false);
    assert!(!f.secret_source.exists());
    let response = resolve_run_step(request(true, &["tok"]), &f.grants, &f.roots, 1000);
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("allow_network_with_secrets"), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    assert!(!f.roots.run_root.exists(), "nothing may be written");
    assert!(!f.roots.run_root.join("secrets").exists());
    drop(f.dir);
}

#[test]
fn network_without_secrets_and_secrets_without_network_still_run() {
    let f = fx(true);
    let net_only = resolve_run_step(request(true, &[]), &f.grants, &f.roots, 1000);
    assert!(
        matches!(net_only, RunStepResponse::WouldRun { network: true, .. }),
        "{net_only:?}"
    );
    let secret_only = resolve_run_step(request(false, &["tok"]), &f.grants, &f.roots, 1000);
    assert!(
        matches!(
            secret_only,
            RunStepResponse::WouldRun { network: false, .. }
        ),
        "{secret_only:?}"
    );
}
