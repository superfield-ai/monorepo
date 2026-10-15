//! The per-run internal network a `docker_api` job and its children share
//! (`docs/technical/ci-docker-proxy.md`, "Network reach of the job itself").
//!
//! It is built by the same rule as a network the job asks for
//! ([`check_network_create`] with no egress grant): internal, isolated
//! gateway, no IPv6, stamped with the run. So the host has no address on
//! it, and nothing on it reaches the host's bridge, the docker0 gateway or
//! any host port.

use super::create_policy::check_network_create;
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
    Ok(name)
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
