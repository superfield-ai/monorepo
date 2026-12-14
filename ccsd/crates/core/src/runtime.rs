//! Runtime authority state: sessions, denial, restart reconciliation.
//!
//! This module composes the typed [`policy`](crate::policy), the single-writer
//! [`journal`](crate::journal), the [`denial latch`](crate::latch) and the
//! signed [`audit`](crate::audit) chain into the session lifecycle that
//! `docs/technical/runtime-architecture/07-credentials-ccsd.md` describes, and
//! the denial and restart rules of ADR 0010. Every mutation goes through one
//! mutex, so the journal has one writer.
//!
//! Rules this module enforces, all fail closed:
//!
//! * No state change is acknowledged before its journal record (state event
//!   plus signed audit) is fsynced. A failed write changes nothing. The
//!   frequent calls (session prepare, bind, use and renewal, a database
//!   connection's authorization and reauthorization, a proxy request's
//!   authorization and a stream's reauthorization, and the audit shipper's
//!   epochs, pull, receipt, acknowledgement and status) write their records
//!   under the state lock and wait for the fsync after they let the lock go, so
//!   their fsyncs are shared and never serialize the lock (group commit,
//!   [`journal::Durability`]). Such a call answers only after every record it
//!   wrote or saw is durable. Every other call makes what it sees durable
//!   before it reads, and fsyncs its own record under the lock. A failed fsync
//!   stops the runtime (`Stopped`): every call of the failed group is
//!   `JournalFault`, the records they applied are not durable, so nothing more
//!   is granted and the restart is unclean.
//! * After any journal write or fsync failure the runtime fails closed
//!   (ADR 0010): every operation, a refusal included, is `JournalFault` until
//!   the journal writes again and holds a record of the failure. A failed
//!   fsync lasts for the life of the process, and the next start writes that
//!   record. Denials stay possible through the latch (ADR 0010).
//! * A denial begins as an in-memory `emergency_stop`, takes effect at once,
//!   and is acknowledged durable only after the latch slot is fsynced. If the
//!   latch cannot be written the runtime enters `Stopped`, refuses every grant,
//!   keeps the in-memory denial and reports not durable.
//! * Restart: an unclean shutdown, a latch holding a denial newer than the
//!   journal confirmed, a torn latch slot, or an unreadable latch starts the
//!   runtime in `ReconcileRequired`. Every non-closed session is invalidated,
//!   nothing is granted, and a preauthorized responder must confirm. A
//!   restart never restores a session to usable.
//! * Denials found in the latch or journal stay in force across restarts.
//!   Lifting a denial (ADR 0004 unfreeze, quorum) is not implemented.
//! * Local denial is never reported as provider revocation. Provider status
//!   comes from the leases of `provider_ops`: `Confirmed` only when the
//!   lease's broker reported a confirmed revocation, `Unsupported` when there
//!   is no lease or the provider cannot revoke.
//! * The wall clock is never trusted to move backwards: a reading older than
//!   the newest time in the journal refuses new authority.
//!
//! * A session is inactive until bound, and is bound to principal, service,
//!   workload digest and a single-use nonce. [`Runtime::renew_session`] extends
//!   only a bound session, under fresh matching evidence, the job deadline, the
//!   policy window and a 20-second spacing. Expiry is journaled when first
//!   observed, and a replayed journal that extends a closed or unbound session
//!   is refused.
//!
//! Not implemented here: provenance verification of binding evidence (the
//! lifecycle watcher of chapter 7 supplies it; the caller of
//! [`Runtime::bind_session`] is trusted to pass what the watcher observed),
//! rate budgets, journal compaction, store-incarnation increment and writer
//! fencing, remote receipts, quorum, and wire messages for any of this.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crate::approval::ApprovalFault;
use crate::audit::{
    self, genesis_hash, Action as AuditAction, AuditRecord, AuditSigner, SignedAudit,
    OUTCOME_ALLOWED, OUTCOME_DENIED_BASE,
};
use crate::journal::{self, CloseReason, Durability, Event, Journal, JournalError, SessionRecord};
use crate::keys::KeyStore;
use crate::latch::{Latch, LatchRecord, Scope};
use crate::policy::{self, Denial, Mode, Policy, PolicyError};
use crate::seal::DynSeal;
use crate::vault::{Vault, VaultFault};

#[path = "app_jwt.rs"]
mod app_jwt;
#[path = "audit_history.rs"]
mod audit_history;
#[path = "custody.rs"]
mod custody;
#[path = "db_ops.rs"]
mod db_ops;
#[path = "env_release.rs"]
mod env_release;
#[path = "fence_ops.rs"]
mod fence_ops;
#[path = "journal_compact.rs"]
mod journal_compact;
#[path = "mcp_ops.rs"]
mod mcp_ops;
#[path = "migration.rs"]
mod migration;
#[path = "monitor_ops.rs"]
mod monitor_ops;
#[path = "operator_ops.rs"]
mod operator_ops;
#[path = "password_hash.rs"]
mod password_hash;
#[path = "provider_ops.rs"]
mod provider_ops;
#[path = "proxy_ops.rs"]
mod proxy_ops;
#[path = "receipt_ops.rs"]
mod receipt_ops;
#[path = "rotation_ops.rs"]
mod rotation_ops;
#[path = "scram_verifier.rs"]
mod scram_verifier;
#[path = "secret_sync.rs"]
mod secret_sync;
#[path = "secret_sync_team.rs"]
mod secret_sync_team;
pub use secret_sync::{
    approval_payload as sync_approval_payload, check_prefix as secret_sync_check_prefix,
    decode_approval_payload as decode_sync_approval_payload, key_hash as sync_key_hash, SyncCaps,
    SyncExportReply, SyncFault, SYNC_KILL_POINTS,
};
#[path = "signing_key_ops.rs"]
mod signing_key_ops;
#[path = "static_secret.rs"]
mod static_secret;
#[path = "team_ops.rs"]
mod team_ops;
pub use app_jwt::{
    check_lifetime, encode_app_key, parse_signing_input, AppJwtClaims, AppJwtFault,
    APP_JWT_MAX_LIFETIME_SECS, APP_KEY_PROVIDER_PREFIX,
};
pub use audit_history::AuditEpoch;
pub use custody::{
    describe_seal_payload, BackupInfo, BrokerRequest, BrokerSecret, FencingEvidence, Freshness,
    PriorLatch, RestoreReport, RestoreRequest, SealMigrationReport, SealTarget,
};
pub use db_ops::{db_connect_hash, DbConnect, DbGrant, ReauthPhases};
pub use db_ops::{
    DbPushChannel, BACKSTOP_REAUTH_SECS, MAX_PUSH_CHANNELS, MAX_PUSH_CHANNELS_PER_UID,
    REVOKE_PUSH_SWEEP_MS,
};
pub use env_release::{valid_env_name, EnvEntry, EnvRelease, ENV_EXPOSURE};
pub use fence_ops::{FenceFault, FenceStep, FenceView, FencingSetup};
#[cfg(feature = "test-journal-bounds")]
pub use journal_compact::set_test_no_renewal_fold;
pub use journal_compact::{
    compact_store, plan as plan_compaction, CompactReport, Cut, JournalFill,
};
pub use migration::{
    BeginReceipt, MigrationStanding, ReceiveReport, TargetSession, ENROLLMENT_TOKEN_TTL_SECS,
};
pub use monitor_ops::incident_quorum::describe_incident_clear_payload;
pub use monitor_ops::{
    ClearedBlocks, CursorRecord, GapRecord, Incident, IncidentOutcome, IncidentView, MonitorFault,
    RotationItem, MAX_INCIDENTS,
};
pub use password_hash::{
    ReleasedHash, HASH_LANES, HASH_MEMORY_KIB, HASH_PASSES, PASSWORD_HASH_PROVIDER,
};
pub use provider_ops::{
    issue_with_adapter, InspectVerdict, IssueError, LeaseState, LeaseStatus, MintRequest,
    MintVerdict, ProviderFault, RevokeOrder, RevokeState,
};
pub use proxy_ops::{
    request_hash, ProxyAuthorization, ProxyFault, ProxyRequest, MAX_PROXY_USES,
    SOURCE_HEALTH_MAX_AGE_SECS, STREAM_REAUTH_SECS,
};
pub use receipt_ops::{AuditBatch, AuditStatus, ReceiptSetup};
pub use rotation_ops::{
    adapter_coverage, AdapterCoverage, RotationSchedule, ScheduleAction, ScheduleFault,
    ScheduleOutcome, ScheduleView, MAX_SCHEDULES, MAX_SCHEDULE_INTERVAL_SECS, MAX_SCHEDULE_RETRIES,
    MIN_SCHEDULE_INTERVAL_SECS,
};
pub use rotation_ops::{
    inspect_report, reconcile_with_adapter, rotate_step_with_adapter, InspectAnswer, QuorumStep,
    RotationAdvance, RotationApprovalSpec, RotationFault, RotationJobView, RotationOrder,
    RotationReport, RotationState, RotationStep, MAX_RETIRE_ATTEMPTS, MAX_ROTATION_JOBS,
    MAX_ROTATION_JOB_SECS, ROTATION_STEP_DEADLINE_SECS,
};
pub use rotation_ops::{OutstandingLease, OverlapShortfall, RetireStatus};
pub use scram_verifier::ReleasedVerifier;
pub use static_secret::{
    release_refusal_reason, secret_name_digest, ReleasedSecret, STATIC_RELEASE_PROVIDER,
};
pub use team_ops::{
    requester_of, ApprovalOutcome, ExportGrant, PendingRequest, TeamRequestSpec,
    MAX_PENDING_APPROVALS,
};

/// Local session lifetime ceiling. Chapter 7 gives 60 seconds as the default
/// and says provider policy and job deadline cap it further. This subset also
/// treats it as the ceiling, because no source allows more.
/// The default longest overlap cap a rotation start may carry (ADR 0007).
pub const DEFAULT_MAX_ROTATION_OVERLAP_SECS: u64 = 7 * 86_400;
pub const SESSION_MAX_LIFETIME_SECS: u64 = 60;
/// Shortest time between two extensions of one session. Chapter 7 says
/// "normally every 20 seconds". The canon sets no floor, so this subset treats
/// 20 as one, which also bounds journal growth (no compaction exists).
pub const RENEW_MIN_INTERVAL_SECS: u64 = 20;
/// Oldest liveness observation that authorizes anything (chapter 7).
pub const LIVENESS_MAX_AGE_SECS: u64 = 5;
/// The longest a new database connection's authorization waits behind
/// keep-alive calls before it is refused as `Unavailable`: the default core
/// call timeout of `ccsd-pg-broker` (`--core-timeout-ms`).
pub const NEW_ACCESS_WAIT_SECS: u64 = 10;
/// Most sessions held. Prepare fails beyond it.
pub const MAX_SESSIONS: usize = 65_536;

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    })
}

