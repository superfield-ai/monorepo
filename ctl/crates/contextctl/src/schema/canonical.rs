//! Deterministic canonical JSON and its digest (architecture §3: "digests
//! verify exact stored byte sequences").
//!
//! One rule set, applied to every envelope: object keys sorted bytewise, no
//! insignificant whitespace, strings escaped the way `serde_json` escapes
//! them, and integers only — a float has more than one textual form across
//! implementations, so a value carrying one is refused rather than hashed.
//! The digest is SHA-256 over those bytes, lowercase hex.
//!
//! The keys are sorted here, not left to `serde_json`'s `Map`. Its default
//! `BTreeMap` sorts them, but any crate in the same build that enables
//! `serde_json/preserve_order` (melt-telemetry does, in the monorepo
//! workspace) turns it into an insertion-ordered `IndexMap`, and the digest of
//! the same envelope changed under `cargo test --workspace`.

use super::SchemaError;
use serde::Serialize;
use serde_json::Value;

/// The canonical byte sequence for `value`.
pub fn canonical_json<T: Serialize>(value: &T) -> Result<String, SchemaError> {
    let mut value =
        serde_json::to_value(value).map_err(|e| SchemaError::Serialization(e.to_string()))?;
    value.sort_all_objects();
    reject_non_integers(&value, "$")?;
    serde_json::to_string(&value).map_err(|e| SchemaError::Serialization(e.to_string()))
}

/// SHA-256 of [`canonical_json`], lowercase hex.
pub fn canonical_digest<T: Serialize>(value: &T) -> Result<String, SchemaError> {
    Ok(crate::sha256_hex(canonical_json(value)?.as_bytes()))
}

fn reject_non_integers(value: &Value, at: &str) -> Result<(), SchemaError> {
    match value {
        Value::Number(n) if !(n.is_i64() || n.is_u64()) => {
            Err(SchemaError::NonIntegerNumber { at: at.to_string() })
        }
        Value::Array(items) => items
            .iter()
            .enumerate()
            .try_for_each(|(i, v)| reject_non_integers(v, &format!("{at}[{i}]"))),
        Value::Object(map) => map
            .iter()
            .try_for_each(|(k, v)| reject_non_integers(v, &format!("{at}.{k}"))),
        _ => Ok(()),
    }
}
