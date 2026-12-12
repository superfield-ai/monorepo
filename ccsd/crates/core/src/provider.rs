//! Provider broker contract (ADR 0002): typed mint and revoke, the response
//! validator, and the broker-side adapter trait.
//!
//! This module is pure. It has no network code, no clock and no access to the
//! vault or the journal. [`Runtime`](crate::runtime::Runtime) owns the lifecycle
//! (`begin_mint`, `complete_mint`, `pending_revocations`, `record_revoke`).
//!
//! Boundary, from ADR 0002 and architecture section 4:
//!
//! * Core never sees a minted credential. The broker keeps the secret and the
//!   provider handle. Core receives a [`MintReport`], a normalized result with
//!   no secret bytes and only a digest of the handle, and checks it against the
//!   intent it reserved ([`validate_report`]).
//! * Core never exports a root. Issuance does not open the vault value.
//! * Nothing here formats secret bytes. [`ProviderGrant`] and [`IssuedCredential`]
//!   are not `Clone`, zeroize on drop and print `<redacted>`.
//! * Provider and local expiry are separate. A provider window longer than the
//!   one reserved is rejected. It is never truncated or relabeled.
//!
//! Real provider adapters: the Forgejo access token adapter
//! (`provider_forgejo.rs`) is proven against a real local Forgejo at the tier
//! local-forge-provider. The GitHub App installation token path of ADR 0002 is
//! built in `provider_github.rs`, with its App JWT signed by core in
//! `app_jwt.rs`, and proven against a fixture only. `inspect` reconciliation of an ambiguous mint is the optional
//! [`ProviderAdapter::inspect`] below, proven against the fixture only. The optional
//! `stage_rotation`, `canary` and `retire` operations (ADR 0007) have a
//! default body that reports `Unsupported`: an adapter that does not implement
//! them cannot rotate, and core refuses its rotation by name. No real adapter
//! implements them yet.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// Most scopes one request may name.
pub const MAX_SCOPES: usize = 64;
/// Longest scope string, in bytes.
pub const MAX_SCOPE_LEN: usize = 128;
/// Longest provider handle a broker may hold.
pub const MAX_HANDLE_LEN: usize = 4096;
/// Seconds a broker has to finish a mint after core reserved it.
pub const MINT_DEADLINE_SECS: u64 = 10;
/// Most provider leases one session may hold.
pub const MAX_LEASES_PER_SESSION: usize = 16;
/// Most provider leases the runtime keeps.
pub const MAX_LEASES: usize = 65_536;

/// Whether the provider can revoke an individual credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevocationMode {
    /// A tested adapter revokes one credential. Outcomes are still reported
    /// per call and may be `Pending` or `Failed`.
    Supported,
    /// The provider offers no individual revocation (for example AWS STS).
    /// A copied credential stays valid until `provider_expires_at`.
    Unsupported,
}

/// What core is configured to believe about one provider identity. Core does
/// not talk to the provider, so these are operator-configured bounds that the
/// request and the report are both checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCapabilities {
    /// Scopes this identity may ever be asked for.
    pub scopes: BTreeSet<String>,
    pub min_lifetime_secs: u64,
    pub max_lifetime_secs: u64,
    pub revocation: RevocationMode,
}

/// What core reserved. The broker mints exactly this, no more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintIntent {
    pub operation_id: [u8; 16],
    pub session_id: [u8; 16],
    pub identity: String,
    pub path: String,
    pub scopes: BTreeSet<String>,
    pub requested_upstream_secs: u64,
    /// Core clock when the intent became durable.
    pub issued_at: u64,
    /// The broker must finish by here. A later completion is rejected.
    pub deadline: u64,
}

/// Whether the provider itself told the broker which scopes it granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeAssurance {
    /// The provider response named the granted scopes.
    Verified,
    /// The adapter could not observe the grant. Core rejects it.
    Unverified,
}

/// A broker's normalized result. It holds no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintReport {
    pub granted_scopes: BTreeSet<String>,
    pub provider_expires_at: u64,
    pub handle_digest: [u8; 32],
    pub scope_assurance: ScopeAssurance,
}

