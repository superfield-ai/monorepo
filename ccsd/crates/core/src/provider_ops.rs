//! Provider credential lifecycle inside the runtime (ADR 0002).
//!
//! Two-phase mint, so core never holds the network call, the provider
//! response parser or the credential:
//!
//! 1. [`Runtime::begin_mint`] authorizes (broker UID for the provider, bound
//!    live undenied session, owner of the root secret, configured capability
//!    bounds, typed policy) and journals the mint intent with its signed audit
//!    record. Only then does the broker call the provider.
//! 2. [`Runtime::complete_mint`] receives the broker's normalized,
//!    secret-free [`MintResult`], validates it against the reserved intent
//!    ([`validate_report`]) and journals the outcome.
//!
//! Rules, all fail closed:
//!
//! * The root secret's value is never opened. Issuance names the root only to
//!   bind owner, tier and provider identity. No `SecretReleased` event exists
//!   for a mint.
//! * The provider exposure window must be explicit in policy
//!   (`max_upstream_lifetime_secs`) whenever it outlasts the local session.
//!   An exposure shorter than the identity's minimum is refused, never raised.
//! * A report with broader scope, a longer expiry than reserved, unverified
//!   scope, no handle, a late completion, or arriving after the session
//!   ended is rejected. The credential may already exist upstream, so a
//!   rejected report with a handle becomes a revocation order.
//! * An ambiguous mint is `Unknown`: it blocks further mints in that session
//!   until its possible exposure ends. Retries are never automatic.
//! * Local denial is never reported as provider revocation. A status is
//!   `Confirmed` only when the broker reported a confirmed revocation for
//!   every lease of the session and the identity's revocation is supported.
//! * Core stores a digest of each handle, never a handle or a secret. After a
//!   restart a lease is known by digest only, and the broker holding the
//!   handle must present it for revocation.
//!
//! * `inspect` reconciliation ([`Runtime::record_inspect`], wire types 100 and
//!   101): after an ambiguous mint the broker asks the provider and reports.
//!   A credential found is recorded by digest and expiry (a second
//!   `ProviderMintOutcome`, still `Unknown`), ordered revoked, and blocks new
//!   mints until its revocation is confirmed. A provider that has none closes
//!   the exposure (`NotIssued`). An inspect that learned nothing changes
//!   nothing: the lease stays `Unknown` until its deadline.
//!
//! Not implemented: any real provider adapter and listing the unknown leases a
//! restarted broker must inspect. Rotation, including the `inspect` of an
//! unknown rotation outcome, is in `rotation_ops.rs` and `rotation_reconcile.rs`.
//! A restore starts a new journal, so leases minted before the backup are not
//! tracked after it.

use std::collections::BTreeSet;

use super::*;
use crate::audit::OUTCOME_DENIED_BASE;
use crate::journal::{
    MINT_ACCEPTED, MINT_NOT_ISSUED, MINT_REJECTED, MINT_UNKNOWN, REVOKE_CONFIRMED, REVOKE_FAILED,
    REVOKE_ORDERED, REVOKE_PENDING, REVOKE_UNSUPPORTED,
};
use crate::policy::DeliveryMode;
use crate::provider::{
    valid_scope, validate_report, MAX_LEASES, MAX_LEASES_PER_SESSION, MAX_SCOPES,
    MINT_DEADLINE_SECS,
};
use crate::provider::{
    InspectReport, IssuedCredential, MintIntent, MintResult, ProviderAdapter, ProviderCapabilities,
    ProviderError, RevocationMode, RevokeOutcome, Violation,
};

/// Why a provider call was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFault {
    /// No capabilities are configured for the broker's provider identity.
    Unsupported,
    /// The request is malformed: no scope, too many, an invalid string, or a
    /// zero lifetime.
    BadRequest,
    /// A scope the identity is not configured to issue.
    ScopeNotSupported,
    /// A lifetime outside the identity's bounds. Never clamped.
    LifetimeNotSupported,
    /// The provider window outlasts the local session and policy does not set
    /// an explicit `max_upstream_lifetime_secs`.
    ExposureNotExplicit,
    /// An earlier mint of this session has an unknown outcome still inside its
    /// possible exposure window.
    UnknownOutcomePending,
    TooManyLeases,
    /// No such operation, or one owned by another broker.
    UnknownOperation,
    /// A revocation report for a lease with no revocation order.
    NotOrdered,
    /// `Confirmed` reported for an identity whose revocation is unsupported.
    RevocationUnsupported,
}

/// What a broker asks core to authorize a mint for. The session names the
/// principal. The root secret at `path` binds owner, tier and provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintRequest {
    pub path: String,
    pub scopes: BTreeSet<String>,
    pub destination: Option<String>,
    pub upstream_lifetime_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseState {
    /// Intent journaled, outcome not yet reported.
    Minting,
    Accepted,
    /// The report failed validation. See [`LeaseStatus::violation`].
    Rejected,
    /// The provider definitely issued nothing.
    NotIssued,
    /// A credential may exist and nobody holds it.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeState {
    None,
    Ordered,
    Confirmed,
    Pending,
    Unsupported,
    Failed,
}

