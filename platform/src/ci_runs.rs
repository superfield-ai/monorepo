//! Customer CI runs and the flowd receipts that make them green (`platform/docs/architecture.md`, "CI runs and
//! flowd receipts"; PRD P5).
//!
//! A CI request is green only when its executor's terminal report carries an execution receipt that a trusted,
//! protected flowd signed for exactly this request. Platform verifies that receipt at the product boundary. No
//! caller string, no executor `succeeded` alone, and no developer-profile receipt turns a CI request green.
//!
//! **Rules this module keeps.**
//! - Admission pins the binding. A CI request names a `workflow_digest`, the `sha256:` digest of the flowd execution
//!   manifest the caller expects. Platform pins it, with the commit, the project, the CI policy version, and the
//!   sandbox Platform selects today (`docker`).
//! - The receipt is flowd's `flowd.execution-receipt.v2` (`ctl/docs/technical/daemon.md` section 7.4). Platform
//!   never links ctl's crates (`scripts/product-deps.toml`), so it keeps its own verifier of that wire format: the
//!   RFC 8785 canonical bytes of the payload, after the domain prefix, under Ed25519 (`ring`, the library flowd
//!   signs with). The unit tests pin flowd's own golden vector, so a drift in either side fails here.
//! - Checks run in a fixed order. The versions first. Then the key: an unknown key id is refused before its
//!   signature is examined. Then the signature, before any field is believed. Then the install profile: only
//!   `protected` counts. Then freshness, the project, the commit, the workflow digest, the policy version, and a
//!   whole successful attempt with cleanup confirmed.
//! - One receipt makes one request green. Its attempt ID and digest are unique across every tenant, so a receipt
//!   replayed onto another request is refused, even one for the same commit and workflow.
//! - A refused receipt fails the request with `ci_receipt_refused: <reason>`. Nothing the executor sent is
//!   published, and nothing is billed.
// SCOUT(platform-remove-caller-as-executor-routes) EDIT: the module doc below says a caller's result or artifact for a CI
// request answers `403 result_owned_by_executor`; with the caller routes gone that sentence goes (the routes answer 404).
//! - A CI result comes only through the dispatcher. A caller's result or artifact for a CI request answers
//!   `403 result_owned_by_executor`.
//!
//! The trusted receipt keys come from `PLATFORM_CI_RECEIPT_KEYS`, a comma-separated list of `<key_id>:<hex public
//! key>`. They name which flowd installations Platform trusts. No setting relaxes a check: a trusted key's
//! developer receipt is still refused.

use std::collections::BTreeSet;

use melt_pg::Connection;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::dave::{self, Answer};
use crate::defeat::{self, Hook};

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
/// The Git object format Superfield repositories use.
pub const OBJECT_FORMAT: &str = "sha1";
/// The oldest receipt Platform accepts, in seconds since it was created.
pub const FRESHNESS_SECS: u64 = 24 * 60 * 60;
/// How far in the future a receipt's creation time may be, for clock skew.
pub const FUTURE_SKEW_SECS: u64 = 300;
/// The CI sandbox Platform selects. Native FastEnv CI is not at parity yet, so every CI operation names Docker
/// explicitly and nothing falls back to anything else.
pub const SANDBOX: &str = "docker";
/// The body field that pins the workflow.
pub const WORKFLOW_FIELD: &str = "workflow_digest";
/// The setting that names the trusted receipt keys.
pub const KEYS_ENV: &str = "PLATFORM_CI_RECEIPT_KEYS";
/// The settings the API hands its worker for CI.
pub const WORKER_ENV: &[&str] = &[KEYS_ENV];
/// The largest integer the restricted canonical layer accepts (2^53 - 1).
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// One verified receipt per green CI request. The attempt ID and the receipt digest are unique, so a receipt never
/// makes two requests green.
pub const DDL: &[&str] = &["create table if not exists ci_receipts (
        request_id uuid primary key references service_requests (request_id),
        tenant_id uuid not null references tenants (tenant_id),
        receipt_digest text not null unique check (receipt_digest ~ '^sha256:[0-9a-f]{64}$'),
        attempt_id text not null unique,
        execution_id text not null,
        key_id text not null,
        issuer text not null,
        install_profile text not null check (install_profile = 'protected'),
        project_id text not null,
        source_oid text not null check (source_oid ~ '^[0-9a-f]{40}$'),
        manifest_digest text not null,
        policy_version text not null,
        execution_profile text not null,
        receipt_created_at bigint not null,
        receipt jsonb not null,
        verified_at timestamptz not null default now()
    )"];

