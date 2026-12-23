//! The verifier of flowd's signed execution receipts (`platform/docs/architecture.md`, "CI runs and flowd receipts").
//!
//! The one copy. The executable's dispatcher uses it to end a CI request (`ci_runs.rs`, which states the rules). The
//! forge uses it to prove a green before a landing (`forge/ci.rs`).

use std::collections::BTreeSet;

use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

// Plan: platform-forge-serial-queue (docs/prototypes/forge-prototype-plan.md §4.9 step 8; PRD P5)
// Intent: a proof of green is a type only a verification of a protected receipt can make.
// Approach: the executable is another crate. So the verifier sits in this library beside the proof's private
//           constructor. It moved here from `ci_runs.rs` with no check changed.
//           Two things beyond that verifier are here, and each needs an operator's own setting. A receipt of a
//           `protected-closed-account` install counts from the one key `PLATFORM_CI_CLOSED_ACCOUNT_KEY` names
//           (flowd-protected-install-on-hosted-platform). A reuse receipt counts for a request that was admitted with
//           `accept_reuse_receipt` (flowd-reuse-receipt), and it never lands anything.
// Status: implemented, compile only, untested here. The verifier's unit tests stay in `ci_runs.rs`. No host signs either
//         of the two today.
/// The receipt schema Platform verifies: flowd's context string and payload version.
pub const RECEIPT_SCHEMA: &str = "flowd.execution-receipt.v2";
/// The bytes before the canonical payload in the signed message.
pub const RECEIPT_DOMAIN_PREFIX: &[u8] = b"flowd.execution-receipt.v2\0";
/// The only receipt signature algorithm.
pub const RECEIPT_ALGORITHM: &str = "ed25519";
/// The canonicalizer version a payload must name (flowd's `jcs::JCS_VERSION`).
pub const CANON_VERSION: u32 = 1;
/// The install profile a green receipt must name.
pub const PROTECTED: &str = "protected";
/// flowd's install profile for one ordinary user id. It counts only under the prototype setting of [`Binding`].
pub const DEVELOPER: &str = "developer";
/// flowd's closed-account profile (`ctl/docs/technical/daemon.md` section 9.5). It counts for one named key only.
pub const CLOSED_ACCOUNT: &str = "protected-closed-account";
/// The schema of flowd's receipt for a reused result (`forge_flowd_protocol::forge_host::ReuseReceiptPayload`).
pub const REUSE_SCHEMA: &str = "flowd.reuse-receipt.v1";
/// The bytes before the canonical payload in a reuse receipt's signed message.
const REUSE_DOMAIN_PREFIX: &[u8] = b"flowd.reuse-receipt.v1\0";
/// The Git object format Superfield repositories use.
pub const OBJECT_FORMAT: &str = "sha1";
/// The oldest receipt Platform accepts, in seconds since it was created.
pub const FRESHNESS_SECS: u64 = 24 * 60 * 60;
/// How far in the future a receipt's creation time may be, for clock skew.
pub const FUTURE_SKEW_SECS: u64 = 300;
/// The setting that names the trusted receipt keys.
pub const KEYS_ENV: &str = "PLATFORM_CI_RECEIPT_KEYS";
/// The setting that names the one key of [`KEYS_ENV`] whose closed-account receipts count as well. Unset, none do.
pub const CLOSED_ACCOUNT_KEY_ENV: &str = "PLATFORM_CI_CLOSED_ACCOUNT_KEY";
/// The largest integer the restricted canonical layer accepts (2^53 - 1).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

// ---- The receipt wire format (flowd `forge_flowd_protocol::receipts`) ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StepResult {
    step_id: String,
    status: String,
    exit_code: Option<i64>,
    started_at: u64,
    finished_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildProvenance {
    recipe_digest: String,
    context: String,
    base_image: String,
    result_image: String,
    result_digest: Option<String>,
    entrypoint: Vec<String>,
    platform: String,
}

