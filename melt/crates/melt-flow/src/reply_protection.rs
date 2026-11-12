//! Step replies at rest: how the API server half of the event log (`log_ops`) stores the `reply` of a
//! `step_finished` event. A reply can hold a company's knowledge base, so `flow_events` never holds it in the clear.
//!
//! The product picks one [`ReplyProtection`] when it registers the log ops:
//!
//! * [`ReplyProtection::Encrypted`] (the default a product should take): the reply is sealed with melt-data's key
//!   service (`melt_cred::kms::Kms`, the KMS the entity registry and the audit log use). The key id names the key, and
//!   the row's tenant, execution and `seq` are authenticated context, so a sealed reply moved to another row does
//!   not open. The log stays self-contained: replay needs nothing but the key service.
//! * [`ReplyProtection::KeptOut`]: the reply goes to a product-side [`ReplyVault`], and the row keeps only the
//!   reply's SHA-256 and the vault's reference. Replay fetches the reply and checks it against the digest.
//!
//! The transform happens at the log store boundary. The worker appends and replays plain `encode_line` text, the
//! reducer in `forge-flow-model` never sees a sealed record, and the done payload and its golden bytes do not change.
//!
//! Record format, version 1. A sealed `step_finished` record has no `reply` field and has a `reply_protection`
//! object in its place:
//!
//! * `{"v": 1, "kind": "encrypted", "key_id": "<key id>", "envelope": "<kms envelope>"}`
//! * `{"v": 1, "kind": "kept_out", "sha256": "<hex>", "reference": "<vault reference>"}`
//!
//! A reader that does not know the field fails to decode the record (no `reply`), so a sealed record is never read
//! as an empty reply. A record with no `reply_protection` field is read as it is, so a log written before this
//! change still replays. Every other record is stored unchanged.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

/// The version of the sealed record format.
pub const REPLY_PROTECTION_VERSION: u64 = 1;
/// The key id an encrypted reply is sealed under unless the product names another.
pub const DEFAULT_REPLY_KEY_ID: &str = "melt-flow-step-reply";

const FIELD: &str = "reply_protection";

/// Seals and opens bytes under a key id and an authenticated context. `melt_cred::kms::Kms` implements it (feature
/// `api-server`). The trait keeps the key service out of the worker's dependency tree.
pub trait ReplyCipher: Send + Sync {
    fn encrypt(&self, key_id: &str, context: &str, plaintext: &[u8]) -> Result<String, String>;
    fn decrypt(&self, key_id: &str, context: &str, envelope: &str) -> Result<Vec<u8>, String>;
}

#[cfg(feature = "api-server")]
impl ReplyCipher for melt_cred::kms::Kms {
    fn encrypt(&self, key_id: &str, context: &str, plaintext: &[u8]) -> Result<String, String> {
        melt_cred::kms::Kms::encrypt(self, key_id, context, plaintext).map_err(|e| e.to_string())
    }

    fn decrypt(&self, key_id: &str, context: &str, envelope: &str) -> Result<Vec<u8>, String> {
        melt_cred::kms::Kms::decrypt(self, key_id, context, envelope)
            .map(|plain| plain.to_vec())
            .map_err(|e| e.to_string())
    }
}

/// Where one reply sits in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyAt<'a> {
    pub tenant: &'a str,
    pub execution: &'a str,
    pub seq: u64,
}

/// A product-side store for replies kept out of the log. `put` returns the reference the row keeps. The row's
/// digest is checked on every `get`, so a vault that answers another text is refused.
///
/// `put` runs inside the append's transaction, before the row is inserted. An append that then refuses leaves the
/// vault entry behind with no row naming it, and the vault's own retention removes it.
pub trait ReplyVault: Send + Sync {
    fn put(&self, at: &ReplyAt<'_>, reply: &str) -> Result<String, String>;
    fn get(&self, at: &ReplyAt<'_>, reference: &str) -> Result<String, String>;
}

/// How `flow_events` holds a step reply. See the module documentation.
#[derive(Clone)]
pub enum ReplyProtection {
    Encrypted {
        cipher: Arc<dyn ReplyCipher>,
        key_id: String,
    },
    KeptOut {
        vault: Arc<dyn ReplyVault>,
    },
}

/// Why a record could not be sealed or opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealError {
    /// The record is not a JSON object with a `seq`, or its sealed field has the wrong shape.
    Malformed(String),
    /// The sealed field names a format version this build does not read.
    UnknownVersion(u64),
    /// The record was sealed under the other choice, which this server is not configured for.
    OtherProtection(String),
    Cipher(String),
    Vault(String),
    /// The vault answered a reply whose digest is not the one the row holds.
    DigestMismatch {
        seq: u64,
    },
}

impl std::fmt::Display for SealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SealError::Malformed(why) => write!(f, "malformed record: {why}"),
            SealError::UnknownVersion(v) => write!(f, "unknown reply protection version {v}"),
            SealError::OtherProtection(kind) => {
                write!(
                    f,
                    "the reply was stored as {kind}, which this server does not read"
                )
            }
            SealError::Cipher(why) => write!(f, "reply cipher: {why}"),
            SealError::Vault(why) => write!(f, "reply vault: {why}"),
            SealError::DigestMismatch { seq } => {
                write!(
                    f,
                    "the vault's reply for seq {seq} does not match its digest"
                )
            }
        }
    }
}