/// A workflow digest: `sha256:` and 64 lowercase hex digits.
pub fn valid_workflow_digest(text: &str) -> bool {
    text.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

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

/// RFC 8785 canonical JSON of `value`, restricted to what a receipt holds: objects with ASCII keys, arrays,
/// strings, booleans, null, and integers within 2^53 - 1. Anything else is refused.
fn canonical(value: &Value, out: &mut String) -> Result<(), &'static str> {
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

fn canonical_payload(p: &Payload) -> Result<String, &'static str> {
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
        Ok(TrustedKeys { keys })
    }

    /// The keys from `PLATFORM_CI_RECEIPT_KEYS`, or none when it is unset. A bad setting stops the worker.
    pub fn from_env() -> Result<TrustedKeys, String> {
        match std::env::var(KEYS_ENV) {
            Err(_) => Ok(TrustedKeys::default()),
            Ok(v) => TrustedKeys::parse(&v),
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
    pub execution_profile: String,
    pub created_at: u64,
    /// The payload and signature, as stored.
    pub receipt: Value,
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
    let signature = hex::decode(&r.signature)
        .ok()
        .filter(|s| s.len() == 64)
        .ok_or("receipt_bad_signature")?;
    let mut message = Vec::with_capacity(RECEIPT_DOMAIN_PREFIX.len() + canonical.len());
    message.extend_from_slice(RECEIPT_DOMAIN_PREFIX);
    message.extend_from_slice(canonical.as_bytes());
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(&message, &signature)
        .map_err(|_| "receipt_bad_signature")?;
    // 4. Only a protected install's receipt counts. A developer receipt verifies and is still refused.
    if p.install_profile != PROTECTED {
        return Err("receipt_developer_profile");
    }
    // 5. Freshness.
    if p.created_at > now.saturating_add(FUTURE_SKEW_SECS) {
        return Err("receipt_from_the_future");
    }
    if now > p.created_at.saturating_add(FRESHNESS_SECS) {
        return Err("receipt_stale");
    }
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
    })
}

/// flowd operation IDs are UUIDs.
fn valid_operation_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok() && id.len() == 36
}

/// The binding of one CI request, from its stored record, or `None` when the record lacks a part of it.
pub fn binding<'a>(
    project_id: Option<&'a str>,
    commit_sha: &'a str,
    params: &'a Value,
    policy_version: &'a str,
) -> Option<Binding<'a>> {
    Some(Binding {
        project_id: project_id?,
        commit_sha,
        workflow_digest: params[WORKFLOW_FIELD].as_str()?,
        policy_version,
    })
}

/// The seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---- Storage and the public view ----

/// Record `v` as the receipt that makes `request_id` green. Runs inside the dispatcher's result transaction.
/// Answers `false` when the receipt already made another request green: a replay.
pub fn record(
    c: &mut Connection,
    tenant: &str,
    request_id: &str,
    v: &Verified,
) -> Result<bool, Answer> {
    let created = v.created_at.to_string();
    let receipt = v.receipt.to_string();
    let r = c
        .query(
            "insert into ci_receipts (request_id, tenant_id, receipt_digest, attempt_id, execution_id, key_id, issuer,
                install_profile, project_id, source_oid, manifest_digest, policy_version, execution_profile,
                receipt_created_at, receipt)
             values ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14::bigint, $15::jsonb)
             on conflict do nothing
             returning 1",
            &[
                Some(request_id),
                Some(tenant),
                Some(&v.digest),
                Some(&v.attempt_id),
                Some(&v.execution_id),
                Some(&v.key_id),
                Some(&v.issuer),
                Some(&v.install_profile),
                Some(&v.project_id),
                Some(&v.source_oid),
                Some(&v.manifest_digest),
                Some(&v.policy_version),
                Some(&v.execution_profile),
                Some(&created),
                Some(&receipt),
            ],
        )
        .map_err(dave::pg)?;
    Ok(!r.rows.is_empty())
}

