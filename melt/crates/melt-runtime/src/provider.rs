//! `LocalProvider`: today's launcher behind `fastenv::backend::Backend`.
//!
//! Design: `docs/design/runtime.md` ("Provider contract") and `crates/fastenv/docs/service-seam.md`
//! ("Runtime contract, version 1"). This is the migration shim. It wraps a [`Runtime`] a consumer already owns and
//! changes nothing about how that runtime is used. It reports what the launcher proves and nothing more:
//!
//! - It supports no tier and no profile of the contract. The launcher has a root tier, and the contract has no
//!   root tier. The `trusted` tier is rejected. So `create` and `replace` are refused by name.
//! - It implements `stop` and `snapshot`, and `logs` as a bounded tail. It keeps no generations, no events and no
//!   durable operation journal, and its capabilities say so.
//! - A `stop` that fails after the launcher began is `unknown`, never retried.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fastenv::backend::{
    stream, Backend, BackendError, Bounds, Capabilities, Cursor, DeploymentId, Envelope,
    EventStream, ExitView, HealthState, IncarnationId, Lifecycle, LogChunk, LogCursor, LogStream,
    Mutation, NetworkAdmission, Offer, Operation, OperationState, Refusal, RequestId, Scope,
    ServiceView, SessionId, Snapshot, StreamItem, PROTOCOL_VERSION,
};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::health::Health;
use crate::launch::Exit;
use crate::service::Runtime;

/// The most log bytes one `logs` call returns.
const LOG_TAIL_BYTES: u64 = 64 * 1024;

// Plan: melt-runtime-delete-launcher
// Status: implemented and still the working path. Removal waits for the final native cutover; the
//         proposed inventory and blocker check are `launcher_retirement`. No code here changed.
/// The launcher behind the backend interface, for one deployment of one [`Runtime`].
pub struct LocalProvider {
    runtime: Arc<Runtime>,
    deployment: DeploymentId,
    ops: Mutex<HashMap<(SessionId, RequestId), Operation>>,
}

impl LocalProvider {
    pub fn new(runtime: Arc<Runtime>, deployment: DeploymentId) -> LocalProvider {
        LocalProvider {
            runtime,
            deployment,
            ops: Mutex::new(HashMap::new()),
        }
    }

    /// The incarnation ID of a launcher container. The launcher names a container `<service>-<hex>-<hex>`, which is
    /// not a UUID, so the ID is the first 16 bytes of the SHA-256 of that name in UUID form. It is stable for the
    /// container and different for the next start.
    pub fn incarnation_of(container_id: &str) -> IncarnationId {
        let mut h = Sha256::new();
        h.update(b"melt-local-container:");
        h.update(container_id.as_bytes());
        let d = h.finalize();
        let hex: String = d[..16].iter().map(|b| format!("{b:02x}")).collect();
        let s = format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        );
        IncarnationId::parse(&s).expect("a formatted digest is a UUID shape")
    }

    fn check_scope(&self, scope: &Scope) -> Result<String, Refusal> {
        if scope.deployment_id != self.deployment {
            return Err(Refusal::new(
                "scope.deployment_id",
                &format!("this provider serves deployment {}", self.deployment),
                None,
            ));
        }
        let name = scope.service_id.as_str();
        let ok = name.len() <= 63
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !name.starts_with('-')
            && !name.ends_with('-');
        if !ok {
            return Err(Refusal::new(
                "scope.service_id",
                "the launcher names a service with [a-z0-9-], 1 to 63 characters",
                None,
            ));
        }
        Ok(name.to_owned())
    }

    fn current_incarnation(&self, name: &str) -> Option<IncarnationId> {
        let st = self.runtime.status(name).ok()?;
        st.container_id
            .as_deref()
            .map(LocalProvider::incarnation_of)
    }

    fn run_stop(&self, env: &Envelope, name: &str, digest: &str) -> Operation {
        let op = |state| Operation {
            request: env.request.clone(),
            digest: digest.to_owned(),
            state,
        };
        let Some(want) = env.incarnation.as_ref() else {
            return op(OperationState::Failed {
                reason: "no incarnation named".into(),
            });
        };
        match self.current_incarnation(name) {
            None => op(OperationState::Failed {
                reason: format!("{name} is not running"),
            }),
            Some(have) if &have != want => op(OperationState::Failed {
                reason: format!("incarnation {want} is not the running one ({have})"),
            }),
            Some(_) => match self.runtime.stop(name) {
                Ok(exit) => op(OperationState::Succeeded {
                    result: json!({ "exit": exit_view(exit) }),
                }),
                // The launcher may have signalled the container before it failed.
                Err(e) => op(OperationState::Unknown {
                    reason: format!("stop failed after it began: {e}"),
                }),
            },
        }
    }
}

fn exit_view(e: Exit) -> ExitView {
    match e {
        Exit::Code(c) => ExitView::Code(c),
        Exit::Signal(s) => ExitView::Signal(s),
        Exit::Unobserved => ExitView::Unobserved,
    }
}