/// The signed payload. Every field is required: an absent one is a parse error, never a default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    schema: String,
    algorithm: String,
    canon_version: u32,
    issuer: String,
    key_id: String,
    project_id: String,
    source_oid: String,
    object_format: String,
    expected_trunk_oid: String,
    execution_id: String,
    attempt_id: String,
    manifest_digest: String,
    manifest_format: u32,
    manifest_schema: String,
    policy_version: String,
    required_step_results: Vec<StepResult>,
    build: Option<BuildProvenance>,
    platform: String,
    execution_profile: String,
    install_profile: String,
    created_at: u64,
    started_at: u64,
    finished_at: u64,
    outcome: String,
    cleanup_confirmed: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    payload: Payload,
    /// Hex Ed25519 signature over [`RECEIPT_DOMAIN_PREFIX`] and the canonical payload.
    signature: String,
    /// The public manifest flowd publishes beside the receipt. Platform does not rely on it: the payload binds its
    /// digest.
    #[serde(default)]
    #[allow(dead_code)]
    manifest: Option<Value>,
}

/// The signed payload of a reuse receipt. Every field is required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReusePayload {
    schema: String,
    algorithm: String,
    canon_version: u32,
    issuer: String,
    key_id: String,
    project_id: String,
    execution_id: String,
    attempt_id: String,
    source_oid: String,
    object_format: String,
    manifest_digest: String,
    policy_version: String,
    install_profile: String,
    required_step_ids: Vec<String>,
    fingerprint: String,
    reused: ReusedRun,
    outcome: String,
    created_at: u64,
}

/// The run a reuse stands on, as flowd signed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReusedRun {
    pub receipt_digest: String,
    pub key_id: String,
    pub execution_id: String,
    pub attempt_id: String,
    pub source_oid: String,
    pub manifest_digest: String,
    pub finished_at: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReuseReceipt {
    payload: ReusePayload,
    signature: String,
}

/// RFC 8785 canonical JSON of `value`, restricted to what a receipt holds: objects with ASCII keys, arrays,
/// strings, booleans, null, and integers within 2^53 - 1. Anything else is refused.
pub fn canonical(value: &Value, out: &mut String) -> Result<(), &'static str> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                if u > MAX_SAFE_INTEGER {
                    return Err("integer_out_of_range");
                }
                out.push_str(&u.to_string());
            } else if let Some(i) = n.as_i64() {
                if i.unsigned_abs() > MAX_SAFE_INTEGER {
                    return Err("integer_out_of_range");
                }
                out.push_str(&i.to_string());
            } else {
                return Err("non_integer_number");
            }
        }
        // serde_json escapes exactly what RFC 8785 escapes: the quote, the backslash, and control characters, with
        // the short forms and lowercase `\u00xx`.
        Value::String(s) => out.push_str(&serde_json::to_string(s).map_err(|_| "unencodable")?),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            // RFC 8785 sorts keys by UTF-16 code units. With ASCII keys that is byte order.
            if map.keys().any(|k| !k.is_ascii()) {
                return Err("non_ascii_key");
            }
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).map_err(|_| "unencodable")?);
                out.push(':');
                canonical(&map[k], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn canonical_payload(p: &impl Serialize) -> Result<String, &'static str> {
    let value = serde_json::to_value(p).map_err(|_| "unencodable")?;
    let mut out = String::new();
    canonical(&value, &mut out)?;
    Ok(out)
}

// ---- Trusted keys ----

/// The flowd receipt keys Platform trusts: key ID and raw 32-byte Ed25519 public key.
#[derive(Debug, Clone, Default)]
pub struct TrustedKeys {
    keys: Vec<(String, Vec<u8>)>,
    /// The key id whose closed-account receipts count.
    closed_account: Option<String>,
}

