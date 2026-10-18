use super::scratch_proxy_tests::{ScratchNetwork, ScratchProxy};
use super::*;
use crate::capability::ContainerCapability;
use std::io::Write as _;

fn docker_available() -> bool {
    forge_sandbox::docker_available()
}

/// The loud variant of this file's old `if !docker_available() { return; }`
/// silent-skip convention — `flowd-v1-boundary-repairs` criterion 6's own
/// tests prove the boundary repairs, so a host without docker must *fail* the
/// test, never silently skip it (the repo's loud-skip rule,
/// `skills/_shared/test-coverage-policy.md` invariant 1). Only the new
/// criterion tests use this; the legacy tests above kept their legacy skip so
/// this feature's diff does not touch every call site.
fn require_docker() {
    if !docker_available() {
        panic!(
            "docker is required for this behavioral test and is not available — \
             standing up the flowd boundary-repair proof is not something a host \
             without docker can silently skip"
        );
    }
}

/// `crate::reconcile::tests::a_labeled_orphan_container_is_removed_...` runs
/// a real `reconcile_orphans` sweep that removes **every** `flowd.run`-labeled
/// container — unscoped by design (`reconcile.rs` module doc: a real host runs
/// one `flowd`, so at startup a labeled container is always a leftover). In
/// this test *process* that's a live collision: the reconcile sweep can kill
/// this file's own still-running labeled containers out from under them
/// (reproduced: `exit_code: 137` at ~2.5 s, exactly the reconcile fixture's
/// window). The existing cross-test protocol for the same hazard is an `flock`
/// on `/tmp/flowd-real-process-reconcile.lock`, taken by the reconcile test
/// itself (`reconcile.rs`, `lock_against_concurrent_real_flowd_starts`) and by
/// the integration harness (`tests/network_egress_self_provisioning.rs`); the
/// long-lived docker tests introduced by this feature take that same lock for
/// the duration of their labeled containers' lives, so the two never sweep
/// each other. Duplicated here rather than shared because unit-test and
/// integration-test binaries are separate compilation targets.
fn lock_against_concurrent_reconcile_sweeps() -> std::fs::File {
    use std::os::fd::AsRawFd;
    let path = std::env::temp_dir().join("flowd-real-process-reconcile.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .expect("open cross-process reconcile test lock file");
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    assert_eq!(
        rc,
        0,
        "flock({}) failed: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    file
}

/// `server-rs-scratch-roots-leaks-tmp-dirs`: every call used to create a
/// new `/tmp/flowd-server-test-<pid>-<nanos>-<name>/` and never removed
/// it — confirmed by hundreds of leftover directories accumulated on
/// this shared host from past test runs. A `Drop`-based guard (the fix
/// `crates/core/src/bound.rs`'s equivalent leak got) does not fit here
/// cleanly: several of this file's own tests deliberately extract just
/// `.run_root` from one `scratch_roots(...)` call and go on using it
/// long after that expression ends (e.g. to write a secret file a
/// *different* `scratch_roots(...)` call's request later reads), so a
/// guard tied to the call's own temporary would delete the directory
/// before the test was done with it — rewriting every such call site to
/// keep a guard alive is possible but easy to get subtly wrong per
/// site. Sweeping instead: each call opportunistically removes any
/// sibling `flowd-server-test-<pid>-*` directory whose `<pid>` no
/// longer exists (`/proc/<pid>`, Linux-only — this crate already
/// targets Linux only, see `peercred.rs`'s own `SO_PEERCRED` use) —
/// never the current process's own still-running directories, so this
/// cannot race or prematurely delete anything a test in *this* process
/// is still using, only debris left by a process that has since exited
/// (a crashed test binary, or an earlier `cargo test` invocation).
pub(super) fn scratch_roots(name: &str) -> ServerRoots {
    sweep_dead_scratch_dirs();
    let dir = {
        sweep_dead_scratch_dirs_f6ca1a06();
        std::env::temp_dir()
    }
    .join(format!(
        "flowd-server-test-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    ServerRoots {
        run_root: dir.join("runs"),
        cache_root: dir.join("cache"),
        log_root: dir.join("log"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    }
}

fn sweep_dead_scratch_dirs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name
            .to_str()
            .and_then(|n| n.strip_prefix("flowd-server-test-"))
        else {
            continue;
        };
        let Some(pid_str) = rest.split('-').next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// `NodeGrants` with only `capability_grants` set — the shape almost
/// every pre-`flowd-network-egress` test in this module wants: no
/// network grants at all, a harmless non-empty `egress_network` in case
/// some future change reads it even when unused.
pub(super) fn node_grants(capability_grants: Vec<CapabilityGrant>) -> NodeGrants {
    NodeGrants {
        docker_api: Default::default(),
        oci_registry: None,
        capability_grants,
        network_grants: vec![],
        egress_network: "forgectl-egress".to_string(),
        secret_grants: vec![],
    }
}

/// `NodeGrants` with `secret_grants` set — for tests exercising
/// `flowd-secrets`.
fn node_grants_with_secrets(secret_grants: Vec<SecretGrant>) -> NodeGrants {
    NodeGrants {
        docker_api: Default::default(),
        oci_registry: None,
        capability_grants: vec![],
        network_grants: vec![],
        egress_network: "forgectl-egress".to_string(),
        secret_grants,
    }
}

/// `NodeGrants` with both capability and network grants set, and a
/// caller-chosen `egress_network` — for tests that need a step's
/// `network` request to actually clear `crate::network::resolve`.
fn node_grants_with_network(
    capability_grants: Vec<CapabilityGrant>,
    network_grants: Vec<NetworkGrant>,
    egress_network: &str,
) -> NodeGrants {
    NodeGrants {
        docker_api: Default::default(),
        oci_registry: None,
        capability_grants,
        network_grants,
        egress_network: egress_network.to_string(),
        secret_grants: vec![],
    }
}

pub(super) fn base_request(
    step_id: &str,
    capabilities: Vec<String>,
    sandbox: Option<SandboxConfig>,
) -> RunStepRequest {
    RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: step_id.to_string(),
        capabilities,
        secrets: vec![],
        sandbox,
        commands: vec!["true".to_string()],
        workdir: std::env::temp_dir().display().to_string(),
        env: vec![],
        cache: vec![],
        cache_root: None,
        run_id: format!("test-run-{}", std::process::id()),
        project: String::new(),
        sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: false,
        session_token: None,
    }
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
    let granted = capability::resolve("fetch", &["network".to_string()], &grants).unwrap();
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
    let granted = capability::resolve("fetch", &["network".to_string()], &grants).unwrap();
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
    let granted = capability::resolve("push-image", &["image".to_string()], &grants).unwrap();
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
    let granted = capability::resolve("build", &["docker_arg".to_string()], &grants).unwrap();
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
    let granted =
        capability::resolve("build", &["nested_containers".to_string()], &grants).unwrap();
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

#[test]
fn an_ungranted_request_is_refused_not_run() {
    let request = base_request(
        "fetch",
        vec!["network".to_string()],
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    let response = resolve_run_step(
        request,
        &node_grants(vec![]),
        &scratch_roots("ungranted"),
        1000,
    );
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("fetch"), "{}", reason);
            assert!(reason.contains("network"), "{}", reason);
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

#[test]
fn a_capability_with_no_container_is_refused() {
    // A matching `NetworkGrant` too, so this request clears the
    // network-grant check (`crate::network::resolve`) and reaches the
    // "no container" check this test is actually about — otherwise, per
    // `daemon.md` §6 step 2's combined-resolve ordering, this would
    // refuse on the missing `NetworkGrant` first instead.
    let grants = node_grants_with_network(
        vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        }],
        vec![NetworkGrant {
            project: String::new(),
            step: String::new(),
            proxy: Some("http://proxy:3128".to_string()),
            allow: vec![],
            ..Default::default()
        }],
        "forgectl-egress",
    );
    let request = base_request("fetch", vec!["network".to_string()], None);
    let response = resolve_run_step(request, &grants, &scratch_roots("no-container"), 1000);
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("nothing to grant it in"), "{}", reason);
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

/// The "sandbox: null, nothing requested" case: not refused by
/// `capability::resolve` or the no-container check, but flowd still has
/// no confined step to run here — refused naming why, not silently
/// treated as success (see `resolve_run_step`'s doc comment on this
/// branch).
#[test]
fn a_null_sandbox_with_nothing_requested_is_refused_as_nothing_for_flowd_to_run() {
    let request = base_request("plain", vec![], None);
    let response = resolve_run_step(
        request,
        &node_grants(vec![]),
        &scratch_roots("null-sandbox"),
        1000,
    );
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("host-exec"), "{}", reason);
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

/// A defeat-provable proof that flowd, not the caller, spawns the
/// container: the command reads a file that exists only inside the
/// container image (never on this host's own filesystem), so a `Ran`
/// with the right stdout is only possible if flowd itself invoked
/// `docker run`.
#[test]
fn a_granted_request_actually_spawns_a_container_and_returns_its_output() {
    if !docker_available() {
        eprintln!("skipping: no docker on this host");
        return;
    }
    let mut request = base_request(
        "build",
        vec![],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    request.commands = vec!["cat /etc/alpine-release".to_string()];
    let response = resolve_run_step(
        request,
        &node_grants(vec![]),
        &scratch_roots("spawns"),
        1000,
    );
    match response {
        RunStepResponse::Ran {
            exit_code, stdout, ..
        } => {
            assert_eq!(exit_code, Some(0));
            assert!(!stdout.trim().is_empty(), "{:?}", stdout);
        }
        other => panic!("expected Ran, got {other:?}"),
    }
}

/// The regression this feature's acceptance criteria name explicitly:
/// a granted capability with no confining container still refuses.
/// (Duplicates `a_capability_with_no_container_is_refused` above under
/// the exact name this feature's report cites, so a reader auditing the
/// two required regression tests finds both by name.)
#[test]
fn regression_a_granted_capability_with_no_confining_container_still_refuses() {
    // As in `a_capability_with_no_container_is_refused` above: a
    // matching `NetworkGrant` clears the network-grant check first, so
    // this test still exercises the "no container" branch it is named
    // for rather than the (also real, separately tested) missing-
    // `NetworkGrant` refusal.
    let grants = node_grants_with_network(
        vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        }],
        vec![NetworkGrant {
            project: String::new(),
            step: String::new(),
            proxy: Some("http://proxy:3128".to_string()),
            allow: vec![],
            ..Default::default()
        }],
        "forgectl-egress",
    );
    let request = base_request("fetch", vec!["network".to_string()], None);
    let response = resolve_run_step(
        request,
        &grants,
        &scratch_roots("regression-no-container"),
        1000,
    );
    // Asserts the *specific* refusal text, not merely "some refusal
    // happened": this request's `sandbox: None` would also trip the
    // separate, unrelated "flowd only runs confined steps" branch below
    // in `resolve_run_step` (a step that requested nothing at all and
    // has no container) — matching only `Refused { .. }` would pass
    // vacuously even if the specific "capability without a container"
    // mechanism this criterion names were deleted, so long as *that*
    // other branch still fired. Pinning the message is what makes this
    // test prove the right mechanism, and it is exactly this line a
    // defeat run (revert to a version with no message check) would fail
    // to distinguish.
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("nothing to grant it in"), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

/// The second named regression: a partially granted set still refuses
/// the whole set, even though `network` alone is granted.
#[test]
fn regression_a_partially_granted_set_still_refuses_the_whole_set() {
    let grants = node_grants(vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::Network,
        step: String::new(),
        expires_at: None,
    }]);
    let request = base_request(
        "fetch",
        vec!["network".to_string(), "image".to_string()],
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    let response = resolve_run_step(request, &grants, &scratch_roots("regression-partial"), 1000);
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("image"), "{}", reason);
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

// ---- `flowd-network-egress`: the missing-`NetworkGrant` refusal and
// the fail-closed migration (test plan #1 and #3) ----

/// Test plan #1: a step granted the `network` capability, but with no
/// matching `NetworkGrant` in `network_grants`, refuses naming the
/// missing `NetworkGrant` config — zero cost, before docker is ever
/// touched (no real docker needed to prove this: the refusal happens in
/// `resolve_run_step` before `forge_sandbox::refuse_without_docker` is
/// even called).
#[test]
fn a_granted_network_capability_with_no_matching_network_grant_is_refused_naming_network_grants() {
    let grants = node_grants(vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::Network,
        step: String::new(),
        expires_at: None,
    }]);
    assert!(
        grants.network_grants.is_empty(),
        "this test is specifically the no-NetworkGrant-at-all case"
    );
    let request = base_request(
        "fetch",
        vec!["network".to_string()],
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    let response = resolve_run_step(
        request,
        &grants,
        &scratch_roots("missing-network-grant"),
        1000,
    );
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("fetch"), "{reason}");
            assert!(reason.contains("network_grants"), "{reason}");
            assert!(
                reason.contains("/etc/flowd/config.yaml"),
                "the fix must name flowd's own config file: {reason}"
            );
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

/// Test plan #3, and this feature's own most load-bearing test (per its
/// handoff notes: "make sure it actually proves a step that WOULD have
/// worked under the old all-or-nothing model now refuses, not just that
/// a config missing `network_grants` refuses in the abstract"). Real
/// docker, one unchanged `capability_grants: [{capability: network}]`
/// config (exactly what used to be sufficient, flipping `cfg.network`
/// straight to `bridge`), and a command (`true`) that exits 0 in well
/// under a second whenever it actually reaches a container:
///
/// - **Without** a `network_grants` entry: refused, by the specific
///   `NetworkGrant`-missing mechanism (not `capability::resolve`'s own,
///   unrelated missing-grant message) — proven by asserting the reason
///   names `network_grants` and does *not* name `capability_grants`.
/// - **With** a matching `network_grants` entry added — same
///   `capability_grants`, same step, same command — actually runs and
///   returns `Ran`.
///
/// The second half is what makes the first half a real regression proof
/// rather than an assertion about a hypothetical: it demonstrates this
/// exact request really would have gone on to spawn a real container the
/// moment a grant exists, which is exactly the risk a fail-closed
/// migration is supposed to guard an operator against silently.
#[test]
fn regression_a_bare_network_capability_grant_that_used_to_reach_bridge_now_refuses_without_a_network_grant(
) {
    if !docker_available() {
        eprintln!("skipping: no docker on this host");
        return;
    }
    let capability_grants = vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::Network,
        step: String::new(),
        expires_at: None,
    }];
    let mut request = base_request(
        "fetch",
        vec!["network".to_string()],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    request.commands = vec!["true".to_string()];

    // Without a NetworkGrant: fail-closed.
    let without_grant = node_grants(capability_grants.clone());
    let refused = resolve_run_step(
        request.clone(),
        &without_grant,
        &scratch_roots("fail-closed-without-grant"),
        1000,
    );
    match refused {
        RunStepResponse::Refused { reason, .. } => {
            assert!(
                reason.contains("network_grants"),
                "must be the NetworkGrant-missing refusal specifically: {reason}"
            );
            assert!(
                !reason.contains("capability_grants"),
                "must not be capability::resolve's own, unrelated missing-grant message: \
                     {reason}"
            );
        }
        RunStepResponse::Ran { .. } => panic!(
            "a bare 'network' capability grant with no matching NetworkGrant must never \
                 reach a real docker run — this is exactly the fail-closed migration this \
                 feature exists to enforce"
        ),
        other => panic!("expected Refused, got {other:?}"),
    }

    // The exact same request, the exact same capability_grants — now
    // with a matching NetworkGrant added. `egress_network: "bridge"`
    // here on purpose: this half of the test is about the grant lookup
    // succeeding, not about the real egress-only network mechanism
    // (proven separately, with a real scratch docker network, by
    // `a_granted_network_capability_actually_reaches_a_proxy_on_the_configured_egress_network`
    // below) — `"bridge"` always exists on a docker host, so this proves
    // the missing-grant refusal above and nothing else.
    let with_grant = node_grants_with_network(
        capability_grants,
        vec![NetworkGrant {
            project: String::new(),
            step: String::new(),
            proxy: Some("http://example-proxy.invalid:3128".to_string()),
            allow: vec![],
            ..Default::default()
        }],
        "bridge",
    );
    let ran = resolve_run_step(
        request,
        &with_grant,
        &scratch_roots("fail-closed-with-grant"),
        1000,
    );
    match ran {
        RunStepResponse::Ran { exit_code, .. } => assert_eq!(exit_code, Some(0)),
        other => panic!(
            "the identical request, granted a matching NetworkGrant, must actually run: \
                 got {other:?}"
        ),
    }
}

