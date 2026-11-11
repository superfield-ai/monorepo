//! The API-to-worker protocol, over melt-quic.
//!
//! Every operation body is one JSON record, read and written by serde_json into the structs below. A
//! field can hold any string, so no value can smuggle a separator. A body that does not parse, or that
//! carries an unknown field, answers 400.
//!
//! - `repo.create`: [`RepoCreate`] -> 201 [`RepoCreated`], 400, 404, 409, or 500.
//! - `pairing.register`: [`PairingKey`]. `pairing.lookup`: [`PairingAddress`]. Both answer [`PairingState`]:
//!   201 newly registered, 200 live, 410 expired or revoked, 404 unknown, 400 bad input, 500 store
//!   failure. A refusal may carry an empty body.
//! - `refs.list` and `refs.protect`: a [`RefsRequest`] -> 200 or 201 [`RefsAnswer`], 400, 404, 409, 501, or 500.
//! - The claim, session, recovery, and browser operations are listed in `claims.rs`.
//! - The billing and payment operations are listed in `billing.rs` and `payments.rs`.
//! - `git.backend` request: a [`GitRequest`] record, a blank line, then the request body. The response
//!   status is the Git backend's, then a [`GitHeaders`] record, a blank line, and the response body.
//!   Compact JSON holds no raw line break, so the blank line always ends the record. Git packs stream
//!   without being held in memory.

use bytes::{Bytes, BytesMut};
use melt_quic::RecvStream;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const MAX_HEAD: usize = 16 * 1024;

/// Read one operation body. `None` when it is not JSON of the shape `T` names.
pub fn parse<T: DeserializeOwned>(body: &[u8]) -> Option<T> {
    serde_json::from_slice(body).ok()
}

/// Write one operation body.
pub fn to_body<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("a wire record always serializes")
}

/// `repo.create`. An agent may leave `owner` empty, and gets its tenant ID.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepoCreate {
    pub principal: String,
    pub owner: String,
    pub name: String,
}

/// What `repo.create` answers with 201.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoCreated {
    pub owner: String,
}

/// `refs.list` and `refs.protect`. `refs.protect` names the `ref_name` to protect. `refs.list` leaves it out.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RefsRequest {
    pub principal: String,
    pub owner: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
}

/// What `refs.list` and `refs.protect` answer: the default branch, then each named protected ref.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefsAnswer {
    pub default_ref: String,
    pub named_refs: Vec<String>,
}

/// `pairing.register`: a base64url P-256 public key.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingKey {
    pub public_key: String,
}

/// `pairing.lookup`: a pairing address.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingAddress {
    pub address: String,
}

/// A pairing answer. `claims` says the server takes claims. `revoked` says a recovery revoked a refused
/// address.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingState {
    pub address: String,
    pub expires_at: u64,
    pub claims: bool,
    pub revoked: bool,
}

/// `recovery.challenge`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddressChallenge {
    pub origin: String,
    pub pairing_address: String,
    pub public_key: String,
}

/// `claim.challenge`: the agent's key, and the fresh recovery key the first claim binds to the new tenant
/// (`platform/docs/onboarding.md`, "Recovery-key protocol and provisioning").
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimChallengeRequest {
    pub origin: String,
    pub pairing_address: String,
    pub public_key: String,
    pub recovery_public_key: String,
}

/// What `claim.challenge` answers: the agent's challenge, and the recovery key's challenge for the same claim.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimChallenge {
    pub id: String,
    pub expires_at: u64,
    pub message: String,
    pub recovery_challenge: Challenge,
}

/// `claim.submit`: the agent's proof, and the recovery key's proof over its challenge for this claim.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimProof {
    pub id: String,
    pub public_key: String,
    pub signature: String,
    pub recovery_proof: RecoveryKeySubmitRequest,
}

/// `session.challenge` and `browser.challenge`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyChallenge {
    pub origin: String,
    pub public_key: String,
}

/// Every challenge answer. `message` is base64url.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Challenge {
    pub id: String,
    pub expires_at: u64,
    pub message: String,
}

/// `session.submit`, `recovery.submit`, and `browser.submit`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub id: String,
    pub public_key: String,
    pub signature: String,
}

