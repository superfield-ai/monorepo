//! `docker-proxy-granted-egress-via-flowd-proxy`: how a granted run's
//! children reach the outside (`docs/technical/ci-docker-proxy.md`, "Egress
//! for a granted run's children").
//!
//! Every network of a `docker_api` run is internal with the isolated
//! gateway, granted or not, so the host has no address on it and no child
//! reaches a host port. flowd's `network_grants` proxy listens on the egress
//! network's gateway, which an isolated network cannot reach. So a run that
//! holds the `network` grant gets one relay container: created on the job's
//! egress network, connected to the run network and to every network the
//! job creates, alias `forge-egress-proxy`. It runs the static
//! `forge-egress-relay`, which sends every connection to the job's own proxy
//! address and nowhere else. The proxy enforces the run's allow list, and
//! refuses private and host addresses as it does for the job.
//!
//! The relay runs in the job's own image as `65534:65534`, read-only, with
//! every capability dropped. It carries the run's labels, so the proxy's
//! teardown and startup reconcile remove it like any other run object.

use super::engine::{encode, Engine};
use super::{RunScope, LABEL_FLOWD, LABEL_OWNED, LABEL_PROJECT, LABEL_RUN};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The name a child reaches the relay by, on every network of the run.
pub const ALIAS: &str = "forge-egress-proxy";
/// The port it listens on.
pub const PORT: u16 = 3128;
/// The variable the job reads the children's proxy URL from.
pub const ENV: &str = "FORGE_EGRESS_PROXY";
/// The static relay's file name.
pub const BIN_NAME: &str = "forge-egress-relay";
/// Where the relay binary is mounted in the container.
const BIN_IN_CONTAINER: &str = "/opt/forge-egress/forge-egress-relay";

/// `http://forge-egress-proxy:3128`, the value of [`ENV`].
pub fn endpoint() -> String {
    format!("http://{ALIAS}:{PORT}")
}

/// The relay container's name.
pub fn relay_name(run_id: &str) -> String {
    format!("forge-egress-relay-{run_id}")
}

/// `configured` (`docker_api.egress_relay`) when set; else the static relay
/// next to flowd. Refused by name when it is missing or not static.
pub fn locate_relay(configured: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = configured {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("docker_api.egress_relay {}: {e}", path.display()))?;
        if !super::registry_container::is_static_elf(&bytes) {
            return Err(format!(
                "docker_api.egress_relay {} is not a static executable",
                path.display()
            ));
        }
        return Ok(path.to_path_buf());
    }
    super::registry_container::locate_static(BIN_NAME, "a docker_api run holds the network grant")
}

/// The `host:port` the relay dials, from the job's own proxy URL
/// (`http://172.21.0.1:41234`). Only a plain `http://` proxy with a port can
/// be relayed; anything else is refused by name rather than leaving the
/// children with no egress.
pub fn proxy_target(url: &str) -> Result<String, String> {
    let rest = url.strip_prefix("http://").ok_or_else(|| {
        format!("the job's egress proxy {url:?} is not an http:// proxy, so it cannot be relayed")
    })?;
    let authority = rest.split('/').next().unwrap_or_default();
    let port = authority
        .rsplit_once(':')
        .and_then(|(host, port)| (!host.is_empty()).then_some(port))
        .and_then(|p| p.parse::<u16>().ok())
        .filter(|p| *p != 0);
    if port.is_none() || authority.contains('@') {
        return Err(format!(
            "the job's egress proxy {url:?} names no host:port, so it cannot be relayed"
        ));
    }
    Ok(authority.to_string())
}

/// What one run's relay container needs.
pub struct RelaySpec<'a> {
    /// The job's image: the container's only filesystem besides the mount.
    pub image: &'a str,
    /// The static `forge-egress-relay` on the host.
    pub relay: &'a Path,
    /// `host:port` of the job's egress proxy ([`proxy_target`]).
    pub target: &'a str,
}

