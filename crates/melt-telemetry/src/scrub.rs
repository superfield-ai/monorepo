//! PII scrubbing at the telemetry sink (blueprint DATA-D-012, DATA-C-012, DATA-C-034, DATA-T-010).
//!
//! Telemetry must never persist personal data. Two layers run on every attribute, body, and event:
//! keys whose name looks sensitive have their value replaced, and string values are searched for
//! patterns that look like an email address, a US social security number, a payment card number,
//! or a bearer token. Scrubbing is conservative: it prefers to over-redact.
//! Known gap: email addresses with non-ASCII characters are not matched by the pattern layer.

use serde_json::Value;

pub const REDACTED: &str = "[redacted]";

/// A key is sensitive if its lowercased name contains any of these.
const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "authorization",
    "cookie",
    "api_key",
    "apikey",
    "private_key",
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
    "account_number",
    "first_name",
    "last_name",
    "fullname",
    "full_name",
];

fn sensitive_key(k: &str) -> bool {
    let l = k.to_ascii_lowercase();
    SENSITIVE_KEYS.iter().any(|s| l.contains(s))
}

fn is_email_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}

/// True if the digits in `run` look like a payment card: a major-network first digit and a valid Luhn checksum.
/// Millisecond and nanosecond timestamps also have 13 to 19 digits, and many of them are not cards.
fn card_like(run: &str) -> bool {
    let digits: Vec<u32> = run.chars().filter_map(|c| c.to_digit(10)).collect();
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

/// Replace email-like, SSN-like, card-like, and bearer-token-like substrings.
pub fn scrub_str(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        // Email: local@domain.tld. Find '@', then extend both directions over email characters.
        if chars[i] == '@' {
            let mut start = out.chars().count();
            let mut back = 0;
            let out_chars: Vec<char> = out.chars().collect();
            while start > 0 && is_email_char(out_chars[start - 1]) {
                start -= 1;
                back += 1;
            }
            let mut end = i + 1;
            while end < chars.len() && (is_email_char(chars[end])) {
                end += 1;
            }
            let domain: String = chars[i + 1..end].iter().collect();
            if back > 0
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
            {
                let keep: String = out_chars[..start].iter().collect();
                out = keep;
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        // Bearer token: "Bearer " followed by a token.
        if (chars[i] == 'B' || chars[i] == 'b')
            && chars[i..]
                .iter()
                .take(7)
                .collect::<String>()
                .eq_ignore_ascii_case("bearer ")
        {
            let mut end = i + 7;
            while end < chars.len()
                && (chars[end].is_ascii_alphanumeric()
                    || matches!(chars[end], '-' | '_' | '.' | '=' | '+' | '/'))
            {
                end += 1;
            }
            if end > i + 7 {
                out.push_str("Bearer ");
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        // Digit runs: SSN (3-2-4) and cards (13 to 19 digits with optional spaces or dashes).
        if chars[i].is_ascii_digit() && (i == 0 || !chars[i - 1].is_ascii_alphanumeric()) {
            let mut end = i;
            let mut digits = 0;
            while end < chars.len()
                && (chars[end].is_ascii_digit()
                    || ((chars[end] == '-' || chars[end] == ' ')
                        && end + 1 < chars.len()
                        && chars[end + 1].is_ascii_digit()))
            {
                if chars[end].is_ascii_digit() {
                    digits += 1;
                }
                end += 1;
            }
            let run: String = chars[i..end].iter().collect();
            let ssn = digits == 9
                && run.len() == 11
                && run.as_bytes()[3] == b'-'
                && run.as_bytes()[6] == b'-';
            let card = (13..=19).contains(&digits) && card_like(&run);
            let at_boundary = end == chars.len() || !chars[end].is_ascii_alphanumeric();
            if (ssn || card) && at_boundary {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Scrub a JSON value in place of a copy. Sensitive keys lose their whole value.
pub fn scrub_value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(scrub_str(s)),
        Value::Array(a) => Value::Array(a.iter().map(scrub_value).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, val)| {
                    (
                        k.clone(),
                        if sensitive_key(k) {
                            Value::String(REDACTED.into())
                        } else {
                            scrub_value(val)
                        },
                    )
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        assert_eq!(
            scrub_str("Authorization: Bearer eyJhbGciOi.abc.def"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(scrub_str("bearer  "), "bearer  ");
    }

    #[test]
    fn unicode_and_empty_are_safe() {
        assert_eq!(scrub_str(""), "");
        assert_eq!(scrub_str("héllo wörld ✓ 😀"), "héllo wörld ✓ 😀");
        assert_eq!(
            scrub_str("é@é.é"),
            "é@é.é",
            "non-ascii addresses are not matched: a known gap, listed in the module docs"
        );
    }

    #[test]
    fn scrubbing_is_idempotent() {
        let v = json!({"a": "mail ada@example.com, ssn 123-45-6789", "token": "x"});
        let once = scrub_value(&v);
        assert_eq!(scrub_value(&once), once);
    }

    #[test]
    fn scalars_pass_through() {
        assert_eq!(scrub_value(&json!(42)), json!(42));
        assert_eq!(scrub_value(&json!(true)), json!(true));
        assert_eq!(scrub_value(&json!(null)), json!(null));
    }
}