impl TrustedKeys {
    /// Parse `<key_id>:<64 hex>` entries, comma separated. A malformed or repeated entry is an error.
    pub fn parse(text: &str) -> Result<TrustedKeys, String> {
        let mut keys = Vec::new();
        let mut seen = BTreeSet::new();
        for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let Some((id, hex_key)) = entry.split_once(':') else {
                return Err(format!("{KEYS_ENV} entries are <key_id>:<hex public key>"));
            };
            let id_ok = id.strip_prefix("rk-").is_some_and(|h| {
                !h.is_empty() && h.len() <= 64 && h.bytes().all(|b| b.is_ascii_hexdigit())
            });
            if !id_ok {
                return Err(format!(
                    "{KEYS_ENV} names a key ID that is not rk-<hex>: {id}"
                ));
            }
            let bytes = hex::decode(hex_key)
                .ok()
                .filter(|b| b.len() == 32)
                .ok_or_else(|| format!("{KEYS_ENV}: the key {id} is not 32 bytes of hex"))?;
            if !seen.insert(id.to_string()) {
                return Err(format!("{KEYS_ENV} names the key {id} twice"));
            }
            keys.push((id.to_string(), bytes));
        }
        Ok(TrustedKeys {
            keys,
            closed_account: None,
        })
    }

    /// The same keys, taking the closed-account profile from `key_id` as well. It must be one of them.
    pub fn with_closed_account(mut self, key_id: &str) -> Result<TrustedKeys, String> {
        if self.get(key_id).is_none() {
            return Err(format!(
                "{CLOSED_ACCOUNT_KEY_ENV} names {key_id:?}, which {KEYS_ENV} does not name"
            ));
        }
        self.closed_account = Some(key_id.to_string());
        Ok(self)
    }

    /// Whether no key is trusted. Every receipt is then refused.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The keys from `PLATFORM_CI_RECEIPT_KEYS`, or none when it is unset, and the one that
    /// `PLATFORM_CI_CLOSED_ACCOUNT_KEY` names. A bad setting stops the worker.
    pub fn from_env() -> Result<TrustedKeys, String> {
        let keys = match std::env::var(KEYS_ENV) {
            Err(_) => TrustedKeys::default(),
            Ok(v) => TrustedKeys::parse(&v)?,
        };
        match std::env::var(CLOSED_ACCOUNT_KEY_ENV) {
            Err(std::env::VarError::NotPresent) => Ok(keys),
            Err(e) => Err(format!("{CLOSED_ACCOUNT_KEY_ENV}: {e}")),
            Ok(id) => keys.with_closed_account(id.trim()),
        }
    }

    fn get(&self, key_id: &str) -> Option<&[u8]> {
        self.keys
            .iter()
            .find(|(id, _)| id == key_id)
            .map(|(_, k)| k.as_slice())
    }
}

// ---- Verification ----

/// What admission pinned for one CI request. The receipt must name each.
#[derive(Debug, Clone)]
pub struct Binding<'a> {
    /// The Platform project, which is the flowd project the receipt names.
    pub project_id: &'a str,
    pub commit_sha: &'a str,
    pub workflow_digest: &'a str,
    pub policy_version: &'a str,
    // PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14): "a signed merge may be relaxed for the prototype"
    // and "we don't need protected install nor dedicated ci host". It is not a product setting. PRD P5 stands.
    /// Whether a receipt of a flowd install that is not protected (`developer`) counts for this request. False
    /// everywhere but for a project whose forge configuration has `prototype_only_accept_unprotected_flowd_receipt`.
    /// Every other check still runs: the trusted key, the signature, freshness, the project, the commit, the
    /// workflow, the policy and the outcome. A reuse receipt never takes it.
    pub prototype_unprotected_ok: bool,
}

/// The signature of `canonical` after `domain`, under `public_key`.
fn check_signature(
    public_key: &[u8],
    domain: &[u8],
    canonical: &str,
    signature: &str,
) -> Result<(), &'static str> {
    let signature = hex::decode(signature)
        .ok()
        .filter(|s| s.len() == 64)
        .ok_or("receipt_bad_signature")?;
    let mut message = Vec::with_capacity(domain.len() + canonical.len());
    message.extend_from_slice(domain);
    message.extend_from_slice(canonical.as_bytes());
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(&message, &signature)
        .map_err(|_| "receipt_bad_signature")
}

fn check_fresh(created_at: u64, now: u64) -> Result<(), &'static str> {
    if created_at > now.saturating_add(FUTURE_SKEW_SECS) {
        return Err("receipt_from_the_future");
    }
    if now > created_at.saturating_add(FRESHNESS_SECS) {
        return Err("receipt_stale");
    }
    Ok(())
}