/// The container-create body. Pure, so its confinement is testable. The
/// container is created on `egress_network`, where the proxy is reachable.
pub fn create_body(
    spec: &RelaySpec<'_>,
    scope: &RunScope,
    egress_network: &str,
) -> serde_json::Value {
    json!({
        "Image": spec.image,
        "Entrypoint": [BIN_IN_CONTAINER],
        "Cmd": ["--listen", format!("0.0.0.0:{PORT}"), "--to", spec.target],
        "User": "65534:65534",
        "Labels": {
            LABEL_OWNED: "1",
            LABEL_RUN: scope.run_id,
            LABEL_PROJECT: scope.project,
            LABEL_FLOWD: scope.flowd_instance,
        },
        "HostConfig": {
            "Binds": [format!("{}:{BIN_IN_CONTAINER}:ro", spec.relay.display())],
            "ReadonlyRootfs": true,
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"],
            "NetworkMode": egress_network,
            "Memory": 128 * 1024 * 1024,
            "PidsLimit": 512,
        },
    })
}

/// Connect the relay to `network` under [`ALIAS`]. Called for the run
/// network and for every network the job creates.
pub fn connect(engine: &Engine, relay: &str, network: &str) -> Result<(), String> {
    let r = engine.request(
        "POST",
        &format!("/networks/{}/connect", encode(network)),
        Some(&json!({ "Container": relay, "EndpointConfig": { "Aliases": [ALIAS] } })),
    )?;
    if r.status != 200 {
        return Err(format!(
            "cannot connect the run's egress relay to network {network} ({}): {}",
            r.status,
            String::from_utf8_lossy(&r.body).trim()
        ));
    }
    Ok(())
}

/// Take the relay off `network` before the job removes it: docker refuses
/// to remove a network with an endpoint on it. Missing is not an error.
pub fn disconnect(engine: &Engine, relay: &str, network: &str) {
    let _ = engine.request(
        "POST",
        &format!("/networks/{}/disconnect", encode(network)),
        Some(&json!({ "Container": relay, "Force": true })),
    );
}

/// Create the run's relay on `egress_network`, connect it to `run_network`,
/// start it and wait until it says it is relaying. The container carries the
/// run label, so a failure here is cleaned up by the run's teardown with
/// everything else.
pub fn start(
    engine: &Engine,
    spec: &RelaySpec<'_>,
    scope: &RunScope,
    egress_network: &str,
    run_network: &str,
) -> Result<String, String> {
    let name = relay_name(&scope.run_id);
    let r = engine.request(
        "POST",
        &format!("/containers/create?name={}", encode(&name)),
        Some(&create_body(spec, scope, egress_network)),
    )?;
    if r.status != 201 {
        return Err(format!(
            "cannot create the run's egress relay ({}): {}",
            r.status,
            String::from_utf8_lossy(&r.body).trim()
        ));
    }
    connect(engine, &name, run_network)?;
    let r = engine.request(
        "POST",
        &format!("/containers/{}/start", encode(&name)),
        None,
    )?;
    if r.status != 204 && r.status != 304 {
        return Err(format!(
            "cannot start the run's egress relay ({}): {}",
            r.status,
            String::from_utf8_lossy(&r.body).trim()
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let logs = engine.request(
            "GET",
            &format!("/containers/{}/logs?stderr=1&stdout=1", encode(&name)),
            None,
        )?;
        let text = String::from_utf8_lossy(&logs.body);
        if text.contains("forge-egress-relay: relaying") {
            return Ok(name);
        }
        let state = engine.request("GET", &format!("/containers/{}/json", encode(&name)), None)?;
        if state.json()?["State"]["Running"] == json!(false) {
            return Err(format!("the run's egress relay exited: {}", text.trim()));
        }
        if Instant::now() >= deadline {
            return Err("the run's egress relay did not start relaying in 20 s".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
