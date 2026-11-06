//! PII scrubbing at the telemetry sink (blueprint DATA-D-012, DATA-C-012, DATA-C-034, DATA-T-010).
//!
//! Telemetry must never persist personal data. Two layers run on every attribute, body, and event:
//! keys whose name looks sensitive have their value replaced, and string values are searched for
//! patterns that look like an email address, a US social security number, a payment card number,
//! or a bearer token. Scrubbing is conservative: it prefers to over-redact. The one narrow exemption from the key
//! rule is a non-negative integer token count under an OpenTelemetry GenAI key (`gen_ai.usage.*_tokens`,
//! `gen_ai.request.max_tokens`); a string under the same key is still redacted. See `genai_token_count`.
//! The adversarial suite in `tests/pii_adversarial.rs` holds the hostile forms: encoded addresses, JSON inside text,
//! names with values in error text, credential shapes, and card numbers stored as numbers.

use crate::model::{LogRow, MetricRow, Row, SpanRow};
use serde_json::{Map, Value};

pub const REDACTED: &str = "[redacted]";

/// A key is sensitive if its name, lowercased and with `-`, `_`, `.`, and spaces removed, contains any of these.
/// `X-Auth-Token`, `api_key`, and `apiKey` all reduce to forms this list matches.
const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "passcode",
    "secret",
    "token",
    "authorization",
    "cookie",
    "apikey",
    "privatekey",
    "credential",
    "ssn",
    "email",
    "phone",
    "address",
    "dob",
    "birth",
    "passport",
    "license",
    "card",
    "cvv",
    "iban",
    "accountnumber",
    "firstname",
    "lastname",
    "fullname",
    "sessionid",
    "authkey",
];

/// Short names that would match too much inside other words, so they match only as the whole key.
const EXACT_KEYS: &[&str] = &["pwd", "pin", "otp", "sid", "auth", "jwt"];

/// Standard telemetry dimensions whose names contain a sensitive word but carry useful metadata.
const SAFE_KEYS: &[&str] = &["server.address", "session.id", "cardinality"];

fn normalized_key(k: &str) -> String {
    k.chars()
        .filter(|c| !matches!(c, '-' | '_' | '.' | ' '))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn sensitive_key(k: &str) -> bool {
    if SAFE_KEYS.contains(&k.to_ascii_lowercase().as_str()) {
        return false;
    }
    let n = normalized_key(k);
    EXACT_KEYS.contains(&n.as_str()) || SENSITIVE_KEYS.iter().any(|s| n.contains(s))
}

/// True only for a token count under an OpenTelemetry GenAI key: the exact lowercase key
/// `gen_ai.request.max_tokens`, or `gen_ai.usage.<name>_tokens` where `<name>` is lowercase letters, digits, `_` and
/// `.` and holds no other sensitive word, and only when the value is a non-negative JSON integer. `token` is a
/// sensitive word, so these keys would otherwise lose every count. A string, a float, a negative number, an object or
/// an array under the same key is still redacted, so a bearer token stored there never survives. The integer still
/// passes through [`scrub_value`], so a count that looks like a payment card is redacted too. Every other key keeps
/// the substring rule.
fn genai_token_count(k: &str, v: &Value) -> bool {
    if !v.is_u64() {
        return false;
    }
    if k == "gen_ai.request.max_tokens" {
        return true;
    }
    let Some(name) = k
        .strip_prefix("gen_ai.usage.")
        .and_then(|rest| rest.strip_suffix("_tokens"))
    else {
        return false;
    };
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.'))
    {
        return false;
    }
    let n = normalized_key(name);
    !n.is_empty()
        && !EXACT_KEYS.contains(&n.as_str())
        && !SENSITIVE_KEYS.iter().any(|s| n.contains(s))
}

fn is_email_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}

fn decimal_digit(c: char) -> Option<u32> {
    c.to_digit(10).or_else(|| {
        let code = c as u32;
        (0xff10..=0xff19).contains(&code).then(|| code - 0xff10)
    })
}