#[derive(Clone)]
pub struct Config {
    /// Core-owned directory holding the journal and, separately named, the latch.
    pub dir: PathBuf,
    pub store_id: [u8; 16],
    /// UIDs preauthorized to deny and to confirm reconciliation (ADR 0010).
    pub responders: BTreeSet<u32>,
    /// UIDs of the optional MCP interface (ADR 0016). Core answers such a UID
    /// the three read and request messages only, and audits each call.
    pub mcp_peers: BTreeSet<u32>,
    /// Audit shipping and the receipt deadline (ADR 0024). `None` ships
    /// nothing and gates nothing.
    pub receipts: Option<ReceiptSetup>,
    /// UIDs allowed to apply a development policy (ADR 0004).
    pub admins: BTreeSet<u32>,
    /// Broker UIDs and the one provider identity each may receive secrets of
    /// (ADR 0008: one broker instance per provider identity and UID).
    pub brokers: BTreeMap<u32, String>,
    /// Core-owned directory (mode 0700) holding the software KEK (ADR 0005).
    /// Defaults to `dir/kek`. Keep it out of backups of the vault. The
    /// software seal is retired: the `ccsd` binary opens it only under
    /// [`Config::migrate_only`] or in a `test-software-seal` build.
    pub kek_dir: PathBuf,
    /// The store was opened by `ccsd --migrate-from-software-kek` (feature
    /// `ccsd-software-seal-retired`): it serves only the seal migration to a
    /// seal service and the erase of the retired software KEK, and refuses
    /// every other message by name ([`VaultFault::MigrateOnly`]).
    pub migrate_only: bool,
    /// Socket of the operator seal service (ADR 0022). When set, core keeps no
    /// KEK: it wraps and unwraps through the service and never falls back to a
    /// local key.
    pub seal_service: Option<PathBuf>,
    /// Who core accepts behind `seal_service`: the service UID and the pinned
    /// service key (ADR 0038). The hardened profile requires both.
    pub seal_peer: crate::operator_seal::SealPeer,
    /// Writer fencing (ADR 0025, ADR 0027). With it, a restore starts the new
    /// store fenced and the store serves nothing until fencing evidence
    /// activates it. A store directory that holds a fence log refuses to open
    /// without it.
    pub fencing: Option<FencingSetup>,
    /// The external checkpoint store (ADR 0031). With it every vault commit
    /// publishes a signed checkpoint and a restore reads freshness from it.
    pub checkpoint: Option<crate::checkpoint::CheckpointSetup>,
    /// Configured bounds per provider identity (ADR 0002). Core does not talk
    /// to a provider, so an identity with no entry cannot be minted for.
    pub providers: BTreeMap<String, crate::provider::ProviderCapabilities>,
    /// The adapter declaration (ADR 0009) per provider identity. A broker
    /// whose provider has none, or an invalid one, authorizes nothing.
    pub adapters: BTreeMap<String, ccsd_protocol::request::AdapterSpec>,
    /// Provider identities served by a Postgres static-key broker
    /// ([`crate::pg_broker`]). Such a provider has no HTTP adapter, and an
    /// HTTP broker never authorizes for it.
    pub pg_providers: BTreeSet<String>,
    /// How long a Postgres broker's grant lasts: the backstop interval of
    /// ADR 0013 step 5 ([`BACKSTOP_REAUTH_SECS`]). Core pushes a revoke to the
    /// broker, so this is only how long an open connection outlives a revoke
    /// when that push does not arrive.
    pub db_window_secs: u64,
    /// UIDs of monitor workers that may report source health (ADR 0006).
    pub monitors: BTreeSet<u32>,
    /// Sources that must be healthy for any proxy authorization (ADR 0006
    /// `source_paused`). Operator configuration here, signed policy in the ADR.
    pub mandatory_sources: BTreeSet<String>,
    /// Provider identities whose adapter implements the optional rotation
    /// operations (ADR 0007). A secret held for any other identity is refused
    /// by `rotation_start`.
    pub rotation_providers: BTreeSet<String>,
    /// The adapter each provider identity's rotation runs through, by the
    /// name its coverage list uses (`rotation_schedule.rs`). A scheduled
    /// rotation is refused for an identity with no entry or whose adapter
    /// lacks stage, canary or retire.
    pub rotation_adapters: BTreeMap<String, String>,
    /// Scheduled rotations (ADR 0007, `rotation_schedule.rs`). A tick drives
    /// each as the administrator it names, under typed policy.
    pub rotation_schedules: Vec<crate::runtime::RotationSchedule>,
    /// The longest overlap cap a rotation start may carry, in seconds (ADR
    /// 0007). A `Rotate` rule may set a smaller one. Default
    /// [`crate::runtime::DEFAULT_MAX_ROTATION_OVERLAP_SECS`].
    pub max_rotation_overlap_secs: u64,
    /// The public key the quorum holds the private half of, and how its
    /// approvers hold their keys. With a roster it configures the Tier 2
    /// ceremony: Tier 2 secrets are sealed to it, never to the software KEK,
    /// and a Tier 2 rotation needs a quorum bundle for each of its start,
    /// activation and retirement (`rotation_quorum.rs`). Without it every
    /// Tier 2 path is refused with `TierNotSupported`.
    pub tier2_quorum_key: Option<crate::vault::QuorumKey>,
    pub clock: Clock,
    /// Test-only: skip the provider response validator. The defeat run of
    /// `tests/provider_broker_process.rs` sets it (feature
    /// `test-defeat-provider-validator`, this crate's own dev-dependency).
    #[cfg(any(test, feature = "test-defeat-provider-validator"))]
    pub defeat_provider_validator: bool,
    /// Test-only: `migrate_receive` skips the enrollment token expiry check.
    #[cfg(any(test, feature = "test-defeat-enrollment-expiry"))]
    pub defeat_enrollment_expiry: bool,
    /// Test-only: a live audit key rotation does not journal the new epoch's
    /// key, so nothing publishes it (ADR 0036). The defeat run of
    /// `audit_rotation_tests.rs`.
    #[cfg(any(test, feature = "test-defeat-audit-rotation"))]
    pub defeat_skip_epoch_publication: bool,
    /// Test-only: a restore skips the incarnation comparison of
    /// `Freshness::Checkpoint`, so a backup of a superseded incarnation passes
    /// on its counter alone. The defeat run of
    /// `tests/freshness_restore_process.rs` (ADR 0031, finding C2).
    #[cfg(any(test, feature = "test-defeat-restore-incarnation"))]
    pub defeat_restore_incarnation: bool,
    /// Test-only: `rotation_start` skips the administrator and `Rotate` policy
    /// check. The defeat run of `tests/rotation_process.rs` sets it (feature
    /// `test-defeat-rotation-policy`, this crate's own dev-dependency).
    #[cfg(any(test, feature = "test-defeat-rotation-policy"))]
    pub defeat_rotation_policy: bool,
    /// Test-only: a team bundle needs one approver, not the roster's
    /// threshold. The defeat run of the missing-share test sets it.
    #[cfg(test)]
    pub defeat_approval_quorum: bool,
    /// Test-only: release manifest refusals are all written, as before the
    /// per-UID bound (ADR 0040). The defeat run of `typed_sign_tests.rs`.
    #[cfg(test)]
    pub(crate) defeat_no_refusal_limit: bool,
    /// Test-only: `require_new_key` stops at the first entry it cannot open.
    #[cfg(test)]
    pub(crate) defeat_first_unreadable_stops: bool,
    /// Test-only: every code-signing key entry fails to open, so a start meets
    /// an unopenable key (`tests/signing_key_process.rs`, feature
    /// `test-unopenable-signing-key`, set by the `ccsd` environment variable
    /// `CCSD_TEST_UNOPENABLE_SIGNING_KEY`).
    #[cfg(any(test, feature = "test-unopenable-signing-key"))]
    pub unopenable_signing_key: bool,
    /// Test-only (feature `test-sync-knobs`, the `ccsd` environment variables
    /// `CCSD_TEST_SYNC_VAULT_CAP`, `CCSD_TEST_SYNC_MAX_ENTRIES` and
    /// `CCSD_TEST_SYNC_MAX_BYTES`): lower caps for the secret sync process
    /// tests (ADR 0041), so a cap is reached without thousands of writes.
    #[cfg(any(test, feature = "test-sync-knobs"))]
    pub sync_caps: SyncCaps,
    /// Test-only: a Tier 2 rotation start and its later steps need only one
    /// administrator, not a quorum bundle.
    #[cfg(test)]
    pub(crate) defeat_tier2_single_admin: bool,
    /// Test-only: a Tier 2 rotation bundle may be used again and for another
    /// step: the consumed-operation and step checks are skipped.
    #[cfg(test)]
    pub(crate) defeat_tier2_replay: bool,
    /// Test-only: a restore drops the team roster and policy the backup
    /// carries, as it did before `ccsd-m3-restore-keeps-team-mode`. The defeat
    /// run of the restore tests sets it.
    #[cfg(test)]
    pub(crate) defeat_restore_team_carry: bool,
    /// Test-only: a restore carries a block the old latch marks cleared. The
    /// defeat run of the restore tests of a clear sets it.
    #[cfg(test)]
    pub(crate) defeat_restore_cleared_carry: bool,
    /// Test-only: a team store clears incident blocks on one administrator,
    /// with no quorum bundle. The defeat run of the quorum clear tests sets it.
    #[cfg(test)]
    pub(crate) defeat_clear_quorum: bool,
    /// Test-only: a refused clean stop keeps no pending refusal count. The
    /// defeat run of its tests sets it.
    #[cfg(test)]
    pub(crate) defeat_pending_refusals: bool,
    /// Test-only: the block of a refused report on an optional source stops no
    /// use. The defeat run of its test sets it.
    #[cfg(test)]
    pub(crate) defeat_optional_source_block: bool,
    /// Test-only (ADR 0019): a fenced or incoming shard still serves, so the
    /// old and the new incarnation can both serve. The second defeat run of
    /// the migration tests sets it.
    #[cfg(test)]
    pub(crate) defeat_migration_fence: bool,
    /// Test-only (ADR 0019): the source erases at export, before the target
    /// verifies. The first defeat run of the migration tests sets it.
    #[cfg(test)]
    pub(crate) defeat_migration_erase_first: bool,
    /// Test-only (ADR 0019): the erase ignores the seal revoke, as it did
    /// before the revoke was confirmed. The defeat run of the erase tests.
    #[cfg(test)]
    pub(crate) defeat_erase_ignores_revoke: bool,
    /// Test-only: a migration step named here fails after the effect it names
    /// has reached the disk, standing in for a crash at that point.
    #[cfg(test)]
    pub(crate) migration_crash: Option<&'static str>,
    /// Test-only: a pending approval request is kept in memory only, as it
    /// was before `ccsd-m3-pending-approvals-journaled`. The defeat run of
    /// the pending-request tests sets it.
    #[cfg(test)]
    pub(crate) defeat_pending_journal: bool,
    /// Test-only: a team bundle skips the version, state-hash and epoch
    /// recheck. The defeat run of the stale-precondition tests sets it.
    #[cfg(test)]
    pub defeat_approval_stale_check: bool,
    /// Test-only: a rotation step changes the job in memory without its
    /// journal record, to show the crash test detects a lost transition.
    #[cfg(test)]
    pub(crate) defeat_rotation_journal: bool,
    /// Test-only: a failed canary is treated as a pass, to show the defeat of
    /// the old-version-stays-active rule.
    #[cfg(test)]
    pub(crate) defeat_rotation_canary: bool,
    /// Test-only: a retire completes the job although a lease of the old
    /// version is still outstanding, to show the check is what refuses.
    #[cfg(test)]
    pub(crate) defeat_rotation_outstanding: bool,
    /// Test-only: a scheduled rotation skips the adapter coverage check.
    #[cfg(test)]
    pub(crate) defeat_schedule_coverage: bool,
    /// Test-only: a tick reports `Complete` for a job that did not complete.
    #[cfg(test)]
    pub(crate) defeat_schedule_done: bool,
    /// Test-only: a tick forgets every job that is not live, so a window that
    /// already ran starts again (feature `test-defeat-schedule-window`).
    #[cfg(feature = "test-defeat-schedule-window")]
    pub defeat_schedule_window: bool,
    /// Test-only: activation skips the residual-lifetime check against the
    /// overlap cap.
    #[cfg(test)]
    pub(crate) defeat_rotation_overlap: bool,
    /// Test-only: the overlap ending retires the old version by itself.
    #[cfg(test)]
    pub(crate) defeat_rotation_auto_retire: bool,
    /// Test-only: activation skips the vault flip (the job still goes
    /// `active`). The defeat run of `tests/rotation_process.rs` sets it
    /// (feature `test-defeat-rotation-vault-flip`).
    #[cfg(any(test, feature = "test-defeat-rotation-vault-flip"))]
    pub defeat_rotation_vault_flip: bool,
    /// Test-only: core logs the candidate's bytes to stderr, to show the
    /// secret scan of `tests/rotation_process.rs` catches a leak (feature
    /// `test-defeat-rotation-log`).
    #[cfg(feature = "test-defeat-rotation-log")]
    pub defeat_rotation_log: bool,
    /// Test-only: skip the App JWT checks of [`Runtime::sign_app_jwt`] (shape,
    /// `iss` and lifetime), so core signs any bytes a broker sends. The defeat
    /// run of `tests/app_jwt_signer_process.rs` sets it (feature
    /// `test-defeat-app-jwt-check`, this crate's own dev-dependency).
    #[cfg(any(test, feature = "test-defeat-app-jwt-check"))]
    pub defeat_app_jwt_check: bool,
    /// Test-only: admit every message from an MCP interface UID, unaudited.
    #[cfg(test)]
    pub(crate) defeat_mcp_gate: bool,
    /// Test-only: skip every restart safeguard, to show what they prevent.
    #[cfg(test)]
    pub(crate) defeat_recovery: bool,
    /// Test-only: skip the vault's counter, hash and incarnation checks.
    #[cfg(test)]
    pub(crate) defeat_vault_checks: bool,
    /// Test-only: skip the policy destination check of proxy authorization.
    #[cfg(test)]
    pub(crate) defeat_proxy_destination: bool,
    /// Test-only: let a proxy authorization succeed when its use-intent could
    /// not be written to the journal.
    #[cfg(test)]
    pub(crate) defeat_proxy_audit: bool,
    /// Test-only: skip the session denial, expiry, binding and liveness checks
    /// of proxy authorization.
    #[cfg(test)]
    pub(crate) defeat_proxy_session: bool,
    /// Test-only: renew without any lifecycle check, so an inactive, expired
    /// or denied session is accepted again.
    #[cfg(test)]
    pub(crate) defeat_renewal: bool,
    /// Test-only: release a static secret without the typed policy check.
    #[cfg(test)]
    pub(crate) defeat_release_policy: bool,
    /// Test-only: release a synced entry after a restore before a sync
    /// confirmed it (the defeat run of the restore hold, ADR 0041).
    #[cfg(test)]
    pub(crate) defeat_sync_restore_hold: bool,
    /// Test-only: let a `Team` policy release a static secret over the socket
    /// without an `Allow` rule that names `socket-release`.
    #[cfg(test)]
    pub(crate) defeat_release_explicit_mode: bool,
    /// Test-only: release a SCRAM verifier without the typed policy check and
    /// its explicit opt-in.
    #[cfg(test)]
    pub(crate) defeat_verifier_policy: bool,
    /// Test-only: release an Argon2id hash without the typed policy check and
    /// its explicit opt-in.
    #[cfg(test)]
    pub(crate) defeat_hash_policy: bool,
    /// Test-only: set a static secret as a workload environment variable
    /// without the typed policy check and its explicit opt-in.
    #[cfg(test)]
    pub(crate) defeat_env_policy: bool,
    /// Test-only: authorize a Postgres connection without the session,
    /// denial, binding, liveness, client and policy checks.
    #[cfg(test)]
    pub(crate) defeat_db_authorization: bool,
    /// Test-only: give no call priority, so a reauthorization or a renewal
    /// waits behind every new database connection's authorization, and the
    /// daemon runs broker calls on its async workers (`crate::daemon`).
    #[cfg(test)]
    pub(crate) defeat_keep_alive_priority: bool,
    /// Test-only: the broker calls hold the state lock through their journal
    /// fsync again, one fsync per call, as before group commit.
    #[cfg(test)]
    pub(crate) defeat_group_commit: bool,
    /// Test-only: a broker call answers without waiting for its fsync.
    #[cfg(test)]
    pub(crate) defeat_durable_ack: bool,
    /// Test-only: no fail-closed state after a journal fault. A refusal, a
    /// receipt event and a session close ignore a record that was not written,
    /// and no later call is refused (the defeat runs of `journal_fault_tests`).
    #[cfg(test)]
    pub(crate) defeat_fail_closed: bool,
    /// Test-only: every journal write after a start's own first records
    /// fails, so a test meets a start that cannot write.
    #[cfg(test)]
    pub(crate) fail_appends_after_start: bool,
    /// Test-only: a reauthorization reports no phase times.
    #[cfg(test)]
    pub(crate) defeat_phase_stamps: bool,
    /// Test-only: every grant of a reauthorization writes its `ProxyReauth`
    /// record, as before ADR 0010's "What a journal record is for". The defeat
    /// run of `proxy_reauth_record_tests`.
    #[cfg(test)]
    pub(crate) defeat_unchanged_reauth_record: bool,
    /// Test-only: let any peer act as the broker of a configured Postgres
    /// provider, so a non-broker UID gets a password. The defeat run of the
    /// broker process test (`tests/pg_broker_process.rs`) sets it. It exists
    /// only under `cfg(test)` or the `test-defeat-db-broker-uid` feature,
    /// which only this crate's own dev-dependency turns on.
    #[cfg(any(test, feature = "test-defeat-db-broker-uid"))]
    pub defeat_db_broker_uid: bool,
    /// Test-only: let any peer bind a session for another UID with
    /// [`Runtime::operator_bind_session`], or import a vault secret with
    /// [`Runtime::import_secret`] and [`Runtime::import_new_secret`],
    /// skipping the administrator check.
    /// The defeat run of `tests/operator_cli.rs` sets it. It exists only
    /// under `cfg(test)` or the `test-defeat-operator-admin` feature, which
    /// only this crate's own dev-dependency turns on.
    #[cfg(any(test, feature = "test-defeat-operator-admin"))]
    pub defeat_operator_admin: bool,
    /// Test-only: a store that is not activated serves anyway. The defeat run
    /// of `tests/fence_wire_process.rs` sets it (feature
    /// `test-defeat-fence-gate`, this crate's own dev-dependency).
    #[cfg(any(test, feature = "test-defeat-fence-gate"))]
    pub defeat_fence_gate: bool,
    /// Test-only: in team mode the erase of the retired seal needs no quorum
    /// bundle. The defeat run of `tests/seal_wire_process.rs` sets it (feature
    /// `test-defeat-seal-erase-quorum`).
    #[cfg(any(test, feature = "test-defeat-seal-erase-quorum"))]
    pub defeat_seal_erase_quorum: bool,
    /// Test-only: a start whose seal service is down falls back to a local
    /// software KEK in `kek_dir`. The defeat run of
    /// `tests/shard_recovery_process.rs` sets it (feature
    /// `test-defeat-seal-fallback`).
    #[cfg(any(test, feature = "test-defeat-seal-fallback"))]
    pub defeat_seal_fallback: bool,
}

impl Config {
    pub fn new(dir: &Path, store_id: [u8; 16]) -> Self {
        Self {
            dir: dir.to_path_buf(),
            store_id,
            responders: BTreeSet::new(),
            mcp_peers: BTreeSet::new(),
            receipts: None,
            admins: BTreeSet::new(),
            brokers: BTreeMap::new(),
            kek_dir: dir.join("kek"),
            migrate_only: false,
            seal_service: None,
            seal_peer: crate::operator_seal::SealPeer::own(),
            fencing: None,
            checkpoint: None,
            providers: BTreeMap::new(),
            adapters: BTreeMap::new(),
            pg_providers: BTreeSet::new(),
            db_window_secs: BACKSTOP_REAUTH_SECS,
            monitors: BTreeSet::new(),
            mandatory_sources: BTreeSet::new(),
            rotation_providers: BTreeSet::new(),
            rotation_adapters: BTreeMap::new(),
            rotation_schedules: Vec::new(),
            #[cfg(test)]
            defeat_schedule_coverage: false,
            #[cfg(test)]
            defeat_schedule_done: false,
            #[cfg(feature = "test-defeat-schedule-window")]
            defeat_schedule_window: false,
            max_rotation_overlap_secs: DEFAULT_MAX_ROTATION_OVERLAP_SECS,
            tier2_quorum_key: None,
            clock: system_clock(),
            #[cfg(any(test, feature = "test-defeat-provider-validator"))]
            defeat_provider_validator: false,
            #[cfg(any(test, feature = "test-defeat-enrollment-expiry"))]
            defeat_enrollment_expiry: false,
            #[cfg(any(test, feature = "test-defeat-audit-rotation"))]
            defeat_skip_epoch_publication: false,
            #[cfg(any(test, feature = "test-defeat-restore-incarnation"))]
            defeat_restore_incarnation: false,
            #[cfg(any(test, feature = "test-defeat-app-jwt-check"))]
            defeat_app_jwt_check: false,
            #[cfg(any(test, feature = "test-defeat-rotation-policy"))]
            defeat_rotation_policy: false,
            #[cfg(test)]
            defeat_no_refusal_limit: false,
            #[cfg(test)]
            defeat_first_unreadable_stops: false,
            #[cfg(any(test, feature = "test-unopenable-signing-key"))]
            unopenable_signing_key: false,
            #[cfg(any(test, feature = "test-sync-knobs"))]
            sync_caps: SyncCaps::default(),
            #[cfg(test)]
            defeat_approval_quorum: false,
            #[cfg(test)]
            defeat_tier2_single_admin: false,
            #[cfg(test)]
            defeat_tier2_replay: false,
            #[cfg(test)]
            defeat_approval_stale_check: false,
            #[cfg(test)]
            defeat_restore_team_carry: false,
            #[cfg(test)]
            defeat_restore_cleared_carry: false,
            #[cfg(test)]
            defeat_clear_quorum: false,
            #[cfg(test)]
            defeat_pending_refusals: false,
            #[cfg(test)]
            defeat_optional_source_block: false,
            #[cfg(test)]
            defeat_migration_fence: false,
            #[cfg(test)]
            defeat_migration_erase_first: false,
            #[cfg(test)]
            defeat_erase_ignores_revoke: false,
            #[cfg(test)]
            migration_crash: None,
            #[cfg(test)]
            defeat_pending_journal: false,
            #[cfg(test)]
            defeat_rotation_journal: false,
            #[cfg(test)]
            defeat_rotation_canary: false,
            #[cfg(test)]
            defeat_rotation_outstanding: false,
            #[cfg(test)]
            defeat_rotation_overlap: false,
            #[cfg(test)]
            defeat_rotation_auto_retire: false,
            #[cfg(any(test, feature = "test-defeat-rotation-vault-flip"))]
            defeat_rotation_vault_flip: false,
            #[cfg(feature = "test-defeat-rotation-log")]
            defeat_rotation_log: false,
            #[cfg(test)]
            defeat_mcp_gate: false,
            #[cfg(test)]
            defeat_recovery: false,
            #[cfg(test)]
            defeat_vault_checks: false,
            #[cfg(test)]
            defeat_proxy_destination: false,
            #[cfg(test)]
            defeat_proxy_audit: false,
            #[cfg(test)]
            defeat_proxy_session: false,
            #[cfg(test)]
            defeat_renewal: false,
            #[cfg(test)]
            defeat_release_policy: false,
            #[cfg(test)]
            defeat_sync_restore_hold: false,
            #[cfg(test)]
            defeat_release_explicit_mode: false,
            #[cfg(test)]
            defeat_verifier_policy: false,
            #[cfg(test)]
            defeat_hash_policy: false,
            #[cfg(test)]
            defeat_env_policy: false,
            #[cfg(test)]
            defeat_db_authorization: false,
            #[cfg(test)]
            defeat_keep_alive_priority: false,
            #[cfg(test)]
            defeat_group_commit: false,
            #[cfg(test)]
            defeat_durable_ack: false,
            #[cfg(test)]
            defeat_fail_closed: false,
            #[cfg(test)]
            fail_appends_after_start: false,
            #[cfg(test)]
            defeat_phase_stamps: false,
            #[cfg(test)]
            defeat_unchanged_reauth_record: false,
            #[cfg(any(test, feature = "test-defeat-db-broker-uid"))]
            defeat_db_broker_uid: false,
            #[cfg(any(test, feature = "test-defeat-operator-admin"))]
            defeat_operator_admin: false,
            #[cfg(any(test, feature = "test-defeat-fence-gate"))]
            defeat_fence_gate: false,
            #[cfg(any(test, feature = "test-defeat-seal-erase-quorum"))]
            defeat_seal_erase_quorum: false,
            #[cfg(any(test, feature = "test-defeat-seal-fallback"))]
            defeat_seal_fallback: false,
        }
    }

