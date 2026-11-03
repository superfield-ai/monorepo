//! The native fastenv CI backend: one bounded toolchain job on the native provider
//! (`ctl-ci-fastenv-backend`, `docs/technical/ci-sandbox-backends.md`, "The native fastenv backend").
//!
//! [`run_native_ci_job`] is the native `confine_ci`. A docker job is an argv. A native job is a request to a
//! provider, so the entry point submits one job, observes the exact incarnation it was given and returns a
//! [`NativeCiOutcome`]. Rules this file keeps:
//!
//! - **No sibling-launch authority.** A request with `nested_containers` is admitted only on recursive nested
//!   scopes: when `HostCapabilities::nested` is `Supported` (the NestHost adapter, the launcher's `nest-scope` and
//!   the server's nested operations, `native_nest_wire`). Otherwise it is refused naming the missing piece.
//! - **Everything is admitted before a side effect.** The job runs as a mapped non-root uid. Every mount is on
//!   the approved list and no wider than approved. Every egress endpoint is approved and offered by the provider.
//!   Memory, storage, pids and the wall clock are bounded. A refusal names the field. Nothing falls back to
//!   docker or the host.
//! - **Green needs three facts.** The provider observed the exact incarnation exited with code 0, and a
//!   [`NativeReceipt`] binds that exit to the request's SHA, incarnation, profile, image digest and controller
//!   epoch. A missing exit, an unobserved exit, a receipt for another candidate and a job the provider lost are
//!   never green.
//! - **Cancel and deadline stop the exact incarnation.** An exit that is already observed wins over a late
//!   cancel. A stop the provider does not confirm is reported as such.
//! - **Restart safe.** The request id derives from the candidate and the epoch, so a restarted controller
//!   resends the same request and the provider starts nothing twice.
//!
//! The receipt is authenticated twice. The binding detects a replayed or mismatched receipt. An ES256 signature
//! under the operator-enrolled provider key ([`ProviderKey`], carried by [`NativeApproval`]) authenticates the
//! provider. No enrolled key, a key id that differs, and a forged signature are never green.
//!
//! **An unattested run is advisory.** Owner decision, 31 October 2026: protected proof is not required. When the
//! provider serves no receipt and no provider key is enrolled, the observed exit of the exact incarnation is
//! accepted and the evidence is labelled [`EvidenceTier::Advisory`]. It is never labelled protected. A receipt
//! that is served is still checked in full: a partial, replayed or forged receipt is `Unknown` by name, and with
//! a key enrolled a missing receipt is `Unknown` too.
//!
//! The adapter to fastenv's version 1 wire protocol is `native_wire.rs`. What this file does not claim: a real
//! toolchain image on the native server and a real kill of the controller process. See the design document,
//! "Not observed".

use crate::backend::{CiBackend, SandboxTier};
use crate::native_execution::ExecutionObservation;
use forge_core::StepConclusion;
use ring::digest;
use std::collections::BTreeSet;
use std::num::NonZeroU64;

/// The fastenv profile a bounded toolchain job asks for.
pub const NATIVE_CI_PROFILE: &str = "native-worker";
/// Seconds the provider gives a stopping job before it kills it.
pub const STOP_GRACE_SECS: u64 = 5;
/// Receipt format version.
pub const RECEIPT_VERSION: u32 = 1;

/// One mount of the job: a provider volume at a path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NativeMount {
    pub volume: String,
    pub path: String,
    pub read_only: bool,
}

/// The provider's receipt-signing key, as the operator enrolled it. The key comes from enrollment, never from
/// the provider's own reply, so a receipt is authenticated against a key the provider cannot choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderKey {
    pub key_id: String,
    /// An uncompressed P-256 point (65 bytes, leading 0x04). The signature is ES256 (fixed-size r||s).
    pub public_key: Vec<u8>,
}

/// The operator-approved mounts and endpoints. A request outside them is refused.
#[derive(Debug, Clone, Default)]
pub struct NativeApproval {
    pub mounts: Vec<NativeMount>,
    pub endpoints: Vec<String>,
    /// The enrolled receipt key. Without one no receipt can be authenticated, so no run is green.
    pub provider_key: Option<ProviderKey>,
}

/// Domain separation for the receipt signature.
pub const RECEIPT_SIGNATURE_CONTEXT: &[u8] = b"ctl-native-receipt-v1\0";

