//! The single-writer journal.
//!
//! One append-only file. Each record is `len (u32 LE) || payload || hash`,
//! where `payload` is canonical CBOR `[event, audit-or-null]` and
//! `hash = SHA-256(previous hash || len || payload)`. The state event and its
//! signed audit record are one payload, so they commit or fail together. An
//! append is acknowledged only after fsync. A record can also be written
//! first ([`Journal::write`]) and made durable later by
//! [`Durability::wait_group`], which callers run without the runtime's state
//! lock: every caller waiting at once shares one fsync (group commit). The
//! caller that runs that fsync first holds the group open for at most
//! [`GROUP_WAIT`] or [`GROUP_MAX_BYTES`], so callers that arrive close together
//! join it. An fsync that fails poisons the [`Durability`] for good, so no
//! later fsync can report bytes durable that the failed one lost. The file is
//! held under an
//! exclusive advisory lock for the life of the [`Journal`]: a second opener on
//! the same host is refused. That excludes a second local writer only. It is
//! not fencing of a partitioned host (ADR 0010 item 2, not implemented).
//!
//! Replay is bounded by [`MAX_RECORDS`] and [`MAX_BYTES`]. A journal over
//! either bound is refused, and so is an append that would cross it. The bound
//! is taken back by compaction ([`Journal::rotate`], planned by
//! `journal_compact`, ADR 0024 "Journal compaction and sizing"). An incomplete or hash-failing record that
//! reaches end of file is a torn tail from a crash: it is dropped and the file
//! truncated to the last good record. Any other damage refuses the journal.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

use ciborium::Value;
use sha2::{Digest, Sha256};

use crate::audit::SignedAudit;
use crate::codec::{self, CodecError, Fields};
use crate::latch::Scope;

pub const MAX_RECORDS: u64 = 1 << 20;
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The record bound in force: [`MAX_RECORDS`], or a test's own.
pub fn max_records() -> u64 {
    #[cfg(test)]
    if let Some((_, r)) = TEST_BOUNDS.with(|b| b.get()) {
        return r;
    }
    #[cfg(feature = "test-journal-bounds")]
    if let Some((_, r)) = process_bounds() {
        return r;
    }
    MAX_RECORDS
}

/// The byte bound in force: [`MAX_BYTES`], or a test's own.
pub fn max_bytes() -> u64 {
    #[cfg(test)]
    if let Some((b, _)) = TEST_BOUNDS.with(|b| b.get()) {
        return b;
    }
    #[cfg(feature = "test-journal-bounds")]
    if let Some((b, _)) = process_bounds() {
        return b;
    }
    MAX_BYTES
}

#[cfg(feature = "test-journal-bounds")]
static PROCESS_BOUNDS: (std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64) = (
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
);

#[cfg(feature = "test-journal-bounds")]
fn process_bounds() -> Option<(u64, u64)> {
    use std::sync::atomic::Ordering::SeqCst;
    match PROCESS_BOUNDS.0.load(SeqCst) {
        0 => None,
        b => Some((b, PROCESS_BOUNDS.1.load(SeqCst))),
    }
}

/// Test-only: smaller bounds for the whole process (every thread).
#[cfg(feature = "test-journal-bounds")]
pub fn set_test_bounds(bytes: u64, records: u64) {
    use std::sync::atomic::Ordering::SeqCst;
    PROCESS_BOUNDS.1.store(records, SeqCst);
    PROCESS_BOUNDS.0.store(bytes, SeqCst);
}

#[cfg(test)]
thread_local! {
    /// Test-only: bounds smaller than the real ones, for the calling thread.
    pub(crate) static TEST_BOUNDS: std::cell::Cell<Option<(u64, u64)>> =
        const { std::cell::Cell::new(None) };
}

