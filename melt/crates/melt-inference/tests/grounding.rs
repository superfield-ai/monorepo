//! `grounding::check_quotes` against a fixed fixture, and `structured_grounded` against the double.
//!
//! Defeat runs: make the comparison case-insensitive (`to_lowercase` on both sides in `check_one`), or compare the
//! raw quote against the raw source (skip `normalize`). Either makes `the_fixture_grounds_exactly_these_quotes`
//! fail, on the case fixture or on the line-break fixture.

mod common;

use common::{client, Double, Reply, BIG_CAP};
use melt_inference::grounding::normalize;
use melt_inference::{
    check_quotes, Document, GroundingEntry, InferenceRequest, JsonPointer, UngroundedReason,
};
use serde_json::json;

/// A source with a curly apostrophe, a line break and doubled spaces.
const SOURCE: &str = "The tenant\u{2019}s deposit is\n  returned within  30 days.\nLate fees: 5%.";

fn p(s: &str) -> JsonPointer {
    JsonPointer::new(s).unwrap()
}

fn ungrounded(pointer: &str, quote: &str, reason: UngroundedReason) -> GroundingEntry {
    GroundingEntry::Ungrounded {
        pointer: p(pointer),
        quote: quote.into(),
        reason,
    }
}

#[test]
fn normalization_collapses_whitespace_and_nothing_else() {
    assert_eq!(normalize("  a\t\n b  "), "a b");
    assert_eq!(
        normalize("A\u{00a0}\u{2003}B"),
        "A B",
        "Unicode whitespace collapses too"
    );
    assert_eq!(
        normalize("Caf\u{e9}"),
        "Caf\u{e9}",
        "composition is untouched"
    );
    assert_eq!(
        normalize("\u{201c}x\u{201d}"),
        "\u{201c}x\u{201d}",
        "curly quotes stay"
    );
}

#[test]
fn the_fixture_grounds_exactly_these_quotes() {
    let output = json!({
        "exact": "Late fees: 5%.",
        "spacing": "deposit is returned within\n30 days.",
        "one_char": "returned within 31 days",
        "case": "the tenant\u{2019}s deposit",
        "straight_apostrophe": "The tenant's deposit",
        "empty": "  \n ",
        "number": 3,
        "list": ["Late fees", "never said"]
    });
    let paths: Vec<JsonPointer> = [
        "/exact",
        "/spacing",
        "/one_char",
        "/case",
        "/straight_apostrophe",
        "/empty",
        "/number",
        "/missing",
        "/list",
    ]
    .iter()
    .map(|s| p(s))
    .collect();
    let report = check_quotes(SOURCE, &output, &paths);
    let expected = vec![
        GroundingEntry::Grounded {
            pointer: p("/exact"),
            offset: 51,
        },
        GroundingEntry::Grounded {
            pointer: p("/spacing"),
            offset: 15,
        },
        ungrounded(
            "/one_char",
            "returned within 31 days",
            UngroundedReason::NotFound,
        ),
        ungrounded(
            "/case",
            "the tenant\u{2019}s deposit",
            UngroundedReason::NotFound,
        ),
        ungrounded(
            "/straight_apostrophe",
            "The tenant's deposit",
            UngroundedReason::NotFound,
        ),
        ungrounded("/empty", "  \n ", UngroundedReason::Empty),
        ungrounded("/number", "3", UngroundedReason::NotAString),
        ungrounded("/missing", "", UngroundedReason::PointerMissing),
        GroundingEntry::Grounded {
            pointer: p("/list/0"),
            offset: 51,
        },
        ungrounded("/list/1", "never said", UngroundedReason::NotFound),
    ];
    assert_eq!(report.entries, expected);
    assert!(!report.all_grounded());
    assert_eq!(report.ungrounded().count(), 7);

    let all_good = check_quotes(SOURCE, &output, &[p("/exact"), p("/spacing")]);
    assert!(all_good.all_grounded());
}

#[test]
fn a_bad_pointer_is_refused() {
    assert!(JsonPointer::new("quotes").is_err());
    assert!(JsonPointer::new("").is_ok());
}

#[tokio::test]
async fn structured_grounded_returns_every_entry_and_settles_usage() {
    let double = Double::start().await;
    let body = json!({"findings": [
        {"quote": "returned within 30 days."},
        {"quote": "The landlord may keep the deposit."}
    ]});
    double.push(Reply::json(
        200,
        common::message(&body.to_string(), 120, 40),
    ));
    let (c, _) = client(&double, BIG_CAP);
    let out = c
        .structured_grounded(
            InferenceRequest::new("model-a", "Find the deposit terms.", 200)
                .document(Document::new(SOURCE))
                .structured(json!({"type": "object"}))
                .quote_paths(vec![p("/findings/0/quote"), p("/findings/1/quote")]),
            SOURCE,
        )
        .await
        .unwrap();
    assert_eq!(out.output, body, "the output is returned unchanged");
    assert_eq!(out.report.entries.len(), 2);
    assert!(out.report.entries[0].is_grounded());
    assert_eq!(
        out.report.entries[1],
        ungrounded(
            "/findings/1/quote",
            "The landlord may keep the deposit.",
            UngroundedReason::NotFound
        )
    );
    // 120 input and 40 output tokens: 360 + 600.
    assert_eq!(out.completion.cost_micros, 960);
    let snap = c.ledger();
    assert_eq!((snap.spent_micros, snap.reserved_micros), (960, 0));
    double.stop();
}