/// The authenticated caller the grant names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeGrant {
    pub principal: String,
    pub domain: String,
}

/// One CI job request.
#[derive(Debug, Clone)]
pub struct NativeCiRequest {
    /// The candidate commit the job tests.
    pub sha: String,
    pub grant: NativeGrant,
    pub controller_epoch: NonZeroU64,
    /// `sha256:<64 hex>`.
    pub image_digest: String,
    pub image_repository: String,
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    pub profile: String,
    pub mounts: Vec<NativeMount>,
    pub egress: Vec<String>,
    pub uid: u32,
    pub gid: u32,
    pub memory_bytes: u64,
    pub storage_bytes: u64,
    pub pids: Option<u64>,
    pub wall_clock_secs: u64,
    pub nested_containers: bool,
}

impl NativeCiRequest {
    /// The stable id of this request: the same candidate, image, command and epoch is the same job.
    pub fn job_id(&self) -> String {
        let mut parts: Vec<&str> = vec!["native-ci", &self.sha, &self.image_digest];
        let epoch = self.controller_epoch.to_string();
        parts.push(&epoch);
        parts.extend(self.command.iter().map(String::as_str));
        let hex = sha256_hex(&parts);
        format!("ci-{}", &hex[..32])
    }
}

/// What a provider reports of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPhase {
    Absent,
    Starting,
    Running,
    Stopping,
    Exited,
    Failed,
    Uncertain,
    Removed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostExit {
    Code(i32),
    Signal(i32),
    Unobserved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostObservation {
    pub phase: HostPhase,
    pub incarnation: Option<String>,
    pub exit: Option<HostExit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    Unsupported { field: String, reason: String },
    Unknown(String),
    Unavailable(String),
    Failed(String),
}

/// Whether the provider proves recursive nested scopes (`ctl-native-nested-real-run`). A job that asks for
/// `nested_containers` is admitted only on `Supported`. `Missing` names the first piece that is not there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestedSupport {
    Supported,
    Missing(String),
}

impl Default for NestedSupport {
    fn default() -> Self {
        NestedSupport::Missing("the provider does not prove nested scopes".into())
    }
}

/// What the provider proves it offers.
#[derive(Debug, Clone, Default)]
pub struct HostCapabilities {
    pub profiles: Vec<String>,
    pub endpoints: Vec<String>,
    pub mounts: bool,
    pub storage_limit: bool,
    pub user_mapping: bool,
    pub nested: NestedSupport,
}

/// The native provider interface, in ctl's words. Every call after `start` names the incarnation.
pub trait NativeCiHost {
    fn capabilities(&self) -> Result<HostCapabilities, HostError>;
    /// A repeat of the same job id returns the same incarnation and starts nothing.
    fn start(&self, id: &str, request: &NativeCiRequest) -> Result<String, HostError>;
    fn observe(&self, id: &str) -> Result<HostObservation, HostError>;
    /// The provider's receipt for the exact incarnation, if it has one.
    fn receipt(&self, incarnation: &str) -> Result<Option<Vec<u8>>, HostError>;
    fn stop(&self, id: &str, incarnation: &str, grace_secs: u64) -> Result<(), HostError>;
}

/// The receipt the job's exit is bound to. `binding` is a digest over every other field, so a receipt cannot be
/// replayed for another candidate, incarnation, profile, image or epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeReceipt {
    pub version: u32,
    pub sha: String,
    pub incarnation: String,
    pub profile: String,
    pub image_digest: String,
    pub controller_epoch: u64,
    pub exit_code: i32,
    pub binding: String,
    /// The enrolled key that signed `binding`.
    pub key_id: String,
    /// ES256 over [`RECEIPT_SIGNATURE_CONTEXT`] and `binding`, lowercase hex. Empty on an unsigned receipt.
    pub signature: String,
}

impl NativeReceipt {
    pub fn compute_binding(&self) -> String {
        let v = self.version.to_string();
        let e = self.controller_epoch.to_string();
        let c = self.exit_code.to_string();
        sha256_hex(&[
            "native-receipt",
            &v,
            &self.sha,
            &self.incarnation,
            &self.profile,
            &self.image_digest,
            &e,
            &c,
        ])
    }