pub const MAX_PAYLOAD: usize = 1 << 17;
/// Core compacts a journal that passes this share of either bound, once its
/// records are shipped and verified (ADR 0024).
pub const COMPACT_PERCENT: u64 = 50;
/// Core warns once a journal passes this share of either bound (ADR 0024).
pub const WARN_PERCENT: u64 = 75;
/// The most entries of one list a [`Event::Compacted`] record carries.
pub const COMPACTED_CHUNK: usize = 64;
/// The record kind of [`Event::IncidentBlocksCleared`].
const KIND_BLOCKS_CLEARED: u64 = 30;
/// The longest a group commit waits for more records before its fsync.
pub const GROUP_WAIT: Duration = Duration::from_millis(2);
/// A group commit stops waiting once this many written bytes are not durable.
pub const GROUP_MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug)]
pub enum JournalError {
    Io(io::Error),
    /// Another writer holds the journal.
    Locked,
    /// Damage that is not a torn tail. The store must not start.
    Corrupt(&'static str),
    /// Over the replay bound.
    TooLarge,
    /// An earlier failed append or fsync left the file in an unknown state.
    Broken,
}

impl From<io::Error> for JournalError {
    fn from(e: io::Error) -> Self {
        JournalError::Io(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Denied = 1,
    Expired = 2,
    Invalidated = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: [u8; 16],
    pub uid: u32,
    pub service_id: [u8; 16],
    pub incarnation_id: [u8; 16],
    pub nonce: [u8; 16],
    pub policy_epoch: u64,
    pub created: u64,
    pub expiry: u64,
    /// Whether a provider credential backs the session. None does in this subset.
    pub provider_credential: bool,
    /// Digest of the deployed workload image or spec this session is bound to.
    /// Never all zero: an unbound session is refused at prepare.
    pub digest: [u8; 32],
    /// Latest instant any authority of this session may last, or 0 for none.
    /// Prepare and every renewal are capped by it.
    pub job_deadline: u64,
    /// The policy-approved local window in seconds. A renewal never exceeds it.
    pub window_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Bootstrap {
        store_id: [u8; 16],
        incarnation: u64,
        time: u64,
    },
    /// A process start. Opens a new audit stream epoch under `audit_key`.
    Started {
        time: u64,
        epoch: u64,
        audit_key: [u8; 65],
        prev_head: [u8; 32],
    },
    CleanShutdown {
        time: u64,
    },
    PolicyApplied {
        time: u64,
        policy: Vec<u8>,
    },
    SessionPrepared(SessionRecord),
    SessionBound {
        id: [u8; 16],
        time: u64,
    },
    SessionClosed {
        id: [u8; 16],
        reason: CloseReason,
        time: u64,
    },
    /// A bound session's local deadline moved later, to `expiry`. Never holds
    /// evidence, only the result. Replay refuses one that does not extend, that
    /// is not on a bound session, or that outlasts the job deadline.
    SessionRenewed {
        id: [u8; 16],
        expiry: u64,
        time: u64,
    },
    /// The renewals of a bound session that a compaction folded into one
    /// record (ADR 0024, "Renewals of an open session"): the newest expiry,
    /// and `time`, the time of the newest renewal folded. Replay takes it in
    /// place of the renewals: it must extend, it must lie inside the session's
    /// window from `time`, and it must not outlast the job deadline. Only a
    /// compaction writes one. Journal type 42. Holds no evidence and no secret.
    SessionRenewalsFolded {
        id: [u8; 16],
        expiry: u64,
        time: u64,
    },
    Denial {
        latch_seq: u64,
        scope: Scope,
        time: u64,
        uid: u32,
    },
    /// A responder confirmed the denials up to `latch_seq` with `torn` torn slots.
    ReconcileConfirmed {
        time: u64,
        uid: u32,
        latch_seq: u64,
        torn: u64,
    },
    /// A refusal or observation that changes no state but must be audited.
    AuditOnly {
        time: u64,
    },
    /// An administrator cleared the blocks of refused `TooManyIncidents`
    /// reports: the latch sequence and the scope of each (ADR 0010).
    IncidentBlocksCleared {
        time: u64,
        uid: u32,
        blocks: Vec<(u64, Scope)>,
    },
    /// The vault file at `counter` has manifest hash `manifest_hash`. Journaled
    /// before the file is installed. `kind` is one of the `VAULT_*` constants.
    VaultCommit {
        time: u64,
        kind: u8,
        counter: u64,
        manifest_hash: [u8; 32],
    },
    /// A secret version was released to its broker. Holds names, never values.
    SecretReleased {
        time: u64,
        session_id: [u8; 16],
        broker_uid: u32,
        path: String,
        version: u64,
    },
    /// A vault backup was taken at `counter`.
    VaultBackedUp {
        time: u64,
        counter: u64,
        manifest_hash: [u8; 32],
    },
    /// This journal begins a restored store. It records where it came from.
    Restored {
        time: u64,
        prior_incarnation: u64,
        from_counter: u64,
        from_hash: [u8; 32],
        /// 1 if freshness was proven against an external checkpoint, 0 if not.
        freshness_proven: u8,
        /// Evidence kind; see `vault::FENCING_*`.
        evidence: u8,
    },
    /// A provider mint reserved before the broker calls the provider. Names
    /// and bounds only. `scopes` are joined with `\n`.
    ProviderMintIntent {
        time: u64,
        session_id: [u8; 16],
        broker_uid: u32,
        operation_id: [u8; 16],
        path: String,
        scopes: String,
        requested_secs: u64,
        deadline: u64,
    },
    /// The outcome of a reserved mint. `kind` is one of the `MINT_*` constants.
    /// `handle_digest` is zero when no credential is known to exist. For
    /// `MINT_UNKNOWN`, `provider_expires_at` is the latest a credential could
    /// remain valid. Never holds a secret or a handle.
    ProviderMintOutcome {
        time: u64,
        operation_id: [u8; 16],
        kind: u8,
        violation: u8,
        handle_digest: [u8; 32],
        provider_expires_at: u64,
        granted: String,
    },
    /// A revocation step for a lease. `status` is one of the `REVOKE_*` constants.
    ProviderRevoke {
        time: u64,
        operation_id: [u8; 16],
        actor_uid: u32,
        status: u8,
    },
    /// One proxied request, or one reauthorization of its stream, authorized
    /// by core. `kind` is `PROXY_USE`, `PROXY_REAUTH` or `DB_CONNECT`. `request_hash` is the
    /// SHA-256 of the validated request object. Never holds a credential or a
    /// request body.
    ProxyIntent {
        time: u64,
        session_id: [u8; 16],
        broker_uid: u32,
        kind: u8,
        request_hash: [u8; 32],
    },
    /// One deduplicated leak incident the monitor found in a privileged raw
    /// log source (ADR 0006). Holds the keyed fingerprint and the position,
    /// never the matched bytes and never an excerpt. `lease` is all zero when
    /// the hit is a pattern or entropy guess with no attribution, which
    /// freezes the source and revokes nothing.
    LeakIncident {
        time: u64,
        source: String,
        generation: u64,
        segment: u64,
        offset: u64,
        length: u64,
        fingerprint: [u8; 32],
        lease: [u8; 16],
        detector_version: u32,
        /// `INCIDENT_ATTRIBUTED` or `INCIDENT_UNATTRIBUTED`.
        kind: u8,
    },
    /// The monitor's authoritative cursor for one source. A restarting worker
    /// resumes from here, so it is written only after every incident of the
    /// range it covers.
    MonitorCursor {
        time: u64,
        source: String,
        generation: u64,
        segment: u64,
        offset: u64,
        incidents: u64,
    },
    /// A recorded loss in a raw log source. The cursor may not pass a loss
    /// that this record does not cover.
    MonitorGap {
        time: u64,
        source: String,
        generation: u64,
        segment: u64,
        offset: u64,
        bytes_lost: u64,
        /// See `log_source::GapKind`.
        kind: u8,
    },
    /// One step of a manual rotation job (ADR 0007). With `intent` 0 it
    /// settles the job to `state`. With a non-zero `intent` it is the intent of
    /// that provider effect, journaled before the broker is asked, and `state`
    /// is the state the job holds while the effect is in flight. An intent
    /// with no settling record is an outcome nobody knows.
    RotationStep {
        time: u64,
        job_id: [u8; 16],
        operation_id: [u8; 16],
        identity: String,
        path: String,
        actor_uid: u32,
        intent: u8,
        state: u8,
        old_version: u64,
        new_version: u64,
        policy_epoch: u64,
        deadline: u64,
        /// A `REVOKE_*` code for the candidate or old retirement, else 0.
        provider_status: u8,
        /// The incident lease the job answers, or zeros.
        lease: [u8; 16],
        /// Digest of the candidate's handle, or zeros. Never the handle.
        candidate: [u8; 32],
        /// The vault commit this step carries, in the same record: its kind
        /// (a `VAULT_ROTATION_*` constant), counter and manifest hash. The
        /// record is journal type 25. A step with no vault change is type 23.
        vault: Option<(u8, u64, [u8; 32])>,
        /// The job's overlap cap in seconds (ADR 0007), carried by every step
        /// of a job started with one. Journal types 28 (no vault) and 29
        /// (vault) carry it. Zero is the type 23 and 25 encoding, which
        /// predates the cap.
        overlap_secs: u64,
    },
    /// One approved team operation (ADR 0001), consumed and applied in this
    /// one record. `kind` is an `ApprovalAction`. For a policy apply or a
    /// roster change `payload` is the new canonical policy or roster, so replay
    /// rebuilds the state. `tier` is an `ApproverTier`: always software here.
    TeamApproval {
        time: u64,
        actor_uid: u32,
        kind: u8,
        operation_id: [u8; 16],
        request_hash: [u8; 32],
        target_version: u64,
        expected_base_hash: [u8; 32],
        policy_epoch: u64,
        roster_epoch: u64,
        tier: u8,
        signers: u8,
        recipient: [u8; 32],
        payload: Vec<u8>,
    },
    /// A restore carried the team state of the prior incarnation into this
    /// one (ADR 0005). `roster` is the canonical roster. `policy` is the
    /// canonical team policy that governed, or empty when no team policy did.
    /// Journal type 26. Replay rebuilds the roster and the team mode, so a
    /// restored team store stays a team store.
    TeamCarried {
        time: u64,
        prior_incarnation: u64,
        roster: Vec<u8>,
        policy: Vec<u8>,
    },
    /// A pending approval request (ADR 0001): core generated it and accepts
    /// only a bundle for these exact bytes. `request` is the canonical
    /// request, so replay rebuilds its hash, its target and its wall-clock
    /// deadline (`expires_at`). Journal type 27. A bundle executed later
    /// consumes it (`TeamApproval`, type 24). It is no audit-bearing record:
    /// it changes no authority.
    TeamRequested {
        time: u64,
        actor_uid: u32,
        request: Vec<u8>,
    },
    /// One step of a shard migration (ADR 0019): `kind` is a `MIGRATION_*`
    /// constant, `id` the migration, `counter` and `hash` the source vault's
    /// commit the migration is bound to, `peer` a digest of the other side's
    /// transport public key (zeros when none). Journal type 40. Holds no key
    /// and no secret.
    MigrationStep {
        time: u64,
        kind: u8,
        id: [u8; 16],
        counter: u64,
        hash: [u8; 32],
        peer: [u8; 32],
    },
    /// The state of records a compaction removed (ADR 0024): the audit stream
    /// epochs they opened (`epochs`, oldest first, with the record count and
    /// head each held), the newest audit record's hash (`audit_head`), the
    /// fence step records and the signing refusal summaries they held. A
    /// compacted journal holds one or more of these right after its
    /// `Bootstrap`, so that replay, the audit verifier and the epochs answer
    /// continue the chain across the switch. Journal type 41. Holds no
    /// secret.
    Compacted {
        /// The newest time of the removed records.
        time: u64,
        audit_head: [u8; 32],
        epochs: Vec<SealedEpoch>,
        fence_records: Vec<(u8, u16, [u8; 32])>,
        /// Uid, window start and stream epoch of each summary.
        summaries: Vec<(u32, u64, u64)>,
    },
}

/// One audit stream epoch whose records a compaction removed from the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedEpoch {
    pub epoch: u64,
    pub audit_key: [u8; 65],
    pub prev_head: [u8; 32],
    pub records: u64,
    pub head_hash: [u8; 32],
}

/// A hit on a known lease's fingerprint: it denies.
pub const INCIDENT_ATTRIBUTED: u8 = 1;
/// A vendor-pattern or entropy hit with no lease: it freezes, never denies.
pub const INCIDENT_UNATTRIBUTED: u8 = 2;

/// Longest canonical approval request one journal record holds.
pub const MAX_TEAM_REQUEST: usize = 8 * 1024;

/// Longest source id in one event.
pub const MAX_SOURCE_ID: usize = 128;

pub const PROXY_USE: u8 = 1;
pub const PROXY_REAUTH: u8 = 2;
/// One Postgres connection authorized for a static-key broker. The hash is
/// the connection descriptor's ([`crate::runtime::db_connect_hash`]).
pub const DB_CONNECT: u8 = 3;

pub const MINT_ACCEPTED: u8 = 1;
pub const MINT_REJECTED: u8 = 2;
pub const MINT_NOT_ISSUED: u8 = 3;
pub const MINT_UNKNOWN: u8 = 4;

pub const REVOKE_ORDERED: u8 = 0;
pub const REVOKE_CONFIRMED: u8 = 1;
pub const REVOKE_PENDING: u8 = 2;
pub const REVOKE_UNSUPPORTED: u8 = 3;
pub const REVOKE_FAILED: u8 = 4;
/// A rotation retire denied the old credential and open sessions remain
/// ([`crate::provider::RevokeOutcome::Residual`]).
pub const REVOKE_RESIDUAL: u8 = 5;

/// Longest joined scope list in one event (64 scopes of 128 bytes plus joins).
const MAX_SCOPE_JOIN: usize = 64 * 129;

/// `Event::MigrationStep` kinds (ADR 0019). Source side: begun (fenced),
/// exported, erased, aborted. Target side: received, activated.
pub const MIGRATION_BEGUN: u8 = 1;
pub const MIGRATION_EXPORTED: u8 = 2;
pub const MIGRATION_ERASED: u8 = 3;
pub const MIGRATION_ABORTED: u8 = 4;
pub const MIGRATION_RECEIVED: u8 = 5;
pub const MIGRATION_ACTIVATED: u8 = 6;

pub const VAULT_INIT: u8 = 1;
pub const VAULT_IMPORT: u8 = 2;
pub const VAULT_RETIRE: u8 = 3;
pub const VAULT_RESTORE: u8 = 4;
/// A rotation stage report sealed the candidate (`RotationStep` with a vault).
pub const VAULT_ROTATION_STAGE: u8 = 5;
/// A rotation activation flipped candidate and old version.
pub const VAULT_ROTATION_ACTIVATE: u8 = 6;
/// A rotation erased a candidate or a retiring version.
pub const VAULT_ROTATION_ERASE: u8 = 7;
/// A team roster or team policy change re-stamped the vault's team anchor.
pub const VAULT_TEAM: u8 = 8;
/// A seal migration or KEK rotation rewrapped every key under a new backend or
/// KEK in one commit (ADR 0026). This is a vault commit kind, not a record type.
pub const VAULT_SEAL_MIGRATE: u8 = 9;
/// A sync import installed or retired a set of synced static secrets in one
/// commit (ADR 0041). An older build cannot replay a journal that holds it.
pub const VAULT_SYNC_IMPORT: u8 = 10;

impl Event {
    pub fn time(&self) -> u64 {
        match self {
            Event::Bootstrap { time, .. }
            | Event::Started { time, .. }
            | Event::CleanShutdown { time }
            | Event::PolicyApplied { time, .. }
            | Event::SessionBound { time, .. }
            | Event::SessionClosed { time, .. }
            | Event::SessionRenewed { time, .. }
            | Event::SessionRenewalsFolded { time, .. }
            | Event::Denial { time, .. }
            | Event::ReconcileConfirmed { time, .. }
            | Event::AuditOnly { time }
            | Event::IncidentBlocksCleared { time, .. }
            | Event::VaultCommit { time, .. }
            | Event::SecretReleased { time, .. }
            | Event::VaultBackedUp { time, .. }
            | Event::Restored { time, .. }
            | Event::ProviderMintIntent { time, .. }
            | Event::ProviderMintOutcome { time, .. }
            | Event::ProviderRevoke { time, .. }
            | Event::ProxyIntent { time, .. }
            | Event::LeakIncident { time, .. }
            | Event::MonitorCursor { time, .. }
            | Event::MonitorGap { time, .. }
            | Event::RotationStep { time, .. }
            | Event::TeamApproval { time, .. }
            | Event::TeamCarried { time, .. }
            | Event::TeamRequested { time, .. }
            | Event::MigrationStep { time, .. }
            | Event::Compacted { time, .. } => *time,
            Event::SessionPrepared(s) => s.created,
        }
    }

