//! Integration tests for `ctl-registry-descriptor-transport`.
//!
//! Validates the authenticated bounded local transport in flowd:
//! - Authorized repository returns exact content, metadata, and policy revision.
//! - Foreign repository is refused with NotFound.
//! - Warm-cache revocation is immediate and names the grant.
//! - Corrupted blobs in the store are refused with Corrupt.
//! - Stale policy revision is refused with StalePolicy.
//! - Authority unavailable without offline authorization is refused with AuthorityUnavailable.
//! - Valid explicit offline authorization is allowed while authority is unavailable.
//! - Defeat run 1: Bypassing repository reachability makes foreign cached digest observable.
//! - Defeat run 2: Trusting caller-supplied principal makes foreign grant/digest observable.

forge_core::scratch_home_ctor!();

use forge_flowd::server::{handle_connection, NodeGrants, ServerRoots};
use forge_flowd_client::descriptor::{
    describe_descriptor, DescribeRefusal, DescribeRequest, Grant,
};
use forge_oci::{Access, Digest, Pin, Store};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct TestFixture {
    socket_path: PathBuf,
    store: Store,
    registry: Arc<forge_oci::serve::Registry>,
    running: Arc<AtomicBool>,
    server_thread: Option<std::thread::JoinHandle<()>>,
    alpha_layer: Digest,
    foreign_layer: Digest,
}

impl TestFixture {
    fn new(tag: &str) -> Self {
        let scratch = std::env::temp_dir().join(format!(
            "flowd-desc-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();

        let socket_path = scratch.join("flowd.sock");
        let store_dir = scratch.join("oci");
        let store = Store::new(&store_dir);

        let alpha_bytes = b"alpha layer content bytes";
        let alpha_layer = Digest::of(alpha_bytes);
        store.put_verified(&alpha_layer, alpha_bytes).unwrap();

        let foreign_bytes = b"foreign private layer bytes";
        let foreign_layer = Digest::of(foreign_bytes);
        store.put_verified(&foreign_layer, foreign_bytes).unwrap();

        let alpha_manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                       "digest": alpha_layer.as_str(), "size": alpha_bytes.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar",
                        "digest": alpha_layer.as_str(), "size": alpha_bytes.len()}],
        })
        .to_string();
        let alpha_manifest_digest = Digest::of(alpha_manifest.as_bytes());
        store
            .put_verified(&alpha_manifest_digest, alpha_manifest.as_bytes())
            .unwrap();

        let foreign_manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                       "digest": foreign_layer.as_str(), "size": foreign_bytes.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar",
                        "digest": foreign_layer.as_str(), "size": foreign_bytes.len()}],
        })
        .to_string();
        let foreign_manifest_digest = Digest::of(foreign_manifest.as_bytes());
        store
            .put_verified(&foreign_manifest_digest, foreign_manifest.as_bytes())
            .unwrap();

        let pins = vec![
            Pin {
                repository: "library/alpha".to_string(),
                digest: alpha_manifest_digest,
            },
            Pin {
                repository: "library/foreign".to_string(),
                digest: foreign_manifest_digest,
            },
        ];
        let access = Access::compute(&store, &pins);
        let registry = Arc::new(forge_oci::serve::Registry::new(store.clone(), access));

        // Publish to flowd's host registry
        forge_flowd::oci_registry::publish_host_registry(store.clone(), Arc::clone(&registry));

        let listener = forge_uds::bind(&socket_path).unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let r_flag = Arc::clone(&running);
        let roots = ServerRoots {
            run_root: scratch.join("run"),
            cache_root: scratch.join("cache"),
            log_root: scratch.join("logs"),
            default_proxy: None,
            egress: None,
            profile: forge_flowd_protocol::InstallProfile::Developer,
        };
        for dir in [&roots.run_root, &roots.cache_root, &roots.log_root] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let host_reg = forge_flowd::oci_registry::HostRegistry {
            store: store.clone(),
            registry: Arc::clone(&registry),
        };

        let server_thread = std::thread::spawn(move || {
            // Set listener non-blocking to allow clean shutdown
            listener.set_nonblocking(true).unwrap();
            let grants = NodeGrants {
                host_registry: Some(host_reg),
                ..Default::default()
            };
            let gate_ctx = forge_flowd::gate::GateContext::default();

            while r_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = handle_connection(stream, &grants, &roots, &gate_ctx);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        TestFixture {
            socket_path,
            store,
            registry,
            running,
            server_thread: Some(server_thread),
            alpha_layer,
            foreign_layer,
        }
    }
}

