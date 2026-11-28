//! `ci-node-oci-registry`: a project's registry images against the node.

use super::tests::{base_request, node_grants, scratch_roots};
use super::*;

/// `ci-node-oci-registry`, defeat run 11 of the design: a project that lists
/// `ci.oci_registry.images` on a node with no `oci_registry:` section is
/// refused by name before anything runs.
#[test]
fn a_project_needing_registry_images_is_refused_on_a_node_without_a_registry() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses a run without one before it reaches the check under test"
    );
    let request = base_request(
        "ci",
        vec![],
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            oci_images: vec!["postgres:16".to_string()],
            ..Default::default()
        }),
    );
    match resolve_run_step(
        request,
        &node_grants(vec![]),
        &scratch_roots("no-registry"),
        1000,
    ) {
        RunStepResponse::Refused { reason, .. } => {
            assert!(
                reason.contains("this node hosts no OCI registry"),
                "{reason}"
            );
            assert!(reason.contains("postgres:16"), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

/// `oci-fill-off-the-startup-path`: a node that pins the image but has not
/// finished stocking it refuses the run by name rather than serving a
/// partial image. Here the store holds the pinned manifest and not the
/// layer it names, as a fill still fetching leaves it.
#[test]
fn a_project_needing_an_image_not_yet_stocked_is_refused_by_name() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses a run without one before it reaches the check under test"
    );
    let roots = scratch_roots("unstocked");
    let store = forge_oci::Store::new(&crate::oci_registry::store_root(&roots.cache_root));
    let config = forge_oci::Digest::of(b"config");
    store.put_verified(&config, b"config").unwrap();
    let layer = forge_oci::Digest::of(b"layer, not fetched yet");
    let image = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                   "digest": config.as_str(), "size": 6},
        "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar",
                    "digest": layer.as_str(), "size": 22}],
    })
    .to_string();
    let pinned = forge_oci::Digest::of(image.as_bytes());
    store.put_verified(&pinned, image.as_bytes()).unwrap();
    let mut grants = node_grants(vec![]);
    grants.oci_registry = Some(crate::oci_registry::OciRegistryNodeConfig {
        images: [(
            "postgres:16".to_string(),
            format!("docker.io/library/postgres@{pinned}"),
        )]
        .into(),
        ..Default::default()
    });
    let request = base_request(
        "ci",
        vec![],
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            oci_images: vec!["postgres:16".to_string()],
            ..Default::default()
        }),
    );
    match resolve_run_step(request, &grants, &roots, 1000) {
        RunStepResponse::Refused { reason, .. } => {
            assert!(
                reason.contains("has not stocked postgres:16 yet"),
                "{reason}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}
