//! `docker_api.images` made present on the host before a job starts
//! (`docker-api-images-from-node-registry`, `docs/technical/ci-docker-proxy.md`,
//! "Image allowlist and digest pinning").
//!
//! A digest the daemon already holds is used as it is. One it does not hold
//! is pulled from the node registry's loopback listener, when the registry
//! holds that digest in full. Otherwise the run is refused by name, before a
//! proxy, network or container exists.

use super::engine::{encode, Engine};
use super::wiring::RegistrySetup;
use std::collections::BTreeMap;

/// Each allowlisted reference (`alpine:3`) to the local reference the job's
/// `docker run` is rewritten to. That is the pinned value when the daemon
/// already holds it, else the registry's pull reference: the listener's
/// address and the repository the registry serves the digest under.
///
/// `present` answers whether the daemon holds a reference. `pull` fetches
/// one `repo@digest` reference from the node registry into the daemon.
pub fn supply(
    images: &BTreeMap<String, String>,
    registry: Option<&RegistrySetup>,
    present: &dyn Fn(&str) -> Result<bool, String>,
    pull: &dyn Fn(&str) -> Result<(), String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut local = BTreeMap::new();
    for (name, pinned) in images {
        if present(pinned)? {
            local.insert(name.clone(), pinned.clone());
            continue;
        }
        let Some((_, digest)) = pinned.split_once('@') else {
            return Err(format!(
                "docker_api.images {name} ({pinned}) is not pinned by digest, so no node registry can supply it"
            ));
        };
        let Some(registry) = registry else {
            return Err(format!(
                "docker_api.images {name} ({pinned}) is not on this host, and this node hosts no OCI registry (oci_registry: is not in flowd's config) to supply it"
            ));
        };
        let Some(pin) = registry.pins.iter().find(|p| p.digest.as_str() == digest) else {
            return Err(format!(
                "docker_api.images {name} ({pinned}) is not on this host, and the node registry has not stocked {digest}: pin it under oci_registry.images and wait until flowd's log reports it fetched"
            ));
        };
        let reference = format!("{}/{}@{}", registry.host, pin.repository, pin.digest);
        if !present(&reference)? {
            pull(&reference)?;
            if !present(&reference)? {
                return Err(format!(
                    "docker pulled {reference} from the node registry, but the daemon does not hold it"
                ));
            }
        }
        local.insert(name.clone(), reference);
    }
    Ok(local)
}

/// Whether the daemon holds `reference`: `200` from an image inspect.
pub fn engine_present(engine: &Engine, reference: &str) -> Result<bool, String> {
    let r = engine.request("GET", &format!("/images/{}/json", encode(reference)), None)?;
    match r.status {
        200 => Ok(true),
        404 => Ok(false),
        s => Err(format!(
            "docker answered {s} to an image inspect of {reference}"
        )),
    }
}

/// Pull `repo@digest` from the node registry. The daemon streams progress
/// and reports a failure inside the stream, so the body is checked too.
pub fn engine_pull(engine: &Engine, reference: &str) -> Result<(), String> {
    let Some((from, digest)) = reference.split_once('@') else {
        return Err(format!("{reference} is not a digest reference"));
    };
    let r = engine.request(
        "POST",
        &format!(
            "/images/create?fromImage={}&tag={}",
            encode(from),
            encode(digest)
        ),
        None,
    )?;
    let text = String::from_utf8_lossy(&r.body);
    if r.status != 200 || text.contains("\"errorDetail\"") {
        let tail: String = text.trim().chars().take(400).collect();
        return Err(format!(
            "docker could not pull {reference} from the node registry: {tail}"
        ));
    }
    Ok(())
}