impl Backend for LocalProvider {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        Ok(Capabilities {
            provider: "melt-local".into(),
            backend_version: 1,
            protocol_versions: vec![PROTOCOL_VERSION],
            // No tier of the contract is proven: the launcher's root and unprivileged tiers are not `grant`.
            tiers: vec![],
            profiles: vec![],
            credential_modes: vec![],
            operations: vec!["stop".into()],
            egress_endpoints: vec![],
            // This provider carries no relay, exposes no ingress and probes
            // nothing, so both fields are refused by field.
            network_admission: NetworkAdmission::None,
            ingress_endpoints: vec![],
            health_endpoints: vec![],
            job_endpoints: vec![],
            disk: None,
            durable_operations: false,
            generations: false,
            events: false,
            logs: true,
            bounds: Bounds::default(),
            incarnation_env: false,
            incarnation_root_pid: false,
            launch_env: false,
            map_user: false,
            makes_mount_points: false,
        })
    }

    fn submit(&self, request: &Envelope) -> Result<Operation, BackendError> {
        self.capabilities()?.admit(request)?;
        let name = self.check_scope(&request.scope)?;
        let digest = request.body_digest();
        let key = (request.session.clone(), request.request.clone());
        let mut ops = self.ops.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = ops.get(&key) {
            if prev.digest != digest {
                return Err(BackendError::Refused(Refusal::new(
                    "request",
                    "the request id was used with another body",
                    None,
                )));
            }
            return Ok(prev.clone());
        }
        let op = match &request.body {
            Mutation::Stop { .. } => self.run_stop(request, &name, &digest),
            other => {
                return Err(BackendError::Refused(Refusal::new(
                    "op",
                    &format!("melt-local does not implement {}", other.op()),
                    Some(&format!("op:{}", other.op())),
                )))
            }
        };
        ops.insert(key, op.clone());
        Ok(op)
    }

    fn operation(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Operation, BackendError> {
        let ops = self.ops.lock().unwrap_or_else(|p| p.into_inner());
        ops.get(&(session.clone(), request.clone()))
            .cloned()
            .ok_or_else(|| {
                BackendError::Refused(Refusal::new(
                    "request",
                    "no record of this request; melt-local keeps its operations in memory only",
                    Some("durable_operations"),
                ))
            })
    }

    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let name = self.check_scope(scope)?;
        let st = self
            .runtime
            .status(&name)
            .map_err(|e| BackendError::Backend(e.to_string()))?;
        let mut services = Vec::new();
        if st.current.is_some() || st.container_id.is_some() {
            let (lifecycle, health) = match (st.container_id.is_some(), st.health) {
                (true, Health::Healthy) => (Lifecycle::Running, HealthState::Healthy),
                (true, Health::Starting) => (Lifecycle::Running, HealthState::Starting),
                (true, Health::Unhealthy) => (Lifecycle::Running, HealthState::Unhealthy),
                // A container the launcher reports but cannot reach is not a clean exit.
                (true, Health::Stopped) => (Lifecycle::Uncertain, HealthState::Unobserved),
                (false, _) => (Lifecycle::Exited, HealthState::Unobserved),
            };
            services.push(ServiceView {
                root_pid: None,
                scope: scope.clone(),
                generation: None,
                incarnation: st
                    .container_id
                    .as_deref()
                    .map(LocalProvider::incarnation_of),
                lifecycle,
                health,
                // The launcher keeps no exit for a stopped service, so none is invented.
                exit: None,
                note: st.note,
                disk: None,
            });
        }
        Ok(Snapshot {
            revision: 0,
            cursor: Cursor(0),
            services,
        })
    }

    fn events(&self, _scope: &Scope, _after: Cursor) -> Result<EventStream, BackendError> {
        Err(BackendError::Refused(Refusal::new(
            "events",
            "melt-local keeps no durable event journal",
            Some("events"),
        )))
    }

    fn logs(
        &self,
        incarnation: &IncarnationId,
        from: LogCursor,
    ) -> Result<LogStream, BackendError> {
        // Find the running container this incarnation names. The launcher keeps one log per container.
        let services_dir = self.runtime.root().join("services");
        let names: Vec<String> = std::fs::read_dir(&services_dir)
            .map(|d| {
                d.flatten()
                    .filter_map(|e| {
                        e.file_name()
                            .to_str()
                            .map(|s| s.trim_end_matches(".json").to_owned())
                    })
                    .collect()
            })
            .unwrap_or_default();
        for name in names {
            if self.current_incarnation(&name).as_ref() != Some(incarnation) {
                continue;
            }
            let tail = self
                .runtime
                .with_container(&name, |c| c.log_tail(LOG_TAIL_BYTES))
                .map_err(|e| BackendError::Backend(e.to_string()))?;
            let (tx, rx) = stream::<LogChunk>(2, Some(Duration::from_secs(30)));
            let gap = || StreamItem::Gap {
                snapshot_revision: 0,
                earliest_cursor: Cursor(0),
            };
            // A tail, not a replay: the segment is always 0 and the offset counts from the tail's first byte.
            if (from.segment, from.offset) == (0, 0) && !tail.is_empty() {
                let sent = tx.offer(
                    LogChunk {
                        incarnation: incarnation.clone(),
                        at: LogCursor {
                            segment: 0,
                            offset: 0,
                        },
                        text: tail,
                    },
                    gap(),
                );
                debug_assert_eq!(sent, Offer::Sent);
            }
            return Ok(rx);
        }
        Err(BackendError::Refused(Refusal::new(
            "incarnation",
            "no running container has this incarnation",
            None,
        )))
    }
}