/// A broker's account of a mint, as core receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MintResult {
    Minted(MintReport),
    /// The provider definitely did not issue (refused, or unreachable before
    /// the request was sent).
    NotIssued,
    /// A timeout or cut connection. A credential may exist and nobody holds it.
    Ambiguous,
}

/// Why core rejected a report. Stored in the journal as its code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Violation {
    /// Granted scopes are not a subset of the reserved scopes.
    ScopeBroader = 1,
    ScopeUnverified = 2,
    /// `provider_expires_at` is later than now plus the reserved lifetime.
    ExpiryTooLong = 3,
    /// Already expired when core saw it.
    AlreadyExpired = 4,
    /// Lifetime beyond the identity's configured maximum.
    ExpiryBeyondCapability = 5,
    /// Completed after the deadline.
    Late = 6,
    /// Nothing was granted.
    EmptyGrant = 7,
    /// No handle digest, so the credential could never be revoked or matched.
    NoHandle = 8,
    /// The session ended, was denied, or changed policy epoch while the
    /// broker was calling the provider.
    SessionEnded = 9,
}

impl Violation {
    pub fn from_code(c: u8) -> Option<Violation> {
        Some(match c {
            1 => Violation::ScopeBroader,
            2 => Violation::ScopeUnverified,
            3 => Violation::ExpiryTooLong,
            4 => Violation::AlreadyExpired,
            5 => Violation::ExpiryBeyondCapability,
            6 => Violation::Late,
            7 => Violation::EmptyGrant,
            8 => Violation::NoHandle,
            9 => Violation::SessionEnded,
            _ => return None,
        })
    }
}

/// The response validator. `now` is core's clock at completion.
///
/// The expiry bound is `now + requested_upstream_secs`: a credential minted at
/// any moment up to `now` cannot lawfully outlive that. No clock skew is
/// tolerated, which is the fail-closed reading (the canon states none).
pub fn validate_report(
    intent: &MintIntent,
    caps: &ProviderCapabilities,
    report: &MintReport,
    now: u64,
) -> Result<(), Violation> {
    if now > intent.deadline {
        return Err(Violation::Late);
    }
    if report.scope_assurance != ScopeAssurance::Verified {
        return Err(Violation::ScopeUnverified);
    }
    if report.handle_digest == [0; 32] {
        return Err(Violation::NoHandle);
    }
    if report.granted_scopes.is_empty() {
        return Err(Violation::EmptyGrant);
    }
    if !report.granted_scopes.is_subset(&intent.scopes)
        || !report.granted_scopes.is_subset(&caps.scopes)
    {
        return Err(Violation::ScopeBroader);
    }
    if report.provider_expires_at <= now {
        return Err(Violation::AlreadyExpired);
    }
    let remaining = report.provider_expires_at - now;
    if remaining > caps.max_lifetime_secs {
        return Err(Violation::ExpiryBeyondCapability);
    }
    if remaining > intent.requested_upstream_secs {
        return Err(Violation::ExpiryTooLong);
    }
    Ok(())
}

/// True for a scope string core accepts: printable ASCII, no whitespace, no
/// control byte, bounded.
pub fn valid_scope(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_SCOPE_LEN && s.bytes().all(|b| b.is_ascii_graphic())
}

/// Domain-separated digest of a provider handle. The handle may be as
/// sensitive as the credential (GitHub revokes a token by presenting it), so
/// core keeps only this.
pub fn handle_digest(handle: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"ccsd/provider-handle/v1\0");
    h.update(handle);
    h.finalize().into()
}

/// Outcome of a provider revocation call (ADR 0002).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeOutcome {
    Confirmed,
    /// Accepted, propagation not yet observed.
    Pending,
    Unsupported,
    Failed,
    /// New authentication is denied and the server did not show zero open
    /// sessions of the credential. Only a rotation retire answers it
    /// (ADR 0014 section 6). Nothing is claimed as retired.
    Residual,
}

