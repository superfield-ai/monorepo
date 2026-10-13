//! The worker's side of claim and session proof of possession (`platform/docs/onboarding.md`, section 2).
//!
//! A claim binds a live, unclaimed pairing address to an agent that proves it holds a P-256 key. The
//! challenge comes from `melt-auth`'s one-time challenge store and binds the origin, the protocol version,
//! the pairing address, the public key, and the claim ID. The agent's CCSD daemon signs its domain prefix
//! followed by the challenge bytes. The first valid claim wins. A repeat of a completed claim is refused
//! with the recorded principal and no new credential. A session challenge lets a claimed agent prove
//! possession again later.
//!
//! The first claim also creates the agent's tenant, in the same statement (`platform/docs/architecture.md`,
//! "Tenants and Git ingress"). A recovery keeps it. An agent enrolled before tenants existed gets a new
//! tenant when it next proves possession for a session.
//!
//! The worker records the principal. It holds no signing key, so the edge issues the session token.
//!
//! Operations. Each body is a JSON record from `wire.rs`. A refusal answers a [`Refusal`], and the reasons
//! below are its `reason`. A body that does not parse answers 400.
//! - `claim.challenge`: [`AddressChallenge`] -> 201 [`Challenge`]; 404 unknown address; 410 expired; 409
//!   already claimed; 400 bad input.
//! - `claim.submit`: [`Proof`] -> 201 [`AgentRef`]; 409 `replay` with the agent for a completed claim, or
//!   `conflict` when another key holds the address; 401 bad proof; 410 expired.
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
//! Recovery is the policy in `platform/docs/onboarding.md`, section 2: an enrolled agent proves possession
//! against a fresh challenge that binds the new address, and the agent's old address is revoked.
//!
//! Every operation answers 503 when the worker has no database, and 500 when the store fails.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_auth::challenge::{ChallengeError, ChallengeStore};
use melt_cred::ccsd::SIGN_DOMAIN;

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::pairing;
use crate::registry::{uuid_shape, ClaimOutcome, Claimable, RecoveryOutcome, Registry};
use crate::wire::{
    self, AddressChallenge, Agent, AgentRef, BrowserRole, Challenge, KeyChallenge, Proof,
    Recovered, Refusal,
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
pub fn handle(op: &str, body: &str, store: Option<(&Registry, &ChallengeStore)>) -> Answer {
    let Some((reg, challenges)) = store else {
        return refuse(503, "claims need the database");
    };
    let result = match op {
        "claim.challenge" => with(body, |r: AddressChallenge| {
            claim_challenge(
                reg,
                challenges,
                &r.origin,
                &r.pairing_address,
                &r.public_key,
            )
        }),
        "claim.submit" => with(body, |r: Proof| {
            claim_submit(reg, challenges, &r.id, &r.public_key, &r.signature)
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
        _ => Ok(refuse(400, "")),
    };
    result.unwrap_or_else(|_| refuse(500, ""))
}

type Result<T> = std::result::Result<T, melt_pg::PgError>;

fn claim_challenge(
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
    match reg.claimable(address, pairing::now())? {
        Claimable::Yes => {}
        Claimable::Claimed => return Ok(refuse(409, "claimed")),
        Claimable::Expired => return Ok(refuse(410, "expired")),
        Claimable::Unknown => return Ok(refuse(404, "")),
    }
    let context = format!(
        "superfield-claim\norigin={origin}\nprotocol={PROTOCOL_VERSION}\naddress={address}"
    );
    let issued = match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
        Ok(c) => c,
        Err(e) => return Ok(proof_failure(e)),
    };
    reg.record_claim(&issued.id, address, key)?;
    Ok(challenge(&issued))
}

fn decode_parts(key: &str, sig: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    Some((
        pairing::parse_public_key(key)?,
        URL_SAFE_NO_PAD.decode(sig.trim()).ok()?,
    ))
}

fn claim_submit(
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
    let Some((address, claimed_key)) = reg.claim_target(id)? else {
        return Ok(refuse(401, ""));
    };
    match challenges.verify(id, &raw, SIGN_DOMAIN, &signature) {
        Ok(()) => {}
        Err(ChallengeError::Replayed) => {
            // A completed claim keeps its outcome: name the principal, issue nothing.
            return Ok(match reg.agent_by_key(&claimed_key)? {
                Some(agent) if claimed_key == key => replay(Some(agent), None),
                _ => refuse(409, "replay"),
            });
        }
        Err(e) => return Ok(proof_failure(e)),
    }
    let agent_id = uuid::Uuid::new_v4().to_string();
    let tenant_id = uuid::Uuid::new_v4().to_string();
    Ok(
        match reg.complete_claim(&agent_id, &tenant_id, &address, key, pairing::now())? {
            ClaimOutcome::Claimed(agent_id) => answer(201, &AgentRef { agent_id }),
            ClaimOutcome::AlreadyYours(id) => replay(Some(id), None),
            ClaimOutcome::Conflict => refuse(409, "conflict"),
            ClaimOutcome::Expired => refuse(410, "expired"),
        },
    )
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
    if reg.claim_target(id).ok().flatten().is_some() {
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
        Some((pairing_address, public_key, claimed_at, tenant)) => answer(
            200,
            &Agent {
                agent_id: id.to_string(),
                pairing_address,
                public_key,
                claimed_at,
                tenant_id: (!tenant.is_empty()).then_some(tenant),
            },
        ),
        None => refuse(404, ""),
    })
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