    fn encode(&self) -> Value {
        use codec::{array, bytes, uint};
        match self {
            Event::Bootstrap {
                store_id,
                incarnation,
                time,
            } => array(vec![
                uint(1),
                bytes(store_id),
                uint(*incarnation),
                uint(*time),
            ]),
            Event::Started {
                time,
                epoch,
                audit_key,
                prev_head,
            } => array(vec![
                uint(2),
                uint(*time),
                uint(*epoch),
                bytes(audit_key),
                bytes(prev_head),
            ]),
            Event::CleanShutdown { time } => array(vec![uint(3), uint(*time)]),
            Event::PolicyApplied { time, policy } => {
                array(vec![uint(4), uint(*time), bytes(policy)])
            }
            Event::SessionPrepared(s) => array(vec![
                uint(5),
                bytes(&s.id),
                uint(u64::from(s.uid)),
                bytes(&s.service_id),
                bytes(&s.incarnation_id),
                bytes(&s.nonce),
                uint(s.policy_epoch),
                uint(s.created),
                uint(s.expiry),
                uint(u64::from(s.provider_credential)),
                bytes(&s.digest),
                uint(s.job_deadline),
                uint(s.window_secs),
            ]),
            Event::SessionRenewed { id, expiry, time } => {
                array(vec![uint(19), bytes(id), uint(*expiry), uint(*time)])
            }
            Event::SessionRenewalsFolded { id, expiry, time } => {
                array(vec![uint(42), bytes(id), uint(*expiry), uint(*time)])
            }
            Event::SessionBound { id, time } => array(vec![uint(6), bytes(id), uint(*time)]),
            Event::SessionClosed { id, reason, time } => {
                array(vec![uint(7), bytes(id), uint(*reason as u64), uint(*time)])
            }
            Event::Denial {
                latch_seq,
                scope,
                time,
                uid,
            } => array(vec![
                uint(8),
                uint(*latch_seq),
                uint(u64::from(scope.kind())),
                bytes(&scope.id_bytes()),
                uint(*time),
                uint(u64::from(*uid)),
            ]),
            Event::ReconcileConfirmed {
                time,
                uid,
                latch_seq,
                torn,
            } => array(vec![
                uint(9),
                uint(*time),
                uint(u64::from(*uid)),
                uint(*latch_seq),
                uint(*torn),
            ]),
            Event::AuditOnly { time } => array(vec![uint(10), uint(*time)]),
            Event::IncidentBlocksCleared { time, uid, blocks } => {
                let mut v = vec![
                    uint(KIND_BLOCKS_CLEARED),
                    uint(*time),
                    uint(u64::from(*uid)),
                ];
                v.push(uint(blocks.len() as u64));
                for (seq, scope) in blocks {
                    v.push(uint(*seq));
                    v.push(uint(u64::from(scope.kind())));
                    v.push(bytes(&scope.id_bytes()));
                }
                array(v)
            }
            Event::VaultCommit {
                time,
                kind,
                counter,
                manifest_hash,
            } => array(vec![
                uint(11),
                uint(*time),
                uint(u64::from(*kind)),
                uint(*counter),
                bytes(manifest_hash),
            ]),
            Event::SecretReleased {
                time,
                session_id,
                broker_uid,
                path,
                version,
            } => array(vec![
                uint(12),
                uint(*time),
                bytes(session_id),
                uint(u64::from(*broker_uid)),
                codec::text(path),
                uint(*version),
            ]),
            Event::VaultBackedUp {
                time,
                counter,
                manifest_hash,
            } => array(vec![
                uint(13),
                uint(*time),
                uint(*counter),
                bytes(manifest_hash),
            ]),
            Event::Restored {
                time,
                prior_incarnation,
                from_counter,
                from_hash,
                freshness_proven,
                evidence,
            } => array(vec![
                uint(14),
                uint(*time),
                uint(*prior_incarnation),
                uint(*from_counter),
                bytes(from_hash),
                uint(u64::from(*freshness_proven)),
                uint(u64::from(*evidence)),
            ]),
            Event::ProxyIntent {
                time,
                session_id,
                broker_uid,
                kind,
                request_hash,
            } => array(vec![
                uint(18),
                uint(*time),
                bytes(session_id),
                uint(u64::from(*broker_uid)),
                uint(u64::from(*kind)),
                bytes(request_hash),
            ]),
            Event::ProviderMintIntent {
                time,
                session_id,
                broker_uid,
                operation_id,
                path,
                scopes,
                requested_secs,
                deadline,
            } => array(vec![
                uint(15),
                uint(*time),
                bytes(session_id),
                uint(u64::from(*broker_uid)),
                bytes(operation_id),
                codec::text(path),
                codec::text(scopes),
                uint(*requested_secs),
                uint(*deadline),
            ]),
            Event::ProviderMintOutcome {
                time,
                operation_id,
                kind,
                violation,
                handle_digest,
                provider_expires_at,
                granted,
            } => array(vec![
                uint(16),
                uint(*time),
                bytes(operation_id),
                uint(u64::from(*kind)),
                uint(u64::from(*violation)),
                bytes(handle_digest),
                uint(*provider_expires_at),
                codec::text(granted),
            ]),
            Event::ProviderRevoke {
                time,
                operation_id,
                actor_uid,
                status,
            } => array(vec![
                uint(17),
                uint(*time),
                bytes(operation_id),
                uint(u64::from(*actor_uid)),
                uint(u64::from(*status)),
            ]),
            Event::LeakIncident {
                time,
                source,
                generation,
                segment,
                offset,
                length,
                fingerprint,
                lease,
                detector_version,
                kind,
            } => array(vec![
                uint(20),
                uint(*time),
                codec::text(source),
                uint(*generation),
                uint(*segment),
                uint(*offset),
                uint(*length),
                bytes(fingerprint),
                bytes(lease),
                uint(u64::from(*detector_version)),
                uint(u64::from(*kind)),
            ]),
            Event::MonitorCursor {
                time,
                source,
                generation,
                segment,
                offset,
                incidents,
            } => array(vec![
                uint(21),
                uint(*time),
                codec::text(source),
                uint(*generation),
                uint(*segment),
                uint(*offset),
                uint(*incidents),
            ]),
            Event::MonitorGap {
                time,
                source,
                generation,
                segment,
                offset,
                bytes_lost,
                kind,
            } => array(vec![
                uint(22),
                uint(*time),
                codec::text(source),
                uint(*generation),
                uint(*segment),
                uint(*offset),
                uint(*bytes_lost),
                uint(u64::from(*kind)),
            ]),
            Event::RotationStep {
                time,
                job_id,
                operation_id,
                identity,
                path,
                actor_uid,
                intent,
                state,
                old_version,
                new_version,
                policy_epoch,
                deadline,
                provider_status,
                lease,
                candidate,
                vault,
                overlap_secs,
            } => {
                let mut v = vec![
                    uint(match (vault.is_some(), *overlap_secs != 0) {
                        (false, false) => 23,
                        (true, false) => 25,
                        (false, true) => 28,
                        (true, true) => 29,
                    }),
                    uint(*time),
                    bytes(job_id),
                    bytes(operation_id),
                    codec::text(identity),
                    codec::text(path),
                    uint(u64::from(*actor_uid)),
                    uint(u64::from(*intent)),
                    uint(u64::from(*state)),
                    uint(*old_version),
                    uint(*new_version),
                    uint(*policy_epoch),
                    uint(*deadline),
                    uint(u64::from(*provider_status)),
                    bytes(lease),
                    bytes(candidate),
                ];
                if let Some((kind, counter, hash)) = vault {
                    v.push(uint(u64::from(*kind)));
                    v.push(uint(*counter));
                    v.push(bytes(hash));
                }
                if *overlap_secs != 0 {
                    v.push(uint(*overlap_secs));
                }
                array(v)
            }
            Event::TeamApproval {
                time,
                actor_uid,
                kind,
                operation_id,
                request_hash,
                target_version,
                expected_base_hash,
                policy_epoch,
                roster_epoch,
                tier,
                signers,
                recipient,
                payload,
            } => array(vec![
                uint(24),
                uint(*time),
                uint(u64::from(*actor_uid)),
                uint(u64::from(*kind)),
                bytes(operation_id),
                bytes(request_hash),
                uint(*target_version),
                bytes(expected_base_hash),
                uint(*policy_epoch),
                uint(*roster_epoch),
                uint(u64::from(*tier)),
                uint(u64::from(*signers)),
                bytes(recipient),
                bytes(payload),
            ]),
            Event::TeamCarried {
                time,
                prior_incarnation,
                roster,
                policy,
            } => array(vec![
                uint(26),
                uint(*time),
                uint(*prior_incarnation),
                bytes(roster),
                bytes(policy),
            ]),
            Event::TeamRequested {
                time,
                actor_uid,
                request,
            } => array(vec![
                uint(27),
                uint(*time),
                uint(u64::from(*actor_uid)),
                bytes(request),
            ]),
            Event::MigrationStep {
                time,
                kind,
                id,
                counter,
                hash,
                peer,
            } => array(vec![
                uint(40),
                uint(*time),
                uint(u64::from(*kind)),
                bytes(id),
                uint(*counter),
                bytes(hash),
                bytes(peer),
            ]),
            Event::Compacted {
                time,
                audit_head,
                epochs,
                fence_records,
                summaries,
            } => {
                let mut v = vec![uint(41), uint(*time), bytes(audit_head)];
                v.push(uint(epochs.len() as u64));
                for e in epochs {
                    v.push(uint(e.epoch));
                    v.push(bytes(&e.audit_key));
                    v.push(bytes(&e.prev_head));
                    v.push(uint(e.records));
                    v.push(bytes(&e.head_hash));
                }
                v.push(uint(fence_records.len() as u64));
                for (action, outcome, detail) in fence_records {
                    v.push(uint(u64::from(*action)));
                    v.push(uint(u64::from(*outcome)));
                    v.push(bytes(detail));
                }
                v.push(uint(summaries.len() as u64));
                for (uid, start, epoch) in summaries {
                    v.push(uint(u64::from(*uid)));
                    v.push(uint(*start));
                    v.push(uint(*epoch));
                }
                array(v)
            }
        }
    }

