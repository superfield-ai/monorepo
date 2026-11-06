// activation.rs — credential activation for the native runtime (feature
// `fastenv-credential-activation`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "Credential activation, as implemented"
//   - docs/technical/runtime-architecture/07-credentials-ccsd.md, "Activation protocol"
//   - ccsd/docs/architecture.md, the binding capability row (`ccsd-bind-session-to-container`)
//
// What this module is: the fastenv half of steps 3, 4 and 6 of the activation protocol. It holds
// three things and nothing else.
//   - `Slots`: the `bind_resource` table. An operator declares slots and registers resources. A
//     caller attaches a registered resource to a declared slot while the generation is created. The
//     attachments freeze when the first incarnation of that generation prepares and never change.
//   - `PreparedRecord`: what a prepare of a `ccsd-proxy` job records. It carries the activation
//     nonce, the workload digest and the identities a receipt must name. CCSD reads the identity
//     through its own enrolled lifecycle watcher. This module never sends anything to CCSD.
//   - `Receipts`: verification of a CCSD `ActivationReceipt` and durable single-use consumption.
//     The encoding is the one `ccsd-core::binding::ReceiptBody::encode` signs. It is duplicated
//     here by hand because fastenv links only `ccsd-protocol`, never ccsd-core. Byte
//     compatibility with CCSD's own signer is shown by `ccsd/crates/core/src/fastenv_source_tests.rs`.
//
// What this module is not. It is not a credential issuer, fetches no secret, and never talks to
// CCSD. A receipt is evidence of CCSD's decision, not a credential. The receipt reaches `activate`
// as `ccsd-protocol` message type 66 in a `present_receipt` frame (`attest_wire.rs`, decided from
// canon, 6 November 2026), or in process through `Server::present_receipt`.
//
// Rules this file keeps:
//   - A receipt is verified in full before the barrier is released, and consumed durably before
//     the release, never after. A crash between the two leaves a consumed receipt and a closed
//     barrier, so the job runs no code and no second activation is possible for that nonce.
//   - Consumption is keyed by nonce. A receipt for another incarnation, nonce, digest or service,
//     another audience, domain, issuer or key epoch, another policy epoch, an expired or too
//     long-lived one, and a replayed one are each a named refusal.
//   - An unobserved capability is unsupported: an absent or unreadable consumption log refuses
//     activation, it is never treated as an empty log.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

/// The domain-separation prefix CCSD signs a receipt body after.
pub const RECEIPT_DOMAIN: &[u8] = b"ccsd-activation-receipt-v1\0";
/// A receipt lives at most this long (chapter 7, step 5).
pub const RECEIPT_MAX_TTL_SECS: u64 = 30;
/// The credentials mode that needs a receipt. `none` and `file` never do.
pub const MODE_CCSD_PROXY: &str = "ccsd-proxy";

/// Whether a `credentials.mode` waits for a CCSD activation receipt. `none` is credential free and
/// `file` is an explicit file the runtime mounts: neither is CCSD authority, so neither waits on
/// it. An unknown mode never skips the gate.
pub fn requires_receipt(mode: &str) -> bool {
    !matches!(mode, "none" | "file")
}

// ---- receipt ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptBody {
    pub issuer_id: [u8; 16],
    pub key_epoch: u64,
    pub audience: String,
    pub domain: String,
    pub deployment: String,
    pub service_id: [u8; 16],
    pub generation: u64,
    pub incarnation_id: [u8; 16],
    pub digest: [u8; 32],
    pub nonce: [u8; 16],
    pub session_id: [u8; 16],
    pub policy_epoch: u64,
    pub issued_at: u64,
    pub expires_at: u64,
}

fn put(v: &mut Vec<u8>, b: &[u8]) {
    v.extend_from_slice(&(b.len() as u32).to_be_bytes());
    v.extend_from_slice(b);
}

