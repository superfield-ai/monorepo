//! A real, in-process flowd, listening on a scratch unix socket, for this
//! crate's own tests. `flowd-switch-run-executor` moved capability
//! resolution and container spawn entirely out of process
//! (`RunExecutor::run_full_env_with_grants`), so a test that used to pass a
//! bare `&[CapabilityGrant]` into a pure function now needs something
//! actually listening on the other end of `Config::flowd_socket` — this is
//! that something, built from the real `forge_flowd` crate (a dev-dependency
//! of this crate only) rather than a hand-rolled stand-in that could drift
//! from what flowd actually does.
//!
//! `#[cfg(test)]` only: nothing here is reachable from `forge_ci`'s own
//! non-test code, and this crate does not depend on `forge-flowd` outside
//! `[dev-dependencies]`.

use std::path::PathBuf;

/// For every `CapabilityGrant::Network` in `capability_grants`, a matching
/// `NetworkGrant` at the same step scope — `flowd-network-egress` made a
/// bare `network` capability grant insufficient on its own (a step also
/// needs a matching `network_grants` entry), and every caller of [`start`]
/// that grants `network` here predates that feature and already expects a
/// granted step to actually reach the real network (see e.g.
/// `crates/ci/src/exec_tests.rs`'s `a_declared_capability_with_a_matching_grant_reaches_the_network`).
/// Mirroring the step scope, rather than always granting globally, keeps a
/// "scoped to a different step" test's refusal-by-capability-scope intact:
/// `capability::resolve` still refuses on step mismatch before
/// `network::resolve` is ever reached.
///
/// `proxy: ""` deliberately, not a plausible-looking fake address: an empty
/// `HTTP_PROXY`/`HTTPS_PROXY` value is the one value every proxy-aware
/// client this repository's own real-network tests exercise (`wget`,
/// `cargo`, and — the one that actually caught a non-empty placeholder
/// during this feature's own verification — `dockerd`'s own registry
/// client, reached by `nested_containers_grant_lets_an_arbitrary_step_image_self_bootstrap_its_own_engine`'s
/// inner `dockerd` pulling `hello-world`) treats identically to "no proxy
/// configured at all", so these pre-existing real-internet tests keep
/// reaching the real internet unchanged. A plausible-but-unreachable
/// hostname here would instead make every proxy-aware tool in a granted
/// step's container *try* to route through it and fail — which is exactly
/// what happened the first time this used
/// `"http://test-fixture-proxy.invalid:3128"`.
fn network_grants_mirroring(
    capability_grants: &[forge_flowd::capability::CapabilityGrant],
) -> Vec<forge_flowd::network::NetworkGrant> {
    capability_grants
        .iter()
        .filter(|g| {
            matches!(
                g.capability,
                forge_flowd::capability::ContainerCapability::Network
            )
        })
        .map(|g| forge_flowd::network::NetworkGrant {
            project: String::new(),
            step: g.step.clone(),
            // `Some(String::new())`, not `None`: `NetworkGrant::proxy` is
            // now optional (`flowd-network-egress-self-provisioned`), where
            // `None` means "use flowd's own self-provisioned proxy" — a
            // real listener this fixture never starts. `Some("")` preserves
            // this function's own pre-existing, deliberate trick
            // byte-for-byte (see this function's own doc comment): an
            // explicit empty `HTTP_PROXY`/`HTTPS_PROXY` value, not an
            // absent one.
            proxy: Some(String::new()),
            allow: vec![],
            allow_private: vec![],
        })
        .collect()
}

/// Bind a scratch socket, serve real `run_step` requests against it forever
/// on a background thread using `grants`, and return the socket path.
///
/// The thread is never joined — it outlives the test, and the process exits
/// at the end of the test binary. Each call gets its own scratch directory,
/// so tests never share a socket or a run/cache/log root with each other.
///
/// `egress_network: "bridge"` — every real-network test this fixture serves
/// wants a granted step to actually reach the open internet (real
/// `index.crates.io` probes predating `flowd-network-egress`), so this uses
/// docker's always-present default network rather than an operator-
/// provisioned egress-only one this test host was never asked to create.
pub fn start(grants: Vec<forge_flowd::capability::CapabilityGrant>) -> PathBuf {
    let dir = {
        sweep_dead_scratch_dirs_84641670();
        std::env::temp_dir()
    }
    .join(format!(
        "forge-ci-test-flowd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create scratch flowd dir");
    let socket_path = dir.join("flowd.sock");
    let listener = forge_flowd::server::bind(&socket_path).expect("bind scratch flowd socket");
    let roots = forge_flowd::server::ServerRoots {
        run_root: dir.join("run"),
        cache_root: dir.join("cache"),
        log_root: dir.join("log"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    let socket_path_for_serve = socket_path.clone();
    let network_grants = network_grants_mirroring(&grants);
    let node_grants = forge_flowd::server::NodeGrants {
        config_path: Default::default(),
        docker_api: Default::default(),
        oci_registry: None,
        host_registry: None,
        capability_grants: grants,
        network_grants,
        egress_network: "bridge".to_string(),
        secret_grants: Vec::new(),
    };
    std::thread::spawn(move || {
        // `idle_timeout: Duration::ZERO` disables `flowd-lazy-spawn`'s idle
        // self-exit (`crate::server::serve`'s own doc comment) — this test
        // double must keep serving for the whole test binary's lifetime,
        // regardless of gaps between requests.
        forge_flowd::server::serve(
            listener,
            &socket_path_for_serve,
            std::time::Duration::ZERO,
            &roots,
            move || node_grants.clone(),
            forge_flowd::gate::GateContext::default,
        );
    });
    socket_path
}

/// [`start`] with no grants — every capability request is refused, exactly
/// the behaviour a caller that configured no `capability_grants:` on a real
/// node would see.
pub fn start_with_no_grants() -> PathBuf {
    start(Vec::new())
}

/// A socket path nothing is listening on — for tests that want to prove the
/// "flowd unreachable" refusal specifically, without spinning up a server at
/// all.
pub fn unreachable_socket() -> PathBuf {
    {
        sweep_dead_scratch_dirs_84641670();
        std::env::temp_dir()
    }
    .join(format!(
        "forge-ci-test-flowd-unreachable-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_84641670() {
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
