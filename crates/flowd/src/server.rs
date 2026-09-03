//! The unix-socket server skeleton (criterion 1): "accepts a connection,
//! reads `SO_PEERCRED`, and answers a run-step request with a refusal or a
//! `Bound` — no container is spawned by flowd yet in this step."
//!
//! One request per connection, flowd closes after the response
//! (`docs/technical/daemon.md` §4). `handle_connection` is the whole of
//! §6's flowd-side sequence *as far as this feature goes*: peer check,
//! resolve the request set, build the `SandboxConfig` (§6.3's "`image`
//! granted → replace `image`; `docker_arg` granted → append" and the
//! network→bridge flip, ported from `crates/ci/src/exec.rs`'s
//! `apply_granted_capabilities`). Steps 4 onward of §6 (secrets directory,
//! image pull, spawn, scrub, measure, record, respond `ran`) start at
//! `flowd-switch-run-executor`.

use crate::capability::{self, CapabilityGrant, Granted};
use crate::peercred::peer_cred;
use forge_core::bound::wire::{self, RunStepRequest, RunStepResponse};
use forge_core::SandboxConfig;
use std::os::unix::net::{UnixListener, UnixStream};

/// Bind `socket_path`, removing a stale socket file left by a previous run
/// (flowd's own §8 crash-recovery note: "the caller saw a closed socket and
/// treats the step as not-run" — a leftover socket file from an unclean
/// shutdown must not make a fresh bind fail with `EADDRINUSE`).
pub fn bind(socket_path: &std::path::Path) -> std::io::Result<UnixListener> {
    if socket_path.exists() {
        std::fs::remove_file(socket_path)?;
    }
    let listener = UnixListener::bind(socket_path)?;
    // §3: socket mode 0660. `bind` applies the process umask, which is not
    // guaranteed to land on 0660, so this sets it explicitly rather than
    // relying on the operator's umask matching by coincidence.
    std::fs::set_permissions(
        socket_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o660),
    )?;
    chgrp_to_flowd_clients(socket_path);
    Ok(listener)
}

/// §3 says `/run/flowd/` and `/run/flowd/flowd.sock` are group
/// `flowd-clients`, but §9's committed unit creates `RuntimeDirectory=flowd`
/// under `Group=flowd` (systemd's `RuntimeDirectory=` has no separate group
/// knob — see `man systemd.exec`'s directory table), and `bind`'s own
/// `UnixListener::bind` creates the socket file with flowd's *primary*
/// group too. Neither the table's ownership nor `flowd-clients` membership
/// for connecting agents falls out of the unit alone. `scripts/install-flowd.sh`
/// makes flowd's system user a supplementary member of `flowd-clients` (in
/// addition to `docker`); systemd includes a user's own group memberships
/// alongside `SupplementaryGroups=` by default, so the running process is a
/// member without the committed unit needing to say so. A file's owner can
/// `chown` its group to any group they belong to without `CAP_CHOWN`
/// (`chown(2)`), so flowd corrects the socket's group itself here. Best
/// effort: if the operator has not (yet) added `flowd` to `flowd-clients`,
/// this fails silently and the self-check on the *next* start is what
/// surfaces the misconfiguration by name, per criterion 6 — `bind` runs
/// after self-check, not before, so this cannot be the thing criterion 6's
/// test exercises; that test corrupts a path self-check itself reads.
fn chgrp_to_flowd_clients(path: &std::path::Path) {
    crate::selfcheck::best_effort_chgrp(path, "flowd-clients");
}

/// Accept connections forever, handling each with `grants` (re-read by the
/// caller once per connection — see `main.rs` — so a live grant edit is
/// visible without a restart, `daemon.md` §5.2's "re-read from disk on
/// every request" applied here to capability grants too).
pub fn serve(listener: &UnixListener, grants_for_request: impl Fn() -> Vec<CapabilityGrant>) -> ! {
    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                let grants = grants_for_request();
                if let Err(e) = handle_connection(stream, &grants) {
                    eprintln!("flowd: connection error: {e}");
                }
            }
            Err(e) => {
                eprintln!("flowd: accept error: {e}");
            }
        }
    }
}

