//! The worker's side of claim and session proof of possession (`platform/docs/onboarding.md`, section 2).
//!
//! A claim binds a live, unclaimed pairing address to an agent that proves it holds a P-256 key. The
//! challenge comes from `melt-auth`'s one-time challenge store and binds the origin, the protocol version,
//! the pairing address, the public key, and the claim ID. The agent's CCSD daemon signs its domain prefix
//! followed by the challenge bytes. The first valid claim wins. A repeat of a completed claim is refused
//! with the recorded principal and no new credential. A session challenge lets a claimed agent prove
//! possession again later.
//!
//! The first claim also creates the agent's tenant and binds its recovery key, in the same statement
//! (`platform/docs/architecture.md`, "Tenants and Git ingress"; owner decision, 28 October 2026). The claim
//! challenge names a fresh recovery key, and Platform issues that key its own single-use challenge, which binds
//! the origin, the protocol, the pairing address, the agent key, and the claim ID. The submission carries both
//! proofs. A claim without the recovery key's proof is refused and creates nothing. So a tenant made by a claim
//! is never without a recovery key, and no route provisions one later: `action=provision` is refused for every
//! caller. A recovery keeps the tenant. An agent enrolled before tenants existed gets a new tenant when it next
//! proves possession for a session; that tenant has no recovery key and never gets one.
//!
//! The worker records the principal. It holds no signing key, so the edge issues the session token.
//!
//! Operations. Each body is a JSON record from `wire.rs`. A refusal answers a [`Refusal`], and the reasons
//! below are its `reason`. A body that does not parse answers 400.
//! - `claim.challenge`: [`wire::ClaimChallengeRequest`] -> 201 [`wire::ClaimChallenge`]; 404 unknown address;
//!   410 expired; 409 already claimed; 400 bad input, or `invalid_recovery_public_key` for a recovery key that
//!   is malformed, is the agent key, or is an agent's key.
//! - `claim.submit`: [`wire::ClaimProof`] -> 201 [`AgentRef`]; 409 `replay` with the agent for a completed
//!   claim, or `conflict` when another key holds the address; 401 bad proof, or `recovery_proof_mismatch` when
//!   the recovery proof is not for this claim's recovery challenge and key; 410 expired.
//! - `session.challenge`: [`KeyChallenge`] -> 201 [`Challenge`]; 404 no agent.
//! - `session.submit`: [`Proof`] -> 200 [`AgentRef`]; 401 bad proof; 410 expired.
//! - `agent.get`: [`AgentRef`] -> 200 [`Agent`]; 404.
//! - `recovery.challenge`: [`AddressChallenge`] -> 201 [`Challenge`]; 404 `agent` when the key is not an
//!   enrolled agent, 404 for an unknown address; 410 expired; 409 claimed.
//! - `recovery.submit`: [`Proof`] -> 200 [`Recovered`]; 409 `replay` with the outcome for a completed
//!   recovery, or `claimed` when the new address was taken first; 404 `agent`; 401 bad proof; 410 expired.
//! - `browser.challenge`: [`KeyChallenge`] -> 201 [`Challenge`]; 404 unknown address; 410 `revoked`.
//! - `browser.submit`: [`Proof`] -> 200 [`BrowserRole`]; 403 `no_role`; 401 bad proof, a high-S signature
//!   included; 410 expired.
//!
//! - `agent_enrollment.challenge`: [`wire::AgentEnrollmentChallengeRequest`] -> 201 [`Challenge`]; 404
//!   `unknown_tenant`, `recovery_not_provisioned`, or `unknown_pairing_address`; 409 `already_enrolled` or
//!   `claimed`; 410 expired; 400 bad input.
//! - `agent_enrollment.submit`: [`wire::AgentEnrollmentSubmitRequest`] -> 201 [`AgentRef`]; 401 a missing,
//!   foreign, mismatched, or substituted approval, or a bad proof; 409 `replay`, `already_enrolled`, or
//!   `conflict`; 410 expired.
//!
//! Additional-agent enrollment is the policy in `platform/docs/onboarding.md`, "Organization recovery and
//! ownership": only the recovery-key holder approves a new agent, and the agent proves its own key.
//!
//! Recovery is the policy in `platform/docs/onboarding.md`, section 2: an enrolled agent proves possession
//! against a fresh challenge that binds the new address, and the agent's old address is revoked.
//!
//! Every operation answers 503 when the worker has no database, and 500 when the store fails.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_auth::challenge::{ChallengeError, ChallengeStore};
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_cred::ccsd::SIGN_DOMAIN;
use melt_data::audit::AuditLog;

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::pairing;
use crate::registry::{
    uuid_shape, ClaimOutcome, ClaimTarget, Claimable, RecoveryOutcome, Registry,
};
use crate::wire::{
    self, AddressChallenge, Agent, AgentRef, BrowserRole, Challenge, KeyChallenge, Proof,
    Recovered, RecoveryKeyChallengeRequest, RecoveryKeyResult, RecoveryKeyStatus,
    RecoveryKeySubmitRequest, Refusal,
};

/// How long a claim or session challenge lives.
pub const CHALLENGE_TTL_SECS: u64 = 120;
/// The protocol version bound into every challenge.
pub const PROTOCOL_VERSION: &str = "1";

/// One operation's answer.
pub struct Answer(pub u16, pub String);

/// An answer carrying one JSON record.
fn answer<T: Serialize>(status: u16, body: &T) -> Answer {
    Answer(status, wire::to_body(body))
}

