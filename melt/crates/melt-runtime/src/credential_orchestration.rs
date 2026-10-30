//! Credential orchestration: compose a service or worker start with a credential session.
//!
//! Plan: melt-runtime-credential-orchestration. Contract: `docs/design/runtime.md`, "Credential orchestration, as
//! implemented". The step list is `credential_start::steps_for`. Melt owns the composition only. CCSD owns
//! authorization (the [`SessionAuthority`] seam) and fastenv owns containment and the barrier (the [`ProcessHost`]
//! seam). Neither real wire exists yet, so this module is proven against fixtures only and every report says
//! [`Evidence::Advisory`] unless both seams claim otherwise.
//!
//! Rules this module enforces, each with a test in `tests/credential_orchestration.rs`:
//! - the mode is explicit (`none`, `file`, `ccsd-proxy`) and a capability the seams do not report is `Unsupported`,
//!   never replaced by a weaker mode;
//! - `ccsd-proxy` (and the `native-agent-proxy` profile) refuses any raw secret in files or the environment;
//! - a session is prepared per incarnation, activated only after the exact prepared incarnation is observed, and
//!   renewed only on a fresh observation of that same incarnation, so authority never lasts a whole deployment;
//! - the journal records intent before each step, so a caller that dies at any step leaves a record that
//!   [`Orchestrator::recover`] compensates, while the session also expires on its own;
//! - the journal and audit hold ids, steps and outcomes. They have no field for secret bytes.

use crate::credential_start::{steps_for, CredentialMode, StartStep};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

/// The most a bound session may be extended at once. CCSD enforces it as a hard ceiling (decision 4).
pub const SESSION_WINDOW_SECS: u64 = 60;
/// The renewal spacing. CCSD refuses sooner (decision 29), so the renewer does not ask sooner.
pub const RENEW_EVERY_SECS: u64 = 20;
/// A liveness observation older than this is not fresh (chapter 7).
pub const LIVENESS_MAX_AGE_SECS: u64 = 5;
/// Bounded retries of one compensation action. An unknown outcome counts as a failed attempt.
pub const COMPENSATION_ATTEMPTS: usize = 3;
/// Bounded polls waiting for the exact incarnation to exit during a drain.
pub const DRAIN_POLLS: usize = 5;

/// Whether the evidence behind a result is advisory (fixture or development host) or protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Evidence {
    Advisory,
    Protected,
}

/// Outcome of a call across a seam. `Unknown` is never retried blindly as the same step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    Refused(String),
    Failed(String),
    Unknown,
}
pub type CallResult<T> = Result<T, CallError>;

/// What the process host observed for one incarnation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcState {
    Prepared,
    Running,
    Exited,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub incarnation: String,
    pub state: ProcState,
    pub observed_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Healthy,
    /// Running with no probe declared: reported as running, never as healthy.
    RunningUnprobed,
    Failed,
}

/// Provider revocation state, kept apart from local denial (chapter 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Revocation {
    NotApplicable,
    Pending,
    Confirmed,
    Unsupported,
    Failed,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DenyOutcome {
    pub local_denied: bool,
    pub provider: Revocation,
}

