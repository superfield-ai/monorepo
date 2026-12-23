//! Account recovery for a passkey-only system (blueprint AUTH-D-007, AUTH-C-016, AUTH-C-017).
//!
//! The person proves the recovery phrase and the second factor. Success spends the shard, so a phrase works once.
//! It revokes every enrolled device, tells each of them, and hands back a single-use grant that lets the person
//! enroll one new passkey. It never restores an old one. Recovery is self-initiated: there is no support path here.
//!
//! Order of work in `recover`: rate limit, audit the attempt, verify, audit the success, then one database transaction
//! that spends the shard, revokes and notifies devices, and files the grant. If any step in it fails the transaction
//! rolls back, so the shard survives and no grant exists. An audit that cannot be written refuses the step.

use crate::authenticator::Principal;
use crate::ratelimit::{Decision, LoginGuard};
use crate::recovery::{enroll, verify, KdfParams, RecoveryError, Shard};
use crate::token::TokenKind;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::{AuditError, AuditLog};
use melt_pg::{PgError, Pool};
use p256::ecdsa::signature::{Signer as _, Verifier as _};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub const GRANT_LIFETIME_SECS: u64 = 600;
/// Length of an uncompressed SEC1 P-256 public key (`0x04 || x || y`).
pub const RECIPIENT_KEY_LEN: usize = 65;
/// Length of a fixed `r || s` P-256 signature.
pub const RECIPIENT_SIGNATURE_LEN: usize = 64;
/// Domain tag signed by a recovering device when binding a support recovery request to `user_id`.
pub const RECIPIENT_OPEN_TAG: &[u8] = b"melt-support-recovery-open-v1\0";
/// Domain tag signed by a recovering device when retrieving or finishing a request by id.
pub const RECIPIENT_REQUEST_TAG: &[u8] = b"melt-support-recovery-request-v1\0";
/// Domain tag signed by a recovering device when consuming a recovery grant.
pub const RECIPIENT_GRANT_TAG: &[u8] = b"melt-recovery-grant-consume-v1\0";

pub const RECOVERY_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS recovery_shards (
        user_id     TEXT PRIMARY KEY,
        shard       TEXT NOT NULL,
        enrolled_at BIGINT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS recovery_grants (
        id            UUID PRIMARY KEY,
        user_id       TEXT NOT NULL,
        recipient_key TEXT,
        expires_at    BIGINT NOT NULL,
        used          BOOLEAN NOT NULL DEFAULT false
    )",
];

/// Creates the tables. An existing database is brought up to date by the schema migration: name
/// `"melt-auth/recovery"` in the schema file's `include`. A schema file that omits it has the migration remove
/// these tables while they are empty.
pub fn apply(admin: &mut melt_pg::Connection) -> Result<(), PgError> {
    for sql in RECOVERY_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

/// The passkey side of recovery. The real implementation arrives with passkeys.
pub trait Devices: Send + Sync {
    /// Every device currently enrolled for the user.
    fn enrolled(&self, user_id: &str) -> Result<Vec<String>, String>;
    /// Remove every enrolled passkey and end every session. Must be all or nothing.
    fn revoke_all(&self, user_id: &str) -> Result<(), String>;
    /// Send an out-of-band message to one device.
    fn notify(&self, device: &str, message: &str) -> Result<(), String>;
}

#[derive(Debug)]
pub enum FlowError {
    /// Wrong phrase, wrong second factor, unknown user, or a lost race. Never says which.
    Refused,
    RateLimited(Duration),
    Forbidden(&'static str),
    Weak(&'static str),
    /// The audit entry could not be written, so nothing was done.
    AuditUnavailable(AuditError),
    Pg(PgError),
    /// Revoking devices failed. Nothing changed.
    Devices(String),
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlowError::Refused => f.write_str("recovery refused"),
            FlowError::RateLimited(d) => {
                write!(f, "too many attempts, retry in {} s", d.as_secs() + 1)
            }
            FlowError::Forbidden(_) => f.write_str("forbidden"),
            FlowError::Weak(m) => f.write_str(m),
            FlowError::AuditUnavailable(e) => {
                write!(f, "refused because it could not be audited: {e}")
            }
            FlowError::Pg(e) => write!(f, "{e}"),
            FlowError::Devices(e) => write!(f, "could not revoke devices: {e}"),
        }
    }
}

impl std::error::Error for FlowError {}

impl From<PgError> for FlowError {
    fn from(e: PgError) -> Self {
        FlowError::Pg(e)
    }
}

/// What a successful recovery yields: the right to enroll one new passkey before `expires_at`.
/// When `recipient_key` is set (support-assisted recovery), only the holder of that P-256 key can
/// consume the grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub id: String,
    pub user_id: String,
    pub recipient_key: Option<Vec<u8>>,
    pub expires_at: u64,
}

