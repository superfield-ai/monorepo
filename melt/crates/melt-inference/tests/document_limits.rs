//! Document limits set per adapter at construction, the public request check, and batch errors that name the item.
//!
//! `InferenceClient::check` is the check `call` and `submit_batch` run. The agreement test holds all three to the
//! same expected outcome under, at and over a page limit and a size limit.
//!
//! Defeat run: in `check_documents` (`src/document.rs`), drop the page count (`pages += 0` in place of
//! `pdf_page_count(&raw)`). Then `the_public_check_agrees_with_call_and_submit` fails at the over-page case, and
//! `a_600_page_adapter_takes_a_300_page_pdf_the_default_refuses` fails because the default no longer refuses.

mod common;

use common::{client_with, Double, BIG_CAP, SENTINEL_KEY};
use melt_inference::{
    ApiKey, Document, DocumentLimits, InferenceClient, InferenceError, InferenceRequest, Provider,
    ReferenceProvider, StaticKey, MESSAGES_DOCUMENT_LIMITS,
};

/// A PDF with `n` page objects.
fn pdf(n: usize) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec();
    out.extend_from_slice(format!("2 0 obj << /Type /Pages /Count {n} >> endobj\n").as_bytes());
    for i in 0..n {
        out.extend_from_slice(
            format!("{} 0 obj << /Type /Page /Parent 2 0 R >> endobj\n", i + 3).as_bytes(),
        );
    }
    out.extend_from_slice(b"trailer << /Root 1 0 R >>\n%%EOF\n");
    out
}

fn request(pages: usize) -> InferenceRequest {
    InferenceRequest::new("model-a", "Summarize.", 64).document(Document::pdf(&pdf(pages)))
}

fn with(double: &Double, provider: ReferenceProvider) -> InferenceClient {
    client_with(
        double,
        provider,
        StaticKey(ApiKey::new(SENTINEL_KEY)),
        BIG_CAP,
    )
    .0
}

/// `Ok` or the error kind, so outcomes compare across the three entry points.
fn outcome<T>(r: Result<T, InferenceError>) -> Result<(), &'static str> {
    r.map(|_| ()).map_err(|e| e.kind())
}

#[tokio::test]
async fn the_public_check_agrees_with_call_and_submit() {
    let pages_limit = DocumentLimits {
        max_request_bytes: 1_000_000,
        max_pages: 2,
    };
    let one_page = request(1);
    let wire_bytes = |r: &InferenceRequest| -> u64 {
        let docs: usize = r.documents.iter().map(|d| d.source.wire_len()).sum();
        (r.prompt.len() + docs) as u64
    };
    let size = wire_bytes(&one_page);
    let size_limit = |max_request_bytes| DocumentLimits {
        max_request_bytes,
        max_pages: 100,
    };
    let cases: Vec<(&str, DocumentLimits, InferenceRequest, Result<(), &str>)> = vec![
        ("under pages", pages_limit, request(1), Ok(())),
        ("at pages", pages_limit, request(2), Ok(())),
        (
            "over pages",
            pages_limit,
            request(3),
            Err("inference.document_too_many_pages"),
        ),
        ("under size", size_limit(size + 1), one_page.clone(), Ok(())),
        ("at size", size_limit(size), one_page.clone(), Ok(())),
        (
            "over size",
            size_limit(size - 1),
            one_page.clone(),
            Err("inference.document_too_large"),
        ),
    ];
    for (name, limits, req, expected) in cases {
        let double = Double::start().await;
        let c = with(
            &double,
            ReferenceProvider::new().with_document_limits(limits),
        );
        let checked = outcome(c.check(&req));
        let called = outcome(c.call(req.clone()).await);
        let submitted = outcome(c.submit_batch(vec![("a".into(), req)]).await);
        assert_eq!(checked, expected, "{name}: check");
        assert_eq!(called, expected, "{name}: call");
        assert_eq!(submitted, expected, "{name}: submit_batch");
        double.stop();
    }
}

#[tokio::test]
async fn a_600_page_adapter_takes_a_300_page_pdf_the_default_refuses() {
    let long = DocumentLimits {
        max_request_bytes: MESSAGES_DOCUMENT_LIMITS.max_request_bytes,
        max_pages: 600,
    };
    let provider = ReferenceProvider::new().with_document_limits(long);
    assert_eq!(provider.capabilities().base64_documents, Some(long));
    assert_eq!(
        ReferenceProvider::new().capabilities().base64_documents,
        Some(MESSAGES_DOCUMENT_LIMITS),
        "the default stays 128 MB and 100 pages"
    );
    assert_eq!(MESSAGES_DOCUMENT_LIMITS.max_request_bytes, 128_000_000);
    assert_eq!(MESSAGES_DOCUMENT_LIMITS.max_pages, 100);

    let req = request(300);
    let double = Double::start().await;
    let default = with(&double, ReferenceProvider::new());
    match default.check(&req) {
        Err(InferenceError::DocumentTooManyPages { pages, limit, .. }) => {
            assert_eq!((pages, limit), (300, 100))
        }
        other => panic!("the default refuses 300 pages: {other:?}"),
    }
    let c = with(&double, provider);
    c.check(&req).unwrap();
    c.call(req).await.unwrap();
    assert_eq!(double.count(), 1, "only the 600-page client sent");
    double.stop();
}

#[cfg(feature = "bought-adapter")]
#[test]
fn the_bought_adapter_reports_its_configured_limits() {
    use melt_inference::bought::RigProvider;
    let long = DocumentLimits {
        max_request_bytes: MESSAGES_DOCUMENT_LIMITS.max_request_bytes,
        max_pages: 600,
    };
    assert_eq!(
        RigProvider::anthropic("model-a")
            .capabilities()
            .base64_documents,
        Some(MESSAGES_DOCUMENT_LIMITS)
    );
    assert_eq!(
        RigProvider::anthropic("model-long")
            .with_document_limits(long)
            .capabilities()
            .base64_documents,
        Some(long)
    );
}

#[tokio::test]
async fn a_batch_with_one_bad_item_fails_naming_that_item() {
    let double = Double::start().await;
    let c = with(&double, ReferenceProvider::new());
    let items = vec![
        ("first".to_string(), request(1)),
        ("too-long".to_string(), request(101)),
        ("third".to_string(), request(1)),
    ];
    let err = c.submit_batch(items).await.unwrap_err();
    assert_eq!(err.kind(), "inference.document_too_many_pages");
    let text = err.to_string();
    match &err {
        InferenceError::BatchItem {
            index,
            custom_id,
            error,
        } => {
            assert_eq!((*index, custom_id.as_str()), (1, "too-long"));
            assert!(
                matches!(
                    **error,
                    InferenceError::DocumentTooManyPages {
                        pages: 101,
                        limit: 100,
                        ..
                    }
                ),
                "{error:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(
        text.contains("item 1") && text.contains("too-long"),
        "{text}"
    );
    assert_eq!(double.count(), 0, "nothing reached the double");
    assert_eq!(c.ledger().reserved_micros, 0, "nothing was reserved");
    double.stop();
}