    /// A sealed receipt for the given facts.
    pub fn seal(
        sha: &str,
        incarnation: &str,
        profile: &str,
        image_digest: &str,
        controller_epoch: u64,
        exit_code: i32,
    ) -> NativeReceipt {
        let mut r = NativeReceipt {
            version: RECEIPT_VERSION,
            sha: sha.into(),
            incarnation: incarnation.into(),
            profile: profile.into(),
            image_digest: image_digest.into(),
            controller_epoch,
            exit_code,
            binding: String::new(),
            key_id: String::new(),
            signature: String::new(),
        };
        r.binding = r.compute_binding();
        r
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::json!({
            "version": self.version, "sha": self.sha, "incarnation": self.incarnation,
            "profile": self.profile, "image_digest": self.image_digest,
            "controller_epoch": self.controller_epoch, "exit_code": self.exit_code,
            "binding": self.binding, "key_id": self.key_id, "signature": self.signature,
        })
        .to_string()
        .into_bytes()
    }

    pub fn parse(bytes: &[u8]) -> Result<NativeReceipt, String> {
        let v: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| format!("receipt is not JSON: {e}"))?;
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .map(str::to_string)
                .ok_or_else(|| format!("receipt lacks {k}"))
        };
        let n = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_i64())
                .ok_or_else(|| format!("receipt lacks {k}"))
        };
        Ok(NativeReceipt {
            version: n("version")? as u32,
            sha: s("sha")?,
            incarnation: s("incarnation")?,
            profile: s("profile")?,
            image_digest: s("image_digest")?,
            controller_epoch: n("controller_epoch")? as u64,
            exit_code: n("exit_code")? as i32,
            binding: s("binding")?,
            key_id: s("key_id").unwrap_or_default(),
            signature: s("signature").unwrap_or_default(),
        })
    }

    /// The bytes the provider signs.
    pub fn signed_message(&self) -> Vec<u8> {
        let mut m = RECEIPT_SIGNATURE_CONTEXT.to_vec();
        m.extend_from_slice(self.binding.as_bytes());
        m
    }

    /// Sign with the provider's key. Test builds only: ctl verifies receipts and never issues them.
    #[cfg(test)]
    pub(crate) fn signed_by(mut self, key_id: &str, pair: &ring::signature::EcdsaKeyPair) -> Self {
        let rng = ring::rand::SystemRandom::new();
        self.key_id = key_id.into();
        let sig = pair
            .sign(&rng, &self.signed_message())
            .expect("a test key signs");
        self.signature = hex(sig.as_ref());
        self
    }

    /// Why this receipt was not signed by the enrolled provider key. `None` means it was.
    pub fn authenticate(&self, key: &ProviderKey) -> Option<String> {
        #[cfg(test)]
        if defeat() == Defeat::AcceptAnySignature {
            return None;
        }
        if self.key_id != key.key_id {
            return Some(format!(
                "receipt is signed by key {:?}, not the enrolled provider key {:?}",
                self.key_id, key.key_id
            ));
        }
        let Some(sig) = unhex(&self.signature) else {
            return Some("receipt carries no usable signature".into());
        };
        let pk = ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            &key.public_key,
        );
        pk.verify(&self.signed_message(), &sig)
            .err()
            .map(|_| "receipt signature does not verify under the enrolled provider key".into())
    }

    /// Why this receipt does not belong to `request`'s job and `incarnation` exit `code`. `None` means it binds.
    pub fn mismatch(
        &self,
        request: &NativeCiRequest,
        incarnation: &str,
        code: i32,
    ) -> Option<String> {
        let check = |what: &str, ok: bool| {
            (!ok).then(|| format!("receipt {what} does not match the request"))
        };
        check("version", self.version == RECEIPT_VERSION)
            .or_else(|| check("sha", self.sha == request.sha))
            .or_else(|| check("incarnation", self.incarnation == incarnation))
            .or_else(|| check("profile", self.profile == request.profile))
            .or_else(|| check("image digest", self.image_digest == request.image_digest))
            .or_else(|| {
                check(
                    "controller epoch",
                    self.controller_epoch == request.controller_epoch.get(),
                )
            })
            .or_else(|| check("exit code", self.exit_code == code))
            .or_else(|| check("binding", self.binding == self.compute_binding()))
    }
}