/// A refusal that gives its reason, which may be empty.
fn refuse(status: u16, reason: &str) -> Answer {
    answer(
        status,
        &Refusal {
            reason: reason.into(),
            ..Refusal::default()
        },
    )
}

fn challenge(issued: &melt_auth::challenge::Challenge) -> Answer {
    answer(
        201,
        &Challenge {
            id: issued.id.clone(),
            expires_at: issued.expires_at,
            message: URL_SAFE_NO_PAD.encode(&issued.message),
        },
    )
}

/// Run `f` on the parsed body, or answer 400 when the body is not a `T`.
fn with<T: DeserializeOwned>(body: &str, f: impl FnOnce(T) -> Result<Answer>) -> Result<Answer> {
    match wire::parse(body.as_bytes()) {
        Some(request) => f(request),
        None => Ok(refuse(400, "")),
    }
}

fn proof_failure(e: ChallengeError) -> Answer {
    match e {
        ChallengeError::Expired => refuse(410, "expired"),
        ChallengeError::Replayed => refuse(409, "replay"),
        ChallengeError::StoreUnavailable(_) | ChallengeError::Unavailable => refuse(500, ""),
        ChallengeError::Malformed
        | ChallengeError::Unknown
        | ChallengeError::KeyMismatch
        | ChallengeError::HighS
        | ChallengeError::BadSignature => refuse(401, ""),
    }
}

fn origin_ok(origin: &str) -> bool {
    (origin.starts_with("https://") || origin.starts_with("http://"))
        && origin.len() <= 256
        && !origin.contains(['\n', '\r', ' '])
}

/// Dispatch one operation. Blocking: run it off the async threads.
pub fn handle(
    op: &str,
    body: &str,
    store: Option<(&Registry, &ChallengeStore)>,
    audit: Option<&AuditLog>,
) -> Answer {
    let Some((reg, challenges)) = store else {
        return refuse(503, "claims need the database");
    };
    let result = match op {
        "claim.challenge" => with(body, |r: wire::ClaimChallengeRequest| {
            claim_challenge(reg, challenges, r)
        }),
        "claim.submit" => with(body, |r: wire::ClaimProof| {
            claim_submit(reg, challenges, audit, r)
        }),
        "session.challenge" => with(body, |r: KeyChallenge| {
            session_challenge(reg, challenges, &r.origin, &r.public_key)
        }),
        "session.submit" => with(body, |r: Proof| {
            session_submit(reg, challenges, &r.id, &r.public_key, &r.signature)
        }),
        "agent.get" => with(body, |r: AgentRef| agent_get(reg, &r.agent_id)),
        "recovery.challenge" => with(body, |r: AddressChallenge| {
            recovery_challenge(
                reg,
                challenges,
                &r.origin,
                &r.pairing_address,
                &r.public_key,
            )
        }),
        "recovery.submit" => with(body, |r: Proof| {
            recovery_submit(reg, challenges, &r.id, &r.public_key, &r.signature)
        }),
        "browser.challenge" => with(body, |r: KeyChallenge| {
            browser_challenge(reg, challenges, &r.origin, &r.public_key)
        }),
        "browser.submit" => with(body, |r: Proof| {
            browser_submit(reg, challenges, &r.id, &r.public_key, &r.signature)
        }),
        "recovery_key.challenge" => with(body, |r: RecoveryKeyChallengeRequest| {
            recovery_key_challenge(reg, challenges, r)
        }),
        "recovery_key.submit" => with(body, |r: RecoveryKeySubmitRequest| {
            recovery_key_submit(reg, challenges, audit, r)
        }),
        "recovery_key.status" => with(body, |r: RecoveryKeyStatusQuery| {
            recovery_key_status(reg, &r.tenant_id)
        }),
        "agent_enrollment.challenge" => with(body, |r: wire::AgentEnrollmentChallengeRequest| {
            agent_enrollment_challenge(reg, challenges, r)
        }),
        "agent_enrollment.submit" => with(body, |r: wire::AgentEnrollmentSubmitRequest| {
            agent_enrollment_submit(reg, challenges, audit, r)
        }),
        _ => Ok(refuse(400, "")),
    };
    result.unwrap_or_else(|_| refuse(500, ""))
}

type Result<T> = std::result::Result<T, melt_pg::PgError>;

/// The claim context the agent key signs. It names the recovery key the claim binds, so the agent consents to it.
pub fn claim_context(origin: &str, address: &str, recovery_key: &str) -> String {
    format!(
        "superfield-claim\norigin={origin}\nprotocol={PROTOCOL_VERSION}\naddress={address}\nrecovery_key={recovery_key}"
    )
}

/// The context the recovery key signs at the first claim: the origin, the protocol, the pairing address, the agent
/// key, and the claim. A proof over it is good for this one claim only.
pub fn claim_recovery_context(
    origin: &str,
    address: &str,
    agent_key: &str,
    claim_id: &str,
) -> String {
    format!(
        "superfield-recovery-key-claim\norigin={origin}\nprotocol={PROTOCOL_VERSION}\naddress={address}\nagent_key={agent_key}\nclaim={claim_id}"
    )
}