impl std::error::Error for SealError {}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The authenticated context of a sealed reply: its row, as a JSON array so no two rows share one.
fn context(at: &ReplyAt<'_>) -> String {
    json!([at.tenant, at.execution, at.seq]).to_string()
}

fn parse(line: &str) -> Result<(Map<String, Value>, u64), SealError> {
    let value: Value =
        serde_json::from_str(line).map_err(|e| SealError::Malformed(e.to_string()))?;
    let Value::Object(object) = value else {
        return Err(SealError::Malformed("not a JSON object".into()));
    };
    let seq = object
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or_else(|| SealError::Malformed("missing `seq`".into()))?;
    Ok((object, seq))
}

fn text<'a>(sealed: &'a Map<String, Value>, key: &str) -> Result<&'a str, SealError> {
    sealed
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| SealError::Malformed(format!("`{FIELD}.{key}` must be text")))
}

impl ReplyProtection {
    /// Encrypted replies under [`DEFAULT_REPLY_KEY_ID`].
    pub fn encrypted(cipher: Arc<dyn ReplyCipher>) -> Self {
        ReplyProtection::Encrypted {
            cipher,
            key_id: DEFAULT_REPLY_KEY_ID.to_string(),
        }
    }

    /// Replies kept out of the log, in `vault`.
    pub fn kept_out(vault: Arc<dyn ReplyVault>) -> Self {
        ReplyProtection::KeptOut { vault }
    }

    /// The text to store for one `encode_line` line. A `step_finished` event loses its `reply` to a
    /// `reply_protection` object. Every other record comes back unchanged.
    pub fn seal(&self, tenant: &str, execution: &str, line: &str) -> Result<String, SealError> {
        let (mut object, seq) = parse(line)?;
        if object.get("event").and_then(Value::as_str) != Some("step_finished") {
            return Ok(line.to_string());
        }
        let reply = match object.remove("reply") {
            Some(Value::String(reply)) => reply,
            _ => return Err(SealError::Malformed("`reply` must be text".into())),
        };
        let at = ReplyAt {
            tenant,
            execution,
            seq,
        };
        let sealed = match self {
            ReplyProtection::Encrypted { cipher, key_id } => {
                let envelope = cipher
                    .encrypt(key_id, &context(&at), reply.as_bytes())
                    .map_err(SealError::Cipher)?;
                json!({ "v": REPLY_PROTECTION_VERSION, "kind": "encrypted", "key_id": key_id, "envelope": envelope })
            }
            ReplyProtection::KeptOut { vault } => {
                let reference = vault.put(&at, &reply).map_err(SealError::Vault)?;
                json!({ "v": REPLY_PROTECTION_VERSION, "kind": "kept_out", "sha256": sha256_hex(&reply), "reference": reference })
            }
        };
        object.insert(FIELD.into(), sealed);
        Ok(Value::Object(object).to_string())
    }

    /// The `encode_line` line a stored record holds, with its reply restored. A record with no `reply_protection`
    /// field (any record but a sealed `step_finished`, or one stored before replies were sealed) comes back as it is.
    pub fn open(&self, tenant: &str, execution: &str, stored: &str) -> Result<String, SealError> {
        let (mut object, seq) = parse(stored)?;
        let Some(sealed) = object.remove(FIELD) else {
            return Ok(stored.to_string());
        };
        let Value::Object(sealed) = sealed else {
            return Err(SealError::Malformed(format!("`{FIELD}` must be an object")));
        };
        let version = sealed.get("v").and_then(Value::as_u64).unwrap_or(0);
        if version != REPLY_PROTECTION_VERSION {
            return Err(SealError::UnknownVersion(version));
        }
        let at = ReplyAt {
            tenant,
            execution,
            seq,
        };
        let kind = text(&sealed, "kind")?;
        let reply = match (self, kind) {
            (ReplyProtection::Encrypted { cipher, .. }, "encrypted") => {
                let plain = cipher
                    .decrypt(
                        text(&sealed, "key_id")?,
                        &context(&at),
                        text(&sealed, "envelope")?,
                    )
                    .map_err(SealError::Cipher)?;
                String::from_utf8(plain)
                    .map_err(|_| SealError::Cipher("the reply is not UTF-8".into()))?
            }
            (ReplyProtection::KeptOut { vault }, "kept_out") => {
                let reply = vault
                    .get(&at, text(&sealed, "reference")?)
                    .map_err(SealError::Vault)?;
                if sha256_hex(&reply) != text(&sealed, "sha256")? {
                    return Err(SealError::DigestMismatch { seq });
                }
                reply
            }
            (_, other) => return Err(SealError::OtherProtection(other.to_string())),
        };
        object.insert("reply".into(), Value::String(reply));
        Ok(Value::Object(object).to_string())
    }
}