/// Core's verdict on a completed mint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MintVerdict {
    Accepted {
        local_expires_at: u64,
        provider_expires_at: u64,
    },
    /// The report was rejected. When `revoke_required`, a credential exists
    /// upstream and the broker must revoke it and report with
    /// [`Runtime::record_revoke`].
    Rejected {
        violation: Violation,
        revoke_required: bool,
    },
    NotIssued,
    /// `exposure_until` is the latest a credential could stay valid.
    Unknown {
        exposure_until: u64,
    },
}

/// Core's decision on a broker's `inspect` report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectVerdict {
    /// A live credential was found. The broker must revoke it and report with
    /// [`Runtime::record_revoke`].
    Revoke { exposure_until: u64 },
    /// The exposure is closed: no credential exists, or it already expired.
    Closed,
    /// Still unknown, or found but not revocable: the exposure lasts until
    /// `exposure_until`.
    Unknown { exposure_until: u64 },
}

/// A revocation the broker must carry out. Holds a digest, never a handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeOrder {
    pub operation_id: [u8; 16],
    pub handle_digest: [u8; 32],
}

/// Read-only view of one provider lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseStatus {
    pub operation_id: [u8; 16],
    pub session_id: [u8; 16],
    pub state: LeaseState,
    pub violation: Option<Violation>,
    pub revoke: RevokeState,
    pub local_expires_at: u64,
    /// `None` until a credential is known. For `Unknown`, the latest possible.
    pub provider_expires_at: Option<u64>,
    pub granted_scopes: BTreeSet<String>,
    /// True when the provider cannot revoke one credential: a copy stays valid
    /// until `provider_expires_at` whatever happens locally.
    pub non_revocable_copy: bool,
}

pub(super) struct Lease {
    pub(super) session_id: [u8; 16],
    pub(super) owner_uid: u32,
    pub(super) broker_uid: u32,
    pub(super) requested_secs: u64,
    pub(super) deadline: u64,
    pub(super) state: LeaseState,
    pub(super) violation: Option<Violation>,
    pub(super) handle_digest: [u8; 32],
    pub(super) provider_expires_at: u64,
    pub(super) granted: BTreeSet<String>,
    pub(super) revoke: RevokeState,
    /// The secret path the mint drew on, and when the intent was journaled.
    /// A rotation uses them to find the leases of the version it retires.
    pub(super) path: String,
    pub(super) minted_at: u64,
}

pub(super) fn join_scopes(s: &BTreeSet<String>) -> String {
    s.iter().map(String::as_str).collect::<Vec<_>>().join("\n")
}

pub(super) fn split_scopes(s: &str) -> BTreeSet<String> {
    s.split('\n')
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect()
}

fn pf(f: ProviderFault) -> Refusal {
    Refusal::Provider(f)
}

fn revoke_state_of(code: u8) -> Option<RevokeState> {
    Some(match code {
        REVOKE_ORDERED => RevokeState::Ordered,
        REVOKE_CONFIRMED => RevokeState::Confirmed,
        REVOKE_PENDING => RevokeState::Pending,
        REVOKE_UNSUPPORTED => RevokeState::Unsupported,
        REVOKE_FAILED => RevokeState::Failed,
        _ => return None,
    })
}

impl Replay {
    pub(super) fn apply_provider(&mut self, event: &Event) -> Result<(), JournalError> {
        match event {
            Event::ProviderMintIntent {
                session_id,
                broker_uid,
                operation_id,
                scopes,
                requested_secs,
                deadline,
                path,
                time,
                ..
            } => {
                let owner = self
                    .sessions
                    .get(session_id)
                    .map(|s| s.rec.uid)
                    .ok_or(corrupt("mint for unknown session"))?;
                let lease = Lease {
                    session_id: *session_id,
                    owner_uid: owner,
                    broker_uid: *broker_uid,
                    requested_secs: *requested_secs,
                    deadline: *deadline,
                    state: LeaseState::Minting,
                    violation: None,
                    handle_digest: [0; 32],
                    provider_expires_at: 0,
                    granted: split_scopes(scopes),
                    revoke: RevokeState::None,
                    path: path.clone(),
                    minted_at: *time,
                };
                if self.leases.insert(*operation_id, lease).is_some() {
                    return Err(corrupt("duplicate mint operation"));
                }
            }
            Event::ProviderMintOutcome {
                operation_id,
                kind,
                violation,
                handle_digest,
                provider_expires_at,
                granted,
                ..
            } => {
                let l = self
                    .leases
                    .get_mut(operation_id)
                    .ok_or(corrupt("outcome of unknown mint"))?;
                // The one second outcome: `inspect` settled an unknown mint.
                let reconciles = l.state == LeaseState::Unknown
                    && l.handle_digest == [0; 32]
                    && match *kind {
                        MINT_NOT_ISSUED => true,
                        MINT_UNKNOWN => *handle_digest != [0; 32],
                        _ => false,
                    };
                if l.state != LeaseState::Minting && !reconciles {
                    return Err(corrupt("mint outcome twice"));
                }
                l.state = match *kind {
                    MINT_ACCEPTED => LeaseState::Accepted,
                    MINT_REJECTED => LeaseState::Rejected,
                    MINT_NOT_ISSUED => LeaseState::NotIssued,
                    MINT_UNKNOWN => LeaseState::Unknown,
                    _ => return Err(corrupt("bad mint outcome")),
                };
                l.violation = match (*kind, *violation) {
                    (MINT_REJECTED, v) => {
                        Some(Violation::from_code(v).ok_or(corrupt("bad violation"))?)
                    }
                    (_, 0) => None,
                    _ => return Err(corrupt("violation on non-rejection")),
                };
                l.handle_digest = *handle_digest;
                l.provider_expires_at = *provider_expires_at;
                l.granted = split_scopes(granted);
            }
            Event::ProviderRevoke {
                operation_id,
                status,
                ..
            } => {
                let l = self
                    .leases
                    .get_mut(operation_id)
                    .ok_or(corrupt("revoke of unknown mint"))?;
                l.revoke = revoke_state_of(*status).ok_or(corrupt("bad revoke status"))?;
            }
            _ => {}
        }
        Ok(())
    }

