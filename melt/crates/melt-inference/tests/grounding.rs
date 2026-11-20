//! `grounding::check_quotes` against a fixed fixture, and `structured_grounded` against the double.
//!
//! Defeat runs: make the comparison case-insensitive (`to_lowercase` on both sides in `check_one`), or compare the
//! raw quote against the raw source (skip `normalize`). Either makes `the_fixture_grounds_exactly_these_quotes`
//! fail, on the case fixture or on the line-break fixture.
//!
//! Defeat runs of 20 November 2026: with the ligature fold removed from `fold`, `ligatures_fold_on_both_sides` and
//! `normalize_folds_ligatures_and_drops_whitespace_only` fail. With the old collapse of each whitespace run to one
//! space restored, `whitespace_differences_do_not_matter` fails. With `Grounded` reporting the offset into the folded
//! key instead of mapping it back, `the_range_points_into_the_caller_source` fails.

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

fn grounded(pointer: &str, offset: usize, end: usize) -> GroundingEntry {
    GroundingEntry::Grounded {
        pointer: p(pointer),
        offset,
        end,
    }
}

/// The passage each grounded entry's range selects in `source`, in entry order.
fn passages<'a>(source: &'a str, entries: &[GroundingEntry]) -> Vec<&'a str> {
    entries
        .iter()
        .map(|e| match e {
            GroundingEntry::Grounded { offset, end, .. } => &source[*offset..*end],
            other => panic!("not grounded: {other:?}"),
        })
        .collect()
}

#[test]
fn normalize_folds_ligatures_and_drops_whitespace_only() {
    for (ligature, letters) in [
        ("\u{FB00}", "ff"),
        ("\u{FB01}", "fi"),
        ("\u{FB02}", "fl"),
        ("\u{FB03}", "ffi"),
        ("\u{FB04}", "ffl"),
        ("\u{FB05}", "st"),
        ("\u{FB06}", "st"),
    ] {
        assert_eq!(normalize(ligature), letters, "{ligature:?}");
    }
    assert_eq!(normalize("  a\t\n b  c"), "abc");
    assert_eq!(
        normalize("A\u{00a0}\u{2003}B"),
        "AB",
        "Unicode whitespace is removed too"
    );
    for kept in ["\u{00B2}", "\u{00BD}", "\u{FF21}", "\u{FB07}", "\u{FAFF}"] {
        assert_eq!(normalize(kept), kept, "{kept:?} is not a Latin ligature");
    }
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
fn ligatures_fold_on_both_sides() {
    let source =
        "Parecer de Quali\u{FB01}ca\u{e7}\u{e3}o\nRegulariza\u{e7}\u{e3}o \u{FB02}orestal.";
    let output = json!({
        "fi": "Qualifica\u{e7}\u{e3}o",
        "fl": "florestal",
        "both": "Qualifica\u{e7}\u{e3}o Regulariza\u{e7}\u{e3}o florestal.",
    });
    let report = check_quotes(source, &output, &[p("/fi"), p("/fl"), p("/both")]);
    assert!(report.all_grounded(), "{report:?}");
    assert_eq!(
        passages(source, &report.entries),
        [
            "Quali\u{FB01}ca\u{e7}\u{e3}o",
            "\u{FB02}orestal",
            "Quali\u{FB01}ca\u{e7}\u{e3}o\nRegulariza\u{e7}\u{e3}o \u{FB02}orestal."
        ]
    );

    let plain = "Parecer de Qualifica\u{e7}\u{e3}o florestal.";
    let ligature_quote = json!({"fi": "Quali\u{FB01}ca\u{e7}\u{e3}o", "fl": "\u{FB02}orestal"});
    let report = check_quotes(plain, &ligature_quote, &[p("/fi"), p("/fl")]);
    assert!(report.all_grounded(), "{report:?}");
    assert_eq!(
        passages(plain, &report.entries),
        ["Qualifica\u{e7}\u{e3}o", "florestal"]
    );
}

#[test]
fn whitespace_differences_do_not_matter() {
    let source = "Parecer:\nAprovado\ncom ressalvas.";
    let output = json!({
        "missing_space": "Aprovadocom ressalvas.",
        "extra_space": "Apro vado com  ressalvas.",
        "as_written": "Aprovado com ressalvas.",
    });
    let report = check_quotes(
        source,
        &output,
        &[p("/missing_space"), p("/extra_space"), p("/as_written")],
    );
    assert_eq!(
        report.entries,
        [
            grounded("/missing_space", 9, 32),
            grounded("/extra_space", 9, 32),
            grounded("/as_written", 9, 32),
        ]
    );
    assert_eq!(&source[9..32], "Aprovado\ncom ressalvas.");
}

#[test]
fn the_range_points_into_the_caller_source() {
    // Two-byte and three-byte characters, whitespace runs and ligatures before each match, so a range into the
    // folded key would differ from one into this source.
    let source = "Rela\u{e7}\u{e3}o  t\u{e9}cnica:\n\tA e\u{FB03}ci\u{ea}ncia do \u{FB00}uxo foi o\u{FB04}ine.";
    let output = json!({
        "whole": "A efficiência",
        "starts_inside": "iciência do",
        "ends_inside": "do f",
        "starts_and_ends_inside": "fic",
        "inside_one": "f",
        "last": "offline.",
    });
    let paths: Vec<JsonPointer> = [
        "/whole",
        "/starts_inside",
        "/ends_inside",
        "/starts_and_ends_inside",
        "/inside_one",
        "/last",
    ]
    .iter()
    .map(|s| p(s))
    .collect();
    let report = check_quotes(source, &output, &paths);
    assert!(report.all_grounded(), "{report:?}");
    assert_eq!(
        passages(source, &report.entries),
        [
            "A e\u{FB03}ci\u{ea}ncia",
            "\u{FB03}ci\u{ea}ncia do",
            "do \u{FB00}",
            "\u{FB03}c",
            "\u{FB03}",
            "o\u{FB04}ine.",
        ]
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
        "accent": "Late f\u{e9}es",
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
        "/accent",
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
        grounded("/exact", 54, 68),
        grounded("/spacing", 15, 53),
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
        ungrounded("/accent", "Late f\u{e9}es", UngroundedReason::NotFound),
        ungrounded("/empty", "  \n ", UngroundedReason::Empty),
        ungrounded("/number", "3", UngroundedReason::NotAString),
        ungrounded("/missing", "", UngroundedReason::PointerMissing),
        grounded("/list/0", 54, 63),
        ungrounded("/list/1", "never said", UngroundedReason::NotFound),
    ];
    assert_eq!(report.entries, expected);
    assert_eq!(&SOURCE[15..53], "deposit is\n  returned within  30 days.");
    assert!(!report.all_grounded());
    assert_eq!(report.ungrounded().count(), 8);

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
