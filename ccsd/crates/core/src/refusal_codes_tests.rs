//! Every `RuntimeRefused.code` is unique (feature
//! `ccsd-refusal-wire-codes-are-unique`).
//!
//! Refusal codes are a different number space from wire message types: the
//! static secret messages are types 58 to 60, and a refusal may use 58 to 60
//! as a code. Each helper below matches its enum without a wildcard, so a new
//! variant fails to compile until it is listed here and gets a code.

use std::collections::BTreeMap;

use crate::approval::ApprovalFault;
use crate::binding::BindFault;
use crate::policy::{Denial, PolicyError};
use crate::runtime::code_map;
use crate::runtime::{
    AppJwtFault, FenceFault, MonitorFault, OverlapShortfall, ProviderFault, ProxyFault, Refusal,
    RotationFault, ScheduleFault, State, SyncFault,
};
use crate::vault::VaultFault;

fn proxy_faults() -> Vec<ProxyFault> {
    use ProxyFault::*;
    let all = vec![
        NoAdapter,
        AdapterMismatch,
        UnknownRequest,
        UnknownSource,
        TooManyOpen,
    ];
    for f in &all {
        match f {
            NoAdapter | AdapterMismatch | UnknownRequest | UnknownSource | TooManyOpen => {}
        }
    }
    all
}

fn monitor_faults() -> Vec<MonitorFault> {
    use MonitorFault::*;
    let all = vec![
        UnknownSource,
        NotDurable,
        CursorRegressed,
        StaleGeneration,
        TooManyIncidents,
        UnknownGapKind,
    ];
    for f in &all {
        match f {
            UnknownSource | NotDurable | CursorRegressed | StaleGeneration | TooManyIncidents
            | UnknownGapKind => {}
        }
    }
    all
}

fn app_jwt_faults() -> Vec<AppJwtFault> {
    use AppJwtFault::*;
    let all = vec![
        NotAppJwt,
        WrongApp,
        BadLifetime,
        NoKey,
        NoMintInProgress,
        BadKey,
    ];
    for f in &all {
        match f {
            NotAppJwt | WrongApp | BadLifetime | NoKey | NoMintInProgress | BadKey => {}
        }
    }
    all
}

fn rotation_faults() -> Vec<RotationFault> {
    use RotationFault::*;
    let all = vec![
        Unsupported,
        ConcurrentRotation,
        UnknownJob,
        UnknownLease,
        BadState,
        StepPending,
        UnexpectedReport,
        TierNotSupported,
        BadDeadline,
        TooManyJobs,
        Late,
        NotAbortable,
        NoCandidate,
        CandidateMissing,
        LeasesOutstanding,
        RetryExhausted,
        RetryForbidden,
        WrongStep,
        NotTier2,
        OverlapCapMissing,
        OverlapCapTooLarge,
    ];
    for f in &all {
        match f {
            Unsupported | ConcurrentRotation | UnknownJob | UnknownLease | BadState
            | StepPending | UnexpectedReport | TierNotSupported | BadDeadline | TooManyJobs
            | Late | NotAbortable | NoCandidate | CandidateMissing | LeasesOutstanding
            | RetryExhausted | RetryForbidden | WrongStep | NotTier2 | OverlapCapMissing
            | OverlapCapTooLarge => {}
        }
    }
    all
}

fn schedule_faults() -> Vec<ScheduleFault> {
    use ScheduleFault::*;
    let all = vec![
        UnsupportedAdapter,
        NoRetirement,
        Tier2NeedsQuorum,
        BadSchedule,
        NoSuchSecret,
    ];
    for f in &all {
        match f {
            UnsupportedAdapter | NoRetirement | Tier2NeedsQuorum | BadSchedule | NoSuchSecret => {}
        }
    }
    all
}