    fn journal_path(&self) -> PathBuf {
        self.dir.join("journal.log")
    }

    fn latch_path(&self) -> PathBuf {
        self.dir.join("denial.latch")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Normal,
    /// Awaiting a responder's confirmation. No authority is issued.
    ReconcileRequired,
    /// The latch could not be written, or a journal fsync failed. No
    /// authority is issued.
    Stopped,
}

/// Why a call was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The caller may not do this. Also returned for another UID's session.
    Unauthorized,
    State(State),
    /// No policy has been applied.
    NoPolicy,
    Policy(Denial),
    BadPolicy(PolicyError),
    WrongStore,
    /// The service or digest does not match what the session is bound to, or
    /// no digest was given.
    BindingMismatch,
    /// A renewal came sooner than [`RENEW_MIN_INTERVAL_SECS`] after the last
    /// extension.
    RenewTooEarly,
    /// The session cannot be extended: it is not bound, or its job deadline
    /// leaves no later expiry.
    NotRenewable,
    /// Policy epoch did not strictly advance, or roster epoch went backwards.
    PolicyRegression,
    /// Team mode needs quorum, which is not implemented.
    QuorumRequired,
    UnknownSession,
    /// A denial covers the session, its principal or the store.
    Denied,
    Expired,
    /// Reused nonce, or a session already bound or closed.
    Replay,
    StaleEpoch,
    StaleLiveness,
    IncarnationMismatch,
    ClockRollback,
    /// A vault or seal failure. See [`VaultFault`].
    Vault(VaultFault),
    /// A proxy call was refused. See [`ProxyFault`].
    Proxy(ProxyFault),
    /// A mandatory monitored source is unhealthy, stale or never reported.
    /// Resumable: the next healthy report lifts it.
    SourcePaused,
    /// A mandatory monitored source is frozen by an unattributed leak
    /// incident. This never lifts by itself (ADR 0006).
    SourceFrozen,
    /// A monitor call was refused. See [`MonitorFault`].
    Monitor(MonitorFault),
    /// A provider call was refused. See [`ProviderFault`].
    Provider(ProviderFault),
    /// A rotation call was refused. See [`RotationFault`].
    Rotation(RotationFault),
    /// A scheduled rotation was refused. See [`ScheduleFault`].
    Schedule(ScheduleFault),
    /// Activation refused: a derivative of the old version outlives the
    /// overlap cap (ADR 0007). Names the lease and the shortfall.
    OverlapShort(OverlapShortfall),
    /// An App JWT signature was refused. See [`AppJwtFault`].
    AppJwt(AppJwtFault),
    /// A team approval was refused. See [`ApprovalFault`].
    Approval(ApprovalFault),
    /// The writer fence refused a call. See [`FenceFault`].
    Fence(FenceFault),
    /// `incidents clear` found no saved `TooManyIncidents` block. Code 26.
    NoIncidentBlock,
    /// A clean stop could not write a pending signing refusal summary, so it
    /// wrote no clean-shutdown marker. Code 27.
    SigningSummaryUnwritten,
    /// The store's format version is newer than this build reads, or its
    /// format file does not parse. Code 28.
    StoreFormatUnsupported,
    /// A development-only weak path (ADR 0008: environment delivery of a
    /// static secret's plaintext) asked for under a policy whose mode is not
    /// `Development`: a production profile never gets it.
    DevelopmentOnly,
    /// Sixty seconds without a valid retention receipt while audit records are
    /// unacknowledged: new grants and proxy use are refused until one arrives
    /// (ADR 0011, ADR 0024).
    AuditDeadline,
    /// A retention receipt or acknowledgement was ignored. See
    /// [`crate::receipt::Rejection`].
    Receipt(crate::receipt::Rejection),
    /// A code-signing key call was refused. See
    /// [`crate::signing_keys::SigningKeyFault`].
    SigningKey(crate::signing_keys::SigningKeyFault),
    /// A sync between two stores or a static secret retire was refused (ADR
    /// 0041). See [`SyncFault`].
    Sync(SyncFault),
    /// Journal, latch or randomness failed. Nothing changed.
    Unavailable,
    /// A journal write or fsync failed and no durable record of that failure
    /// exists yet, so nothing is answered (ADR 0010). The call granted
    /// nothing.
    JournalFault,
}

/// The one table of `RuntimeRefused.code` values, in order. These are refusal
/// codes, a different number space from wire message types. A family that
/// maps one code per fault (proxy, monitor) owns `BASE..BASE + COUNT`; the
/// assertions below fail the build when two ranges overlap or run out of
/// order. The watcher's faults (`BindFault::code`) start at [`WATCHER_BASE`].
/// `refusal_codes_tests` lists every refusal and fails on a duplicate.
pub(crate) mod code_map {
    /// `ProxyFault` as `PROXY_BASE + index`.
    pub const PROXY_BASE: u16 = 30;
    pub const PROXY_COUNT: u16 = 5;
    pub const SOURCE_PAUSED: u16 = 55;
    pub const SOURCE_FROZEN: u16 = 56;
    /// `MonitorFault` as `MONITOR_BASE + index`.
    pub const MONITOR_BASE: u16 = 57;
    pub const MONITOR_COUNT: u16 = 6;
    /// Every `ProviderFault` shares it, the reason names the fault. It was 60,
    /// which `Monitor(StaleGeneration)` also used.
    pub const PROVIDER: u16 = 63;
    /// `RotationFault` as `ROTATION_BASE + index`.
    pub const ROTATION_BASE: u16 = 80;
    pub const ROTATION_COUNT: u16 = 19;
    /// `ScheduleFault` as `SCHEDULE_BASE + index`.
    pub const SCHEDULE_BASE: u16 = 140;
    pub const SCHEDULE_COUNT: u16 = crate::runtime::ScheduleFault::COUNT;
    /// The overlap cap faults (`RotationFault` index 19 and up), then
    /// `Refusal::OverlapShort`. The range 70 to 79 was free.
    pub const ROTATION_OVERLAP_BASE: u16 = 70;
    pub const ROTATION_OVERLAP_COUNT: u16 = 2;
    pub const OVERLAP_SHORT: u16 = 72;
    /// `AppJwtFault` as `APP_JWT_BASE + index`.
    pub const APP_JWT_BASE: u16 = 64;
    pub const APP_JWT_COUNT: u16 = 6;
    /// `ApprovalFault` as `APPROVAL_BASE + index`. The range 35 to 54 was
    /// free.
    pub const APPROVAL_BASE: u16 = 35;
    pub const APPROVAL_COUNT: u16 = crate::approval::ApprovalFault::COUNT;
    /// Every `SigningKeyFault` shares it, the reason names the fault (ADR
    /// 0040). The range 126 to 129 was free.
    pub const SIGNING_KEY: u16 = 126;
    /// Refusal records of a release manifest were counted, not written (ADR
    /// 0040). The outcome of the summary record is 100 + this.
    pub const REFUSALS_SUPPRESSED: u16 = 127;
    /// A code-signing key entry could not be opened and was skipped (ADR 0040).
    /// The outcome of its record is 100 + this.
    pub const SIGNING_KEY_UNREADABLE: u16 = 128;
    /// `FenceFault` as `FENCE_BASE + index` (ADR 0027). The range 130 to 139
    /// was free (typed signing owns 110 to 125, code-signing keys 126).
    pub const FENCE_BASE: u16 = 130;
    pub const FENCE_COUNT: u16 = crate::runtime::FenceFault::COUNT;
    /// `SyncFault` as `SYNC_BASE + index` (ADR 0041). The range 150 to 199 was
    /// free.
    pub const SYNC_BASE: u16 = 150;
    pub const SYNC_COUNT: u16 = crate::runtime::SyncFault::COUNT;
    /// The seal service behind the socket is not the configured one (ADR 0038).
    /// The fixed range 24 to 29 was free.
    pub const SEAL_SERVICE_NOT_AUTHENTICATED: u16 = 24;
    /// The audit journal failed and the failure is not yet recorded
    /// (ADR 0010). In the fixed range 24 to 29.
    pub const JOURNAL_FAULT: u16 = 25;
    /// No saved `TooManyIncidents` block to clear. In the fixed range 24 to 29.
    pub const NO_INCIDENT_BLOCK: u16 = 26;
    /// A clean stop could not write a signing refusal summary. In the fixed
    /// range 24 to 29.
    pub const SIGNING_SUMMARY_UNWRITTEN: u16 = 27;
    /// The store holds records of a newer format. In the fixed range 24 to 29.
    pub const STORE_FORMAT_UNSUPPORTED: u16 = 28;
    pub const UNAVAILABLE: u16 = 99;
    /// `BindFault` codes, 100 to 109.
    pub const WATCHER_BASE: u16 = 100;

    const _: () = {
        assert!(PROXY_BASE + PROXY_COUNT <= APPROVAL_BASE);
        assert!(APPROVAL_BASE + APPROVAL_COUNT <= SOURCE_PAUSED);
        assert!(SOURCE_PAUSED < SOURCE_FROZEN);
        assert!(SOURCE_FROZEN < MONITOR_BASE);
        assert!(MONITOR_BASE + MONITOR_COUNT <= PROVIDER);
        assert!(PROVIDER < APP_JWT_BASE);
        assert!(APP_JWT_BASE + APP_JWT_COUNT <= ROTATION_OVERLAP_BASE);
        assert!(OVERLAP_SHORT == ROTATION_OVERLAP_BASE + ROTATION_OVERLAP_COUNT);
        assert!(OVERLAP_SHORT < ROTATION_BASE);
        assert!(ROTATION_BASE + ROTATION_COUNT <= UNAVAILABLE);
        assert!(UNAVAILABLE < WATCHER_BASE);
        assert!(WATCHER_BASE + 10 <= crate::typed_sign::TYPED_SIGN_CODE_BASE);
        assert!(crate::typed_sign::TYPED_SIGN_CODE_BASE + 16 <= SIGNING_KEY);
        assert!(SIGNING_KEY < FENCE_BASE);
        assert!(FENCE_BASE + FENCE_COUNT <= SCHEDULE_BASE);
        assert!(SCHEDULE_BASE + SCHEDULE_COUNT <= SYNC_BASE);
        assert!(SYNC_BASE + SYNC_COUNT <= 200);
        // The fixed codes 1 to 21 stay below the proxy range.
        assert!(21 < PROXY_BASE);
        assert!(SEAL_SERVICE_NOT_AUTHENTICATED < PROXY_BASE && SEAL_SERVICE_NOT_AUTHENTICATED > 23);
        assert!(JOURNAL_FAULT > SEAL_SERVICE_NOT_AUTHENTICATED && JOURNAL_FAULT < PROXY_BASE);
        assert!(NO_INCIDENT_BLOCK > JOURNAL_FAULT);
        assert!(SIGNING_SUMMARY_UNWRITTEN > NO_INCIDENT_BLOCK);
        assert!(STORE_FORMAT_UNSUPPORTED > SIGNING_SUMMARY_UNWRITTEN);
        assert!(STORE_FORMAT_UNSUPPORTED < PROXY_BASE);
    };
}