impl ReceiptBody {
    /// Deterministic length-prefixed encoding. CCSD signs it after [`RECEIPT_DOMAIN`].
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::new();
        put(&mut v, &self.issuer_id);
        put(&mut v, &self.key_epoch.to_be_bytes());
        put(&mut v, self.audience.as_bytes());
        put(&mut v, self.domain.as_bytes());
        put(&mut v, self.deployment.as_bytes());
        put(&mut v, &self.service_id);
        put(&mut v, &self.generation.to_be_bytes());
        put(&mut v, &self.incarnation_id);
        put(&mut v, &self.digest);
        put(&mut v, &self.nonce);
        put(&mut v, &self.session_id);
        put(&mut v, &self.policy_epoch.to_be_bytes());
        put(&mut v, &self.issued_at.to_be_bytes());
        put(&mut v, &self.expires_at.to_be_bytes());
        v
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationReceipt {
    pub body: ReceiptBody,
    /// ES256, `r || s`.
    pub signature: [u8; 64],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptFault {
    /// Another issuer or key epoch than the one the operator enrolled.
    UnknownIssuer,
    BadSignature,
    WrongAudience,
    WrongDomain,
    /// Incarnation, nonce, digest, deployment, generation or service differ from the one releasing.
    WrongIncarnation,
    StalePolicyEpoch,
    Expired,
    /// Issued in the future, or lives longer than [`RECEIPT_MAX_TTL_SECS`].
    BadLifetime,
    /// The nonce was already consumed.
    Replay,
    /// A policy-tightening transaction fences this incarnation: nothing is verified or consumed.
    PolicyFenced,
}

impl ReceiptFault {
    pub fn name(self) -> &'static str {
        match self {
            ReceiptFault::UnknownIssuer => "unknown-issuer",
            ReceiptFault::BadSignature => "bad-signature",
            ReceiptFault::WrongAudience => "wrong-audience",
            ReceiptFault::WrongDomain => "wrong-domain",
            ReceiptFault::WrongIncarnation => "wrong-incarnation",
            ReceiptFault::StalePolicyEpoch => "stale-policy-epoch",
            ReceiptFault::Expired => "expired",
            ReceiptFault::BadLifetime => "bad-lifetime",
            ReceiptFault::Replay => "replay",
            ReceiptFault::PolicyFenced => "policy-fenced",
        }
    }
}

/// The CCSD signing identity an operator enrolled in this domain's policy. One issuer, one key
/// epoch. A rotation is a new enrollment, and a receipt of the old epoch is refused.
#[derive(Debug, Clone)]
pub struct Enrollment {
    pub issuer_id: [u8; 16],
    pub key_epoch: u64,
    /// What a receipt's audience must be: this runtime's name in CCSD's enrollment.
    pub audience: String,
    pub domain: String,
    /// Uncompressed SEC1 P-256 point.
    pub public_key: [u8; 65],
}

/// What this daemon expects a receipt to say, read from its own prepared record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub incarnation_id: [u8; 16],
    pub nonce: [u8; 16],
    pub digest: [u8; 32],
    pub service_id: [u8; 16],
    pub deployment: String,
    pub generation: u64,
    pub policy_epoch: u64,
}

// ---- release environment ----------------------------------------------------

/// The exposure record of a CCSD-set environment variable, which the activate result carries by name
/// with the variables' names and never their values. Owner decision, 6 November 2026: "ideally we always
/// use brokers. CCSD users have the option of having an environment variable be set up in the container,
/// but that is a lower security option." (runtime-architecture chapter 7, the `ccsd-env` row).
pub const RELEASE_ENV_EXPOSURE: &str = "ccsd-env: lower security, opted in per CCSD policy rule. \
The value is in the workload's process environment from activation to exit; the workload, every child \
that inherits it, and any process that can read its /proc environ or inspect the container can copy it. \
A copy cannot be recalled by denial, session expiry or unmounting. Rotation is the only remedy.";

/// Why a release environment entry is refused, by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvFault {
    /// Not `[A-Z_][A-Z0-9_]*`, longer than 128 bytes, or one the loader or launcher owns (`LD_*`,
    /// `PATH`, `HOME`).
    BadName,
    DuplicateName,
    /// An environment value cannot hold a NUL byte.
    ValueHasNul,
    /// The block would exceed `ns::RELEASE_ENV_MAX`.
    TooLarge,
}

impl EnvFault {
    pub fn name(self) -> &'static str {
        match self {
            EnvFault::BadName => "release-env-bad-name",
            EnvFault::DuplicateName => "release-env-duplicate-name",
            EnvFault::ValueHasNul => "release-env-value-has-nul",
            EnvFault::TooLarge => "release-env-too-large",
        }
    }
}