/// An opaque single-use activation receipt. It is never journaled, audited or printed.
pub struct ActivationReceipt(pub Vec<u8>);
impl std::fmt::Debug for ActivationReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActivationReceipt(..)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HostCapabilities {
    /// The host serves the prepare barrier, attest, and durable receipt consumption.
    pub ccsd_proxy_activation: bool,
    /// The host can mount an explicit read-only credential file.
    pub file_delivery: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AuthorityCapabilities {
    pub sessions: bool,
}

impl HostCapabilities {
    /// fastenv's version 1 server as recorded in `service-seam.md` ("Credential activation", "Capability and
    /// refusal matrix"): no `attest`, no receipt wire message, and `file` refused. Everything is unsupported.
    pub const fn fastenv_v1_recorded() -> Self {
        Self {
            ccsd_proxy_activation: false,
            file_delivery: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServiceKey {
    pub deployment: String,
    pub service: String,
    pub generation: u64,
}
impl ServiceKey {
    /// The operation id: stable for one (deployment, service, generation), so a retry or a recovery addresses the
    /// same operation at every seam.
    pub fn operation(&self) -> Result<String, String> {
        for (n, v) in [("deployment", &self.deployment), ("service", &self.service)] {
            if v.is_empty()
                || !v
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(format!("{n} `{v}` must be non-empty [A-Za-z0-9_-]"));
            }
        }
        Ok(format!(
            "{}.{}.g{}",
            self.deployment, self.service, self.generation
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkloadKind {
    App,
    Worker,
}

/// The exposure a caller acknowledges for `file` mode.
#[derive(Debug, Clone, Copy)]
pub struct FileExposure {
    /// When the provider credential in the file stops working, if known.
    pub provider_expires_at: Option<u64>,
    /// What the provider can do to the credential after a copy.
    pub revocation: Revocation,
}

/// A start request. It names secret slots and files, never their bytes.
#[derive(Debug, Clone)]
pub struct StartRequest {
    pub key: ServiceKey,
    pub kind: WorkloadKind,
    pub profile: String,
    pub mode: CredentialMode,
    /// Declared credential slots (names).
    pub slots: Vec<String>,
    /// Secret files the caller would mount (host-side references, not contents).
    pub secret_files: Vec<String>,
    /// Environment variable names that would carry a raw secret.
    pub secret_env: Vec<String>,
    pub file_exposure: Option<FileExposure>,
    pub workload_digest: [u8; 32],
    pub local_lifetime_secs: u64,
    pub job_deadline: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// A required capability is not observed. Nothing changed.
    Unsupported {
        field: String,
        capability: &'static str,
        reason: String,
    },
    /// The request breaks a rule. Nothing changed.
    Refused { field: String, reason: String },
    /// A step failed and the compensation ran.
    Failed {
        step: StartStep,
        reason: String,
        compensation: CompensationReport,
    },
    /// Test seam: the caller "died" here. No compensation ran.
    Crashed { step: StartStep, when: CrashWhen },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashWhen {
    /// Intent journaled, effect not executed.
    Before,
    /// Effect executed, completion not journaled.
    After,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompensationReport {
    pub session_denied: Option<bool>,
    pub provider_revocation: Option<Revocation>,
    pub incarnation_stopped: Option<bool>,
    pub reservation_released: bool,
    /// True only when nothing is left to clean up.
    pub clean: bool,
}

/// What a start leaves behind that cannot be recalled, said plainly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExposureRecord {
    pub mode: CredentialMode,
    pub copied_file: bool,
    pub provider_expires_at: Option<u64>,
    pub revocation: Revocation,
    pub limits: Vec<String>,
}
impl ExposureRecord {
    fn for_request(req: &StartRequest) -> Self {
        let mut limits = Vec::new();
        let (copied_file, provider_expires_at, revocation) = match req.mode {
            CredentialMode::None => (false, None, Revocation::NotApplicable),
            CredentialMode::ExplicitFile => {
                let e = req.file_exposure.expect("validated");
                limits.push("file mode: a read-only file exposes plaintext to its reader".into());
                limits.push("unmounting destroys access through the mount, not any copy".into());
                limits.push(match e.provider_expires_at {
                    Some(t) => format!("a copy stays valid until provider expiry at {t}"),
                    None => "provider expiry unknown: a copy may stay valid indefinitely".into(),
                });
                limits.push("this record makes no CCSD or P10 claim".into());
                (true, e.provider_expires_at, e.revocation)
            }
            CredentialMode::CcsdProxy => {
                limits.push("local denial is not provider revocation".into());
                limits
                    .push("revocation is reported apart: pending, confirmed or unsupported".into());
                (false, None, Revocation::Pending)
            }
        };
        Self {
            mode: req.mode,
            copied_file,
            provider_expires_at,
            revocation,
            limits,
        }
    }
}

/// One audit line. The fields are ids and words. There is no field for secret bytes or a receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub seq: u64,
    pub operation: String,
    pub deployment: String,
    pub service: String,
    pub generation: u64,
    pub kind: WorkloadKind,
    pub mode: CredentialMode,
    pub incarnation: Option<String>,
    pub session: Option<String>,
    pub step: String,
    pub outcome: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpState {
    Starting,
    Running,
    Compensating,
    Compensated,
    /// Compensation could not finish. The reservation is retained.
    Unclean,
    Stopped,
}
impl OpState {
    fn open(self) -> bool {
        matches!(self, Self::Starting | Self::Compensating | Self::Unclean)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalRecord {
    pub operation: String,
    pub deployment: String,
    pub service: String,
    pub generation: u64,
    pub kind: WorkloadKind,
    pub mode: CredentialMode,
    pub state: OpState,
    pub pending: Option<StartStep>,
    pub completed: Vec<StartStep>,
    pub incarnation: Option<String>,
    pub session: Option<String>,
    pub reservation: bool,
    pub exposure: ExposureRecord,
    pub audit: Vec<AuditRecord>,
}

/// File-per-operation journal: temp file, fsync, rename. Intent is saved before each step.
pub struct Journal {
    dir: PathBuf,
}
impl Journal {
    pub fn open(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }
    fn path(&self, op: &str) -> PathBuf {
        self.dir.join(format!("{op}.json"))
    }
    pub fn save(&self, rec: &JournalRecord) -> std::io::Result<()> {
        let tmp = self.dir.join(format!(".{}.tmp", rec.operation));
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(rec).map_err(std::io::Error::other)?)?;
        f.sync_all()?;
        fs::rename(&tmp, self.path(&rec.operation))?;
        if let Ok(d) = fs::File::open(&self.dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }
    pub fn load(&self, op: &str) -> std::io::Result<Option<JournalRecord>> {
        match fs::read(self.path(op)) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(std::io::Error::other),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub fn all(&self) -> std::io::Result<Vec<JournalRecord>> {
        let mut out = Vec::new();
        for e in fs::read_dir(&self.dir)? {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == "json") {
                out.push(serde_json::from_slice(&fs::read(&p)?).map_err(std::io::Error::other)?);
            }
        }
        out.sort_by(|a: &JournalRecord, b| a.operation.cmp(&b.operation));
        Ok(out)
    }
}

/// CCSD side. Session ids are never reused across incarnations.
pub trait SessionAuthority {
    fn capabilities(&self) -> AuthorityCapabilities;
    fn evidence(&self) -> Evidence {
        Evidence::Advisory
    }
    /// Create an inactive session with a finite expiry. `operation` is the idempotency key.
    fn prepare(&mut self, operation: &str, req: &PrepareSession) -> CallResult<PreparedSession>;
    /// Ask CCSD to bind the session to the prepared incarnation. The caller supplies an intent, never evidence.
    fn bind(&mut self, session: &str, incarnation: &str) -> CallResult<ActivationReceipt>;
    /// Extend a bound session on a fresh observation of the same incarnation. Returns the new local expiry.
    fn renew(&mut self, session: &str, observed: &Observation) -> CallResult<u64>;
    /// Deny the session durably. Local denial is reported apart from provider revocation.
    fn deny(&mut self, session: &str) -> CallResult<DenyOutcome>;
    /// The session prepared for this operation, if any (recovery after a crash before it was journaled).
    fn lookup(&mut self, operation: &str) -> CallResult<Option<String>>;
}
#[derive(Debug, Clone)]
pub struct PrepareSession {
    pub deployment: String,
    pub service: String,
    pub generation: u64,
    pub workload_digest: [u8; 32],
    pub slots: Vec<String>,
    pub local_lifetime_secs: u64,
    pub job_deadline: Option<u64>,
    pub now: u64,
}
#[derive(Debug, Clone)]
pub struct PreparedSession {
    pub id: String,
    pub expires_at: u64,
}

/// fastenv side.
pub trait ProcessHost {
    fn capabilities(&self) -> HostCapabilities;
    fn evidence(&self) -> Evidence {
        Evidence::Advisory
    }
    fn reserve(&mut self, operation: &str) -> CallResult<()>;
    /// Idempotent: releasing an operation with no reservation succeeds.
    fn release_reservation(&mut self, operation: &str) -> CallResult<()>;
    fn bind_resources(
        &mut self,
        operation: &str,
        mode: CredentialMode,
        slots: &[String],
    ) -> CallResult<()>;
    /// Start the held barrier process. The application has not run. Returns the incarnation id.
    fn prepare_process(
        &mut self,
        operation: &str,
        mode: CredentialMode,
        session: Option<&str>,
    ) -> CallResult<String>;
    fn observe(&mut self, incarnation: &str) -> CallResult<Observation>;
    fn consume_activation(
        &mut self,
        incarnation: &str,
        receipt: &ActivationReceipt,
    ) -> CallResult<()>;
    fn release_barrier(&mut self, incarnation: &str) -> CallResult<()>;
    fn await_ready(&mut self, incarnation: &str) -> CallResult<Readiness>;
    /// Stop the exact incarnation. A service name never stands in for it.
    fn stop(&mut self, incarnation: &str) -> CallResult<()>;
    /// The incarnation prepared for this operation, if any.
    fn lookup(&mut self, operation: &str) -> CallResult<Option<String>>;
}

/// A started service. It holds ids and times, never credential material.
#[derive(Debug, Clone)]
pub struct RunningService {
    pub key: ServiceKey,
    pub kind: WorkloadKind,
    pub mode: CredentialMode,
    pub operation: String,
    pub incarnation: String,
    pub session: Option<String>,
    pub session_expires_at: Option<u64>,
    pub next_renew_at: Option<u64>,
    pub readiness: Readiness,
    pub exposure: ExposureRecord,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenewOutcome {
    NotApplicable,
    NotDue,
    Renewed {
        expires_at: u64,
    },
    /// No fresh observation of the same incarnation. Nothing was extended, so authority ends at its own expiry.
    Skipped {
        reason: String,
    },
    /// The incarnation is gone or CCSD refused. The session was denied and the service torn down.
    Ended {
        reason: String,
        compensation: CompensationReport,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub compensated: Vec<String>,
    pub unclean: Vec<String>,
    /// Running operations are left alone. The caller reconciles them against the provider snapshot.
    pub running: Vec<String>,
}

pub struct Orchestrator<'a, H: ProcessHost, A: SessionAuthority> {
    host: &'a mut H,
    authority: &'a mut A,
    journal: Journal,
    crash: Option<(StartStep, CrashWhen)>,
}

impl<'a, H: ProcessHost, A: SessionAuthority> Orchestrator<'a, H, A> {
    pub fn new(host: &'a mut H, authority: &'a mut A, journal: Journal) -> Self {
        Self {
            host,
            authority,
            journal,
            crash: None,
        }
    }
    /// Test seam: act as if the caller died at this point of the next start. Not used by any shipped path.
    #[doc(hidden)]
    pub fn crash_at(&mut self, step: StartStep, when: CrashWhen) {
        self.crash = Some((step, when));
    }

    /// Validate a request against the rules and the observed capabilities. It changes nothing.
    pub fn preflight(&self, req: &StartRequest) -> Result<(), StartError> {
        req.key.operation().map_err(|reason| StartError::Refused {
            field: "key".into(),
            reason,
        })?;
        let refuse = |field: &str, reason: &str| StartError::Refused {
            field: field.into(),
            reason: reason.into(),
        };
        let p10_profile = req.profile == "native-agent-proxy";
        let raw = !req.secret_files.is_empty() || !req.secret_env.is_empty();
        match req.mode {
            CredentialMode::None => {
                if raw || !req.slots.is_empty() {
                    return Err(refuse(
                        "credentials.mode",
                        "mode none carries no slot, file or environment secret",
                    ));
                }
                if p10_profile {
                    return Err(refuse("profile", "native-agent-proxy requires ccsd-proxy"));
                }
            }
            CredentialMode::ExplicitFile => {
                if p10_profile || req.profile == "ci-isolated" {
                    return Err(refuse(
                        "credentials.mode",
                        "file mode exposes plaintext and is unsuitable for CCSD P10 secrecy",
                    ));
                }
                if req.file_exposure.is_none() {
                    return Err(refuse(
                        "credentials.file_exposure",
                        "file mode needs an explicit exposure record (provider expiry and revocation)",
                    ));
                }
                if !self.host.capabilities().file_delivery {
                    return Err(StartError::Unsupported {
                        field: "credentials.mode".into(),
                        capability: "file_delivery",
                        reason: "the process host does not report file delivery".into(),
                    });
                }
            }
            CredentialMode::CcsdProxy => {
                if raw {
                    return Err(refuse(
                        "credentials.mode",
                        "ccsd-proxy refuses raw secrets in files and environment: no fallback to a copied credential",
                    ));
                }
                if req.local_lifetime_secs == 0 || req.local_lifetime_secs > SESSION_WINDOW_SECS {
                    return Err(refuse(
                        "credentials.lifetime",
                        "the session window is 1 to 60 seconds",
                    ));
                }
                if req.workload_digest == [0u8; 32] {
                    return Err(refuse("workload_digest", "an all-zero digest is refused"));
                }
                if !self.host.capabilities().ccsd_proxy_activation {
                    return Err(StartError::Unsupported {
                        field: "credentials.mode".into(),
                        capability: "ccsd_proxy_activation",
                        reason: "the process host does not serve the barrier, attest and receipt consumption"
                            .into(),
                    });
                }
                if !self.authority.capabilities().sessions {
                    return Err(StartError::Unsupported {
                        field: "credentials.mode".into(),
                        capability: "ccsd_sessions",
                        reason: "the session authority does not report prepare, bind and renew"
                            .into(),
                    });
                }
            }
        }
        Ok(())
    }

    fn audit(rec: &mut JournalRecord, step: &str, outcome: &str) {
        let seq = rec.audit.len() as u64 + 1;
        rec.audit.push(AuditRecord {
            seq,
            operation: rec.operation.clone(),
            deployment: rec.deployment.clone(),
            service: rec.service.clone(),
            generation: rec.generation,
            kind: rec.kind,
            mode: rec.mode,
            incarnation: rec.incarnation.clone(),
            session: rec.session.clone(),
            step: step.into(),
            outcome: outcome.into(),
        });
    }
    fn save(&self, rec: &JournalRecord) -> Result<(), String> {
        self.journal
            .save(rec)
            .map_err(|e| format!("journal write failed: {e}"))
    }

    /// Run one start: preflight, reserve, prepare, bind, activate, ready, record.
    pub fn start(&mut self, req: &StartRequest, now: u64) -> Result<RunningService, StartError> {
        self.preflight(req)?;
        let op = req.key.operation().expect("preflight checked");
        if let Ok(Some(_)) = self.journal.load(&op) {
            return Err(StartError::Refused {
                field: "key".into(),
                reason: format!(
                    "operation {op} is already journaled: recover it or use a new generation"
                ),
            });
        }
        let mut rec = JournalRecord {
            operation: op.clone(),
            deployment: req.key.deployment.clone(),
            service: req.key.service.clone(),
            generation: req.key.generation,
            kind: req.kind,
            mode: req.mode,
            state: OpState::Starting,
            pending: None,
            completed: Vec::new(),
            incarnation: None,
            session: None,
            reservation: false,
            exposure: ExposureRecord::for_request(req),
            audit: Vec::new(),
        };
        Self::audit(&mut rec, "journal", "created");
        self.save(&rec).map_err(|reason| StartError::Refused {
            field: "journal".into(),
            reason,
        })?;
        let mut receipt: Option<ActivationReceipt> = None;
        let mut readiness = Readiness::Healthy;
        let mut session_expires_at = None;
        for step in steps_for(req.mode) {
            rec.pending = Some(step);
            if let Err(reason) = self.save(&rec) {
                return Err(self.fail(&mut rec, step, reason));
            }
            if self.crash == Some((step, CrashWhen::Before)) {
                return Err(StartError::Crashed {
                    step,
                    when: CrashWhen::Before,
                });
            }
            let done = self.effect(
                step,
                req,
                &op,
                now,
                &mut rec,
                &mut receipt,
                &mut readiness,
                &mut session_expires_at,
            );
            if let Err(reason) = done {
                Self::audit(&mut rec, &format!("{step:?}"), &format!("failed: {reason}"));
                return Err(self.fail(&mut rec, step, reason));
            }
            if self.crash == Some((step, CrashWhen::After)) {
                return Err(StartError::Crashed {
                    step,
                    when: CrashWhen::After,
                });
            }
            rec.completed.push(step);
            rec.pending = None;
            Self::audit(&mut rec, &format!("{step:?}"), "ok");
            if let Err(reason) = self.save(&rec) {
                return Err(self.fail(&mut rec, step, reason));
            }
        }
        let incarnation = rec.incarnation.clone().expect("prepared");
        let evidence = if self.host.evidence() == Evidence::Protected
            && self.authority.evidence() == Evidence::Protected
        {
            Evidence::Protected
        } else {
            Evidence::Advisory
        };
        Ok(RunningService {
            key: req.key.clone(),
            kind: req.kind,
            mode: req.mode,
            operation: op,
            incarnation,
            session: rec.session.clone(),
            session_expires_at,
            next_renew_at: (req.mode == CredentialMode::CcsdProxy)
                .then_some(now + RENEW_EVERY_SECS),
            readiness,
            exposure: rec.exposure.clone(),
            evidence,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn effect(
        &mut self,
        step: StartStep,
        req: &StartRequest,
        op: &str,
        now: u64,
        rec: &mut JournalRecord,
        receipt: &mut Option<ActivationReceipt>,
        readiness: &mut Readiness,
        session_expires_at: &mut Option<u64>,
    ) -> Result<(), String> {
        let call = |e: CallError| match e {
            CallError::Refused(r) => format!("refused: {r}"),
            CallError::Failed(r) => format!("failed: {r}"),
            CallError::Unknown => "unknown outcome".to_string(),
        };
        match step {
            StartStep::Preflight => self.preflight(req).map_err(|e| format!("{e:?}")),
            StartStep::Reserve => {
                self.host.reserve(op).map_err(call)?;
                rec.reservation = true;
                Ok(())
            }
            StartStep::PrepareSession => {
                let prepared = self
                    .authority
                    .prepare(
                        op,
                        &PrepareSession {
                            deployment: req.key.deployment.clone(),
                            service: req.key.service.clone(),
                            generation: req.key.generation,
                            workload_digest: req.workload_digest,
                            slots: req.slots.clone(),
                            local_lifetime_secs: req.local_lifetime_secs,
                            job_deadline: req.job_deadline,
                            now,
                        },
                    )
                    .map_err(call)?;
                rec.session = Some(prepared.id.clone());
                if self
                    .journal
                    .all()
                    .map_err(|e| e.to_string())?
                    .iter()
                    .any(|r| r.operation != op && r.session.as_deref() == Some(&prepared.id))
                {
                    return Err("session id reuse across incarnations".into());
                }
                let cap = req.job_deadline.map_or(u64::MAX, |d| d);
                if prepared.expires_at <= now
                    || prepared.expires_at > now + SESSION_WINDOW_SECS
                    || prepared.expires_at > cap
                {
                    return Err("prepared session expiry is not finite and bounded".into());
                }
                *session_expires_at = Some(prepared.expires_at);
                Ok(())
            }
            StartStep::BindResources => self
                .host
                .bind_resources(op, req.mode, &req.slots)
                .map_err(call),
            StartStep::PrepareProcess => {
                let inc = self
                    .host
                    .prepare_process(op, req.mode, rec.session.as_deref())
                    .map_err(call)?;
                rec.incarnation = Some(inc);
                Ok(())
            }
            StartStep::ObservePrepared => {
                let inc = rec.incarnation.clone().expect("prepared");
                let o = self.host.observe(&inc).map_err(call)?;
                let fresh = o.observed_at <= now && now - o.observed_at <= LIVENESS_MAX_AGE_SECS;
                if o.incarnation != inc || o.state != ProcState::Prepared || !fresh {
                    return Err("the exact incarnation is not observed prepared and fresh".into());
                }
                Ok(())
            }
            StartStep::BindSession => {
                let inc = rec.incarnation.clone().expect("prepared");
                let s = rec.session.clone().expect("session");
                *receipt = Some(self.authority.bind(&s, &inc).map_err(call)?);
                Ok(())
            }
            StartStep::ConsumeActivation => {
                let inc = rec.incarnation.clone().expect("prepared");
                let r = receipt.take().ok_or("no activation receipt")?;
                self.host.consume_activation(&inc, &r).map_err(call)
            }
            StartStep::ReleaseBarrier => {
                let inc = rec.incarnation.clone().expect("prepared");
                self.host.release_barrier(&inc).map_err(call)
            }
            StartStep::AwaitReadiness => {
                let inc = rec.incarnation.clone().expect("prepared");
                *readiness = self.host.await_ready(&inc).map_err(call)?;
                if *readiness == Readiness::Failed {
                    return Err("readiness gate failed".into());
                }
                Ok(())
            }
            StartStep::RecordDesiredObserved => {
                rec.state = OpState::Running;
                Ok(())
            }
        }
    }

    fn fail(&mut self, rec: &mut JournalRecord, step: StartStep, reason: String) -> StartError {
        let compensation = self.compensate(rec, OpState::Compensated);
        StartError::Failed {
            step,
            reason,
            compensation,
        }
    }

    /// Bounded deny, drain and cleanup. Order: deny the session first (authority ends before shutdown), then stop
    /// the exact incarnation and wait for its exit, then release the reservation only when both are clean.
    fn compensate(&mut self, rec: &mut JournalRecord, done: OpState) -> CompensationReport {
        rec.state = OpState::Compensating;
        let _ = self.save(rec);
        let op = rec.operation.clone();
        let mut clean = true;
        if rec.session.is_none() && rec.mode == CredentialMode::CcsdProxy {
            match self.authority.lookup(&op) {
                Ok(s) => rec.session = s,
                Err(_) => clean = false,
            }
        }
        let mut session_denied = None;
        let mut provider_revocation = None;
        if let Some(s) = rec.session.clone() {
            let mut ok = false;
            for _ in 0..COMPENSATION_ATTEMPTS {
                if let Ok(o) = self.authority.deny(&s) {
                    if o.local_denied {
                        provider_revocation = Some(o.provider);
                        ok = true;
                        break;
                    }
                }
            }
            session_denied = Some(ok);
            clean &= ok;
            if let Some(r) = provider_revocation {
                rec.exposure.revocation = r;
            }
            Self::audit(
                rec,
                "DenySession",
                if ok { "denied" } else { "deny failed" },
            );
        }
        if rec.incarnation.is_none() {
            match self.host.lookup(&op) {
                Ok(i) => rec.incarnation = i,
                Err(_) => clean = false,
            }
        }
        let mut incarnation_stopped = None;
        if let Some(i) = rec.incarnation.clone() {
            let mut stopped = false;
            for _ in 0..COMPENSATION_ATTEMPTS {
                if self.host.stop(&i).is_ok() {
                    for _ in 0..DRAIN_POLLS {
                        if matches!(
                            self.host.observe(&i),
                            Ok(Observation {
                                state: ProcState::Exited,
                                ..
                            })
                        ) {
                            stopped = true;
                            break;
                        }
                    }
                    if stopped {
                        break;
                    }
                }
            }
            incarnation_stopped = Some(stopped);
            clean &= stopped;
            Self::audit(
                rec,
                "StopExactIncarnation",
                if stopped {
                    "exited"
                } else {
                    "not confirmed exited"
                },
            );
        }
        // Release is idempotent per operation: a crash after `reserve` and before its journal write leaves
        // `rec.reservation` false, so the release is always attempted once everything else is clean.
        let mut reservation_released = false;
        if clean && self.host.release_reservation(&op).is_ok() {
            rec.reservation = false;
            reservation_released = true;
        }
        clean &= reservation_released;
        rec.state = if clean { done } else { OpState::Unclean };
        rec.pending = None;
        Self::audit(
            rec,
            "RetainReservationUntilClean",
            if clean { "clean" } else { "retained" },
        );
        let _ = self.save(rec);
        CompensationReport {
            session_denied,
            provider_revocation,
            incarnation_stopped,
            reservation_released,
            clean,
        }
    }

    /// Renew the session of a running `ccsd-proxy` service. Only a fresh observation of the same incarnation
    /// extends it, and never past the job deadline, so authority never lasts a whole deployment on its own.
    pub fn renew(
        &mut self,
        svc: &mut RunningService,
        job_deadline: Option<u64>,
        now: u64,
    ) -> RenewOutcome {
        if svc.mode != CredentialMode::CcsdProxy {
            return RenewOutcome::NotApplicable;
        }
        if svc.next_renew_at.is_some_and(|t| now < t) {
            return RenewOutcome::NotDue;
        }
        let session = svc.session.clone().expect("proxy has a session");
        let obs = match self.host.observe(&svc.incarnation) {
            Ok(o) => o,
            Err(_) => {
                return RenewOutcome::Skipped {
                    reason: "no observation: nothing extended".into(),
                }
            }
        };
        let end = |this: &mut Self, svc: &RunningService, reason: &str| {
            let mut rec = this
                .journal
                .load(&svc.operation)
                .ok()
                .flatten()
                .expect("journaled");
            let compensation = this.compensate(&mut rec, OpState::Stopped);
            RenewOutcome::Ended {
                reason: reason.into(),
                compensation,
            }
        };
        if obs.incarnation != svc.incarnation || obs.state == ProcState::Exited {
            return end(self, svc, "incarnation exited or changed");
        }
        let fresh = obs.observed_at <= now && now - obs.observed_at <= LIVENESS_MAX_AGE_SECS;
        if obs.state != ProcState::Running || !fresh {
            return RenewOutcome::Skipped {
                reason: "observation is not fresh running liveness: nothing extended".into(),
            };
        }
        match self.authority.renew(&session, &obs) {
            Ok(exp)
                if exp > now
                    && exp <= now + SESSION_WINDOW_SECS
                    && job_deadline.is_none_or(|d| exp <= d) =>
            {
                svc.session_expires_at = Some(exp);
                svc.next_renew_at = Some(now + RENEW_EVERY_SECS);
                RenewOutcome::Renewed { expires_at: exp }
            }
            Ok(_) => end(self, svc, "authority returned an unbounded expiry"),
            Err(CallError::Unknown) | Err(CallError::Failed(_)) => RenewOutcome::Skipped {
                reason: "renewal not confirmed: nothing extended".into(),
            },
            Err(CallError::Refused(r)) => end(self, svc, &format!("renewal refused: {r}")),
        }
    }

    /// Stop a running service: deny the session first, then stop the exact incarnation and wait for its exit.
    pub fn stop(&mut self, svc: &RunningService) -> Result<CompensationReport, String> {
        let mut rec = self
            .journal
            .load(&svc.operation)
            .map_err(|e| e.to_string())?
            .ok_or("operation is not journaled")?;
        Ok(self.compensate(&mut rec, OpState::Stopped))
    }

    /// Rollout: start the new incarnation with a fresh session, and retire the old one only after the new one
    /// passed its readiness gate. If the new start fails, the old service is untouched.
    pub fn replace(
        &mut self,
        old: &RunningService,
        req: &StartRequest,
        now: u64,
    ) -> Result<(RunningService, CompensationReport), StartError> {
        let new = self.start(req, now)?;
        if new.session.is_some() && new.session == old.session {
            let mut rec = self.journal.load(&new.operation).ok().flatten().unwrap();
            let report = self.compensate(&mut rec, OpState::Compensated);
            return Err(StartError::Failed {
                step: StartStep::PrepareSession,
                reason: "a new incarnation must have a fresh session".into(),
                compensation: report,
            });
        }
        let retired = self.stop(old).map_err(|reason| StartError::Refused {
            field: "old".into(),
            reason,
        })?;
        Ok((new, retired))
    }

    /// After a restart of the caller: compensate every open operation. A running one is left for the provider
    /// snapshot reconcile. Nothing here revives a session or activates a second process.
    pub fn recover(&mut self) -> Result<RecoveryReport, String> {
        let mut report = RecoveryReport::default();
        for mut rec in self.journal.all().map_err(|e| e.to_string())? {
            if rec.state == OpState::Running {
                report.running.push(rec.operation.clone());
            } else if rec.state.open() {
                let c = self.compensate(&mut rec, OpState::Compensated);
                if c.clean {
                    report.compensated.push(rec.operation.clone());
                } else {
                    report.unclean.push(rec.operation.clone());
                }
            }
        }
        Ok(report)
    }

    /// Every session id this journal has ever held, to prove no id was reused.
    pub fn sessions_seen(&self) -> Result<BTreeSet<String>, String> {
        Ok(self
            .journal
            .all()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter_map(|r| r.session)
            .collect())
    }
}
