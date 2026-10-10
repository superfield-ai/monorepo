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
//! Operations, all plain text separated by newlines:
//! - `claim.challenge`: `origin\naddress\npublic_key` -> 201 `claim_id\nexpires_at\nmessage`; 404 unknown
//!   address; 410 expired; 409 already claimed; 400 bad input.
//! - `claim.submit`: `claim_id\npublic_key\nsignature` -> 201 `agent_id`; 409 `replay\nagent_id` for a
//!   completed claim or `conflict` when another key holds the address; 401 bad proof; 410 expired.
//! - `session.challenge`: `origin\npublic_key` -> 201 `challenge_id\nexpires_at\nmessage`; 404 no agent.
//! - `session.submit`: `challenge_id\npublic_key\nsignature` -> 200 `agent_id`; 401 bad proof; 410 expired.
//! - `agent.get`: `agent_id` -> 200 `agent_id\naddress\npublic_key\ncreated_at\ntenant_id`; 404.
//! - `recovery.challenge`: `origin\naddress\npublic_key` -> 201 `challenge_id\nexpires_at\nmessage`; 404
//!   `agent` when the key is not an enrolled agent, 404 for an unknown address; 410 expired; 409 claimed.
//! - `recovery.submit`: `challenge_id\npublic_key\nsignature` -> 200 `agent_id\nnew_address\nold_address`;
//!   409 `replay\nagent_id\nnew_address\nold_address` for a completed recovery, or `claimed` when the new
//!   address was taken first; 404 `agent`; 401 bad proof; 410 expired.
//! - `browser.challenge`: `origin\npublic_key` -> 201 `challenge_id\nexpires_at\nmessage`; 404 unknown
//!   address; 410 `revoked`.
//! - `browser.submit`: `challenge_id\npublic_key\nsignature` -> 200 `address\ntenant_id`; 403 `no_role`;
//!   401 bad proof, a high-S signature included; 410 expired.
//!
//! Recovery is the policy in `platform/docs/onboarding.md`, section 2: an enrolled agent proves possession
//! against a fresh challenge that binds the new address, and the agent's old address is revoked.
//!
//! Every operation answers 503 when the worker has no database, and 500 when the store fails.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_auth::challenge::{ChallengeError, ChallengeStore};
use melt_cred::ccsd::SIGN_DOMAIN;

use crate::pairing;
use crate::registry::{uuid_shape, ClaimOutcome, Claimable, RecoveryOutcome, Registry};

/// How long a claim or session challenge lives.
pub const CHALLENGE_TTL_SECS: u64 = 120;
/// The protocol version bound into every challenge.
pub const PROTOCOL_VERSION: &str = "1";

/// One operation's answer.
pub struct Answer(pub u16, pub String);

fn answer(status: u16, body: impl Into<String>) -> Answer {
    Answer(status, body.into())
}