impl Refusal {
    pub fn code(&self) -> u16 {
        match self {
            Self::Unauthorized => 1,
            Self::State(_) => 2,
            Self::NoPolicy => 3,
            Self::Policy(_) => 4,
            Self::BadPolicy(_) => 5,
            Self::WrongStore => 6,
            Self::BindingMismatch => 7,
            Self::RenewTooEarly => 8,
            Self::NotRenewable => 9,
            Self::PolicyRegression => 10,
            Self::QuorumRequired => 11,
            Self::UnknownSession => 12,
            Self::Denied => 13,
            Self::Expired => 14,
            Self::Replay => 15,
            Self::StaleEpoch => 16,
            Self::StaleLiveness => 17,
            Self::IncarnationMismatch => 18,
            Self::ClockRollback => 19,
            Self::Vault(VaultFault::Seal(crate::seal::SealError::ServiceNotAuthenticated)) => {
                code_map::SEAL_SERVICE_NOT_AUTHENTICATED
            }
            Self::Vault(_) => 20,
            Self::DevelopmentOnly => 21,
            Self::AuditDeadline => 22,
            Self::Receipt(_) => 23,
            Self::Proxy(f) => code_map::PROXY_BASE + (*f as u16),
            Self::SourcePaused => code_map::SOURCE_PAUSED,
            Self::SourceFrozen => code_map::SOURCE_FROZEN,
            Self::Monitor(f) => code_map::MONITOR_BASE + (*f as u16),
            Self::Provider(_) => code_map::PROVIDER,
            Self::Rotation(f) => match *f as u16 {
                i if i < code_map::ROTATION_COUNT => code_map::ROTATION_BASE + i,
                i => code_map::ROTATION_OVERLAP_BASE + (i - code_map::ROTATION_COUNT),
            },
            Self::OverlapShort(_) => code_map::OVERLAP_SHORT,
            Self::Schedule(f) => code_map::SCHEDULE_BASE + (*f as u16),
            Self::AppJwt(f) => code_map::APP_JWT_BASE + (*f as u16),
            Self::Approval(f) => code_map::APPROVAL_BASE + (*f as u16),
            Self::Fence(f) => code_map::FENCE_BASE + f.index(),
            Self::SigningKey(_) => code_map::SIGNING_KEY,
            Self::Sync(f) => code_map::SYNC_BASE + (*f as u16),
            Self::Unavailable => code_map::UNAVAILABLE,
            Self::JournalFault => code_map::JOURNAL_FAULT,
            Self::NoIncidentBlock => code_map::NO_INCIDENT_BLOCK,
            Self::SigningSummaryUnwritten => code_map::SIGNING_SUMMARY_UNWRITTEN,
            Self::StoreFormatUnsupported => code_map::STORE_FORMAT_UNSUPPORTED,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenialAck {
    /// Latched and fsynced: "revoked locally". Provider status is separate.
    /// `journal_recorded` is false when only the latch took the denial.
    Durable { journal_recorded: bool },
    /// In memory only: "denied, not yet durable". The runtime is `Stopped`.
    NotDurable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderStatus {
    /// A provider credential exists (or may) and revocation is not finished.
    Pending,
    /// No provider credential, or the provider cannot revoke it.
    Unsupported,
    /// Every provider credential of the session has a confirmed revocation.
    Confirmed,
    /// A revocation attempt failed.
    Failed,
    /// The provider credential expired by itself. Not a revocation.
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DenialStatus {
    pub session_id: [u8; 16],
    pub reason: CloseReason,
    /// Always local denial. Never provider revocation.
    pub provider: ProviderStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub state: State,
    pub unclean_shutdown: bool,
    pub latch_newer_than_journal: bool,
    pub latch_unreadable: bool,
    pub torn_latch_slots: u64,
    pub torn_journal_bytes: u64,
    pub invalidated: Vec<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIds {
    pub service_id: [u8; 16],
    pub incarnation_id: [u8; 16],
    pub nonce: [u8; 16],
    /// Digest of the workload the session is for. All zero is refused.
    pub digest: [u8; 32],
    /// The job's deadline. Prepare and every renewal are capped by it.
    /// `None` leaves only the policy window and fresh evidence as bounds.
    pub job_deadline: Option<u64>,
}

/// What the lifecycle watcher observed. Provenance is the caller's duty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub incarnation_id: [u8; 16],
    pub nonce: [u8; 16],
    pub service_id: [u8; 16],
    pub digest: [u8; 32],
    pub observed_at: u64,
}

/// Fresh observation of the bound workload, required to renew a session.
/// Provenance is the caller's duty, as for [`Evidence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presence {
    pub incarnation_id: [u8; 16],
    pub service_id: [u8; 16],
    pub digest: [u8; 32],
    pub observed_at: u64,
}

/// A renewal's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renewal {
    pub session_id: [u8; 16],
    pub expires_at: u64,
}

/// Where a session stands locally. Provider state is separate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalState {
    /// Created, not bound. Every use is refused.
    Inactive,
    /// Bound and before its deadline.
    Active,
    /// Past its deadline.
    Expired,
    /// Closed by a denial.
    Denied,
    /// Closed by a restart rule, a stale policy epoch is not one of these.
    Invalidated,
}

/// Local state and provider revocation state of one session, never merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    pub session_id: [u8; 16],
    pub local: LocalState,
    pub local_expires_at: u64,
    /// Time of the last extension, or of creation. The next renewal is
    /// accepted no sooner than [`RENEW_MIN_INTERVAL_SECS`] after it.
    pub renewed_at: u64,
    /// Later than the session's policy epoch: every use is refused.
    pub stale_policy: bool,
    /// The policy epoch the session was prepared under.
    pub policy_epoch: u64,
    pub provider: ProviderStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Liveness {
    pub incarnation_id: [u8; 16],
    pub observed_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authorization {
    pub session_id: [u8; 16],
    pub expires_at: u64,
    pub policy_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Prepared,
    Bound,
    Closed(CloseReason),
}

struct Session {
    rec: SessionRecord,
    status: Status,
    /// Time of the last extension, or of creation. Renewal spacing starts here.
    renewed_at: u64,
}

struct AuditState {
    signer: AuditSigner,
    epoch: u64,
    seq: u64,
    head: [u8; 32],
}

struct Inner {
    cfg: Config,
    journal: Journal,
    /// The key stores that hold this store's code-signing keys (ADR 0040).
    key_stores: Vec<KeyStore>,
    /// Set while a group-commit call holds the lock ([`Runtime::deferred`]):
    /// its records are written, and made durable after the lock is let go.
    defer_sync: bool,
    latch: Option<Latch>,
    state: State,
    incarnation: u64,
    policy: Option<Policy>,
    sessions: HashMap<[u8; 16], Session>,
    nonces: HashSet<[u8; 16]>,
    denied: HashSet<Scope>,
    /// Scopes an `emergency_stop` holds in memory. No clear lifts them.
    stopped: HashSet<Scope>,
    /// Latch sequences of the cleared `TooManyIncidents` blocks.
    cleared_blocks: HashSet<u64>,
    high_water: u64,
    audit: AuditState,
    /// Every stream epoch of this incarnation, oldest first, kept as records
    /// are appended so the epochs answer needs no journal replay.
    epoch_log: Vec<AuditEpoch>,
    seal: Option<DynSeal>,
    vault: Option<Vault>,
    leases: HashMap<[u8; 16], provider_ops::Lease>,
    /// A journal write or fsync failed and the journal holds no record of it
    /// yet (ADR 0010). Nothing more is written or answered until it does.
    journal_fault: bool,
    /// Core warned that the journal passed the warning share of a bound, and
    /// has not compacted below it since (ADR 0024).
    journal_warned: bool,
    /// The acknowledged sequence of the last compaction try: one try each.
    compact_tried: (u64, u64),
    /// Records of things that took effect and could not be written, oldest
    /// first. Written after the record of the failure (ADR 0010).
    owed: VecDeque<(Event, Meta)>,
    /// Reauthorization records written by this process. A failed
    /// reauthorization that added none still owes the end of its request.
    reauth_records: u64,
    /// Test-only: the random source fails for every audit record.
    #[cfg(test)]
    fail_random: bool,
    /// A vault write or authentication failed. All vault calls refuse until a
    /// restart verifies the files again.
    vault_poisoned: bool,
    /// The last vault commit has no published checkpoint (ADR 0031).
    checkpoint_lag: bool,
    /// Newest healthy report time per mandatory source. In memory only: after
    /// a restart every source is unhealthy until it reports again.
    source_health: HashMap<String, u64>,
    /// Requests core authorized in this process, for reauthorization.
    proxy_uses: HashMap<([u8; 16], [u8; 32]), proxy_ops::ProxyUse>,
    /// Durable leak incidents, keyed by what ADR 0006 deduplicates them by.
    incidents: BTreeMap<monitor_ops::IncidentKey, monitor_ops::StoredIncident>,
    /// The authoritative monitor cursor per source. A worker owns none.
    cursors: BTreeMap<String, CursorRecord>,
    /// Recorded losses in raw sources, in journal order.
    gaps: Vec<GapRecord>,
    /// Sources a stored unattributed incident froze. Never lifted here.
    frozen_sources: BTreeSet<String>,
    /// Manual rotation jobs (ADR 0007), one in flight per secret path.
    rotations: BTreeMap<[u8; 16], rotation_ops::Job>,
    /// What the last tick did for each schedule, by schedule id. In memory,
    /// shown and never read by a decision (`rotation_schedule.rs`).
    schedule_last: BTreeMap<String, rotation_ops::LastTick>,
    /// The team roster and consumed approvals (ADR 0001).
    team: team_ops::TeamState,
    /// The shard migration this store is part of (ADR 0019), from the journal.
    migration: migration::MigState,
    /// Audit shipping state and the receipt deadline (ADR 0024).
    receipts: Option<receipt_ops::Receipts>,
    /// The writer fence of a recovered store (ADR 0027), from `fence.log`.
    fence: Option<crate::fencing::Fence>,
    /// Refusal bounds and unreadable-key notes of code-signing (ADR 0040).
    signing_audit: signing_key_ops::SigningAudit,
    /// The sync offers this store holds as a target (ADR 0041). Memory only.
    sync: secret_sync::SyncState,
}

pub struct Runtime {
    inner: Mutex<Inner>,
    keep_alive: KeepAliveGate,
    /// The journal's durability, waited on without the state lock.
    durable: Arc<Durability>,
    /// The MCP interface UIDs (ADR 0016), read without the state lock.
    mcp_peers: BTreeSet<u32>,
    /// [`Config::migrate_only`], read without the state lock.
    migrate_only: bool,
    /// The records of the one earlier epoch the shipper is pulling, read from
    /// the journal once. An earlier epoch never changes, so this saves a replay
    /// of the whole journal for every pull of 256 records.
    history_cache: Mutex<Option<(u64, Arc<Vec<SignedAudit>>)>>,
    /// Held by a seal migration and a KEK rotation from first to last, the
    /// seal service's mark included, which is sent without the state lock: no
    /// second one starts before that mark is answered.
    seal_steps: Mutex<()>,
    /// Open database revoke-push channels per broker UID and session
    /// ([`Runtime::db_revoke_subscribe`]).
    db_push_channels: Mutex<HashMap<(u32, [u8; 16]), usize>>,
}

/// The calls that keep access already granted alive (a reauthorization of an
/// open connection or stream, a session renewal) waiting for or holding the
/// state lock. A new database connection's authorization yields to them.
///
/// Each of these calls must be decided within the liveness bound of
/// [`LIVENESS_MAX_AGE_SECS`] after its caller observed liveness, and every
/// call that holds the lock may wait on a journal fsync. Under a slow disk a
/// queue of new connections ahead of a reauthorization made it miss that
/// bound, so core refused it as `StaleLiveness` and the broker cut an open
/// connection whose session was valid (found 7 November 2026, feature
/// `ccsd-broker-long-held-connection-drops`). With this gate a keep-alive call
/// waits for at most the call that holds the lock. No bound is widened.
///
/// The gate alone moved the starvation to new access: each call still held
/// the lock through its fsync, so on a loaded host a new connection waited
/// past [`NEW_ACCESS_WAIT_SECS`]. The broker calls now fsync after they let
/// the lock go, in a shared group commit ([`Runtime::deferred`]), so the lock
/// is held for a write and the checks only (feature
/// `ccsd-broker-connections-still-drop-under-host-load`).
struct KeepAliveGate {
    waiting: Mutex<usize>,
    idle: Condvar,
    #[cfg(test)]
    off: bool,
}

/// One keep-alive call's place in the [`KeepAliveGate`], released on drop.
struct KeepAliveTurn<'a>(&'a KeepAliveGate);

impl Drop for KeepAliveTurn<'_> {
    fn drop(&mut self) {
        let mut n = self.0.waiting.lock().unwrap_or_else(|p| p.into_inner());
        *n = n.saturating_sub(1);
        if *n == 0 {
            self.0.idle.notify_all();
        }
    }
}

impl KeepAliveGate {
    fn new(#[allow(unused_variables)] cfg: &Config) -> KeepAliveGate {
        KeepAliveGate {
            waiting: Mutex::new(0),
            idle: Condvar::new(),
            #[cfg(test)]
            off: cfg.defeat_keep_alive_priority,
        }
    }

    fn waiting(&self) -> usize {
        *self.waiting.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime").finish_non_exhaustive()
    }
}

/// A refused clean shutdown. The runtime is still live.
#[derive(Debug)]
pub struct ShutdownRefused {
    pub runtime: Runtime,
    pub why: Refusal,
}

/// What a journal replay rebuilds.
struct Replay {
    store_id: Option<[u8; 16]>,
    incarnation: u64,
    clean: bool,
    policy: Option<Policy>,
    sessions: HashMap<[u8; 16], Session>,
    nonces: HashSet<[u8; 16]>,
    /// Journaled denials not cleared since, by latch sequence.
    denials: Vec<(u64, Scope)>,
    /// Latch sequences of the cleared `TooManyIncidents` blocks.
    cleared_blocks: HashSet<u64>,
    /// The signing refusal summaries written.
    summaries: Vec<signing_key_ops::Summary>,
    confirmed_latch_seq: u64,
    confirmed_torn: u64,
    high_water: u64,
    audit_epoch: u64,
    audit_head: [u8; 32],
    epochs: Vec<AuditEpoch>,
    seen_any: bool,
    /// Newest journaled vault commit: counter and manifest hash.
    vault: Option<(u64, [u8; 32])>,
    /// The action and detail of every fence step record (ADR 0025).
    fence_records: Vec<(u8, u16, [u8; 32])>,
    leases: HashMap<[u8; 16], provider_ops::Lease>,
    incidents: BTreeMap<monitor_ops::IncidentKey, monitor_ops::StoredIncident>,
    cursors: BTreeMap<String, CursorRecord>,
    gaps: Vec<GapRecord>,
    frozen_sources: BTreeSet<String>,
    rotations: BTreeMap<[u8; 16], rotation_ops::Job>,
    team: team_ops::TeamState,
    /// The shard migration this store is part of (ADR 0019), from the journal.
    migration: migration::MigState,
    /// The per-path records the last sync commit is owed (ADR 0041).
    sync_owed: Option<secret_sync::SyncOwed>,
}

fn corrupt(why: &'static str) -> JournalError {
    JournalError::Corrupt(why)
}

impl Replay {
    fn new() -> Self {
        Replay {
            store_id: None,
            incarnation: 0,
            clean: false,
            policy: None,
            sessions: HashMap::new(),
            nonces: HashSet::new(),
            denials: Vec::new(),
            cleared_blocks: HashSet::new(),
            summaries: Vec::new(),
            confirmed_latch_seq: 0,
            confirmed_torn: 0,
            high_water: 0,
            audit_epoch: 0,
            audit_head: [0; 32],
            epochs: Vec::new(),
            seen_any: false,
            vault: None,
            fence_records: Vec::new(),
            leases: HashMap::new(),
            incidents: BTreeMap::new(),
            cursors: BTreeMap::new(),
            gaps: Vec::new(),
            frozen_sources: BTreeSet::new(),
            rotations: BTreeMap::new(),
            team: team_ops::TeamState::default(),
            migration: migration::MigState::None,
            sync_owed: None,
        }
    }

    fn apply(&mut self, event: &Event, audit: Option<&SignedAudit>) -> Result<(), JournalError> {
        if !self.seen_any && !matches!(event, Event::Bootstrap { .. }) {
            return Err(corrupt("journal does not begin with bootstrap"));
        }
        self.seen_any = true;
        self.clean = matches!(event, Event::CleanShutdown { .. });
        self.high_water = self.high_water.max(event.time());
        secret_sync::SyncOwed::track(
            &mut self.sync_owed,
            event,
            audit
                .and_then(|a| AuditRecord::decode(&a.bytes).ok())
                .as_ref(),
        );
        if let Some(a) = audit {
            AuditRecord::decode(&a.bytes).map_err(|_| corrupt("undecodable audit"))?;
            self.audit_head = a.hash();
            if let (Ok(rec), Some(cur)) = (AuditRecord::decode(&a.bytes), self.epochs.last_mut()) {
                self.summaries.extend(signing_key_ops::Summary::of(&rec));
                cur.records = rec.sequence;
                cur.head_hash = a.hash();
                if [
                    AuditAction::FenceStep,
                    AuditAction::FenceRefused,
                    AuditAction::UnfencedActivation,
                    AuditAction::OldIncarnationRejected,
                ]
                .iter()
                .any(|a| rec.action == *a as u8)
                {
                    self.fence_records
                        .push((rec.action, rec.outcome, rec.detail));
                }
            }
        }
        match event {
            Event::Bootstrap {
                store_id,
                incarnation,
                ..
            } => {
                if self.store_id.is_some() || *incarnation == 0 {
                    return Err(corrupt("second or invalid bootstrap"));
                }
                self.store_id = Some(*store_id);
                self.incarnation = *incarnation;
            }
            Event::Compacted {
                audit_head,
                epochs,
                fence_records,
                summaries,
                ..
            } => {
                // Only after the bootstrap and before any epoch of its own or
                // an audit record, or after another chunk of the same state.
                for e in epochs {
                    if e.epoch != self.audit_epoch + 1 {
                        return Err(corrupt("compacted epoch not sequential"));
                    }
                    self.audit_epoch = e.epoch;
                    self.epochs.push(AuditEpoch {
                        store_id: self.store_id.unwrap_or([0; 16]),
                        incarnation: self.incarnation,
                        epoch: e.epoch,
                        audit_key: e.audit_key,
                        prev_head: e.prev_head,
                        records: e.records,
                        head_hash: e.head_hash,
                    });
                }
                self.audit_head = *audit_head;
                self.fence_records.extend(fence_records.iter().copied());
                self.summaries
                    .extend(summaries.iter().map(|&(uid, start, epoch)| {
                        signing_key_ops::Summary::from_parts(uid, start, epoch)
                    }));
            }
            Event::Started {
                epoch,
                audit_key,
                prev_head,
                ..
            } => {
                if *epoch != self.audit_epoch + 1 {
                    return Err(corrupt("audit epoch not sequential"));
                }
                self.audit_epoch = *epoch;
                self.epochs.push(AuditEpoch {
                    store_id: self.store_id.unwrap_or([0; 16]),
                    incarnation: self.incarnation,
                    epoch: *epoch,
                    audit_key: *audit_key,
                    prev_head: *prev_head,
                    records: 0,
                    head_hash: [0; 32],
                });
            }
            Event::ProviderMintIntent { .. }
            | Event::ProviderMintOutcome { .. }
            | Event::ProviderRevoke { .. } => self.apply_provider(event)?,
            Event::LeakIncident { .. } | Event::MonitorCursor { .. } | Event::MonitorGap { .. } => {
                self.apply_monitor(event)?
            }
            Event::RotationStep { .. } => self.apply_rotation(event)?,
            Event::MigrationStep { .. } => self.apply_migration(event)?,
            Event::TeamApproval { .. }
            | Event::TeamCarried { .. }
            | Event::TeamRequested { .. } => self.apply_team(event)?,
            Event::CleanShutdown { .. }
            | Event::AuditOnly { .. }
            | Event::SecretReleased { .. }
            | Event::ProxyIntent { .. }
            | Event::VaultBackedUp { .. }
            | Event::Restored { .. } => {}
            Event::VaultCommit {
                kind,
                counter,
                manifest_hash,
                ..
            } => {
                let ok = match (*kind, self.vault) {
                    (journal::VAULT_INIT, None) => *counter == 0,
                    (journal::VAULT_RESTORE, None) => *counter > 0,
                    (
                        journal::VAULT_IMPORT
                        | journal::VAULT_RETIRE
                        | journal::VAULT_TEAM
                        | journal::VAULT_SEAL_MIGRATE
                        | journal::VAULT_SYNC_IMPORT,
                        Some((prev, _)),
                    ) => *counter == prev + 1,
                    _ => false,
                };
                if !ok {
                    return Err(corrupt("vault commit out of order"));
                }
                self.vault = Some((*counter, *manifest_hash));
            }
            Event::PolicyApplied { policy, .. } => {
                let p = Policy::decode(policy).map_err(|_| corrupt("stored policy invalid"))?;
                if Some(p.store_id) != self.store_id {
                    return Err(corrupt("stored policy for another store"));
                }
                if self
                    .policy
                    .as_ref()
                    .is_some_and(|c| p.policy_epoch <= c.policy_epoch)
                {
                    return Err(corrupt("policy epoch did not advance"));
                }
                // Once a team policy governs, only an approved bundle
                // (`TeamApproval`) changes it (ADR 0001).
                if self.policy.as_ref().is_some_and(|c| c.mode == Mode::Team) {
                    return Err(corrupt("plain policy apply after a team policy"));
                }
                self.policy = Some(p);
            }
            Event::SessionPrepared(rec) => {
                if self.sessions.contains_key(&rec.id) || !self.nonces.insert(rec.nonce) {
                    return Err(corrupt("duplicate session or nonce"));
                }
                if rec.digest == [0; 32]
                    || rec.expiry < rec.created
                    || (rec.job_deadline != 0 && rec.expiry > rec.job_deadline)
                {
                    return Err(corrupt("session record out of bounds"));
                }
                self.sessions.insert(
                    rec.id,
                    Session {
                        rec: rec.clone(),
                        status: Status::Prepared,
                        renewed_at: rec.created,
                    },
                );
            }
            Event::SessionRenewed { id, expiry, time } => {
                let s = self
                    .sessions
                    .get_mut(id)
                    .ok_or(corrupt("renewal of unknown session"))?;
                if s.status != Status::Bound {
                    return Err(corrupt("renewal of a session that is not bound"));
                }
                if *expiry <= s.rec.expiry
                    || *time >= s.rec.expiry
                    || *expiry > time.saturating_add(s.rec.window_secs)
                    || (s.rec.job_deadline != 0 && *expiry > s.rec.job_deadline)
                {
                    return Err(corrupt("renewal out of bounds"));
                }
                s.rec.expiry = *expiry;
                s.renewed_at = *time;
            }
            // The renewals a compaction folded (ADR 0024, "Renewals of an open
            // session"). The newest renewal was taken at `time`, so the rule
            // of each renewal holds for it from there: it extends, it is no
            // earlier than the last extension, and it stays inside the window
            // and the job deadline. That each folded renewal came before the
            // expiry of the one before was checked when core wrote it.
            Event::SessionRenewalsFolded { id, expiry, time } => {
                let s = self
                    .sessions
                    .get_mut(id)
                    .ok_or(corrupt("folded renewals of unknown session"))?;
                if s.status != Status::Bound {
                    return Err(corrupt("folded renewals of a session that is not bound"));
                }
                if *expiry <= s.rec.expiry
                    || *time < s.renewed_at
                    || *time >= *expiry
                    || *expiry > time.saturating_add(s.rec.window_secs)
                    || (s.rec.job_deadline != 0 && *expiry > s.rec.job_deadline)
                {
                    return Err(corrupt("folded renewals out of bounds"));
                }
                s.rec.expiry = *expiry;
                s.renewed_at = *time;
            }
            Event::SessionBound { id, .. } => {
                let s = self
                    .sessions
                    .get_mut(id)
                    .ok_or(corrupt("bind of unknown session"))?;
                if s.status != Status::Prepared {
                    return Err(corrupt("bind of non-prepared session"));
                }
                s.status = Status::Bound;
            }
            Event::SessionClosed { id, reason, .. } => {
                let s = self
                    .sessions
                    .get_mut(id)
                    .ok_or(corrupt("close of unknown session"))?;
                s.status = Status::Closed(*reason);
            }
            Event::Denial {
                latch_seq, scope, ..
            } => {
                self.denials.push((*latch_seq, *scope));
                self.confirmed_latch_seq = self.confirmed_latch_seq.max(*latch_seq);
            }
            Event::IncidentBlocksCleared { blocks, .. } => {
                for (seq, scope) in blocks {
                    self.cleared_blocks.insert(*seq);
                    self.denials.retain(|(s, _)| s != seq);
                    // The block ended the session, whether or not its close
                    // was written. A clear revives nothing.
                    if let Scope::Lease(id) = scope {
                        if let Some(s) = self.sessions.get_mut(id) {
                            if !matches!(s.status, Status::Closed(_)) {
                                s.status = Status::Closed(CloseReason::Denied);
                            }
                        }
                    }
                }
            }
            Event::ReconcileConfirmed {
                latch_seq, torn, ..
            } => {
                self.confirmed_latch_seq = self.confirmed_latch_seq.max(*latch_seq);
                self.confirmed_torn = self.confirmed_torn.max(*torn);
            }
        }
        Ok(())
    }
}

fn random16() -> Result<[u8; 16], Refusal> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|_| Refusal::Unavailable)?;
    Ok(b)
}