/// One agent: the `agent.get` request, and the answer of `claim.submit` and `session.submit`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRef {
    pub agent_id: String,
}

/// What `agent.get` answers.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub agent_id: String,
    pub pairing_address: String,
    pub public_key: String,
    pub claimed_at: String,
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub recovery_ready: bool,
    #[serde(default)]
    pub recovery_key_fingerprint: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub grants: Vec<String>,
}

/// A request for a tenant recovery-key challenge.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryKeyChallengeRequest {
    pub origin: String,
    pub tenant_id: String,
    pub action: String,
    pub public_key: String,
    #[serde(default)]
    pub target_public_key: Option<String>,
}

/// The grants every agent holds: the scopes of its session. A claim and an enrollment record them. None of them
/// is recovery authority, which only the tenant's recovery key carries (`platform/docs/onboarding.md`,
/// "Organization recovery and ownership").
pub const MEMBER_GRANTS: [&str; 4] = ["agent:self", "repo:create", "git:read", "git:write"];

/// The role every agent holds. The owner is the recovery-key holder, never an agent.
pub const MEMBER_ROLE: &str = "member";

/// `agent_enrollment.challenge`: a new agent asks to join `tenant_id` and bind `pairing_address`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentEnrollmentChallengeRequest {
    pub origin: String,
    pub tenant_id: String,
    pub pairing_address: String,
    pub public_key: String,
}

/// `agent_enrollment.submit`: the owner's proof over an `enroll` recovery-key challenge that names the new key,
/// and the new agent's proof over its enrollment challenge.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentEnrollmentSubmitRequest {
    pub tenant_id: String,
    pub owner_proof: RecoveryKeySubmitRequest,
    pub agent_proof: Proof,
}

/// A proof submission for a tenant recovery-key challenge.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryKeySubmitRequest {
    pub challenge_id: String,
    pub public_key: String,
    pub signature: String,
}

// SCOUT(platform-onboarding-rate-limit-and-purge) REMOVE: only the deleted open status route uses this struct; delete
// it and its import in claims.rs.
/// Status of tenant recovery-key authority.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryKeyStatus {
    pub tenant_id: String,
    pub recovery_ready: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_key_fingerprint: Option<String>,
}

/// Result of a recovery-key operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryKeyResult {
    pub tenant_id: String,
    pub action: String,
    pub status: String,
    pub recovery_ready: bool,
    pub key_fingerprint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified: Option<bool>,
}

/// What `recovery.submit` answers: the agent, its new address, and the address it revoked.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recovered {
    pub agent_id: String,
    pub pairing_address: String,
    pub revoked_address: String,
}

/// What `organization_restore.submit` answers: the new agent, and the agents and pairing addresses the restoration
/// retired (`platform/docs/onboarding.md`, "Recovery after losing every agent key").
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Restored {
    pub agent_id: String,
    pub tenant_id: String,
    pub retired_agents: Vec<String>,
    pub revoked_addresses: Vec<String>,
}

/// What `browser.submit` answers: the browser's address and the tenant whose billing role it holds.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserRole {
    pub pairing_address: String,
    pub tenant_id: String,
}

/// A refused claim operation. `reason` is a word such as `replay`, `conflict`, `claimed`, `agent`, or
/// `expired`. A replay names the recorded outcome when the caller holds the right key.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovered: Option<Recovered>,
}

// SCOUT(platform-edge-hygiene-and-dead-surface) REMOVE: record of the dead `billing.admit` operation; delete.
/// `billing.admit`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admit {
    pub origin: String,
    pub agent: String,
    pub service: String,
    pub unit: String,
}

/// `credit.device_challenge`, `credit.decide`, `credit.accept`, and `credit.ledger`. `request` is the agent's
/// body, as it sent it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credit {
    pub origin: String,
    pub agent: String,
    pub request: String,
}

/// `billing.page`. `scopes` are the roles the browser session holds.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingPage {
    pub billing_id: String,
    pub address: String,
    pub scopes: Vec<String>,
}

/// `billing.checkout`. `request` is the browser's checkout body, as it sent it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkout {
    pub origin: String,
    pub billing_id: String,
    pub address: String,
    pub scopes: Vec<String>,
    pub request: String,
}