/// Why a broker-side mint did not produce a credential. Carries no text, so a
/// provider error body can never reach a log through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderError {
    /// Definitely not issued.
    NotIssued,
    /// Maybe issued.
    Ambiguous,
}

/// A provider's answer to [`ProviderAdapter::inspect`].
pub enum InspectOutcome {
    /// The operation created a credential. The handle stays in the broker, so
    /// it can revoke the credential. Core gets only the digest and the expiry.
    Issued {
        handle: Zeroizing<Vec<u8>>,
        provider_expires_at: u64,
    },
    /// The provider has no credential for the operation.
    NotIssued,
    /// The inspect failed or timed out: nothing is learned.
    Unknown,
    /// The adapter or the provider cannot be asked.
    Unsupported,
}

impl InspectOutcome {
    /// The secret-free report core records, or `None` when nothing was learned.
    pub fn report(&self) -> Option<InspectReport> {
        match self {
            Self::Issued {
                handle,
                provider_expires_at,
            } if !handle.is_empty() && handle.len() <= MAX_HANDLE_LEN => {
                Some(InspectReport::Issued {
                    handle_digest: handle_digest(handle),
                    provider_expires_at: *provider_expires_at,
                })
            }
            Self::NotIssued => Some(InspectReport::NotIssued),
            _ => None,
        }
    }
}

impl std::fmt::Debug for InspectOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Issued {
                provider_expires_at,
                ..
            } => f
                .debug_struct("Issued")
                .field("handle", &"<redacted>")
                .field("provider_expires_at", provider_expires_at)
                .finish(),
            Self::NotIssued => f.write_str("NotIssued"),
            Self::Unknown => f.write_str("Unknown"),
            Self::Unsupported => f.write_str("Unsupported"),
        }
    }
}

/// What the broker tells core an `inspect` found. No handle, no secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectReport {
    Issued {
        handle_digest: [u8; 32],
        provider_expires_at: u64,
    },
    NotIssued,
    /// Nothing was learned. Core changes nothing.
    Unknown,
}

/// What a provider returned to the broker. The secret and handle stay here.
pub struct ProviderGrant {
    pub secret: Zeroizing<Vec<u8>>,
    pub handle: Zeroizing<Vec<u8>>,
    pub granted_scopes: BTreeSet<String>,
    pub provider_expires_at: u64,
    pub scope_assurance: ScopeAssurance,
}

impl ProviderGrant {
    /// The normalized, secret-free report core validates.
    pub fn report(&self) -> MintReport {
        MintReport {
            granted_scopes: self.granted_scopes.clone(),
            provider_expires_at: self.provider_expires_at,
            handle_digest: if self.handle.is_empty() || self.handle.len() > MAX_HANDLE_LEN {
                [0; 32]
            } else {
                handle_digest(&self.handle)
            },
            scope_assurance: self.scope_assurance,
        }
    }
}

impl std::fmt::Debug for ProviderGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderGrant")
            .field("secret", &"<redacted>")
            .field("handle", &"<redacted>")
            .field("granted_scopes", &self.granted_scopes)
            .field("provider_expires_at", &self.provider_expires_at)
            .finish()
    }
}

/// The broker-side adapter. Implemented by a provider broker process, never by
/// core. `mint` and `revoke` must return within the intent's deadline.
pub trait ProviderAdapter {
    /// Configured bounds for `identity`, or `None` if the adapter has none.
    fn capabilities(&self, identity: &str) -> Option<ProviderCapabilities>;
    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError>;
    fn revoke(&self, handle: &[u8], operation_id: &[u8; 16]) -> RevokeOutcome;

    /// Optional (ADR 0002): after an ambiguous mint, ask the provider whether
    /// the operation created a credential. The default reports
    /// [`InspectOutcome::Unsupported`], which leaves the exposure unknown until
    /// its deadline.
    fn inspect(&self, _operation_id: &[u8; 16]) -> InspectOutcome {
        InspectOutcome::Unsupported
    }