/// The marker of a journal fault not yet recorded, in the store directory.
const JOURNAL_FAULT_FILE: &str = "journal.fault";

fn journal_refusal(_: JournalError) -> Refusal {
    Refusal::Unavailable
}

/// The store's format version, refused by name when this build cannot read it
/// (ADR 0010, "Store format").
fn require_readable_format(cfg: &Config) -> Result<u64, Refusal> {
    match crate::store_format::read(&cfg.dir) {
        Ok(Some(v)) => Ok(v),
        Ok(None) => {
            eprintln!(
                "ccsd: the {} of the store in {} is not one this build reads (up to {})",
                crate::store_format::FILE,
                cfg.dir.display(),
                crate::store_format::CURRENT
            );
            Err(Refusal::StoreFormatUnsupported)
        }
        Err(_) => Err(Refusal::Unavailable),
    }
}

impl Runtime {
    /// Creates a new store: journal, preallocated latch, first audit epoch.
    /// Fails if either file exists.
    pub fn bootstrap(cfg: Config) -> Result<Runtime, Refusal> {
        Self::bootstrap_with(cfg, 1)
    }

    /// Bootstrap at a given store incarnation. Restore uses incarnation + 1.
    pub(crate) fn bootstrap_with(cfg: Config, incarnation: u64) -> Result<Runtime, Refusal> {
        require_readable_format(&cfg)?;
        let now = (cfg.clock)();
        let mut journal = Journal::create(&cfg.journal_path()).map_err(journal_refusal)?;
        let latch = Latch::create(&cfg.latch_path(), cfg.store_id, incarnation)
            .map_err(|_| Refusal::Unavailable)?;
        crate::store_format::stamp(&cfg.dir).map_err(|_| Refusal::Unavailable)?;
        journal
            .append(
                &Event::Bootstrap {
                    store_id: cfg.store_id,
                    incarnation,
                    time: now,
                },
                None,
            )
            .map_err(journal_refusal)?;
        let signer = AuditSigner::generate().map_err(|_| Refusal::Unavailable)?;
        let head = genesis_hash(&cfg.store_id, incarnation, 1, &[0; 32]);
        journal
            .append(
                &Event::Started {
                    time: now,
                    epoch: 1,
                    audit_key: signer.public_key(),
                    prev_head: [0; 32],
                },
                None,
            )
            .map_err(journal_refusal)?;
        let receipts = cfg
            .receipts
            .as_ref()
            .map(|r| receipt_ops::Receipts::new(r, cfg.store_id, incarnation, 1, now))
            .transpose()?;
        let cfg_store_id = cfg.store_id;
        let first_key = signer.public_key();
        let mut inner = Inner {
            cfg,
            journal,
            key_stores: Vec::new(),
            defer_sync: false,
            latch: Some(latch),
            state: State::Normal,
            incarnation,
            policy: None,
            sessions: HashMap::new(),
            nonces: HashSet::new(),
            denied: HashSet::new(),
            stopped: HashSet::new(),
            cleared_blocks: HashSet::new(),
            high_water: now,
            epoch_log: vec![AuditEpoch {
                store_id: cfg_store_id,
                incarnation,
                epoch: 1,
                audit_key: first_key,
                prev_head: [0; 32],
                records: 0,
                head_hash: [0; 32],
            }],
            audit: AuditState {
                signer,
                epoch: 1,
                seq: 0,
                head,
            },
            seal: None,
            vault: None,
            leases: HashMap::new(),
            journal_fault: false,
            journal_warned: false,
            compact_tried: (0, 0),
            owed: VecDeque::new(),
            reauth_records: 0,
            #[cfg(test)]
            fail_random: false,
            vault_poisoned: false,
            checkpoint_lag: false,
            source_health: HashMap::new(),
            proxy_uses: HashMap::new(),
            incidents: BTreeMap::new(),
            cursors: BTreeMap::new(),
            gaps: Vec::new(),
            frozen_sources: BTreeSet::new(),
            rotations: BTreeMap::new(),
            schedule_last: BTreeMap::new(),
            team: team_ops::TeamState::default(),
            migration: migration::MigState::None,
            fence: None,
            signing_audit: Default::default(),
            receipts,
            sync: Default::default(),
        };
        #[cfg(test)]
        inner.fail_appends_if_asked();
        inner.flush_receipt_events(0)?;
        Ok(Runtime {
            history_cache: Mutex::new(None),
            seal_steps: Mutex::new(()),
            db_push_channels: Mutex::new(HashMap::new()),
            mcp_peers: inner.cfg.mcp_peers.clone(),
            migrate_only: inner.cfg.migrate_only,
            keep_alive: KeepAliveGate::new(&inner.cfg),
            durable: inner.journal.durability(),
            inner: Mutex::new(inner),
        })
    }