/// `payments.settle`: the provider's notice, as it sent it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settle {
    pub notice: String,
}

/// `mockpay.show` and `mockpay.confirm`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MockSession {
    pub session_id: String,
}

// SCOUT(platform-edge-hygiene-and-dead-surface) REMOVE: records of the dead `ledger.totals` and `usage.enqueue`
// operations (`LedgerTotals` here, `Enqueued` below); delete with `billing::handle`.
/// `ledger.totals`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerTotals {
    pub tenant_id: String,
}

/// What `usage.enqueue` answers with 202. `created` is false when the idempotency key was queued before.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enqueued {
    pub task_id: String,
    pub created: bool,
}

/// The head of a `git.backend` request.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GitRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub content_type: String,
    pub content_length: String,
    /// The request's `Content-Encoding`: git gzips a fetch request over about 1 KB.
    #[serde(default)]
    pub content_encoding: String,
    /// The request's `Git-Protocol`: how a client asks for protocol v2.
    #[serde(default)]
    pub git_protocol: String,
    pub principal: String,
}

/// The head of a `git.backend` answer: the backend headers the worker allows, as name and value pairs.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GitHeaders {
    pub headers: Vec<(String, String)>,
}

/// Read until the blank line that ends a header block. Returns the block (without the blank line)
/// and any body bytes that arrived with it.
pub async fn read_head(recv: &mut RecvStream) -> Result<(String, Bytes), &'static str> {
    let mut buf = BytesMut::new();
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
            let head = std::str::from_utf8(&buf[..pos]).map_err(|_| "header block is not text")?;
            let head = head.to_string();
            let rest = buf.split_off(pos + 2).freeze();
            return Ok((head, rest));
        }
        if buf.len() > MAX_HEAD {
            return Err("header block too large");
        }
        match recv.read_chunk(MAX_HEAD, true).await {
            Ok(Some(chunk)) => buf.extend_from_slice(&chunk.bytes),
            Ok(None) => return Err("stream ended inside the header block"),
            Err(_) => return Err("stream failed inside the header block"),
        }
    }
}

pub fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// A header value or name must not smuggle a line break into the block.
pub fn clean_line(value: &str) -> bool {
    !value.bytes().any(|b| b == b'\n' || b == b'\r' || b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_components_are_one_safe_path_segment() {
        for invalid in ["", ".", "..", ".hidden", "a/b", "a\\b", "a%2fb", "a b"] {
            assert!(!valid_component(invalid), "{invalid}");
        }
        assert!(valid_component("team-1"));
    }

    #[test]
    fn a_field_holds_any_string_and_cannot_smuggle_a_separator() {
        let sent = RepoCreate {
            principal: "dev:ops".into(),
            owner: "a\nb\tc\"d".into(),
            name: "caf\u{e9}".into(),
        };
        let body = to_body(&sent);
        assert!(!body.contains('\n'), "{body}");
        assert_eq!(parse::<RepoCreate>(body.as_bytes()), Some(sent));
        let head = to_body(&GitRequest {
            method: "GET".into(),
            path: "/a/b.git/info/refs".into(),
            query: "x\n\ny".into(),
            content_type: String::new(),
            content_length: String::new(),
            content_encoding: String::new(),
            git_protocol: String::new(),
            principal: "dev:ops".into(),
        });
        assert!(!head.contains("\n\n"), "{head}");
    }

    #[test]
    fn unknown_or_malformed_bodies_do_not_parse() {
        let ok = br#"{"principal":"dev:ops","owner":"","name":"app"}"#;
        assert!(parse::<RepoCreate>(ok).is_some());
        for bad in [
            &br#"{"principal":"dev:ops","owner":"","name":"app","extra":1}"#[..],
            br#"{"principal":"dev:ops","name":"app"}"#,
            b"dev:ops\n\napp",
            b"",
        ] {
            assert!(
                parse::<RepoCreate>(bad).is_none(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn header_lines_cannot_carry_line_breaks() {
        assert!(clean_line("text/plain"));
        assert!(!clean_line("a\nb"));
        assert!(!clean_line("a\rb"));
    }
}
