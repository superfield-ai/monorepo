//! `ci-node-oci-registry`: the node registry, reachable from a `docker_api`
//! job with no egress (`docs/technical/ci-node-oci-registry.md`, "How a job
//! with no egress reaches it").
//!
//! The run network's isolated gateway gives the host no address on the
//! bridge, so a job cannot reach flowd's loopback listener. flowd starts one
//! registry container per run instead, on that run network only, alias
//! `forge-registry`. It runs the static `forge-oci-serve` mounted read-only
//! into the job's own image (static, so the image's libc does not matter),
//! as `65534:65534`, read-only, with every capability dropped, over the
//! store mounted read-only. It carries the run's labels, so the proxy's
//! teardown and startup reconcile remove it like any other run object.

use super::engine::{encode, Engine};
use super::{RunScope, LABEL_FLOWD, LABEL_OWNED, LABEL_PROJECT, LABEL_RUN};
use forge_oci::Pin;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The name a job reaches the registry by.
pub const ALIAS: &str = "forge-registry";
/// The port it listens on inside the run network.
pub const PORT: u16 = 5000;
/// The variable a job reads the endpoint from.
pub const ENV: &str = "FORGE_OCI_REGISTRY";
/// Where the server binary is mounted in the container.
const BIN_IN_CONTAINER: &str = "/opt/forge-oci/forge-oci-serve";
/// The static server's file name.
pub const BIN_NAME: &str = "forge-oci-serve";

/// `http://forge-registry:5000`, the value of [`ENV`].
pub fn endpoint() -> String {
    format!("http://{ALIAS}:{PORT}")
}

/// What one run's registry container needs.
pub struct RegistrySpec<'a> {
    /// The job's image: the container's only filesystem besides the mounts.
    pub image: &'a str,
    /// The static `forge-oci-serve` on the host.
    pub server: &'a Path,
    /// The store on the host.
    pub store: &'a Path,
    pub pins: &'a [Pin],
}

/// `configured` (`oci_registry.server`) when set; else the static server
/// next to flowd's own executable, or where
/// `cargo release-rustc-cache` leaves it when flowd runs from a cargo
/// target directory. Refused by name when it is missing or not static.
pub fn locate_server(configured: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = configured {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("oci_registry.server {}: {e}", path.display()))?;
        if !is_static_elf(&bytes) {
            return Err(format!(
                "oci_registry.server {} is not a static executable",
                path.display()
            ));
        }
        return Ok(path.to_path_buf());
    }
    locate_static(BIN_NAME, "oci_registry is configured")
}

/// The static `name` next to flowd's own executable, or where
/// `cargo release-rustc-cache` leaves it when flowd runs from a cargo target
/// directory. `why` says what needs it. Refused by name when it is missing
/// or not static.
pub fn locate_static(name: &str, why: &str) -> Result<PathBuf, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.canonicalize().ok())
        .and_then(|e| e.parent().map(Path::to_path_buf))
        .ok_or("cannot locate flowd's own executable")?;
    let mut candidates = vec![exe_dir.join(name)];
    if let (Some(target), Some(profile)) = (exe_dir.parent(), exe_dir.file_name()) {
        candidates.push(
            target
                .join("x86_64-unknown-linux-gnu")
                .join(profile)
                .join(name),
        );
    }
    let path = candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            format!(
                "{why} but no {name} is installed next to flowd \
                 ({}); build and install it with `cargo release-rustc-cache && \
                 scripts/install-release.sh`",
                exe_dir.display()
            )
        })?;
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !is_static_elf(&bytes) {
        return Err(format!(
            "{} is not a static executable, so it would not run in a job image whose libc \
             differs; build it with `cargo release-rustc-cache`",
            path.display()
        ));
    }
    Ok(path)
}

/// A 64-bit ELF with no `PT_INTERP` program header.
pub(crate) fn is_static_elf(b: &[u8]) -> bool {
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 {
        return false;
    }
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) as usize;
    let (phoff, phentsize, phnum) = (u64_at(32), u16_at(54), u16_at(56));
    (0..phnum).all(|i| {
        let at = phoff + i * phentsize;
        at + 4 <= b.len() && u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) != 3
    })
}