fn claim_challenge(
    reg: &Registry,
    challenges: &ChallengeStore,
    req: wire::ClaimChallengeRequest,
) -> Result<Answer> {
    let (origin, address, key) = (&req.origin, &req.pairing_address, &req.public_key);
    let Some(raw) = pairing::parse_public_key(key) else {
        return Ok(refuse(400, ""));
    };
    if !pairing::is_address(address) || !origin_ok(origin) {
        return Ok(refuse(400, ""));
    }
    // The recovery key is a separate key: never the agent key, and never any agent's key.
    let recovery_key = &req.recovery_public_key;
    let Some(recovery_raw) = pairing::parse_public_key(recovery_key) else {
        return Ok(refuse(400, "invalid_recovery_public_key"));
    };
    if recovery_key == key || reg.agent_by_key(recovery_key)?.is_some() {
        return Ok(refuse(400, "invalid_recovery_public_key"));
    }
    match reg.claimable(address, pairing::now())? {
        Claimable::Yes => {}
        Claimable::Claimed => return Ok(refuse(409, "claimed")),
        Claimable::Expired => return Ok(refuse(410, "expired")),
        Claimable::Unknown => return Ok(refuse(404, "")),
    }
    let context = claim_context(origin, address, recovery_key);
    let issued = match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
        Ok(c) => c,
        Err(e) => return Ok(proof_failure(e)),
    };
    let recovery_context = claim_recovery_context(origin, address, key, &issued.id);
    let recovery = match challenges.issue(
        &recovery_raw,
        recovery_context.as_bytes(),
        CHALLENGE_TTL_SECS,
    ) {
        Ok(c) => c,
        Err(e) => return Ok(proof_failure(e)),
    };
    reg.record_claim(
        &issued.id,
        &ClaimTarget {
            address: address.clone(),
            public_key: key.clone(),
            recovery_public_key: Some(recovery_key.clone()),
            recovery_challenge_id: Some(recovery.id.clone()),
        },
    )?;
    Ok(answer(
        201,
        &wire::ClaimChallenge {
            id: issued.id.clone(),
            expires_at: issued.expires_at,
            message: URL_SAFE_NO_PAD.encode(&issued.message),
            recovery_challenge: Challenge {
                id: recovery.id.clone(),
                expires_at: recovery.expires_at,
                message: URL_SAFE_NO_PAD.encode(&recovery.message),
            },
        },
    ))
}

fn decode_parts(key: &str, sig: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    Some((
        pairing::parse_public_key(key)?,
        URL_SAFE_NO_PAD.decode(sig.trim()).ok()?,
    ))
}

/// Complete a first claim. Every binding is checked before either signature: the recovery proof must answer
/// the recovery challenge issued for this claim, with the recovery key it named. Then the agent's proof, then the
/// recovery key's. Only when both hold does one statement create the tenant, the agent, and the active recovery
/// key. Anything less creates nothing.
fn claim_submit(
    reg: &Registry,
    challenges: &ChallengeStore,
    audit: Option<&AuditLog>,
    req: wire::ClaimProof,
) -> Result<Answer> {
    let (id, key) = (&req.id, &req.public_key);
    let rp = &req.recovery_proof;
    let (Some((raw, signature)), Some((recovery_raw, recovery_sig))) = (
        decode_parts(key, &req.signature),
        decode_parts(&rp.public_key, &rp.signature),
    ) else {
        return Ok(refuse(400, ""));
    };
    if uuid_shape(id).is_none() || uuid_shape(&rp.challenge_id).is_none() {
        return Ok(refuse(401, ""));
    }
    let Some(target) = reg.claim_target(id)? else {
        return Ok(refuse(401, ""));
    };
    // A claim recorded before the recovery key was bound names none, and never completes.
    let (Some(recovery_key), Some(recovery_challenge)) =
        (&target.recovery_public_key, &target.recovery_challenge_id)
    else {
        return Ok(refuse(401, "recovery_proof_mismatch"));
    };
    if &rp.challenge_id != recovery_challenge || &rp.public_key != recovery_key {
        return Ok(refuse(401, "recovery_proof_mismatch"));
    }
    match challenges.verify(id, &raw, SIGN_DOMAIN, &signature) {
        Ok(()) => {}
        Err(ChallengeError::Replayed) => {
            // A completed claim keeps its outcome: name the principal, issue nothing.
            return Ok(match reg.agent_by_key(&target.public_key)? {
                Some(agent) if &target.public_key == key => replay(Some(agent), None),
                _ => refuse(409, "replay"),
            });
        }
        Err(e) => return Ok(proof_failure(e)),
    }
    let fingerprint = pairing::address_of(&recovery_raw);
    if let Err(e) = challenges.verify(&rp.challenge_id, &recovery_raw, SIGN_DOMAIN, &recovery_sig) {
        // No tenant exists yet, so the denial names the pairing address the claim was for.
        claim_audit(
            audit,
            &fingerprint,
            ("pairing", &target.address),
            AuditResult::Denied,
            None,
        );
        return Ok(match e {
            ChallengeError::Replayed => refuse(401, ""),
            other => proof_failure(other),
        });
    }
    let agent_id = uuid::Uuid::new_v4().to_string();
    let tenant_id = uuid::Uuid::new_v4().to_string();
    Ok(
        match reg.complete_claim(
            &agent_id,
            &tenant_id,
            &target.address,
            key,
            recovery_key,
            pairing::now(),
        )? {
            ClaimOutcome::Claimed(agent_id) => {
                let detail = serde_json::json!({
                    "action": "claim",
                    "tenant_id": tenant_id,
                    "agent_id": agent_id,
                    "agent_fingerprint": pairing::address_of(&raw),
                    "key_fingerprint": fingerprint,
                });
                claim_audit(
                    audit,
                    &fingerprint,
                    ("tenant", &tenant_id),
                    AuditResult::Allowed,
                    Some(&detail),
                );
                answer(201, &AgentRef { agent_id })
            }
            ClaimOutcome::AlreadyYours(id) => replay(Some(id), None),
            ClaimOutcome::Conflict => refuse(409, "conflict"),
            ClaimOutcome::Expired => refuse(410, "expired"),
        },
    )
}

