//! The log pipeline under hostile input (DATA-C-012, DATA-C-034). Each case names the personal data or secret that
//! must not survive and runs it through the real path: `tracing` events and spans, the bridge, and the row scrubber.
//! A second table holds ordinary text that must come through unchanged, so the suite also catches over-redaction.

use melt_telemetry::bridge::{RowSink, TelemetryLayer};
use melt_telemetry::model::Row;
use melt_telemetry::scrub::{scrub_row, scrub_str, scrub_value};
use serde_json::{json, Value};
use std::fmt;
use std::sync::{Arc, Mutex};
use tracing::{error, info, info_span, warn};
use tracing_subscriber::layer::SubscriberExt;

#[derive(Clone, Default)]
struct Collect(Arc<Mutex<Vec<Row>>>);

impl RowSink for Collect {
    fn submit(&self, row: Row) -> bool {
        self.0.lock().unwrap().push(row);
        true
    }
}

/// Run `f` under a subscriber, scrub what it emitted, and return the rows as one searchable string.
fn emitted(f: impl FnOnce()) -> String {
    let sink = Collect::default();
    let sub = tracing_subscriber::Registry::default().with(TelemetryLayer::new(
        sink.clone(),
        "app",
        "orders",
    ));
    tracing::subscriber::with_default(sub, f);
    let rows = sink.0.lock().unwrap().clone();
    rows.iter()
        .map(|r| format!("{:?}", scrub_row(r)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_clean(label: &str, dump: &str, leaks: &[&str]) {
    let lower = dump.to_ascii_lowercase();
    for leak in leaks {
        assert!(
            !lower.contains(&leak.to_ascii_lowercase()),
            "{label}: {leak:?} survived in {dump}"
        );
    }
}

struct Account {
    #[allow(dead_code)]
    email: String,
    #[allow(dead_code)]
    password: String,
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Account {{ email: {:?}, password: {:?} }}",
            self.email, self.password
        )
    }
}

#[derive(Debug)]
#[allow(dead_code)]
struct LoginError {
    account: Account,
    cause: String,
}

impl fmt::Display for LoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "login failed for {} ({})",
            self.account.email, self.cause
        )
    }
}

impl std::error::Error for LoginError {}

fn login_error() -> LoginError {
    LoginError {
        account: Account {
            email: "ada.lovelace@example.com".into(),
            password: "hunter2-secret".into(),
        },
        cause: "bad password".into(),
    }
}

#[test]
fn error_paths_leak_nothing_through_display_debug_or_the_error_chain() {
    let dump = emitted(|| {
        let e = login_error();
        error!("request failed: {e}");
        error!("request failed: {e:?}");
        error!(error = %e, "display in a field");
        error!(error = ?e, "debug in a field");
        error!(account = ?e.account, "the account struct");
        let boxed: Box<dyn std::error::Error> = Box::new(login_error());
        warn!("boxed: {boxed} / {boxed:?}");
    });
    assert_clean(
        "error paths",
        &dump,
        &["ada.lovelace", "example.com", "hunter2"],
    );
    assert!(
        dump.contains("[redacted]"),
        "the events were recorded, not dropped: {dump}"
    );
}

#[test]
fn panic_messages_and_backtrace_text_are_scrubbed() {
    let dump = emitted(|| {
        let panic_text = "thread 'worker' panicked at src/login.rs:41:9:\ncalled `Result::unwrap()` on an `Err` value: Account { email: \"ada.lovelace@example.com\", password: \"hunter2-secret\" }\nstack backtrace:\n   0: core::result::unwrap_failed\n   1: login::check with card 4111111111111111 and ssn 123-45-6789";
        error!("{panic_text}");
    });
    assert_clean(
        "panic",
        &dump,
        &["ada.lovelace", "hunter2", "4111111111111111", "123-45-6789"],
    );
}

#[test]
fn spans_names_fields_and_events_are_all_scrubbed() {
    let dump = emitted(|| {
        let span = info_span!(
            "handle ada.lovelace@example.com",
            user.email = "ada.lovelace@example.com",
            note = "call 555-12-3456 or ada.lovelace@example.com"
        );
        let _g = span.enter();
        info!(api_key = "sk_live_0123456789abcdef", "with key");
        error!("failed for ada.lovelace@example.com");
    });
    assert_clean(
        "spans",
        &dump,
        &["ada.lovelace", "sk_live_0123456789abcdef", "555-12-3456"],
    );
}