// SCOUT(platform-remove-caller-as-executor-routes) REMOVE: only the deleted caller publish/upload ops call this; delete
// it, and reconsider the trust-ci-success-claim defeat hook that it reads.
/// Refuse a caller's own result or artifact for a CI request. Its result comes only through the dispatcher, with a
/// verified receipt. Other requests are untouched.
pub fn refuse_caller_result(c: &mut Connection, request_id: &str) -> Result<(), Answer> {
    if defeat::on(Hook::TrustCiSuccessClaim) {
        // DEFEAT HOOK (test build only, `defeat.rs`): take the caller's word for a CI result.
        return Ok(());
    }
    let r = c
        .query(
            "select kind from service_requests where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    if r.rows.first().and_then(|row| row[0].as_deref()) == Some("ci") {
        return Err((403, json!({ "error": "result_owned_by_executor" })));
    }
    Ok(())
}

/// The CI view of a request: whether it is green, what it is bound to, and the receipt that made it green.
pub fn doc(
    c: &mut Connection,
    request_id: &str,
    status: &str,
    params: &Value,
) -> Result<Value, Answer> {
    let r = c
        .query(
            "select receipt_digest, key_id, issuer, install_profile, execution_id, attempt_id, project_id, source_oid,
                    manifest_digest, policy_version, execution_profile, receipt_created_at::text, verified_at::text
             from ci_receipts where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let receipt = r.rows.first().map(|row| {
        json!({
            "digest": row[0],
            "key_id": row[1],
            "issuer": row[2],
            "install_profile": row[3],
            "execution_id": row[4],
            "attempt_id": row[5],
            "project_id": row[6],
            "source_oid": row[7],
            "manifest_digest": row[8],
            "policy_version": row[9],
            "execution_profile": row[10],
            "created_at": row[11].as_deref().and_then(|s| s.parse::<u64>().ok()),
            "verified_at": row[12],
        })
    });
    // Green needs a succeeded request and its verified receipt. Only the defeat hook takes a success claim alone.
    let green =
        status == "succeeded" && (receipt.is_some() || defeat::on(Hook::TrustCiSuccessClaim));
    Ok(json!({
        "green": green,
        "workflow_digest": params[WORKFLOW_FIELD],
        "sandbox": params["sandbox"],
        "receipt": receipt,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    /// flowd's golden payload (`forge_flowd_protocol::receipt_canon::vectors::GOLDEN_CANONICAL`).
    const GOLDEN_CANONICAL: &str = concat!(
        r#"{"algorithm":"ed25519","attempt_id":"0f6a4b4e-3c2d-4e1f-8a9b-1c2d3e4f5a6b","#,
        r#""build":{"base_image":"rust:1.80","context":".","entrypoint":[],"platform":"linux/amd64","#,
        r#""recipe_digest":"sha256:ab","result_digest":null,"result_image":"flowd-build:1"},"#,
        r#""canon_version":1,"cleanup_confirmed":true,"created_at":210,"#,
        r#""execution_id":"0f6a4b4e-3c2d-4e1f-8a9b-1c2d3e4f5a6b","execution_profile":"ci-small","#,
        r#""expected_trunk_oid":"67a3e0b2e2d6b0a68da561a34d5cfad5f9215014","finished_at":205,"#,
        r#""install_profile":"protected","issuer":"installation-42","key_id":"rk-0123456789abcdef","#,
        r#""manifest_digest":"sha256:0000000000000000000000000000000000000000000000000000000000000001","#,
        r#""manifest_format":1,"manifest_schema":"flowd.execution-manifest.v1","object_format":"sha1","#,
        r#""outcome":"succeeded","platform":"linux/amd64","policy_version":"v1","project_id":"ctl","#,
        r#""required_step_results":[{"exit_code":0,"finished_at":150,"started_at":100,"status":"succeeded","step_id":"build"},"#,
        r#"{"exit_code":0,"finished_at":200,"started_at":151,"status":"succeeded","step_id":"test"}],"#,
        r#""schema":"flowd.execution-receipt.v2","source_oid":"4b825dc642cb6eb9a060e54bf8d69288fbee4904","#,
        r#""started_at":90}"#,
    );
    /// flowd's golden digest (`receipt_canon::vectors::GOLDEN_DIGEST`).
    const GOLDEN_DIGEST: &str =
        "sha256:7f66a9c1b90ff7847823cce9ee2297bfce55980c97db4b6092510737eeb970ff";
    /// flowd's golden signature (`crates/flowd/src/receipt_tests.rs`), under the RFC 8032 test 1 key.
    const GOLDEN_SIGNATURE: &str = "da59bbb5f7fca9b8e39e0ef8dff94988e04ef0f0393c8df0f9f2710c825e0822b133db92d1fdecce5c61a1db80a6ec843c6894e67eff1ff838178b8608ac5906";
    const TEST_PUBLIC_KEY: &str =
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const TEST_SEED: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];
    const KEY_ID: &str = "rk-0123456789abcdef";
    const NOW: u64 = 215;

    fn keys() -> TrustedKeys {
        TrustedKeys::parse(&format!("{KEY_ID}:{TEST_PUBLIC_KEY}")).unwrap()
    }

    fn golden_binding() -> Binding<'static> {
        Binding {
            project_id: "ctl",
            commit_sha: "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            workflow_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000001",
            policy_version: "v1",
        }
    }

    fn golden_receipt() -> Value {
        json!({
            "payload": serde_json::from_str::<Value>(GOLDEN_CANONICAL).unwrap(),
            "signature": GOLDEN_SIGNATURE,
            "manifest": null,
        })
    }

    /// Sign `payload` with the test key, the way flowd does.
    fn sign(payload: &Value, seed: &[u8; 32]) -> Value {
        let pair = Ed25519KeyPair::from_seed_unchecked(seed).unwrap();
        let mut text = String::new();
        canonical(payload, &mut text).unwrap();
        let mut msg = RECEIPT_DOMAIN_PREFIX.to_vec();
        msg.extend_from_slice(text.as_bytes());
        json!({ "payload": payload, "signature": hex::encode(pair.sign(&msg).as_ref()) })
    }

    fn resigned(edit: impl Fn(&mut Value)) -> Value {
        let mut payload: Value = serde_json::from_str(GOLDEN_CANONICAL).unwrap();
        edit(&mut payload);
        sign(&payload, &TEST_SEED)
    }

    #[test]
    fn flowds_golden_vector_canonicalizes_and_verifies_here() {
        let payload: Value = serde_json::from_str(GOLDEN_CANONICAL).unwrap();
        let mut text = String::new();
        canonical(&payload, &mut text).unwrap();
        assert_eq!(
            text, GOLDEN_CANONICAL,
            "canonical bytes drifted from flowd's"
        );
        let pair = Ed25519KeyPair::from_seed_unchecked(&TEST_SEED).unwrap();
        assert_eq!(hex::encode(pair.public_key().as_ref()), TEST_PUBLIC_KEY);
        let v = verify(Some(&golden_receipt()), &golden_binding(), &keys(), NOW).unwrap();
        assert_eq!(v.digest, GOLDEN_DIGEST, "digest drifted from flowd's");
        assert_eq!(v.install_profile, "protected");
        // A non-canonical spelling of the same payload verifies too: the signature covers the canonical bytes.
        let pretty: Value =
            serde_json::from_str(&serde_json::to_string_pretty(&payload).unwrap()).unwrap();
        let r = json!({ "payload": pretty, "signature": GOLDEN_SIGNATURE });
        assert!(verify(Some(&r), &golden_binding(), &keys(), NOW).is_ok());
    }

    /// Receipts the real flowd v2 attempt engine signed through the flowd adapter
    /// (`ctl/crates/ci/tests/platform_executor.rs`, `platform-ci-protected-flowd-dispatch`), one under the protected
    /// profile and one under the developer profile. Nothing in them is made by this crate.
    fn real_flowd(kind: &str) -> (Value, TrustedKeys, Binding<'static>, u64) {
        let doc: Value = serde_json::from_str(match kind {
            "protected" => include_str!("ci_runs_fixtures/real_flowd_protected.json"),
            _ => include_str!("ci_runs_fixtures/real_flowd_developer.json"),
        })
        .unwrap();
        let receipt = doc["receipt"].clone();
        let key_id = receipt["payload"]["key_id"].as_str().unwrap().to_string();
        let keys = TrustedKeys::parse(&format!("{key_id}:{}", doc["public_key"].as_str().unwrap()))
            .unwrap();
        let p = &receipt["payload"];
        let binding = Binding {
            project_id: Box::leak(
                p["project_id"]
                    .as_str()
                    .unwrap()
                    .to_string()
                    .into_boxed_str(),
            ),
            commit_sha: Box::leak(
                p["source_oid"]
                    .as_str()
                    .unwrap()
                    .to_string()
                    .into_boxed_str(),
            ),
            workflow_digest: Box::leak(
                doc["workflow_digest"]
                    .as_str()
                    .unwrap()
                    .to_string()
                    .into_boxed_str(),
            ),
            policy_version: "ci-policy/1",
        };
        let now = p["created_at"].as_u64().unwrap() + 1;
        (receipt, keys, binding, now)
    }

    #[test]
    fn a_receipt_the_real_flowd_signed_verifies_and_every_replay_of_it_is_refused() {
        let (receipt, keys, b, now) = real_flowd("protected");
        let v = verify(Some(&receipt), &b, &keys, now).expect("a real protected receipt verifies");
        assert_eq!(v.install_profile, "protected");
        assert_eq!(v.project_id, b.project_id);
        // The same receipt replayed against another commit, another workflow, another project, and another policy.
        let other = "1".repeat(40);
        let wrong_commit = Binding {
            commit_sha: &other,
            ..b.clone()
        };
        assert_eq!(
            verify(Some(&receipt), &wrong_commit, &keys, now).unwrap_err(),
            "receipt_wrong_commit"
        );
        let wrong_workflow = Binding {
            workflow_digest: &format!("sha256:{}", "0".repeat(64)),
            ..b.clone()
        };
        assert_eq!(
            verify(Some(&receipt), &wrong_workflow, &keys, now).unwrap_err(),
            "receipt_wrong_workflow"
        );
        let wrong_project = Binding {
            project_id: "another-project",
            ..b.clone()
        };
        assert_eq!(
            verify(Some(&receipt), &wrong_project, &keys, now).unwrap_err(),
            "receipt_wrong_project"
        );
        let wrong_policy = Binding {
            policy_version: "ci-policy/2",
            ..b.clone()
        };
        assert_eq!(
            verify(Some(&receipt), &wrong_policy, &keys, now).unwrap_err(),
            "receipt_wrong_policy"
        );
        // A flowd key Platform was not told to trust.
        assert_eq!(
            verify(Some(&receipt), &b, &TrustedKeys::default(), now).unwrap_err(),
            "receipt_untrusted_key"
        );
        // A receipt edited after signing.
        let mut forged = receipt.clone();
        forged["payload"]["source_oid"] = other.clone().into();
        assert_eq!(
            verify(
                Some(&forged),
                &Binding {
                    commit_sha: &other,
                    ..b.clone()
                },
                &keys,
                now
            )
            .unwrap_err(),
            "receipt_bad_signature"
        );
    }

    /// The defeat run of `platform-ci-protected-flowd-dispatch`: a same-uid developer flowd signs a valid receipt
    /// under its own key, and Platform still refuses it, even when the operator trusts that key.
    #[test]
    fn a_developer_flowd_receipt_is_refused_never_green() {
        let (receipt, keys, b, now) = real_flowd("developer");
        assert_eq!(receipt["payload"]["install_profile"], "developer");
        assert_eq!(
            verify(Some(&receipt), &b, &keys, now).unwrap_err(),
            "receipt_developer_profile"
        );
    }

    #[test]
    fn every_refusal_names_its_reason() {
        let b = golden_binding();
        let k = keys();
        let check = |r: &Value| verify(Some(r), &b, &k, NOW).unwrap_err();

        assert_eq!(verify(None, &b, &k, NOW).unwrap_err(), "receipt_missing");
        assert_eq!(
            verify(Some(&Value::Null), &b, &k, NOW).unwrap_err(),
            "receipt_missing"
        );
        // A caller's success string is not a receipt.
        assert_eq!(check(&json!("succeeded")), "receipt_malformed");
        assert_eq!(
            check(&json!({ "status": "succeeded" })),
            "receipt_malformed"
        );

        // Unknown, missing, and smuggled fields.
        let mut unknown = golden_receipt();
        unknown["payload"]["admin"] = true.into();
        assert_eq!(check(&unknown), "receipt_malformed");
        let mut missing = golden_receipt();
        missing["payload"]
            .as_object_mut()
            .unwrap()
            .remove("install_profile");
        assert_eq!(check(&missing), "receipt_malformed");

        assert_eq!(
            check(&resigned(
                |p| p["schema"] = "flowd.execution-receipt.v1".into()
            )),
            "receipt_unsupported_version"
        );
        assert_eq!(
            check(&resigned(|p| p["key_id"] = "rk-ffff".into())),
            "receipt_untrusted_key"
        );
        // An edited field under the old signature.
        let mut tampered = golden_receipt();
        tampered["payload"]["source_oid"] = "1111111111111111111111111111111111111111".into();
        assert_eq!(check(&tampered), "receipt_bad_signature");
        // Signed by a key that is not the trusted one, under the trusted key's ID.
        let mut other = golden_receipt();
        other["signature"] = sign(&golden_receipt()["payload"], &[7u8; 32])["signature"].clone();
        assert_eq!(check(&other), "receipt_bad_signature");

        assert_eq!(
            check(&resigned(|p| p["install_profile"] = "developer".into())),
            "receipt_developer_profile"
        );
        assert_eq!(
            verify(Some(&golden_receipt()), &b, &k, 210 + FRESHNESS_SECS + 1).unwrap_err(),
            "receipt_stale"
        );
        assert_eq!(
            check(&resigned(
                |p| p["created_at"] = (NOW + FUTURE_SKEW_SECS + 1).into()
            )),
            "receipt_from_the_future"
        );
        assert_eq!(
            check(&resigned(|p| p["project_id"] = "other".into())),
            "receipt_wrong_project"
        );
        assert_eq!(
            check(&resigned(
                |p| p["source_oid"] = "1111111111111111111111111111111111111111".into()
            )),
            "receipt_wrong_commit"
        );
        assert_eq!(
            check(&resigned(|p| p["object_format"] = "sha256".into())),
            "receipt_wrong_commit"
        );
        assert_eq!(
            check(&resigned(|p| p["manifest_digest"] = "sha256:00".into())),
            "receipt_wrong_workflow"
        );
        assert_eq!(
            check(&resigned(|p| p["policy_version"] = "v2".into())),
            "receipt_wrong_policy"
        );
        assert_eq!(
            check(&resigned(|p| p["outcome"] = "failed".into())),
            "receipt_not_succeeded"
        );
        assert_eq!(
            check(&resigned(|p| p["cleanup_confirmed"] = false.into())),
            "receipt_not_succeeded"
        );
        assert_eq!(
            check(&resigned(
                |p| p["required_step_results"][1]["status"] = "skipped".into()
            )),
            "receipt_not_succeeded"
        );
        assert_eq!(
            check(&resigned(|p| p["required_step_results"] = json!([]))),
            "receipt_not_succeeded"
        );
    }

    #[test]
    fn canonical_form_refuses_what_a_receipt_never_holds() {
        let mut out = String::new();
        assert_eq!(canonical(&json!(1.5), &mut out), Err("non_integer_number"));
        assert_eq!(
            canonical(&json!(9_007_199_254_740_992u64), &mut out),
            Err("integer_out_of_range")
        );
        assert_eq!(
            canonical(&json!({ "é": 1 }), &mut out),
            Err("non_ascii_key")
        );
        let mut s = String::new();
        canonical(&json!({ "b": "\u{1}\n\"", "a": [true, null, -3] }), &mut s).unwrap();
        assert_eq!(s, r#"{"a":[true,null,-3],"b":"\u0001\n\""}"#);
    }

    #[test]
    fn trusted_keys_are_parsed_strictly() {
        assert!(TrustedKeys::parse("").unwrap().keys.is_empty());
        assert!(TrustedKeys::parse(&format!("{KEY_ID}:{TEST_PUBLIC_KEY}")).is_ok());
        assert!(TrustedKeys::parse(&format!(
            "{KEY_ID}:{TEST_PUBLIC_KEY},{KEY_ID}:{TEST_PUBLIC_KEY}"
        ))
        .is_err());
        assert!(TrustedKeys::parse(&format!("key:{TEST_PUBLIC_KEY}")).is_err());
        assert!(TrustedKeys::parse(&format!("{KEY_ID}:abcd")).is_err());
        assert!(TrustedKeys::parse(TEST_PUBLIC_KEY).is_err());
    }

    #[test]
    fn a_workflow_digest_is_sha256_and_64_lowercase_hex() {
        assert!(valid_workflow_digest(&format!("sha256:{}", "a".repeat(64))));
        assert!(!valid_workflow_digest(&"a".repeat(64)));
        assert!(!valid_workflow_digest(&format!(
            "sha256:{}",
            "A".repeat(64)
        )));
        assert!(!valid_workflow_digest(&format!(
            "sha256:{}",
            "a".repeat(63)
        )));
    }
}