fn approval_faults() -> Vec<ApprovalFault> {
    use ApprovalFault::*;
    let all = vec![
        Malformed,
        PayloadMismatch,
        Expired,
        BadWindow,
        UnknownApprover,
        RevokedOrWrongKey,
        BadSignature,
        MixedRequest,
        SelfApproval,
        BelowQuorum,
        BadRoster,
        HardwareUnsupported,
        RosterEpochMismatch,
        NoRoster,
        StalePrecondition,
        Replayed,
        NotPending,
        UnsupportedAction,
        BadPayload,
        PossessionMissing,
    ];
    for f in &all {
        match f {
            Malformed | PayloadMismatch | Expired | BadWindow | UnknownApprover
            | RevokedOrWrongKey | BadSignature | MixedRequest | SelfApproval | BelowQuorum
            | BadRoster | HardwareUnsupported | RosterEpochMismatch | NoRoster
            | StalePrecondition | Replayed | NotPending | UnsupportedAction | BadPayload
            | PossessionMissing => {}
        }
    }
    all
}

fn provider_faults() -> Vec<ProviderFault> {
    use ProviderFault::*;
    let all = vec![
        Unsupported,
        BadRequest,
        ScopeNotSupported,
        LifetimeNotSupported,
        ExposureNotExplicit,
        UnknownOutcomePending,
        TooManyLeases,
        UnknownOperation,
        NotOrdered,
        RevocationUnsupported,
    ];
    for f in &all {
        match f {
            Unsupported
            | BadRequest
            | ScopeNotSupported
            | LifetimeNotSupported
            | ExposureNotExplicit
            | UnknownOutcomePending
            | TooManyLeases
            | UnknownOperation
            | NotOrdered
            | RevocationUnsupported => {}
        }
    }
    all
}

fn fence_faults() -> Vec<FenceFault> {
    use FenceFault::*;
    let all = vec![
        Fenced,
        OldIncarnation,
        Blocked,
        Evidence(crate::fencing::EvidenceRefusal::BadSignature),
        HardenedRefusesUnfenced,
        Backend,
        Corrupt,
        NotConfigured,
        BadEvidence,
    ];
    for f in &all {
        match f {
            Fenced
            | OldIncarnation
            | Blocked
            | Evidence(_)
            | HardenedRefusesUnfenced
            | Backend
            | Corrupt
            | NotConfigured
            | BadEvidence => {}
        }
    }
    all
}

/// Every refusal core can send, one value per code the variant can take.
fn every_refusal() -> Vec<Refusal> {
    let mut v = vec![
        Refusal::Unauthorized,
        Refusal::State(State::Stopped),
        Refusal::NoPolicy,
        Refusal::Policy(Denial::ExplicitDeny),
        Refusal::BadPolicy(PolicyError::Version),
        Refusal::WrongStore,
        Refusal::BindingMismatch,
        Refusal::RenewTooEarly,
        Refusal::NotRenewable,
        Refusal::PolicyRegression,
        Refusal::QuorumRequired,
        Refusal::UnknownSession,
        Refusal::Denied,
        Refusal::Expired,
        Refusal::Replay,
        Refusal::StaleEpoch,
        Refusal::StaleLiveness,
        Refusal::IncarnationMismatch,
        Refusal::ClockRollback,
        Refusal::Vault(VaultFault::NotInitialized),
        Refusal::DevelopmentOnly,
        Refusal::AuditDeadline,
        Refusal::Receipt(crate::receipt::Rejection::BadSignature),
        Refusal::SourcePaused,
        Refusal::SourceFrozen,
        Refusal::Provider(ProviderFault::BadRequest),
        Refusal::SigningKey(crate::signing_keys::SigningKeyFault::BadName),
        Refusal::Unavailable,
        Refusal::JournalFault,
        Refusal::NoIncidentBlock,
        Refusal::SigningSummaryUnwritten,
        Refusal::StoreFormatUnsupported,
    ];
    v.extend(proxy_faults().into_iter().map(Refusal::Proxy));
    v.extend(monitor_faults().into_iter().map(Refusal::Monitor));
    v.extend(app_jwt_faults().into_iter().map(Refusal::AppJwt));
    v.extend(rotation_faults().into_iter().map(Refusal::Rotation));
    v.push(Refusal::OverlapShort(OverlapShortfall {
        lease: [1; 16],
        residual_secs: 9,
        cap_secs: 3,
        shortfall_secs: 6,
        advice: "x",
    }));
    v.extend(approval_faults().into_iter().map(Refusal::Approval));
    v.extend(schedule_faults().into_iter().map(Refusal::Schedule));
    v.extend(fence_faults().into_iter().map(Refusal::Fence));
    v.extend(SyncFault::ALL.into_iter().map(Refusal::Sync));
    // Exhaustive: a new variant is a compile error here until it is listed.
    for r in &v {
        match r {
            Refusal::Unauthorized
            | Refusal::State(_)
            | Refusal::NoPolicy
            | Refusal::Policy(_)
            | Refusal::BadPolicy(_)
            | Refusal::WrongStore
            | Refusal::BindingMismatch
            | Refusal::RenewTooEarly
            | Refusal::NotRenewable
            | Refusal::PolicyRegression
            | Refusal::QuorumRequired
            | Refusal::UnknownSession
            | Refusal::Denied
            | Refusal::Expired
            | Refusal::Replay
            | Refusal::StaleEpoch
            | Refusal::StaleLiveness
            | Refusal::IncarnationMismatch
            | Refusal::ClockRollback
            | Refusal::Vault(_)
            | Refusal::Proxy(_)
            | Refusal::SourcePaused
            | Refusal::SourceFrozen
            | Refusal::Monitor(_)
            | Refusal::Provider(_)
            | Refusal::AppJwt(_)
            | Refusal::Rotation(_)
            | Refusal::Schedule(_)
            | Refusal::OverlapShort(_)
            | Refusal::Approval(_)
            | Refusal::Fence(_)
            | Refusal::Sync(_)
            | Refusal::DevelopmentOnly
            | Refusal::AuditDeadline
            | Refusal::Receipt(_)
            | Refusal::SigningKey(_)
            | Refusal::Unavailable
            | Refusal::JournalFault
            | Refusal::NoIncidentBlock
            | Refusal::SigningSummaryUnwritten
            | Refusal::StoreFormatUnsupported => {}
        }
    }
    v
}

