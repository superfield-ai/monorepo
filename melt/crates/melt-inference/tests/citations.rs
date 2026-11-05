//! Citations are their own request mode. The exact citations request body, the decoded `Citation` list, the
//! refusal of citations with a structured output before any traffic, reservation or credential load, and
//! `UnsupportedMode` for a provider that does not declare citations.
//!
//! Defeat run: delete the `if self.citations && self.output_schema.is_some()` check in `RequestSpec::build`
//! (`src/request.rs`). `citations_with_structured_output_is_refused_before_anything_happens` then fails, because
//! the request is built in citations mode and reaches the double.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use common::{client, client_with, Double, Reply, BIG_CAP, SENTINEL_KEY};
use melt_inference::{
    ApiKey, Auth, Capabilities, Citation, CitationLocation, CredentialError, CredentialSource,
    Decoded, Document, InferenceError, InferenceRequest, Provider, ReferenceProvider, RequestSpec,
    WireRequest,
};
use serde_json::json;

const SOURCE: &str = "Rent is due on the first. Late fees apply after five days.";

#[tokio::test]
async fn a_citations_request_sends_these_bytes_and_decodes_typed_citations() {
    let double = Double::start().await;
    double.push(Reply::json(
        200,
        json!({
            "id": "msg_c", "type": "message", "role": "assistant", "model": "model-a",
            "content": [
                {"type": "text", "text": "Rent is due monthly", "citations": [{
                    "type": "char_location", "cited_text": "Rent is due on the first.",
                    "document_index": 0, "document_title": "Lease",
                    "start_char_index": 0, "end_char_index": 25
                }]},
                {"type": "text", "text": " and late fees follow.", "citations": [{
                    "type": "page_location", "cited_text": "Late fees apply after five days.",
                    "document_index": 1, "start_page_number": 2, "end_page_number": 3
                }]}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 50, "output_tokens": 12}
        }),
    ));
    let (c, _) = client(&double, BIG_CAP);
    let out = c
        .call(
            InferenceRequest::new("model-a", "When is rent due?", 100)
                .document(Document::titled("Lease", SOURCE))
                .document(Document::new("Annex."))
                .citations(),
        )
        .await
        .unwrap();
    assert_eq!(out.text, "Rent is due monthly and late fees follow.");
    assert_eq!(
        out.citations,
        vec![
            Citation {
                document_index: 0,
                cited_text: "Rent is due on the first.".into(),
                location: CitationLocation::Chars { start: 0, end: 25 },
            },
            Citation {
                document_index: 1,
                cited_text: "Late fees apply after five days.".into(),
                location: CitationLocation::Pages { start: 2, end: 3 },
            },
        ]
    );
    let r = &double.requests()[0];
    assert_eq!(r.path, "/v1/messages");
    let expected = concat!(
        r#"{"model":"model-a","max_tokens":100,"messages":[{"role":"user","content":["#,
        r#"{"type":"document","source":{"type":"text","media_type":"text/plain","data":"Rent is due on the first. Late fees apply after five days."},"title":"Lease","citations":{"enabled":true}},"#,
        r#"{"type":"document","source":{"type":"text","media_type":"text/plain","data":"Annex."},"citations":{"enabled":true}},"#,
        r#"{"type":"text","text":"When is rent due?"}]}]}"#
    );
    assert_eq!(String::from_utf8(r.body.clone()).unwrap(), expected);
    double.stop();
}

/// A key source that counts how often it is asked.
struct Counting(Arc<AtomicUsize>);

impl CredentialSource for Counting {
    fn load(&self) -> Result<ApiKey, CredentialError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ApiKey::new(SENTINEL_KEY))
    }
}

fn conflicting() -> RequestSpec {
    RequestSpec {
        model: "model-a".into(),
        documents: vec![Document::new(SOURCE)],
        prompt: "Both, please.".into(),
        citations: true,
        output_schema: Some(json!({"type": "object"})),
        max_output_tokens: 100,
        ..RequestSpec::default()
    }
}

#[tokio::test]
async fn citations_with_structured_output_is_refused_before_anything_happens() {
    let double = Double::start().await;
    let loads = Arc::new(AtomicUsize::new(0));
    let (c, captured) = client_with(
        &double,
        ReferenceProvider::new(),
        Counting(loads.clone()),
        BIG_CAP,
    );
    let before = c.ledger();
    let err = c.call_spec(conflicting()).await.unwrap_err();
    assert!(
        matches!(err, InferenceError::CitationsWithStructuredOutput),
        "{err}"
    );
    let text = err.to_string();
    assert!(
        text.contains("citations") && text.contains("structured output"),
        "{text}"
    );
    assert!(text.contains("two requests"), "{text}");
    assert_eq!(double.count(), 0, "a request reached the double");
    assert_eq!(c.ledger(), before, "the ledger changed");
    assert!(c.outstanding_reservations().is_empty());
    assert_eq!(loads.load(Ordering::SeqCst), 0, "the key was loaded");
    assert_eq!(
        captured.spans().len(),
        1,
        "the refusal still emits its one span"
    );

    // The same refusal for a deserialized request.
    let spec: RequestSpec = serde_json::from_value(json!({
        "model": "model-a", "prompt": "p", "max_output_tokens": 10,
        "citations": true, "output_schema": {"type": "object"}
    }))
    .unwrap();
    assert!(matches!(
        spec.build(),
        Err(InferenceError::CitationsWithStructuredOutput)
    ));
    // Either one alone is fine.
    let mut only_citations = conflicting();
    only_citations.output_schema = None;
    assert!(only_citations.build().is_ok());
    let mut only_structured = conflicting();
    only_structured.citations = false;
    assert!(only_structured.build().is_ok());
    double.stop();
}

/// The reference adapter without the citations capability.
struct NoCitations;

impl Provider for NoCitations {
    fn name(&self) -> &'static str {
        "no-citations"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            citations: false,
            ..ReferenceProvider::new().capabilities()
        }
    }
    fn auth(&self) -> Auth {
        ReferenceProvider::new().auth()
    }
    fn encode_call(&self, req: &InferenceRequest) -> Result<WireRequest, InferenceError> {
        ReferenceProvider::new().encode_call(req)
    }
    fn decode_call(&self, req: &InferenceRequest, body: &[u8]) -> Result<Decoded, InferenceError> {
        ReferenceProvider::new().decode_call(req, body)
    }
}

#[tokio::test]
async fn a_provider_without_citations_returns_unsupported_mode_not_the_conflict() {
    let double = Double::start().await;
    let loads = Arc::new(AtomicUsize::new(0));
    let (c, _) = client_with(&double, NoCitations, Counting(loads.clone()), BIG_CAP);
    let err = c
        .call(
            InferenceRequest::new("model-a", "Cite.", 10)
                .document(Document::new(SOURCE))
                .citations(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            InferenceError::UnsupportedMode {
                provider: "no-citations",
                mode: "citations"
            }
        ),
        "{err}"
    );
    assert_ne!(
        err.kind(),
        InferenceError::CitationsWithStructuredOutput.kind()
    );
    assert_eq!(double.count(), 0);
    assert_eq!(loads.load(Ordering::SeqCst), 0);
    double.stop();
}