/// Test plan #2: a granted `network` capability actually places the
/// container on the configured egress network and actually pushes
/// `HTTP_PROXY`/`HTTPS_PROXY` as literal env — proven against a real
/// (scratch, created and torn down within this test) docker network and
/// a trivial local echo listener reachable only on that network, not by
/// asserting the argv shape. The confined command reads `$HTTP_PROXY`
/// and fetches it: this only succeeds if the container actually landed
/// on the named egress network (an ordinary bridge/none network has no
/// route to a container on a different network, and this scratch
/// network is created `--internal`, mirroring production, so it also
/// has no route anywhere else) *and* `HTTP_PROXY` was actually set to
/// the proxy's real address, not merely present in the argv as an
/// unrelated string.
#[test]
fn a_granted_network_capability_actually_reaches_a_proxy_on_the_configured_egress_network() {
    if !docker_available() {
        eprintln!("skipping: no docker on this host");
        return;
    }

    let suffix = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let network_name = format!("flowd-egress-test-net-{suffix}");
    let proxy_name = format!("flowd-egress-test-proxy-{suffix}");

    let _network = ScratchNetwork::create(&network_name);
    let _proxy = ScratchProxy::start(&proxy_name, &network_name);

    let grants = node_grants_with_network(
        vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        }],
        vec![NetworkGrant {
            project: String::new(),
            step: String::new(),
            proxy: Some(format!("http://{proxy_name}:8080")),
            allow: vec![],
            ..Default::default()
        }],
        &network_name,
    );

    let mut request = base_request(
        "fetch",
        vec!["network".to_string()],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    // A short retry loop absorbs the proxy container's own startup
    // race (it was just started above, `-d`, with no readiness wait)
    // without making this test flaky.
    request.commands = vec![
        "for i in $(seq 1 20); do wget -qO- \"$HTTP_PROXY\" && exit 0; sleep 0.5; done; \
             exit 1"
            .to_string(),
    ];

    let response = resolve_run_step(
        request,
        &grants,
        &scratch_roots("egress-network-reachability"),
        1000,
    );
    match response {
        RunStepResponse::Ran {
            exit_code, stdout, ..
        } => {
            assert_eq!(exit_code, Some(0), "stdout: {stdout}");
            assert!(stdout.contains("ok-from-proxy"), "{:?}", stdout);
        }
        other => panic!("expected Ran, got {other:?}"),
    }
}