    /// An intent with no outcome at the end of the journal is an unknown mint.
    pub(super) fn settle_leases(&mut self) {
        for l in self.leases.values_mut() {
            if l.state == LeaseState::Minting {
                l.state = LeaseState::Unknown;
                l.provider_expires_at = l.deadline.saturating_add(l.requested_secs);
            }
        }
    }
}

impl Inner {
    pub(super) fn caps_for(&self, broker_uid: u32) -> Option<(String, ProviderCapabilities)> {
        let provider = self.cfg.brokers.get(&broker_uid)?.clone();
        let caps = self.cfg.providers.get(&provider)?.clone();
        Some((provider, caps))
    }

    /// True when the session no longer grants authority.
    fn session_over(&self, id: &[u8; 16], now: u64) -> bool {
        match self.sessions.get(id) {
            None => true,
            Some(s) => {
                matches!(s.status, Status::Closed(_))
                    || now >= s.rec.expiry
                    || self.is_denied(&Scope::Session(*id))
                    || self.is_denied(&Scope::Lease(*id))
                    || self.is_denied(&Scope::Principal(s.rec.uid))
                    || self.is_denied(&Scope::Store)
            }
        }
    }

    fn lease_has_credential(l: &Lease) -> bool {
        matches!(
            l.state,
            LeaseState::Accepted | LeaseState::Rejected | LeaseState::Unknown
        ) && l.handle_digest != [0; 32]
    }

    /// Revocation still makes sense: a credential exists, upstream has not
    /// expired it, and the revocation is not already terminal.
    fn revocable(l: &Lease, caps: &ProviderCapabilities, now: u64) -> bool {
        Self::lease_has_credential(l)
            && caps.revocation == RevocationMode::Supported
            && now < l.provider_expires_at
            && !matches!(l.revoke, RevokeState::Confirmed | RevokeState::Unsupported)
    }

    fn lease_status(&self, op: &[u8; 16], l: &Lease) -> LeaseStatus {
        let local = self.sessions.get(&l.session_id).map_or(0, |s| s.rec.expiry);
        let caps = self.caps_for(l.broker_uid).map(|c| c.1);
        let has_credential = matches!(
            l.state,
            LeaseState::Accepted | LeaseState::Rejected | LeaseState::Unknown
        );
        LeaseStatus {
            operation_id: *op,
            session_id: l.session_id,
            state: l.state,
            violation: l.violation,
            revoke: l.revoke,
            local_expires_at: local,
            provider_expires_at: has_credential.then_some(l.provider_expires_at),
            granted_scopes: if l.state == LeaseState::Accepted {
                l.granted.clone()
            } else {
                BTreeSet::new()
            },
            non_revocable_copy: caps.is_some_and(|c| c.revocation == RevocationMode::Unsupported),
        }
    }

    /// The latest provider expiry among the session's credentials that exist
    /// or may exist, or none. For a mint nobody knows the outcome of, the
    /// latest it could remain valid.
    pub(super) fn session_provider_expiry(&self, session: &[u8; 16]) -> Option<u64> {
        self.leases
            .values()
            .filter(|l| l.session_id == *session)
            .filter(|l| {
                matches!(l.state, LeaseState::Accepted | LeaseState::Rejected)
                    || (l.state == LeaseState::Unknown && l.provider_expires_at != 0)
            })
            .map(|l| l.provider_expires_at)
            .max()
    }