/// The container-create body. Pure, so its confinement is testable.
pub fn create_body(spec: &RegistrySpec<'_>, scope: &RunScope, network: &str) -> serde_json::Value {
    let mut cmd = vec![
        "--store".to_string(),
        "/store".to_string(),
        "--listen".to_string(),
        format!("0.0.0.0:{PORT}"),
    ];
    for pin in spec.pins {
        cmd.push("--pin".into());
        cmd.push(format!("{}@{}", pin.repository, pin.digest));
    }
    json!({
        "Image": spec.image,
        "Entrypoint": [BIN_IN_CONTAINER],
        "Cmd": cmd,
        "User": "65534:65534",
        "Labels": {
            LABEL_OWNED: "1",
            LABEL_RUN: scope.run_id,
            LABEL_PROJECT: scope.project,
            LABEL_FLOWD: scope.flowd_instance,
        },
        "HostConfig": {
            "Binds": [
                format!("{}:/store:ro", spec.store.display()),
                format!("{}:{BIN_IN_CONTAINER}:ro", spec.server.display()),
            ],
            "ReadonlyRootfs": true,
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"],
            "NetworkMode": network,
            "Memory": 256 * 1024 * 1024,
            "PidsLimit": 256,
        },
        "NetworkingConfig": {
            "EndpointsConfig": { network: { "Aliases": [ALIAS] } }
        },
    })
}

/// Create and start the run's registry container, then wait until it says
/// it is serving. The container carries the run label, so a failure here is
/// cleaned up by the run's teardown with everything else.
pub fn start(
    engine: &Engine,
    spec: &RegistrySpec<'_>,
    scope: &RunScope,
    network: &str,
) -> Result<String, String> {
    let name = format!("forge-registry-{}", scope.run_id);
    let r = engine.request(
        "POST",
        &format!("/containers/create?name={}", encode(&name)),
        Some(&create_body(spec, scope, network)),
    )?;
    if r.status != 201 {
        return Err(format!(
            "cannot create the run's registry container ({}): {}",
            r.status,
            String::from_utf8_lossy(&r.body).trim()
        ));
    }
    let id = r.json()?["Id"].as_str().unwrap_or(&name).to_string();
    let r = engine.request("POST", &format!("/containers/{id}/start"), None)?;
    if r.status != 204 && r.status != 304 {
        return Err(format!(
            "cannot start the run's registry container ({}): {}",
            r.status,
            String::from_utf8_lossy(&r.body).trim()
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let logs = engine.request(
            "GET",
            &format!("/containers/{id}/logs?stderr=1&stdout=1"),
            None,
        )?;
        let text = String::from_utf8_lossy(&logs.body);
        if text.contains("forge-oci-serve: serving") {
            return Ok(id);
        }
        let state = engine.request("GET", &format!("/containers/{id}/json"), None)?;
        if state.json()?["State"]["Running"] == json!(false) {
            return Err(format!(
                "the run's registry container exited: {}",
                text.trim()
            ));
        }
        if Instant::now() >= deadline {
            return Err("the run's registry container did not start serving in 20 s".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> RunScope {
        RunScope {
            run_id: "r1".into(),
            project: "monorepo".into(),
            flowd_instance: "i1".into(),
            images: Default::default(),
            limits: super::super::ChildLimits {
                memory: 0,
                nano_cpus: 0,
                pids: 0,
            },
            containers: Default::default(),
            volumes: Default::default(),
            networks: Default::default(),
            bind_root: PathBuf::from("/tmp"),
        }
    }

    #[test]
    fn the_registry_container_is_confined_labelled_and_on_the_run_network_only() {
        let pins = [Pin::parse(&format!("library/postgres@sha256:{}", "a".repeat(64))).unwrap()];
        let body = create_body(
            &RegistrySpec {
                image: "job@sha256:x",
                server: Path::new("/host/forge-oci-serve"),
                store: Path::new("/host/oci"),
                pins: &pins,
            },
            &scope(),
            "forge-ci-r1",
        );
        let host = &body["HostConfig"];
        assert_eq!(body["User"], "65534:65534");
        assert_eq!(host["ReadonlyRootfs"], true);
        assert_eq!(host["CapDrop"], json!(["ALL"]));
        assert_eq!(host["SecurityOpt"], json!(["no-new-privileges"]));
        assert_eq!(host["NetworkMode"], "forge-ci-r1");
        assert_eq!(
            host["Binds"],
            json!([
                "/host/oci:/store:ro",
                "/host/forge-oci-serve:/opt/forge-oci/forge-oci-serve:ro"
            ])
        );
        assert_eq!(body["Labels"][LABEL_RUN], "r1");
        assert_eq!(body["Labels"][LABEL_FLOWD], "i1");
        assert_eq!(
            body["NetworkingConfig"]["EndpointsConfig"]["forge-ci-r1"]["Aliases"],
            json!([ALIAS])
        );
        let cmd = body["Cmd"].as_array().unwrap();
        assert!(cmd.contains(&json!(format!(
            "library/postgres@sha256:{}",
            "a".repeat(64)
        ))));
        assert!(
            host.get("PortBindings").is_none(),
            "nothing is published to the host"
        );
    }

    #[test]
    fn only_a_static_elf_is_accepted() {
        let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(
            !is_static_elf(&me),
            "a cargo test binary links glibc dynamically"
        );
        assert!(!is_static_elf(b"#!/bin/sh\n"));
    }
}