#[test]
fn encoded_addresses_are_found() {
    for (label, text) in [
        ("percent", "GET /users/ada.lovelace%40example.com/profile"),
        ("double percent", "next=ada.lovelace%2540example.com"),
        (
            "json escape",
            "{\"note\":\"ada.lovelace\\u0040example.com\"}",
        ),
        (
            "backslash u in plain text",
            "ada.lovelace\\u0040example.com",
        ),
        ("html decimal", "ada.lovelace&#64;example.com"),
        ("html hex", "ada.lovelace&#x40;example.com"),
        ("html name", "ada.lovelace&commat;example.com"),
        ("fullwidth", "ada.lovelace＠example.com"),
        ("upper", "ADA.LOVELACE@EXAMPLE.COM"),
        (
            "query",
            "https://x.test/reset?email=ada.lovelace@example.com&step=2",
        ),
        (
            "mailto",
            "<a href=\"mailto:ada.lovelace@example.com\">write</a>",
        ),
        ("userinfo", "https://ada.lovelace@example.com:pw@host.test/"),
        ("plus tag", "ada.lovelace+billing@example.com"),
        ("unicode local", "ädä.lövelace@example.com"),
        ("in a url path", "/mail/ada.lovelace@example.com/inbox"),
        ("line break in text", "to:\nada.lovelace@example.com\n"),
    ] {
        let out = scrub_str(text);
        assert_clean(label, &out, &["lovelace", "example.com"]);
    }
}

#[test]
fn json_inside_a_string_is_judged_by_its_keys() {
    let inner = json!({"user": {"password": "hunter2-secret", "id": 7}, "items": [{"token": "abc123def", "n": 1}], "email": "ada.lovelace@example.com"}).to_string();
    let out = scrub_str(&inner);
    assert_clean(
        "embedded json",
        &out,
        &["hunter2", "abc123def", "ada.lovelace"],
    );
    assert!(
        out.contains("\"id\":7") && out.contains("\"n\":1"),
        "harmless fields survive: {out}"
    );
    // Twice serialised, as a log line inside a log line.
    let twice = Value::String(inner).to_string();
    let as_text = serde_json::from_str::<String>(&twice).unwrap();
    assert_clean(
        "json in json",
        &scrub_str(&as_text),
        &["hunter2", "abc123def"],
    );
    // A JSON array of records.
    assert_clean(
        "json array",
        &scrub_str("[{\"password\":\"hunter2-secret\"}]"),
        &["hunter2"],
    );
}

#[test]
fn a_name_followed_by_a_value_loses_the_value_in_any_text_shape() {
    for (label, text, secret) in [
        (
            "equals",
            "connect failed password=hunter2-secret host=db",
            "hunter2",
        ),
        (
            "colon",
            "auth: token: abc123def456 rejected",
            "abc123def456",
        ),
        (
            "quoted",
            "config {\"password\": \"hunter2-secret\"}x",
            "hunter2",
        ),
        (
            "single quoted",
            "password = 'hunter2-secret' failed",
            "hunter2",
        ),
        (
            "debug struct",
            "Login { user: \"ada\", password: \"hunter2-secret\" }",
            "hunter2",
        ),
        ("arrow", "params => {password => hunter2-secret}", "hunter2"),
        (
            "url query",
            "GET /cb?code=1&access_token=abc123def456&x=2",
            "abc123def456",
        ),
        (
            "api key hyphen",
            "curl -H api-key: k_abcdef123456",
            "k_abcdef123456",
        ),
        ("api key camel", "apiKey=k_abcdef123456", "k_abcdef123456"),
        (
            "secret suffix",
            "client_secret_value=s3cr3tvalue",
            "s3cr3tvalue",
        ),
        (
            "cookie header",
            "Cookie: sid=abc123def; theme=dark; other=zzz111",
            "abc123def",
        ),
        (
            "cookie second",
            "Cookie: sid=abc123def; theme=dark; other=zzz111",
            "zzz111",
        ),
        (
            "set cookie",
            "Set-Cookie: session=abc123def; HttpOnly",
            "abc123def",
        ),
        (
            "authorization basic",
            "Authorization: Basic YWRhOnB3ZA==",
            "YWRhOnB3ZA",
        ),
        (
            "authorization other",
            "authorization: Digest username=\"ada\", response=\"6629fae49393a05397450978507c4ef1\"",
            "6629fae49393",
        ),
        ("uppercase", "PASSWORD=Hunter2Secret", "Hunter2Secret"),
        ("ssn label", "ssn: 987-65-4321", "987-65-4321"),
        (
            "phone label",
            "phone=+1-555-010-9999 verified",
            "555-010-9999",
        ),
        (
            "email label",
            "email: ada.lovelace@example.com sent",
            "lovelace",
        ),
        (
            "unclosed quote",
            "password: \"hunter2-secret and more",
            "hunter2",
        ),
        ("pwd short", "pwd=hunter2-secret", "hunter2"),
        (
            "multi",
            "password=one111secret token=two222secret",
            "two222secret",
        ),
    ] {
        let out = scrub_str(text);
        assert_clean(label, &out, &[secret]);
    }
}

