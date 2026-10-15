//! The per-run internal network a `docker_api` job and its children share
//! (`docs/technical/ci-docker-proxy.md`, "Network reach of the job itself").
//!
//! It is built by the same rule as a network the job asks for
//! ([`check_network_create`] with no egress grant): internal, isolated
//! gateway, no IPv6, stamped with the run. So the host has no address on
//! it, and nothing on it reaches the host's bridge, the docker0 gateway or
//! any host port.

use super::create_policy::{check_network_create, ISOLATED_GATEWAY_OPTION};
use super::engine::{encode, Engine};
use super::RunScope;
use serde_json::json;

/// The run network's name.
pub fn run_network_name(run_id: &str) -> String {
    format!("forge-ci-{run_id}")
}

/// Create the run network. Returns its name.
pub fn create_run_network(engine: &Engine, scope: &RunScope) -> Result<String, String> {
    let name = run_network_name(&scope.run_id);
    let body =
        check_network_create(&json!({ "Name": name }), scope, false).map_err(|r| r.to_string())?;
    let r = engine.request("POST", "/networks/create", Some(&body))?;
    if r.status != 201 {
        return Err(format!(
            "cannot create run network {name} ({}): {}",
            r.status,
            String::from_utf8_lossy(&r.body).trim()
        ));
    }
    verify_isolated(engine, &name)?;
    Ok(name)
}

/// The oldest docker major version the proxy serves: the first with the
/// isolated gateway mode for internal networks.
pub const MIN_DOCKER_MAJOR: u64 = 28;

/// The proxy's startup check on the daemon's reported version. Below
/// [`MIN_DOCKER_MAJOR`], or unparseable, it is refused by name. This is a
/// claim the daemon makes; [`verify_isolated`] still inspects every
/// internal network, because the inspect is the proof.
pub fn check_daemon_version(version: &str, api_version: &str) -> Result<(), String> {
    let major = version
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|m| m.parse::<u64>().ok());
    match major {
        Some(m) if m >= MIN_DOCKER_MAJOR => Ok(()),
        _ => Err(format!(
            "docker proxy refuses to start: Docker daemon {version} (API {api_version}) is too \
             old; docker {MIN_DOCKER_MAJOR} or later is required for isolated internal networks"
        )),
    }
}

/// [`check_daemon_version`] against the daemon `engine` talks to.
pub fn startup_check(engine: &Engine) -> Result<(), String> {
    let v = engine
        .request("GET", "/version", None)
        .and_then(|r| r.json())
        .map_err(|e| {
            format!("docker proxy refuses to start: cannot read the daemon version: {e}")
        })?;
    check_daemon_version(
        v["Version"].as_str().unwrap_or("unknown"),
        v["ApiVersion"].as_str().unwrap_or("unknown"),
    )
}

/// The daemon's version, for refusal text. `unknown` when it will not say.
pub fn daemon_version(engine: &Engine) -> String {
    engine
        .request("GET", "/version", None)
        .ok()
        .and_then(|r| r.json().ok())
        .map(|v| {
            format!(
                "{} (API {})",
                v["Version"].as_str().unwrap_or("unknown"),
                v["ApiVersion"].as_str().unwrap_or("unknown")
            )
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// Isolation is never assumed. After any internal network is created,
/// inspect it: it must carry the isolated gateway option and have no
/// gateway address, which is the host's side of the bridge. A daemon that
/// ignored the option (an older one, or another driver) leaves a gateway the
/// children can reach host services through. Then the network is removed
/// and the run refused by name, naming the daemon's version.
pub fn verify_isolated(engine: &Engine, name: &str) -> Result<(), String> {
    let inspected = engine
        .request("GET", &format!("/networks/{}", encode(name)), None)
        .ok()
        .filter(|r| r.status == 200)
        .and_then(|r| r.json().ok());
    let problem = match &inspected {
        None => Some("it could not be inspected after creation".to_string()),
        Some(n) => {
            let option = n
                .pointer(&format!(
                    "/Options/{}",
                    ISOLATED_GATEWAY_OPTION.replace('/', "~1")
                ))
                .and_then(serde_json::Value::as_str);
            let gateways: Vec<&str> = n["IPAM"]["Config"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["Gateway"].as_str())
                .filter(|g| !g.is_empty())
                .collect();
            if option != Some("isolated") {
                Some(format!(
                    "the daemon dropped {ISOLATED_GATEWAY_OPTION}=isolated"
                ))
            } else if !gateways.is_empty() {
                Some(format!(
                    "the daemon gave it a host-side gateway {} despite {ISOLATED_GATEWAY_OPTION}=isolated",
                    gateways.join(", ")
                ))
            } else {
                None
            }
        }
    };
    let Some(problem) = problem else {
        return Ok(());
    };
    let version = daemon_version(engine);
    let removed = engine
        .request("DELETE", &format!("/networks/{}", encode(name)), None)
        .map(|r| r.status == 204 || r.status == 404)
        .unwrap_or(false);
    Err(format!(
        "docker proxy refuses internal network {name}: {problem}, so its children could reach \
         host services through the gateway. Docker daemon {version} does not isolate an internal \
         network's gateway; docker 28 or later is required. The network {}.",
        if removed {
            "was removed"
        } else {
            "could NOT be removed"
        }
    ))
}

/// Remove the run network. Missing is not an error.
pub fn remove_run_network(engine: &Engine, scope: &RunScope) -> Result<(), String> {
    let name = run_network_name(&scope.run_id);
    let r = engine.request("DELETE", &format!("/networks/{}", encode(&name)), None)?;
    match r.status {
        204 | 404 => Ok(()),
        s => Err(format!(
            "cannot remove run network {name} ({s}): {}",
            String::from_utf8_lossy(&r.body).trim()
        )),
    }
}