/// The audit record of a recovery key bound at a first claim: `recovery_key.claim`, with the key's fingerprint.
fn claim_audit(
    audit: Option<&AuditLog>,
    fingerprint: &str,
    (resource_type, resource_id): (&str, &str),
    result: AuditResult,
    detail: Option<&serde_json::Value>,
) {
    if let Some(log) = audit {
        let entry = AuditEntry {
            action: "recovery_key.claim".into(),
            actor_id: fingerprint.into(),
            actor_kind: ActorKind::User,
            resource_type: resource_type.into(),
            resource_id: resource_id.into(),
            result,
            justification: None,
            on_behalf_of: None,
        };
        let _ = log.record_with_detail(&entry, detail);
    }
}

/// A browser proves possession of its installation key. Its address is derived from the key, so a
/// browser can only ever speak for its own address. A revoked address gets nothing.
fn browser_challenge(
    reg: &Registry,
    challenges: &ChallengeStore,
    origin: &str,
    key: &str,
) -> Result<Answer> {
    let Some(raw) = pairing::parse_public_key(key) else {
        return Ok(refuse(400, ""));
    };
    if !origin_ok(origin) {
        return Ok(refuse(400, ""));
    }
    let address = pairing::address_of(&raw);
    match reg.lookup_pairing(&address, pairing::now())? {
        pairing::State::Unknown => return Ok(refuse(404, "")),
        pairing::State::Revoked => return Ok(refuse(410, "revoked")),
        // An address an agent claimed long ago is past its pairing expiry and still its browser's.
        _ => {}
    }
    let context = format!(
        "superfield-browser-session\norigin={origin}\nprotocol={PROTOCOL_VERSION}\naddress={address}"
    );
    let issued = match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
        Ok(c) => c,
        Err(e) => return Ok(proof_failure(e)),
    };
    reg.record_browser_challenge(&issued.id, &address)?;
    Ok(challenge(&issued))
}

/// Check a browser's proof. WebCrypto signs the challenge itself, with no domain prefix. Answers the
/// address and the tenant whose billing role it holds now; 403 `no_role` when it holds none.
fn browser_submit(
    reg: &Registry,
    challenges: &ChallengeStore,
    id: &str,
    key: &str,
    sig: &str,
) -> Result<Answer> {
    let Some((raw, signature)) = decode_parts(key, sig) else {
        return Ok(refuse(400, ""));
    };
    if uuid_shape(id).is_none() {
        return Ok(refuse(401, ""));
    }
    // Only a browser-session challenge, for this key's own address, counts.
    let address = pairing::address_of(&raw);
    if reg.browser_challenge_target(id)?.as_deref() != Some(address.as_str()) {
        return Ok(refuse(401, ""));
    }
    if let Err(e) = challenges.verify(id, &raw, b"", &signature) {
        return Ok(match e {
            ChallengeError::Replayed => refuse(401, ""),
            other => proof_failure(other),
        });
    }
    // Billing is per tenant: the role names the tenant of the agent that holds this address now. An agent
    // with no tenant yet gets no role until its next session renewal gives it one.
    let tenant = match reg.agent_at_address(&address)? {
        Some(agent) => reg.agent_tenant(&agent)?,
        None => None,
    };
    Ok(match tenant {
        Some(tenant_id) => {
            reg.record_browser_proof(&address)?;
            answer(
                200,
                &BrowserRole {
                    pairing_address: address,
                    tenant_id,
                },
            )
        }
        None => refuse(403, "no_role"),
    })
}

fn session_challenge(
    reg: &Registry,
    challenges: &ChallengeStore,
    origin: &str,
    key: &str,
) -> Result<Answer> {
    let Some(raw) = pairing::parse_public_key(key) else {
        return Ok(refuse(400, ""));
    };
    if !origin_ok(origin) {
        return Ok(refuse(400, ""));
    }
    let Some(agent) = reg.agent_by_key(key)? else {
        return Ok(refuse(404, ""));
    };
    let context =
        format!("superfield-session\norigin={origin}\nprotocol={PROTOCOL_VERSION}\nagent={agent}");
    Ok(
        match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
            Ok(c) => challenge(&c),
            Err(e) => proof_failure(e),
        },
    )
}

fn session_submit(
    reg: &Registry,
    challenges: &ChallengeStore,
    id: &str,
    key: &str,
    sig: &str,
) -> Result<Answer> {
    let Some((raw, signature)) = decode_parts(key, sig) else {
        return Ok(refuse(400, ""));
    };
    // A claim challenge is not a session challenge, even for the same key.
    if reg.claim_target(id)?.is_some() {
        return Ok(refuse(401, ""));
    }
    if let Err(e) = challenges.verify(id, &raw, SIGN_DOMAIN, &signature) {
        return Ok(match e {
            ChallengeError::Replayed => refuse(401, ""),
            other => proof_failure(other),
        });
    }
    let Some(agent) = reg.agent_by_key(key)? else {
        return Ok(refuse(401, ""));
    };
    // An agent enrolled before tenants existed gets its own tenant now. Any other agent keeps its tenant.
    reg.adopt_tenant(&agent, &uuid::Uuid::new_v4().to_string())?;
    Ok(answer(200, &AgentRef { agent_id: agent }))
}