#[test]
fn credentials_with_their_own_shape_are_found_without_a_name() {
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhZGEifQ.c2lnbmF0dXJlMTIzNDU2";
    let pem = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\nabcdEFGH1234\n-----END PRIVATE KEY-----";
    for (label, text, secret) in [
        ("jwt", format!("got {jwt} from client"), "c2lnbmF0dXJl"),
        ("jwt payload", format!("got {jwt} from client"), "eyJzdWIi"),
        (
            "stripe live",
            "key sk_live_4eC39HqLyjWDarjtT1zdp7dc used".to_string(),
            "4eC39HqLyjWDarjtT1zdp7dc",
        ),
        (
            "stripe test",
            "sk_test_4eC39HqLyjWDarjtT1zdp7dc".to_string(),
            "4eC39HqLyjWDarjtT1zdp7dc",
        ),
        (
            "github",
            "token ghp_16C7e42F292c6912E7710c838347Ae178B4a".to_string(),
            "16C7e42F292c6912E7710c838347Ae178B4a",
        ),
        (
            "github pat",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnop".to_string(),
            "abcdefghijklmnop",
        ),
        (
            "slack",
            "xoxb-123456789012-abcdefghijklmnop".to_string(),
            "abcdefghijklmnop",
        ),
        (
            "aws",
            "AKIAIOSFODNN7EXAMPLE in env".to_string(),
            "AKIAIOSFODNN7EXAMPLE",
        ),
        (
            "google",
            "AIzaSyA-1234567890abcdefghijklmnopqrstu".to_string(),
            "1234567890abcdefghijklmnopqrstu",
        ),
        ("pem", format!("loaded {pem} ok"), "MIIEvQIBADANBg"),
        ("pem tail", format!("loaded {pem} ok"), "abcdEFGH1234"),
        (
            "pem truncated",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA0Z3VS5JJcds3xf".to_string(),
            "MIIEowIBAAKCAQEA0Z3VS5JJcds3xf",
        ),
        (
            "bearer free text",
            "sent Bearer abc123.def456.ghi789 upstream".to_string(),
            "abc123.def456",
        ),
        (
            "basic free text",
            "sent Basic YWRhOnB3ZA== upstream".to_string(),
            "YWRhOnB3ZA",
        ),
    ] {
        assert_clean(label, &scrub_str(&text), &[secret]);
    }
    assert!(scrub_str("loaded -----BEGIN PRIVATE KEY----- after").contains("[redacted]"));
    assert!(
        scrub_str(
            "a public certificate -----BEGIN CERTIFICATE----- MIIC -----END CERTIFICATE-----"
        )
        .contains("BEGIN CERTIFICATE"),
        "public material is not a secret"
    );
}

