//! `ci-node-oci-registry`: a project's registry images against the node.

use super::tests::{base_request, node_grants, scratch_roots};
use super::*;

/// `ci-node-oci-registry`, defeat run 11 of the design: a project that lists
/// `ci.oci_registry.images` on a node with no `oci_registry:` section is
/// refused by name before anything runs.
#[test]
fn a_project_needing_registry_images_is_refused_on_a_node_without_a_registry() {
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
