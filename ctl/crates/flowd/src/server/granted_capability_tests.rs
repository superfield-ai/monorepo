//! Granted capabilities reach the sandbox config: a step whose capability
//! is granted gets its network, image, docker arg or nested-containers
//! setting applied. Split out of `tests.rs` to keep that file under the
//! navigation ceiling; the refusals these tests name are in `tests.rs`.

use super::tests::resolve_capability;
use super::*;
use crate::capability::ContainerCapability;

/// The `network` capability, granted to every step.
fn granted_network() -> Granted {
    let grants = vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::Network,
        step: String::new(),
        expires_at: None,
    }];
    resolve_capability("fetch", &["network".to_string()], &grants).unwrap()
}

/// A `NetworkGrant` naming `proxy` as its explicit bring-your-own proxy.
fn proxy_grant(proxy: &str) -> NetworkGrant {
    NetworkGrant {
        project: String::new(),
        step: String::new(),
        proxy: Some(proxy.to_string()),
        allow: vec!["index.crates.io".to_string()],
        ..Default::default()
    }
}

/// The value `cfg` sets for the env var `name`, reading the same
/// `-e NAME=value` pairs `apply_granted_capabilities` pushes. The *last*
/// one, because that is the one docker keeps when a name repeats.
fn env_value(cfg: &SandboxConfig, name: &str) -> Option<String> {
    let args = &cfg.docker_args;
    args.iter()
        .enumerate()
        .filter(|(i, a)| *a == "-e" && i + 1 < args.len())
        .filter_map(|(i, _)| args[i + 1].strip_prefix(&format!("{name}=")))
        .next_back()
        .map(String::from)
}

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
            "-e".to_string(),
            "NO_PROXY=127.0.0.1,localhost,::1".to_string(),
            "-e".to_string(),
            "no_proxy=127.0.0.1,localhost,::1".to_string(),
        ]
    );
}

/// `flowd-lane-proxy-sets-no-no-proxy`: the loopback exemption is the whole
/// point of the feature, so it is pinned on its own rather than only inside
/// the argv-shape assertion above — a step granted network must be able to
/// reach a server it started itself on `127.0.0.1` without the egress proxy
/// answering 403. Both spellings, because a proxy-honoring client may read
/// either one (bun's `fetch` reads the lowercase name).
#[test]
fn a_pushed_proxy_also_pushes_the_loopback_hosts_as_no_proxy_in_both_spellings() {
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        },
        &granted_network(),
        "forgectl-egress",
        Some(&proxy_grant("http://forgectl-egress-proxy:3128")),
        None,
    );
    for name in ["NO_PROXY", "no_proxy"] {
        let value =
            env_value(&cfg, name).unwrap_or_else(|| panic!("{name} in {:?}", cfg.docker_args));
        let hosts: Vec<&str> = value.split(',').collect();
        for host in ["127.0.0.1", "localhost", "::1"] {
            assert!(hosts.contains(&host), "{name}={value} is missing {host}");
        }
    }
}

/// The self-provisioned proxy (`default_proxy`, no explicit `proxy` on the
/// grant) is the production path, so it gets the loopback exemption too —
/// the push is keyed on a proxy having been set at all, not on where the
/// value came from.
#[test]
fn a_default_proxy_with_no_explicit_grant_proxy_also_pushes_no_proxy() {
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        },
        &granted_network(),
        "forgectl-egress",
        Some(&NetworkGrant {
            project: String::new(),
            step: String::new(),
            proxy: None,
            ..Default::default()
        }),
        Some("http://172.30.0.1:3128"),
    );
    assert_eq!(
        env_value(&cfg, "HTTP_PROXY").as_deref(),
        Some("http://172.30.0.1:3128")
    );
    assert_eq!(
        env_value(&cfg, "NO_PROXY").as_deref(),
        Some("127.0.0.1,localhost,::1")
    );
    assert_eq!(
        env_value(&cfg, "no_proxy").as_deref(),
        Some("127.0.0.1,localhost,::1")
    );
}