/// Whether `name` may carry a CCSD-released secret. The same rule CCSD applies
/// (`ccsd-core::runtime::valid_env_name`).
pub fn valid_env_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && !b[0].is_ascii_digit()
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
        && !name.starts_with("LD_")
        && name != "PATH"
        && name != "HOME"
}

/// What CCSD hands this runtime with an activation receipt, under the lower-security environment
/// opt-in: variables to set at the barrier release of exactly one incarnation, bound by its id and
/// activation nonce. Held in memory only, never written to disk, never logged: `Debug` shows names
/// only, and the bytes are overwritten when it drops.
pub struct ReleaseEnv {
    pub incarnation_id: [u8; 16],
    pub nonce: [u8; 16],
    /// `NAME=VALUE\0` entries, in the order pushed.
    block: Vec<u8>,
    names: Vec<String>,
}

impl ReleaseEnv {
    pub fn new(incarnation_id: [u8; 16], nonce: [u8; 16]) -> ReleaseEnv {
        ReleaseEnv {
            incarnation_id,
            nonce,
            block: Vec::new(),
            names: Vec::new(),
        }
    }

    /// Add one variable. The value is copied, and the caller's copy is its own to wipe.
    pub fn push(&mut self, name: &str, value: &[u8]) -> Result<(), EnvFault> {
        if !valid_env_name(name) {
            return Err(EnvFault::BadName);
        }
        if self.names.iter().any(|n| n == name) {
            return Err(EnvFault::DuplicateName);
        }
        if value.contains(&0) {
            return Err(EnvFault::ValueHasNul);
        }
        let add = name.len() + 1 + value.len() + 1;
        if self.block.len() + add > crate::ns::RELEASE_ENV_MAX {
            return Err(EnvFault::TooLarge);
        }
        // Grow by hand, so no reallocation leaves an unwiped copy behind.
        let mut next = Vec::with_capacity(self.block.len() + add);
        next.extend_from_slice(&self.block);
        next.extend_from_slice(name.as_bytes());
        next.push(b'=');
        next.extend_from_slice(value);
        next.push(0);
        crate::launcher::barrier::wipe(&mut self.block);
        self.block = next;
        self.names.push(name.to_owned());
        Ok(())
    }

    /// The variables' names, in order. Never a value.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The block the barrier release writes.
    pub(crate) fn block(&self) -> &[u8] {
        &self.block
    }
}

impl std::fmt::Debug for ReleaseEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReleaseEnv")
            .field("incarnation_id", &hex::encode(self.incarnation_id))
            .field("names", &self.names)
            .field("values", &"<redacted>")
            .finish()
    }
}

impl Drop for ReleaseEnv {
    fn drop(&mut self) {
        crate::launcher::barrier::wipe(&mut self.block);
    }
}

// ---- prepared record --------------------------------------------------------

/// What a prepare of a `ccsd-proxy` job records before the incarnation is `Prepared`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRecord {
    pub incarnation: String,
    pub incarnation_id: [u8; 16],
    pub nonce: [u8; 16],
    pub digest: [u8; 32],
    pub service_id: [u8; 16],
    pub deployment: String,
    pub generation: u64,
    pub domain: String,
    pub policy_epoch: u64,
    pub prepared_at_ms: u64,
}

/// The fastenv service name as the 16-byte id a receipt carries. fastenv names a service with a
/// label and CCSD with 16 bytes. This is an implementer default, recorded in `service-seam.md`:
/// the first 16 bytes of SHA-256 over a fixed prefix and the label.
pub fn service_id_bytes(service: &str) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(b"fastenv-service-id-v1\0");
    h.update(service.as_bytes());
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize()[..16]);
    out
}

/// `sha256:<64 hex>` as the 32 bytes a receipt carries.
pub fn digest_bytes(d: &str) -> Option<[u8; 32]> {
    let hex = d.strip_prefix("sha256:")?;
    let v = hex::decode(hex).ok()?;
    v.try_into().ok()
}

/// A UUID string as its 16 bytes.
pub fn uuid_bytes(s: &str) -> Option<[u8; 16]> {
    let v = hex::decode(s.replace('-', "")).ok()?;
    v.try_into().ok()
}

// ---- configuration ----------------------------------------------------------

