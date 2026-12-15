//! Long-running application services on the native provider: start one, observe its phase and health, read its
//! log, stop the exact incarnation.
//!
//! Plan: platform-customer-deploy-executor. Canonical: `melt/docs/design/runtime.md` ("Application services for a
//! hosting product, as implemented") and `crates/fastenv/docs/service-seam.md`.
//!
//! [`AppHost`] is Melt's own seam, as [`crate::native_job::JobHost`] is for bounded jobs. Its types name no fastenv
//! type, so a hosting product such as Platform links `melt-runtime` and nothing else. [`NativeJobs`] implements it
//! over a `fastenv::backend::Backend` (the real wire client, or a double).
//!
//! Rules this file keeps, shared with `native_job`:
//! - Every request ID derives from the session, the service and the step. A retry resends the same request, and the
//!   provider returns the stored operation. A service is never started twice.
//! - [`AppHost::start`] admits the whole plan against the provider's capabilities before any side effect. A field
//!   the provider has not proven (a profile, an ingress endpoint, a readiness probe, a volume) is
//!   [`JobError::Unsupported`], naming the field and the missing capability. Nothing falls back to a weaker
//!   profile, to another provider, or to a launcher.
//! - Credential mode `none` only. A mode that needs activation is refused, because this module runs no activation.
//! - Every stop names the exact incarnation the provider allocated. A service name never stands in for it.
//! - Health is the provider's. A service with no probe reports [`AppHealth::Unobserved`], never healthy.
//!
//! Evidence: `tests/native_app.rs` runs it against the stateful provider fixture (advisory). No container ran.

use crate::native_job::{
    JobCapabilities, JobError, JobExit, JobHost, JobPhase, JobStart, NativeJobs,
};
use fastenv::backend::{
    Credentials, ExitView, HealthState, ImageRef, Lifecycle, Limits, NetworkSpec, ReadinessProbe,
    ServiceSpec, VolumeMount,
};
use std::collections::BTreeMap;

/// A volume mounted writable into a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppVolume {
    /// The provider's volume name. The caller derives it, so one tenant's name is never another's.
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppProbe {
    Tcp { port: u16 },
    Http { port: u16, path: String },
}

/// One application service. Every field is the same on every attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct AppSpec {
    /// The provider service name (1 to 64 of `[A-Za-z0-9_-]`).
    pub id: String,
    pub image_repository: String,
    /// `sha256:` and 64 hex characters. A tag never names an image.
    pub image_digest: String,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub profile: String,
    /// Operator-declared endpoint names. Empty means no network.
    pub egress: Vec<String>,
    /// Operator-declared ingress endpoint names. Empty means none is opened.
    pub ingress: Vec<String>,
    pub memory_bytes: u64,
    pub cpus: Option<f64>,
    pub pids: Option<u64>,
    /// Set for a bounded job such as a seed run. `None` for a service that runs until it is stopped.
    pub wall_clock_secs: Option<u64>,
    pub volumes: Vec<AppVolume>,
    pub readiness: Option<AppProbe>,
    /// The credential mode the service needs: `none`, or a mode the provider offers such as `ccsd-proxy`. A mode
    /// other than `none` is admitted only when the provider lists it, and the service runs only if the activation
    /// consumed a receipt, so it never runs without the credential it was promised.
    pub credentials_mode: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppHealth {
    Starting,
    Healthy,
    Unhealthy,
    /// The provider does not observe health for this service.
    Unobserved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppObservation {
    pub phase: JobPhase,
    pub incarnation: Option<String>,
    pub health: AppHealth,
    pub exit: Option<JobExit>,
    pub note: Option<String>,
}

impl AppObservation {
    /// True while a process of the service may still run. `Uncertain` counts: nobody knows it ended.
    pub fn alive(&self) -> bool {
        matches!(
            self.phase,
            JobPhase::Starting | JobPhase::Running | JobPhase::Stopping | JobPhase::Uncertain
        )
    }
}

/// Melt's seam for application services. Every call names the service by its stable ID.
pub trait AppHost: Send + Sync {
    fn capabilities(&self) -> Result<JobCapabilities, JobError>;
    /// Check the spec against the provider's capabilities and send nothing. A caller admits a whole plan with this
    /// before it starts the first service.
    fn admit(&self, spec: &AppSpec) -> Result<(), JobError>;
    /// Start the service. A repeat of the same `id` and body returns the same incarnation and starts nothing.
    fn start(&self, spec: &AppSpec) -> Result<JobStart, JobError>;
    fn observe(&self, id: &str) -> Result<AppObservation, JobError>;
    /// The service's log, at most [`crate::native_job::MAX_LOG_BYTES`].
    fn logs(&self, incarnation: &str) -> Result<String, JobError>;
    /// Stop the exact incarnation. A repeat is harmless.
    fn stop(&self, id: &str, incarnation: &str, grace_secs: u64) -> Result<(), JobError>;
}

fn wire_spec(spec: &AppSpec) -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: spec.image_repository.clone(),
            digest: spec.image_digest.clone(),
        },
        command: spec.command.clone(),
        env: spec.env.clone(),
        network: NetworkSpec {
            egress: spec.egress.clone(),
            ingress: spec.ingress.clone(),
        },
        limits: Limits {
            memory_bytes: Some(spec.memory_bytes),
            cpus: spec.cpus,
            pids: spec.pids,
            disk_bytes: None,
            wall_clock_secs: spec.wall_clock_secs,
        },
        tier: "grant".into(),
        profile: spec.profile.clone(),
        credentials: Credentials {
            mode: spec.credentials_mode.clone(),
        },
        volumes: spec
            .volumes
            .iter()
            .map(|v| VolumeMount {
                name: v.name.clone(),
                path: v.path.clone(),
                read_only: false,
                before_service: None,
            })
            .collect(),
        files: Vec::new(),
        readiness: spec.readiness.as_ref().map(|p| match p {
            AppProbe::Tcp { port } => ReadinessProbe::Tcp {
                port: *port,
                deadline_secs: None,
            },
            AppProbe::Http { port, path } => ReadinessProbe::Http {
                port: *port,
                path: path.clone(),
                deadline_secs: None,
            },
        }),
        incarnation_env: None,
        image_user: None,
    }
}

