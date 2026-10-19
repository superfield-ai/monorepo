//! Granted capabilities reach the sandbox config: a step whose capability
//! is granted gets its network, image, docker arg or nested-containers
//! setting applied. Split out of `tests.rs` to keep that file under the
//! navigation ceiling; the refusals these tests name are in `tests.rs`.

use super::tests::resolve_capability;
use super::*;
use crate::capability::ContainerCapability;

#[test]
fn a_granted_network_capability_with_a_matching_network_grant_sets_the_egress_network_and_pushes_proxy_env(
) {
    let grants = vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::Network,
        step: String::new(),
        expires_at: None,
    }];
    let granted = resolve_capability("fetch", &["network".to_string()], &grants).unwrap();
    let network_grant = NetworkGrant {
        project: String::new(),
        step: String::new(),
        proxy: Some("http://forgectl-egress-proxy:3128".to_string()),
        allow: vec!["index.crates.io".to_string()],
        ..Default::default()
    };
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        },
        &granted,
        "forgectl-egress",
        Some(&network_grant),
        None,
    );
    assert_eq!(cfg.network, "forgectl-egress");
    assert_eq!(
        cfg.docker_args,
        vec![
            "-e".to_string(),
            "HTTP_PROXY=http://forgectl-egress-proxy:3128".to_string(),
            "-e".to_string(),
            "HTTPS_PROXY=http://forgectl-egress-proxy:3128".to_string(),
        ]
    );
}

/// Defensive: `resolve_run_step` never actually calls this function with
/// `network_grant: None` while `granted.network()` is true — it refuses
/// first, via `crate::network::resolve`, before this function is ever
/// reached (see `resolve_run_step`'s own doc comment). This pins what
/// happens if that contract were ever violated by a future refactor: the
/// egress network still gets set (the boolean gate still means
/// something), but no proxy env is fabricated out of nothing.
#[test]
fn a_granted_network_capability_with_no_network_grant_sets_the_egress_network_but_pushes_no_proxy_env(
) {
    let grants = vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::Network,
        step: String::new(),
        expires_at: None,
    }];
    let granted = resolve_capability("fetch", &["network".to_string()], &grants).unwrap();
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        },
        &granted,
        "forgectl-egress",
        None,
        None,
    );
    assert_eq!(cfg.network, "forgectl-egress");
    assert!(cfg.docker_args.is_empty(), "{:?}", cfg.docker_args);
}

#[test]
fn a_granted_image_capability_replaces_the_sandbox_image() {
    let grants = vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::Image("ci-deploy:latest".to_string()),
        step: "push-image".to_string(),
        expires_at: None,
    }];
    let granted = resolve_capability("push-image", &["image".to_string()], &grants).unwrap();
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        },
        &granted,
        "forgectl-egress",
        None,
        None,
    );
    assert_eq!(cfg.image, "ci-deploy:latest");
}

#[test]
fn a_granted_docker_arg_capability_is_appended() {
    let grants = vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::DockerArg("--ulimit=nofile=65536".to_string()),
        step: String::new(),
        expires_at: None,
    }];
    let granted = resolve_capability("build", &["docker_arg".to_string()], &grants).unwrap();
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            docker_args: vec!["--existing".to_string()],
            ..Default::default()
        },
        &granted,
        "forgectl-egress",
        None,
        None,
    );
    assert_eq!(
        cfg.docker_args,
        vec![
            "--existing".to_string(),
            "--ulimit=nofile=65536".to_string()
        ]
    );
}

#[test]
fn a_granted_nested_containers_capability_sets_the_sandbox_flag() {
    let grants = vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::NestedContainers,
        step: String::new(),
        expires_at: None,
    }];
    let granted = resolve_capability("build", &["nested_containers".to_string()], &grants).unwrap();
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        },
        &granted,
        "forgectl-egress",
        None,
        None,
    );
    assert!(cfg.nested_containers);
}