/// What the operator configures. With none, no `ccsd-proxy` job is served.
#[derive(Debug, Clone)]
pub struct ActivationConfig {
    pub enrollment: Enrollment,
    /// The policy epoch CCSD currently signs receipts under.
    pub policy_epoch: u64,
    /// The slots a `ccsd-proxy` service must bind before it prepares.
    pub slots: Vec<String>,
    /// The resources a caller may attach: the permitted proxy mounts and approved file objects.
    pub resources: BTreeSet<String>,
    /// A prepared job with no verified receipt after this long is abandoned.
    pub prepare_ttl_ms: u64,
}

/// A test hook that shows what a safeguard prevents. It exists only with debug assertions.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Consume nothing durably: the consumption stays in memory, as CCSD's verifier keeps it.
    MemoryOnlyConsumption,
}

#[derive(Debug)]
pub enum ActivationError {
    Io(io::Error),
    /// The consumption log or the bindings file cannot be read: never treated as empty.
    Corrupt(String),
}

impl std::fmt::Display for ActivationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ActivationError::Io(e) => write!(f, "activation state: {e}"),
            ActivationError::Corrupt(s) => write!(f, "activation state is corrupt: {s}"),
        }
    }
}

impl std::error::Error for ActivationError {}

impl From<io::Error> for ActivationError {
    fn from(e: io::Error) -> Self {
        ActivationError::Io(e)
    }
}

/// A refusal of a `bind_resource`, by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindFault {
    UnknownSlot,
    UnknownResource,
    /// The generation already prepared an incarnation: attachments are immutable.
    Frozen,
    /// The slot already holds a resource.
    AlreadyBound,
}

impl BindFault {
    pub fn name(&self) -> &'static str {
        match self {
            BindFault::UnknownSlot => "unknown-slot",
            BindFault::UnknownResource => "unknown-resource",
            BindFault::Frozen => "frozen-before-prepare",
            BindFault::AlreadyBound => "slot-already-bound",
        }
    }
}

// ---- the authority ----------------------------------------------------------

#[derive(Default)]
struct State {
    /// nonce hex -> incarnation uuid, durable.
    consumed: BTreeMap<String, String>,
    /// generation key -> slot -> resource.
    bound: BTreeMap<String, BTreeMap<String, String>>,
    frozen: BTreeSet<String>,
    prepared: BTreeMap<String, PreparedRecord>,
    pending: BTreeMap<String, ActivationReceipt>,
    /// incarnation uuid -> the release environment CCSD handed over with its receipt. Memory only.
    pending_env: BTreeMap<String, ReleaseEnv>,
    /// Incarnation ids (16 bytes) a policy-tightening transaction fences. Memory only: the
    /// transaction's journal re-fences on recovery.
    fenced: BTreeSet<[u8; 16]>,
}