/// What a finished (or refused) run is. Only [`NativeCiOutcome::Passed`] is green.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeCiOutcome {
    /// Exit 0 observed on the exact incarnation, with a receipt that binds.
    Passed(NativeCiEvidence),
    /// A non-zero exit observed on the exact incarnation, with a receipt that binds.
    Failed {
        code: i32,
        evidence: NativeCiEvidence,
    },
    /// The job was ended by a signal.
    Killed { signal: i32 },
    /// The provider ended or lost the job after it started. No exit exists.
    Interrupted(String),
    /// Refused before any side effect. Unsupported, never passed.
    Refused { field: String, reason: String },
    /// Nobody can say what became of the job: no exit, no receipt, a receipt that does not bind, an outcome
    /// the provider calls unknown.
    Unknown(String),
    /// The wall clock passed while the job lived. `stopped` is true only when the provider showed it ended.
    DeadlineExceeded { stopped: bool },
    /// Cancelled. `started` is false when cancellation came before any job existed.
    Cancelled { started: bool, stopped: bool },
}

/// The tier a native run's evidence is recorded at (owner decision, 31 October 2026: protected proof is not
/// required, a record names its true tier). There is deliberately no `Protected` variant here: this adapter
/// cannot prove a protected runner, so it can never label evidence that way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceTier {
    /// The exit is bound to a receipt that verifies under the enrolled provider key.
    Attested,
    /// The provider observed the exact incarnation's exit and served no receipt. Advisory evidence.
    Advisory,
}

impl EvidenceTier {
    /// The word a run record carries.
    pub fn label(self) -> &'static str {
        match self {
            EvidenceTier::Attested => "attested",
            EvidenceTier::Advisory => "advisory",
        }
    }
}

/// The exact facts a green or failed run is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCiEvidence {
    /// How the exit was proved. An unattested run is `Advisory`, never anything stronger.
    pub tier: EvidenceTier,
    pub sha: String,
    pub incarnation: String,
    pub profile: String,
    pub image_digest: String,
    pub controller_epoch: u64,
    pub exit_code: i32,
    pub uid: u32,
    pub gid: u32,
}

impl NativeCiOutcome {
    pub fn is_green(&self) -> bool {
        matches!(self, NativeCiOutcome::Passed(_))
    }

    /// The step conclusion. Every outcome but a bound exit 0 fails closed. Cancellation is its own conclusion.
    pub fn conclusion(&self) -> StepConclusion {
        match self {
            NativeCiOutcome::Passed(_) => StepConclusion::Success,
            NativeCiOutcome::Cancelled { .. } => StepConclusion::Cancelled,
            _ => StepConclusion::Failure,
        }
    }

    /// The run-record tier, for outcomes that observed a mapped uid. Refused runs record no tier.
    pub fn tier(&self, request: &NativeCiRequest) -> Option<SandboxTier> {
        match self {
            NativeCiOutcome::Refused { .. } => None,
            _ => Some(SandboxTier {
                backend: CiBackend::Fastenv,
                uid: request.uid,
                gid: request.gid,
            }),
        }
    }

    /// The same outcome as the shared adapter vocabulary.
    pub fn observation(&self, receipt: Vec<u8>) -> ExecutionObservation {
        match self {
            NativeCiOutcome::Passed(e) | NativeCiOutcome::Failed { evidence: e, .. } => {
                ExecutionObservation::ObservedExit {
                    code: e.exit_code,
                    receipt,
                }
            }
            NativeCiOutcome::Refused { reason, .. } => {
                ExecutionObservation::Refused(reason.clone())
            }
            NativeCiOutcome::Interrupted(_) | NativeCiOutcome::Killed { .. } => {
                ExecutionObservation::Interrupted
            }
            _ => ExecutionObservation::Unknown,
        }
    }
}

/// Time, waiting and cancellation, injected so a run is testable without sleeping.
pub struct RunEnv<'a> {
    pub now_secs: &'a dyn Fn() -> u64,
    pub pause: &'a dyn Fn(),
    pub cancelled: &'a dyn Fn() -> bool,
}

/// A deliberately broken run, for the defeat runs. Test builds only.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Defeat {
    #[default]
    None,
    /// An exit that was never observed counts as success.
    GreenFromMissingExit,
    /// Skip the provider signature check, so a forged signature authenticates.
    AcceptAnySignature,
    /// Skip the approved mount and endpoint check.
    RelaxScope,
    /// Label an unattested run as attested.
    LabelUnattestedAttested,
}

#[cfg(test)]
thread_local! {
    pub(crate) static DEFEAT: std::cell::Cell<Defeat> = const { std::cell::Cell::new(Defeat::None) };
}