/// Cryptographic proof of possession from a recovering device's P-256 key (`0x04 || x || y`, 65 bytes)
/// using a canonical low-S ECDSA signature (`r || s`, 64 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipientProof {
    pub public_key: Vec<u8>,
    pub signature: Vec<u8>,
}

impl RecipientProof {
    pub fn new(public_key: Vec<u8>, signature: Vec<u8>) -> Self {
        RecipientProof {
            public_key,
            signature,
        }
    }

    /// Sign a proof binding `signing_key`'s public key as the recovering recipient for `user_id` before
    /// operator approvals.
    pub fn for_open(signing_key: &SigningKey, user_id: &str) -> Self {
        let public_key = signing_key
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec();
        let msg = encode_open_proof_message(user_id, &public_key);
        let sig: Signature = signing_key.sign(&msg);
        RecipientProof {
            public_key,
            signature: sig.normalize_s().to_bytes().to_vec(),
        }
    }

    /// Sign a proof binding `signing_key`'s public key to `request_id` and `user_id` for grant recovery.
    pub fn for_request(signing_key: &SigningKey, request_id: &str, user_id: &str) -> Self {
        let public_key = signing_key
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec();
        let msg = encode_request_proof_message(request_id, user_id, &public_key);
        let sig: Signature = signing_key.sign(&msg);
        RecipientProof {
            public_key,
            signature: sig.normalize_s().to_bytes().to_vec(),
        }
    }

    /// Sign a proof binding `signing_key`'s public key to `grant_id` and `user_id` for single-use grant consumption.
    pub fn for_grant(signing_key: &SigningKey, grant_id: &str, user_id: &str) -> Self {
        let public_key = signing_key
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec();
        let msg = encode_grant_proof_message(grant_id, user_id, &public_key);
        let sig: Signature = signing_key.sign(&msg);
        RecipientProof {
            public_key,
            signature: sig.normalize_s().to_bytes().to_vec(),
        }
    }

    /// Verify that `public_key` is a valid uncompressed SEC1 P-256 point and `signature` is a valid
    /// low-S signature over `(RECIPIENT_OPEN_TAG, user_id, public_key)`.
    pub fn verify_open(&self, user_id: &str) -> Result<(), FlowError> {
        let vk = parse_recipient_key(&self.public_key)?;
        let sig = parse_recipient_signature(&self.signature)?;
        let msg = encode_open_proof_message(user_id, &self.public_key);
        vk.verify(&msg, &sig)
            .map_err(|_| FlowError::Forbidden("invalid recovering device proof"))
    }

    /// Verify a proof for retrieving or finishing a request by `request_id` and `user_id`. Accepts either
    /// a request-specific proof or the request's open proof from the same bound recipient key.
    pub fn verify_request(&self, request_id: &str, user_id: &str) -> Result<(), FlowError> {
        let vk = parse_recipient_key(&self.public_key)?;
        let sig = parse_recipient_signature(&self.signature)?;
        let req_msg = encode_request_proof_message(request_id, user_id, &self.public_key);
        if vk.verify(&req_msg, &sig).is_ok() {
            return Ok(());
        }
        let open_msg = encode_open_proof_message(user_id, &self.public_key);
        vk.verify(&open_msg, &sig)
            .map_err(|_| FlowError::Forbidden("invalid recovering device proof"))
    }