/// True if the digits in `run` look like a payment card: a major-network first digit and a valid Luhn checksum.
/// Millisecond and nanosecond timestamps also have 13 to 19 digits, and many of them are not cards.
fn card_like(run: &str) -> bool {
    let digits: Vec<u32> = run.chars().filter_map(decimal_digit).collect();
    if !matches!(digits.first(), Some(3..=6)) {
        return false;
    }
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| {
            if i % 2 == 1 {
                let x = d * 2;
                if x > 9 {
                    x - 9
                } else {
                    x
                }
            } else {
                d
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

/// The longest digit run worth looking at: 19 card digits and up to 18 separators.
const MAX_RUN: usize = 40;

fn push_str(out: &mut Vec<char>, s: &str) {
    out.extend(s.chars());
}

/// The pattern layer: emails, SSNs, cards, and bearer or basic credentials. Linear in the length of the text.
fn scrub_patterns(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        // Email: local@domain.tld. Find '@', then extend both directions over email characters.
        if chars[i] == '@' {
            let mut start = out.len();
            while start > 0 && is_email_char(out[start - 1]) {
                start -= 1;
            }
            let mut end = i + 1;
            while end < chars.len() && is_email_char(chars[end]) {
                end += 1;
            }
            // Punctuation at the end belongs to the sentence, not the address: "write to ada@example.com."
            while end > i + 1 && matches!(chars[end - 1], '.' | '-' | '_' | '%' | '+') {
                end -= 1;
            }
            let domain = &chars[i + 1..end];
            if start < out.len() && domain.contains(&'.') && domain.first() != Some(&'.') {
                out.truncate(start);
                push_str(&mut out, REDACTED);
                i = end;
                continue;
            }
        }
        // Bearer or basic credentials: the scheme word, whitespace, and a token.
        let scheme = if (chars[i] == 'B' || chars[i] == 'b')
            && (i == 0 || !chars[i - 1].is_alphanumeric())
        {
            let head: String = chars[i..].iter().take(6).collect();
            if head.eq_ignore_ascii_case("bearer") {
                Some(6)
            } else if head
                .chars()
                .take(5)
                .collect::<String>()
                .eq_ignore_ascii_case("basic")
            {
                Some(5)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(scheme_len) = scheme {
            let mut start = i + scheme_len;
            if start == chars.len() || !chars[start].is_whitespace() {
                out.push(chars[i]);
                i += 1;
                continue;
            }
            while start < chars.len() && chars[start].is_whitespace() {
                start += 1;
            }
            let mut end = start;
            while end < chars.len()
                && (chars[end].is_ascii_alphanumeric()
                    || matches!(chars[end], '-' | '_' | '.' | '=' | '+' | '/'))
            {
                end += 1;
            }
            if end > start {
                out.extend(&chars[i..start]);
                push_str(&mut out, REDACTED);
                i = end;
                continue;
            }
        }
        // Digit runs: SSN (3-2-4) and cards (13 to 19 digits with optional spaces, dashes, or dots).
        if decimal_digit(chars[i]).is_some() && (i == 0 || !chars[i - 1].is_alphanumeric()) {
            let limit = (i + MAX_RUN).min(chars.len());
            let mut end = i;
            let mut digits = 0;
            let mut candidate = None;
            while end < limit {
                if decimal_digit(chars[end]).is_some() {
                    digits += 1;
                    end += 1;
                    let run: String = chars[i..end].iter().collect();
                    let ssn = digits == 9
                        && run.chars().count() == 11
                        && matches!(chars[i + 3], '-' | ' ')
                        && matches!(chars[i + 6], '-' | ' ');
                    let card = (13..=19).contains(&digits) && card_like(&run);
                    let joined = end + 1 < chars.len()
                        && matches!(chars[end], '-' | '.')
                        && decimal_digit(chars[end + 1]).is_some();
                    let at_boundary =
                        end == chars.len() || (!chars[end].is_alphanumeric() && !joined);
                    if (ssn || card) && at_boundary {
                        candidate = Some(end);
                    }
                } else if matches!(chars[end], '-' | ' ' | '.')
                    && end + 1 < chars.len()
                    && decimal_digit(chars[end + 1]).is_some()
                {
                    end += 1;
                } else {
                    break;
                }
            }
            if let Some(end) = candidate {
                push_str(&mut out, REDACTED);
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out.into_iter().collect()
}

/// Words that mark a secret or a person in free text. Followed by `=` or `:` and a value, the value is removed.
/// Long words match anywhere in a name (`access_token`, `userPassword`). Short ones must start a name.
const TEXT_KEYS_LONG: &[&str] = &[
    "password",
    "passwd",
    "passcode",
    "secret",
    "token",
    "authorization",
    "cookie",
    "apikey",
    "api_key",
    "api-key",
    "private_key",
    "credential",
    "email",
    "phone",
    "session_id",
    "sessionid",
];
const TEXT_KEYS_SHORT: &[&str] = &["ssn", "pwd", "sid", "otp", "pin", "dob"];
/// Header-style names whose value runs to the end of the line, because it holds a scheme and a token or many cookies.
const LINE_KEYS: &[&str] = &["authorization", "cookie"];

fn is_short(word: &str) -> bool {
    TEXT_KEYS_SHORT.contains(&word)
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// Remove the value after a sensitive name in free text: `password=hunter2`, `"token": "abc"`,
/// `Login { password: "hunter2" }`, `Cookie: sid=1; theme=dark`. Names are matched without regard to case.
fn redact_pairs(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    // One lowercase character per character, so positions line up even for letters whose lowercase form is longer.
    let lower: Vec<char> = chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let words: Vec<(Vec<char>, bool)> = TEXT_KEYS_LONG
        .iter()
        .map(|w| (w.chars().collect(), false))
        .chain(TEXT_KEYS_SHORT.iter().map(|w| (w.chars().collect(), true)))
        .collect();
    let redacted: Vec<char> = REDACTED.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let hit = words
            .iter()
            .find(|(w, short)| {
                lower[i..].starts_with(&w[..])
                    && (!*short || i == 0 || !chars[i - 1].is_alphanumeric())
            })
            .map(|(w, _)| w.iter().collect::<String>());
        let hit = hit.as_deref();
        let Some(word) = hit else {
            out.push(chars[i]);
            i += 1;
            continue;
        };
        // The rest of the name, an optional closing quote, spaces, then `=`, `:`, or `=>`.
        let mut j = i + word.chars().count();
        // A long word may continue into a longer name (`access_token`). A short one must be the whole name.
        while !is_short(word) && j < chars.len() && is_name_char(chars[j]) {
            j += 1;
        }
        if j < chars.len() && matches!(chars[j], '"' | '\'') {
            j += 1;
        }
        while j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        let sep = if j < chars.len() && chars[j] == '=' {
            j += 1;
            if j < chars.len() && chars[j] == '>' {
                j += 1;
            }
            true
        } else if j < chars.len() && chars[j] == ':' {
            j += 1;
            true
        } else {
            false
        };
        if !sep {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        while j < chars.len() && chars[j].is_whitespace() {
            j += 1;
        }
        // Copy the name and separator as they were.
        out.extend(&chars[i..j]);
        let line_value = LINE_KEYS.contains(&word);
        let end = if j < chars.len() && matches!(chars[j], '"' | '\'') {
            // Quoted value: up to the matching quote, skipping escaped ones. An unclosed quote runs to the end.
            let q = chars[j];
            out.push(q);
            let mut k = j + 1;
            while k < chars.len() && chars[k] != q {
                k += if chars[k] == '\\' && k + 1 < chars.len() {
                    2
                } else {
                    1
                };
            }
            let end = k.min(chars.len());
            out.push_str(REDACTED);
            if end < chars.len() {
                out.push(q);
                end + 1
            } else {
                end
            }
        } else if chars[j..].starts_with(&redacted) {
            // Already scrubbed, so scrubbing again changes nothing.
            out.push_str(REDACTED);
            j + redacted.len()
        } else {
            let mut k = j;
            while k < chars.len()
                && if line_value {
                    chars[k] != '\n' && chars[k] != '\r'
                } else {
                    !chars[k].is_whitespace()
                        && !matches!(chars[k], ',' | ';' | '&' | ')' | '}' | ']' | '"' | '\'')
                }
            {
                k += 1;
            }
            if k > j {
                out.push_str(REDACTED);
            }
            k
        };
        i = end.max(j);
    }
    out
}

/// Prefixes of credentials that are recognisable without a name in front of them.
const SECRET_PREFIXES: &[&str] = &[
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "pk_live_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
];

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/')
}

fn secret_word(w: &str) -> bool {
    let jwt =
        w.starts_with("eyJ") && w.split('.').count() == 3 && w.split('.').all(|p| p.len() >= 4);
    let prefixed = SECRET_PREFIXES
        .iter()
        .any(|p| w.starts_with(p) && w.len() >= p.len() + 8);
    let aws = w.len() == 20
        && w.starts_with("AKIA")
        && w.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    let google = w.len() == 39 && w.starts_with("AIza");
    jwt || prefixed || aws || google
}

/// Remove credentials that carry their own tell: JWTs, well-known key prefixes, and private key blocks.
fn redact_secrets(s: &str) -> String {
    // Private key blocks first, since they span lines.
    let mut text = s.to_string();
    let mut blocks = 0;
    let mut from = 0;
    while let Some(offset) = text[from..].find("-----BEGIN ") {
        let start = from + offset;
        blocks += 1;
        if blocks > 64 {
            // Far more key blocks than any real message holds. Drop the rest rather than scan it.
            text.replace_range(start.., REDACTED);
            break;
        }
        let after = &text[start..];
        let label_end = after[11..].find("-----").map(|n| n + 11);
        let is_private = label_end.is_some_and(|e| after[..e].contains("PRIVATE KEY"));
        if !is_private {
            from = start + "-----BEGIN ".len();
            continue;
        }
        let end = match after.find("-----END ") {
            Some(e) => after[e + 9..]
                .find("-----")
                .map(|n| start + e + 9 + n + 5)
                .unwrap_or(text.len()),
            None => text.len(),
        };
        text.replace_range(start..end, REDACTED);
        from = start + REDACTED.len();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if is_token_char(chars[i]) {
            let mut j = i;
            while j < chars.len() && is_token_char(chars[j]) {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            if secret_word(&word) {
                out.push_str(REDACTED);
            } else {
                out.push_str(&word);
            }
            i = j;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Replace encoded forms of `@` so an address written as `ada%40example.com` is seen for what it is.
fn decode_at_signs(s: &str) -> String {
    let mut t = s.to_string();
    for enc in [
        "%2540", "%40", "\\u0040", "&#64;", "&#x40;", "&commat;", "＠",
    ] {
        if t.to_ascii_lowercase().contains(&enc.to_ascii_lowercase()) {
            let lower = t.to_ascii_lowercase();
            let needle = enc.to_ascii_lowercase();
            let mut rebuilt = String::with_capacity(t.len());
            let mut at = 0;
            while let Some(pos) = lower[at..].find(&needle) {
                rebuilt.push_str(&t[at..at + pos]);
                rebuilt.push('@');
                at += pos + needle.len();
            }
            rebuilt.push_str(&t[at..]);
            t = rebuilt;
        }
    }
    t
}

/// A string that holds a JSON object or array, parsed, so keys inside it are judged as keys.
fn embedded_json(s: &str) -> Option<Value> {
    let t = s.trim();
    if t.len() > 64 * 1024 || !(t.starts_with('{') || t.starts_with('[')) {
        return None;
    }
    serde_json::from_str::<Value>(t).ok()
}

/// Scrub free text: embedded JSON, names with values, credentials, and the pattern layer, then encoded `@` signs.
pub fn scrub_str(s: &str) -> String {
    if s.len() > 64 * 1024 {
        return REDACTED.to_string();
    }
    if let Some(v) = embedded_json(s) {
        return scrub_value(&v).to_string();
    }
    let out = scrub_patterns(&redact_secrets(&redact_pairs(s)));
    let decoded = decode_at_signs(&out);
    if decoded != out {
        let again = scrub_patterns(&decoded);
        if again != decoded {
            return again;
        }
    }
    out
}

/// Scrub a JSON value in place of a copy. Sensitive keys lose their whole value. Keys are scrubbed too, because a
/// map keyed by email address leaks as surely as a value. A number that is a card number becomes text.
pub fn scrub_value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(scrub_str(s)),
        Value::Array(a) => Value::Array(a.iter().map(scrub_value).collect()),
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, val) in m {
                let base = scrub_str(k);
                let mut key = base.clone();
                let mut suffix = 2;
                while out.contains_key(&key) || m.contains_key(&key) && key != *k {
                    key = format!("{base}#{suffix}");
                    suffix += 1;
                }
                out.insert(
                    key,
                    if sensitive_key(k) && !genai_token_count(k, val) {
                        Value::String(REDACTED.into())
                    } else {
                        scrub_value(val)
                    },
                );
            }
            Value::Object(out)
        }
        Value::Number(n) => {
            let text = n.to_string();
            let digits = text.chars().filter(char::is_ascii_digit).count();
            if !text.contains(['.', 'e', 'E']) && (13..=19).contains(&digits) && card_like(&text) {
                Value::String(REDACTED.into())
            } else {
                v.clone()
            }
        }
        other => other.clone(),
    }
}

/// Scrub every field of a telemetry row that can hold text.
pub fn scrub_row(row: &Row) -> Row {
    match row {
        Row::Span(sp) => Row::Span(SpanRow {
            name: scrub_str(&sp.name),
            status_message: sp.status_message.as_deref().map(scrub_str),
            attributes: scrub_value(&sp.attributes),
            resource: scrub_value(&sp.resource),
            events: scrub_value(&sp.events),
            ..sp.clone()
        }),
        Row::Log(l) => Row::Log(LogRow {
            severity_text: scrub_str(&l.severity_text),
            body: scrub_str(&l.body),
            attributes: scrub_value(&l.attributes),
            resource: scrub_value(&l.resource),
            ..l.clone()
        }),
        Row::Metric(m) => Row::Metric(MetricRow {
            name: scrub_str(&m.name),
            unit: scrub_str(&m.unit),
            labels: scrub_value(&m.labels),
            ..m.clone()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_text_is_dropped_before_quadratic_scans() {
        assert_eq!(scrub_str(&"token".repeat(20_000)), REDACTED);
    }
    use serde_json::json;

    #[test]
    fn hostile_boundaries_and_bundles_are_safe() {
        assert_eq!(scrub_str("b你好吗"), "b你好吗");
        assert_eq!(scrub_str("password:\thunter2"), "password:\t[redacted]");
        assert_eq!(scrub_str("password:\nhunter2"), "password:\n[redacted]");
        assert_eq!(scrub_str("Bearer\tabc123def"), "Bearer\t[redacted]");
        assert!(
            !scrub_str("AWS_ACCESS_KEY_ID=AKIA1234567890123456").contains("AKIA1234567890123456")
        );
        assert!(!scrub_str("?key=sk_live_123456789012").contains("sk_live_123456789012"));
        let bundle = "-----BEGIN CERTIFICATE-----\npublic\n-----END CERTIFICATE-----\n-----BEGIN PRIVATE KEY-----\nsecret\n-----END PRIVATE KEY-----";
        let scrubbed = scrub_str(bundle);
        assert!(scrubbed.contains("CERTIFICATE"));
        assert!(!scrubbed.contains("PRIVATE KEY"));
        assert!(!scrubbed.contains("secret"));
    }

    #[test]
    fn adjacent_numbers_do_not_hide_cards_or_ssns() {
        for input in [
            "card 4111111111111111 12/25",
            "card 4111111111111111 123",
            "ssn 123-45-6789 42",
        ] {
            assert!(
                !scrub_str(input).contains(if input.contains("ssn") {
                    "123-45-6789"
                } else {
                    "4111111111111111"
                }),
                "{input}"
            );
        }
        let fullwidth: String = "4111111111111111"
            .chars()
            .map(|c| char::from_u32(c as u32 - '0' as u32 + 0xff10).unwrap())
            .collect();
        assert_eq!(scrub_str(&fullwidth), REDACTED);
    }

    #[test]
    fn sensitive_keys_lose_their_values_at_any_depth() {
        let v = json!({"user": {"Email": "a@b.co", "id": 7, "profile": {"phone_number": "555"}}, "Authorization": "Bearer abc", "list": [{"password": "x"}], "ok": "fine"});
        let s = scrub_value(&v);
        assert_eq!(s["user"]["Email"], REDACTED);
        assert_eq!(s["user"]["id"], 7);
        assert_eq!(s["user"]["profile"]["phone_number"], REDACTED);
        assert_eq!(s["Authorization"], REDACTED);
        assert_eq!(s["list"][0]["password"], REDACTED);
        assert_eq!(s["ok"], "fine");
    }

    #[test]
    fn scrubbed_keys_remain_distinct_and_stable() {
        let value = json!({"a@example.com": 1, "b@example.com": 2, "[redacted]": 3});
        let once = scrub_value(&value);
        assert_eq!(once.as_object().unwrap().len(), 3);
        assert!(once.as_object().unwrap().values().any(|v| v == 1));
        assert!(once.as_object().unwrap().values().any(|v| v == 2));
        assert!(once.as_object().unwrap().values().any(|v| v == 3));
        assert_eq!(scrub_value(&once), once);
    }

    #[test]
    fn standard_telemetry_dimensions_keep_non_sensitive_values() {
        let value =
            json!({"server.address": "localhost", "session.id": "opaque-123", "cardinality": 42});
        assert_eq!(scrub_value(&value), value);
        assert_eq!(
            scrub_value(&json!({"server.address": "ada@example.com"}))["server.address"],
            REDACTED
        );
    }

    #[test]
    fn numeric_genai_token_counts_survive_the_key_rule() {
        let value = json!({
            "gen_ai.usage.input_tokens": 10,
            "gen_ai.usage.output_tokens": 5,
            "gen_ai.usage.cache_read.input_tokens": 3,
            "gen_ai.usage.cache_creation.input_tokens": 0,
            "gen_ai.request.max_tokens": 4096,
        });
        assert_eq!(scrub_value(&value), value);
    }

    #[test]
    fn a_string_bearer_token_under_a_genai_token_key_is_redacted() {
        for key in [
            "gen_ai.usage.input_tokens",
            "gen_ai.usage.output_tokens",
            "gen_ai.request.max_tokens",
        ] {
            let value = json!({ key: "Bearer sk_live_123456789012abcdef" });
            assert_eq!(scrub_value(&value)[key], REDACTED, "{key}");
            for hostile in [
                json!("12"),
                json!(-1),
                json!(1.5),
                json!([7]),
                json!({"n": 7}),
            ] {
                assert_eq!(
                    scrub_value(&json!({ key: hostile.clone() }))[key],
                    REDACTED,
                    "{key}: {hostile}"
                );
            }
        }
        // A count that is a valid card number still goes, as any number would.
        assert_eq!(
            scrub_value(&json!({"gen_ai.usage.input_tokens": 4111111111111111u64}))
                ["gen_ai.usage.input_tokens"],
            REDACTED
        );
    }

    #[test]
    fn every_other_token_key_stays_redacted_even_with_a_number() {
        for key in [
            "access_token",
            "auth_token",
            "api_token",
            "refresh_tokens",
            "max_tokens",
            "input_tokens",
            "usage.input_tokens",
            "GEN_AI.USAGE.INPUT_TOKENS",
            "gen-ai.usage.input-tokens",
            "gen_ai.usage.input_token",
            "gen_ai.usage._tokens",
            "gen_ai.usage.auth_tokens",
            "gen_ai.usage.secret.input_tokens",
            "gen_ai.usage.password_tokens",
            "gen_ai.usage.pin_tokens",
            "gen_ai.usage.Input_tokens",
            "gen_ai.usage.input_tokens.raw",
            "x.gen_ai.usage.input_tokens",
            "gen_ai.request.max_tokens_secret",
            "gen_ai.response.max_tokens",
        ] {
            let value = json!({ key: 10, "password": 1234 });
            let s = scrub_value(&value);
            assert_eq!(s[key], REDACTED, "{key}");
            assert_eq!(s["password"], REDACTED);
        }
    }

    #[test]
    fn emails_are_found_in_free_text() {
        for (input, expect) in [
            ("contact ada@example.com now", "contact [redacted] now"),
            ("a.b+tag@sub.example.co.uk", "[redacted]"),
            ("mail:ada@example.com;", "mail:[redacted];"),
            (
                "two a@b.io and c@d.io here",
                "two [redacted] and [redacted] here",
            ),
        ] {
            assert_eq!(scrub_str(input), expect, "{input}");
        }
        for untouched in [
            "user@localhost",
            "@handle",
            "email me @ noon",
            "a@.com",
            "price @ 5.00",
        ] {
            assert_eq!(scrub_str(untouched), untouched, "{untouched}");
        }
    }

    #[test]
    fn ssns_and_cards_are_found() {
        assert_eq!(scrub_str("ssn 123-45-6789 ok"), "ssn [redacted] ok");
        assert_eq!(scrub_str("card 4111 1111 1111 1111."), "card [redacted].");
        assert_eq!(scrub_str("card 4111-1111-1111-1111"), "card [redacted]");
        assert_eq!(scrub_str("4111111111111111"), "[redacted]");
        for untouched in [
            "order 12345",
            "version 1.2.3",
            "id abc123456789def",
            "phone-less 123-456",
            "ts 1700000000000",
        ] {
            assert_eq!(scrub_str(untouched), untouched, "{untouched}");
        }
    }

    #[test]
    fn bearer_tokens_are_found() {
        // A header line loses its whole value, scheme included. Free text keeps the scheme word.
        assert_eq!(
            scrub_str("Authorization: Bearer eyJhbGciOi.abc.def"),
            "Authorization: [redacted]"
        );
        assert_eq!(
            scrub_str("sent Bearer eyJhbGciOi.abc.def today"),
            "sent Bearer [redacted] today"
        );
        assert_eq!(scrub_str("bearer  "), "bearer  ");
    }

    #[test]
    fn unicode_and_empty_are_safe() {
        assert_eq!(scrub_str(""), "");
        assert_eq!(scrub_str("héllo wörld ✓ 😀"), "héllo wörld ✓ 😀");
        assert_eq!(
            scrub_str("é@é.é"),
            REDACTED,
            "non-ascii addresses are matched"
        );
        assert_eq!(scrub_str("ädä@example.com"), REDACTED);
    }

    #[test]
    fn scrubbing_is_idempotent() {
        let v = json!({"a": "mail ada@example.com, ssn 123-45-6789", "token": "x"});
        let once = scrub_value(&v);
        assert_eq!(scrub_value(&once), once);
    }

    #[test]
    fn a_log_row_is_scrubbed_in_every_text_field() {
        let secret = "ada@example.com";
        let row = Row::Log(LogRow {
            time_unix_nano: 1,
            severity_number: 9,
            severity_text: format!("INFO {secret}"),
            body: format!("mail {secret}"),
            trace_id: None,
            span_id: None,
            attributes: json!({"k": secret}),
            resource: json!({"k": secret}),
        });
        let Row::Log(out) = scrub_row(&row) else {
            panic!("a log stays a log")
        };
        let all = format!(
            "{}|{}|{}|{}",
            out.severity_text, out.body, out.attributes, out.resource
        );
        assert!(!all.contains(secret), "{all}");
        assert_eq!(scrub_str("INFO"), "INFO", "a plain level survives");
    }

    #[test]
    fn scalars_pass_through() {
        assert_eq!(scrub_value(&json!(42)), json!(42));
        assert_eq!(scrub_value(&json!(true)), json!(true));
        assert_eq!(scrub_value(&json!(null)), json!(null));
    }
}
