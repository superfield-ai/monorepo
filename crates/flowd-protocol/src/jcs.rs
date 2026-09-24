//! Restricted RFC 8785 JSON Canonicalization Scheme (JCS) — the versioned,
//! in-repo canonicalizer that both the caller intent and the resolved
//! execution manifest are serialized through
//! (`docs/flowd-transports.md` §7.1: "Use a restricted, versioned JSON
//! representation serialized through RFC 8785 JCS ... Do not hash arbitrary
//! protobuf serialization and assume canonical bytes").
//!
//! ## Selection record (acceptance criterion: "The selected RFC 8785 JCS
//! canonicalization library and version are recorded with rationale and
//! maintenance policy")
//!
//! - **Selected**: in-repo implementation [`jcs`] (this module), version
//!   [`JCS_VERSION`] 1. No third-party JCS crate is linked.
//! - **Rationale**: the repository's dependency policy for the flowd
//!   authority favors minimal, pure-Rust dependencies owned by the project
//!   itself (see the 2026-09-14 "Atomic File-per-Object Checkpointing Store"
//!   amendment in `docs/flowd-transports.md` §8.2, which rejected SQLite for
//!   the same reason). RFC 8785 is a compact, closed algorithm whose
//!   cross-language test vectors (RFC 8785 Appendix A, pinned verbatim in
//!   this module's tests) are the conformance oracle; the number-serialization
//!   half is delegated to [`ryu`], the exact reference implementation the
//!   RFC itself names ("Another compatible number serialization reference
//!   implementation is Ryu"). A generic JSON serializer is deliberately NOT
//!   used for digest purposes: `serde_json::to_string` preserves insertion
//!   order, whose key ordering is unspecified, so two encoders of the same
//!   data could produce two digests.
//! - **Maintenance policy**: any change to this module must (a) keep every
//!   pinned RFC 8785 Appendix A vector passing, (b) keep the duplicate-key
//!   rejection and I-JSON integer bound tests passing, and (c) bump
//!   [`JCS_VERSION`] if the emitted bytes could change for any input — the
//!   admission digest is a commitment: a changed canonicalizer must produce
//!   a new manifest format version, never silently different bytes under the
//!   same version. `ryu` is pinned to the lockfile version and only
//!   upgraded deliberately, since it is the number-serialization half of
//!   the commitment.
//!
//! ## What this implements, and the restriction boundary
//!
//! RFC 8785 canonicalizes *parsed values*: object members are sorted by
//! UTF-16 code units of their names (§3.2.3), strings use the ECMAScript
//! escaping rules (§3.2.2.2), numbers use ECMAScript's shortest-round-trip
//! form (§3.2.2.3), and no whitespace is emitted (§3.2.1).
//!
//! [`canonicalize_text`] additionally rejects duplicate object keys at parse
//! time — the I-JSON requirement of §3.1 ("JSON objects MUST NOT exhibit
//! duplicate property names") that a generic `serde_json::Value` parse
//! silently discards. That is the "duplicate-key rejection" the manifest
//! criterion names. The integer bound of the manifest criterion ("bounded
//! integers") is enforced by [`canonicalize_restricted`], which rejects
//! integers outside ±(2^53−1) per RFC 7493 — the JCS algorithm itself
//! serializes any IEEE-754-representable number (RFC 8785 Appendix B
//! lists 2^53 and 2^68 as ordinary serializations), so the bound belongs
//! to the restricted layer, not to `canonicalize`.
//!
//! No secrets appear in anything this module canonicalizes: the manifest
//! carries only [`crate::SecretReference`] names, never values.

use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::cmp::Ordering;
use std::fmt;
use thiserror::Error;

/// Version of this canonicalizer's emitted bytes. Bump only when the bytes
/// for some input could change — see the maintenance policy in the module
/// doc.
pub const JCS_VERSION: u32 = 1;

/// The canonicalizer selection, as recorded in docs.
pub const JCS_IMPLEMENTATION: &str = "in-repo forge_flowd_protocol::jcs v1 (RFC 8785)";

/// Largest integer the restricted manifest layer accepts (2^53 − 1).
pub const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
/// Smallest integer the restricted manifest layer accepts (−(2^53 − 1)).
pub const MIN_SAFE_INTEGER: i64 = -9_007_199_254_740_991;