/// A receipt that passed every check, with what it establishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// `sha256:` of the canonical payload.
    pub digest: String,
    pub key_id: String,
    pub issuer: String,
    pub install_profile: String,
    pub execution_id: String,
    pub attempt_id: String,
    pub project_id: String,
    pub source_oid: String,
    pub manifest_digest: String,
    pub policy_version: String,
    /// Empty for a reuse receipt, which names none.
    pub execution_profile: String,
    pub created_at: u64,
    /// The payload and signature, as stored.
    pub receipt: Value,
    /// The run whose result stands for this request. `None` when the request ran.
    pub reused: Option<ReusedRun>,
}

/// Verify `receipt` against what admission pinned. Answers the refusal reason on failure. `now` is in seconds since
/// the Unix epoch.
pub fn verify(
    receipt: Option<&Value>,
    binding: &Binding,
    keys: &TrustedKeys,
    now: u64,
) -> Result<Verified, &'static str> {
    let Some(raw) = receipt.filter(|v| !v.is_null()) else {
        return Err("receipt_missing");
    };
    let r: Receipt = serde_json::from_value(raw.clone()).map_err(|_| "receipt_malformed")?;
    let p = &r.payload;

    // 1. Versions.
    if p.schema != RECEIPT_SCHEMA
        || p.algorithm != RECEIPT_ALGORITHM
        || p.canon_version != CANON_VERSION
    {
        return Err("receipt_unsupported_version");
    }
    // 2. The key: an unknown key ID is refused before its signature is looked at.
    let Some(public_key) = keys.get(&p.key_id) else {
        return Err("receipt_untrusted_key");
    };
    // 3. The signature, before any field is believed.
    let canonical = canonical_payload(p).map_err(|_| "receipt_malformed")?;
    check_signature(public_key, RECEIPT_DOMAIN_PREFIX, &canonical, &r.signature)?;
    // 4. Only a protected install's receipt counts. A developer receipt verifies and is still refused. A closed-account
    //    receipt is refused too, unless the operator named this very key for it.
    match p.install_profile.as_str() {
        PROTECTED => {}
        CLOSED_ACCOUNT if keys.closed_account.as_deref() == Some(p.key_id.as_str()) => {}
        CLOSED_ACCOUNT => return Err("receipt_profile_not_accepted"),
        // PROTOTYPE ONLY (owner decisions 12 and 14 of the forge prototype plan): this one project takes flowd's
        // developer profile. The receipt is recorded and shown as unprotected.
        DEVELOPER if binding.prototype_unprotected_ok => {}
        _ => return Err("receipt_developer_profile"),
    }
    // 5. Freshness.
    check_fresh(p.created_at, now)?;
    // 6. The bindings admission pinned.
    if p.project_id != binding.project_id {
        return Err("receipt_wrong_project");
    }
    if p.source_oid != binding.commit_sha || p.object_format != OBJECT_FORMAT {
        return Err("receipt_wrong_commit");
    }
    if p.manifest_digest != binding.workflow_digest {
        return Err("receipt_wrong_workflow");
    }
    if p.policy_version != binding.policy_version {
        return Err("receipt_wrong_policy");
    }
    // 7. One whole successful attempt, cleaned up.
    let steps_ok = !p.required_step_results.is_empty()
        && p.required_step_results
            .iter()
            .all(|s| s.status == "succeeded" && s.exit_code == Some(0));
    if p.outcome != "succeeded" || !p.cleanup_confirmed || !steps_ok {
        return Err("receipt_not_succeeded");
    }
    if !valid_operation_id(&p.attempt_id) || !valid_operation_id(&p.execution_id) {
        return Err("receipt_malformed");
    }

    Ok(Verified {
        digest: format!(
            "sha256:{}",
            hex::encode(Sha256::digest(canonical.as_bytes()))
        ),
        key_id: p.key_id.clone(),
        issuer: p.issuer.clone(),
        install_profile: p.install_profile.clone(),
        execution_id: p.execution_id.clone(),
        attempt_id: p.attempt_id.clone(),
        project_id: p.project_id.clone(),
        source_oid: p.source_oid.clone(),
        manifest_digest: p.manifest_digest.clone(),
        policy_version: p.policy_version.clone(),
        execution_profile: p.execution_profile.clone(),
        created_at: p.created_at,
        receipt: json!({ "payload": serde_json::to_value(p).unwrap_or(Value::Null), "signature": r.signature }),
        reused: None,
    })
}