fn recovery_challenge(
    reg: &Registry,
    challenges: &ChallengeStore,
    origin: &str,
    address: &str,
    key: &str,
) -> Result<Answer> {
    let Some(raw) = pairing::parse_public_key(key) else {
        return Ok(refuse(400, ""));
    };
    if !pairing::is_address(address) || !origin_ok(origin) {
        return Ok(refuse(400, ""));
    }
    let Some(agent) = reg.agent_by_key(key)? else {
        return Ok(refuse(404, "agent"));
    };
    match reg.claimable(address, pairing::now())? {
        Claimable::Yes => {}
        Claimable::Claimed => return Ok(refuse(409, "claimed")),
        Claimable::Expired => return Ok(refuse(410, "expired")),
        Claimable::Unknown => return Ok(refuse(404, "")),
    }
    let context = format!(
        "superfield-recovery\norigin={origin}\nprotocol={PROTOCOL_VERSION}\nagent={agent}\naddress={address}"
    );
    let issued = match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
        Ok(c) => c,
        Err(e) => return Ok(proof_failure(e)),
    };
    reg.record_recovery(&issued.id, &agent, address, key)?;
    Ok(challenge(&issued))
}

fn recovery_submit(
    reg: &Registry,
    challenges: &ChallengeStore,
    id: &str,
    key: &str,
    sig: &str,
) -> Result<Answer> {
    let Some((raw, signature)) = decode_parts(key, sig) else {
        return Ok(refuse(400, ""));
    };
    if uuid_shape(id).is_none() {
        return Ok(refuse(401, ""));
    }
    let Some(target) = reg.recovery_target(id)? else {
        return Ok(refuse(401, ""));
    };
    match challenges.verify(id, &raw, SIGN_DOMAIN, &signature) {
        Ok(()) => {}
        Err(ChallengeError::Replayed) => {
            // A completed recovery keeps its outcome and changes nothing.
            return Ok(match &target.revoked {
                Some(old) if target.public_key == key => {
                    replay(None, Some(recovered(&target, old)))
                }
                _ => refuse(409, "replay"),
            });
        }
        Err(e) => return Ok(proof_failure(e)),
    }
    Ok(match reg.complete_recovery(id, &target, pairing::now())? {
        RecoveryOutcome::Recovered(old) => answer(200, &recovered(&target, &old)),
        RecoveryOutcome::UnknownAgent => refuse(404, "agent"),
        RecoveryOutcome::Claimed => refuse(409, "claimed"),
        RecoveryOutcome::Expired => refuse(410, "expired"),
    })
}

fn agent_get(reg: &Registry, id: &str) -> Result<Answer> {
    Ok(match reg.agent(id)? {
        Some((pairing_address, public_key, claimed_at, tenant)) => {
            let (recovery_ready, recovery_key_fingerprint) = if !tenant.is_empty() {
                match reg.active_recovery_key(&tenant)? {
                    Some(key) => {
                        let fp =
                            pairing::parse_public_key(&key).map(|raw| pairing::address_of(&raw));
                        (true, fp)
                    }
                    None => (false, None),
                }
            } else {
                (false, None)
            };
            let (role, grants) = reg.agent_membership(id)?;
            answer(
                200,
                &Agent {
                    agent_id: id.to_string(),
                    pairing_address,
                    public_key,
                    claimed_at,
                    tenant_id: (!tenant.is_empty()).then_some(tenant),
                    recovery_ready,
                    recovery_key_fingerprint,
                    role: Some(role),
                    grants,
                },
            )
        }
        None => refuse(404, ""),
    })
}