fn bind_faults() -> Vec<BindFault> {
    let all = vec![
        BindFault::NotEnrolled,
        BindFault::SourceUnavailable,
        BindFault::UnknownIncarnation,
        BindFault::NotPrepared,
        BindFault::StaleObservation,
        BindFault::Mismatch,
        BindFault::IncompleteIdentity,
        BindFault::PresentRefused(String::new()),
        BindFault::NoAccountServer { peer_uid: 0 },
        BindFault::NotInAccount { peer_uid: 0 },
    ];
    for f in &all {
        match f {
            BindFault::NotEnrolled
            | BindFault::SourceUnavailable
            | BindFault::UnknownIncarnation
            | BindFault::NotPrepared
            | BindFault::StaleObservation
            | BindFault::Mismatch
            | BindFault::IncompleteIdentity
            | BindFault::PresentRefused(_)
            | BindFault::NoAccountServer { .. }
            | BindFault::NotInAccount { .. }
            | BindFault::Runtime(_) => {}
        }
    }
    all
}

#[test]
fn every_refusal_and_bind_fault_has_its_own_wire_code() {
    let mut seen: BTreeMap<u16, String> = BTreeMap::new();
    let mut put = |code: u16, who: String| {
        if let Some(other) = seen.insert(code, who.clone()) {
            panic!("wire code {code} is used by both {other} and {who}");
        }
    };
    for r in every_refusal() {
        put(r.code(), format!("{r:?}"));
    }
    // Every other fault of a family that maps one code per fault, and the
    // provider faults, which share their family's one code.
    for f in provider_faults() {
        assert_eq!(Refusal::Provider(f).code(), code_map::PROVIDER, "{f:?}");
    }
    for f in bind_faults() {
        put(f.code(), format!("{f:?}"));
    }
}