    /// Opens an existing store and applies the restart rule of ADR 0010.
    pub fn open(cfg: Config) -> Result<(Runtime, RecoveryReport), Refusal> {
        // Before anything of the store is read: a newer store may hold records
        // this build would misread.
        let format = require_readable_format(&cfg)?;
        let mut replay = Replay::new();
        let mut journal = Journal::open(&cfg.journal_path(), |e, a| replay.apply(e, a))
            .map_err(journal_refusal)?;
        if replay.store_id != Some(cfg.store_id) {
            return Err(Refusal::WrongStore);
        }
        replay.settle_leases();
        replay.settle_rotations();
        let incarnation = replay.incarnation;
        let fence = fence_ops::open_fence(&cfg, incarnation)?;
        let latch = Latch::open(&cfg.latch_path(), cfg.store_id, incarnation)
            .ok()
            .and_then(|l| l.read().ok().map(|c| (l, c)));
        let (latch, contents) = match latch {
            Some((l, c)) => (Some(l), Some(c)),
            None => (None, None),
        };

        let mut denied: HashSet<Scope> = replay.denials.iter().map(|(_, s)| *s).collect();
        let (latch_newer, torn) = match &contents {
            Some(c) => {
                for r in &c.records {
                    // The journal decides what is lifted, never a mark alone:
                    // a journal that lacks a marked clear was rolled back.
                    if !(r.block && replay.cleared_blocks.contains(&r.seq)) {
                        denied.insert(r.scope);
                    }
                }
                if c.torn > 0 {
                    // A torn slot is a present denial of unknown scope.
                    denied.insert(Scope::Store);
                }
                let regressed = replay.confirmed_latch_seq > c.max_seq();
                let newer = c.max_seq() > replay.confirmed_latch_seq
                    || (c.torn as u64) > replay.confirmed_torn
                    || regressed;
                (newer, c.torn as u64)
            }
            None => (false, 0),
        };
        let latch_unreadable = contents.is_none();
        let unclean = !replay.clean;
        #[allow(unused_mut)]
        let mut reconcile = unclean || latch_newer || latch_unreadable;
        #[cfg(test)]
        if cfg.defeat_recovery {
            reconcile = false;
            denied.clear();
        }

        // Verify the vault against the journal before anything is journaled: a
        // store whose vault was rolled back or replaced does not start.
        // An erased shard has no vault to verify (ADR 0019): it finishes the
        // erase a crash interrupted and refuses every call.
        let (seal, vault) = if let migration::MigState::Erased(..) = replay.migration {
            // An incomplete erase is retried by `migrate_erase_receipt`. The
            // store refuses every call meanwhile, so start does not fail.
            let _ = migration::finish_erase(&cfg);
            (None, None)
        } else {
            custody::load_vault(&cfg, replay.vault, incarnation)?
        };

        let pending = signing_key_ops::read_pending(&cfg.dir)?;
        let now = (cfg.clock)().max(replay.high_water);
        let signer = AuditSigner::generate().map_err(|_| Refusal::Unavailable)?;
        let epoch = replay.audit_epoch + 1;
        // Before the first record this build appends.
        if format < crate::store_format::CURRENT {
            crate::store_format::stamp(&cfg.dir).map_err(|_| Refusal::Unavailable)?;
        }
        // Starting must be journaled: a start that is not recorded would let a
        // later crash look like a clean shutdown.
        journal
            .append(
                &Event::Started {
                    time: now,
                    epoch,
                    audit_key: signer.public_key(),
                    prev_head: replay.audit_head,
                },
                None,
            )
            .map_err(journal_refusal)?;
        let has_checkpoint = cfg.checkpoint.is_some();
        let head = genesis_hash(&cfg.store_id, incarnation, epoch, &replay.audit_head);
        let receipts = cfg
            .receipts
            .as_ref()
            .map(|r| receipt_ops::Receipts::new(r, cfg.store_id, incarnation, epoch, now))
            .transpose()?;

        let summaries = std::mem::take(&mut replay.summaries);
        let mut epoch_log = std::mem::take(&mut replay.epochs);
        epoch_log.push(AuditEpoch {
            store_id: cfg.store_id,
            incarnation,
            epoch,
            audit_key: signer.public_key(),
            prev_head: replay.audit_head,
            records: 0,
            head_hash: [0; 32],
        });
        let mut inner = Inner {
            cfg,
            journal,
            key_stores: Vec::new(),
            defer_sync: false,
            latch,
            state: if reconcile {
                State::ReconcileRequired
            } else {
                State::Normal
            },
            incarnation,
            policy: replay.policy,
            sessions: replay.sessions,
            nonces: replay.nonces,
            denied,
            stopped: HashSet::new(),
            cleared_blocks: replay.cleared_blocks,
            high_water: now,
            epoch_log,
            audit: AuditState {
                signer,
                epoch,
                seq: 0,
                head,
            },
            seal,
            vault,
            leases: replay.leases,
            journal_fault: false,
            journal_warned: false,
            compact_tried: (0, 0),
            owed: VecDeque::new(),
            reauth_records: 0,
            #[cfg(test)]
            fail_random: false,
            vault_poisoned: false,
            checkpoint_lag: has_checkpoint,
            source_health: HashMap::new(),
            proxy_uses: HashMap::new(),
            incidents: replay.incidents,
            cursors: replay.cursors,
            gaps: replay.gaps,
            frozen_sources: replay.frozen_sources,
            rotations: replay.rotations,
            schedule_last: BTreeMap::new(),
            team: replay.team,
            migration: replay.migration,
            receipts,
            fence,
            signing_audit: Default::default(),
            sync: Default::default(),
        };
        #[cfg(test)]
        inner.fail_appends_if_asked();
        inner.flush_receipt_events(0)?;
        // A clear the journal holds and the latch does not mark, from a crash
        // between the two or an older build, is marked now, so that a restore
        // from this latch honours it.
        if let Some(l) = &inner.latch {
            if l.mark_cleared(&inner.cleared_blocks).is_err() {
                inner.state = State::Stopped;
            }
        }
        // The counts a refused clean stop kept get their summary records now.
        // One that cannot be written stays kept, for a later try.
        inner.load_pending_refusals(pending, &summaries);
        let _ = inner.flush_refusal_summaries();
        // The earlier life failed to write or fsync its journal and could not
        // record that. Recorded before anything is answered.
        if inner.journal_fault_marker().exists() {
            inner.audit_journal_fault()?;
        }
        // The earlier life may have ended before it recorded a step that
        // `fence.log` holds. Recorded before anything is answered.
        inner.record_logged_fence_steps(std::mem::take(&mut replay.fence_records))?;
        // A sync commit whose per-path records a crash cut off gets them now.
        inner.write_owed_sync_entries(replay.sync_owed.take())?;
        let mut invalidated = Vec::new();
        if reconcile {
            let ids: Vec<[u8; 16]> = inner
                .sessions
                .iter()
                .filter(|(_, s)| !matches!(s.status, Status::Closed(_)))
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                inner.close_session(&id, CloseReason::Invalidated, 0)?;
                invalidated.push(id);
            }
        }
        let report = RecoveryReport {
            state: inner.state,
            unclean_shutdown: unclean,
            latch_newer_than_journal: latch_newer,
            latch_unreadable,
            torn_latch_slots: torn,
            torn_journal_bytes: inner.journal.torn_tail,
            invalidated,
        };
        Ok((
            Runtime {
                history_cache: Mutex::new(None),
                seal_steps: Mutex::new(()),
                db_push_channels: Mutex::new(HashMap::new()),
                mcp_peers: inner.cfg.mcp_peers.clone(),
                migrate_only: inner.cfg.migrate_only,
                keep_alive: KeepAliveGate::new(&inner.cfg),
                durable: inner.journal.durability(),
                inner: Mutex::new(inner),
            },
            report,
        ))
    }

    /// The state lock, with every record written so far durable, so the
    /// caller sees no state that is not. A failed fsync stops the runtime.
    /// Refused while a journal fault is not recorded.
    fn guard(&self) -> Result<MutexGuard<'_, Inner>, Refusal> {
        let mut g = self.lock_state()?;
        g.settle();
        g.require_journal()?;
        Ok(g)
    }

    /// [`Runtime::guard`] for a denial, which stays possible under a journal
    /// fault: it takes effect in memory and in the latch (ADR 0010). It records
    /// the fault first when the journal writes again.
    fn guard_for_denial(&self) -> Result<MutexGuard<'_, Inner>, Refusal> {
        let mut g = self.lock_state()?;
        g.settle();
        let _ = g.require_journal();
        Ok(g)
    }

    /// The state lock alone. Only [`Runtime::deferred`] and calls that change
    /// and answer nothing durable take it without [`Runtime::guard`].
    fn lock_state(&self) -> Result<MutexGuard<'_, Inner>, Refusal> {
        self.inner.lock().map_err(|_| Refusal::Unavailable)
    }

    /// The state lock for a keep-alive call, ahead of new connections. Its
    /// turn in the [`KeepAliveGate`] ends once it holds the lock, so its fsync
    /// wait after the lock holds back no new connection.
    fn lock_for_keep_alive(&self) -> Result<MutexGuard<'_, Inner>, Refusal> {
        let _turn = self.keep_alive_turn();
        self.lock_state()
    }

    /// Runs a group-commit call: `f` under the state lock with its journal
    /// records written but not fsynced, then, with the lock let go, a wait
    /// until every record written by then is durable, the records `f` saw among
    /// them. Its answer, a grant or a refusal, is returned only after that.
    /// Callers that wait at the same time share one fsync. A failed fsync stops the
    /// runtime and the call is `JournalFault`, as is a call whose own record
    /// could not be written.
    fn deferred<T>(
        &self,
        g: MutexGuard<'_, Inner>,
        f: impl FnOnce(&mut Inner) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        self.deferred_phased(g, f).0
    }

    /// [`Runtime::deferred`] with the time `f` took under the lock and the
    /// time the fsync wait took after it.
    fn deferred_phased<T>(
        &self,
        g: MutexGuard<'_, Inner>,
        f: impl FnOnce(&mut Inner) -> Result<T, Refusal>,
    ) -> (Result<T, Refusal>, std::time::Duration, std::time::Duration) {
        use std::time::Instant;
        let mut g = g;
        let checks_at = Instant::now();
        if let Err(r) = g.require_journal() {
            return (Err(r), checks_at.elapsed(), std::time::Duration::ZERO);
        }
        #[cfg(test)]
        if g.cfg.defeat_group_commit {
            g.settle();
            let out = f(&mut g);
            return (out, checks_at.elapsed(), std::time::Duration::ZERO);
        }
        g.defer_sync = true;
        let mut out = f(&mut g);
        g.defer_sync = false;
        if let Err(r) = g.unfaulted() {
            out = Err(r);
        }
        let checks = checks_at.elapsed();
        let end = g.journal.written();
        #[cfg(test)]
        if g.cfg.defeat_durable_ack {
            return (out, checks, std::time::Duration::ZERO);
        }
        drop(g);
        let sync_at = Instant::now();
        #[cfg(feature = "test-journal-group-hooks")]
        if self.durable.ack_first() {
            // Defeat run: the answer goes out while the group still fsyncs.
            let durable = Arc::clone(&self.durable);
            std::thread::spawn(move || {
                let _ = durable.wait_group(end);
            });
            return (out, checks, std::time::Duration::ZERO);
        }
        if self.durable.wait_group(end).is_err() {
            if let Ok(mut g) = self.lock_state() {
                g.settle();
            }
            return (Err(Refusal::JournalFault), checks, sync_at.elapsed());
        }
        (out, checks, sync_at.elapsed())
    }

    /// Marks a keep-alive call as waiting, until the turn drops. See
    /// [`KeepAliveGate`].
    fn keep_alive_turn(&self) -> KeepAliveTurn<'_> {
        *self
            .keep_alive
            .waiting
            .lock()
            .unwrap_or_else(|p| p.into_inner()) += 1;
        KeepAliveTurn(&self.keep_alive)
    }

    /// The state lock for a call that grants new access. It never goes ahead
    /// of a keep-alive call: it waits while one waits, and when it gets the
    /// lock while one has queued meanwhile, it lets the lock go again. After
    /// [`NEW_ACCESS_WAIT_SECS`] of that it is refused as `Unavailable`, as the
    /// broker's own call to core has timed out by then. Barging in after a
    /// deadline instead let a burst of new connections age a reauthorization
    /// past its liveness bound.
    fn guard_after_keep_alive(&self) -> Result<MutexGuard<'_, Inner>, Refusal> {
        #[cfg(test)]
        if self.keep_alive.off {
            return self.lock_state();
        }
        let gate = &self.keep_alive;
        let until =
            std::time::Instant::now() + std::time::Duration::from_secs(NEW_ACCESS_WAIT_SECS);
        loop {
            {
                let mut n = gate.waiting.lock().unwrap_or_else(|p| p.into_inner());
                while *n > 0 {
                    let left = until.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return Err(Refusal::Unavailable);
                    }
                    n = gate
                        .idle
                        .wait_timeout(n, left)
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                }
            }
            let g = self.lock_state()?;
            if gate.waiting() == 0 {
                return Ok(g);
            }
            drop(g);
        }
    }

    /// Test-only: holds the state lock while `held` runs, as a call whose
    /// journal write stalls on a loaded host does. `held` must not call back
    /// into this runtime.
    #[cfg(feature = "test-hold-state-lock")]
    pub fn hold_state_lock<T>(&self, held: impl FnOnce() -> T) -> T {
        let _g = self.inner.lock().expect("the state lock");
        held()
    }

    /// Test-only: the delay each journal append waits, as a slow disk's.
    #[cfg(test)]
    pub(crate) fn journal_append_delay(&self) -> Arc<std::sync::atomic::AtomicU64> {
        Arc::clone(&self.inner.lock().unwrap().journal.append_delay_ms)
    }

    /// Test-only: the delay each journal fsync waits, as a slow disk's.
    #[cfg(test)]
    pub(crate) fn journal_sync_delay(&self) -> Arc<std::sync::atomic::AtomicU64> {
        Arc::clone(&self.durable.sync_delay_ms)
    }

    /// Test-only: makes every journal write fail.
    #[cfg(test)]
    pub(crate) fn journal_fail_appends(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.inner.lock().unwrap().journal.fail_appends)
    }

    /// Test-only: `n` more journal writes succeed, then every one fails.
    #[cfg(test)]
    pub(crate) fn journal_appends_left(&self, n: u64) {
        let g = self.inner.lock().unwrap();
        g.journal
            .appends_left
            .store(n, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test-only: the random source of the audit record IDs fails.
    #[cfg(test)]
    pub(crate) fn fail_random(&self, on: bool) {
        self.inner.lock().unwrap().fail_random = on;
    }

    /// Test-only: makes every journal fsync fail.
    #[cfg(test)]
    pub(crate) fn journal_fail_syncs(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.durable.fail_syncs)
    }

    /// Test-only: a crash that loses every journal byte not fsynced, as a
    /// power loss may. The runtime is dropped without the clean-shutdown
    /// marker and the journal is cut back to its durable end.
    #[cfg(test)]
    pub(crate) fn crash_losing_unsynced(self) {
        let durable = self.durable.durable();
        let path = self.inner.lock().unwrap().cfg.journal_path();
        drop(self);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_len(durable))
            .unwrap();
    }

    /// Whether this runtime runs with keep-alive priority turned off, the
    /// defeat run of [`KeepAliveGate`].
    #[cfg(test)]
    pub(crate) fn keep_alive_priority_off(&self) -> bool {
        self.keep_alive.off
    }

    /// The authority state. Answered under a journal fault too: it grants
    /// nothing and says whether a failed fsync stopped the runtime.
    pub fn state(&self) -> Result<State, Refusal> {
        let mut g = self.lock_state()?;
        g.settle();
        Ok(g.state)
    }

    /// Refuses while a journal failure is not recorded. The daemon asks it
    /// before a call that never otherwise reaches the runtime, such as a
    /// workload key's.
    pub fn require_recorded(&self) -> Result<(), Refusal> {
        self.guard().map(|_| ())
    }

    pub fn audit_public_key(&self) -> Result<[u8; 65], Refusal> {
        Ok(self.guard()?.audit.signer.public_key())
    }

    /// Applies a canonical policy. Requires a development administrator.
    pub fn apply_policy(&self, uid: u32, bytes: &[u8]) -> Result<u64, Refusal> {
        let mut g = self.guard()?;
        if !g.cfg.admins.contains(&uid) {
            // A workload that asks for a policy change is refused and audited under its own UID
            // (ADR 0035, item 14).
            return g.refuse(
                uid,
                AuditAction::PolicyApply,
                [0; 16],
                Refusal::Unauthorized,
            );
        }
        g.require_normal()?;
        let now = g.now()?;
        let new = Policy::decode(bytes).map_err(Refusal::BadPolicy)?;
        if new.store_id != g.cfg.store_id {
            return Err(Refusal::WrongStore);
        }
        // A team policy, or any change once a team policy governs, is a
        // bundle of M approvers (`approval_execute`), never this call.
        if new.mode == Mode::Team || g.policy.as_ref().is_some_and(|p| p.mode == Mode::Team) {
            return Err(Refusal::QuorumRequired);
        }
        if let Some(cur) = &g.policy {
            if new.policy_epoch <= cur.policy_epoch || new.roster_epoch < cur.roster_epoch {
                return Err(Refusal::PolicyRegression);
            }
        } else if new.policy_epoch == 0 {
            return Err(Refusal::PolicyRegression);
        }
        let epoch = new.policy_epoch;
        let meta = Meta::new(
            uid,
            AuditAction::PolicyApply,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED,
        );
        g.commit(
            Event::PolicyApplied {
                time: now,
                policy: new.encode(),
            },
            Some(meta),
        )?;
        g.policy = Some(new);
        Ok(epoch)
    }

    /// Step 2 of the activation protocol: durably create an inactive session.
    pub fn prepare_session(
        &self,
        uid: u32,
        ids: SessionIds,
        mut request: policy::Request,
    ) -> Result<[u8; 16], Refusal> {
        let g = self.lock_state()?;
        self.deferred(g, |g| {
            g.require_normal()?;
            if let Err(r) = g.audit_gate() {
                return g.refuse(uid, AuditAction::SessionPrepare, [0; 16], r);
            }
            let now = g.now()?;
            // The authenticated UID is the principal. The body never chooses it.
            request.uid = uid;
            let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
            let id = random16()?;
            if g.is_denied(&Scope::Principal(uid)) || g.is_denied(&Scope::Store) {
                return g.refuse(uid, AuditAction::SessionPrepare, [0; 16], Refusal::Denied);
            }
            let Some(policy) = g.policy.as_ref() else {
                return g.refuse(uid, AuditAction::SessionPrepare, [0; 16], Refusal::NoPolicy);
            };
            if let Err(d) = policy.evaluate(&request) {
                return g.refuse(
                    uid,
                    AuditAction::SessionPrepare,
                    [0; 16],
                    Refusal::Policy(d),
                );
            }
            if request.local_lifetime_secs > SESSION_MAX_LIFETIME_SECS {
                let r = Refusal::Policy(Denial::LocalLifetime);
                return g.refuse(uid, AuditAction::SessionPrepare, [0; 16], r);
            }
            if ids.digest == [0; 32] {
                let r = Refusal::BindingMismatch;
                return g.refuse(uid, AuditAction::SessionPrepare, [0; 16], r);
            }
            if ids.job_deadline.is_some_and(|d| d <= now) {
                return g.refuse(uid, AuditAction::SessionPrepare, [0; 16], Refusal::Expired);
            }
            if g.nonces.contains(&ids.nonce) || g.sessions.contains_key(&id) {
                return g.refuse(uid, AuditAction::SessionPrepare, [0; 16], Refusal::Replay);
            }
            if g.sessions.len() >= MAX_SESSIONS {
                return Err(Refusal::Unavailable);
            }
            let rec = SessionRecord {
                id,
                uid,
                service_id: ids.service_id,
                incarnation_id: ids.incarnation_id,
                nonce: ids.nonce,
                policy_epoch: epoch,
                created: now,
                expiry: ids
                    .job_deadline
                    .unwrap_or(u64::MAX)
                    .min(now + request.local_lifetime_secs),
                provider_credential: false,
                digest: ids.digest,
                job_deadline: ids.job_deadline.unwrap_or(0),
                window_secs: request.local_lifetime_secs,
            };
            let meta = Meta::new(uid, AuditAction::SessionPrepare, id, epoch, OUTCOME_ALLOWED);
            g.commit(Event::SessionPrepared(rec.clone()), Some(meta))?;
            g.nonces.insert(rec.nonce);
            g.sessions.insert(
                id,
                Session {
                    renewed_at: rec.created,
                    rec,
                    status: Status::Prepared,
                },
            );
            Ok(id)
        })
    }

    /// Step 5: bind the session to the observed incarnation. Single use.
    pub fn bind_session(&self, uid: u32, id: [u8; 16], ev: Evidence) -> Result<(), Refusal> {
        self.bind_prepared(uid, id, ev, false)
    }

    /// [`Runtime::bind_session`]. With `core_observed`, core itself is the
    /// observer (an administrator's bind, `operator_ops.rs`), so the evidence
    /// is observed at the time of this check, under the lock: core's own
    /// observation is never stale by the time the prepare record and the state
    /// lock took on a loaded host.
    pub(crate) fn bind_prepared(
        &self,
        uid: u32,
        id: [u8; 16],
        mut ev: Evidence,
        core_observed: bool,
    ) -> Result<(), Refusal> {
        let g = self.lock_state()?;
        self.deferred(g, |g| {
            if let Err(r) = g.audit_gate() {
                return g.refuse(uid, AuditAction::SessionBind, id, r);
            }
            let now = g.check_session(uid, &id, AuditAction::SessionBind)?;
            if core_observed {
                ev.observed_at = now;
            }
            let s = &g.sessions[&id];
            let fail = if s.status != Status::Prepared {
                Some(Refusal::Replay)
            } else if ev.nonce != s.rec.nonce || ev.incarnation_id != s.rec.incarnation_id {
                Some(Refusal::IncarnationMismatch)
            } else if ev.service_id != s.rec.service_id || ev.digest != s.rec.digest {
                Some(Refusal::BindingMismatch)
            } else if !fresh(now, ev.observed_at) {
                Some(Refusal::StaleLiveness)
            } else {
                // Activation is what a required monitored source gates: a session
                // that is not bound grants nothing, and one that is bound is the
                // credentialed work ADR 0006 refuses to start while monitoring is
                // lost.
                g.source_gate(now).err()
            };
            if let Some(r) = fail {
                return g.refuse(uid, AuditAction::SessionBind, id, r);
            }
            let epoch = s.rec.policy_epoch;
            let meta = Meta::new(uid, AuditAction::SessionBind, id, epoch, OUTCOME_ALLOWED);
            g.commit(Event::SessionBound { id, time: now }, Some(meta))?;
            g.sessions.get_mut(&id).expect("checked").status = Status::Bound;
            Ok(())
        })
    }

    /// Authorizes one use of a bound session. The audit record is durable
    /// before this returns `Ok`.
    pub fn authorize_use(
        &self,
        uid: u32,
        id: [u8; 16],
        live: Liveness,
    ) -> Result<Authorization, Refusal> {
        let g = self.lock_state()?;
        self.deferred(g, |g| {
            if let Err(r) = g.audit_gate() {
                return g.refuse(uid, AuditAction::SessionUse, id, r);
            }
            let now = g.check_session(uid, &id, AuditAction::SessionUse)?;
            let s = &g.sessions[&id];
            let fail = if s.status != Status::Bound {
                Some(Refusal::Replay)
            } else if live.incarnation_id != s.rec.incarnation_id {
                Some(Refusal::IncarnationMismatch)
            } else if !fresh(now, live.observed_at) {
                Some(Refusal::StaleLiveness)
            } else {
                // Ongoing credential authorization stops with monitoring, too.
                g.source_gate(now).err()
            };
            if let Some(r) = fail {
                return g.refuse(uid, AuditAction::SessionUse, id, r);
            }
            let out = Authorization {
                session_id: id,
                expires_at: s.rec.expiry,
                policy_epoch: s.rec.policy_epoch,
            };
            let meta = Meta::new(
                uid,
                AuditAction::SessionUse,
                id,
                out.policy_epoch,
                OUTCOME_ALLOWED,
            );
            g.commit(Event::AuditOnly { time: now }, Some(meta))?;
            Ok(out)
        })
    }

    /// Extends a bound session's local deadline (chapter 7 "Liveness, expiry,
    /// and denial"). Every check of a use applies, and in addition:
    ///
    /// * the session is bound (an inactive session is never extended, so
    ///   waiting to bind cannot be stretched past its first window),
    /// * the caller shows a fresh observation of the same incarnation,
    ///   service and digest,
    /// * at least [`RENEW_MIN_INTERVAL_SECS`] passed since the last extension,
    /// * the new deadline is `now` plus the policy window, never past the job
    ///   deadline, and never earlier than the current one.
    ///
    /// An expired, denied, invalidated or stale-policy session is refused, and
    /// its expiry is journaled on the way, so repeating the call, a restart or
    /// a clock set back cannot revive it. A denial answers `Denied`. A session
    /// an unclean restart invalidated, with no denial, answers
    /// `UnknownSession` (ADR 0035, item 11).
    pub fn renew_session(
        &self,
        uid: u32,
        id: [u8; 16],
        seen: Presence,
    ) -> Result<Renewal, Refusal> {
        let g = self.lock_for_keep_alive()?;
        self.deferred(g, |g| g.renew_session(uid, uid, id, seen))
    }

    /// Renews a session whose principal is `owner_uid` on behalf of the
    /// administrator `operator_uid` (ccsd ADR 0035, item 14). The session is
    /// still the owner's: it is not the administrator's, and core checks it
    /// as the owner's (`UnknownSession` for another UID's session, the
    /// binding, the freshness and the window as for the owner's own
    /// renewal). Any peer that is not an administrator is refused
    /// `Unauthorized` and the refusal is audited under that peer's UID.
    pub fn operator_renew_session(
        &self,
        operator_uid: u32,
        owner_uid: u32,
        id: [u8; 16],
        seen: Presence,
    ) -> Result<Renewal, Refusal> {
        let g = self.lock_for_keep_alive()?;
        self.deferred(g, |g| {
            #[cfg(any(test, feature = "test-defeat-operator-admin"))]
            let defeat = g.cfg.defeat_operator_admin;
            #[cfg(not(any(test, feature = "test-defeat-operator-admin")))]
            let defeat = false;
            if !defeat && !g.cfg.admins.contains(&operator_uid) {
                return g.refuse(
                    operator_uid,
                    AuditAction::SessionRenew,
                    id,
                    Refusal::Unauthorized,
                );
            }
            g.renew_session(operator_uid, owner_uid, id, seen)
        })
    }
}