/// Whether `receipt` says it is a reuse receipt. It proves nothing.
pub fn is_reuse(receipt: &Value) -> bool {
    receipt["payload"]["schema"].as_str() == Some(REUSE_SCHEMA)
}

/// Verify a reuse receipt against what admission pinned, in the order of [`verify`]. The caller has to know that the
/// request was admitted with `accept_reuse_receipt`, and that the run it reuses made another request of the same
/// project green (`ci_runs.rs`, `record`). Only a `protected` install's reuse counts, whatever
/// [`CLOSED_ACCOUNT_KEY_ENV`] says, because flowd signs none under the closed-account profile.
pub fn verify_reuse(
    receipt: &Value,
    binding: &Binding,
    keys: &TrustedKeys,
    now: u64,
) -> Result<Verified, &'static str> {
    let r: ReuseReceipt =
        serde_json::from_value(receipt.clone()).map_err(|_| "receipt_malformed")?;
    let p = &r.payload;
    if p.schema != REUSE_SCHEMA
        || p.algorithm != RECEIPT_ALGORITHM
        || p.canon_version != CANON_VERSION
    {
        return Err("receipt_unsupported_version");
    }
    let public_key = keys.get(&p.key_id).ok_or("receipt_untrusted_key")?;
    let canonical = canonical_payload(p).map_err(|_| "receipt_malformed")?;
    check_signature(public_key, REUSE_DOMAIN_PREFIX, &canonical, &r.signature)?;
    match p.install_profile.as_str() {
        PROTECTED => {}
        CLOSED_ACCOUNT => return Err("receipt_profile_not_accepted"),
        _ => return Err("receipt_developer_profile"),
    }
    check_fresh(p.created_at, now)?;
    if p.project_id != binding.project_id {
        return Err("receipt_wrong_project");
    }
    if p.source_oid != binding.commit_sha || p.object_format != OBJECT_FORMAT {
        return Err("receipt_wrong_commit");
    }
    if p.manifest_digest != binding.workflow_digest {
        return Err("receipt_wrong_workflow");
    }
    if p.policy_version != binding.policy_version {
        return Err("receipt_wrong_policy");
    }
    // It never says that a step ran, and it stands on one earlier run under the same key.
    let from = &p.reused;
    if p.outcome != "reused" || p.required_step_ids.is_empty() || p.fingerprint.is_empty() {
        return Err("receipt_not_succeeded");
    }
    if from.key_id != p.key_id
        || from.finished_at > p.created_at
        || from.attempt_id == p.attempt_id
        || [
            &p.attempt_id,
            &p.execution_id,
            &from.attempt_id,
            &from.execution_id,
        ]
        .iter()
        .any(|id| !valid_operation_id(id))
    {
        return Err("receipt_malformed");
    }
    Ok(Verified {
        digest: format!(
            "sha256:{}",
            hex::encode(Sha256::digest(canonical.as_bytes()))
        ),
        key_id: p.key_id.clone(),
        issuer: p.issuer.clone(),
        install_profile: p.install_profile.clone(),
        execution_id: p.execution_id.clone(),
        attempt_id: p.attempt_id.clone(),
        project_id: p.project_id.clone(),
        source_oid: p.source_oid.clone(),
        manifest_digest: p.manifest_digest.clone(),
        policy_version: p.policy_version.clone(),
        execution_profile: String::new(),
        created_at: p.created_at,
        receipt: json!({ "payload": serde_json::to_value(p).unwrap_or(Value::Null), "signature": r.signature }),
        reused: Some(from.clone()),
    })
}

/// flowd operation IDs are UUIDs.
fn valid_operation_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok() && id.len() == 36
}
