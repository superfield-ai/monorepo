//! `pdf::extract_text` on the fixture PDFs in `tests/fixtures/pdf`, made by `generate.py` beside them, and the
//! extracted text through `check_quotes`.
//!
//! Defeat run: make `extract_text` return `Ok(String::new())` after the size check. Then
//! `a_quote_from_the_text_fixture_grounds_word_for_word` fails, because no quote grounds against an empty source.

use std::io::Write;

use melt_inference::pdf::{extract_text, PdfError, PdfLimits};
use melt_inference::{check_quotes, GroundingEntry, JsonPointer, UngroundedReason};
use serde_json::json;

const TEXT: &[u8] = include_bytes!("fixtures/pdf/text.pdf");
const ENCRYPTED: &[u8] = include_bytes!("fixtures/pdf/encrypted.pdf");
const IMAGE_ONLY: &[u8] = include_bytes!("fixtures/pdf/image-only.pdf");
const MALFORMED: &[u8] = include_bytes!("fixtures/pdf/malformed.pdf");

fn p(s: &str) -> JsonPointer {
    JsonPointer::new(s).unwrap()
}

#[test]
fn a_quote_from_the_text_fixture_grounds_word_for_word() {
    let source = extract_text(TEXT, &PdfLimits::DEFAULT).expect("the text fixture extracts");
    let output = json!({
        "line": "The supplier shall deliver the goods within 30 days of the order.",
        "across_lines": "within 30 days of the order. Late delivery incurs a penalty",
        "second_page": "Either party may terminate the agreement with 60 days written notice.",
        "altered": "The supplier shall deliver the goods within 31 days of the order.",
    });
    let report = check_quotes(
        &source,
        &output,
        &[
            p("/line"),
            p("/across_lines"),
            p("/second_page"),
            p("/altered"),
        ],
    );
    let grounded: Vec<&str> = report
        .entries
        .iter()
        .filter(|e| e.is_grounded())
        .map(|e| e.pointer().as_str())
        .collect();
    assert_eq!(
        grounded,
        ["/line", "/across_lines", "/second_page"],
        "{report:?}"
    );
    assert_eq!(
        report.ungrounded().collect::<Vec<_>>(),
        [&GroundingEntry::Ungrounded {
            pointer: p("/altered"),
            quote: "The supplier shall deliver the goods within 31 days of the order.".into(),
            reason: UngroundedReason::NotFound,
        }]
    );
}

#[test]
fn an_encrypted_pdf_is_refused_even_with_an_empty_user_password() {
    assert_eq!(
        extract_text(ENCRYPTED, &PdfLimits::DEFAULT),
        Err(PdfError::Encrypted)
    );
}

#[test]
fn a_malformed_pdf_is_refused() {
    assert!(
        matches!(
            extract_text(MALFORMED, &PdfLimits::DEFAULT),
            Err(PdfError::Malformed(_))
        ),
        "{:?}",
        extract_text(MALFORMED, &PdfLimits::DEFAULT)
    );
    let truncated = &TEXT[..TEXT.len() / 2];
    assert!(
        matches!(
            extract_text(truncated, &PdfLimits::DEFAULT),
            Err(PdfError::Malformed(_))
        ),
        "{:?}",
        extract_text(truncated, &PdfLimits::DEFAULT)
    );
    assert!(matches!(
        extract_text(b"", &PdfLimits::DEFAULT),
        Err(PdfError::Malformed(_))
    ));
}

#[test]
fn an_image_only_pdf_is_refused() {
    assert_eq!(
        extract_text(IMAGE_ONLY, &PdfLimits::DEFAULT),
        Err(PdfError::ImageOnly { pages: 1 })
    );
}

#[test]
fn an_over_size_pdf_is_refused_before_parsing() {
    let limits = PdfLimits {
        max_bytes: TEXT.len() - 1,
        ..PdfLimits::DEFAULT
    };
    assert_eq!(
        extract_text(TEXT, &limits),
        Err(PdfError::TooLarge {
            bytes: TEXT.len(),
            limit: TEXT.len() - 1
        })
    );
    let exact = PdfLimits {
        max_bytes: TEXT.len(),
        ..PdfLimits::DEFAULT
    };
    assert!(extract_text(TEXT, &exact).is_ok());
}

#[test]
fn more_pages_than_the_limit_is_refused() {
    let limits = PdfLimits {
        max_pages: 1,
        ..PdfLimits::DEFAULT
    };
    assert_eq!(
        extract_text(TEXT, &limits),
        Err(PdfError::TooManyPages { pages: 2, limit: 1 })
    );
}

/// A stream that inflates past the budget is refused before the parser inflates it.
#[test]
fn a_stream_that_inflates_past_the_budget_is_refused() {
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    z.write_all(&vec![0u8; 2 * 1024 * 1024]).unwrap();
    let packed = z.finish().unwrap();
    let mut pdf = format!(
        "%PDF-1.4\n1 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
        packed.len()
    )
    .into_bytes();
    pdf.extend_from_slice(&packed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
    let limits = PdfLimits {
        max_inflated_bytes: 1024 * 1024,
        ..PdfLimits::DEFAULT
    };
    assert_eq!(
        extract_text(&pdf, &limits),
        Err(PdfError::TooMuchContent {
            what: "inflated streams",
            limit: 1024 * 1024
        })
    );
    // The text fixture's own streams fit a small budget.
    let small = PdfLimits {
        max_inflated_bytes: 4096,
        ..PdfLimits::DEFAULT
    };
    assert!(extract_text(TEXT, &small).is_ok());
}

#[test]
fn text_longer_than_the_limit_is_refused() {
    let limits = PdfLimits {
        max_text_bytes: 16,
        ..PdfLimits::DEFAULT
    };
    assert_eq!(
        extract_text(TEXT, &limits),
        Err(PdfError::TooMuchContent {
            what: "extracted text",
            limit: 16
        })
    );
}

#[test]
fn an_lzw_filter_is_refused_by_name() {
    let pdf = b"%PDF-1.4\n1 0 obj\n<< /Length 1 /Filter /LZWDecode >>\nstream\nx\nendstream\nendobj\n%%EOF\n";
    assert_eq!(
        extract_text(pdf, &PdfLimits::DEFAULT),
        Err(PdfError::UnsupportedFilter("LZWDecode"))
    );
}

#[test]
fn errors_name_the_reason_and_carry_no_document_text() {
    let e = extract_text(IMAGE_ONLY, &PdfLimits::DEFAULT).unwrap_err();
    assert!(e.to_string().contains("image-only"), "{e}");
    assert!(PdfError::Encrypted.to_string().contains("encrypted"));
}