/// The activation authority of one daemon: slots, prepared records and durable consumption.
pub struct Activation {
    cfg: ActivationConfig,
    key: VerifyingKey,
    dir: PathBuf,
    state: Mutex<State>,
    #[cfg(debug_assertions)]
    defeat: Mutex<Defeat>,
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

impl Activation {
    /// Open the activation state under `dir`. A consumption log that exists and cannot be read is an
    /// error: an authority that forgot what it consumed would accept a replay.
    pub fn open(dir: &Path, cfg: ActivationConfig) -> Result<Activation, ActivationError> {
        let key = VerifyingKey::from_sec1_bytes(&cfg.enrollment.public_key).map_err(|_| {
            ActivationError::Corrupt("the enrolled receipt key is not a P-256 point".into())
        })?;
        std::fs::create_dir_all(dir.join("prepared"))?;
        let mut st = State::default();
        let log = dir.join("consumed");
        if log.exists() {
            let f = File::open(&log)?;
            for line in io::BufReader::new(f).lines() {
                let line = line?;
                let mut it = line.split(' ');
                match (it.next(), it.next(), it.next()) {
                    (Some(n), Some(i), None) if n.len() == 32 => {
                        st.consumed.insert(n.to_owned(), i.to_owned());
                    }
                    _ => {
                        return Err(ActivationError::Corrupt(format!(
                            "consumption line {line:?}"
                        )))
                    }
                }
            }
        }
        let bindings = dir.join("bindings.json");
        if bindings.exists() {
            let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&bindings)?)
                .map_err(|e| ActivationError::Corrupt(format!("bindings: {e}")))?;
            let bound = v.get("bound").cloned().unwrap_or_default();
            st.bound = serde_json::from_value(bound)
                .map_err(|e| ActivationError::Corrupt(format!("bindings: {e}")))?;
            let frozen = v.get("frozen").cloned().unwrap_or_default();
            st.frozen = serde_json::from_value(frozen)
                .map_err(|e| ActivationError::Corrupt(format!("bindings: {e}")))?;
        }
        Ok(Activation {
            cfg,
            key,
            dir: dir.to_path_buf(),
            state: Mutex::new(st),
            #[cfg(debug_assertions)]
            defeat: Mutex::new(Defeat::None),
        })
    }

    pub fn config(&self) -> &ActivationConfig {
        &self.cfg
    }

    #[cfg(debug_assertions)]
    pub fn set_defeat(&self, d: Defeat) {
        *self.defeat.lock().unwrap_or_else(|p| p.into_inner()) = d;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    // ---- slots ----------------------------------------------------------------

    fn persist_bindings(&self, st: &State) -> Result<(), ActivationError> {
        let body = serde_json::json!({"bound": st.bound, "frozen": st.frozen});
        let tmp = self.dir.join("bindings.json.tmp");
        let mut f = File::create(&tmp)?;
        f.write_all(body.to_string().as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, self.dir.join("bindings.json"))?;
        sync_dir(&self.dir)?;
        Ok(())
    }

    /// Attach a registered resource to a declared slot of one created generation. The result is
    /// durable before this returns.
    pub fn bind_resource(
        &self,
        generation_key: &str,
        slot: &str,
        resource: &str,
    ) -> Result<Result<(), BindFault>, ActivationError> {
        if !self.cfg.slots.iter().any(|s| s == slot) {
            return Ok(Err(BindFault::UnknownSlot));
        }
        if !self.cfg.resources.contains(resource) {
            return Ok(Err(BindFault::UnknownResource));
        }
        let mut st = self.lock();
        if st.frozen.contains(generation_key) {
            return Ok(Err(BindFault::Frozen));
        }
        if st
            .bound
            .get(generation_key)
            .is_some_and(|m| m.contains_key(slot))
        {
            return Ok(Err(BindFault::AlreadyBound));
        }
        st.bound
            .entry(generation_key.to_owned())
            .or_default()
            .insert(slot.to_owned(), resource.to_owned());
        self.persist_bindings(&st)?;
        Ok(Ok(()))
    }

    /// The declared slots a generation has not bound.
    pub fn unbound(&self, generation_key: &str) -> Vec<String> {
        let st = self.lock();
        let bound = st.bound.get(generation_key);
        self.cfg
            .slots
            .iter()
            .filter(|s| !bound.is_some_and(|m| m.contains_key(*s)))
            .cloned()
            .collect()
    }

    /// What a generation has bound, slot to resource.
    pub fn bindings(&self, generation_key: &str) -> BTreeMap<String, String> {
        self.lock()
            .bound
            .get(generation_key)
            .cloned()
            .unwrap_or_default()
    }

    /// Freeze a generation's attachments. Durable, and idempotent.
    pub fn freeze(&self, generation_key: &str) -> Result<(), ActivationError> {
        let mut st = self.lock();
        if st.frozen.insert(generation_key.to_owned()) {
            self.persist_bindings(&st)?;
        }
        Ok(())
    }

    // ---- prepared record --------------------------------------------------------

    /// Record a prepare: a fresh nonce and the identities a receipt must name. The record is on disk
    /// before this returns.
    pub fn record_prepared(
        &self,
        incarnation: &str,
        digest: [u8; 32],
        service: &str,
        deployment: &str,
        generation: u64,
        now_ms: u64,
    ) -> Result<PreparedRecord, ActivationError> {
        let incarnation_id = uuid_bytes(incarnation)
            .ok_or_else(|| ActivationError::Corrupt("incarnation is not a UUID".into()))?;
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|e| ActivationError::Io(io::Error::other(e.to_string())))?;
        let rec = PreparedRecord {
            incarnation: incarnation.to_owned(),
            incarnation_id,
            nonce,
            digest,
            service_id: service_id_bytes(service),
            deployment: deployment.to_owned(),
            generation,
            domain: self.cfg.enrollment.domain.clone(),
            policy_epoch: self.cfg.policy_epoch,
            prepared_at_ms: now_ms,
        };
        let path = self.dir.join("prepared").join(incarnation);
        let mut f = File::create(&path)?;
        writeln!(
            f,
            "nonce={} digest={} service={} deployment={} generation={} prepared_at_ms={}",
            hex::encode(nonce),
            hex::encode(digest),
            hex::encode(rec.service_id),
            deployment,
            generation,
            now_ms
        )?;
        f.sync_all()?;
        sync_dir(&self.dir.join("prepared"))?;
        self.lock()
            .prepared
            .insert(incarnation.to_owned(), rec.clone());
        Ok(rec)
    }

    pub fn prepared(&self, incarnation: &str) -> Option<PreparedRecord> {
        self.lock().prepared.get(incarnation).cloned()
    }

    /// Every incarnation this daemon holds a prepared record for.
    pub fn prepared_all(&self) -> Vec<PreparedRecord> {
        self.lock().prepared.values().cloned().collect()
    }

    /// Drop an incarnation's prepared record and any presented receipt. The consumption log keeps
    /// what was consumed.
    pub fn forget(&self, incarnation: &str) {
        let mut st = self.lock();
        st.prepared.remove(incarnation);
        st.pending.remove(incarnation);
        st.pending_env.remove(incarnation);
        let _ = std::fs::remove_file(self.dir.join("prepared").join(incarnation));
    }

    /// Fence an incarnation for a policy-tightening transaction: no receipt for it is verified or
    /// consumed until `unfence_incarnation`. False when `incarnation` is not a uuid.
    pub fn fence_incarnation(&self, incarnation: &str) -> bool {
        let Some(b) = uuid_bytes(incarnation) else {
            return false;
        };
        self.lock().fenced.insert(b);
        true
    }

    pub fn unfence_incarnation(&self, incarnation: &str) {
        if let Some(b) = uuid_bytes(incarnation) {
            self.lock().fenced.remove(&b);
        }
    }

    /// Hold a presented receipt for the incarnation. Nothing is verified or consumed here.
    pub fn present(&self, incarnation: &str, receipt: ActivationReceipt) {
        self.lock().pending.insert(incarnation.to_owned(), receipt);
    }

    /// Hold a release environment for the incarnation's next activation. Nothing is checked here
    /// beyond what the server checked when it was presented: `activate` binds it to the verified
    /// receipt again before the release.
    pub fn present_env(&self, incarnation: &str, env: ReleaseEnv) {
        self.lock().pending_env.insert(incarnation.to_owned(), env);
    }

    /// Take the release environment held for the incarnation. It leaves this authority for good.
    pub fn take_env(&self, incarnation: &str) -> Option<ReleaseEnv> {
        self.lock().pending_env.remove(incarnation)
    }

    /// The names of the variables held for the incarnation. Never a value.
    pub fn env_names(&self, incarnation: &str) -> Vec<String> {
        self.lock()
            .pending_env
            .get(incarnation)
            .map(|e| e.names().to_vec())
            .unwrap_or_default()
    }

    pub fn presented(&self, incarnation: &str) -> Option<ActivationReceipt> {
        self.lock().pending.get(incarnation).cloned()
    }

    // ---- verification and consumption ---------------------------------------

    /// Check a receipt against what this daemon expects. It changes nothing. A replay is refused
    /// here too, so a consumed receipt never reaches the barrier.
    pub fn verify(
        &self,
        r: &ActivationReceipt,
        want: &Expected,
        now_secs: u64,
    ) -> Result<(), ReceiptFault> {
        let b = &r.body;
        let e = &self.cfg.enrollment;
        if self.lock().fenced.contains(&want.incarnation_id) {
            return Err(ReceiptFault::PolicyFenced);
        }
        if b.issuer_id != e.issuer_id || b.key_epoch != e.key_epoch {
            return Err(ReceiptFault::UnknownIssuer);
        }
        let mut input = RECEIPT_DOMAIN.to_vec();
        input.extend_from_slice(&b.encode());
        let sig = Signature::from_slice(&r.signature).map_err(|_| ReceiptFault::BadSignature)?;
        if self.key.verify(&input, &sig).is_err() {
            return Err(ReceiptFault::BadSignature);
        }
        if b.audience != e.audience {
            return Err(ReceiptFault::WrongAudience);
        }
        if b.domain != e.domain {
            return Err(ReceiptFault::WrongDomain);
        }
        if b.incarnation_id != want.incarnation_id
            || b.nonce != want.nonce
            || b.digest != want.digest
            || b.service_id != want.service_id
            || b.deployment != want.deployment
            || b.generation != want.generation
        {
            return Err(ReceiptFault::WrongIncarnation);
        }
        if b.policy_epoch != want.policy_epoch {
            return Err(ReceiptFault::StalePolicyEpoch);
        }
        if b.issued_at > now_secs
            || b.expires_at <= b.issued_at
            || b.expires_at - b.issued_at > RECEIPT_MAX_TTL_SECS
        {
            return Err(ReceiptFault::BadLifetime);
        }
        if now_secs >= b.expires_at {
            return Err(ReceiptFault::Expired);
        }
        if self.lock().consumed.contains_key(&hex::encode(b.nonce)) {
            return Err(ReceiptFault::Replay);
        }
        Ok(())
    }

    /// Consume a nonce for an incarnation, durably: the line is fsynced before this returns. A
    /// nonce consumed already is a replay. The caller releases the barrier only after this returns
    /// `Ok(Ok(()))`.
    pub fn consume(
        &self,
        nonce: &[u8; 16],
        incarnation: &str,
    ) -> Result<Result<(), ReceiptFault>, ActivationError> {
        let key = hex::encode(nonce);
        let mut st = self.lock();
        if uuid_bytes(incarnation).is_some_and(|b| st.fenced.contains(&b)) {
            return Ok(Err(ReceiptFault::PolicyFenced));
        }
        if st.consumed.contains_key(&key) {
            return Ok(Err(ReceiptFault::Replay));
        }
        #[cfg(debug_assertions)]
        if *self.defeat.lock().unwrap_or_else(|p| p.into_inner()) == Defeat::MemoryOnlyConsumption {
            st.consumed.insert(key, incarnation.to_owned());
            return Ok(Ok(()));
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("consumed"))?;
        writeln!(f, "{key} {incarnation}")?;
        f.sync_all()?;
        sync_dir(&self.dir)?;
        st.consumed.insert(key, incarnation.to_owned());
        Ok(Ok(()))
    }

    /// Verify, then consume. The one call a verifier with no barrier of its own would make.
    pub fn verify_and_consume(
        &self,
        r: &ActivationReceipt,
        want: &Expected,
        now_secs: u64,
        incarnation: &str,
    ) -> Result<(), ReceiptFault> {
        self.verify(r, want, now_secs)?;
        match self.consume(&r.body.nonce, incarnation) {
            Ok(res) => res,
            // The log cannot be written: nothing was consumed durably, so nothing is released.
            Err(_) => Err(ReceiptFault::Replay),
        }
    }

    /// The incarnation a nonce was consumed for, when it was.
    pub fn consumed_by(&self, nonce: &[u8; 16]) -> Option<String> {
        self.lock().consumed.get(&hex::encode(nonce)).cloned()
    }

    /// Every consumed receipt, nonce hex to incarnation.
    pub fn consumed_all(&self) -> BTreeMap<String, String> {
        self.lock().consumed.clone()
    }
}

