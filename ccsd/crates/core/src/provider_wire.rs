//! Provider wire mapping (ADR 0002): the pure conversions between the typed
//! provider library and the `ccsd-protocol` provider messages (types 76 to 85).
//!
//! The wire is provider-neutral. It names an identity, scopes, a lifetime, an
//! operation id and a digest of the provider handle. It has no field for a
//! credential, a handle or a provider-specific body, so a GitHub App, an AWS
//! STS role or a fixture all use the same messages. The broker keeps the
//! credential and the handle. Unknown codes are refused, never mapped to a
//! default.

use std::collections::BTreeSet;

use ccsd_protocol as p;

use crate::provider::{
    InspectReport, MintIntent, MintReport, MintResult, RevokeOutcome, ScopeAssurance,
};
use crate::runtime::{
    InspectVerdict, LeaseState, LeaseStatus, MintVerdict, RevokeOrder, RevokeState,
};
use crate::runtime::{ProviderFault, Refusal};

fn bad() -> Refusal {
    Refusal::Provider(ProviderFault::BadRequest)
}

pub fn intent_to_wire(i: &MintIntent) -> p::Message {
    p::Message::ProviderMintIntent {
        operation_id: i.operation_id,
        session_id: i.session_id,
        identity: i.identity.clone(),
        path: i.path.clone(),
        scopes: i.scopes.iter().cloned().collect(),
        requested_upstream_secs: i.requested_upstream_secs,
        issued_at: i.issued_at,
        deadline: i.deadline,
    }
}

pub fn result_from_wire(
    outcome: u8,
    granted_scopes: Vec<String>,
    provider_expires_at: u64,
    handle_digest: [u8; 32],
    scope_assurance: u8,
) -> Result<MintResult, Refusal> {
    match outcome {
        p::PROVIDER_OUTCOME_MINTED => {
            let scope_assurance = match scope_assurance {
                p::PROVIDER_ASSURANCE_VERIFIED => ScopeAssurance::Verified,
                p::PROVIDER_ASSURANCE_UNVERIFIED => ScopeAssurance::Unverified,
                _ => return Err(bad()),
            };
            Ok(MintResult::Minted(MintReport {
                granted_scopes: granted_scopes.into_iter().collect::<BTreeSet<_>>(),
                provider_expires_at,
                handle_digest,
                scope_assurance,
            }))
        }
        p::PROVIDER_OUTCOME_NOT_ISSUED => Ok(MintResult::NotIssued),
        p::PROVIDER_OUTCOME_AMBIGUOUS => Ok(MintResult::Ambiguous),
        _ => Err(bad()),
    }
}

pub fn verdict_to_wire(v: &MintVerdict) -> p::Message {
    match v {
        MintVerdict::Accepted {
            local_expires_at,
            provider_expires_at,
        } => p::Message::ProviderMintVerdict {
            kind: p::PROVIDER_VERDICT_ACCEPTED,
            local_expires_at: *local_expires_at,
            provider_expires_at: *provider_expires_at,
            violation: 0,
            revoke_required: false,
            exposure_until: 0,
        },
        MintVerdict::Rejected {
            violation,
            revoke_required,
        } => p::Message::ProviderMintVerdict {
            kind: p::PROVIDER_VERDICT_REJECTED,
            local_expires_at: 0,
            provider_expires_at: 0,
            violation: *violation as u8,
            revoke_required: *revoke_required,
            exposure_until: 0,
        },
        MintVerdict::NotIssued => p::Message::ProviderMintVerdict {
            kind: p::PROVIDER_VERDICT_NOT_ISSUED,
            local_expires_at: 0,
            provider_expires_at: 0,
            violation: 0,
            revoke_required: false,
            exposure_until: 0,
        },
        MintVerdict::Unknown { exposure_until } => p::Message::ProviderMintVerdict {
            kind: p::PROVIDER_VERDICT_UNKNOWN,
            local_expires_at: 0,
            provider_expires_at: 0,
            violation: 0,
            revoke_required: false,
            exposure_until: *exposure_until,
        },
    }
}