impl Drop for TestFixture {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(th) = self.server_thread.take() {
            let _ = th.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

fn grant(id: &str, repos: &[&str]) -> Grant {
    Grant {
        id: id.to_string(),
        repositories: repos.iter().map(|s| s.to_string()).collect(),
        expires_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600,
        offline_until: None,
        warm_roots: BTreeSet::new(),
        principal: None,
    }
}

#[test]
fn authorized_descriptor_returns_verified_content_metadata_and_policy_revision() {
    let fix = TestFixture::new("auth-ok");
    let g = grant("g1", &["library/alpha"]);
    let req = DescribeRequest {
        repository: "library/alpha",
        kind: "blob",
        digest: fix.alpha_layer.as_str(),
        policy_revision: fix.registry.policy_revision(),
        warm_root: None,
        grant: g,
        caller_principal: None,
        defeat_bypass_reachability: false,
        defeat_trust_caller_principal: false,
    };

    let described = describe_descriptor(&fix.socket_path, &req)
        .expect("authorized descriptor request should succeed");

    assert_eq!(described.repository, "library/alpha");
    assert_eq!(described.kind, "blob");
    assert_eq!(described.digest, fix.alpha_layer.to_string());
    assert_eq!(described.policy_revision, fix.registry.policy_revision());
    assert_eq!(described.grant_id, "g1");

    let mut content = Vec::new();
    let mut file = described.file;
    file.read_to_end(&mut content).unwrap();
    assert_eq!(content, b"alpha layer content bytes");
}

#[test]
fn foreign_repository_is_refused_with_not_found() {
    let fix = TestFixture::new("foreign-refused");
    // Grant only permits library/alpha, not library/foreign
    let g = grant("g1", &["library/alpha"]);
    let req = DescribeRequest {
        repository: "library/alpha",
        kind: "blob",
        // Asking for foreign_layer under library/alpha
        digest: fix.foreign_layer.as_str(),
        policy_revision: fix.registry.policy_revision(),
        warm_root: None,
        grant: g,
        caller_principal: None,
        defeat_bypass_reachability: false,
        defeat_trust_caller_principal: false,
    };

    let err = describe_descriptor(&fix.socket_path, &req)
        .expect_err("foreign layer under non-permitted repo must fail");
    assert_eq!(err, DescribeRefusal::NotFound);
}

#[test]
fn warm_cache_revocation_takes_immediate_effect_and_refuses_caller() {
    let fix = TestFixture::new("revocation");
    let g = grant("g1", &["library/alpha"]);
    let req = DescribeRequest {
        repository: "library/alpha",
        kind: "blob",
        digest: fix.alpha_layer.as_str(),
        policy_revision: fix.registry.policy_revision(),
        warm_root: None,
        grant: g.clone(),
        caller_principal: None,
        defeat_bypass_reachability: false,
        defeat_trust_caller_principal: false,
    };

    // First request succeeds
    assert!(describe_descriptor(&fix.socket_path, &req).is_ok());

    // Revoke grant
    fix.registry.revoke_grant("g1");

    // Immediate next request with old revision or new revision is refused
    let req_revoked = DescribeRequest {
        policy_revision: fix.registry.policy_revision(),
        ..req
    };
    let err = describe_descriptor(&fix.socket_path, &req_revoked)
        .expect_err("revoked grant must be refused");
    assert_eq!(err, DescribeRefusal::GrantRevoked);
}

#[test]
fn corrupted_blob_is_refused_as_corrupt() {
    let fix = TestFixture::new("corrupt");
    let g = grant("g1", &["library/alpha"]);

    // Tamper with the blob in the store
    let blob_path = fix.store.path_of(&fix.alpha_layer);
    std::fs::write(&blob_path, b"tampered corrupt bytes").unwrap();

    let req = DescribeRequest {
        repository: "library/alpha",
        kind: "blob",
        digest: fix.alpha_layer.as_str(),
        policy_revision: fix.registry.policy_revision(),
        warm_root: None,
        grant: g,
        caller_principal: None,
        defeat_bypass_reachability: false,
        defeat_trust_caller_principal: false,
    };

    let err = describe_descriptor(&fix.socket_path, &req)
        .expect_err("tampered blob must fail content verification");
    assert_eq!(err, DescribeRefusal::Corrupt);
}

#[test]
fn stale_policy_revision_is_refused() {
    let fix = TestFixture::new("stale-rev");
    let g = grant("g1", &["library/alpha"]);

    let req = DescribeRequest {
        repository: "library/alpha",
        kind: "blob",
        digest: fix.alpha_layer.as_str(),
        // Stale revision
        policy_revision: 9999,
        warm_root: None,
        grant: g,
        caller_principal: None,
        defeat_bypass_reachability: false,
        defeat_trust_caller_principal: false,
    };

    let err = describe_descriptor(&fix.socket_path, &req)
        .expect_err("stale policy revision must be refused");
    assert_eq!(err, DescribeRefusal::StalePolicy { current: None });
}

#[test]
fn authority_unavailable_refuses_unless_valid_offline_authorization_applies() {
    let fix = TestFixture::new("authority");
    fix.registry.set_authority_available(false);

    // Grant without offline authorization
    let g_no_offline = grant("g_no_offline", &["library/alpha"]);
    let req = DescribeRequest {
        repository: "library/alpha",
        kind: "blob",
        digest: fix.alpha_layer.as_str(),
        policy_revision: fix.registry.policy_revision(),
        warm_root: None,
        grant: g_no_offline,
        caller_principal: None,
        defeat_bypass_reachability: false,
        defeat_trust_caller_principal: false,
    };

    let err = describe_descriptor(&fix.socket_path, &req)
        .expect_err("unavailable authority without offline authorization must be refused");
    assert_eq!(err, DescribeRefusal::AuthorityUnavailable);

    // Grant with valid unexpired offline authorization
    let mut g_offline = grant("g_offline", &["library/alpha"]);
    g_offline.offline_until = Some(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600,
    );
    let req_offline = DescribeRequest {
        grant: g_offline,
        ..req
    };

    let ok = describe_descriptor(&fix.socket_path, &req_offline)
        .expect("unexpired offline authorization must succeed while authority is down");
    assert_eq!(ok.digest, fix.alpha_layer.to_string());
}

#[test]
fn defeat_run_bypassing_reachability_allows_observing_foreign_digest() {
    let fix = TestFixture::new("defeat-reachability");
    let g = grant("g1", &["library/alpha"]);

    let req_normal = DescribeRequest {
        repository: "library/alpha",
        kind: "blob",
        digest: fix.foreign_layer.as_str(),
        policy_revision: fix.registry.policy_revision(),
        warm_root: None,
        grant: g.clone(),
        caller_principal: None,
        defeat_bypass_reachability: false,
        defeat_trust_caller_principal: false,
    };

    // Under normal enforcement: refused with NotFound
    let err = describe_descriptor(&fix.socket_path, &req_normal).unwrap_err();
    assert_eq!(err, DescribeRefusal::NotFound);

    // Defeat run: bypass repository reachability
    let req_defeat = DescribeRequest {
        defeat_bypass_reachability: true,
        ..req_normal
    };
    let observable = describe_descriptor(&fix.socket_path, &req_defeat)
        .expect("defeat run must allow observing the foreign digest");
    assert_eq!(observable.digest, fix.foreign_layer.to_string());
}

#[test]
fn defeat_run_trusting_caller_supplied_principal_allows_observing_foreign_cached_digest() {
    let fix = TestFixture::new("defeat-principal");
    let current_uid = unsafe { libc::getuid() };
    let foreign_uid = current_uid + 9999;

    let mut g_foreign = grant("g_foreign", &["library/alpha"]);
    // Grant is bound to a foreign principal
    g_foreign.principal = Some(format!("uid:{foreign_uid}"));

    // Normal secure request: caller cannot claim foreign principal
    let req_spoof_attempt = DescribeRequest {
        repository: "library/alpha",
        kind: "blob",
        digest: fix.alpha_layer.as_str(),
        policy_revision: fix.registry.policy_revision(),
        warm_root: None,
        grant: g_foreign.clone(),
        caller_principal: Some(format!("uid:{foreign_uid}")),
        defeat_bypass_reachability: false,
        defeat_trust_caller_principal: false,
    };

    let err = describe_descriptor(&fix.socket_path, &req_spoof_attempt)
        .expect_err("secure mode must refuse spoofed caller principal");
    assert_eq!(err, DescribeRefusal::PrincipalMismatch);

    // Defeat run: server trusts caller-supplied principal
    let req_defeat = DescribeRequest {
        defeat_trust_caller_principal: true,
        ..req_spoof_attempt
    };
    let observable = describe_descriptor(&fix.socket_path, &req_defeat)
        .expect("defeat run trusting caller principal allows observing the foreign grant digest");
    assert_eq!(observable.digest, fix.alpha_layer.to_string());
}