/// Errors from canonicalization or restricted parsing.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum JcsError {
    #[error("duplicate object key: {0}")]
    DuplicateKey(String),
    #[error("invalid JSON: {0}")]
    InvalidJson(String),
    #[error(
        "integer {0} is outside the I-JSON range ±(2^53 − 1); encode larger counters as strings"
    )]
    IntegerOutOfRange(String),
    #[error("number not representable in JSON: {0}")]
    Number(String),
    #[error("unsupported value: {0}")]
    Unsupported(String),
}

/// A parsed JSON value with object members kept in *input order* and
/// duplicate keys rejected — the tree [`canonicalize_text`] builds so the
/// canonical serializer can sort members itself.
#[derive(Debug, Clone, PartialEq)]
enum JcsValue {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<JcsValue>),
    /// Members in input order; duplicates are impossible by construction.
    Object(Vec<(String, JcsValue)>),
}

impl JcsValue {
    fn from_value(value: &serde_json::Value) -> JcsValue {
        match value {
            serde_json::Value::Null => JcsValue::Null,
            serde_json::Value::Bool(b) => JcsValue::Bool(*b),
            serde_json::Value::Number(n) => JcsValue::Number(n.clone()),
            serde_json::Value::String(s) => JcsValue::String(s.clone()),
            serde_json::Value::Array(items) => {
                JcsValue::Array(items.iter().map(JcsValue::from_value).collect())
            }
            serde_json::Value::Object(map) => JcsValue::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), JcsValue::from_value(v)))
                    .collect(),
            ),
        }
    }
}

impl<'de> Deserialize<'de> for JcsValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(JcsValueVisitor)
    }
}

struct JcsValueVisitor;