    fn decode(value: &Value) -> Result<Event, CodecError> {
        let mut f = Fields::new(value)?;
        let ev = match f.u64()? {
            1 => Event::Bootstrap {
                store_id: f.fixed()?,
                incarnation: f.u64()?,
                time: f.u64()?,
            },
            2 => Event::Started {
                time: f.u64()?,
                epoch: f.u64()?,
                audit_key: f.fixed()?,
                prev_head: f.fixed()?,
            },
            3 => Event::CleanShutdown { time: f.u64()? },
            4 => Event::PolicyApplied {
                time: f.u64()?,
                policy: f.blob(crate::policy::MAX_POLICY_BYTES)?.to_vec(),
            },
            5 => Event::SessionPrepared(SessionRecord {
                id: f.fixed()?,
                uid: f.u32()?,
                service_id: f.fixed()?,
                incarnation_id: f.fixed()?,
                nonce: f.fixed()?,
                policy_epoch: f.u64()?,
                created: f.u64()?,
                expiry: f.u64()?,
                provider_credential: match f.u64()? {
                    0 => false,
                    1 => true,
                    _ => return Err(CodecError::Shape),
                },
                digest: f.fixed()?,
                job_deadline: f.u64()?,
                window_secs: f.u64()?,
            }),
            6 => Event::SessionBound {
                id: f.fixed()?,
                time: f.u64()?,
            },
            7 => Event::SessionClosed {
                id: f.fixed()?,
                reason: match f.u64()? {
                    1 => CloseReason::Denied,
                    2 => CloseReason::Expired,
                    3 => CloseReason::Invalidated,
                    _ => return Err(CodecError::Shape),
                },
                time: f.u64()?,
            },
            8 => {
                let latch_seq = f.u64()?;
                let kind = f.u8()?;
                let id: [u8; 16] = f.fixed()?;
                let scope = Scope::from_parts(kind, id).ok_or(CodecError::Shape)?;
                Event::Denial {
                    latch_seq,
                    scope,
                    time: f.u64()?,
                    uid: f.u32()?,
                }
            }
            9 => Event::ReconcileConfirmed {
                time: f.u64()?,
                uid: f.u32()?,
                latch_seq: f.u64()?,
                torn: f.u64()?,
            },
            10 => Event::AuditOnly { time: f.u64()? },
            k if k == KIND_BLOCKS_CLEARED => {
                let time = f.u64()?;
                let uid = f.u32()?;
                let n = f.u64()?;
                if n == 0 || n > crate::latch::SLOTS as u64 {
                    return Err(CodecError::Shape);
                }
                let mut blocks = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let seq = f.u64()?;
                    let kind = f.u8()?;
                    let id: [u8; 16] = f.fixed()?;
                    let scope = Scope::from_parts(kind, id).ok_or(CodecError::Shape)?;
                    blocks.push((seq, scope));
                }
                Event::IncidentBlocksCleared { time, uid, blocks }
            }
            11 => Event::VaultCommit {
                time: f.u64()?,
                kind: f.u8()?,
                counter: f.u64()?,
                manifest_hash: f.fixed()?,
            },
            12 => Event::SecretReleased {
                time: f.u64()?,
                session_id: f.fixed()?,
                broker_uid: f.u32()?,
                path: f.text(2200)?.to_string(),
                version: f.u64()?,
            },
            13 => Event::VaultBackedUp {
                time: f.u64()?,
                counter: f.u64()?,
                manifest_hash: f.fixed()?,
            },
            14 => Event::Restored {
                time: f.u64()?,
                prior_incarnation: f.u64()?,
                from_counter: f.u64()?,
                from_hash: f.fixed()?,
                freshness_proven: f.u8()?,
                evidence: f.u8()?,
            },
            15 => Event::ProviderMintIntent {
                time: f.u64()?,
                session_id: f.fixed()?,
                broker_uid: f.u32()?,
                operation_id: f.fixed()?,
                path: f.text(2200)?.to_string(),
                scopes: f.text(MAX_SCOPE_JOIN)?.to_string(),
                requested_secs: f.u64()?,
                deadline: f.u64()?,
            },
            16 => Event::ProviderMintOutcome {
                time: f.u64()?,
                operation_id: f.fixed()?,
                kind: f.u8()?,
                violation: f.u8()?,
                handle_digest: f.fixed()?,
                provider_expires_at: f.u64()?,
                granted: f.text(MAX_SCOPE_JOIN)?.to_string(),
            },
            17 => Event::ProviderRevoke {
                time: f.u64()?,
                operation_id: f.fixed()?,
                actor_uid: f.u32()?,
                status: f.u8()?,
            },
            18 => Event::ProxyIntent {
                time: f.u64()?,
                session_id: f.fixed()?,
                broker_uid: f.u32()?,
                kind: f.u8()?,
                request_hash: f.fixed()?,
            },
            19 => Event::SessionRenewed {
                id: f.fixed()?,
                expiry: f.u64()?,
                time: f.u64()?,
            },
            42 => Event::SessionRenewalsFolded {
                id: f.fixed()?,
                expiry: f.u64()?,
                time: f.u64()?,
            },
            20 => Event::LeakIncident {
                time: f.u64()?,
                source: f.text(MAX_SOURCE_ID)?.to_string(),
                generation: f.u64()?,
                segment: f.u64()?,
                offset: f.u64()?,
                length: f.u64()?,
                fingerprint: f.fixed()?,
                lease: f.fixed()?,
                detector_version: f.u32()?,
                kind: f.u8()?,
            },
            21 => Event::MonitorCursor {
                time: f.u64()?,
                source: f.text(MAX_SOURCE_ID)?.to_string(),
                generation: f.u64()?,
                segment: f.u64()?,
                offset: f.u64()?,
                incidents: f.u64()?,
            },
            22 => Event::MonitorGap {
                time: f.u64()?,
                source: f.text(MAX_SOURCE_ID)?.to_string(),
                generation: f.u64()?,
                segment: f.u64()?,
                offset: f.u64()?,
                bytes_lost: f.u64()?,
                kind: f.u8()?,
            },
            t @ (23 | 25 | 28 | 29) => Event::RotationStep {
                time: f.u64()?,
                job_id: f.fixed()?,
                operation_id: f.fixed()?,
                identity: f.text(MAX_SOURCE_ID)?.to_string(),
                path: f.text(2200)?.to_string(),
                actor_uid: f.u32()?,
                intent: f.u8()?,
                state: f.u8()?,
                old_version: f.u64()?,
                new_version: f.u64()?,
                policy_epoch: f.u64()?,
                deadline: f.u64()?,
                provider_status: f.u8()?,
                lease: f.fixed()?,
                candidate: f.fixed()?,
                vault: if t == 25 || t == 29 {
                    Some((f.u8()?, f.u64()?, f.fixed()?))
                } else {
                    None
                },
                overlap_secs: if t >= 28 { f.u64()? } else { 0 },
            },
            24 => Event::TeamApproval {
                time: f.u64()?,
                actor_uid: f.u32()?,
                kind: f.u8()?,
                operation_id: f.fixed()?,
                request_hash: f.fixed()?,
                target_version: f.u64()?,
                expected_base_hash: f.fixed()?,
                policy_epoch: f.u64()?,
                roster_epoch: f.u64()?,
                tier: f.u8()?,
                signers: f.u8()?,
                recipient: f.fixed()?,
                payload: f.blob(crate::approval::MAX_APPROVAL_PAYLOAD)?.to_vec(),
            },
            26 => Event::TeamCarried {
                time: f.u64()?,
                prior_incarnation: f.u64()?,
                roster: f.blob(crate::approval::MAX_APPROVAL_PAYLOAD)?.to_vec(),
                policy: f.blob(crate::policy::MAX_POLICY_BYTES)?.to_vec(),
            },
            27 => Event::TeamRequested {
                time: f.u64()?,
                actor_uid: f.u32()?,
                request: f.blob(MAX_TEAM_REQUEST)?.to_vec(),
            },
            40 => Event::MigrationStep {
                time: f.u64()?,
                kind: f.u8()?,
                id: f.fixed()?,
                counter: f.u64()?,
                hash: f.fixed()?,
                peer: f.fixed()?,
            },
            41 => {
                let time = f.u64()?;
                let audit_head = f.fixed()?;
                let count = |f: &mut Fields| -> Result<usize, CodecError> {
                    let n = f.u64()?;
                    if n > COMPACTED_CHUNK as u64 {
                        return Err(CodecError::Shape);
                    }
                    Ok(n as usize)
                };
                let mut epochs = Vec::new();
                for _ in 0..count(&mut f)? {
                    epochs.push(SealedEpoch {
                        epoch: f.u64()?,
                        audit_key: f.fixed()?,
                        prev_head: f.fixed()?,
                        records: f.u64()?,
                        head_hash: f.fixed()?,
                    });
                }
                let mut fence_records = Vec::new();
                for _ in 0..count(&mut f)? {
                    fence_records.push((
                        f.u8()?,
                        u16::try_from(f.u64()?).map_err(|_| CodecError::Shape)?,
                        f.fixed()?,
                    ));
                }
                let mut summaries = Vec::new();
                for _ in 0..count(&mut f)? {
                    summaries.push((f.u32()?, f.u64()?, f.u64()?));
                }
                Event::Compacted {
                    time,
                    audit_head,
                    epochs,
                    fence_records,
                    summaries,
                }
            }
            _ => return Err(CodecError::Shape),
        };
        f.finish()?;
        Ok(ev)
    }
}

fn encode_payload(event: &Event, audit: Option<&SignedAudit>) -> Vec<u8> {
    let audit_v = match audit {
        None => Value::Null,
        Some(a) => codec::array(vec![codec::bytes(&a.bytes), codec::bytes(&a.signature)]),
    };
    codec::encode(&codec::array(vec![event.encode(), audit_v]))
}

fn decode_payload(payload: &[u8]) -> Result<(Event, Option<SignedAudit>), CodecError> {
    let value = codec::decode_canonical(payload, MAX_PAYLOAD)?;
    let mut f = Fields::new(&value)?;
    let Some(Value::Array(_)) = f.peek() else {
        return Err(CodecError::Shape);
    };
    let event = Event::decode(f.next_value()?)?;
    let audit = f.optional(|v| {
        let mut a = Fields::new(v)?;
        let bytes = a.blob(crate::audit::MAX_AUDIT_BYTES)?.to_vec();
        let signature = a.fixed::<64>()?;
        a.finish()?;
        Ok(SignedAudit { bytes, signature })
    })?;
    f.finish()?;
    Ok((event, audit))
}

fn chain(prev: &[u8; 32], payload: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(prev);
    h.update((payload.len() as u32).to_le_bytes());
    h.update(payload);
    h.finalize().into()
}

struct Scan {
    good_len: usize,
    records: u64,
    prev: [u8; 32],
    torn_at: Option<usize>,
}

fn scan(
    data: &[u8],
    apply: &mut impl FnMut(&Event, Option<&SignedAudit>) -> Result<(), JournalError>,
) -> Result<Scan, JournalError> {
    scan_to(data, max_records(), apply)
}

fn scan_to(
    data: &[u8],
    max_records: u64,
    apply: &mut impl FnMut(&Event, Option<&SignedAudit>) -> Result<(), JournalError>,
) -> Result<Scan, JournalError> {
    let mut off = 0usize;
    let mut prev = [0u8; 32];
    let mut records = 0u64;
    let mut torn_at = None;
    while off < data.len() {
        if data.len() - off < 4 {
            torn_at = Some(off);
            break;
        }
        let len = u32::from_le_bytes(data[off..off + 4].try_into().unwrap()) as usize;
        if len == 0 || len > MAX_PAYLOAD {
            return Err(JournalError::Corrupt("record length out of bounds"));
        }
        let end = off + 4 + len + 32;
        if end > data.len() {
            torn_at = Some(off);
            break;
        }
        let payload = &data[off + 4..off + 4 + len];
        let expect = chain(&prev, payload);
        if expect[..] != data[off + 4 + len..end] {
            if end == data.len() {
                torn_at = Some(off);
                break;
            }
            return Err(JournalError::Corrupt("hash chain broken"));
        }
        let (event, audit) =
            decode_payload(payload).map_err(|_| JournalError::Corrupt("undecodable record"))?;
        records += 1;
        if records > max_records {
            return Err(JournalError::TooLarge);
        }
        apply(&event, audit.as_ref())?;
        prev = expect;
        off = end;
    }
    Ok(Scan {
        good_len: off,
        records,
        prev,
        torn_at,
    })
}

/// Reads a journal without locking or repairing it. Used to verify the audit
/// trail of a live store. A torn tail is ignored, not truncated.
pub fn replay_readonly(
    path: &Path,
    mut apply: impl FnMut(&Event, Option<&SignedAudit>) -> Result<(), JournalError>,
) -> Result<(), JournalError> {
    let file = File::open(path)?;
    if file.metadata()?.len() > max_bytes() {
        return Err(JournalError::TooLarge);
    }
    let mut data = Vec::new();
    io::Read::read_to_end(&mut &file, &mut data)?;
    scan(&data, &mut apply).map(|_| ())
}

/// One record of a journal: the state event and its signed audit record.
pub type Item = (Event, Option<SignedAudit>);

fn items_of(data: &[u8], max_records: u64) -> Result<Vec<Item>, JournalError> {
    let mut out = Vec::new();
    scan_to(data, max_records, &mut |e, a| {
        out.push((e.clone(), a.cloned()));
        Ok(())
    })?;
    Ok(out)
}

/// The name a new journal is written under before it replaces `path`.
fn new_name(path: &Path) -> std::path::PathBuf {
    let mut n = path.as_os_str().to_os_string();
    n.push(".new");
    n.into()
}

/// Writes `items` as a new, locked and fsynced journal under the temporary
/// name beside `path`. Returns the file, its size, its record count and its
/// last hash. Refuses a journal over the given bounds.
fn write_new_file(
    path: &Path,
    items: &[Item],
    max_records: u64,
    max_bytes: u64,
) -> Result<(LockedFile, u64, u64, [u8; 32]), JournalError> {
    if items.len() as u64 > max_records {
        return Err(JournalError::TooLarge);
    }
    let mut buf = Vec::new();
    let mut prev = [0u8; 32];
    for (event, audit) in items {
        let payload = encode_payload(event, audit.as_ref());
        if payload.len() > MAX_PAYLOAD {
            return Err(JournalError::TooLarge);
        }
        prev = chain(&prev, &payload);
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&payload);
        buf.extend_from_slice(&prev);
    }
    if buf.len() as u64 > max_bytes {
        return Err(JournalError::TooLarge);
    }
    let tmp = new_name(path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    let file = LockedFile::lock(file)?;
    file.write_all_at(&buf, 0)?;
    file.sync_all()?;
    Ok((file, buf.len() as u64, items.len() as u64, prev))
}

/// Compaction of a stopped store's journal, at any size (ADR 0024, the
/// operator recovery path). Locks `path` (refused as `Locked` when a core
/// holds it), reads it past the bounds, asks `plan` for the records of the new
/// journal and writes them beside it. The old journal is kept as `<path>.old`,
/// which must not exist yet. A torn tail is dropped from the new journal and
/// stays in the old one. Returns the old and new sizes.
pub fn rewrite_offline(
    path: &Path,
    plan: impl FnOnce(Vec<Item>) -> Result<Vec<Item>, JournalError>,
) -> Result<(u64, u64), JournalError> {
    let mut old_name = path.as_os_str().to_os_string();
    old_name.push(".old");
    let old_name = std::path::PathBuf::from(old_name);
    if old_name.exists() {
        return Err(JournalError::Corrupt(
            "journal.log.old exists (journal.log is still the journal in use), remove it first",
        ));
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let file = LockedFile::lock(file)?;
    let total = file.metadata()?.len();
    let mut data = vec![0u8; total as usize];
    file.read_exact_at(&mut data, 0)?;
    let items = plan(items_of(&data, u64::MAX)?)?;
    let (new_file, len, _, _) = write_new_file(path, &items, u64::MAX, u64::MAX)?;
    // A second name for the old journal first, then one atomic rename of the
    // new file over `journal.log`: a crash between them leaves the old journal
    // in use.
    std::fs::hard_link(path, &old_name)?;
    std::fs::rename(new_name(path), path)?;
    sync_dir(path)?;
    drop(new_file);
    Ok((total, len))
}

pub struct Journal {
    file: LockedFile,
    durability: std::sync::Arc<Durability>,
    /// The end of the last record, counted from the start of the first file
    /// this journal ever had. A compaction keeps it counting up, so that a
    /// caller waiting on an earlier end is never confused (see
    /// [`Journal::rotate`]).
    len: u64,
    /// `len` minus the size of the file now: where the file starts.
    base: u64,
    records: u64,
    prev: [u8; 32],
    broken: bool,
    /// Bytes dropped from a torn tail at open.
    pub torn_tail: u64,
    #[cfg(test)]
    pub(crate) fail_appends: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Test-only: how many more writes succeed before every one fails.
    #[cfg(test)]
    pub(crate) appends_left: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Test-only: milliseconds each append waits before it writes, as a slow
    /// disk's fsync does.
    #[cfg(test)]
    pub(crate) append_delay_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

/// How much of the journal file is durable, shared outside the runtime's
/// state lock so that a caller waits for its fsync without holding that lock.
///
/// [`Journal::write`] writes a record under the state lock and advances
/// `written`. [`Durability::wait_group`] and [`Durability::wait`] return once
/// every byte up to a given end is fsynced. One caller at a time runs the
/// fsync, of everything written when it starts, and every caller whose end
/// that covers returns with it: a group commit. A group is held open (see
/// [`Durability::wait_group`]) only while no caller waits in
/// [`Durability::wait`], which holds the state lock, so nothing could join.
/// Under a slow disk the callers therefore wait for one shared
/// fsync each, not for one fsync per call ahead of them in the lock's queue
/// (found 7 November 2026, feature
/// `ccsd-broker-connections-still-drop-under-host-load`).
///
/// A failed fsync poisons it for good. Linux may drop the dirty pages a failed
/// fsync could not write and report the next fsync as a success, so a retry
/// cannot prove the bytes durable. Every later wait and append fails, and the
/// runtime stops.
pub struct Durability {
    /// A duplicate descriptor of the journal file, fsynced without the lock.
    /// A compaction swaps it for the new file's.
    file: std::sync::RwLock<File>,
    /// The end of the last record written, durable or not.
    written: std::sync::atomic::AtomicU64,
    synced: std::sync::Mutex<Synced>,
    done: std::sync::Condvar,
    /// Test-only: microseconds a group is held open, [`GROUP_WAIT`] by default.
    #[cfg(test)]
    pub(crate) group_wait_us: std::sync::atomic::AtomicU64,
    /// Test-only: how many fsyncs of appended records ran.
    #[cfg(test)]
    pub(crate) syncs: std::sync::atomic::AtomicU64,
    /// Test-only: the process-test hooks of `tests/journal_group_process.rs`.
    #[cfg(feature = "test-journal-group-hooks")]
    hooks: crate::journal_hooks::Hooks,
    /// Test-only: milliseconds each fsync takes before it runs, as a slow
    /// disk's does.
    #[cfg(test)]
    pub(crate) sync_delay_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Test-only: fail every fsync.
    #[cfg(test)]
    pub(crate) fail_syncs: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Default)]
struct Synced {
    /// Every byte before this offset is durable.
    durable: u64,
    /// A caller is gathering a group or running its fsync now.
    syncing: bool,
    /// Callers inside [`Durability::wait`]. While any is, no group is held
    /// open.
    urgent: usize,
    /// An fsync failed. Nothing is durable from here on.
    failed: bool,
}

impl Durability {
    fn new(file: &File, len: u64) -> io::Result<Durability> {
        Ok(Durability {
            file: std::sync::RwLock::new(file.try_clone()?),
            written: std::sync::atomic::AtomicU64::new(len),
            synced: std::sync::Mutex::new(Synced {
                durable: len,
                ..Synced::default()
            }),
            done: std::sync::Condvar::new(),
            #[cfg(test)]
            group_wait_us: std::sync::atomic::AtomicU64::new(GROUP_WAIT.as_micros() as u64),
            #[cfg(test)]
            syncs: Default::default(),
            #[cfg(feature = "test-journal-group-hooks")]
            hooks: crate::journal_hooks::Hooks::from_env(),
            #[cfg(test)]
            sync_delay_ms: Default::default(),
            #[cfg(test)]
            fail_syncs: Default::default(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Synced> {
        self.synced.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[cfg(feature = "test-journal-group-hooks")]
    fn appends_fail_by_hook(&self) -> bool {
        self.hooks.appends_fail()
    }

    /// The end of the last record written.
    pub fn written(&self) -> u64 {
        self.written.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The end of the bytes known durable.
    pub fn durable(&self) -> u64 {
        self.lock().durable
    }

    /// Whether every byte written is durable.
    pub fn all_durable(&self) -> bool {
        let s = self.lock();
        !s.failed && s.durable >= self.written()
    }

    /// Whether an fsync failed.
    pub fn failed(&self) -> bool {
        self.lock().failed
    }

    /// Cuts a failed write back with no group fsync running beside it. A
    /// writeback error is reported to one fsync of the file only, so a cut
    /// back that ran beside a group's fsync could take the error and leave
    /// that fsync to report success. A failure poisons the journal before any
    /// other fsync starts.
    fn cut_back(&self, cut: impl FnOnce() -> io::Result<()>) -> bool {
        let mut s = self.lock();
        // Ends a group being held open.
        s.urgent += 1;
        self.done.notify_all();
        while s.syncing {
            s = self.done.wait(s).unwrap_or_else(|p| p.into_inner());
        }
        s.urgent -= 1;
        s.syncing = true;
        drop(s);
        let ok = cut().is_ok();
        let mut s = self.lock();
        s.syncing = false;
        s.failed |= !ok;
        self.done.notify_all();
        ok
    }

    /// Replaces the file the fsync runs on, with no fsync running beside the
    /// swap. Every byte written is durable before the caller asks (see
    /// [`Journal::rotate`]).
    fn swap_file(&self, new: File) {
        let mut s = self.lock();
        s.urgent += 1;
        self.done.notify_all();
        while s.syncing {
            s = self.done.wait(s).unwrap_or_else(|p| p.into_inner());
        }
        s.urgent -= 1;
        *self.file.write().unwrap_or_else(|p| p.into_inner()) = new;
        drop(s);
        self.done.notify_all();
    }

    /// Returns once every byte before `end` is fsynced, running the fsync at
    /// once when no other caller is, and ending any group being held open.
    /// For a caller that holds the state lock, so nothing more can be
    /// written. `Broken` once any fsync has failed.
    pub fn wait(&self, end: u64) -> Result<(), JournalError> {
        let mut s = self.lock();
        s.urgent += 1;
        self.done.notify_all();
        let (mut s, r) = self.wait_until(s, end, false);
        s.urgent -= 1;
        r
    }

    /// [`Durability::wait`] for a caller that let the state lock go: when it
    /// is the one to run the fsync, it first holds the group open for at most
    /// [`GROUP_WAIT`], or until [`GROUP_MAX_BYTES`] are waiting, so that
    /// records written meanwhile share that fsync. It returns `Ok` only after
    /// an fsync that covers `end` succeeded.
    pub fn wait_group(&self, end: u64) -> Result<(), JournalError> {
        self.wait_until(self.lock(), end, true).1
    }

    fn wait_until<'a>(
        &'a self,
        mut s: std::sync::MutexGuard<'a, Synced>,
        end: u64,
        gather: bool,
    ) -> (std::sync::MutexGuard<'a, Synced>, Result<(), JournalError>) {
        loop {
            if s.failed {
                return (s, Err(JournalError::Broken));
            }
            if s.durable >= end {
                return (s, Ok(()));
            }
            if !s.syncing {
                break;
            }
            s = self.done.wait(s).unwrap_or_else(|p| p.into_inner());
        }
        s.syncing = true;
        if gather {
            s = self.gather(s);
        }
        // A write failure may have poisoned the journal while the group was
        // open.
        let r = if s.failed {
            drop(s);
            Err(io::Error::other("the journal is poisoned"))
        } else {
            drop(s);
            // Everything written before the fsync starts is covered by it.
            let target = self.written();
            self.sync_data(target).map(|()| target)
        };
        let mut s = self.lock();
        s.syncing = false;
        match r {
            Ok(target) => s.durable = s.durable.max(target),
            Err(_) => s.failed = true,
        }
        self.done.notify_all();
        if s.failed {
            return (s, Err(JournalError::Broken));
        }
        debug_assert!(s.durable >= end, "the fsync covered {end}");
        (s, Ok(()))
    }

    /// Holds the group open, with `syncing` claimed and the lock let go
    /// between looks, until the bound, the size, an urgent caller or a failure.
    fn gather<'a>(
        &'a self,
        mut s: std::sync::MutexGuard<'a, Synced>,
    ) -> std::sync::MutexGuard<'a, Synced> {
        #[cfg(test)]
        let bound =
            Duration::from_micros(self.group_wait_us.load(std::sync::atomic::Ordering::SeqCst));
        #[cfg(not(test))]
        let bound = GROUP_WAIT;
        let until = Instant::now() + bound;
        while !s.failed && s.urgent == 0 && self.written() - s.durable < GROUP_MAX_BYTES {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            s = self
                .done
                .wait_timeout(s, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        s
    }

    /// Records the new end of the written bytes and wakes a gathering caller
    /// whose group reached its size bound.
    fn note_written(&self, end: u64) {
        self.written.store(end, std::sync::atomic::Ordering::SeqCst);
        let s = self.lock();
        if s.syncing && end - s.durable >= GROUP_MAX_BYTES {
            self.done.notify_all();
        }
    }

    /// Test-only: whether replies go out before the fsync (the defeat run of
    /// `tests/journal_group_process.rs`).
    #[cfg(feature = "test-journal-group-hooks")]
    pub(crate) fn ack_first(&self) -> bool {
        self.hooks.ack_first
    }

    fn sync_data(&self, _target: u64) -> io::Result<()> {
        #[cfg(feature = "test-journal-group-hooks")]
        self.hooks.before_sync(_target);
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering;
            std::thread::sleep(std::time::Duration::from_millis(
                self.sync_delay_ms.load(Ordering::SeqCst),
            ));
            if self.fail_syncs.load(Ordering::SeqCst) {
                return Err(io::Error::other("injected journal fsync failure"));
            }
        }
        #[cfg(test)]
        self.syncs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.file
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .sync_data()?;
        // Before any waiter learns of it, so the file never trails an answer.
        #[cfg(feature = "test-journal-group-hooks")]
        self.hooks.after_sync(_target);
        Ok(())
    }
}

/// The journal file under its exclusive lock, released explicitly on drop.
///
/// The lock is a `flock` lock, which belongs to the open file description,
/// not to this descriptor. A process forked anywhere in this process between
/// its fork and its exec (a broker spawn, a test's child) holds a copy of the
/// descriptor until the exec closes it. Closing our descriptor alone would
/// leave the lock held by that copy, and a reopen in that window would be
/// refused as `Locked` although no journal is live. Unlocking first ends the
/// lock for every copy, so the lock lasts exactly as long as the [`Journal`].
/// A second live journal is still refused.
struct LockedFile(File);

impl LockedFile {
    fn lock(file: File) -> Result<LockedFile, JournalError> {
        match file.try_lock() {
            Ok(()) => Ok(LockedFile(file)),
            Err(std::fs::TryLockError::WouldBlock) => Err(JournalError::Locked),
            Err(std::fs::TryLockError::Error(e)) => Err(JournalError::Io(e)),
        }
    }
}

impl std::ops::Deref for LockedFile {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        // Nothing to do on failure: closing the descriptor next is the
        // fallback, as it was before the explicit unlock.
        let _ = self.0.unlock();
    }
}

fn sync_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => File::open(dir)?.sync_all(),
        _ => Ok(()),
    }
}

impl Journal {
    /// Creates a new journal. Fails if the file exists.
    pub fn create(path: &Path) -> Result<Journal, JournalError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        let file = LockedFile::lock(file)?;
        file.sync_all()?;
        sync_dir(path)?;
        Self::new(file, 0, 0, [0; 32], 0)
    }

    fn new(
        file: LockedFile,
        len: u64,
        records: u64,
        prev: [u8; 32],
        torn_tail: u64,
    ) -> Result<Journal, JournalError> {
        let durability = std::sync::Arc::new(Durability::new(&file, len)?);
        Ok(Journal {
            file,
            durability,
            len,
            base: 0,
            records,
            prev,
            broken: false,
            torn_tail,
            #[cfg(test)]
            fail_appends: Default::default(),
            #[cfg(test)]
            appends_left: std::sync::Arc::new(u64::MAX.into()),
            #[cfg(test)]
            append_delay_ms: Default::default(),
        })
    }

    /// Opens, locks and replays. `apply` sees every good record in order.
    pub fn open(
        path: &Path,
        mut apply: impl FnMut(&Event, Option<&SignedAudit>) -> Result<(), JournalError>,
    ) -> Result<Journal, JournalError> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let file = LockedFile::lock(file)?;
        let total = file.metadata()?.len();
        if total > max_bytes() {
            return Err(JournalError::TooLarge);
        }
        let mut data = vec![0u8; total as usize];
        file.read_exact_at(&mut data, 0)?;
        let scan = scan(&data, &mut apply)?;
        let mut torn_tail = 0;
        let mut off = scan.good_len;
        if let Some(at) = scan.torn_at {
            torn_tail = (data.len() - at) as u64;
            file.set_len(at as u64)?;
            file.sync_all()?;
            off = at;
        }
        let (records, prev) = (scan.records, scan.prev);
        Self::new(file, off as u64, records, prev, torn_tail)
    }

    /// Bytes in the file now, and records in it.
    pub fn fill(&self) -> (u64, u64) {
        (self.len - self.base, self.records)
    }

    /// Every record of the file now, in order. Only for a journal with
    /// nothing written but not durable (the caller waited).
    pub fn items(&self) -> Result<Vec<Item>, JournalError> {
        let mut data = vec![0u8; (self.len - self.base) as usize];
        self.file.read_exact_at(&mut data, 0)?;
        items_of(&data, max_records())
    }

    /// Replaces the journal by `items`, which the caller planned from
    /// [`Journal::items`] (ADR 0024). The new file is written beside the
    /// old one under its own name, chained from zero, fsynced and locked, and
    /// then renamed over `path`, and the directory is fsynced. A crash before
    /// the rename leaves the old journal in use, and a torn new file is never
    /// read because it never has the journal's name. The end counter keeps
    /// counting up, so a caller waiting on an end from before the switch
    /// is satisfied by the fsync of everything before it, which this call
    /// waits for first.
    pub fn rotate(&mut self, path: &Path, items: &[Item]) -> Result<(), JournalError> {
        if self.broken || self.durability.failed() {
            self.broken = true;
            return Err(JournalError::Broken);
        }
        if self.durability.wait(self.len).is_err() {
            self.broken = true;
            return Err(JournalError::Broken);
        }
        let (file, len, records, prev) = write_new_file(path, items, max_records(), max_bytes())?;
        let dup = file.try_clone()?;
        let base = self.len.checked_sub(len).ok_or(JournalError::TooLarge)?;
        std::fs::rename(new_name(path), path)?;
        // The journal at `path` is the new file from here on: switch first,
        // then fsync the directory.
        self.durability.swap_file(dup);
        self.file = file;
        self.base = base;
        self.records = records;
        self.prev = prev;
        sync_dir(path)?;
        Ok(())
    }

    /// The durability of this journal's records, to wait on without the
    /// runtime's state lock.
    pub fn durability(&self) -> std::sync::Arc<Durability> {
        std::sync::Arc::clone(&self.durability)
    }

    /// The end of the last record written, durable or not.
    pub fn written(&self) -> u64 {
        self.len
    }

    /// Appends one record and fsyncs. On failure nothing is acknowledged. A
    /// failed write is cut back from the file. A failed fsync poisons the
    /// journal ([`Durability`]).
    pub fn append(
        &mut self,
        event: &Event,
        audit: Option<&SignedAudit>,
    ) -> Result<(), JournalError> {
        let end = self.write(event, audit)?;
        let r = self.durability.wait(end);
        if r.is_err() {
            self.broken = true;
        }
        r
    }

    /// Writes one record without fsync and returns its end. It is not
    /// acknowledged until [`Durability::wait_group`] or [`Durability::wait`]
    /// for that end returns. On
    /// failure nothing is written: the file is cut back to its previous length.
    pub fn write(
        &mut self,
        event: &Event,
        audit: Option<&SignedAudit>,
    ) -> Result<u64, JournalError> {
        if self.broken || self.durability.failed() {
            self.broken = true;
            return Err(JournalError::Broken);
        }
        #[cfg(test)]
        std::thread::sleep(std::time::Duration::from_millis(
            self.append_delay_ms
                .load(std::sync::atomic::Ordering::SeqCst),
        ));
        #[cfg(test)]
        if self.fail_appends.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(JournalError::Io(io::Error::other(
                "injected journal write failure",
            )));
        }
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering::SeqCst;
            match self.appends_left.load(SeqCst) {
                0 => {
                    return Err(JournalError::Io(io::Error::other(
                        "injected journal write failure",
                    )))
                }
                u64::MAX => {}
                n => self.appends_left.store(n - 1, SeqCst),
            }
        }
        #[cfg(feature = "test-journal-group-hooks")]
        if self.durability.appends_fail_by_hook() {
            return Err(JournalError::Io(io::Error::other(
                "test hook: journal write failure",
            )));
        }
        let payload = encode_payload(event, audit);
        if payload.len() > MAX_PAYLOAD {
            return Err(JournalError::TooLarge);
        }
        let hash = chain(&self.prev, &payload);
        let mut rec = Vec::with_capacity(payload.len() + 36);
        rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        rec.extend_from_slice(&payload);
        rec.extend_from_slice(&hash);
        if self.records + 1 > max_records() || self.len - self.base + rec.len() as u64 > max_bytes()
        {
            return Err(JournalError::TooLarge);
        }
        if let Err(e) = self.file.write_all_at(&rec, self.len - self.base) {
            // A failed cut back, or its fsync, leaves the file unknown. An
            // fsync error also poisons every later fsync (see `Durability`).
            let (file, len) = (&self.file, self.len - self.base);
            if !self
                .durability
                .cut_back(|| file.set_len(len).and_then(|()| file.sync_data()))
            {
                self.broken = true;
            }
            return Err(JournalError::Io(e));
        }
        self.len += rec.len() as u64;
        self.records += 1;
        self.prev = hash;
        self.durability.note_written(self.len);
        Ok(self.len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn ev(t: u64) -> Event {
        Event::AuditOnly { time: t }
    }

    fn collect(path: &Path) -> Result<(Journal, Vec<u64>), JournalError> {
        let mut seen = Vec::new();
        let j = Journal::open(path, |e, _| {
            seen.push(e.time());
            Ok(())
        })?;
        Ok((j, seen))
    }

    fn make4(path: &Path) {
        std::fs::remove_file(path).unwrap();
        make(path, 4);
    }

    fn make(path: &Path, n: u64) {
        let mut j = Journal::create(path).unwrap();
        for t in 1..=n {
            j.append(&ev(t), None).unwrap();
        }
    }

    #[test]
    fn replay_returns_records_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j");
        make(&p, 5);
        let (_j, seen) = collect(&p).unwrap();
        assert_eq!(seen, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn exclusive_lock_refuses_a_second_writer() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j");
        let _j = Journal::create(&p).unwrap();
        assert!(matches!(collect(&p), Err(JournalError::Locked)));
    }

    /// A child forked elsewhere in this process holds a copy of the journal
    /// descriptor until it execs. Dropping the journal must still free the
    /// lock, or a restart in that window is refused as `Locked`. This is the
    /// cause of the loaded-run flake: other tests fork brokers and shells
    /// while journal tests drop and reopen.
    #[test]
    fn a_forked_child_holding_the_descriptor_does_not_keep_a_dropped_journal_locked() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j");
        let mut j = Journal::create(&p).unwrap();
        j.append(&ev(1), None).unwrap();
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: the child calls only async-signal-safe functions (close,
        // read, _exit). It blocks until the parent closes the pipe, holding
        // its inherited copy of the journal descriptor like a child that has
        // not yet reached exec.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            unsafe {
                libc::close(fds[1]);
                let mut b = 0u8;
                libc::read(fds[0], (&mut b as *mut u8).cast(), 1);
                libc::_exit(0);
            }
        }
        assert!(pid > 0, "fork failed");
        unsafe { libc::close(fds[0]) };
        drop(j);
        let reopened = collect(&p);
        // While the reopened journal lives, a second opener is still refused.
        let second = collect(&p).map(|_| ());
        unsafe {
            libc::close(fds[1]);
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
        }
        let (_live, seen) = reopened.expect("a dropped journal reopens");
        assert_eq!(seen, vec![1]);
        assert!(matches!(second, Err(JournalError::Locked)));
    }

    #[test]
    fn torn_tail_variants_are_truncated_and_appends_continue() {
        for cut in [1usize, 3, 4, 10, 30] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("j");
            make(&p, 3);
            let full = std::fs::read(&p).unwrap();
            let last_start = {
                // Length of the first two records equals the length of one record times two.
                let one = full.len() / 3;
                one * 2
            };
            std::fs::write(
                &p,
                &full[..last_start + cut.min(full.len() - last_start - 1)],
            )
            .unwrap();
            let (mut j, seen) = collect(&p).unwrap();
            assert_eq!(seen, vec![1, 2]);
            assert!(j.torn_tail > 0);
            j.append(&ev(9), None).unwrap();
            drop(j);
            assert_eq!(collect(&p).unwrap().1, vec![1, 2, 9]);
        }
    }

    #[test]
    fn corrupt_last_record_is_torn_but_corrupt_middle_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j");
        make(&p, 3);
        let good = std::fs::read(&p).unwrap();
        let mut tail = good.clone();
        let n = tail.len();
        tail[n - 40] ^= 1;
        std::fs::write(&p, &tail).unwrap();
        assert_eq!(collect(&p).unwrap().1, vec![1, 2]);
        let mut mid = good.clone();
        mid[10] ^= 1;
        std::fs::write(&p, &mid).unwrap();
        assert!(matches!(collect(&p), Err(JournalError::Corrupt(_))));
        // A dropped middle record breaks the chain. Four records, so a record
        // still follows the break and it is not mistaken for a torn tail.
        make4(&p);
        let good = std::fs::read(&p).unwrap();
        let one = good.len() / 4;
        let mut dropped = good[..one].to_vec();
        dropped.extend_from_slice(&good[2 * one..]);
        std::fs::write(&p, &dropped).unwrap();
        assert!(matches!(collect(&p), Err(JournalError::Corrupt(_))));
        // A zero or oversized length is refused outright.
        std::fs::write(&p, [0u8; 40]).unwrap();
        assert!(matches!(collect(&p), Err(JournalError::Corrupt(_))));
    }

    /// A cut back runs after the group fsync already under way, never beside
    /// it, and its failure poisons the journal before any later fsync.
    #[test]
    fn a_cut_back_never_runs_beside_a_group_fsync() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let mut j = Journal::create(&dir.path().join("j")).unwrap();
        let end = j.write(&ev(1), None).unwrap();
        let d = j.durability();
        d.sync_delay_ms.store(300, Ordering::SeqCst);
        std::thread::scope(|s| {
            let leader = s.spawn(|| d.wait_group(end));
            while !d.lock().syncing {
                std::thread::yield_now();
            }
            let mut durable_at_cut = 0;
            assert!(!d.cut_back(|| {
                durable_at_cut = d.durable();
                Err(io::Error::other("injected cut back failure"))
            }));
            assert_eq!(durable_at_cut, end, "the cut back ran beside the fsync");
            assert!(leader.join().unwrap().is_ok());
        });
        assert!(d.failed());
        assert!(matches!(j.write(&ev(2), None), Err(JournalError::Broken)));
    }

    #[test]
    fn failed_append_is_not_acknowledged_and_leaves_no_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j");
        let mut j = Journal::create(&p).unwrap();
        j.append(&ev(1), None).unwrap();
        let before = std::fs::metadata(&p).unwrap().len();
        j.fail_appends.store(true, Ordering::SeqCst);
        assert!(j.append(&ev(2), None).is_err());
        j.fail_appends.store(false, Ordering::SeqCst);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), before);
        j.append(&ev(3), None).unwrap();
        drop(j);
        assert_eq!(collect(&p).unwrap().1, vec![1, 3]);
    }

    #[test]
    fn oversized_journal_is_refused_not_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j");
        make(&p, 1);
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(MAX_BYTES + 1).unwrap();
        drop(f);
        assert!(matches!(collect(&p), Err(JournalError::TooLarge)));
        assert!(matches!(
            replay_readonly(&p, |_, _| Ok(())),
            Err(JournalError::TooLarge)
        ));
    }

    #[test]
    fn every_event_roundtrips() {
        use crate::latch::Scope;
        let events = vec![
            Event::Bootstrap {
                store_id: [1; 16],
                incarnation: 1,
                time: 1,
            },
            Event::Started {
                time: 2,
                epoch: 1,
                audit_key: [4; 65],
                prev_head: [5; 32],
            },
            Event::CleanShutdown { time: 3 },
            Event::PolicyApplied {
                time: 4,
                policy: vec![1, 2, 3],
            },
            Event::SessionPrepared(SessionRecord {
                id: [1; 16],
                uid: 5,
                service_id: [2; 16],
                incarnation_id: [3; 16],
                nonce: [4; 16],
                policy_epoch: 6,
                created: 7,
                expiry: 8,
                provider_credential: true,
                digest: [11; 32],
                job_deadline: 12,
                window_secs: 1,
            }),
            Event::SessionRenewed {
                id: [1; 16],
                expiry: 9,
                time: 9,
            },
            Event::SessionRenewalsFolded {
                id: [1; 16],
                expiry: 90,
                time: 70,
            },
            Event::SessionBound {
                id: [1; 16],
                time: 9,
            },
            Event::SessionClosed {
                id: [1; 16],
                reason: CloseReason::Invalidated,
                time: 10,
            },
            Event::Denial {
                latch_seq: 3,
                scope: Scope::Principal(77),
                time: 11,
                uid: 1,
            },
            Event::Denial {
                latch_seq: 4,
                scope: Scope::Store,
                time: 11,
                uid: 1,
            },
            Event::ReconcileConfirmed {
                time: 12,
                uid: 1,
                latch_seq: 3,
                torn: 0,
            },
            Event::AuditOnly { time: 13 },
            Event::IncidentBlocksCleared {
                time: 13,
                uid: 2,
                blocks: vec![(4, Scope::Lease([1; 16])), (5, Scope::Source([2; 16]))],
            },
            Event::TeamRequested {
                time: 14,
                actor_uid: 2,
                request: vec![9; 300],
            },
            Event::MigrationStep {
                time: 15,
                kind: MIGRATION_BEGUN,
                id: [4; 16],
                counter: 7,
                hash: [5; 32],
                peer: [6; 32],
            },
        ];
        for e in events {
            let payload = encode_payload(&e, None);
            let (back, audit) = decode_payload(&payload).unwrap();
            assert_eq!(back, e);
            assert!(audit.is_none());
        }
    }
}