/// A CCSD-shaped signer, for tests and fixtures only. CCSD owns the real signing identity: this
/// one signs the same encoding with a throwaway key, so a run that uses it is advisory fixture
/// evidence and never proof of interoperability with a real CCSD.
pub mod fixture {
    use super::*;
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::SigningKey;

    pub struct FixtureSigner {
        key: SigningKey,
    }

    impl FixtureSigner {
        pub fn generate() -> FixtureSigner {
            loop {
                let mut seed = [0u8; 32];
                getrandom::fill(&mut seed).expect("the OS random source");
                if let Ok(key) = SigningKey::from_slice(&seed) {
                    return FixtureSigner { key };
                }
            }
        }

        pub fn public_key(&self) -> [u8; 65] {
            let point = self.key.verifying_key().to_sec1_point(false);
            let mut out = [0u8; 65];
            out.copy_from_slice(point.as_bytes());
            out
        }

        pub fn sign(&self, body: ReceiptBody) -> ActivationReceipt {
            let mut input = RECEIPT_DOMAIN.to_vec();
            input.extend_from_slice(&body.encode());
            let sig: Signature = self.key.sign(&input);
            let mut signature = [0u8; 64];
            signature.copy_from_slice(&sig.normalize_s().to_bytes());
            ActivationReceipt { body, signature }
        }
    }
}