pub fn inspect_from_wire(
    outcome: u8,
    handle_digest: [u8; 32],
    provider_expires_at: u64,
) -> Result<InspectReport, Refusal> {
    match outcome {
        p::PROVIDER_INSPECT_ISSUED => Ok(InspectReport::Issued {
            handle_digest,
            provider_expires_at,
        }),
        p::PROVIDER_INSPECT_NOT_ISSUED => Ok(InspectReport::NotIssued),
        p::PROVIDER_INSPECT_UNKNOWN => Ok(InspectReport::Unknown),
        _ => Err(bad()),
    }
}

pub fn inspect_verdict_to_wire(v: &InspectVerdict) -> p::Message {
    let (kind, exposure_until) = match v {
        InspectVerdict::Revoke { exposure_until } => {
            (p::PROVIDER_INSPECT_VERDICT_REVOKE, *exposure_until)
        }
        InspectVerdict::Closed => (p::PROVIDER_INSPECT_VERDICT_CLOSED, 0),
        InspectVerdict::Unknown { exposure_until } => {
            (p::PROVIDER_INSPECT_VERDICT_UNKNOWN, *exposure_until)
        }
    };
    p::Message::ProviderInspectVerdict {
        kind,
        exposure_until,
    }
}

pub fn orders_to_wire(orders: &[RevokeOrder]) -> p::Message {
    p::Message::ProviderRevokeOrders {
        orders: orders
            .iter()
            .take(p::MAX_PROVIDER_LEASES)
            .map(|o| p::ProviderOrderWire {
                operation_id: o.operation_id,
                handle_digest: o.handle_digest,
            })
            .collect(),
    }
}

pub fn revoke_from_wire(code: u8) -> Result<RevokeOutcome, Refusal> {
    match code {
        p::PROVIDER_REVOKE_CONFIRMED => Ok(RevokeOutcome::Confirmed),
        p::PROVIDER_REVOKE_PENDING => Ok(RevokeOutcome::Pending),
        p::PROVIDER_REVOKE_UNSUPPORTED => Ok(RevokeOutcome::Unsupported),
        p::PROVIDER_REVOKE_FAILED => Ok(RevokeOutcome::Failed),
        p::PROVIDER_REVOKE_RESIDUAL => Ok(RevokeOutcome::Residual),
        _ => Err(bad()),
    }
}

pub fn leases_to_wire(leases: &[LeaseStatus]) -> p::Message {
    p::Message::ProviderLeases {
        leases: leases
            .iter()
            .take(p::MAX_PROVIDER_LEASES)
            .map(|l| p::ProviderLeaseWire {
                operation_id: l.operation_id,
                session_id: l.session_id,
                state: match l.state {
                    LeaseState::Minting => p::PROVIDER_LEASE_MINTING,
                    LeaseState::Accepted => p::PROVIDER_LEASE_ACCEPTED,
                    LeaseState::Rejected => p::PROVIDER_LEASE_REJECTED,
                    LeaseState::NotIssued => p::PROVIDER_LEASE_NOT_ISSUED,
                    LeaseState::Unknown => p::PROVIDER_LEASE_UNKNOWN,
                },
                violation: l.violation.map_or(0, |v| v as u8),
                revoke: match l.revoke {
                    RevokeState::None => p::PROVIDER_LEASE_REVOKE_NONE,
                    RevokeState::Ordered => p::PROVIDER_LEASE_REVOKE_ORDERED,
                    RevokeState::Confirmed => p::PROVIDER_LEASE_REVOKE_CONFIRMED,
                    RevokeState::Pending => p::PROVIDER_LEASE_REVOKE_PENDING,
                    RevokeState::Unsupported => p::PROVIDER_LEASE_REVOKE_UNSUPPORTED,
                    RevokeState::Failed => p::PROVIDER_LEASE_REVOKE_FAILED,
                },
                local_expires_at: l.local_expires_at,
                provider_expires_at: l.provider_expires_at.unwrap_or(0),
                granted_scopes: l.granted_scopes.iter().cloned().collect(),
                non_revocable_copy: l.non_revocable_copy,
            })
            .collect(),
    }
}

#[cfg(test)]
#[path = "provider_wire_tests.rs"]
pub(crate) mod provider_wire_tests;