fn recovery_key_challenge(
    reg: &Registry,
    challenges: &ChallengeStore,
    req: RecoveryKeyChallengeRequest,
) -> Result<Answer> {
    if !origin_ok(&req.origin) || uuid_shape(&req.tenant_id).is_none() {
        return Ok(refuse(400, ""));
    }
    let Some(raw) = pairing::parse_public_key(&req.public_key) else {
        return Ok(refuse(400, "invalid_public_key"));
    };
    // The recovery key is bound at the first claim, in the statement that creates the tenant. No route provisions
    // one afterwards, for any caller and any tenant: this is refused before the tenant is even looked up.
    if req.action == "provision" {
        return Ok(refuse(403, "recovery_key_bound_at_claim"));
    }
    if !reg.tenant_exists(&req.tenant_id)? {
        return Ok(refuse(404, "unknown_tenant"));
    }
    let context = match req.action.as_str() {
        "prove" => {
            let Some(active) = reg.active_recovery_key(&req.tenant_id)? else {
                return Ok(refuse(404, "recovery_not_provisioned"));
            };
            if active != req.public_key {
                return Ok(refuse(401, "key_mismatch"));
            }
            format!(
                "superfield-recovery-key-prove\norigin={}\nprotocol={PROTOCOL_VERSION}\ntenant={}",
                req.origin, req.tenant_id
            )
        }
        "rotate" => {
            let Some(active) = reg.active_recovery_key(&req.tenant_id)? else {
                return Ok(refuse(404, "recovery_not_provisioned"));
            };
            if active != req.public_key {
                return Ok(refuse(401, "key_mismatch"));
            }
            let Some(target) = &req.target_public_key else {
                return Ok(refuse(400, "target_public_key_required"));
            };
            if pairing::parse_public_key(target).is_none() || target == &req.public_key {
                return Ok(refuse(400, "invalid_target_public_key"));
            }
            format!(
                "superfield-recovery-key-rotate\norigin={}\nprotocol={PROTOCOL_VERSION}\ntenant={}\nnew_key={}",
                req.origin, req.tenant_id, target
            )
        }
        "revoke" => {
            let Some(active) = reg.active_recovery_key(&req.tenant_id)? else {
                return Ok(refuse(404, "recovery_not_provisioned"));
            };
            if active != req.public_key {
                return Ok(refuse(401, "key_mismatch"));
            }
            format!(
                "superfield-recovery-key-revoke\norigin={}\nprotocol={PROTOCOL_VERSION}\ntenant={}",
                req.origin, req.tenant_id
            )
        }
        "enroll" => {
            let Some(active) = reg.active_recovery_key(&req.tenant_id)? else {
                return Ok(refuse(404, "recovery_not_provisioned"));
            };
            if active != req.public_key {
                return Ok(refuse(401, "key_mismatch"));
            }
            let Some(target) = &req.target_public_key else {
                return Ok(refuse(400, "target_public_key_required"));
            };
            // The recovery key never doubles as an agent key: an agent holding it would hold ownership.
            if pairing::parse_public_key(target).is_none() || target == &req.public_key {
                return Ok(refuse(400, "invalid_target_public_key"));
            }
            format!(
                "superfield-recovery-key-enroll\norigin={}\nprotocol={PROTOCOL_VERSION}\ntenant={}\nnew_key={}",
                req.origin, req.tenant_id, target
            )
        }
        _ => return Ok(refuse(400, "unknown_action")),
    };

    let issued = match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
        Ok(c) => c,
        Err(e) => return Ok(proof_failure(e)),
    };
    reg.record_recovery_key_challenge(
        &issued.id,
        &req.tenant_id,
        &req.public_key,
        &req.action,
        req.target_public_key.as_deref(),
    )?;
    Ok(challenge(&issued))
}

fn recovery_key_submit(
    reg: &Registry,
    challenges: &ChallengeStore,
    audit: Option<&AuditLog>,
    req: RecoveryKeySubmitRequest,
) -> Result<Answer> {
    let Some((raw, signature)) = decode_parts(&req.public_key, &req.signature) else {
        return Ok(refuse(400, ""));
    };
    if uuid_shape(&req.challenge_id).is_none() {
        return Ok(refuse(401, ""));
    }
    let Some(target) = reg.recovery_key_challenge_target(&req.challenge_id)? else {
        return Ok(refuse(401, ""));
    };
    if target.public_key != req.public_key {
        return Ok(refuse(401, "key_mismatch"));
    }
    // An enrollment approval is spent only with the new agent's own proof (`agent_enrollment.submit`).
    if target.action == "enroll" {
        return Ok(refuse(400, "enroll_needs_agent_proof"));
    }
    // A provision challenge issued before provisioning was removed is never honoured.
    if target.action == "provision" {
        return Ok(refuse(403, "recovery_key_bound_at_claim"));
    }
    let fingerprint = pairing::address_of(&raw);

    if let Err(e) = challenges.verify(&req.challenge_id, &raw, SIGN_DOMAIN, &signature) {
        if let Some(log) = audit {
            let entry = AuditEntry {
                action: format!("recovery_key.{}", target.action),
                actor_id: fingerprint.clone(),
                actor_kind: ActorKind::User,
                resource_type: "tenant".into(),
                resource_id: target.tenant_id.clone(),
                result: AuditResult::Denied,
                justification: None,
                on_behalf_of: None,
            };
            let _ = log.record(&entry);
        }
        return Ok(match e {
            ChallengeError::Replayed => refuse(409, "replay"),
            other => proof_failure(other),
        });
    }

    match target.action.as_str() {
        "prove" => {
            if !reg.verify_active_recovery_key(&target.tenant_id, &target.public_key)? {
                return Ok(refuse(401, "key_superseded"));
            }
            if let Some(log) = audit {
                let entry = AuditEntry {
                    action: "recovery_key.prove".into(),
                    actor_id: fingerprint.clone(),
                    actor_kind: ActorKind::User,
                    resource_type: "tenant".into(),
                    resource_id: target.tenant_id.clone(),
                    result: AuditResult::Allowed,
                    justification: None,
                    on_behalf_of: None,
                };
                let detail = serde_json::json!({
                    "action": "prove",
                    "tenant_id": target.tenant_id,
                    "key_fingerprint": fingerprint,
                });
                let _ = log.record_with_detail(&entry, Some(&detail));
            }
            Ok(answer(
                200,
                &RecoveryKeyResult {
                    tenant_id: target.tenant_id,
                    action: "prove".into(),
                    status: "active".into(),
                    recovery_ready: true,
                    key_fingerprint: fingerprint,
                    verified: Some(true),
                },
            ))
        }
        "rotate" => {
            let Some(new_key) = &target.target_public_key else {
                return Ok(refuse(400, ""));
            };
            let Some(new_raw) = pairing::parse_public_key(new_key) else {
                return Ok(refuse(400, ""));
            };
            let new_fingerprint = pairing::address_of(&new_raw);
            if !reg.complete_recovery_key_rotate(&target.tenant_id, &target.public_key, new_key)? {
                return Ok(refuse(401, "key_superseded"));
            }
            if let Some(log) = audit {
                let entry = AuditEntry {
                    action: "recovery_key.rotate".into(),
                    actor_id: fingerprint.clone(),
                    actor_kind: ActorKind::User,
                    resource_type: "tenant".into(),
                    resource_id: target.tenant_id.clone(),
                    result: AuditResult::Allowed,
                    justification: None,
                    on_behalf_of: None,
                };
                let detail = serde_json::json!({
                    "action": "rotate",
                    "tenant_id": target.tenant_id,
                    "previous_fingerprint": fingerprint,
                    "new_fingerprint": new_fingerprint,
                });
                let _ = log.record_with_detail(&entry, Some(&detail));
            }
            Ok(answer(
                200,
                &RecoveryKeyResult {
                    tenant_id: target.tenant_id,
                    action: "rotate".into(),
                    status: "active".into(),
                    recovery_ready: true,
                    key_fingerprint: new_fingerprint,
                    verified: Some(true),
                },
            ))
        }
        "revoke" => {
            if !reg.complete_recovery_key_revoke(&target.tenant_id, &target.public_key)? {
                return Ok(refuse(401, "key_superseded"));
            }
            if let Some(log) = audit {
                let entry = AuditEntry {
                    action: "recovery_key.revoke".into(),
                    actor_id: fingerprint.clone(),
                    actor_kind: ActorKind::User,
                    resource_type: "tenant".into(),
                    resource_id: target.tenant_id.clone(),
                    result: AuditResult::Allowed,
                    justification: None,
                    on_behalf_of: None,
                };
                let detail = serde_json::json!({
                    "action": "revoke",
                    "tenant_id": target.tenant_id,
                    "key_fingerprint": fingerprint,
                });
                let _ = log.record_with_detail(&entry, Some(&detail));
            }
            Ok(answer(
                200,
                &RecoveryKeyResult {
                    tenant_id: target.tenant_id,
                    action: "revoke".into(),
                    status: "revoked".into(),
                    recovery_ready: false,
                    key_fingerprint: fingerprint,
                    verified: Some(true),
                },
            ))
        }
        _ => Ok(refuse(400, "")),
    }
}