    /// Provider status of a session, worst case first. No lease: `Unsupported`.
    pub(super) fn provider_status(&self, session: &[u8; 16], now: u64) -> ProviderStatus {
        let mut worst: Option<ProviderStatus> = None;
        let rank = |s: ProviderStatus| match s {
            ProviderStatus::Failed => 5,
            ProviderStatus::Pending => 4,
            ProviderStatus::Unsupported => 3,
            ProviderStatus::Expired => 2,
            ProviderStatus::Confirmed => 1,
        };
        for l in self.leases.values().filter(|l| l.session_id == *session) {
            let caps = self.caps_for(l.broker_uid).map(|c| c.1);
            let one = match l.state {
                LeaseState::NotIssued => continue,
                LeaseState::Minting => ProviderStatus::Pending,
                LeaseState::Unknown
                    if l.handle_digest == [0; 32] && now >= l.provider_expires_at =>
                {
                    ProviderStatus::Expired
                }
                LeaseState::Unknown if l.handle_digest == [0; 32] => ProviderStatus::Pending,
                // An unknown mint `inspect` found has a handle: it is judged
                // like any credential.
                LeaseState::Accepted | LeaseState::Rejected | LeaseState::Unknown => {
                    if l.handle_digest == [0; 32] {
                        continue;
                    } else if l.revoke == RevokeState::Confirmed {
                        ProviderStatus::Confirmed
                    } else if now >= l.provider_expires_at {
                        ProviderStatus::Expired
                    } else if l.revoke == RevokeState::Unsupported
                        || caps.is_none_or(|c| c.revocation == RevocationMode::Unsupported)
                    {
                        ProviderStatus::Unsupported
                    } else if l.revoke == RevokeState::Failed {
                        ProviderStatus::Failed
                    } else {
                        ProviderStatus::Pending
                    }
                }
            };
            worst = Some(match worst {
                Some(w) if rank(w) >= rank(one) => w,
                _ => one,
            });
        }
        worst.unwrap_or(ProviderStatus::Unsupported)
    }

    pub(super) fn revoke_now(&self) -> u64 {
        (self.cfg.clock)().max(self.high_water)
    }
}