#[test]
fn cards_and_ssns_in_every_separator_and_as_numbers() {
    for (label, text, leak) in [
        ("spaces", "4111 1111 1111 1111", "1111 1111"),
        ("dashes", "4111-1111-1111-1111", "1111-1111"),
        ("dots", "4111.1111.1111.1111", "1111.1111"),
        (
            "plain",
            "card 4111111111111111 declined",
            "4111111111111111",
        ),
        ("amex", "378282246310005", "378282246310005"),
        ("nineteen", "6011 0009 9013 9424 009", "0009 9013"),
        ("ssn dashes", "ssn 123-45-6789 on file", "123-45-6789"),
        ("ssn spaces", "on file: 123 45 6789.", "123 45 6789"),
        (
            "card in json text",
            "{\"n\":\"4111111111111111\"}",
            "4111111111111111",
        ),
        (
            "card at the end",
            "paid with 5500005555555559",
            "5500005555555559",
        ),
    ] {
        assert_clean(label, &scrub_str(text), &[leak]);
    }
    let v = scrub_value(
        &json!({"amount": 4111111111111111u64, "order": 1700000000123u64, "nested": [{"n": 378282246310005u64}]}),
    );
    assert_eq!(
        v["amount"], "[redacted]",
        "a card stored as a number is redacted: {v}"
    );
    assert_eq!(v["nested"][0]["n"], "[redacted]");
    assert_eq!(
        v["order"], 1700000000123u64,
        "a millisecond timestamp is not a card"
    );
}

#[test]
fn a_key_that_is_itself_personal_data_is_scrubbed() {
    let v = scrub_value(&json!({"ada.lovelace@example.com": {"count": 3}, "ok": 1}));
    assert_clean("email key", &v.to_string(), &["lovelace", "example.com"]);
    assert_eq!(v["ok"], 1);
}

#[test]
fn sensitive_key_spellings_all_lose_their_values() {
    for key in [
        "Password",
        "X-Auth-Token",
        "x-api-key",
        "api-key",
        "apiKey",
        "API_KEY",
        "access_token",
        "refreshToken",
        "clientSecret",
        "user_email",
        "emailAddress",
        "Phone",
        "phone_number",
        "billing.address",
        "sessionId",
        "session-id",
        "authToken",
        "pwd",
        "PIN",
        "otp",
        "sid",
        "Cookie",
        "Set-Cookie",
        "Authorization",
        "Proxy-Authorization",
        "private-key",
        "credentials",
        "firstName",
        "LastName",
        "full_name",
        "dateOfBirth",
        "dob",
        "SSN",
        "passport_no",
        "cardNumber",
        "cvv",
        "iban",
        "account_number",
        "passcode",
        "jwt",
        "auth",
    ] {
        let v = scrub_value(&json!({ key: "VALUE-THAT-MUST-GO" }));
        assert_eq!(v[key], "[redacted]", "{key}");
    }
}

#[test]
fn ordinary_text_and_numbers_come_through_unchanged() {
    for text in [
        "request completed in 42 ms",
        "GET /orders/8f3c1c4e-9a1b-4e0a-8f3c-1c4e9a1b4e0a 200",
        "processed 1700000000123 bytes",
        "user id 7 opened order 1024",
        "version 1.2.3 built 2026-09-29",
        "the token bucket has 5 slots left",
        "sent 3 messages to 2 recipients",
        "pinned to node-3, spinner shown, sidebar open",
        "retry in 30s (attempt 2 of 5)",
        "ratio 4111.5 and 12.34.56",
    ] {
        assert_eq!(scrub_str(text), text, "{text}");
    }
    let plain = json!({"http.route": "/orders", "http.status": 200, "duration_ms": 12.5, "ok": true, "tags": ["a", "b"]});
    assert_eq!(scrub_value(&plain), plain);
}

#[test]
fn scrubbing_hostile_text_twice_changes_nothing_more() {
    for text in [
        "password=hunter2-secret token: abc123def456 ada.lovelace%40example.com",
        "Cookie: sid=abc123def; theme=dark\nAuthorization: Basic YWRhOnB3ZA==",
        "{\"password\":\"hunter2-secret\",\"n\":4111111111111111}",
        "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY----- 4111 1111 1111 1111",
    ] {
        let once = scrub_str(text);
        assert_eq!(scrub_str(&once), once, "{text}");
    }
}