impl Inner {
    fn renew_session(
        &mut self,
        actor: u32,
        uid: u32,
        id: [u8; 16],
        seen: Presence,
    ) -> Result<Renewal, Refusal> {
        let g = self;
        // No renewal while retention is lost (ADR 0032).
        if let Err(r) = g.audit_gate() {
            return g.refuse(actor, AuditAction::SessionRenew, id, r);
        }
        #[cfg(test)]
        let weak = g.cfg.defeat_renewal;
        #[cfg(not(test))]
        let weak = false;
        let now = if weak {
            g.now()?
        } else if g.ended_by_restart(uid, &id) {
            return g.refuse(
                actor,
                AuditAction::SessionRenew,
                id,
                Refusal::UnknownSession,
            );
        } else {
            g.check_session_for(actor, uid, &id, AuditAction::SessionRenew)?
        };
        let s = &g.sessions[&id];
        let window_end = now.saturating_add(s.rec.window_secs);
        let new_expiry = match s.rec.job_deadline {
            0 => window_end,
            d => window_end.min(d),
        };
        let fail = if weak {
            None
        } else if s.status != Status::Bound {
            Some(Refusal::NotRenewable)
        } else if seen.incarnation_id != s.rec.incarnation_id {
            Some(Refusal::IncarnationMismatch)
        } else if seen.service_id != s.rec.service_id || seen.digest != s.rec.digest {
            Some(Refusal::BindingMismatch)
        } else if !fresh(now, seen.observed_at) {
            Some(Refusal::StaleLiveness)
        } else if now < s.renewed_at.saturating_add(RENEW_MIN_INTERVAL_SECS) {
            Some(Refusal::RenewTooEarly)
        } else if new_expiry <= s.rec.expiry {
            Some(Refusal::NotRenewable)
        } else {
            None
        };
        if let Some(r) = fail {
            return g.refuse(actor, AuditAction::SessionRenew, id, r);
        }
        let epoch = s.rec.policy_epoch;
        let meta = Meta::new(actor, AuditAction::SessionRenew, id, epoch, OUTCOME_ALLOWED);
        g.commit(
            Event::SessionRenewed {
                id,
                expiry: new_expiry,
                time: now,
            },
            Some(meta),
        )?;
        let s = g.sessions.get_mut(&id).expect("checked");
        s.rec.expiry = new_expiry;
        s.renewed_at = now;
        if weak {
            s.status = Status::Bound;
        }
        Ok(Renewal {
            session_id: id,
            expires_at: new_expiry,
        })
    }
}

impl Runtime {
    /// Journals the expiry of every session past its deadline, so expiry is
    /// persisted and not only derived from the clock. Reads the clock no
    /// earlier than the journal, so a clock set back expires nothing less.
    /// Returns the sessions it closed.
    pub fn expire_due(&self) -> Result<Vec<[u8; 16]>, Refusal> {
        let mut g = self.guard()?;
        let now = (g.cfg.clock)().max(g.high_water);
        let mut due: Vec<[u8; 16]> = g
            .sessions
            .iter()
            .filter(|(_, s)| !matches!(s.status, Status::Closed(_)) && now >= s.rec.expiry)
            .map(|(id, _)| *id)
            .collect();
        due.sort();
        for id in &due {
            g.close_session(id, CloseReason::Expired, 0)?;
        }
        Ok(due)
    }

    /// Local state and provider state of one of the caller's sessions. The two
    /// are reported apart: a local expiry or denial says nothing about the
    /// provider, which is `Confirmed` only on a broker's confirmed revocation.
    pub fn session_view(&self, uid: u32, id: [u8; 16]) -> Result<SessionView, Refusal> {
        let g = self.guard()?;
        let s = match g.sessions.get(&id) {
            Some(s) if s.rec.uid == uid => s,
            _ => return Err(Refusal::UnknownSession),
        };
        let now = g.revoke_now();
        let denied = g.denies_session(uid, &id);
        let local = match s.status {
            Status::Closed(CloseReason::Denied) => LocalState::Denied,
            Status::Closed(CloseReason::Invalidated) => LocalState::Invalidated,
            _ if denied => LocalState::Denied,
            Status::Closed(CloseReason::Expired) => LocalState::Expired,
            _ if now >= s.rec.expiry => LocalState::Expired,
            Status::Prepared => LocalState::Inactive,
            Status::Bound => LocalState::Active,
        };
        Ok(SessionView {
            session_id: id,
            local,
            local_expires_at: s.rec.expiry,
            renewed_at: s.renewed_at,
            stale_policy: g.policy.as_ref().map(|p| p.policy_epoch) != Some(s.rec.policy_epoch),
            policy_epoch: s.rec.policy_epoch,
            provider: g.provider_status(&id, now),
        })
    }

    /// Stops honoring `scope` in memory at once. Nothing is promised durable.
    pub fn emergency_stop(&self, uid: u32, scope: Scope) -> Result<(), Refusal> {
        let mut g = self.guard_for_denial()?;
        if !g.cfg.responders.contains(&uid) {
            return Err(g.denial_refusal(Refusal::Unauthorized));
        }
        g.denied.insert(scope);
        g.stopped.insert(scope);
        Ok(())
    }

    /// A denial: in memory first, then latched, then journaled. See [`DenialAck`].
    ///
    /// Authority is a listed responder, and only a listed responder (owner
    /// decision of 25 October 2026). The monitor-triggered denial of ADR 0006
    /// does not come through here: it is bound to the lease an attributable
    /// incident names, in [`Runtime::record_incidents`].
    pub fn deny(&self, uid: u32, scope: Scope) -> Result<DenialAck, Refusal> {
        let mut g = self.guard_for_denial()?;
        if !g.cfg.responders.contains(&uid) {
            return Err(g.denial_refusal(Refusal::Unauthorized));
        }
        Ok(g.deny_scope(uid, scope))
    }

    /// Leaves `ReconcileRequired`. It confirms the denials found. It revives
    /// no session and lifts no denial. Only a listed responder may, and only
    /// while a reconcile is pending: otherwise the refusal is
    /// `State(state)`. Both the confirm and a refusal are audited.
    pub fn confirm_reconcile(&self, uid: u32) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        let checked = (|| {
            if !g.cfg.responders.contains(&uid) {
                return Err(Refusal::Unauthorized);
            }
            if g.state != State::ReconcileRequired {
                return Err(Refusal::State(g.state));
            }
            g.latch
                .as_ref()
                .and_then(|l| l.read().ok())
                .ok_or(Refusal::Unavailable)
        })();
        let contents = match checked {
            Ok(c) => c,
            Err(r) => return g.refuse(uid, AuditAction::ReconcileConfirm, [0; 16], r),
        };
        let now = (g.cfg.clock)().max(g.high_water);
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::ReconcileConfirm,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED,
        );
        g.commit(
            Event::ReconcileConfirmed {
                time: now,
                uid,
                latch_seq: contents.max_seq(),
                torn: contents.torn as u64,
            },
            Some(meta),
        )?;
        g.state = State::Normal;
        Ok(())
    }

    /// Local denial status of every closed-by-denial or invalidated session.
    /// Provider status is never `Confirmed`: nothing here observes a provider.
    pub fn denial_report(&self) -> Result<Vec<DenialStatus>, Refusal> {
        let g = self.guard()?;
        let now = g.revoke_now();
        let mut out: Vec<DenialStatus> = g
            .sessions
            .iter()
            .filter_map(|(id, s)| match s.status {
                Status::Closed(r) if r != CloseReason::Expired => Some(DenialStatus {
                    session_id: *id,
                    reason: r,
                    provider: if s.rec.provider_credential {
                        ProviderStatus::Pending
                    } else {
                        g.provider_status(id, now)
                    },
                }),
                _ => None,
            })
            .collect();
        out.sort_by_key(|d| d.session_id);
        Ok(out)
    }

    /// Writes the clean-shutdown marker and releases the journal. Refused
    /// unless the runtime is `Normal`, so a pending reconcile is never
    /// forgotten, and while a signing refusal summary cannot be written. A
    /// refusal keeps the pending refusal counts for the next start and hands
    /// the runtime back.
    pub fn shutdown_clean(self) -> Result<(), Box<ShutdownRefused>> {
        let outcome = (|| {
            let mut g = self.guard()?;
            g.require_normal()?;
            let summaries = g.flush_refusal_summaries();
            g.unfaulted()?;
            // A count only the memory holds would be lost with the process.
            summaries.map_err(|_| Refusal::SigningSummaryUnwritten)?;
            let now = (g.cfg.clock)().max(g.high_water);
            g.append_unsigned(&Event::CleanShutdown { time: now })
        })();
        outcome.map_err(|why| {
            self.keep_pending_refusals();
            Box::new(ShutdownRefused { runtime: self, why })
        })
    }

    /// Writes the signing refusal counts that have no summary record yet to
    /// the store directory, where the next start finds them (ADR 0040). It
    /// needs neither the journal nor the random source. A process that ends
    /// without a clean stop calls it. A failure is logged.
    pub fn keep_pending_refusals(&self) {
        if let Ok(mut g) = self.lock_state() {
            g.keep_pending_refusals();
        }
    }

    /// Verifies the complete audit trail in the journal file: every signature,
    /// every hash link, every epoch genesis. Returns the record count.
    pub fn verify_audit(&self) -> Result<u64, Refusal> {
        let path = self.guard()?.cfg.journal_path();
        verify_audit_trail(&path).map_err(|_| Refusal::Unavailable)
    }
}

fn fresh(now: u64, observed: u64) -> bool {
    observed <= now && now - observed <= LIVENESS_MAX_AGE_SECS
}

fn scope_covers(scope: &Scope, id: &[u8; 16], uid: u32) -> bool {
    match scope {
        Scope::Lease(l) | Scope::Session(l) => l == id,
        Scope::Principal(p) => *p == uid,
        Scope::Store => true,
        // A source block gates new use ([`Inner::source_gate`]), mandatory or
        // not, and ends no session, as a freeze does.
        Scope::Source(_) => false,
    }
}

#[derive(Clone)]
struct Meta {
    uid: u32,
    action: AuditAction,
    session_id: [u8; 16],
    policy_epoch: u64,
    outcome: u16,
    detail: [u8; 32],
}

impl Meta {
    fn new(
        uid: u32,
        action: AuditAction,
        session_id: [u8; 16],
        policy_epoch: u64,
        outcome: u16,
    ) -> Meta {
        Meta {
            uid,
            action,
            session_id,
            policy_epoch,
            outcome,
            detail: [0; 32],
        }
    }

    fn with_detail(mut self, detail: [u8; 32]) -> Meta {
        self.detail = detail;
        self
    }
}

pub(crate) fn refusal_code(r: &Refusal) -> u16 {
    OUTCOME_DENIED_BASE
        + match r {
            Refusal::Policy(d) => 10 + *d as u16,
            Refusal::NoPolicy => 1,
            Refusal::Denied => 2,
            Refusal::Expired => 3,
            Refusal::Replay => 4,
            Refusal::StaleEpoch => 5,
            Refusal::StaleLiveness => 6,
            Refusal::IncarnationMismatch => 7,
            Refusal::BindingMismatch => 8,
            Refusal::RenewTooEarly => 9,
            Refusal::NotRenewable => 20,
            Refusal::Vault(VaultFault::Seal(crate::seal::SealError::ServiceNotAuthenticated)) => 42,
            Refusal::Vault(_) => 40,
            Refusal::Unauthorized => 41,
            Refusal::Provider(f) => 50 + *f as u16,
            Refusal::Rotation(f) => 100 + *f as u16,
            Refusal::SourcePaused => 69,
            Refusal::SourceFrozen => 80,
            Refusal::Monitor(f) => 81 + *f as u16,
            Refusal::AppJwt(f) => 90 + *f as u16,
            Refusal::Approval(f) => 120 + *f as u16,
            Refusal::Schedule(f) => 140 + *f as u16,
            Refusal::Fence(f) => 160 + f.index(),
            Refusal::Proxy(f) => 70 + *f as u16,
            Refusal::AuditDeadline => 22,
            Refusal::JournalFault => code_map::JOURNAL_FAULT,
            Refusal::NoIncidentBlock => code_map::NO_INCIDENT_BLOCK,
            Refusal::SigningKey(_) => 150,
            Refusal::Sync(f) => 180 + *f as u16,
            _ => 0,
        }
}