impl Runtime {
    /// Phase 1: authorize and journal a mint intent. Returns what the broker
    /// may ask the provider for. Nothing reaches the provider before this
    /// record is durable.
    pub fn begin_mint(
        &self,
        broker_uid: u32,
        session_id: [u8; 16],
        req: MintRequest,
        live: Liveness,
    ) -> Result<MintIntent, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        // No new provider credential while retention is lost (ADR 0032).
        if let Err(r) = g.audit_gate() {
            return g.refuse(broker_uid, AuditAction::ProviderMint, session_id, r);
        }
        let Some(provider) = g.cfg.brokers.get(&broker_uid).cloned() else {
            return Err(Refusal::Unauthorized);
        };
        let Some(caps) = g.cfg.providers.get(&provider).cloned() else {
            return Err(pf(ProviderFault::Unsupported));
        };
        g.vault_ready()?;
        let Some(owner) = g.sessions.get(&session_id).map(|s| s.rec.uid) else {
            return Err(Refusal::UnknownSession);
        };
        let action = AuditAction::ProviderMint;
        let now = g.check_session_for(broker_uid, owner, &session_id, action)?;
        let s = &g.sessions[&session_id];
        let (status, incarnation, expiry) = (s.status, s.rec.incarnation_id, s.rec.expiry);
        let stale = if status != Status::Bound {
            Some(Refusal::Replay)
        } else if live.incarnation_id != incarnation {
            Some(Refusal::IncarnationMismatch)
        } else if !fresh(now, live.observed_at) {
            Some(Refusal::StaleLiveness)
        } else {
            None
        };
        if let Some(r) = stale {
            return g.refuse(broker_uid, action, session_id, r);
        }
        // Shape and capability bounds. Nothing is clamped or widened.
        if req.scopes.is_empty()
            || req.scopes.len() > MAX_SCOPES
            || !req.scopes.iter().all(|x| valid_scope(x))
            || req.upstream_lifetime_secs == 0
            || caps.min_lifetime_secs == 0
            || caps.min_lifetime_secs > caps.max_lifetime_secs
        {
            return g.refuse(
                broker_uid,
                action,
                session_id,
                pf(ProviderFault::BadRequest),
            );
        }
        if !req.scopes.is_subset(&caps.scopes) {
            let r = pf(ProviderFault::ScopeNotSupported);
            return g.refuse(broker_uid, action, session_id, r);
        }
        if req.upstream_lifetime_secs < caps.min_lifetime_secs
            || req.upstream_lifetime_secs > caps.max_lifetime_secs
        {
            let r = pf(ProviderFault::LifetimeNotSupported);
            return g.refuse(broker_uid, action, session_id, r);
        }
        let found = g
            .vault
            .as_ref()
            .expect("checked")
            .latest_active(&req.path)
            .map(|e| (e.owner_uid, e.tier, e.provider.clone()));
        // A missing root and another principal's root look the same.
        let Some((_, tier, e_provider)) = found.filter(|f| f.0 == owner) else {
            let r = Refusal::Vault(VaultFault::NoSuchSecret);
            return g.refuse(broker_uid, action, session_id, r);
        };
        if e_provider != provider {
            return g.refuse(broker_uid, action, session_id, Refusal::Unauthorized);
        }
        let Some(policy) = g.policy.as_ref() else {
            return g.refuse(broker_uid, action, session_id, Refusal::NoPolicy);
        };
        let remaining = expiry.saturating_sub(now);
        let request = policy::Request {
            action: policy::Action::Authorize,
            uid: owner,
            path: req.path.clone(),
            tier,
            assurance: 0,
            local_lifetime_secs: remaining.max(1),
            upstream_lifetime_secs: Some(req.upstream_lifetime_secs),
            scopes: req.scopes.clone(),
            destination: req.destination.clone(),
            delivery_mode: DeliveryMode::CcsdProxy,
        };
        let eff = match policy.evaluate(&request) {
            Ok(eff) => eff,
            Err(d) => return g.refuse(broker_uid, action, session_id, Refusal::Policy(d)),
        };
        if req.upstream_lifetime_secs > remaining && eff.max_upstream_lifetime_secs.is_none() {
            let r = pf(ProviderFault::ExposureNotExplicit);
            return g.refuse(broker_uid, action, session_id, r);
        }
        let blocked = g.leases.values().any(|l| {
            l.session_id == session_id
                && l.state == LeaseState::Unknown
                && now < l.provider_expires_at
                && l.revoke != RevokeState::Confirmed
        });
        if blocked {
            let r = pf(ProviderFault::UnknownOutcomePending);
            return g.refuse(broker_uid, action, session_id, r);
        }
        let per_session = g
            .leases
            .values()
            .filter(|l| l.session_id == session_id)
            .count();
        if per_session >= MAX_LEASES_PER_SESSION || g.leases.len() >= MAX_LEASES {
            let r = pf(ProviderFault::TooManyLeases);
            return g.refuse(broker_uid, action, session_id, r);
        }
        let operation_id = random16()?;
        if g.leases.contains_key(&operation_id) {
            return g.refuse(broker_uid, action, session_id, Refusal::Replay);
        }
        let deadline = (now + MINT_DEADLINE_SECS).min(expiry);
        let epoch = g.sessions[&session_id].rec.policy_epoch;
        let meta = Meta::new(broker_uid, action, session_id, epoch, OUTCOME_ALLOWED);
        g.commit(
            Event::ProviderMintIntent {
                time: now,
                session_id,
                broker_uid,
                operation_id,
                path: req.path.clone(),
                scopes: join_scopes(&req.scopes),
                requested_secs: req.upstream_lifetime_secs,
                deadline,
            },
            Some(meta),
        )?;
        g.leases.insert(
            operation_id,
            Lease {
                session_id,
                owner_uid: owner,
                broker_uid,
                requested_secs: req.upstream_lifetime_secs,
                deadline,
                state: LeaseState::Minting,
                violation: None,
                handle_digest: [0; 32],
                provider_expires_at: 0,
                granted: req.scopes.clone(),
                revoke: RevokeState::None,
                path: req.path.clone(),
                minted_at: now,
            },
        );
        Ok(MintIntent {
            operation_id,
            session_id,
            identity: provider,
            path: req.path,
            scopes: req.scopes,
            requested_upstream_secs: req.upstream_lifetime_secs,
            issued_at: now,
            deadline,
        })
    }

    /// Phase 2: validate the broker's normalized result against the reserved
    /// intent and journal the outcome. An `Err` means nothing was recorded and
    /// the broker must treat any credential it holds as unusable and revoke it.
    pub fn complete_mint(
        &self,
        broker_uid: u32,
        operation_id: [u8; 16],
        result: MintResult,
    ) -> Result<MintVerdict, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        let Some(lease) = g.leases.get(&operation_id) else {
            return Err(pf(ProviderFault::UnknownOperation));
        };
        if lease.broker_uid != broker_uid {
            return Err(pf(ProviderFault::UnknownOperation));
        }
        if lease.state != LeaseState::Minting {
            return Err(Refusal::Replay);
        }
        let (sid, owner, requested, deadline) = (
            lease.session_id,
            lease.owner_uid,
            lease.requested_secs,
            lease.deadline,
        );
        let Some((_, caps)) = g.caps_for(broker_uid) else {
            return Err(pf(ProviderFault::Unsupported));
        };
        let now = g.now()?;
        let scopes = g.leases[&operation_id].granted.clone();
        let session_ok =
            match g.check_session_for(broker_uid, owner, &sid, AuditAction::ProviderMint) {
                Ok(_) => true,
                Err(
                    Refusal::Denied
                    | Refusal::Expired
                    | Refusal::StaleEpoch
                    | Refusal::UnknownSession,
                ) => false,
                Err(other) => return Err(other),
            };
        let intent = MintIntent {
            operation_id,
            session_id: sid,
            identity: String::new(),
            path: String::new(),
            scopes,
            requested_upstream_secs: requested,
            issued_at: now,
            deadline,
        };
        // (kind, violation, digest, expires, granted, verdict)
        let decided: (u8, u8, [u8; 32], u64, BTreeSet<String>, MintVerdict) = match result {
            MintResult::NotIssued => (
                MINT_NOT_ISSUED,
                0,
                [0; 32],
                0,
                BTreeSet::new(),
                MintVerdict::NotIssued,
            ),
            MintResult::Ambiguous => {
                let until = now.saturating_add(requested);
                (
                    MINT_UNKNOWN,
                    0,
                    [0; 32],
                    until,
                    BTreeSet::new(),
                    MintVerdict::Unknown {
                        exposure_until: until,
                    },
                )
            }
            MintResult::Minted(report) => {
                let sane = report.granted_scopes.len() <= MAX_SCOPES
                    && report.granted_scopes.iter().all(|x| valid_scope(x));
                let verdict = if !session_ok {
                    Err(Violation::SessionEnded)
                } else if !sane {
                    Err(Violation::ScopeBroader)
                } else if g.defeat_validator() {
                    Ok(())
                } else {
                    validate_report(&intent, &caps, &report, now)
                };
                match verdict {
                    Ok(()) => {
                        let local = g.sessions[&sid].rec.expiry;
                        (
                            MINT_ACCEPTED,
                            0,
                            report.handle_digest,
                            report.provider_expires_at,
                            report.granted_scopes,
                            MintVerdict::Accepted {
                                local_expires_at: local,
                                provider_expires_at: report.provider_expires_at,
                            },
                        )
                    }
                    Err(v) => {
                        let revoke_required = report.handle_digest != [0; 32]
                            && caps.revocation == RevocationMode::Supported;
                        (
                            MINT_REJECTED,
                            v as u8,
                            report.handle_digest,
                            report.provider_expires_at,
                            if sane {
                                report.granted_scopes
                            } else {
                                BTreeSet::new()
                            },
                            MintVerdict::Rejected {
                                violation: v,
                                revoke_required,
                            },
                        )
                    }
                }
            }
        };
        let (kind, violation, digest, expires, granted, verdict) = decided;
        let outcome = match kind {
            MINT_ACCEPTED => OUTCOME_ALLOWED,
            MINT_REJECTED => OUTCOME_DENIED_BASE + 60 + u16::from(violation),
            MINT_NOT_ISSUED => OUTCOME_DENIED_BASE + 59,
            _ => OUTCOME_DENIED_BASE + 58,
        };
        let epoch = g.sessions.get(&sid).map_or(0, |s| s.rec.policy_epoch);
        let meta = Meta::new(broker_uid, AuditAction::ProviderMint, sid, epoch, outcome);
        g.commit(
            Event::ProviderMintOutcome {
                time: now,
                operation_id,
                kind,
                violation,
                handle_digest: digest,
                provider_expires_at: expires,
                granted: join_scopes(&granted),
            },
            Some(meta),
        )?;
        let l = g.leases.get_mut(&operation_id).expect("checked");
        l.state = match kind {
            MINT_ACCEPTED => LeaseState::Accepted,
            MINT_REJECTED => LeaseState::Rejected,
            MINT_NOT_ISSUED => LeaseState::NotIssued,
            _ => LeaseState::Unknown,
        };
        l.violation = Violation::from_code(violation);
        l.handle_digest = digest;
        l.provider_expires_at = expires;
        l.granted = granted;
        Ok(verdict)
    }

    /// Phase 3 of an ambiguous mint: the broker reports what `inspect` found.
    /// Only the lease's broker, only for a lease that is still `Unknown` with
    /// no credential known. A found credential is journaled by digest and
    /// expiry and ordered revoked. A provider with none closes the exposure.
    /// A report that learned nothing changes nothing.
    pub fn record_inspect(
        &self,
        broker_uid: u32,
        operation_id: [u8; 16],
        report: InspectReport,
    ) -> Result<InspectVerdict, Refusal> {
        let mut g = self.guard()?;
        g.require_normal()?;
        let Some(l) = g.leases.get(&operation_id) else {
            return Err(pf(ProviderFault::UnknownOperation));
        };
        if l.broker_uid != broker_uid {
            return Err(pf(ProviderFault::UnknownOperation));
        }
        if l.state != LeaseState::Unknown || l.handle_digest != [0; 32] {
            return Err(Refusal::Replay);
        }
        let (sid, latest) = (l.session_id, l.provider_expires_at);
        let Some((_, caps)) = g.caps_for(broker_uid) else {
            return Err(pf(ProviderFault::Unsupported));
        };
        let now = g.now()?;
        let (kind, digest, expires, outcome, verdict) = match report {
            InspectReport::Unknown => {
                return Ok(InspectVerdict::Unknown {
                    exposure_until: latest,
                })
            }
            InspectReport::NotIssued => (
                MINT_NOT_ISSUED,
                [0; 32],
                0,
                OUTCOME_DENIED_BASE + 59,
                InspectVerdict::Closed,
            ),
            InspectReport::Issued {
                handle_digest,
                provider_expires_at,
            } => {
                if handle_digest == [0; 32] {
                    return Err(pf(ProviderFault::BadRequest));
                }
                let verdict = if now >= provider_expires_at {
                    InspectVerdict::Closed
                } else if caps.revocation == RevocationMode::Supported {
                    InspectVerdict::Revoke {
                        exposure_until: provider_expires_at,
                    }
                } else {
                    InspectVerdict::Unknown {
                        exposure_until: provider_expires_at,
                    }
                };
                (
                    MINT_UNKNOWN,
                    handle_digest,
                    provider_expires_at,
                    OUTCOME_DENIED_BASE + 57,
                    verdict,
                )
            }
        };
        let epoch = g.sessions.get(&sid).map_or(0, |s| s.rec.policy_epoch);
        let meta = Meta::new(broker_uid, AuditAction::ProviderMint, sid, epoch, outcome);
        g.commit(
            Event::ProviderMintOutcome {
                time: now,
                operation_id,
                kind,
                violation: 0,
                handle_digest: digest,
                provider_expires_at: expires,
                granted: String::new(),
            },
            Some(meta),
        )?;
        let l = g.leases.get_mut(&operation_id).expect("checked");
        if kind == MINT_NOT_ISSUED {
            l.state = LeaseState::NotIssued;
        }
        l.handle_digest = digest;
        l.provider_expires_at = expires;
        Ok(verdict)
    }

    /// Revocations `broker_uid` must carry out now: credentials whose session
    /// ended, that were explicitly ordered, that a failed attempt left, or
    /// that were rejected after the provider had issued them.
    pub fn pending_revocations(&self, broker_uid: u32) -> Result<Vec<RevokeOrder>, Refusal> {
        let g = self.guard()?;
        if !g.cfg.brokers.contains_key(&broker_uid) {
            return Err(Refusal::Unauthorized);
        }
        let now = g.revoke_now();
        let Some((_, caps)) = g.caps_for(broker_uid) else {
            return Ok(Vec::new());
        };
        let mut out: Vec<RevokeOrder> = g
            .leases
            .iter()
            .filter(|(_, l)| l.broker_uid == broker_uid && Inner::revocable(l, &caps, now))
            .filter(|(_, l)| {
                let wanted = matches!(l.state, LeaseState::Rejected | LeaseState::Unknown)
                    || matches!(l.revoke, RevokeState::Ordered | RevokeState::Failed)
                    || g.session_over(&l.session_id, now);
                wanted && l.revoke != RevokeState::Pending
            })
            .map(|(op, l)| RevokeOrder {
                operation_id: *op,
                handle_digest: l.handle_digest,
            })
            .collect();
        out.sort_by_key(|o| o.operation_id);
        Ok(out)
    }

    /// Asks for an individual revocation. Allowed for the session's principal,
    /// the lease's broker and a listed responder. It only reduces authority, so
    /// it does not need the runtime to be `Normal`. For an identity whose
    /// revocation is unsupported it records that, and nothing else.
    pub fn request_revoke(&self, actor_uid: u32, operation_id: [u8; 16]) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        let Some(l) = g.leases.get(&operation_id) else {
            return Err(pf(ProviderFault::UnknownOperation));
        };
        let allowed = actor_uid == l.owner_uid
            || actor_uid == l.broker_uid
            || g.cfg.responders.contains(&actor_uid);
        if !allowed {
            // Same answer as for a missing operation.
            return Err(pf(ProviderFault::UnknownOperation));
        }
        if !Inner::lease_has_credential(l) {
            return Err(pf(ProviderFault::UnknownOperation));
        }
        let (sid, broker_uid, current) = (l.session_id, l.broker_uid, l.revoke);
        if !matches!(current, RevokeState::None | RevokeState::Failed) {
            return Ok(());
        }
        let supported = g
            .caps_for(broker_uid)
            .is_some_and(|c| c.1.revocation == RevocationMode::Supported);
        let (code, state) = if supported {
            (REVOKE_ORDERED, RevokeState::Ordered)
        } else {
            (REVOKE_UNSUPPORTED, RevokeState::Unsupported)
        };
        g.record_revoke_event(actor_uid, sid, operation_id, code, state)
    }

    /// The broker reports a revocation attempt. Only the lease's broker may,
    /// only for a lease with an order, and `Confirmed` only where the identity
    /// supports revocation.
    pub fn record_revoke(
        &self,
        broker_uid: u32,
        operation_id: [u8; 16],
        outcome: RevokeOutcome,
    ) -> Result<(), Refusal> {
        let mut g = self.guard()?;
        let Some(l) = g.leases.get(&operation_id) else {
            return Err(pf(ProviderFault::UnknownOperation));
        };
        if l.broker_uid != broker_uid {
            return Err(pf(ProviderFault::UnknownOperation));
        }
        let Some((_, caps)) = g.caps_for(broker_uid) else {
            return Err(pf(ProviderFault::Unsupported));
        };
        if !Inner::lease_has_credential(l) {
            return Err(pf(ProviderFault::NotOrdered));
        }
        if matches!(l.revoke, RevokeState::Confirmed | RevokeState::Unsupported) {
            return Err(Refusal::Replay);
        }
        let now = g.revoke_now();
        let ordered = matches!(l.state, LeaseState::Rejected | LeaseState::Unknown)
            || l.revoke != RevokeState::None
            || g.session_over(&l.session_id, now);
        if !ordered {
            return Err(pf(ProviderFault::NotOrdered));
        }
        if caps.revocation == RevocationMode::Unsupported
            && !matches!(outcome, RevokeOutcome::Unsupported)
        {
            return Err(pf(ProviderFault::RevocationUnsupported));
        }
        let sid = l.session_id;
        let (code, state) = match outcome {
            RevokeOutcome::Confirmed => (REVOKE_CONFIRMED, RevokeState::Confirmed),
            RevokeOutcome::Pending => (REVOKE_PENDING, RevokeState::Pending),
            RevokeOutcome::Unsupported => (REVOKE_UNSUPPORTED, RevokeState::Unsupported),
            // A lease has no residual state: nothing is claimed.
            RevokeOutcome::Failed | RevokeOutcome::Residual => (REVOKE_FAILED, RevokeState::Failed),
        };
        g.record_revoke_event(broker_uid, sid, operation_id, code, state)
    }

    /// The provider leases `actor_uid` may see: its own as the session's
    /// principal, the ones its broker holds, and every lease for a responder
    /// or an administrator. Ordered by operation id.
    pub fn provider_leases_for(&self, actor_uid: u32) -> Result<Vec<LeaseStatus>, Refusal> {
        let g = self.guard()?;
        let all = g.cfg.responders.contains(&actor_uid) || g.cfg.admins.contains(&actor_uid);
        let mut out: Vec<LeaseStatus> = g
            .leases
            .iter()
            .filter(|(_, l)| all || l.owner_uid == actor_uid || l.broker_uid == actor_uid)
            .map(|(op, l)| g.lease_status(op, l))
            .collect();
        out.sort_by_key(|s| s.operation_id);
        Ok(out)
    }

    /// Every provider lease, ordered by operation id.
    pub fn provider_leases(&self) -> Result<Vec<LeaseStatus>, Refusal> {
        let g = self.guard()?;
        let mut out: Vec<LeaseStatus> = g
            .leases
            .iter()
            .map(|(op, l)| g.lease_status(op, l))
            .collect();
        out.sort_by_key(|s| s.operation_id);
        Ok(out)
    }
}