    /// Optional (ADR 0007): after an `inspect` found the candidate a lost
    /// stage created, return its bytes so core can seal them as the staged
    /// candidate. `handle` is what `inspect` returned. The default returns
    /// none, and core then fails the job and has the broker retire the
    /// candidate, because core never holds bytes it did not receive.
    fn candidate_secret(
        &self,
        _order: &RotationCall,
        _handle: &[u8],
    ) -> Option<ccsd_protocol::SecretBytes> {
        None
    }

    /// Optional (ADR 0007): create the candidate root `order.new_version` at
    /// the provider while `order.old_version` stays the active one. The
    /// candidate's secret returns once, with the digest of its handle, to the
    /// broker, which sends it to core. The default reports
    /// [`StageOutcome::Unsupported`].
    fn stage_rotation(&self, _order: &RotationCall) -> StageOutcome {
        StageOutcome::Unsupported
    }

    /// Optional (ADR 0007): a bounded, non-destructive check that the staged
    /// candidate works, specified by reviewed adapter code and never by an
    /// arbitrary command. The default reports [`CanaryOutcome::Unsupported`].
    fn canary(&self, _order: &RotationCall) -> CanaryOutcome {
        CanaryOutcome::Unsupported
    }

    /// Optional (ADR 0007): retire `order.old_version` (after activation), or
    /// quarantine or revoke the candidate `order.new_version` (after a failed
    /// canary), as `order.target` says. The default reports
    /// [`RevokeOutcome::Unsupported`].
    fn retire(&self, _order: &RotationCall) -> RevokeOutcome {
        RevokeOutcome::Unsupported
    }
}

/// Which root a [`ProviderAdapter::retire`] call is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireTarget {
    /// The previous root, after the new one is active.
    Old,
    /// The candidate, after its canary failed or the job was aborted.
    Candidate,
}

/// What core ordered for one rotation step. Holds versions and a digest, never
/// a secret or a handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationCall {
    pub job_id: [u8; 16],
    pub operation_id: [u8; 16],
    pub identity: String,
    pub path: String,
    pub old_version: u64,
    pub new_version: u64,
    /// Digest of the staged candidate's handle, zeros before staging.
    pub candidate: [u8; 32],
    pub target: RetireTarget,
    pub deadline: u64,
}

/// A provider's answer to [`ProviderAdapter::stage_rotation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageOutcome {
    /// `candidate` is the digest of the provider's handle. `secret` is the
    /// new root's bytes: the broker sends them to core (wire type 111), whose
    /// vault holds them as a non-issuing candidate. Its `Debug` is redacted.
    Staged {
        candidate: [u8; 32],
        secret: ccsd_protocol::SecretBytes,
    },
    /// The adapter does not implement rotation.
    Unsupported,
    /// Definitely nothing was staged.
    Failed,
    /// A timeout or a cut connection. A candidate may exist.
    Ambiguous,
}

/// A provider's answer to [`ProviderAdapter::canary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanaryOutcome {
    Passed,
    /// The candidate was checked and does not work.
    Failed,
    Unsupported,
    Ambiguous,
}

/// A credential delivered to the broker after core accepted the report. Never
/// `Clone`, zeroized on drop, printed as `<redacted>`.
pub struct IssuedCredential {
    pub operation_id: [u8; 16],
    pub session_id: [u8; 16],
    /// Local authority ends here (the session expiry).
    pub local_expires_at: u64,
    /// The provider credential may stay valid until here. It is not shortened.
    pub provider_expires_at: u64,
    pub granted_scopes: BTreeSet<String>,
    pub(crate) secret: Zeroizing<Vec<u8>>,
    pub(crate) handle: Zeroizing<Vec<u8>>,
}

impl IssuedCredential {
    pub fn expose_secret(&self) -> &[u8] {
        &self.secret
    }

    pub fn handle(&self) -> &[u8] {
        &self.handle
    }
}