impl Inner {
    #[cfg(test)]
    fn fail_appends_if_asked(&self) {
        if self.cfg.fail_appends_after_start {
            self.journal
                .fail_appends
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The ID of a new audit record, from the random source.
    fn event_id(&self) -> Result<[u8; 16], Refusal> {
        #[cfg(test)]
        if self.fail_random {
            return Err(Refusal::Unavailable);
        }
        // Test-only: the file `CCSD_TEST_FAIL_RANDOM` names fails the random
        // source for as long as it exists.
        #[cfg(feature = "test-fail-random")]
        if std::env::var_os("CCSD_TEST_FAIL_RANDOM")
            .is_some_and(|p| std::path::Path::new(&p).exists())
        {
            return Err(Refusal::Unavailable);
        }
        random16()
    }

    /// Makes every record written so far durable. After a failed fsync the
    /// state holds records that may not be, so the runtime stops: nothing is
    /// granted, and the clean-shutdown marker is refused, so the restart
    /// reconciles (ADR 0010).
    fn settle(&mut self) {
        let durable = self.journal.durability();
        if durable.all_durable() {
            return;
        }
        if durable.wait(self.journal.written()).is_err() {
            self.state = State::Stopped;
            self.fail_closed();
        }
    }

    /// Left in the store directory while a journal fault is not recorded, so
    /// that the next start records it.
    fn journal_fault_marker(&self) -> PathBuf {
        self.cfg.dir.join(JOURNAL_FAULT_FILE)
    }

    /// Enters the fail-closed state of ADR 0010.
    fn fail_closed(&mut self) {
        #[cfg(test)]
        if self.cfg.defeat_fail_closed {
            return;
        }
        if self.journal_fault {
            return;
        }
        self.journal_fault = true;
        // Best effort, as the disk is failing. Without it the restart is still
        // unclean and reconciles (ADR 0010).
        let _ = std::fs::File::create(self.journal_fault_marker())
            .and_then(|f| f.sync_all())
            .and_then(|()| std::fs::File::open(&self.cfg.dir)?.sync_all());
    }

    /// `JournalFault` while a fault is not recorded. For a call that may have
    /// failed to write on its own way to an answer.
    pub(super) fn unfaulted(&self) -> Result<(), Refusal> {
        if self.journal_fault {
            Err(Refusal::JournalFault)
        } else {
            Ok(())
        }
    }

    /// The refusal of a call that stays open to denials: `why`, unless a
    /// journal fault refuses everything else.
    pub(super) fn denial_refusal(&self, why: Refusal) -> Refusal {
        self.unfaulted().err().unwrap_or(why)
    }

    /// Passes only with a journal that holds every failure it had: a journal
    /// that writes again records the failure first.
    fn require_journal(&mut self) -> Result<(), Refusal> {
        #[cfg(test)]
        if self.cfg.defeat_fail_closed {
            return Ok(());
        }
        if self.journal.durability().failed() {
            self.fail_closed();
            return Err(Refusal::JournalFault);
        }
        if self.journal_fault {
            self.audit_journal_fault()?;
        }
        Ok(())
    }

    /// Writes and fsyncs the record of a journal failure (action 116, outcome
    /// 100 + refusal code 25, principal 0) and then every record still owed,
    /// which ends the fail-closed state.
    fn audit_journal_fault(&mut self) -> Result<(), Refusal> {
        self.journal_fault = false;
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            0,
            AuditAction::JournalFault,
            [0; 16],
            epoch,
            OUTCOME_DENIED_BASE + code_map::JOURNAL_FAULT,
        );
        let t = (self.cfg.clock)().max(self.high_water);
        if let Err(r) = self.commit(Event::AuditOnly { time: t }, Some(meta)) {
            self.fail_closed();
            return Err(r);
        }
        while let Some((event, meta)) = self.owed.front().cloned() {
            if let Err(r) = self.commit(event, Some(meta)) {
                self.fail_closed();
                return Err(r);
            }
            self.owed.pop_front();
        }
        // A marker that stays only makes the next start record the fault again.
        let _ = std::fs::remove_file(self.journal_fault_marker());
        Ok(())
    }

    /// Appends and fsyncs one record that carries no audit record.
    pub(super) fn append_unsigned(&mut self, event: &Event) -> Result<(), Refusal> {
        self.unfaulted()?;
        if self.journal.append(event, None).is_err() {
            self.settle();
            self.fail_closed();
            return Err(Refusal::JournalFault);
        }
        Ok(())
    }

    /// The result of writing the record an answer rests on. The answer goes out
    /// only if the record was written.
    pub(super) fn recorded(&self, wrote: Result<(), Refusal>) -> Result<(), Refusal> {
        #[cfg(test)]
        if self.cfg.defeat_fail_closed {
            return Ok(());
        }
        wrote
    }

    /// [`Inner::commit`] of the record an answer rests on.
    fn audit(&mut self, event: Event, meta: Meta) -> Result<(), Refusal> {
        let wrote = self.commit(event, Some(meta));
        self.recorded(wrote)
    }

    /// [`Inner::audit`] for the record of something that already took effect:
    /// one that cannot be written is kept, and written when the journal writes
    /// again.
    fn audit_effect(&mut self, event: Event, meta: Meta) -> Result<(), Refusal> {
        let wrote = self.audit(event.clone(), meta.clone());
        if wrote.is_err() {
            self.owed.push_back((event, meta));
            // Whatever failed, the next call writes what is owed.
            self.fail_closed();
        }
        wrote
    }

    fn require_normal(&self) -> Result<(), Refusal> {
        self.require_unfenced()?;
        self.migration.require_serving(&self.cfg)?;
        if self.state == State::Normal {
            Ok(())
        } else {
            Err(Refusal::State(self.state))
        }
    }

    fn is_denied(&self, scope: &Scope) -> bool {
        self.denied.contains(scope)
    }

    /// A denial covers the session `id` of `uid`: by its ID, its principal or
    /// the store.
    fn denies_session(&self, uid: u32, id: &[u8; 16]) -> bool {
        self.is_denied(&Scope::Session(*id))
            || self.is_denied(&Scope::Lease(*id))
            || self.is_denied(&Scope::Principal(uid))
            || self.is_denied(&Scope::Store)
    }

    /// `uid`'s session that an unclean restart closed and no denial covers.
    /// Renewing it answers `UnknownSession`, so its binder tells it from a
    /// revoked one and may bind a new session (ADR 0035, item 11). Every use
    /// of it stays refused `Denied`. False while a reconcile is pending.
    fn ended_by_restart(&self, uid: u32, id: &[u8; 16]) -> bool {
        let invalidated = Status::Closed(CloseReason::Invalidated);
        self.state == State::Normal
            && self
                .sessions
                .get(id)
                .is_some_and(|s| s.rec.uid == uid && s.status == invalidated)
            && !self.denies_session(uid, id)
    }

    /// The clock reading, refused if it is older than anything journaled.
    fn now(&self) -> Result<u64, Refusal> {
        let t = (self.cfg.clock)();
        if t < self.high_water {
            return Err(Refusal::ClockRollback);
        }
        Ok(t)
    }

    /// A vault open failed. The vault stays poisoned until a restart. A seal
    /// service that did not authenticate is audited by name (ADR 0038). Returns
    /// the refusal to answer.
    pub(crate) fn poison_vault(&mut self, uid: u32, f: &VaultFault) -> Refusal {
        // A seal that cannot be reached proved nothing wrong with the vault or
        // the service: the next call tries again, so a seal service behind a
        // forward that drops and reconnects serves the same process again
        // (feature `ccsd-operator-seal-remote-over-ssh`). Every other seal
        // failure, ServiceNotAuthenticated included, poisons until a restart.
        if matches!(f, VaultFault::Tampered)
            || matches!(f, VaultFault::Seal(e) if *e != crate::seal::SealError::Unavailable)
        {
            self.vault_poisoned = true;
        }
        let why = Refusal::Vault(*f);
        if matches!(
            f,
            VaultFault::Seal(crate::seal::SealError::ServiceNotAuthenticated)
        ) {
            let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
            let meta = Meta::new(
                uid,
                AuditAction::SealServiceRefused,
                [0; 16],
                epoch,
                refusal_code(&why),
            );
            let t = (self.cfg.clock)().max(self.high_water);
            if let Err(r) = self.audit_effect(Event::AuditOnly { time: t }, meta) {
                return r;
            }
        }
        why
    }

    /// Journals a refusal's audit record, then returns the refusal. A refusal
    /// that cannot be recorded is `JournalFault` instead.
    fn refuse<T>(
        &mut self,
        uid: u32,
        action: AuditAction,
        id: [u8; 16],
        why: Refusal,
    ) -> Result<T, Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(uid, action, id, epoch, refusal_code(&why));
        let t = (self.cfg.clock)().max(self.high_water);
        self.audit(Event::AuditOnly { time: t }, meta)?;
        Err(why)
    }

    /// Common checks for an existing session. Returns the current time.
    fn check_session(
        &mut self,
        uid: u32,
        id: &[u8; 16],
        action: AuditAction,
    ) -> Result<u64, Refusal> {
        self.check_session_for(uid, uid, id, action)
    }

    /// As [`Self::check_session`], for an `actor` acting on a session that
    /// `owner` must own. The actor is the audited principal.
    fn check_session_for(
        &mut self,
        actor: u32,
        owner: u32,
        id: &[u8; 16],
        action: AuditAction,
    ) -> Result<u64, Refusal> {
        let uid = owner;
        self.require_normal()?;
        let now = self.now()?;
        let owned = self.sessions.get(id).is_some_and(|s| s.rec.uid == uid);
        if !owned {
            // Same answer for a missing session and another UID's session.
            return Err(Refusal::UnknownSession);
        }
        let s = &self.sessions[id];
        let (status, expiry, sess_epoch) = (s.status, s.rec.expiry, s.rec.policy_epoch);
        let denied = self.denies_session(uid, id);
        let cur_epoch = self.policy.as_ref().map(|p| p.policy_epoch);
        let why = if denied
            || matches!(
                status,
                Status::Closed(CloseReason::Denied | CloseReason::Invalidated)
            ) {
            Some(Refusal::Denied)
        } else if matches!(status, Status::Closed(_)) || now >= expiry {
            Some(Refusal::Expired)
        } else if cur_epoch != Some(sess_epoch) {
            Some(Refusal::StaleEpoch)
        } else {
            None
        };
        if why == Some(Refusal::Expired) && !matches!(status, Status::Closed(_)) {
            // Persist the expiry, so no later event or clock reading revives it.
            self.close_session(id, CloseReason::Expired, 0)?;
        }
        match why {
            Some(r) => self.refuse(actor, action, *id, r),
            None => Ok(now),
        }
    }

    /// The denial path both the responder entry point and the monitor's
    /// attributable incident take: stop in memory, latch, journal, then close
    /// every session the scope covers. An unwritable latch leaves the runtime
    /// `Stopped` with the in-memory denial in force and acknowledges
    /// `NotDurable`.
    fn deny_scope(&mut self, uid: u32, scope: Scope) -> DenialAck {
        self.deny_scope_as(uid, scope, false)
    }

    /// [`Inner::deny_scope`]. `block` marks the block of a refused
    /// `TooManyIncidents` report, which an administrator may clear.
    fn deny_scope_as(&mut self, uid: u32, scope: Scope, block: bool) -> DenialAck {
        self.denied.insert(scope);
        // Denial must not depend on a sane clock.
        let now = (self.cfg.clock)().max(self.high_water);
        let Some(latch_seq) = self.latch_scope(uid, scope, now, block) else {
            self.state = State::Stopped;
            return DenialAck::NotDurable;
        };
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::Denial,
            scope.id_bytes(),
            epoch,
            OUTCOME_ALLOWED,
        );
        let journaled = self
            .commit(
                Event::Denial {
                    latch_seq,
                    scope,
                    time: now,
                    uid,
                },
                Some(meta),
            )
            .is_ok();
        let affected: Vec<[u8; 16]> = self
            .sessions
            .iter()
            .filter(|(id, s)| {
                !matches!(s.status, Status::Closed(_)) && scope_covers(&scope, id, s.rec.uid)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in affected {
            // The latch holds the denial, whether or not the close is written.
            let _ = self.close_session(&id, CloseReason::Denied, uid);
        }
        DenialAck::Durable {
            journal_recorded: journaled,
        }
    }

    /// Journals `event` with its signed audit record in one fsynced record.
    /// Nothing is changed on failure, and the runtime fails closed.
    fn commit(&mut self, event: Event, meta: Option<Meta>) -> Result<(), Refusal> {
        self.unfaulted()?;
        let time = event.time();
        let signed = match &meta {
            None => None,
            Some(m) => {
                let rec = AuditRecord {
                    store_id: self.cfg.store_id,
                    incarnation: self.incarnation,
                    stream_epoch: self.audit.epoch,
                    sequence: self.audit.seq + 1,
                    prev_hash: self.audit.head,
                    event_id: self.event_id()?,
                    time,
                    principal_uid: m.uid,
                    action: m.action as u8,
                    session_id: m.session_id,
                    policy_epoch: m.policy_epoch,
                    outcome: m.outcome,
                    detail: m.detail,
                };
                Some(self.audit.signer.sign(&rec))
            }
        };
        let wrote = if self.defer_sync {
            self.journal.write(&event, signed.as_ref()).map(|_| ())
        } else {
            self.journal.append(&event, signed.as_ref())
        };
        if wrote.is_err() {
            self.settle();
            self.fail_closed();
            return Err(Refusal::JournalFault);
        }
        if let Some(s) = &signed {
            self.audit.seq += 1;
            self.audit.head = s.hash();
            if let Some(cur) = self.epoch_log.last_mut() {
                cur.records = self.audit.seq;
                cur.head_hash = self.audit.head;
            }
            if let Some(r) = self.receipts.as_mut() {
                r.note(s, self.audit.seq, time);
            }
        }
        if meta.is_some_and(|m| m.action as u8 == AuditAction::ProxyReauth as u8) {
            self.reauth_records += 1;
        }
        self.high_water = self.high_water.max(time);
        self.note_journal_fill();
        Ok(())
    }

    /// Marks a session closed in memory first, then journals it. The session
    /// stays closed when the record cannot be written.
    fn close_session(
        &mut self,
        id: &[u8; 16],
        reason: CloseReason,
        uid: u32,
    ) -> Result<(), Refusal> {
        let Some(s) = self.sessions.get_mut(id) else {
            return Ok(());
        };
        s.status = Status::Closed(reason);
        let epoch = s.rec.policy_epoch;
        let t = (self.cfg.clock)().max(self.high_water);
        let meta = Meta::new(uid, AuditAction::Invalidate, *id, epoch, OUTCOME_ALLOWED);
        let event = Event::SessionClosed {
            id: *id,
            reason,
            time: t,
        };
        // A denial's durable record is the latch (ADR 0010). A close written
        // later would hide from the restart that this session was open.
        if reason == CloseReason::Denied {
            self.audit(event, meta)
        } else {
            self.audit_effect(event, meta)
        }
    }

    /// Writes `scope` to the latch. Returns its sequence, or `None` if the
    /// latch is missing, full, unreadable or unwritable. An already latched
    /// scope is reported as latched. A clearable block does not stand for any
    /// other denial, and a cleared block stands for nothing.
    fn latch_scope(&mut self, uid: u32, scope: Scope, now: u64, block: bool) -> Option<u64> {
        let latch = self.latch.as_ref()?;
        let contents = latch.read().ok()?;
        if let Some(r) = contents.records.iter().find(|r| {
            let live = !r.cleared && !self.cleared_blocks.contains(&r.seq);
            r.scope == scope && (!r.block || (block && live))
        }) {
            return Some(r.seq);
        }
        // Past every cleared sequence, so a replaced latch cannot reuse one.
        let cleared = self.cleared_blocks.iter().max().copied().unwrap_or(0);
        let seq = contents.max_seq().max(cleared) + 1;
        let rec = LatchRecord {
            seq,
            time: now,
            incarnation: self.incarnation,
            scope,
            denier_uid: uid,
            block,
            cleared: false,
        };
        latch.write(contents.next_free, &rec).ok()?;
        Some(seq)
    }
}

// ---- audit verification ----------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum AuditFault {
    Journal,
    Decode,
    BadSignature,
    Chain,
    Field,
}

/// Replays `journal` and verifies every audit record.
pub fn verify_audit_trail(journal: &Path) -> Result<u64, AuditFault> {
    struct V {
        store: Option<[u8; 16]>,
        inc: u64,
        epoch: u64,
        key: Option<p256::ecdsa::VerifyingKey>,
        seq: u64,
        /// Chain position inside the epoch, starting at its genesis hash.
        head: [u8; 32],
        /// Hash of the newest audit record of any epoch, zeros before the first.
        last_record: [u8; 32],
        count: u64,
        fault: Option<AuditFault>,
    }
    let mut v = V {
        store: None,
        inc: 0,
        epoch: 0,
        key: None,
        seq: 0,
        head: [0; 32],
        last_record: [0; 32],
        count: 0,
        fault: None,
    };
    let res = crate::journal::replay_readonly(journal, |e, a| {
        match e {
            Event::Bootstrap {
                store_id,
                incarnation,
                ..
            } => {
                v.store = Some(*store_id);
                v.inc = *incarnation;
            }
            Event::Started {
                epoch,
                audit_key,
                prev_head,
                ..
            } => {
                if *prev_head != v.last_record || *epoch != v.epoch + 1 {
                    v.fault.get_or_insert(AuditFault::Chain);
                }
                v.epoch = *epoch;
                v.key = audit::verifying_key(audit_key);
                v.seq = 0;
                v.head = genesis_hash(&v.store.unwrap_or([0; 16]), v.inc, *epoch, &v.last_record);
            }
            Event::Compacted { epochs, .. } => {
                // The removed records were shipped and verified, so the chain
                // continues from what the compaction saved (ADR 0024).
                for e in epochs {
                    if e.prev_head != v.last_record || e.epoch != v.epoch + 1 {
                        v.fault.get_or_insert(AuditFault::Chain);
                    }
                    v.epoch = e.epoch;
                    v.key = audit::verifying_key(&e.audit_key);
                    v.seq = e.records;
                    v.head = if e.records > 0 {
                        e.head_hash
                    } else {
                        genesis_hash(&v.store.unwrap_or([0; 16]), v.inc, e.epoch, &e.prev_head)
                    };
                    if e.records > 0 {
                        v.last_record = e.head_hash;
                    }
                }
                // `audit_head` repeats on every chunk, so only the next record's
                // link to `v.head` checks it.
            }
            Event::ProxyIntent { request_hash, .. } => {
                // The signed record must bind the hash the event names.
                let bound = a.is_some_and(|sa| {
                    AuditRecord::decode(&sa.bytes).is_ok_and(|r| {
                        r.detail == *request_hash
                            && (r.action == AuditAction::ProxyUse as u8
                                || r.action == AuditAction::ProxyReauth as u8
                                || r.action == AuditAction::DbConnect as u8)
                    })
                });
                if !bound {
                    v.fault.get_or_insert(AuditFault::Field);
                }
            }
            _ => {}
        }
        if let Some(sa) = a {
            if v.fault.is_none() {
                v.fault = check_audit(
                    &mut v.seq,
                    &mut v.head,
                    v.store,
                    v.inc,
                    v.epoch,
                    v.key.as_ref(),
                    sa,
                )
                .err();
                v.last_record = v.head;
                v.count += 1;
            }
        }
        Ok(())
    });
    if res.is_err() {
        return Err(AuditFault::Journal);
    }
    match v.fault {
        Some(f) => Err(f),
        None => Ok(v.count),
    }
}

fn check_audit(
    seq: &mut u64,
    head: &mut [u8; 32],
    store: Option<[u8; 16]>,
    inc: u64,
    epoch: u64,
    key: Option<&p256::ecdsa::VerifyingKey>,
    sa: &SignedAudit,
) -> Result<(), AuditFault> {
    let rec = AuditRecord::decode(&sa.bytes).map_err(|_| AuditFault::Decode)?;
    let key = key.ok_or(AuditFault::BadSignature)?;
    if !sa.verify(key) {
        return Err(AuditFault::BadSignature);
    }
    if rec.prev_hash != *head || rec.sequence != *seq + 1 {
        return Err(AuditFault::Chain);
    }
    if Some(rec.store_id) != store || rec.incarnation != inc || rec.stream_epoch != epoch {
        return Err(AuditFault::Field);
    }
    *seq = rec.sequence;
    *head = sa.hash();
    Ok(())
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "separate_accounts_tests.rs"]
mod separate_accounts_tests;

#[cfg(test)]
#[path = "lease_tests.rs"]
mod lease_tests;
#[cfg(test)]
#[path = "refusal_codes_tests.rs"]
mod refusal_codes_tests;

#[cfg(test)]
#[path = "receipt_ops_tests.rs"]
mod receipt_ops_tests;

#[cfg(test)]
#[path = "journal_compact_tests.rs"]
mod journal_compact_tests;

#[cfg(test)]
#[path = "audit_gate_tests.rs"]
mod audit_gate_tests;

#[cfg(test)]
#[path = "journal_group_tests.rs"]
mod journal_group_tests;

#[cfg(test)]
#[path = "seal_refusal_fault_tests.rs"]
pub(crate) mod seal_refusal_fault;

#[cfg(test)]
#[path = "journal_fault_tests.rs"]
mod journal_fault_tests;