impl Inner {
    fn record_revoke_event(
        &mut self,
        actor: u32,
        session_id: [u8; 16],
        operation_id: [u8; 16],
        code: u8,
        state: RevokeState,
    ) -> Result<(), Refusal> {
        let now = self.revoke_now();
        let epoch = self
            .sessions
            .get(&session_id)
            .map_or(0, |s| s.rec.policy_epoch);
        let meta = Meta::new(
            actor,
            AuditAction::ProviderRevoke,
            session_id,
            epoch,
            OUTCOME_ALLOWED,
        );
        self.commit(
            Event::ProviderRevoke {
                time: now,
                operation_id,
                actor_uid: actor,
                status: code,
            },
            Some(meta),
        )?;
        if let Some(l) = self.leases.get_mut(&operation_id) {
            l.revoke = state;
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-defeat-provider-validator"))]
    fn defeat_validator(&self) -> bool {
        self.cfg.defeat_provider_validator
    }

    #[cfg(not(any(test, feature = "test-defeat-provider-validator")))]
    fn defeat_validator(&self) -> bool {
        false
    }
}

/// Why [`issue_with_adapter`] gave no credential.
#[derive(Debug, PartialEq, Eq)]
pub enum IssueError {
    /// Core refused. Nothing reached the provider.
    Refused(Refusal),
    /// The provider issued nothing.
    NotIssued,
    /// The outcome is unknown. Core recorded the exposure window.
    Unknown { exposure_until: u64 },
    /// Core rejected the provider's grant. A revocation was attempted when a
    /// credential existed. `revoke` is its outcome.
    Rejected {
        violation: Violation,
        revoke: Option<RevokeOutcome>,
    },
}

/// Broker-side helper that runs both phases against `adapter`. It stands in
/// for the broker process: core never calls an adapter. Any failure after the
/// provider issued a credential triggers a revocation attempt, so a credential
/// that core did not accept is not left usable when the provider can revoke.
pub fn issue_with_adapter(
    rt: &Runtime,
    adapter: &dyn ProviderAdapter,
    broker_uid: u32,
    session_id: [u8; 16],
    req: MintRequest,
    live: Liveness,
) -> Result<IssuedCredential, IssueError> {
    let intent = rt
        .begin_mint(broker_uid, session_id, req, live)
        .map_err(IssueError::Refused)?;
    let op = intent.operation_id;
    let grant = match adapter.mint(&intent) {
        Ok(g) => g,
        Err(e) => {
            let result = match e {
                ProviderError::NotIssued => MintResult::NotIssued,
                ProviderError::Ambiguous => MintResult::Ambiguous,
            };
            return match rt.complete_mint(broker_uid, op, result) {
                Ok(MintVerdict::Unknown { exposure_until }) => {
                    Err(IssueError::Unknown { exposure_until })
                }
                Ok(_) => Err(IssueError::NotIssued),
                Err(r) => Err(IssueError::Refused(r)),
            };
        }
    };
    let report = grant.report();
    match rt.complete_mint(broker_uid, op, MintResult::Minted(report)) {
        Ok(MintVerdict::Accepted {
            local_expires_at,
            provider_expires_at,
        }) => Ok(IssuedCredential {
            operation_id: op,
            session_id,
            local_expires_at,
            provider_expires_at,
            granted_scopes: grant.granted_scopes.clone(),
            secret: grant.secret,
            handle: grant.handle,
        }),
        Ok(MintVerdict::Rejected {
            violation,
            revoke_required,
        }) => {
            // Best effort, even when core cannot track it: the credential
            // exists and core did not accept it.
            let revoke = (!grant.handle.is_empty()).then(|| {
                let o = adapter.revoke(&grant.handle, &op);
                if revoke_required {
                    let _ = rt.record_revoke(broker_uid, op, o);
                }
                o
            });
            Err(IssueError::Rejected { violation, revoke })
        }
        Ok(_) => Err(IssueError::NotIssued),
        Err(r) => {
            // Core recorded nothing. The credential is unusable to us.
            let _ = adapter.revoke(&grant.handle, &op);
            Err(IssueError::Refused(r))
        }
    }
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;