#[cfg(test)]
fn defeat() -> Defeat {
    DEFEAT.with(|d| d.get())
}
fn refuse(field: &str, reason: impl Into<String>) -> NativeCiOutcome {
    NativeCiOutcome::Refused {
        field: field.into(),
        reason: reason.into(),
    }
}

fn is_digest(d: &str) -> bool {
    d.strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn clean_abs(path: &str) -> bool {
    path.starts_with('/') && !path.split('/').any(|c| c == "..") && !path.contains('\0')
}

/// Admit the request against the approval and the provider's capabilities. `None` means admitted.
pub fn admit(
    request: &NativeCiRequest,
    approval: &NativeApproval,
    caps: &HostCapabilities,
) -> Option<NativeCiOutcome> {
    if request.nested_containers {
        // Recursive nested scopes only. A native job never gets a sibling-launch authority, and a provider that
        // cannot prove the adapter, the launcher features and the server operations refuses by naming the piece.
        if let NestedSupport::Missing(piece) = &caps.nested {
            return Some(refuse(
                "nested_containers",
                format!(
                    "a native CI job has no sibling-launch authority and nested scopes are not proven: {piece}"
                ),
            ));
        }
    }
    if request.grant.principal.is_empty() || request.grant.domain.is_empty() {
        return Some(refuse(
            "grant",
            "the request carries no authenticated principal and domain",
        ));
    }
    if request.sha.is_empty() {
        return Some(refuse("sha", "the request names no candidate commit"));
    }
    if request.uid == 0 || request.gid == 0 {
        return Some(refuse(
            "user",
            "the job must run as a mapped non-root uid:gid",
        ));
    }
    if !caps.user_mapping {
        return Some(refuse("user", "the provider does not prove user mapping"));
    }
    if !is_digest(&request.image_digest) || request.image_repository.is_empty() {
        return Some(refuse(
            "image",
            "the image must be named and pinned by sha256 digest",
        ));
    }
    if request.command.is_empty() {
        return Some(refuse("command", "the job has no command"));
    }
    if request.memory_bytes == 0 {
        return Some(refuse("memory", "a memory bound is required"));
    }
    if request.storage_bytes == 0 {
        return Some(refuse("storage", "a hard storage bound is required"));
    }
    if !caps.storage_limit {
        return Some(refuse(
            "storage",
            "the provider does not prove a hard storage limit",
        ));
    }
    if request.wall_clock_secs == 0 {
        return Some(refuse("wall_clock", "a wall clock bound is required"));
    }
    if !caps.profiles.contains(&request.profile) {
        return Some(refuse(
            "profile",
            format!("the provider does not serve profile {}", request.profile),
        ));
    }
    #[cfg(test)]
    let relaxed = defeat() == Defeat::RelaxScope;
    #[cfg(not(test))]
    let relaxed = false;
    if !relaxed {
        let approved: BTreeSet<&NativeMount> = approval.mounts.iter().collect();
        for m in &request.mounts {
            if !clean_abs(&m.path) {
                return Some(refuse(
                    "mounts",
                    format!("mount path {} is not a clean absolute path", m.path),
                ));
            }
            // A read-write approval allows a read-only mount. A read-only approval never allows read-write.
            let ok = approved
                .iter()
                .any(|a| a.volume == m.volume && a.path == m.path && (m.read_only || !a.read_only));
            if !ok {
                return Some(refuse(
                    "mounts",
                    format!(
                        "mount {} at {} is not approved at this access",
                        m.volume, m.path
                    ),
                ));
            }
        }
        for e in &request.egress {
            if !approval.endpoints.contains(e) {
                return Some(refuse("egress", format!("endpoint {e} is not approved")));
            }
            if !caps.endpoints.contains(e) {
                return Some(refuse(
                    "egress",
                    format!("the provider offers no endpoint {e}"),
                ));
            }
        }
    }
    if !request.mounts.is_empty() && !caps.mounts {
        return Some(refuse(
            "mounts",
            "the provider does not prove volume mounts",
        ));
    }
    None
}

fn host_refusal(e: HostError) -> NativeCiOutcome {
    match e {
        HostError::Unsupported { field, reason } => refuse(&field, reason),
        HostError::Unknown(m) => NativeCiOutcome::Unknown(m),
        HostError::Unavailable(m) => refuse("provider", format!("unavailable: {m}")),
        HostError::Failed(m) => refuse("start", m),
    }
}

/// Run one bounded toolchain job to a trustworthy outcome. See the module comment for the rules.
pub fn run_native_ci_job(
    host: &dyn NativeCiHost,
    request: &NativeCiRequest,
    approval: &NativeApproval,
    env: &RunEnv<'_>,
) -> NativeCiOutcome {
    let caps = match host.capabilities() {
        Ok(c) => c,
        Err(e) => return host_refusal(e),
    };
    if let Some(refusal) = admit(request, approval, &caps) {
        return refusal;
    }
    // Cancellation at startup: nothing exists, so nothing is started.
    if (env.cancelled)() {
        return NativeCiOutcome::Cancelled {
            started: false,
            stopped: true,
        };
    }
    let id = request.job_id();
    let incarnation = match host.start(&id, request) {
        Ok(i) => i,
        Err(e) => return host_refusal(e),
    };
    let started_at = (env.now_secs)();
    let mut cancel_seen = false;
    loop {
        let observed = host.observe(&id);
        if let Ok(o) = &observed {
            if let Some(done) = settled(host, request, approval, &incarnation, o) {
                return done;
            }
        }
        // Not settled: the job lives, or the provider could not be asked. Cancel and the deadline stop it.
        let over = (env.now_secs)().saturating_sub(started_at) >= request.wall_clock_secs;
        if !cancel_seen && (env.cancelled)() {
            cancel_seen = true;
        }
        if cancel_seen || over {
            let stopped = stop_confirmed(host, &id, &incarnation, request, env);
            // An exit observed while stopping is a fact and wins over the cancel or the deadline. After a
            // cancel, a signal exit is the stop's own effect, so it stays a cancel.
            if let Ok(o) = host.observe(&id) {
                let ours = cancel_seen && matches!(o.exit, Some(HostExit::Signal(_)));
                if o.phase == HostPhase::Exited && !ours {
                    if let Some(done) = settled(host, request, approval, &incarnation, &o) {
                        return done;
                    }
                }
            }
            return if cancel_seen {
                NativeCiOutcome::Cancelled {
                    started: true,
                    stopped,
                }
            } else {
                NativeCiOutcome::DeadlineExceeded { stopped }
            };
        }
        (env.pause)();
    }
}

/// Ask the provider to stop the exact incarnation, then check it shows ended.
fn stop_confirmed(
    host: &dyn NativeCiHost,
    id: &str,
    incarnation: &str,
    _request: &NativeCiRequest,
    _env: &RunEnv<'_>,
) -> bool {
    if host.stop(id, incarnation, STOP_GRACE_SECS).is_err() {
        return false;
    }
    match host.observe(id) {
        Ok(o) => {
            o.incarnation.as_deref().is_none_or(|i| i == incarnation)
                && matches!(
                    o.phase,
                    HostPhase::Exited | HostPhase::Failed | HostPhase::Removed | HostPhase::Absent
                )
        }
        Err(_) => false,
    }
}

/// An outcome, when the observation decides one. `None` means the job still lives.
fn settled(
    host: &dyn NativeCiHost,
    request: &NativeCiRequest,
    approval: &NativeApproval,
    incarnation: &str,
    o: &HostObservation,
) -> Option<NativeCiOutcome> {
    if let Some(seen) = &o.incarnation {
        if seen != incarnation {
            return Some(NativeCiOutcome::Unknown(format!(
                "the provider reports incarnation {seen}, not the one started ({incarnation})"
            )));
        }
    }
    match o.phase {
        HostPhase::Starting | HostPhase::Running | HostPhase::Stopping => None,
        HostPhase::Uncertain => Some(NativeCiOutcome::Unknown(
            "the provider cannot say what became of the job".into(),
        )),
        HostPhase::Absent | HostPhase::Failed | HostPhase::Removed => {
            Some(NativeCiOutcome::Interrupted(format!(
                "the provider reports the job {:?} before any exit",
                o.phase
            )))
        }
        HostPhase::Exited => Some(match o.exit {
            Some(HostExit::Code(code)) => bound_exit(host, request, approval, incarnation, code),
            Some(HostExit::Signal(signal)) => NativeCiOutcome::Killed { signal },
            Some(HostExit::Unobserved) | None => {
                #[cfg(test)]
                if defeat() == Defeat::GreenFromMissingExit {
                    return Some(NativeCiOutcome::Passed(evidence(
                        request,
                        incarnation,
                        0,
                        EvidenceTier::Attested,
                    )));
                }
                NativeCiOutcome::Unknown("the job ended and the provider observed no exit".into())
            }
        }),
    }
}

fn evidence(
    request: &NativeCiRequest,
    incarnation: &str,
    code: i32,
    tier: EvidenceTier,
) -> NativeCiEvidence {
    NativeCiEvidence {
        tier,
        sha: request.sha.clone(),
        incarnation: incarnation.into(),
        profile: request.profile.clone(),
        image_digest: request.image_digest.clone(),
        controller_epoch: request.controller_epoch.get(),
        exit_code: code,
        uid: request.uid,
        gid: request.gid,
    }
}

fn bound_exit(
    host: &dyn NativeCiHost,
    request: &NativeCiRequest,
    approval: &NativeApproval,
    incarnation: &str,
    code: i32,
) -> NativeCiOutcome {
    let bytes = match host.receipt(incarnation) {
        Ok(Some(b)) => b,
        Ok(None) => return NativeCiOutcome::Unknown("the exit has no receipt".into()),
        // The provider serves no receipt at all. With no provider key enrolled the operator asked for no
        // attestation, so the observed exit of the exact incarnation is advisory evidence (owner decision,
        // 31 October 2026). With a key enrolled a receipt is required, so a provider that stops serving one
        // cannot downgrade the run.
        Err(HostError::Unsupported { field, .. })
            if field == "receipt" && approval.provider_key.is_none() =>
        {
            #[cfg(test)]
            let tier = if defeat() == Defeat::LabelUnattestedAttested {
                EvidenceTier::Attested
            } else {
                EvidenceTier::Advisory
            };
            #[cfg(not(test))]
            let tier = EvidenceTier::Advisory;
            let evidence = evidence(request, incarnation, code, tier);
            return if code == 0 {
                NativeCiOutcome::Passed(evidence)
            } else {
                NativeCiOutcome::Failed { code, evidence }
            };
        }
        Err(e) => return NativeCiOutcome::Unknown(format!("the receipt could not be read: {e:?}")),
    };
    let receipt = match NativeReceipt::parse(&bytes) {
        Ok(r) => r,
        Err(why) => return NativeCiOutcome::Unknown(why),
    };
    if let Some(why) = receipt.mismatch(request, incarnation, code) {
        return NativeCiOutcome::Unknown(why);
    }
    // The binding detects a replay. Only the enrolled provider key authenticates who made the receipt.
    let Some(key) = &approval.provider_key else {
        return NativeCiOutcome::Unknown(
            "no provider receipt key is enrolled, so the receipt is not authenticated".into(),
        );
    };
    if let Some(why) = receipt.authenticate(key) {
        return NativeCiOutcome::Unknown(why);
    }
    let evidence = evidence(request, incarnation, code, EvidenceTier::Attested);
    if code == 0 {
        NativeCiOutcome::Passed(evidence)
    } else {
        NativeCiOutcome::Failed { code, evidence }
    }
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(crate) fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

pub(crate) fn sha256_hex(parts: &[&str]) -> String {
    let mut ctx = digest::Context::new(&digest::SHA256);
    for p in parts {
        ctx.update(&(p.len() as u64).to_le_bytes());
        ctx.update(p.as_bytes());
    }
    ctx.finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Provider keys for tests: the enrolled one and a stranger's.
#[cfg(test)]
pub(crate) mod test_keys {
    use super::ProviderKey;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
    use std::sync::OnceLock;

    pub(crate) const KEY_ID: &str = "provider-key-1";

    fn pair(cell: &'static OnceLock<EcdsaKeyPair>) -> &'static EcdsaKeyPair {
        cell.get_or_init(|| {
            let rng = SystemRandom::new();
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                .expect("a test key generates");
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
                .expect("a test key loads")
        })
    }

    pub(crate) fn provider_pair() -> &'static EcdsaKeyPair {
        static P: OnceLock<EcdsaKeyPair> = OnceLock::new();
        pair(&P)
    }

    pub(crate) fn stranger_pair() -> &'static EcdsaKeyPair {
        static P: OnceLock<EcdsaKeyPair> = OnceLock::new();
        pair(&P)
    }

    pub(crate) fn provider_key() -> ProviderKey {
        ProviderKey {
            key_id: KEY_ID.into(),
            public_key: provider_pair().public_key().as_ref().to_vec(),
        }
    }
}

#[cfg(test)]
#[path = "native_ci_tests.rs"]
mod native_ci_tests;