#[test]
fn the_family_counts_match_the_fault_enums() {
    // The last variant's index plus one is the count the const assertions use.
    assert_eq!(
        ProxyFault::TooManyOpen as u16 + 1,
        code_map::PROXY_COUNT,
        "ProxyFault grew: raise PROXY_COUNT and check the ranges"
    );
    assert_eq!(
        MonitorFault::UnknownGapKind as u16 + 1,
        code_map::MONITOR_COUNT,
        "MonitorFault grew: raise MONITOR_COUNT and check the ranges"
    );
    assert_eq!(
        AppJwtFault::BadKey as u16 + 1,
        code_map::APP_JWT_COUNT,
        "AppJwtFault grew: raise APP_JWT_COUNT and check the ranges"
    );
    assert_eq!(app_jwt_faults().len() as u16, code_map::APP_JWT_COUNT);
    assert_eq!(
        RotationFault::NotTier2 as u16 + 1,
        code_map::ROTATION_COUNT,
        "RotationFault grew: raise ROTATION_COUNT and check the ranges"
    );
    assert_eq!(
        rotation_faults().len() as u16,
        code_map::ROTATION_COUNT + code_map::ROTATION_OVERLAP_COUNT
    );
    assert_eq!(
        ScheduleFault::NoSuchSecret as u16 + 1,
        code_map::SCHEDULE_COUNT,
        "ScheduleFault grew: raise ScheduleFault::COUNT"
    );
    assert_eq!(schedule_faults().len() as u16, code_map::SCHEDULE_COUNT);
    assert_eq!(
        ApprovalFault::PossessionMissing as u16 + 1,
        code_map::APPROVAL_COUNT,
        "ApprovalFault grew: raise ApprovalFault::COUNT and check the ranges"
    );
    assert_eq!(approval_faults().len() as u16, code_map::APPROVAL_COUNT);
    for f in approval_faults() {
        let c = Refusal::Approval(f).code();
        assert!(
            (code_map::APPROVAL_BASE..code_map::APPROVAL_BASE + code_map::APPROVAL_COUNT)
                .contains(&c)
        );
    }
    assert_eq!(fence_faults().len() as u16, code_map::FENCE_COUNT);
    for f in fence_faults() {
        let c = Refusal::Fence(f).code();
        assert!((code_map::FENCE_BASE..code_map::FENCE_BASE + code_map::FENCE_COUNT).contains(&c));
    }
    assert_eq!(proxy_faults().len() as u16, code_map::PROXY_COUNT);
    assert_eq!(monitor_faults().len() as u16, code_map::MONITOR_COUNT);
    // Each fault's code is inside its family's range.
    for f in rotation_faults() {
        let c = Refusal::Rotation(f).code();
        assert!(
            (code_map::ROTATION_BASE..code_map::ROTATION_BASE + code_map::ROTATION_COUNT)
                .contains(&c)
                || (code_map::ROTATION_OVERLAP_BASE
                    ..code_map::ROTATION_OVERLAP_BASE + code_map::ROTATION_OVERLAP_COUNT)
                    .contains(&c)
        );
    }
    for f in proxy_faults() {
        let c = Refusal::Proxy(f).code();
        assert!((code_map::PROXY_BASE..code_map::PROXY_BASE + code_map::PROXY_COUNT).contains(&c));
    }
    for f in app_jwt_faults() {
        let c = Refusal::AppJwt(f).code();
        assert!(
            (code_map::APP_JWT_BASE..code_map::APP_JWT_BASE + code_map::APP_JWT_COUNT).contains(&c)
        );
    }
    for f in monitor_faults() {
        let c = Refusal::Monitor(f).code();
        assert!(
            (code_map::MONITOR_BASE..code_map::MONITOR_BASE + code_map::MONITOR_COUNT).contains(&c)
        );
    }
}