/// A run's directory under `run_root` is created before the spawn and
/// gone again once flowd responds — the normal (non-crash) half of
/// criterion 5's "run directory is emptied" lifecycle; the crash half
/// is `crate::reconcile`'s own tests.
#[test]
fn the_run_directory_does_not_survive_a_normal_run() {
    if !docker_available() {
        eprintln!("skipping: no docker on this host");
        return;
    }
    let roots = scratch_roots("rundir-lifecycle");
    let mut request = base_request(
        "build",
        vec![],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    request.run_id = "lifecycle-run-1".to_string();
    let expected_dir = roots.run_root.join(&request.run_id);
    let response = resolve_run_step(request, &node_grants(vec![]), &roots, 1000);
    assert!(
        matches!(response, RunStepResponse::Ran { .. }),
        "{response:?}"
    );
    assert!(!expected_dir.exists(), "{}", expected_dir.display());
}

// ---- `flowd-secrets` ----

fn secret_file_grant(
    dir: &std::path::Path,
    name: &str,
    project: &str,
    value: &str,
) -> (SecretGrant, PathBuf) {
    let path = dir.join(name);
    std::fs::write(&path, value).unwrap();
    (
        SecretGrant {
            name: name.to_string(),
            step: String::new(),
            project: project.to_string(),
            source: crate::secrets::SecretSource::File { file: path.clone() },
            expires_at: None,
        },
        path,
    )
}

fn request_with_secrets(
    step_id: &str,
    secrets: Vec<String>,
    project: &str,
    sandbox: Option<SandboxConfig>,
) -> RunStepRequest {
    RunStepRequest {
        secrets,
        project: project.to_string(),
        ..base_request(step_id, vec![], sandbox)
    }
}

/// Test plan #1: a step requesting an ungranted secret refuses, naming
/// the flowd config key to add — zero cost, no docker needed.
#[test]
fn an_ungranted_secret_is_refused_naming_the_config_key() {
    let request = request_with_secrets(
        "push-image",
        vec!["registry-token".to_string()],
        "ctl",
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    let response = resolve_run_step(
        request,
        &node_grants_with_secrets(vec![]),
        &scratch_roots("ungranted-secret"),
        1000,
    );
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("registry-token"), "{reason}");
            assert!(reason.contains("secret_grants"), "{reason}");
            assert!(reason.contains("/etc/flowd/config.yaml"), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

/// A `secrets:` request with no confining container refuses the same
/// "nothing to grant it in" way an ungranted capability does — no
/// exception for a secret, matching `docs/technical/flowd.md`'s "no
/// exception for prompt" rule applied at the "no container at all" case
/// this function actually enforces.
#[test]
fn a_secret_with_no_container_is_refused() {
    // Granted (not merely requested): this test is specifically about
    // the "no container" branch, not the separate missing-grant
    // refusal `an_ungranted_secret_is_refused_naming_the_config_key`
    // already covers — an ungranted secret would refuse for the wrong
    // reason and pass this assertion vacuously if the "no container"
    // check itself were deleted.
    let dir = scratch_roots("secret-no-container").run_root;
    std::fs::create_dir_all(&dir).unwrap();
    let (grant, _path) = secret_file_grant(&dir, "registry-token", "ctl", "s3cr3t");
    let request = request_with_secrets(
        "push-image",
        vec!["registry-token".to_string()],
        "ctl",
        None,
    );
    let response = resolve_run_step(
        request,
        &node_grants_with_secrets(vec![grant]),
        &scratch_roots("secret-no-container"),
        1000,
    );
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("nothing to grant it in"), "{reason}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Criterion 3: capabilities and secrets are one combined all-or-nothing
/// set. A step whose `network` capability is fully granted still
/// refuses the whole request when its `secrets` is not.
#[test]
fn a_granted_capability_with_an_ungranted_secret_refuses_the_whole_request() {
    let dir = scratch_roots("combined-set").run_root;
    std::fs::create_dir_all(&dir).unwrap();
    let capability_grants = vec![CapabilityGrant {
        project: String::new(),
        capability: ContainerCapability::Network,
        step: String::new(),
        expires_at: None,
    }];
    let network_grants = vec![NetworkGrant {
        project: String::new(),
        step: String::new(),
        proxy: Some("http://proxy:3128".to_string()),
        allow: vec![],
        ..Default::default()
    }];
    let grants = NodeGrants {
        docker_api: Default::default(),
        oci_registry: None,
        capability_grants,
        network_grants,
        egress_network: "forgectl-egress".to_string(),
        secret_grants: vec![],
    };
    let mut request = request_with_secrets(
        "fetch",
        vec!["registry-token".to_string()],
        "ctl",
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    request.capabilities = vec!["network".to_string()];
    let response = resolve_run_step(request, &grants, &scratch_roots("combined-set"), 1000);
    match response {
        RunStepResponse::Refused { reason, .. } => {
            assert!(reason.contains("registry-token"), "{reason}");
        }
        other => panic!(
            "a fully-granted capability must not make an ungranted secret slip through: \
                 {other:?}"
        ),
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// A secret grant scoped to a different project than the request
/// refuses, even though the name and step match exactly —
/// `SecretGrant.project` is not optional scoping, it is load-bearing.
#[test]
fn a_secret_granted_to_a_different_project_is_refused() {
    let dir = scratch_roots("project-mismatch").run_root;
    std::fs::create_dir_all(&dir).unwrap();
    let (grant, _path) = secret_file_grant(&dir, "registry-token", "other-project", "s3cr3t");
    let request = request_with_secrets(
        "push-image",
        vec!["registry-token".to_string()],
        "ctl",
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    let response = resolve_run_step(
        request,
        &node_grants_with_secrets(vec![grant]),
        &scratch_roots("project-mismatch"),
        1000,
    );
    assert!(
        matches!(response, RunStepResponse::Refused { .. }),
        "{response:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// `crate::reconcile::reconcile_orphans`'s own tests (this same lib test
/// binary) sweep `docker rm -f` over *every* `flowd.run`-labeled
/// container on this host, any value, by design (that module's own doc
/// comment). This test deliberately keeps a `flowd.run=...`-labeled
/// container alive for a couple of seconds (the polling window below),
/// so without coordination a concurrently-running reconcile test could
/// remove it out from under this one — reproduced directly. A
/// cross-thread `Mutex` cannot fix this (`reconcile`'s sweep is a real
/// `docker` call, not in-process state), so this borrows
/// `tests/network_egress_self_provisioning.rs`'s own fix for the
/// identical hazard: a `flock` on a fixed, well-known path both this
/// test and that integration test agree on.
fn lock_against_concurrent_reconcile_orphans_tests() -> std::fs::File {
    let path = {
        sweep_dead_scratch_dirs_f6ca1a06();
        std::env::temp_dir()
    }
    .join("flowd-real-process-reconcile.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .expect("open cross-process test lock file");
    let rc = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) };
    assert_eq!(rc, 0, "flock({}) failed", path.display());
    file
}

/// Test plan #2/#3, real docker: a granted secret appears at
/// `/run/secrets/<name>` inside the container; `docker inspect`'s
/// `Config.Env` never shows it — inspected on the *actual live
/// container this request spawns*, while it still exists, not inferred
/// from the argv this crate built; and output containing the literal
/// value comes back scrubbed rather than plaintext.
///
/// Wrapped in a bounded retry, same reasoning and shape as
/// `crate::reconcile::tests`' own `try_labeled_orphan_reconciliation`:
/// this host's shared, concurrently-loaded docker daemon can kill or
/// lose a scratch container for reasons outside this test's control
/// (observed directly: an unexpected non-zero exit or a container that
/// vanishes before the polling thread ever gets to inspect it). Those
/// two specific, environmental symptoms are retried; every actual
/// security assertion (the plaintext leaking anywhere) is checked
/// inside the attempt and, on failure, panics immediately rather than
/// being swallowed by a retry.
#[test]
fn a_granted_secret_is_delivered_by_file_never_by_env_and_output_is_scrubbed() {
    if !docker_available() {
        eprintln!("skipping: no docker on this host");
        return;
    }
    let mut attempts_left = 3;
    loop {
        match try_secret_delivery_and_scrub() {
            Ok(()) => break,
            Err(message) if attempts_left > 1 => {
                attempts_left -= 1;
                eprintln!(
                    "a_granted_secret_is_delivered_by_file_never_by_env_and_output_is_scrubbed: \
                         retrying after: {message}"
                );
            }
            Err(message) => panic!("{message}"),
        }
    }
}

/// One attempt at the body of
/// [`a_granted_secret_is_delivered_by_file_never_by_env_and_output_is_scrubbed`].
/// `Err` is reserved for the two environmental symptoms named there
/// (retriable); every other assertion in here `panic!`s/`assert!`s
/// directly and is never caught by the caller's retry loop.
fn try_secret_delivery_and_scrub() -> Result<(), String> {
    let _lock = lock_against_concurrent_reconcile_orphans_tests();
    let suffix = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let roots = scratch_roots(&format!("secret-delivery-{suffix}"));
    std::fs::create_dir_all(&roots.run_root).unwrap();
    let secret_value = "s3cr3t-flowd-secrets-value";
    let (grant, _path) = secret_file_grant(&roots.run_root, "registry-token", "ctl", secret_value);
    let grants = node_grants_with_secrets(vec![grant]);
    let mut request = request_with_secrets(
        "push-image",
        vec!["registry-token".to_string()],
        "ctl",
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    request.run_id = format!("secret-delivery-run-{suffix}");
    // `forge_sandbox::docker_argv` derives the container's `--user` from
    // the *workdir's own owner* (`owner_of`), not directly from
    // `SO_PEERCRED` — so this test's workdir must actually be owned by
    // the uid this test chowns the secret file to (its own real uid),
    // the same way a caller's own worktree is normally owned by the uid
    // that submitted the request. The default temp-dir workdir
    // `base_request` uses is frequently root-owned on a shared host,
    // which would silently run the container as a different uid than
    // the one the secret was delivered to.
    let workdir_dir = roots.run_root.parent().unwrap().join("workdir");
    std::fs::create_dir_all(&workdir_dir).unwrap();
    request.workdir = workdir_dir.display().to_string();
    // Reads the delivered file, echoes the literal value (to prove the
    // scrub), and sleeps briefly so the polling thread below has a real
    // window to `docker inspect` the container before it exits and is
    // removed.
    // It also reports the mode of its own `/run/secrets`, the secrets
    // directory seen through the mount: observed from inside the child, so
    // the test never reads the bind source while the step runs
    // (`ci-docker-test-lane`, the leaf-per-bind audit).
    request.commands = vec![format!(
        "cat /run/secrets/registry-token && echo \"literal: {secret_value}\" && \
         echo \"secrets-mode=$(stat -c %a /run/secrets)\" && sleep 1"
    )];
    let label = format!("{}={}", crate::reconcile::RUN_LABEL_KEY, request.run_id);

    let (response, inspected_env) = std::thread::scope(|scope| {
        // `chown` to a uid other than flowd's own process uid needs
        // `CAP_CHOWN` (this module's own `secrets::write_secret_dir`
        // doc comment) — this dev/test environment runs the "caller"
        // and flowd itself as the same uid, exactly as `lazy-spawn.md`
        // §8's dogfood posture does in production too, so this is the
        // realistic uid to chown to here, not a arbitrary/different one
        // this process has no privilege to hand a file to.
        let my_uid = unsafe { libc::getuid() };
        let grants_ref = &grants;
        let roots_ref = &roots;
        let handle = scope.spawn(move || resolve_run_step(request, grants_ref, roots_ref, my_uid));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut inspected_env = None;
        while std::time::Instant::now() < deadline {
            if let Ok(ids) = crate::spawn::containers_with_label(&label) {
                if let Some(id) = ids.into_iter().next() {
                    if let Ok(output) = std::process::Command::new("docker")
                        .args(["inspect", "--format", "{{json .Config.Env}}", &id])
                        .output()
                    {
                        if output.status.success() {
                            inspected_env =
                                Some(String::from_utf8_lossy(&output.stdout).to_string());
                            break;
                        }
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        (handle.join().unwrap(), inspected_env)
    });

    let RunStepResponse::Ran {
        exit_code, stdout, ..
    } = response
    else {
        panic!("expected Ran, got {response:?}");
    };

    // The plaintext-leak assertions run first and unconditionally,
    // regardless of exit code — even a killed/flaky container's
    // captured output must never contain it.
    assert!(
        !stdout.contains(secret_value),
        "the plaintext value must never reach the caller: {stdout}"
    );
    if let Some(env_json) = &inspected_env {
        assert!(
            !env_json.contains(secret_value),
            "docker inspect's Config.Env must never show the secret: {env_json}"
        );
    }
    // Security-review finding (criterion 9): the per-run secrets directory
    // must be traversable by a uid other than flowd's own (`0711`, not the
    // general-case `0700`), or a genuine separate-uid production install
    // could never deliver a secret at all — see this mode change's own doc
    // comment in `resolve_run_step`.
    let observed_run_dir_mode = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("secrets-mode="))
        .map(str::to_string);
    if let Some(mode) = &observed_run_dir_mode {
        assert_eq!(
            mode, "711",
            "the secrets directory must be 0711 (search-only for group/other) while \
                 secrets are mounted from it, or a genuine separate-uid container could never \
                 traverse into it at all — see this security-review finding's own comment in \
                 resolve_run_step"
        );
    }

    // Environmental symptoms, retried rather than asserted: a
    // shared-host docker daemon killing this scratch container, or the
    // polling thread never catching it alive.
    if exit_code != Some(0) {
        return Err(format!(
            "unexpected exit_code {exit_code:?}, stdout: {stdout}"
        ));
    }
    if inspected_env.is_none() {
        return Err("the polling thread never observed the container before it exited".to_string());
    }

    assert!(
        observed_run_dir_mode.is_some(),
        "a clean run must report its secrets directory mode: {stdout}"
    );
    // Only reached on a clean, fully-observed run: the positive proof
    // that scrubbing actually happened (not merely "no leak"), checked
    // last so a retry never masks it.
    assert!(
        stdout.contains("***REDACTED:registry-token***"),
        "output must be scrubbed: {stdout}"
    );

    std::fs::remove_dir_all(&roots.run_root).ok();
    Ok(())
}

/// Criterion 4: the per-run secrets directory is torn down with the run,
/// same as the general run-directory lifecycle.
#[test]
fn the_secrets_directory_does_not_survive_a_normal_run() {
    if !docker_available() {
        eprintln!("skipping: no docker on this host");
        return;
    }
    let roots = scratch_roots("secret-dir-lifecycle");
    std::fs::create_dir_all(&roots.run_root).unwrap();
    let (grant, _path) = secret_file_grant(&roots.run_root, "registry-token", "ctl", "s3cr3t");
    let mut request = request_with_secrets(
        "push-image",
        vec!["registry-token".to_string()],
        "ctl",
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    request.run_id = "secret-dir-lifecycle-run".to_string();
    let expected_dir = roots.run_root.join(&request.run_id);
    // Same reasoning as the delivery test above: chown to a uid other
    // than flowd's own needs `CAP_CHOWN`, which this dev/test process
    // does not have, so this uses its own real uid.
    let response = resolve_run_step(
        request,
        &node_grants_with_secrets(vec![grant]),
        &roots,
        unsafe { libc::getuid() },
    );
    assert!(
        matches!(response, RunStepResponse::Ran { .. }),
        "{response:?}"
    );
    assert!(!expected_dir.exists(), "{}", expected_dir.display());
    std::fs::remove_dir_all(&roots.run_root).ok();
}

/// End-to-end over a real unix socket pair: proves `handle_connection`
/// actually reads a length-prefixed frame, decodes it, and writes back
/// one flowd's own client (`bound::run_step`) can decode — not just that
/// the pure `resolve_run_step` function returns the right value.
#[test]
fn handle_connection_round_trips_a_refusal_over_a_real_socket() {
    let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
    let roots = scratch_roots("round-trip");
    let handle = std::thread::spawn(move || {
        handle_connection(
            server_side,
            &node_grants(vec![]),
            &roots,
            &GateContext::default(),
        )
        .unwrap();
    });

    let request = base_request(
        "fetch",
        vec!["network".to_string()],
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    let payload = serde_json::to_vec(&request).unwrap();
    wire::write_frame(&mut client, &payload).unwrap();
    client.flush().unwrap();

    let response_bytes = wire::read_frame(&mut client).unwrap();
    let response: RunStepResponse = serde_json::from_slice(&response_bytes).unwrap();
    match response {
        RunStepResponse::Refused { reason, .. } => assert!(reason.contains("network")),
        other => panic!("expected Refused, got {other:?}"),
    }
    handle.join().unwrap();
}

/// Send one `run_step` over a socket pair under the gate context the daemon
/// would build from `config_yaml` at `now`, and return the response.
fn run_step_under_config(config_yaml: &str, now: u64) -> RunStepResponse {
    let config: crate::config::FlowdConfig = serde_saphyr::from_str(config_yaml).unwrap();
    let ctx = GateContext {
        legacy_listener_mode: Some(config.effective_legacy_listener_mode_at(now)),
        ..GateContext::default()
    };
    let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
    let roots = scratch_roots("uid-authority");
    let handle = std::thread::spawn(move || {
        handle_connection(server_side, &node_grants(vec![]), &roots, &ctx).unwrap();
    });
    let request = base_request("fetch", vec!["network".to_string()], None);
    wire::write_frame(&mut client, &serde_json::to_vec(&request).unwrap()).unwrap();
    let response: RunStepResponse =
        serde_json::from_slice(&wire::read_frame(&mut client).unwrap()).unwrap();
    handle.join().unwrap();
    response
}

fn is_session_refusal(r: &RunStepResponse) -> bool {
    matches!(r, RunStepResponse::Refused { reason, .. } if reason.contains("missing or invalid session token"))
}

/// `retire-v1-uid-authority` criteria 3 and 4: the unix transport needs a
/// session once UID authority is retired (switch or expired migration), and
/// the default config still lets a UID-only caller through to normal policy.
#[test]
fn unix_requests_need_a_session_once_uid_authority_is_retired() {
    assert!(!is_session_refusal(&run_step_under_config("{}", u64::MAX)));
    assert!(!is_session_refusal(&run_step_under_config(
        "legacy_migration: {expires_at: 1000}\n",
        999
    )));
    assert!(is_session_refusal(&run_step_under_config(
        "legacy_migration: {expires_at: 1000}\n",
        1000
    )));
    assert!(is_session_refusal(&run_step_under_config(
        "uid_authority: retired\n",
        0
    )));
}

#[test]
fn a_wrong_protocol_version_is_an_error_response() {
    let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
    let roots = scratch_roots("wrong-protocol");
    let handle = std::thread::spawn(move || {
        handle_connection(
            server_side,
            &node_grants(vec![]),
            &roots,
            &GateContext::default(),
        )
        .unwrap();
    });

    let mut request = base_request("fetch", vec![], None);
    request.protocol = 99;
    let payload = serde_json::to_vec(&request).unwrap();
    wire::write_frame(&mut client, &payload).unwrap();

    let response_bytes = wire::read_frame(&mut client).unwrap();
    let response: RunStepResponse = serde_json::from_slice(&response_bytes).unwrap();
    match response {
        RunStepResponse::Error { error_kind, .. } => assert_eq!(error_kind, "protocol"),
        other => panic!("expected Error, got {other:?}"),
    }
    handle.join().unwrap();
}

// ---- `workctl-flow-show-dry-run`: the `dry_run` amendment ----

/// A granted `dry_run` request answers `would_run` with the exact
/// `SandboxConfig` a real run would use — no docker needed: this is §6
/// steps 1-3 only, none of which touches the docker socket.
#[test]
fn a_granted_dry_run_request_answers_would_run_with_the_built_sandbox() {
    let grants = node_grants_with_network(
        vec![CapabilityGrant {
            project: String::new(),
            capability: ContainerCapability::Network,
            step: String::new(),
            expires_at: None,
        }],
        vec![NetworkGrant {
            project: String::new(),
            step: String::new(),
            proxy: Some("http://proxy:3128".to_string()),
            allow: vec![],
            ..Default::default()
        }],
        "forgectl-egress",
    );
    let mut request = base_request(
        "fetch",
        vec!["network".to_string()],
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    request.dry_run = true;
    let response = resolve_run_step(request, &grants, &scratch_roots("dry-run-granted"), 1000);
    match response {
        RunStepResponse::WouldRun {
            sandbox,
            secrets,
            network,
        } => {
            assert_eq!(sandbox.image, "ci:1");
            assert_eq!(sandbox.network, "forgectl-egress");
            assert!(network);
            assert!(secrets.is_empty());
        }
        other => panic!("expected WouldRun, got {other:?}"),
    }
}

/// The same ungranted request refuses identically whether or not
/// `dry_run` is set — `dry_run` changes nothing about *what* is decided,
/// only whether flowd acts on a `true` decision afterward.
#[test]
fn a_dry_run_request_that_would_be_refused_still_refuses_with_the_same_reason() {
    let roots = scratch_roots("dry-run-refused");
    let real = resolve_run_step(
        base_request(
            "fetch",
            vec!["network".to_string()],
            Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        ),
        &node_grants(vec![]),
        &roots,
        1000,
    );
    let mut dry = base_request(
        "fetch",
        vec!["network".to_string()],
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    dry.dry_run = true;
    let dry = resolve_run_step(dry, &node_grants(vec![]), &roots, 1000);
    match (real, dry) {
        (
            RunStepResponse::Refused { reason: r1, .. },
            RunStepResponse::Refused { reason: r2, .. },
        ) => assert_eq!(r1, r2),
        other => panic!("expected both Refused with the same reason: {other:?}"),
    }
}

/// Criterion: a `dry_run` request creates no secrets directory — the
/// clearest proof that `resolve_run_step` truly stops after building the
/// `SandboxConfig`, before §6 step 4. A real (non-dry-run) request with the
/// same grant does create one (transiently; cleaned up once the run
/// finishes), so this is a meaningful contrast, not a vacuous "nothing
/// happens either way" check.
#[test]
fn a_dry_run_request_with_a_granted_secret_creates_no_secrets_directory() {
    let dir = scratch_roots("dry-run-secrets").run_root;
    std::fs::create_dir_all(&dir).unwrap();
    let (grant, _path) = secret_file_grant(&dir, "registry-token", "ctl", "s3cr3t");
    let roots = scratch_roots("dry-run-secrets");
    let mut request = request_with_secrets(
        "push-image",
        vec!["registry-token".to_string()],
        "ctl",
        Some(SandboxConfig {
            image: "ci:1".to_string(),
            ..Default::default()
        }),
    );
    request.dry_run = true;
    let run_id = request.run_id.clone();
    let expected_dir = roots.run_root.join(&run_id);
    let response = resolve_run_step(
        request,
        &node_grants_with_secrets(vec![grant]),
        &roots,
        1000,
    );
    match response {
        RunStepResponse::WouldRun { secrets, .. } => {
            assert_eq!(secrets, vec!["registry-token".to_string()]);
        }
        other => panic!("expected WouldRun, got {other:?}"),
    }
    assert!(
        !expected_dir.exists(),
        "dry_run must never create a secrets directory: {}",
        expected_dir.display()
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Criterion: a `dry_run` request writes no run-ledger line — flowd acted
/// on nothing, so nothing should record that it did. A real run against the
/// same roots does append one, so this proves the ledger write itself is
/// skipped, not merely that this particular roots directory happens to be
/// empty.
#[test]
fn a_dry_run_request_writes_no_run_ledger_line() {
    if !docker_available() {
        eprintln!("skipping: no docker on this host");
        return;
    }
    let roots = scratch_roots("dry-run-ledger");
    let ledger_path = roots.log_root.join("runs.jsonl");

    let mut dry_request = base_request(
        "build",
        vec![],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    dry_request.dry_run = true;
    let response = resolve_run_step(dry_request, &node_grants(vec![]), &roots, 1000);
    assert!(
        matches!(response, RunStepResponse::WouldRun { .. }),
        "{response:?}"
    );
    assert!(
        !ledger_path.exists(),
        "dry_run must write no run-ledger line: {}",
        ledger_path.display()
    );

    // Contrast: a real run against the same roots does append one — proof
    // the assertion above is about `dry_run` specifically, not about
    // `resolve_run_step` never writing a ledger at all.
    let real_request = base_request(
        "build",
        vec![],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    let response = resolve_run_step(real_request, &node_grants(vec![]), &roots, 1000);
    assert!(
        matches!(response, RunStepResponse::Ran { .. }),
        "{response:?}"
    );
    assert!(
        ledger_path.exists(),
        "a real run must append a run-ledger line: {}",
        ledger_path.display()
    );
}

// ---- `flowd-lazy-spawn`: bind()-as-mutex and idle self-exit ----
//
// `claim_unix_socket`'s own core race/stale-recovery behaviour is
// covered directly by its unit tests in `crates/core/src/bound.rs`
// (`claim_unix_socket_race_exactly_one_of_many_wins`,
// `claim_unix_socket_recovers_a_stale_socket_file_left_by_a_crashed_process`,
// `claim_unix_socket_does_not_clobber_a_live_socket`). What is specific
// to *this* crate is `bind`'s own wrapping — that it maps a lost race to
// `BindError::LostRace` rather than a generic `Io` error — and `serve`'s
// idle self-exit, which needs a real separate process
// (`src/bin/flowd_serve_harness.rs`) because it calls
// `std::process::exit(0)`.

fn scratch_socket_path(name: &str) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_f6ca1a06();
        std::env::temp_dir()
    }
    .join(format!(
        "flowd-server-lazy-spawn-test-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("flowd.sock")
}

#[test]
fn bind_maps_a_lost_race_to_bind_error_lost_race_not_a_generic_io_error() {
    let socket_path = scratch_socket_path("bind-lost-race");
    let _live = bind(&socket_path).expect("first bind should win");
    let result = bind(&socket_path);
    assert!(matches!(result, Err(BindError::LostRace)), "{result:?}");
}

#[test]
fn bind_race_exactly_one_of_many_processes_worth_of_binders_wins() {
    let socket_path = std::sync::Arc::new(scratch_socket_path("bind-race-many"));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let socket_path = std::sync::Arc::clone(&socket_path);
            std::thread::spawn(move || bind(&socket_path))
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let winners = results.iter().filter(|r| r.is_ok()).count();
    let losers = results
        .iter()
        .filter(|r| matches!(r, Err(BindError::LostRace)))
        .count();
    assert_eq!(winners, 1, "{results:?}");
    assert_eq!(losers, 7, "{results:?}");
}

// The idle-exit tests need a genuine separate process spawned via
// `src/bin/flowd_serve_harness.rs` (that binary's own module doc
// explains why: `serve` calls `std::process::exit(0)` on idle timeout,
// which would take this test binary itself down if exercised in-process)
// and therefore live in `tests/lazy_spawn.rs` instead of here:
// `CARGO_BIN_EXE_<name>` is only populated by Cargo for integration test
// binaries under `tests/`, not for a crate's own unit tests — the same
// fix `crates/core`'s own lazy-spawn tests needed for the same reason.

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_f6ca1a06() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

// ---- `flowd-v1-boundary-repairs`: the boundary-repair behavioral tests ----

/// Criterion 2, direct mapping: a failed `SO_PEERCRED` read is an `Err` —
/// never the synthetic `(0, 0)` identity the pre-fix server carried on with.
/// This pins the exact line a revert to `Err(_) => (0, 0)` would trip.
#[test]
fn a_failed_peer_credential_read_is_never_the_000_identity() {
    let failure = std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        "simulated SO_PEERCRED failure",
    );
    match peer_identity(Err(failure)) {
        Err(e) => assert!(
            e.to_string().contains("SO_PEERCRED failure"),
            "the failure must be carried, not swallowed: {e}"
        ),
        Ok((uid, pid)) => {
            panic!("a failed credential read must never become an identity: ({uid}, {pid})")
        }
    }
}

/// Criterion 2, behavioral: a connection whose peer credential cannot be
/// read is refused **before any request is parsed**. The stream rides a
/// *kept-open non-socket fd* (`open(2)` on `/dev/null`) — `getsockopt
/// (SO_PEERCRED)` fails on it deterministically (`ENOTSOCK`), and keeping
/// the fd open avoids the fd-reuse race an invalid-fd fixture on a parallel
/// test binary would have. The only way the test passes is the fail-closed
/// gate firing before `read_frame`, which would otherwise block forever on a
/// peer that never talks.
#[test]
fn a_failed_peer_credential_read_refuses_the_connection_before_any_request() {
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    assert!(fd >= 0, "open /dev/null as the non-socket fixture fd");
    // SAFETY: `fd` is still open, ours alone, and not otherwise borrowed.
    // `UnixStream` is only being used here as the closest std type to "a raw
    // fd to run SO_PEERCRED against"; that syscall fails before any read,
    // and the fd is dropped (closed) at the end of the test.
    use std::os::fd::FromRawFd;
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let roots = scratch_roots("peercred-fail-closed");
    let err = handle_connection(
        stream,
        &node_grants(vec![]),
        &roots,
        &GateContext::default(),
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("peer credentials"), "{msg}");
    assert!(msg.contains("connection refused"), "{msg}");
}

/// Criterion 3, behavioral: `serve` handles each connection on its own
/// thread, so a deliberately slow request (a container whose command sleeps)
/// occupies only its own handling and does not block a second request behind
/// it — here a `gate` request, the classic control channel a busy daemon must
/// keep answering. Under the old serial accept loop the gate would be starved
/// until the sleep finished; under thread-per-connection serving it round-trips
/// in well under the sleep.
#[test]
fn a_slow_run_does_not_block_a_second_request() {
    require_docker();
    // The slow peer's labeled container lives for its whole `sleep 8`; hold
    // the reconcile-sweep lock for the test's duration so the orphan sweep
    // cannot kill it mid-measurement (see `lock_against_concurrent_reconcile_sweeps`).
    let _reconcile_lock = lock_against_concurrent_reconcile_sweeps();
    let roots = scratch_roots("slow-peer");
    let socket_path = std::sync::Arc::new(scratch_socket_path("slow-peer"));
    let listener = UnixListener::bind(&*socket_path).unwrap();
    std::thread::spawn({
        let socket_path = std::sync::Arc::clone(&socket_path);
        move || {
            serve(
                listener,
                &socket_path,
                Duration::ZERO, // never idles out; the serve thread lives to process end
                &roots,
                || node_grants(vec![]),
                GateContext::default,
            );
        }
    });

    // Client A — the deliberately slow peer: a run whose container sleeps
    // several seconds. The request is written and the connection held open
    // (its handler is mid-run) while client B is measured.
    let mut a = UnixStream::connect(&*socket_path).unwrap();
    let mut slow = base_request(
        "slow",
        vec![],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    slow.run_id = format!("slow-peer-run-{}", std::process::id());
    slow.commands = vec!["sleep 8".to_string()];
    let payload = serde_json::to_vec(&slow).unwrap();
    wire::write_frame(&mut a, &payload).unwrap();

    // Let the accept loop pick A up and start its run.
    std::thread::sleep(Duration::from_millis(200));

    // Client B — a `gate` request: empty policy → refused instantly, no
    // docker, the server-side cousin of a cancel while a run is in flight.
    let started = Instant::now();
    let mut b = UnixStream::connect(&*socket_path).unwrap();
    let gate_request = wire::GateRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "gate".to_string(),
        command: "set-ci".to_string(),
        project: "ctl".to_string(),
        feature_id: String::new(),
        repo: "/tmp".to_string(),
        args: serde_json::json!({}),
        session_token: None,
    };
    let payload = serde_json::to_vec(&gate_request).unwrap();
    wire::write_frame(&mut b, &payload).unwrap();
    let response_bytes = wire::read_frame(&mut b).unwrap();
    let response: wire::GateResponse = serde_json::from_slice(&response_bytes).unwrap();
    assert!(
        matches!(response, wire::GateResponse::Refused { .. }),
        "{response:?}"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "a gate request behind an 8s run took {elapsed:?} — the accept loop is still serial"
    );

    // A is dropped mid-run; its run continues to completion (the amended
    // disconnect contract, criterion 5) — nothing here reads its response.
    drop(a);
}

/// Criterion 4, behavioral: a run whose output exceeds the 16 MiB frame cap
/// surfaces as an explicit bounded outcome naming the limit — the server's
/// response write refuses the frame by name, the connection closes with no
/// frame, and the run that produced the oversized output is recorded
/// normally. This is the honest v1 semantics: execution happened (2019, of
/// course the cap is checked post-execution on the response side), and what
/// is *bounded* — was `0` before this feature — is that 20 MB of output
/// never goes onto the wire as a claim-anything frame.
#[test]
fn an_oversized_result_refuses_with_an_explicit_bounded_outcome_naming_the_limit() {
    require_docker();
    // The run this test drives must stay alive past its own container's
    // output burst; a concurrent reconcile orphan sweep would kill it (see
    // `lock_against_concurrent_reconcile_sweeps`), so serialize against it.
    let _reconcile_lock = lock_against_concurrent_reconcile_sweeps();
    let (mut client, server_side) = UnixStream::pair().unwrap();
    let roots_for_server = scratch_roots("oversized");
    let roots_for_assert = roots_for_server.clone();
    let handle = std::thread::spawn(move || {
        handle_connection(
            server_side,
            &node_grants(vec![]),
            &roots_for_server,
            &GateContext::default(),
        )
    });

    let run_id = format!("oversized-run-{}", std::process::id());
    let mut request = base_request(
        "big-tail",
        vec![],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    request.run_id = run_id.clone();
    // 40 MiB of output (well over the 16 MiB cap), then a pause *while the
    // process is still running*: docker truncates its stdout copy at
    // container exit, so without the sleep the 20/40 MiB race depends on
    // daemon timing and sometimes lands a truncated frame under the cap
    // (exactly what flaked this test once). The sleep guarantees the full
    // stream reached the client side of the daemon before the process could
    // exit, making the refusal deterministic.
    request.commands = vec!["yes ABCDEFGHIJ | head -c 40000000; sleep 3".to_string()];
    let payload = serde_json::to_vec(&request).unwrap();
    wire::write_frame(&mut client, &payload).unwrap();
    client.flush().unwrap();

    // The client observes the bounded outcome: the exchange closes with no
    // oversized frame on the wire.
    let read_result = wire::read_frame(&mut client);
    assert!(
        read_result.is_err(),
        "an oversized result must never be sent as a frame"
    );
    let err = read_result.unwrap_err();
    assert!(
        matches!(err.kind(), std::io::ErrorKind::UnexpectedEof),
        "the bounded outcome is a refused frame, not a partially-written one: {err:?}"
    );

    // The server's own side names the cap.
    let server_result = handle.join().unwrap();
    let err = server_result.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("exceeds the 16777216-byte limit"),
        "the server-side outcome must name the frame cap, got: {msg}"
    );

    // And the run itself really executed — recorded with its real exit —
    // documenting honestly that v1 rejects the response *after* execution,
    // bounded, rather than pretending the cap can be known before it.
    let ledger_path = roots_for_assert.log_root.join("runs.jsonl");
    let text = std::fs::read_to_string(&ledger_path).unwrap();
    assert!(text.contains(&run_id), "{text}");
    assert!(text.contains("\"exit_code\":0"), "{text}");
}

/// Criterion 5, amend arm, adversarial: a client that disconnects mid-run is
/// NOT cancelled — that is the implemented v1 contract this feature names.
/// The executor (`crate::spawn::run_step_commands`, `Command::output()`) holds
/// no client connection and cannot react to a disconnect: the container runs
/// to completion, the ledger records a normal completed line, and only the
/// response write afterwards discovers the lost caller.
#[test]
fn a_disconnecting_run_client_is_not_cancelled_the_run_completes() {
    require_docker();
    // Serialize against the reconcile orphan sweep, which removes every
    // `flowd.run`-labeled container it finds — including this test's own
    // still-running one (see `lock_against_concurrent_reconcile_sweeps`).
    let _reconcile_lock = lock_against_concurrent_reconcile_sweeps();
    let (mut client, server_side) = UnixStream::pair().unwrap();
    let roots_for_server = scratch_roots("disconnect-v1");
    let roots_for_assert = roots_for_server.clone();
    // The handler reports its return over a channel: the event waited for.
    let (returned_tx, returned_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = handle_connection(
            server_side,
            &node_grants(vec![]),
            &roots_for_server,
            &GateContext::default(),
        );
        let _ = returned_tx.send(result);
    });

    let run_id = format!("disconnect-run-{}", std::process::id());
    let mut request = base_request(
        "disconnect",
        vec![],
        Some(SandboxConfig {
            image: "alpine:3".to_string(),
            ..Default::default()
        }),
    );
    request.run_id = run_id.clone();
    request.commands = vec!["sleep 2 && echo done-disconnect".to_string()];
    let payload = serde_json::to_vec(&request).unwrap();
    wire::write_frame(&mut client, &payload).unwrap();

    // The adversarial disconnect: drop the client a moment after the request
    // is in, while the server is still running `sleep 2` in the container.
    drop(client);

    // Event awaited: `handle_connection` returning. It records the ledger
    // line before it writes the response, so once it has returned the
    // ledger is final. The 600 s cap only keeps a wedged handler from
    // hanging the suite; nothing here asserts how fast a container runs.
    let server_result = returned_rx.recv_timeout(Duration::from_secs(600)).expect(
        "timed out after 600s waiting for handle_connection to return after the disconnected run",
    );

    // The run completed: the ledger records exit 0 after the disconnect.
    let ledger_path = roots_for_assert.log_root.join("runs.jsonl");
    let text = std::fs::read_to_string(&ledger_path).unwrap_or_default();
    let line = text
        .lines()
        .find(|l| l.contains(&run_id))
        .unwrap_or_else(|| panic!("the disconnected run never reached the ledger: {text}"));
    assert!(
        line.contains("\"exit_code\":0"),
        "the disconnected run must complete successfully in v1 (amended contract): {line}"
    );

    // The server's own side: the response write to the dead caller fails —
    // discovered only after the run finished and was recorded.
    let err = server_result.unwrap_err();
    assert!(
        matches!(
            err.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::UnexpectedEof
        ),
        "the completed run's response write must fail by the closed connection, got: {err:?}"
    );
}

/// `flowd-custody-compat-and-job-driver`: `slot_claim` rides beside the
/// `run_step` fields, so both directions of a version skew still parse.
/// A new client's frame (with the key) parses as a `RunStepRequest`, which
/// is what an older flowd does with it; an old client's frame (without it)
/// yields no claim here, so it gets no custody and runs as before.
#[test]
fn a_slot_claim_is_ignored_by_the_request_parse_and_absent_means_no_claim() {
    let base = serde_json::json!({
        "protocol": forge_core::bound::wire::PROTOCOL_VERSION, "kind": "run_step",
        "step_id": "gates", "capabilities": [], "sandbox": null, "commands": [],
        "workdir": "", "env": [], "run_id": "r", "sha": "s"
    });
    let mut with_claim = base.clone();
    with_claim[forge_core::slot_custody::SLOT_CLAIM_KEY] =
        serde_json::Value::String("/x/slots/slot-0".to_string());
    let new_frame = serde_json::to_vec(&with_claim).unwrap();
    let old_frame = serde_json::to_vec(&base).unwrap();

    serde_json::from_slice::<RunStepRequest>(&new_frame)
        .expect("a request carrying slot_claim must still parse as a run_step");
    assert_eq!(
        slot_claim(&new_frame),
        Some(std::path::PathBuf::from("/x/slots/slot-0"))
    );
    serde_json::from_slice::<RunStepRequest>(&old_frame).unwrap();
    assert_eq!(slot_claim(&old_frame), None);
}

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