    /// Verify that `public_key` is a valid uncompressed SEC1 P-256 point and `signature` is a valid
    /// low-S signature over `(RECIPIENT_GRANT_TAG, grant_id, user_id, public_key)`.
    pub fn verify_grant(&self, grant_id: &str, user_id: &str) -> Result<(), FlowError> {
        let vk = parse_recipient_key(&self.public_key)?;
        let sig = parse_recipient_signature(&self.signature)?;
        let msg = encode_grant_proof_message(grant_id, user_id, &self.public_key);
        vk.verify(&msg, &sig)
            .map_err(|_| FlowError::Forbidden("invalid recovering device grant proof"))
    }
}

pub(crate) fn parse_recipient_key(bytes: &[u8]) -> Result<VerifyingKey, FlowError> {
    if bytes.len() != RECIPIENT_KEY_LEN || bytes[0] != 0x04 {
        return Err(FlowError::Forbidden("invalid recovering device key"));
    }
    VerifyingKey::from_sec1_bytes(bytes)
        .map_err(|_| FlowError::Forbidden("invalid recovering device key"))
}

fn parse_recipient_signature(bytes: &[u8]) -> Result<Signature, FlowError> {
    if bytes.len() != RECIPIENT_SIGNATURE_LEN {
        return Err(FlowError::Forbidden("invalid recovering device signature"));
    }
    let sig = Signature::from_slice(bytes)
        .map_err(|_| FlowError::Forbidden("invalid recovering device signature"))?;
    if sig.normalize_s() != sig {
        return Err(FlowError::Forbidden("high-S recovering device signature"));
    }
    Ok(sig)
}

pub fn encode_open_proof_message(user_id: &str, recipient_key: &[u8]) -> Vec<u8> {
    let mut out = RECIPIENT_OPEN_TAG.to_vec();
    for field in [user_id.as_bytes(), recipient_key] {
        out.extend_from_slice(&(field.len() as u32).to_be_bytes());
        out.extend_from_slice(field);
    }
    out
}

pub fn encode_request_proof_message(
    request_id: &str,
    user_id: &str,
    recipient_key: &[u8],
) -> Vec<u8> {
    let mut out = RECIPIENT_REQUEST_TAG.to_vec();
    for field in [request_id.as_bytes(), user_id.as_bytes(), recipient_key] {
        out.extend_from_slice(&(field.len() as u32).to_be_bytes());
        out.extend_from_slice(field);
    }
    out
}