/// Published codes. A change here is a wire change: record it in
/// `ccsd/docs/architecture.md` "Refusal codes".
#[test]
fn the_published_codes_are_pinned() {
    let pins: [(Refusal, u16); 38] = [
        (
            Refusal::SigningKey(crate::signing_keys::SigningKeyFault::NoSuchKey),
            126,
        ),
        (Refusal::Unauthorized, 1),
        (Refusal::DevelopmentOnly, 21),
        (Refusal::AuditDeadline, 22),
        (
            Refusal::Receipt(crate::receipt::Rejection::HashMismatch),
            23,
        ),
        (Refusal::Proxy(ProxyFault::NoAdapter), 30),
        (Refusal::Proxy(ProxyFault::TooManyOpen), 34),
        (Refusal::Approval(ApprovalFault::Malformed), 35),
        (Refusal::Approval(ApprovalFault::PossessionMissing), 54),
        (Refusal::SourcePaused, 55),
        (Refusal::SourceFrozen, 56),
        (Refusal::Monitor(MonitorFault::UnknownSource), 57),
        (Refusal::Monitor(MonitorFault::StaleGeneration), 60),
        (Refusal::Monitor(MonitorFault::TooManyIncidents), 61),
        (Refusal::Monitor(MonitorFault::UnknownGapKind), 62),
        (Refusal::Provider(ProviderFault::Unsupported), 63),
        (Refusal::AppJwt(AppJwtFault::NotAppJwt), 64),
        (Refusal::AppJwt(AppJwtFault::BadKey), 69),
        (Refusal::Rotation(RotationFault::Unsupported), 80),
        (Refusal::Rotation(RotationFault::NotAbortable), 91),
        (Refusal::Rotation(RotationFault::NoCandidate), 92),
        (Refusal::Rotation(RotationFault::CandidateMissing), 93),
        (Refusal::Rotation(RotationFault::LeasesOutstanding), 94),
        (Refusal::Rotation(RotationFault::RetryExhausted), 95),
        (Refusal::Rotation(RotationFault::RetryForbidden), 96),
        (Refusal::Rotation(RotationFault::WrongStep), 97),
        (Refusal::Rotation(RotationFault::NotTier2), 98),
        (Refusal::Rotation(RotationFault::OverlapCapMissing), 70),
        (Refusal::Rotation(RotationFault::OverlapCapTooLarge), 71),
        (Refusal::Unavailable, 99),
        (Refusal::NoIncidentBlock, 26),
        (Refusal::SigningSummaryUnwritten, 27),
        (Refusal::StoreFormatUnsupported, 28),
        (Refusal::Schedule(ScheduleFault::UnsupportedAdapter), 140),
        (Refusal::Schedule(ScheduleFault::NoSuchSecret), 144),
        (Refusal::Sync(SyncFault::OfferExpired), 150),
        (Refusal::Sync(SyncFault::NoActiveStatic), 168),
        (Refusal::Sync(SyncFault::FramesMismatch), 169),
    ];
    for (r, c) in pins {
        assert_eq!(r.code(), c, "{r:?}");
    }
    assert_eq!(BindFault::NotEnrolled.code(), 100);
    assert_eq!(BindFault::PresentRefused(String::new()).code(), 107);
}

/// Codes 127 and 128 are audit outcomes (227, 228) of ADR 0040, never a reply.
/// No refusal may use them, and `OUTCOME_DENIED_BASE` plus each is the outcome.
#[test]
fn the_signing_audit_codes_127_and_128_are_pinned_and_unused_by_any_refusal() {
    assert_eq!(code_map::REFUSALS_SUPPRESSED, 127);
    assert_eq!(code_map::SIGNING_KEY_UNREADABLE, 128);
    assert_eq!(
        crate::audit::OUTCOME_DENIED_BASE + code_map::REFUSALS_SUPPRESSED,
        227
    );
    assert_eq!(
        crate::audit::OUTCOME_DENIED_BASE + code_map::SIGNING_KEY_UNREADABLE,
        228
    );
    for f in [
        crate::signing_keys::SigningKeyFault::NoSuchKey,
        crate::signing_keys::SigningKeyFault::KeyAlreadyHeld,
    ] {
        let c = Refusal::SigningKey(f).code();
        assert!(c != 127 && c != 128);
    }
}

/// Each sync refusal (ADR 0041) has its own code in 150 to 169 and its own
/// reason text, and the text is fixed: it can name no path and no value.
#[test]
fn each_sync_refusal_has_its_own_code_and_reason() {
    let mut codes = std::collections::BTreeSet::new();
    let mut reasons = std::collections::BTreeSet::new();
    assert_eq!(SyncFault::ALL.len(), usize::from(SyncFault::COUNT));
    for (i, f) in SyncFault::ALL.into_iter().enumerate() {
        assert_eq!(f as usize, i);
        let code = Refusal::Sync(f).code();
        assert!((150..170).contains(&code), "{f:?}");
        assert!(codes.insert(code), "{f:?}");
        assert!(reasons.insert(f.reason()), "{f:?}");
        assert!(!f.reason().contains('/'), "{f:?}");
    }
    assert_eq!(SyncFault::OfferExpired.reason(), "sync offer expired");
}