impl std::fmt::Debug for IssuedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedCredential")
            .field("local_expires_at", &self.local_expires_at)
            .field("provider_expires_at", &self.provider_expires_at)
            .field("granted_scopes", &self.granted_scopes)
            .field("secret", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn caps() -> ProviderCapabilities {
        ProviderCapabilities {
            scopes: set(&["contents:read", "issues:read"]),
            min_lifetime_secs: 60,
            max_lifetime_secs: 3600,
            revocation: RevocationMode::Supported,
        }
    }

    fn intent() -> MintIntent {
        MintIntent {
            operation_id: [1; 16],
            session_id: [2; 16],
            identity: "prov".into(),
            path: "/app/key".into(),
            scopes: set(&["contents:read"]),
            requested_upstream_secs: 300,
            issued_at: 1000,
            deadline: 1010,
        }
    }

    fn report() -> MintReport {
        MintReport {
            granted_scopes: set(&["contents:read"]),
            provider_expires_at: 1300,
            handle_digest: handle_digest(b"h"),
            scope_assurance: ScopeAssurance::Verified,
        }
    }

    #[test]
    fn exact_grant_passes() {
        assert_eq!(validate_report(&intent(), &caps(), &report(), 1000), Ok(()));
    }

    type Mutation = Box<dyn Fn(&mut MintReport)>;

    #[test]
    fn every_violation_is_detected() {
        let i = intent();
        let c = caps();
        let cases: Vec<(Mutation, u64, Violation)> = vec![
            (
                Box::new(|r| {
                    r.granted_scopes.insert("issues:read".into());
                }),
                1000,
                Violation::ScopeBroader,
            ),
            (
                Box::new(|r| {
                    r.granted_scopes = set(&["admin:all"]);
                }),
                1000,
                Violation::ScopeBroader,
            ),
            (
                Box::new(|r| r.scope_assurance = ScopeAssurance::Unverified),
                1000,
                Violation::ScopeUnverified,
            ),
            (
                Box::new(|r| r.provider_expires_at = 1301),
                1000,
                Violation::ExpiryTooLong,
            ),
            (
                Box::new(|r| r.provider_expires_at = 5000),
                1000,
                Violation::ExpiryBeyondCapability,
            ),
            (
                Box::new(|r| r.provider_expires_at = 1000),
                1000,
                Violation::AlreadyExpired,
            ),
            (Box::new(|_| {}), 1011, Violation::Late),
            (
                Box::new(|r| r.granted_scopes.clear()),
                1000,
                Violation::EmptyGrant,
            ),
            (
                Box::new(|r| r.handle_digest = [0; 32]),
                1000,
                Violation::NoHandle,
            ),
        ];
        for (mutate, now, want) in cases {
            let mut r = report();
            mutate(&mut r);
            assert_eq!(validate_report(&i, &c, &r, now), Err(want));
        }
    }

    #[test]
    fn a_narrower_grant_is_accepted() {
        let mut i = intent();
        i.scopes = set(&["contents:read", "issues:read"]);
        assert_eq!(validate_report(&i, &caps(), &report(), 1000), Ok(()));
    }

    #[test]
    fn violation_codes_round_trip() {
        for c in 1..=9u8 {
            assert_eq!(Violation::from_code(c).unwrap() as u8, c);
        }
        assert_eq!(Violation::from_code(0), None);
        assert_eq!(Violation::from_code(10), None);
    }

    #[test]
    fn debug_output_never_shows_secret_or_handle() {
        let g = ProviderGrant {
            secret: Zeroizing::new(b"SECRET-MARKER".to_vec()),
            handle: Zeroizing::new(b"HANDLE-MARKER".to_vec()),
            granted_scopes: set(&["a"]),
            provider_expires_at: 5,
            scope_assurance: ScopeAssurance::Verified,
        };
        let s = format!("{g:?}");
        assert!(!s.contains("SECRET-MARKER") && !s.contains("HANDLE-MARKER"));
        assert!(!format!("{:?}", g.report()).contains("HANDLE-MARKER"));
    }

    #[test]
    fn scope_strings_are_bounded_and_printable() {
        assert!(valid_scope("contents:read"));
        assert!(!valid_scope(""));
        assert!(!valid_scope("a b"));
        assert!(!valid_scope("a\nb"));
        assert!(!valid_scope(&"x".repeat(MAX_SCOPE_LEN + 1)));
    }
}