impl AppHost for NativeJobs {
    fn capabilities(&self) -> Result<JobCapabilities, JobError> {
        JobHost::capabilities(self)
    }

    fn admit(&self, spec: &AppSpec) -> Result<(), JobError> {
        self.admit_wire(&spec.id, &spec.credentials_mode, wire_spec(spec))
    }

    fn start(&self, spec: &AppSpec) -> Result<JobStart, JobError> {
        self.start_wire(&spec.id, &spec.credentials_mode, wire_spec(spec))
    }

    fn observe(&self, id: &str) -> Result<AppObservation, JobError> {
        let Some(v) = self.view_of(id)? else {
            return Ok(AppObservation {
                phase: JobPhase::Absent,
                incarnation: None,
                health: AppHealth::Unobserved,
                exit: None,
                note: None,
            });
        };
        let phase = match v.lifecycle {
            Lifecycle::Created
            | Lifecycle::Preparing
            | Lifecycle::Prepared
            | Lifecycle::Activating => JobPhase::Starting,
            Lifecycle::Running => JobPhase::Running,
            Lifecycle::Stopping => JobPhase::Stopping,
            Lifecycle::Exited => JobPhase::Exited,
            Lifecycle::Removed => JobPhase::Removed,
            Lifecycle::Failed => JobPhase::Failed,
            Lifecycle::Uncertain => JobPhase::Uncertain,
        };
        Ok(AppObservation {
            phase,
            incarnation: v.incarnation.as_ref().map(|i| i.to_string()),
            health: match v.health {
                HealthState::Starting => AppHealth::Starting,
                HealthState::Healthy => AppHealth::Healthy,
                HealthState::Unhealthy => AppHealth::Unhealthy,
                HealthState::Unobserved => AppHealth::Unobserved,
            },
            exit: v.exit.map(|e| match e {
                ExitView::Code(c) => JobExit::Code(c),
                ExitView::Signal(s) => JobExit::Signal(s),
                ExitView::Unobserved => JobExit::Unobserved,
            }),
            note: v.note.clone(),
        })
    }

    fn logs(&self, incarnation: &str) -> Result<String, JobError> {
        JobHost::logs(self, incarnation)
    }

    fn stop(&self, id: &str, incarnation: &str, grace_secs: u64) -> Result<(), JobError> {
        self.stop_wire(id, incarnation, grace_secs)
    }
}