#[derive(serde::Deserialize)]
struct RecoveryKeyStatusQuery {
    tenant_id: String,
}

fn recovery_key_status(reg: &Registry, tenant_id: &str) -> Result<Answer> {
    if uuid_shape(tenant_id).is_none() {
        return Ok(refuse(400, "invalid_tenant_id"));
    }
    match reg.recovery_key_status(tenant_id)? {
        Some((ready, status, active_key)) => {
            let active_key_fingerprint = active_key
                .as_deref()
                .and_then(pairing::parse_public_key)
                .map(|raw| pairing::address_of(&raw));
            Ok(answer(
                200,
                &RecoveryKeyStatus {
                    tenant_id: tenant_id.to_string(),
                    recovery_ready: ready,
                    status,
                    active_key_fingerprint,
                },
            ))
        }
        None => Ok(refuse(404, "unknown_tenant")),
    }
}

/// A new agent asks to join a tenant and bind a live pairing address. The challenge binds the origin, the
/// protocol, the tenant, the address, and the key. It authorizes nothing alone: the submission also needs the
/// owner's approval of this key (`agent_enrollment_submit`).
fn agent_enrollment_challenge(
    reg: &Registry,
    challenges: &ChallengeStore,
    req: wire::AgentEnrollmentChallengeRequest,
) -> Result<Answer> {
    let Some(raw) = pairing::parse_public_key(&req.public_key) else {
        return Ok(refuse(400, "invalid_public_key"));
    };
    if uuid_shape(&req.tenant_id).is_none()
        || !pairing::is_address(&req.pairing_address)
        || !origin_ok(&req.origin)
    {
        return Ok(refuse(400, "invalid_request"));
    }
    if !reg.tenant_exists(&req.tenant_id)? {
        return Ok(refuse(404, "unknown_tenant"));
    }
    if reg.active_recovery_key(&req.tenant_id)?.is_none() {
        return Ok(refuse(404, "recovery_not_provisioned"));
    }
    if reg.agent_by_key(&req.public_key)?.is_some() {
        return Ok(refuse(409, "already_enrolled"));
    }
    match reg.claimable(&req.pairing_address, pairing::now())? {
        Claimable::Yes => {}
        Claimable::Claimed => return Ok(refuse(409, "claimed")),
        Claimable::Expired => return Ok(refuse(410, "expired")),
        Claimable::Unknown => return Ok(refuse(404, "unknown_pairing_address")),
    }
    let context = format!(
        "superfield-agent-enroll\norigin={}\nprotocol={PROTOCOL_VERSION}\ntenant={}\naddress={}",
        req.origin, req.tenant_id, req.pairing_address
    );
    let issued = match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
        Ok(c) => c,
        Err(e) => return Ok(proof_failure(e)),
    };
    reg.record_agent_enrollment_challenge(
        &issued.id,
        &req.tenant_id,
        &req.pairing_address,
        &req.public_key,
    )?;
    Ok(challenge(&issued))
}