/// A step that already exempts a host of its own keeps it: the loopback
/// hosts are merged in, not substituted for the existing value. The
/// original value comes first, in the order it was given, and an already
/// listed loopback host is not repeated.
#[test]
fn an_existing_no_proxy_value_on_the_step_is_merged_rather_than_replaced() {
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            docker_args: vec![
                "-e".to_string(),
                "NO_PROXY=registry.internal,localhost".to_string(),
            ],
            ..Default::default()
        },
        &granted_network(),
        "forgectl-egress",
        Some(&proxy_grant("http://forgectl-egress-proxy:3128")),
        None,
    );
    assert_eq!(
        env_value(&cfg, "NO_PROXY").as_deref(),
        Some("registry.internal,localhost,127.0.0.1,::1")
    );
    assert_eq!(
        env_value(&cfg, "no_proxy").as_deref(),
        Some("registry.internal,localhost,127.0.0.1,::1")
    );
}

/// The same merge for a value an operator's `docker_arg` grant sets, in the
/// `--env=NAME=value` spelling and in the lowercase name — those args are
/// appended after the proxy env, so the merged push has to come after them
/// to be the value docker keeps.
#[test]
fn an_existing_no_proxy_value_on_the_grants_docker_args_is_merged_too() {
    let grants = vec![
        CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        },
        CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::DockerArg("--env=no_proxy=cache.internal".to_string()),
            step: String::new(),
            expires_at: None,
        },
    ];
    let granted = resolve_capability(
        "fetch",
        &["network".to_string(), "docker_arg".to_string()],
        &grants,
    )
    .unwrap();
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        },
        &granted,
        "forgectl-egress",
        Some(&proxy_grant("http://forgectl-egress-proxy:3128")),
        None,
    );
    assert_eq!(
        env_value(&cfg, "NO_PROXY").as_deref(),
        Some("cache.internal,127.0.0.1,localhost,::1")
    );
    let args = cfg.docker_args.join(" ");
    assert!(
        args.find("--env=no_proxy=cache.internal").unwrap()
            < args.find("no_proxy=cache.internal,127.0.0.1").unwrap(),
        "the merged value must come last: {args}"
    );
}

/// A name-only `-e NO_PROXY`, which forwards the host's value instead of
/// stating one, has nothing to merge — and must not be read as the empty
/// value, which would be an exemption list of nothing.
#[test]
fn a_name_only_no_proxy_forward_leaves_the_loopback_hosts_intact() {
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            docker_args: vec!["-e".to_string(), "NO_PROXY".to_string()],
            ..Default::default()
        },
        &granted_network(),
        "forgectl-egress",
        Some(&proxy_grant("http://forgectl-egress-proxy:3128")),
        None,
    );
    assert_eq!(
        env_value(&cfg, "NO_PROXY").as_deref(),
        Some("127.0.0.1,localhost,::1")
    );
}

/// The failure path of the push: no proxy value means no proxy env at all,
/// so there is nothing for a `NO_PROXY` to exempt and none is fabricated.
/// Pairs with
/// `a_granted_network_capability_with_no_network_grant_sets_the_egress_network_but_pushes_no_proxy_env`
/// below, which covers the same for a missing grant.
#[test]
fn a_network_grant_with_no_proxy_value_anywhere_pushes_no_no_proxy_either() {
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        },
        &granted_network(),
        "forgectl-egress",
        Some(&NetworkGrant {
            project: String::new(),
            step: String::new(),
            proxy: None,
            ..Default::default()
        }),
        None,
    );
    assert_eq!(cfg.network, "forgectl-egress");
    assert!(cfg.docker_args.is_empty(), "{:?}", cfg.docker_args);
}

/// A step that is *not* granted network gets no proxy env and so no
/// `NO_PROXY` either.
#[test]
fn a_step_without_the_network_capability_gets_no_no_proxy() {
    let grants = vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::Image("ci-deploy:latest".to_string()),
        step: String::new(),
        expires_at: None,
    }];
    let granted = resolve_capability("build", &["image".to_string()], &grants).unwrap();
    let cfg = apply_granted_capabilities(
        SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        },
        &granted,
        "forgectl-egress",
        Some(&proxy_grant("http://forgectl-egress-proxy:3128")),
        Some("http://172.30.0.1:3128"),
    );
    assert!(cfg.docker_args.is_empty(), "{:?}", cfg.docker_args);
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