fn proof_failure(e: ChallengeError) -> Answer {
    match e {
        ChallengeError::Expired => answer(410, "expired"),
        ChallengeError::Replayed => answer(409, "replay"),
        ChallengeError::StoreUnavailable(_) | ChallengeError::Unavailable => answer(500, ""),
        ChallengeError::Malformed
        | ChallengeError::Unknown
        | ChallengeError::KeyMismatch
        | ChallengeError::HighS
        | ChallengeError::BadSignature => answer(401, ""),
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
        return answer(503, "claims need the database");
    };
    let lines: Vec<&str> = body.split('\n').collect();
    let result = match (op, lines.as_slice()) {
        ("claim.challenge", [origin, address, key]) => {
            claim_challenge(reg, challenges, origin, address, key)
        }
        ("claim.submit", [id, key, sig]) => claim_submit(reg, challenges, id, key, sig),
        ("session.challenge", [origin, key]) => session_challenge(reg, challenges, origin, key),
        ("session.submit", [id, key, sig]) => session_submit(reg, challenges, id, key, sig),
        ("agent.get", [id]) => agent_get(reg, id),
        ("recovery.challenge", [origin, address, key]) => {
            recovery_challenge(reg, challenges, origin, address, key)
        }
        ("recovery.submit", [id, key, sig]) => recovery_submit(reg, challenges, id, key, sig),
        ("browser.challenge", [origin, key]) => browser_challenge(reg, challenges, origin, key),
        ("browser.submit", [id, key, sig]) => browser_submit(reg, challenges, id, key, sig),
        _ => Ok(answer(400, "")),
    };
    result.unwrap_or_else(|_| answer(500, ""))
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
        return Ok(answer(400, ""));
    };
    if !pairing::is_address(address) || !origin_ok(origin) {
        return Ok(answer(400, ""));
    }
    match reg.claimable(address, pairing::now())? {
        Claimable::Yes => {}
        Claimable::Claimed => return Ok(answer(409, "claimed")),
        Claimable::Expired => return Ok(answer(410, "expired")),
        Claimable::Unknown => return Ok(answer(404, "")),
    }
    let context = format!(
        "superfield-claim\norigin={origin}\nprotocol={PROTOCOL_VERSION}\naddress={address}"
    );
    let issued = match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
        Ok(c) => c,
        Err(e) => return Ok(proof_failure(e)),
    };
    reg.record_claim(&issued.id, address, key)?;
    Ok(answer(
        201,
        format!(
            "{}\n{}\n{}",
            issued.id,
            issued.expires_at,
            URL_SAFE_NO_PAD.encode(&issued.message)
        ),
    ))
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
        return Ok(answer(400, ""));
    };
    if uuid_shape(id).is_none() {
        return Ok(answer(401, ""));
    }
    let Some((address, claimed_key)) = reg.claim_target(id)? else {
        return Ok(answer(401, ""));
    };
    match challenges.verify(id, &raw, SIGN_DOMAIN, &signature) {
        Ok(()) => {}
        Err(ChallengeError::Replayed) => {
            // A completed claim keeps its outcome: name the principal, issue nothing.
            return Ok(match reg.agent_by_key(&claimed_key)? {
                Some(agent) if claimed_key == key => answer(409, format!("replay\n{agent}")),
                _ => answer(409, "replay"),
            });
        }
        Err(e) => return Ok(proof_failure(e)),
    }
    let agent_id = uuid::Uuid::new_v4().to_string();
    let tenant_id = uuid::Uuid::new_v4().to_string();
    Ok(
        match reg.complete_claim(&agent_id, &tenant_id, &address, key, pairing::now())? {
            ClaimOutcome::Claimed(id) => answer(201, id),
            ClaimOutcome::AlreadyYours(id) => answer(409, format!("replay\n{id}")),
            ClaimOutcome::Conflict => answer(409, "conflict"),
            ClaimOutcome::Expired => answer(410, "expired"),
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
        return Ok(answer(400, ""));
    };
    if !origin_ok(origin) {
        return Ok(answer(400, ""));
    }
    let address = pairing::address_of(&raw);
    match reg.lookup_pairing(&address, pairing::now())? {
        pairing::State::Unknown => return Ok(answer(404, "")),
        pairing::State::Revoked => return Ok(answer(410, "revoked")),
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
    Ok(answer(
        201,
        format!(
            "{}\n{}\n{}",
            issued.id,
            issued.expires_at,
            URL_SAFE_NO_PAD.encode(&issued.message)
        ),
    ))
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
        return Ok(answer(400, ""));
    };
    if uuid_shape(id).is_none() {
        return Ok(answer(401, ""));
    }
    // Only a browser-session challenge, for this key's own address, counts.
    let address = pairing::address_of(&raw);
    if reg.browser_challenge_target(id)?.as_deref() != Some(address.as_str()) {
        return Ok(answer(401, ""));
    }
    if let Err(e) = challenges.verify(id, &raw, b"", &signature) {
        return Ok(match e {
            ChallengeError::Replayed => answer(401, ""),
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
        Some(tenant) => {
            reg.record_browser_proof(&address)?;
            answer(200, format!("{address}\n{tenant}"))
        }
        None => answer(403, "no_role"),
    })
}

fn session_challenge(
    reg: &Registry,
    challenges: &ChallengeStore,
    origin: &str,
    key: &str,
) -> Result<Answer> {
    let Some(raw) = pairing::parse_public_key(key) else {
        return Ok(answer(400, ""));
    };
    if !origin_ok(origin) {
        return Ok(answer(400, ""));
    }
    let Some(agent) = reg.agent_by_key(key)? else {
        return Ok(answer(404, ""));
    };
    let context =
        format!("superfield-session\norigin={origin}\nprotocol={PROTOCOL_VERSION}\nagent={agent}");
    Ok(
        match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
            Ok(c) => answer(
                201,
                format!(
                    "{}\n{}\n{}",
                    c.id,
                    c.expires_at,
                    URL_SAFE_NO_PAD.encode(&c.message)
                ),
            ),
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
        return Ok(answer(400, ""));
    };
    // A claim challenge is not a session challenge, even for the same key.
    if reg.claim_target(id).ok().flatten().is_some() {
        return Ok(answer(401, ""));
    }
    if let Err(e) = challenges.verify(id, &raw, SIGN_DOMAIN, &signature) {
        return Ok(match e {
            ChallengeError::Replayed => answer(401, ""),
            other => proof_failure(other),
        });
    }
    let Some(agent) = reg.agent_by_key(key)? else {
        return Ok(answer(401, ""));
    };
    // An agent enrolled before tenants existed gets its own tenant now. Any other agent keeps its tenant.
    reg.adopt_tenant(&agent, &uuid::Uuid::new_v4().to_string())?;
    Ok(answer(200, agent))
}

fn recovery_challenge(
    reg: &Registry,
    challenges: &ChallengeStore,
    origin: &str,
    address: &str,
    key: &str,
) -> Result<Answer> {
    let Some(raw) = pairing::parse_public_key(key) else {
        return Ok(answer(400, ""));
    };
    if !pairing::is_address(address) || !origin_ok(origin) {
        return Ok(answer(400, ""));
    }
    let Some(agent) = reg.agent_by_key(key)? else {
        return Ok(answer(404, "agent"));
    };
    match reg.claimable(address, pairing::now())? {
        Claimable::Yes => {}
        Claimable::Claimed => return Ok(answer(409, "claimed")),
        Claimable::Expired => return Ok(answer(410, "expired")),
        Claimable::Unknown => return Ok(answer(404, "")),
    }
    let context = format!(
        "superfield-recovery\norigin={origin}\nprotocol={PROTOCOL_VERSION}\nagent={agent}\naddress={address}"
    );
    let issued = match challenges.issue(&raw, context.as_bytes(), CHALLENGE_TTL_SECS) {
        Ok(c) => c,
        Err(e) => return Ok(proof_failure(e)),
    };
    reg.record_recovery(&issued.id, &agent, address, key)?;
    Ok(answer(
        201,
        format!(
            "{}\n{}\n{}",
            issued.id,
            issued.expires_at,
            URL_SAFE_NO_PAD.encode(&issued.message)
        ),
    ))
}

fn recovery_submit(
    reg: &Registry,
    challenges: &ChallengeStore,
    id: &str,
    key: &str,
    sig: &str,
) -> Result<Answer> {
    let Some((raw, signature)) = decode_parts(key, sig) else {
        return Ok(answer(400, ""));
    };
    if uuid_shape(id).is_none() {
        return Ok(answer(401, ""));
    }
    let Some(target) = reg.recovery_target(id)? else {
        return Ok(answer(401, ""));
    };
    match challenges.verify(id, &raw, SIGN_DOMAIN, &signature) {
        Ok(()) => {}
        Err(ChallengeError::Replayed) => {
            // A completed recovery keeps its outcome and changes nothing.
            return Ok(match target.revoked {
                Some(old) if target.public_key == key => answer(
                    409,
                    format!("replay\n{}\n{}\n{old}", target.agent_id, target.address),
                ),
                _ => answer(409, "replay"),
            });
        }
        Err(e) => return Ok(proof_failure(e)),
    }
    Ok(match reg.complete_recovery(id, &target, pairing::now())? {
        RecoveryOutcome::Recovered(old) => answer(
            200,
            format!("{}\n{}\n{old}", target.agent_id, target.address),
        ),
        RecoveryOutcome::UnknownAgent => answer(404, "agent"),
        RecoveryOutcome::Claimed => answer(409, "claimed"),
        RecoveryOutcome::Expired => answer(410, "expired"),
    })
}

fn agent_get(reg: &Registry, id: &str) -> Result<Answer> {
    Ok(match reg.agent(id)? {
        Some((address, key, created, tenant)) => {
            answer(200, format!("{id}\n{address}\n{key}\n{created}\n{tenant}"))
        }
        None => answer(404, ""),
    })
}