fn handle_connection(mut stream: UnixStream, grants: &[CapabilityGrant]) -> std::io::Result<()> {
    // §6 step 1: peer check. Read now so the uid is available to whatever
    // later feature (the run ledger, the gate audit log) needs it; nothing
    // in this feature's resolution logic is keyed on it yet.
    let _peer = peer_cred(&stream);

    let frame = match wire::read_frame(&mut stream) {
        Ok(bytes) => bytes,
        Err(e) => {
            // A transport-level failure reading the frame itself (e.g. the
            // client disconnected mid-write) — nothing to respond to.
            return Err(e);
        }
    };

    let response = match serde_json::from_slice::<RunStepRequest>(&frame) {
        Err(e) => RunStepResponse::Error {
            error_kind: "protocol".to_string(),
            message: format!("malformed request: {e}"),
        },
        Ok(request) if request.protocol != wire::PROTOCOL_VERSION => RunStepResponse::Error {
            error_kind: "protocol".to_string(),
            message: format!(
                "unsupported protocol {} (this flowd implements {})",
                request.protocol,
                wire::PROTOCOL_VERSION
            ),
        },
        Ok(request) if request.kind != "run_step" => RunStepResponse::Error {
            error_kind: "protocol".to_string(),
            message: format!(
                "unknown request kind '{}' (this flowd implements: run_step)",
                request.kind
            ),
        },
        Ok(request) => resolve_run_step(request, grants),
    };

    let payload = serde_json::to_vec(&response)
        .unwrap_or_else(|e| {
            // Cannot happen for these DTOs (no non-UTF8 bytes, no custom
            // Serialize that can fail) but a wire write must not panic on
            // an encode failure — fall back to a hand-written error frame.
            format!(r#"{{"kind":"error","error_kind":"internal","message":"failed to encode response: {e}"}}"#)
                .into_bytes()
        });
    wire::write_frame(&mut stream, &payload)
}

/// §6 steps 2-3 as far as this feature goes: resolve the request set, then
/// build the `SandboxConfig` a later feature will actually spawn.
fn resolve_run_step(request: RunStepRequest, grants: &[CapabilityGrant]) -> RunStepResponse {
    let granted = match capability::resolve(&request.step_id, &request.capabilities, grants) {
        Ok(granted) => granted,
        Err(reason) => {
            return RunStepResponse::Refused {
                reason,
                fix: None, // capability::resolve's message already embeds the fix inline
            };
        }
    };

    if !request.capabilities.is_empty() && request.sandbox.is_none() {
        // §6 step 2's exact rule, ported from `crates/ci/src/exec.rs`'s
        // same refusal: "a capability without a container has nothing to
        // grant it in" — no exception, ever.
        return RunStepResponse::Refused {
            reason: format!(
                "step '{}' declares capabilities [{}], but sandbox is null: a capability \
                 without a container has nothing to grant it in",
                request.step_id,
                request.capabilities.join(", ")
            ),
            fix: None,
        };
    }

    let sandbox = request
        .sandbox
        .map(|cfg| apply_granted_capabilities(cfg, &granted));

    match sandbox {
        Some(sandbox) => RunStepResponse::Bound {
            sandbox,
            secret_mounts: Vec::new(), // flowd-secrets populates this
        },
        None => RunStepResponse::Bound {
            sandbox: SandboxConfig::default(),
            secret_mounts: Vec::new(),
        },
    }
}

/// §6.3, ported from `crates/ci/src/exec.rs`'s `apply_granted_capabilities`:
/// `network` granted flips `network` to `bridge`; `image` granted replaces
/// `image`; `docker_arg` granted appends to `docker_args`. The egress-proxy
/// `docker_args` additions §6.3 also describes belong to
/// `flowd-network-egress` (no `network_grants` enforcement exists yet, per
/// this module's doc comment).
fn apply_granted_capabilities(mut cfg: SandboxConfig, granted: &Granted) -> SandboxConfig {
    if granted.network() {
        cfg.network = "bridge".to_string();
    }
    if let Some(image) = granted.image() {
        cfg.image = image.to_string();
    }
    for arg in granted.docker_args() {
        cfg.docker_args.push(arg.to_string());
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::ContainerCapability;
    use std::io::Write as _;

    #[test]
    fn an_unrequested_step_is_bound_with_no_capabilities_applied() {
        let request = RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: "build".to_string(),
            capabilities: vec![],
            sandbox: Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        };
        let response = resolve_run_step(request, &[]);
        match response {
            RunStepResponse::Bound { sandbox, .. } => {
                assert_eq!(sandbox.network, "");
                assert_eq!(sandbox.image, "ci:1");
            }
            other => panic!("expected Bound, got {other:?}"),
        }
    }

    #[test]
    fn a_granted_network_request_flips_the_sandbox_to_bridge() {
        let grants = vec![CapabilityGrant {
            capability: ContainerCapability::Network,
            step: String::new(),
        }];
        let request = RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: "fetch".to_string(),
            capabilities: vec!["network".to_string()],
            sandbox: Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        };
        let response = resolve_run_step(request, &grants);
        match response {
            RunStepResponse::Bound { sandbox, .. } => assert_eq!(sandbox.network, "bridge"),
            other => panic!("expected Bound, got {other:?}"),
        }
    }

    #[test]
    fn an_ungranted_request_is_refused_not_bound() {
        let request = RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: "fetch".to_string(),
            capabilities: vec!["network".to_string()],
            sandbox: Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        };
        let response = resolve_run_step(request, &[]);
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
        let grants = vec![CapabilityGrant {
            capability: ContainerCapability::Network,
            step: String::new(),
        }];
        let request = RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: "fetch".to_string(),
            capabilities: vec!["network".to_string()],
            sandbox: None,
        };
        let response = resolve_run_step(request, &grants);
        match response {
            RunStepResponse::Refused { reason, .. } => {
                assert!(reason.contains("nothing to grant it in"), "{}", reason);
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn a_granted_image_replaces_the_sandbox_image() {
        let grants = vec![CapabilityGrant {
            capability: ContainerCapability::Image("ci-deploy:latest".to_string()),
            step: "push-image".to_string(),
        }];
        let request = RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: "push-image".to_string(),
            capabilities: vec!["image".to_string()],
            sandbox: Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        };
        let response = resolve_run_step(request, &grants);
        match response {
            RunStepResponse::Bound { sandbox, .. } => {
                assert_eq!(sandbox.image, "ci-deploy:latest")
            }
            other => panic!("expected Bound, got {other:?}"),
        }
    }

    #[test]
    fn a_granted_docker_arg_is_appended() {
        let grants = vec![CapabilityGrant {
            capability: ContainerCapability::DockerArg("--ulimit=nofile=65536".to_string()),
            step: String::new(),
        }];
        let request = RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: "build".to_string(),
            capabilities: vec!["docker_arg".to_string()],
            sandbox: Some(SandboxConfig {
                image: "ci:1".to_string(),
                docker_args: vec!["--existing".to_string()],
                ..Default::default()
            }),
        };
        let response = resolve_run_step(request, &grants);
        match response {
            RunStepResponse::Bound { sandbox, .. } => assert_eq!(
                sandbox.docker_args,
                vec![
                    "--existing".to_string(),
                    "--ulimit=nofile=65536".to_string()
                ]
            ),
            other => panic!("expected Bound, got {other:?}"),
        }
    }

    /// End-to-end over a real unix socket pair: proves `handle_connection`
    /// actually reads a length-prefixed frame, decodes it, and writes back
    /// one flowd's own client (`resolve_bound`) can decode — not just that
    /// the pure `resolve_run_step` function returns the right value.
    #[test]
    fn handle_connection_round_trips_a_refusal_over_a_real_socket() {
        let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            handle_connection(server_side, &[]).unwrap();
        });

        let request = RunStepRequest {
            protocol: wire::PROTOCOL_VERSION,
            kind: "run_step".to_string(),
            step_id: "fetch".to_string(),
            capabilities: vec!["network".to_string()],
            sandbox: Some(SandboxConfig {
                image: "ci:1".to_string(),
                ..Default::default()
            }),
        };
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

    #[test]
    fn a_wrong_protocol_version_is_an_error_response() {
        let (mut client, server_side) = std::os::unix::net::UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            handle_connection(server_side, &[]).unwrap();
        });

        let request = RunStepRequest {
            protocol: 99,
            kind: "run_step".to_string(),
            step_id: "fetch".to_string(),
            capabilities: vec![],
            sandbox: None,
        };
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
}