pub fn encode_grant_proof_message(grant_id: &str, user_id: &str, recipient_key: &[u8]) -> Vec<u8> {
    let mut out = RECIPIENT_GRANT_TAG.to_vec();
    for field in [grant_id.as_bytes(), user_id.as_bytes(), recipient_key] {
        out.extend_from_slice(&(field.len() as u32).to_be_bytes());
        out.extend_from_slice(field);
    }
    out
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// File a single-use grant for `user_id`, valid for ten minutes from `now`. Used by every path that ends in a recovery.
pub(crate) fn file_grant(
    c: &mut melt_pg::Connection,
    user_id: &str,
    recipient_key: Option<&[u8]>,
    now: u64,
) -> Result<Grant, FlowError> {
    if let Some(pk) = recipient_key {
        parse_recipient_key(pk)?;
    }
    let id = uuid::Uuid::new_v4().to_string();
    let expires_at = now + GRANT_LIFETIME_SECS;
    let encoded_key = recipient_key.map(|pk| URL_SAFE_NO_PAD.encode(pk));
    c.query(
        "insert into recovery_grants (id, user_id, recipient_key, expires_at) values ($1::uuid, $2, $3, $4::bigint)",
        &[
            Some(&id),
            Some(user_id),
            encoded_key.as_deref(),
            Some(&expires_at.to_string()),
        ],
    )?;
    Ok(Grant {
        id,
        user_id: user_id.into(),
        recipient_key: recipient_key.map(|pk| pk.to_vec()),
        expires_at,
    })
}

pub(crate) fn consume_bound_grant(
    pool: &Pool,
    wait: Duration,
    now: u64,
    grant_id: &str,
    user_id: &str,
    proof: &RecipientProof,
) -> Result<bool, FlowError> {
    let Ok(parsed_id) = uuid::Uuid::parse_str(grant_id) else {
        return Ok(false);
    };
    if proof.verify_grant(grant_id, user_id).is_err() {
        return Ok(false);
    }
    let id = parsed_id.to_string();
    let now_text = now.to_string();
    let recipient_key = URL_SAFE_NO_PAD.encode(&proof.public_key);
    let r = pool.get(wait)?.query(
        "update recovery_grants set used = true where id = $1::uuid and user_id = $2 and recipient_key = $3 and not used and expires_at > $4::bigint",
        &[Some(&id), Some(user_id), Some(&recipient_key), Some(&now_text)],
    )?;
    Ok(r.affected() == Some(1))
}

pub struct RecoveryService {
    pool: Pool,
    audit: Arc<AuditLog>,
    guard: LoginGuard,
    devices: Arc<dyn Devices>,
    params: KdfParams,
    /// Verified against when the user has no shard, so an unknown user costs the same as a known one.
    decoy: Shard,
    clock: Clock,
    wait: Duration,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

const CLAIMANT: &str = "recovery-claimant";

impl RecoveryService {
    pub fn new(
        pool: Pool,
        audit: Arc<AuditLog>,
        devices: Arc<dyn Devices>,
        guard: LoginGuard,
        params: KdfParams,
    ) -> Result<RecoveryService, FlowError> {
        let (decoy, _) = enroll("decoy", "decoy second factor", params)
            .map_err(|_| FlowError::Weak("bad key cost"))?;
        Ok(RecoveryService {
            pool,
            audit,
            guard,
            devices,
            params,
            decoy,
            clock: Arc::new(now_secs),
            wait: Duration::from_secs(5),
        })
    }

    pub fn with_clock(
        mut self,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> RecoveryService {
        self.clock = Arc::new(clock);
        self
    }

    fn audit_entry(
        &self,
        action: &str,
        actor: &str,
        kind: ActorKind,
        user_id: &str,
        result: AuditResult,
        note: Option<String>,
    ) -> Result<(), FlowError> {
        self.audit
            .record(&AuditEntry {
                action: action.into(),
                actor_id: actor.into(),
                actor_kind: kind,
                resource_type: "recovery".into(),
                resource_id: user_id.into(),
                result,
                justification: note,
                on_behalf_of: None,
            })
            .map_err(FlowError::AuditUnavailable)
    }

    /// The signed-in person sets up, or replaces, their own recovery shard. Returns the phrase to show once.
    pub fn enroll(
        &self,
        who: &Principal,
        user_id: &str,
        second_factor: &str,
    ) -> Result<Zeroizing<String>, FlowError> {
        if who.kind != TokenKind::User || who.twin.is_some() || who.sub != user_id {
            return Err(FlowError::Forbidden(
                "only a person may set up their own recovery",
            ));
        }
        let (shard, phrase) = enroll(user_id, second_factor, self.params).map_err(|e| match e {
            RecoveryError::Weak(m) => FlowError::Weak(m),
            _ => FlowError::Refused,
        })?;
        self.audit_entry(
            "recovery.enroll",
            &who.sub,
            ActorKind::User,
            user_id,
            AuditResult::Allowed,
            None,
        )?;
        let now = (self.clock)().to_string();
        self.pool.get(self.wait)?.query(
            "insert into recovery_shards (user_id, shard, enrolled_at) values ($1, $2, $3::bigint) on conflict (user_id) do update set shard = excluded.shard, enrolled_at = excluded.enrolled_at",
            &[Some(user_id), Some(&shard.encode()), Some(&now)],
        )?;
        Ok(phrase)
    }

    pub fn has_shard(&self, user_id: &str) -> Result<bool, FlowError> {
        let r = self.pool.get(self.wait)?.query(
            "select 1 from recovery_shards where user_id = $1",
            &[Some(user_id)],
        )?;
        Ok(!r.rows.is_empty())
    }

    /// Complete a recovery. `ip` is the caller's address, for rate limiting and the audit note.
    pub fn recover(
        &self,
        ip: &str,
        user_id: &str,
        phrase: &str,
        second_factor: &str,
    ) -> Result<Grant, FlowError> {
        if let Decision::Denied { retry_after } = self.guard.check(ip, user_id, Instant::now()) {
            return Err(FlowError::RateLimited(retry_after));
        }
        self.audit_entry(
            "recovery.attempt",
            CLAIMANT,
            ActorKind::System,
            user_id,
            AuditResult::Allowed,
            Some(format!("from {ip}")),
        )?;
        let stored = self.pool.get(self.wait)?.query(
            "select shard from recovery_shards where user_id = $1",
            &[Some(user_id)],
        )?;
        let shard = stored
            .rows
            .first()
            .and_then(|r| r[0].as_deref())
            .and_then(Shard::decode);
        let checked = match &shard {
            Some(s) => verify(user_id, phrase, second_factor, s),
            None => {
                let _ = verify("decoy", phrase, second_factor, &self.decoy);
                Err(RecoveryError::Refused)
            }
        };
        if checked.is_err() {
            self.guard.record_failure(ip, user_id, Instant::now());
            let _ = self.audit_entry(
                "recovery.failed",
                CLAIMANT,
                ActorKind::System,
                user_id,
                AuditResult::Denied,
                Some(format!("from {ip}")),
            );
            return Err(FlowError::Refused);
        }
        let shard_text = shard.map(|s| s.encode()).unwrap_or_default();
        // The proof checked out. That is all this entry says: the shard may still be spent by someone else first.
        self.audit_entry(
            "recovery.verified",
            CLAIMANT,
            ActorKind::System,
            user_id,
            AuditResult::Allowed,
            Some(format!("from {ip}")),
        )?;
        let grant = match self.complete(user_id, &shard_text) {
            Ok(g) => g,
            Err(e) => {
                let _ = self.audit_entry(
                    "recovery.failed",
                    CLAIMANT,
                    ActorKind::System,
                    user_id,
                    AuditResult::Denied,
                    Some(format!("from {ip}: not completed")),
                );
                return Err(e);
            }
        };
        self.guard.record_account_success(user_id);
        Ok(grant)
    }

    /// Spend the shard, revoke and notify devices, and file the grant, all or nothing.
    fn complete(&self, user_id: &str, shard_text: &str) -> Result<Grant, FlowError> {
        let mut c = self.pool.get(self.wait)?;
        c.batch_execute("begin")?;
        let outcome = (|| -> Result<Grant, FlowError> {
            let spent = c.query(
                "delete from recovery_shards where user_id = $1 and shard = $2",
                &[Some(user_id), Some(shard_text)],
            )?;
            if spent.affected() != Some(1) {
                // Someone else spent it first, or it was replaced while we verified.
                return Err(FlowError::Refused);
            }
            // Only the caller that spent the shard gets here, so there is one "succeeded" entry per grant. It comes
            // before any device is touched and before the commit: if it cannot be written, nothing is spent,
            // revoked, or granted.
            self.audit_entry(
                "recovery.succeeded",
                CLAIMANT,
                ActorKind::System,
                user_id,
                AuditResult::Allowed,
                None,
            )?;
            let devices = self.devices.enrolled(user_id).map_err(FlowError::Devices)?;
            self.devices
                .revoke_all(user_id)
                .map_err(FlowError::Devices)?;
            for d in &devices {
                if self
                    .devices
                    .notify(
                        d,
                        "Recovery was completed on your account and all devices were removed. If this was not you, contact your administrator now.",
                    )
                    .is_err()
                {
                    let _ = self.audit_entry(
                        "recovery.notify_failed",
                        CLAIMANT,
                        ActorKind::System,
                        user_id,
                        AuditResult::Denied,
                        Some(format!("device {d}")),
                    );
                }
            }
            let grant = file_grant(&mut c, user_id, None, (self.clock)())?;
            Ok(grant)
        })();
        match &outcome {
            Ok(_) => {
                if let Err(e) = c.batch_execute("commit") {
                    let _ = c.batch_execute("rollback");
                    return Err(e.into());
                }
            }
            Err(_) => {
                let _ = c.batch_execute("rollback");
            }
        }
        outcome
    }

    /// Remove grants that no one can use any more. Returns how many. Run it from the maintenance job, `purge::run`.
    pub fn purge_expired(&self, now: u64) -> Result<usize, FlowError> {
        let cutoff = now
            .saturating_sub(crate::token::CLOCK_SKEW_SECS)
            .to_string();
        Ok(self
            .pool
            .get(self.wait)?
            .query(
                "delete from recovery_grants where expires_at < $1::bigint",
                &[Some(&cutoff)],
            )?
            .affected()
            .unwrap_or(0) as usize)
    }

    /// Use an unbound self-recovery grant to enroll a new passkey. True for exactly one caller, once,
    /// before it expires, for its own user. Support-recovery grants are bound to a recipient key and
    /// are always refused here without being marked used.
    pub fn consume_grant(&self, grant_id: &str, user_id: &str) -> Result<bool, FlowError> {
        let Ok(parsed_id) = uuid::Uuid::parse_str(grant_id) else {
            return Ok(false);
        };
        let id = parsed_id.to_string();
        let now = (self.clock)().to_string();
        let r = self.pool.get(self.wait)?.query(
            "update recovery_grants set used = true where id = $1::uuid and user_id = $2 and recipient_key is null and not used and expires_at > $3::bigint",
            &[Some(&id), Some(user_id), Some(&now)],
        )?;
        Ok(r.affected() == Some(1))
    }

    /// Use a recipient-bound grant to enroll the bound recovering device key. Verifies the proof of
    /// possession over `(grant_id, user_id, recipient_key)` before touching the store, so an operator,
    /// a caller of `finish`, or a holder of a stolen grant ID with another key can neither consume nor
    /// burn the grant.
    pub fn consume_grant_for_recipient(
        &self,
        grant_id: &str,
        user_id: &str,
        proof: &RecipientProof,
    ) -> Result<bool, FlowError> {
        consume_bound_grant(
            &self.pool,
            self.wait,
            (self.clock)(),
            grant_id,
            user_id,
            proof,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::generate_signing_key;

    #[test]
    fn recipient_proof_separates_domains_users_and_keys_and_refuses_high_s() {
        let ada_key = generate_signing_key().unwrap();
        let mallory_key = generate_signing_key().unwrap();
        let open_proof = RecipientProof::for_open(&ada_key, "ada");
        assert!(open_proof.verify_open("ada").is_ok());
        assert!(open_proof.verify_open("mallory").is_err());

        // Swapping the public key or replaying the open proof as a grant proof is refused.
        let mut swapped = open_proof.clone();
        swapped.public_key = mallory_key
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec();
        assert!(swapped.verify_open("ada").is_err());
        let grant_id = "00000000-0000-0000-0000-000000000001";
        assert!(open_proof.verify_grant(grant_id, "ada").is_err());

        let req_proof = RecipientProof::for_request(&ada_key, grant_id, "ada");
        assert!(req_proof.verify_request(grant_id, "ada").is_ok());
        assert!(open_proof.verify_request(grant_id, "ada").is_ok());
        assert!(req_proof.verify_grant(grant_id, "ada").is_err());

        let grant_proof = RecipientProof::for_grant(&ada_key, grant_id, "ada");
        assert!(grant_proof.verify_grant(grant_id, "ada").is_ok());
        assert!(grant_proof.verify_grant(grant_id, "mallory").is_err());
        assert!(grant_proof
            .verify_grant("00000000-0000-0000-0000-000000000002", "ada")
            .is_err());

        // High-S form of a valid signature is refused.
        let low = Signature::from_slice(&grant_proof.signature).unwrap();
        let (r, s) = low.split_scalars();
        let high = Signature::from_scalars(r.to_bytes(), (-*s.as_ref()).to_bytes()).unwrap();
        let high_proof =
            RecipientProof::new(grant_proof.public_key.clone(), high.to_bytes().to_vec());
        assert!(high_proof.verify_grant(grant_id, "ada").is_err());
    }
}