#[test]
fn a_flood_of_hostile_input_finishes_in_reasonable_time() {
    // Pathological shapes that could make a naive scanner slow: long runs and many repeats.
    let started = std::time::Instant::now();
    let long_local = format!("{}@example.com", "a".repeat(50_000));
    let many_at = "@".repeat(20_000);
    let many_keys = "password=x ".repeat(5_000);
    let digits = "1".repeat(50_000);
    let dashes = "1-".repeat(25_000);
    let bearer = "Bearer ".repeat(5_000);
    for t in [&long_local, &many_at, &many_keys, &digits, &dashes, &bearer] {
        let _ = scrub_str(t);
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn an_address_at_the_end_of_a_sentence_or_inside_punctuation_is_still_found() {
    for (label, text) in [
        ("period", "Write to ada.lovelace@example.com."),
        ("two periods", "see ada.lovelace@example.com.."),
        ("comma", "ada.lovelace@example.com, thanks"),
        ("parens", "(ada.lovelace@example.com)"),
        ("quotes", "\"ada.lovelace@example.com\""),
        ("angle", "Ada <ada.lovelace@example.com>"),
        ("semicolon", "cc: ada.lovelace@example.com; bob"),
        ("hyphen tail", "ada.lovelace@example.com-"),
        ("question", "is it ada.lovelace@example.com?"),
    ] {
        assert_clean(label, &scrub_str(text), &["lovelace", "example.com"]);
    }
    assert_eq!(
        scrub_str("Write to ada@example.com."),
        "Write to [redacted].",
        "the full stop stays"
    );
}

#[test]
fn a_handle_or_domain_with_no_local_part_is_not_an_address() {
    for text in [
        "follow @example.com today",
        "@example.com",
        "reach us at @support.team",
    ] {
        assert_eq!(scrub_str(text), text, "{text}");
    }
}

#[test]
fn letters_that_change_length_when_lowercased_cannot_switch_the_scrubber_off() {
    // U+0130 lowercases to two characters. An earlier version skipped a whole pass for text holding one.
    for text in [
        "İ password=hunter2-secret",
        "İİİ token: abc123def456",
        "İ Cookie: sid=abc123def",
    ] {
        assert_clean(
            "dotted capital i",
            &scrub_str(text),
            &["hunter2", "abc123def"],
        );
    }
}

#[test]
fn short_names_are_whole_names_and_never_part_of_a_longer_word() {
    for text in [
        "sidebar=open",
        "spin=5 hops=3",
        "pinned=true",
        "otpx=1",
        "sidecar: yes",
        "pins: 3",
        "ssnap=1",
    ] {
        assert_eq!(scrub_str(text), text, "{text}");
    }
    for (text, secret) in [
        ("sid=abc123def", "abc123def"),
        ("user_sid=abc123def", "abc123def"),
        ("pin: 482913", "482913"),
        ("user.pin=482913", "482913"),
        ("(otp=771234)", "771234"),
        ("PWD=hunter2-secret", "hunter2"),
    ] {
        assert_clean(text, &scrub_str(text), &[secret]);
    }
}

#[test]
fn a_mountain_of_key_blocks_is_cut_off_quickly_and_leaks_nothing() {
    let started = std::time::Instant::now();
    let block = "-----BEGIN PRIVATE KEY-----\nMIIEsecretbody\n-----END PRIVATE KEY-----\n";
    let out = scrub_str(&block.repeat(60_000));
    assert_clean("key blocks", &out, &["MIIEsecretbody"]);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn near_misses_of_credential_shapes_are_left_alone() {
    for text in [
        "eyJab.cd.ef",
        "eyJhbGciOi.abcdefgh",
        "eyJhbGciOi.abcdefgh.ijklmnop.qrstuvwx",
        "sk_live_short",
        "ghp_tiny",
        "AKIA123",
        "AIzaShort",
        "-----BEGIN CERTIFICATE-----",
    ] {
        assert_eq!(scrub_str(text), text, "{text}");
    }
    // Exactly eight characters after a known prefix is enough.
    assert_eq!(scrub_str("sk_live_abcdefgh"), "[redacted]");
    assert_eq!(scrub_str("sk_live_abcdefg"), "sk_live_abcdefg");
    // Three segments of four characters each make a token.
    assert_eq!(scrub_str("eyJa.abcd.efgh"), "[redacted]");
}

#[test]
fn a_card_number_inside_a_json_array_or_object_string_is_found() {
    for text in [
        "[{\"n\":4111111111111111}]",
        "{\"n\":4111111111111111}",
        "[4111111111111111]",
        "  [ 378282246310005 ]  ",
    ] {
        assert_clean(
            text,
            &scrub_str(text),
            &["4111111111111111", "378282246310005"],
        );
    }
}