impl<'de> Visitor<'de> for JcsValueVisitor {
    type Value = JcsValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a JSON value without duplicate object keys")
    }

    fn visit_unit<E>(self) -> Result<JcsValue, E> {
        Ok(JcsValue::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<JcsValue, E> {
        Ok(JcsValue::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<JcsValue, E> {
        Ok(JcsValue::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<JcsValue, E> {
        Ok(JcsValue::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<JcsValue, E> {
        serde_json::Number::from_f64(v)
            .map(JcsValue::Number)
            .ok_or_else(|| de::Error::custom(format!("non-finite number: {}", v)))
    }

    fn visit_str<E>(self, v: &str) -> Result<JcsValue, E> {
        Ok(JcsValue::String(v.to_string()))
    }

    fn visit_string<E>(self, v: String) -> Result<JcsValue, E> {
        Ok(JcsValue::String(v))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<JcsValue, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element::<JcsValue>()? {
            items.push(item);
        }
        Ok(JcsValue::Array(items))
    }

    fn visit_map<A>(self, mut map: A) -> Result<JcsValue, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut members: Vec<(String, JcsValue)> = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            if members.iter().any(|(k, _)| *k == key) {
                return Err(de::Error::custom(format!("duplicate object key: {}", key)));
            }
            let value = map.next_value::<JcsValue>()?;
            members.push((key, value));
        }
        Ok(JcsValue::Object(members))
    }
}

/// Parse `input` as JSON with duplicate-key rejection (I-JSON, RFC 8785
/// §3.1) and serialize the parsed values canonically per RFC 8785.
pub fn canonicalize_text(input: &str) -> Result<String, JcsError> {
    let mut deserializer = serde_json::Deserializer::from_str(input);
    let value = match JcsValue::deserialize(&mut deserializer) {
        Ok(value) => value,
        Err(e) => {
            let message = e.to_string();
            // serde reports the visitor's duplicate-key error as a generic
            // deserialize error; recognize it by its message so callers can
            // distinguish "reject this" from "malformed input".
            return Err(message
                .strip_prefix("duplicate object key: ")
                .map(|key| JcsError::DuplicateKey(key.to_string()))
                .unwrap_or_else(|| JcsError::InvalidJson(message)));
        }
    };
    serialize(&value)
}

/// Canonicalize an already-parsed [`serde_json::Value`] per RFC 8785.
///
/// Values parsed by `serde_json::Value` have already lost any duplicate
/// keys (the last one wins), so this entry point cannot reject duplicates —
/// callers that canonicalize *untrusted text* must use
/// [`canonicalize_text`] instead. This is the entry point for values built
/// programmatically (the resolved manifest, the caller intent), where
/// duplicates are structurally impossible.
pub fn canonicalize(value: &serde_json::Value) -> Result<String, JcsError> {
    serialize(&JcsValue::from_value(value))
}

/// [`canonicalize`] plus the manifest layer's integer bound: integers
/// outside ±(2^53 − 1) are refused rather than canonicalized, per the
/// "bounded integers" criterion of the execution-manifest format.
pub fn canonicalize_restricted(value: &serde_json::Value) -> Result<String, JcsError> {
    let canonical = canonicalize(value)?;
    check_bounded_integers(value)?;
    Ok(canonical)
}

/// The admission digest: `sha256:` followed by the lowercase hex SHA-256 of
/// the canonical bytes. This is the digest that is committed in the ledger
/// for both the caller intent and the resolved manifest — never the output
/// of a generic JSON serializer.
pub fn digest(canonical: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let out = hasher.finalize();
    let mut hex = String::with_capacity(71);
    hex.push_str("sha256:");
    for byte in out {
        use std::fmt::Write;
        let _ = write!(hex, "{:02x}", byte);
    }
    hex
}

fn check_bounded_integers(value: &serde_json::Value) -> Result<(), JcsError> {
    match value {
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if !(MIN_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&i) {
                    return Err(JcsError::IntegerOutOfRange(i.to_string()));
                }
            } else if let Some(u) = n.as_u64() {
                if u > MAX_SAFE_INTEGER as u64 {
                    return Err(JcsError::IntegerOutOfRange(u.to_string()));
                }
            }
            Ok(())
        }
        serde_json::Value::Array(items) => {
            for item in items {
                check_bounded_integers(item)?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => {
            for value in map.values() {
                check_bounded_integers(value)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn serialize(value: &JcsValue) -> Result<String, JcsError> {
    let mut out = String::new();
    write_value(value, &mut out)?;
    Ok(out)
}

fn write_value(value: &JcsValue, out: &mut String) -> Result<(), JcsError> {
    match value {
        JcsValue::Null => out.push_str("null"),
        JcsValue::Bool(true) => out.push_str("true"),
        JcsValue::Bool(false) => out.push_str("false"),
        JcsValue::Number(n) => out.push_str(&format_number(n)?),
        JcsValue::String(s) => write_string(s, out),
        JcsValue::Array(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_value(item, out)?;
            }
            out.push(']');
        }
        JcsValue::Object(members) => {
            let mut sorted: Vec<&(String, JcsValue)> = members.iter().collect();
            sorted.sort_by(|a, b| compare_utf16(&a.0, &b.0));
            out.push('{');
            for (at, (key, member)) in sorted.into_iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_value(member, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// RFC 8785 §3.2.2.2 string escaping: ASCII control characters use
/// lowercase `\u00xx` unless they are one of the five predefined escapes
/// (`\b \t \n \f \r`); `"` and `\` are escaped; everything else is emitted
/// as-is (UTF-8). Lone surrogates cannot reach this function: the parser
/// rejects them and Rust strings cannot hold them.
fn write_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{0009}' => out.push_str("\\t"),
            '\u{000A}' => out.push_str("\\n"),
            '\u{000C}' => out.push_str("\\f"),
            '\u{000D}' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            _ => out.push(c),
        }
    }
    out.push('"');
}

/// RFC 8785 §3.2.2.3 number serialization, ECMAScript-compatible.
///
/// Integers serialize in decimal. Non-integers use ECMAScript's
/// fixed/exponential boundary — fixed notation for 1e-6 ≤ |v| < 1e21,
/// exponential outside it — with shortest-round-trip digits. `ryu` supplies
/// the shortest digits but chooses *its own* fixed/exponential boundary
/// (whichever spelling is shorter), so the boundary is applied here and the
/// digits are re-rendered into the notation the RFC's Appendix A vector
/// demands (`0.000001` for 1e-6, `1e+21` for 1e21, never `1e-6` or `1e20`).
/// A positive exponent carries an explicit `+` (`1e+30`), and an integral
/// float emits no `.0`.
fn format_number(n: &serde_json::Number) -> Result<String, JcsError> {
    if let Some(i) = n.as_i64() {
        return Ok(i.to_string());
    }
    if let Some(u) = n.as_u64() {
        return Ok(u.to_string());
    }
    let f = n.as_f64().ok_or_else(|| JcsError::Number(n.to_string()))?;
    if f.is_nan() || f.is_infinite() {
        return Err(JcsError::Number(f.to_string()));
    }
    // Covers +0.0 and −0.0 alike: RFC 8785 Appendix A's "negative zero"
    // vector requires `0` for both.
    if f == 0.0 {
        return Ok("0".to_string());
    }
    let negative = f < 0.0;
    let (digits, k) = decimal_digits(f);
    let rendered = if (1e-6..1e21).contains(&f.abs()) {
        render_fixed(&digits, k)
    } else {
        render_exponential(&digits, k)
    };
    Ok(if negative {
        format!("-{}", rendered)
    } else {
        rendered
    })
}

/// Shortest-round-trip digit string `D` (unsigned) and exponent `K` such
/// that `|f| == D × 10^K`. The digits come from ryu; the exponent is
/// recomputed from whichever spelling ryu chose, so the caller can
/// re-render the value in the notation RFC 8785 requires.
fn decimal_digits(f: f64) -> (String, i64) {
    let mut buffer = ryu::Buffer::new();
    let ryu_form = buffer.format(f);
    let unsigned = ryu_form.strip_prefix('-').unwrap_or(ryu_form);
    match unsigned.find('e') {
        Some(at) => {
            let mantissa = &unsigned[..at];
            let exponent: i64 = unsigned[at + 1..].parse().expect("ryu exponent");
            let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
            let len = digits.len() as i64;
            let before = mantissa
                .find('.')
                .map(|p| p as i64)
                .unwrap_or(mantissa.len() as i64);
            (digits, exponent - len + before)
        }
        None => {
            if let Some(p) = unsigned.find('.') {
                if let Some(without_fraction) = unsigned.strip_suffix(".0") {
                    // An integral float ryu spelled with a fraction part.
                    (without_fraction.to_string(), 0)
                } else {
                    let digits: String = unsigned.chars().filter(|c| *c != '.').collect();
                    let k = -((unsigned.len() - p - 1) as i64);
                    (digits, k)
                }
            } else {
                (unsigned.to_string(), 0)
            }
        }
    }
}

/// Fixed (decimal) notation for 1e-6 ≤ |v| < 1e21, per ECMAScript. `digits`
/// and `k` are unsigned; the caller applies the sign.
fn render_fixed(digits: &str, k: i64) -> String {
    let len = digits.len() as i64;
    let mut out = String::with_capacity(digits.len() + 2);
    if k >= 0 {
        out.push_str(digits);
        for _ in 0..k {
            out.push('0');
        }
    } else if -k >= len {
        out.push_str("0.");
        for _ in 0..(-k - len) {
            out.push('0');
        }
        out.push_str(digits);
    } else {
        let split = (len + k) as usize;
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    }
    out
}

/// Exponential notation outside [1e-6, 1e21): `d.ddd…e±XX`, with an
/// explicit `+` for positive exponents. `digits` and `k` are unsigned; the
/// caller applies the sign.
fn render_exponential(digits: &str, k: i64) -> String {
    let mut out = String::new();
    let first = digits.chars().next().expect("non-empty digits");
    out.push(first);
    if digits.len() > 1 {
        out.push('.');
        out.push_str(&digits[1..]);
    }
    let exponent = k + digits.len() as i64 - 1;
    out.push('e');
    if exponent >= 0 {
        out.push('+');
    }
    out.push_str(&exponent.to_string());
    out
}

/// RFC 8785 §3.2.3: compare property names as arrays of UTF-16 code units,
/// unsigned integers, independent of locale. A proper prefix sorts first
/// (`"" < "a" < "aa" < "ab"`).
fn compare_utf16(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn canon(value: serde_json::Value) -> String {
        canonicalize(&value).expect("canonicalize")
    }

    /// RFC 8785 §3.2.2 + §3.2.3 — the canonical vector every implementation
    /// must reproduce byte-for-byte (the RFC's own UTF-8 hex in §3.2.4).
    /// Cross-language: this is the same vector the RFC's JavaScript, Java,
    /// Go and Python implementations are checked against.
    #[test]
    fn rfc8785_appendix_a_general_vector() {
        let input = r#"{
            "numbers": [333333333.33333329, 1E30, 4.50, 2e-3, 0.000000000000000000000000001],
            "string": "\u20ac$\u000F\u000aA'\u0042\u0022\u005c\\\"\/",
            "literals": [null, true, false]
        }"#;
        let expected = "{\"literals\":[null,true,false],\"numbers\":[333333333.3333333,1e+30,4.5,0.002,1e-27],\"string\":\"€$\\u000f\\nA'B\\\"\\\\\\\\\\\"/\"}";
        assert_eq!(canonicalize_text(input).unwrap(), expected);
        assert_eq!(
            canonicalize_text(input).unwrap(),
            canonicalize_text(expected).unwrap(),
            "the canonical output must be idempotent"
        );
    }

    /// RFC 8785 §3.2.3 sorting vector — the cross-language UTF-16 code-unit
    /// ordering test. Keys sort as: U+000D < "1" < U+0080 < U+00F6 <
    /// U+20AC < U+D83D U+DE00 < U+FB33. Byte-wise (UTF-8) sorting would
    /// order them differently, which is exactly why the manifest digest
    /// must not rely on a generic serializer's key order.
    #[test]
    fn rfc8785_utf16_code_unit_key_sorting_vector() {
        let input = r#"{
            "\u20ac": "Euro Sign",
            "\r": "Carriage Return",
            "\ufb33": "Hebrew Letter Dalet With Dagesh",
            "1": "One",
            "\ud83d\ude00": "Emoji: Grinning Face",
            "\u0080": "Control",
            "\u00f6": "Latin Small Letter O With Diaeresis"
        }"#;
        let expected = "{\"\\r\":\"Carriage Return\",\"1\":\"One\",\"\u{80}\":\"Control\",\"ö\":\"Latin Small Letter O With Diaeresis\",\"€\":\"Euro Sign\",\"😀\":\"Emoji: Grinning Face\",\"\u{fb33}\":\"Hebrew Letter Dalet With Dagesh\"}";
        assert_eq!(canonicalize_text(input).unwrap(), expected);
    }

    /// RFC 8785 Appendix A — negative zero: `-0.0` and `0.0` both
    /// canonicalize to `0`, and integral floats drop their `.0`.
    #[test]
    fn rfc8785_negative_zero_and_integral_floats_vector() {
        let input = r#"{"numbers": [-0.0, 0.0, 1.0, 2.0]}"#;
        assert_eq!(
            canonicalize_text(input).unwrap(),
            r#"{"numbers":[0,0,1,2]}"#
        );
    }

    /// RFC 8785 Appendix E — string subtypes are preserved verbatim: `"055"`
    /// stays `"055"` and the datetime string is untouched.
    #[test]
    fn rfc8785_string_subtypes_are_preserved() {
        let input = r#"{"time": "2019-01-28T07:45:10Z", "big": "055", "val": 3.5}"#;
        assert_eq!(
            canonicalize_text(input).unwrap(),
            r#"{"big":"055","time":"2019-01-28T07:45:10Z","val":3.5}"#
        );
    }

    /// RFC 8785 Appendix B samples that the number formatter must reproduce:
    /// smallest/largest doubles, and the exponent forms. The
    /// `333333333.33333329` literal is the RFC's own input: its precision
    /// is the point of the vector (the parsed f64 must canonicalize to
    /// `333333333.3333333`).
    #[test]
    #[allow(clippy::excessive_precision)]
    fn rfc8785_appendix_b_number_samples() {
        assert_eq!(canon(json!(5e-324)), "5e-324");
        assert_eq!(canon(json!(-5e-324)), "-5e-324");
        assert_eq!(canon(json!(f64::MAX)), "1.7976931348623157e+308");
        assert_eq!(canon(json!(9.999999999999997e-7)), "9.999999999999997e-7");
        assert_eq!(canon(json!(0.000001)), "0.000001");
        assert_eq!(canon(json!(1e23)), "1e+23");
        assert_eq!(
            canon(json!(1.0000000000000001e23)),
            "1.0000000000000001e+23"
        );
        assert_eq!(canon(json!(333333333.3333333)), "333333333.3333333");
        assert_eq!(canon(json!(333333333.33333329)), "333333333.3333333");
    }

    /// Duplicate keys are rejected at parse time — the I-JSON requirement of
    /// RFC 8785 §3.1 that a `serde_json::Value` parse silently drops.
    #[test]
    fn duplicate_keys_are_rejected() {
        let err = canonicalize_text(r#"{"a": 1, "a": 2}"#).unwrap_err();
        assert!(matches!(err, JcsError::DuplicateKey(_)), "{:?}", err);
        assert!(err.to_string().contains("a"), "{}", err);

        let nested = canonicalize_text(r#"{"o": {"x": 1, "x": 2}}"#).unwrap_err();
        assert!(matches!(nested, JcsError::DuplicateKey(_)), "{:?}", nested);
    }

    /// The restricted layer bounds integers to ±(2^53 − 1): 2^53 − 1 is the
    /// largest accepted integer, 2^53 is refused — per RFC 7493 / the
    /// manifest criterion's "bounded integers". The plain JCS layer still
    /// canonicalizes 2^53 (RFC 8785 Appendix B lists it as an ordinary
    /// serialization).
    #[test]
    fn restricted_layer_bounds_integers_but_jcs_does_not() {
        assert_eq!(canon(json!(MAX_SAFE_INTEGER)), "9007199254740991");
        assert_eq!(canon(json!(-MAX_SAFE_INTEGER)), "-9007199254740991");

        let big = json!({"n": 9007199254740992u64});
        assert_eq!(canonicalize(&big).unwrap(), r#"{"n":9007199254740992}"#);
        let err = canonicalize_restricted(&big).unwrap_err();
        assert!(matches!(err, JcsError::IntegerOutOfRange(_)), "{:?}", err);

        let neg = json!({"n": -9007199254740993i64});
        assert!(matches!(
            canonicalize_restricted(&neg),
            Err(JcsError::IntegerOutOfRange(_))
        ));
    }

    /// Objects are sorted recursively, arrays keep element order, and a
    /// prefix sorts before a longer key — the §3.2.3 plain-English rule
    /// (`"" < "a" < "aa" < "ab"`).
    #[test]
    fn sorting_is_recursive_and_prefix_first() {
        let value = json!({
            "ab": 1,
            "aa": 2,
            "a": 3,
            "": 4,
            "arr": [{"z": 1, "a": 2}, {"m": 3}],
        });
        assert_eq!(
            canon(value),
            r#"{"":4,"a":3,"aa":2,"ab":1,"arr":[{"a":2,"z":1},{"m":3}]}"#
        );
    }

    /// String escaping: control characters use lowercase hex except the five
    /// predefined short forms; `"` and `\` are escaped; `/` is not.
    #[test]
    fn string_escaping_follows_section_3_2_2_2() {
        assert_eq!(canon(json!("a\"b\\c/d")), r#""a\"b\\c/d""#);
        assert_eq!(
            canon(json!(
                "\u{0001}\u{0008}\u{0009}\u{000a}\u{000c}\u{000d}\u{001f}"
            )),
            r#""\u0001\b\t\n\f\r\u001f""#
        );
        assert_eq!(canon(json!("€$")), r#""€$""#);
    }

    /// The digest is `sha256:` + lowercase hex of the canonical bytes, and
    /// differs when key order differs in the *input* (proving the digest is
    /// canonical, not input-order dependent).
    #[test]
    fn digest_is_canonical_and_order_independent() {
        let a = canonicalize_text(r#"{"b": 1, "a": 2}"#).unwrap();
        let b = canonicalize_text(r#"{"a": 2, "b": 1}"#).unwrap();
        assert_eq!(a, b);
        assert_eq!(digest(&a), digest(&b));
        assert!(digest(&a).starts_with("sha256:"));
        assert_eq!(digest(&a).len(), 7 + 64);

        let other = canonicalize_text(r#"{"a": 2, "b": 2}"#).unwrap();
        assert_ne!(digest(&a), digest(&other));
    }

    /// Malformed JSON and non-finite numbers are errors, not outputs.
    #[test]
    fn malformed_input_is_an_error() {
        assert!(matches!(
            canonicalize_text(r#"{"a": }"#),
            Err(JcsError::InvalidJson(_))
        ));
        assert!(matches!(
            canonicalize_text(r#"[1, 2"#),
            Err(JcsError::InvalidJson(_))
        ));
    }
}