fn enrollment_audit(
    audit: Option<&AuditLog>,
    actor: &str,
    tenant_id: &str,
    result: AuditResult,
    detail: Option<&serde_json::Value>,
) {
    if let Some(log) = audit {
        let entry = AuditEntry {
            action: "agent.enroll".into(),
            actor_id: actor.into(),
            actor_kind: ActorKind::User,
            resource_type: "tenant".into(),
            resource_id: tenant_id.into(),
            result,
            justification: None,
            on_behalf_of: None,
        };
        let _ = log.record_with_detail(&entry, detail);
    }
}

/// Enroll an additional agent. Two proofs, both over fresh single-use challenges:
/// - the owner's, signed by the tenant's active recovery key over an `enroll` challenge that names this tenant
///   and the new agent's key;
/// - the new agent's, signed by its own key over an enrollment challenge that names this tenant and the
///   pairing address it takes.
///
/// Every binding is checked before either signature, so a mismatched submission spends neither challenge. An
/// agent session counts for nothing here. The new agent is a member with the member grants recorded, and the
/// recovery key stays the tenant's only owner authority.
fn agent_enrollment_submit(
    reg: &Registry,
    challenges: &ChallengeStore,
    audit: Option<&AuditLog>,
    req: wire::AgentEnrollmentSubmitRequest,
) -> Result<Answer> {
    let owner = &req.owner_proof;
    let agent = &req.agent_proof;
    let (Some((owner_raw, owner_sig)), Some((agent_raw, agent_sig))) = (
        decode_parts(&owner.public_key, &owner.signature),
        decode_parts(&agent.public_key, &agent.signature),
    ) else {
        return Ok(refuse(400, "invalid_proof"));
    };
    if uuid_shape(&req.tenant_id).is_none() {
        return Ok(refuse(400, "invalid_tenant_id"));
    }
    if uuid_shape(&owner.challenge_id).is_none() || uuid_shape(&agent.id).is_none() {
        return Ok(refuse(401, "unknown_challenge"));
    }
    let Some(approval) = reg.recovery_key_challenge_target(&owner.challenge_id)? else {
        return Ok(refuse(401, "unknown_challenge"));
    };
    let Some((agent_tenant, address, agent_key)) =
        reg.agent_enrollment_challenge_target(&agent.id)?
    else {
        return Ok(refuse(401, "unknown_challenge"));
    };
    if approval.action != "enroll" {
        return Ok(refuse(401, "not_an_enroll_approval"));
    }
    if approval.tenant_id != req.tenant_id || agent_tenant != req.tenant_id {
        return Ok(refuse(401, "tenant_mismatch"));
    }
    // The approval must come from the tenant's active recovery key, not a foreign or superseded one.
    if approval.public_key != owner.public_key
        || reg.active_recovery_key(&req.tenant_id)?.as_deref() != Some(owner.public_key.as_str())
    {
        return Ok(refuse(401, "key_mismatch"));
    }
    // The owner approved one exact key. A proof for any other key is a substitution.
    if agent_key != agent.public_key
        || approval.target_public_key.as_deref() != Some(agent.public_key.as_str())
    {
        return Ok(refuse(401, "substituted_key"));
    }

    let owner_fingerprint = pairing::address_of(&owner_raw);
    if let Err(e) = challenges.verify(&owner.challenge_id, &owner_raw, SIGN_DOMAIN, &owner_sig) {
        enrollment_audit(
            audit,
            &owner_fingerprint,
            &req.tenant_id,
            AuditResult::Denied,
            None,
        );
        return Ok(proof_failure(e));
    }
    if let Err(e) = challenges.verify(&agent.id, &agent_raw, SIGN_DOMAIN, &agent_sig) {
        enrollment_audit(
            audit,
            &owner_fingerprint,
            &req.tenant_id,
            AuditResult::Denied,
            None,
        );
        return Ok(proof_failure(e));
    }

    let agent_id = uuid::Uuid::new_v4().to_string();
    match reg.complete_enrollment(
        &agent_id,
        &req.tenant_id,
        &address,
        &agent.public_key,
        pairing::now(),
    )? {
        ClaimOutcome::Claimed(agent_id) => {
            let detail = serde_json::json!({
                "action": "enroll",
                "tenant_id": req.tenant_id,
                "agent_id": agent_id,
                "agent_fingerprint": pairing::address_of(&agent_raw),
                "owner_fingerprint": owner_fingerprint,
                "role": wire::MEMBER_ROLE,
                "grants": wire::MEMBER_GRANTS,
            });
            enrollment_audit(
                audit,
                &owner_fingerprint,
                &req.tenant_id,
                AuditResult::Allowed,
                Some(&detail),
            );
            Ok(answer(201, &AgentRef { agent_id }))
        }
        ClaimOutcome::AlreadyYours(_) => Ok(refuse(409, "already_enrolled")),
        ClaimOutcome::Conflict => Ok(refuse(409, "conflict")),
        ClaimOutcome::Expired => Ok(refuse(410, "expired")),
    }
}

/// A completed claim or recovery, named again with no new credential.
fn replay(agent_id: Option<String>, recovered: Option<Recovered>) -> Answer {
    answer(
        409,
        &Refusal {
            reason: "replay".into(),
            agent_id,
            recovered,
        },
    )
}

fn recovered(target: &crate::registry::RecoveryTarget, old: &str) -> Recovered {
    Recovered {
        agent_id: target.agent_id.clone(),
        pairing_address: target.address.clone(),
        revoked_address: old.to_string(),
    }
}
