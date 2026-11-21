//! Base64 documents: a PDF reaches the wire as a base64 document block with its media type, and a request the
//! provider cannot take is refused by name before anything is reserved or sent: a provider with no base64
//! documents, a request over the size limit, and documents over the page limit.

mod common;

use common::{client, client_with, Double, BIG_CAP, SENTINEL_KEY};
use melt_inference::{
    ApiKey, Auth, Capabilities, Decoded, Document, DocumentLimits, InferenceError,
    InferenceRequest, Provider, ReferenceProvider, RequestSpec, StaticKey, WireRequest,
};
use serde_json::json;

/// A two-page PDF, small enough to read in a test.
const PDF: &[u8] = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n";

fn b64() -> String {
    melt_inference::document::encode_base64(PDF)
}

#[tokio::test]
async fn a_pdf_is_sent_as_a_base64_document_block() {
    let double = Double::start().await;
    let (c, _) = client(&double, BIG_CAP);
    c.call(
        InferenceRequest::new("model-a", "Summarize.", 64)
            .document(Document::pdf(PDF).with_title("Report")),
    )
    .await
    .unwrap();
    let r = &double.requests()[0];
    let expected = format!(
        concat!(
            r#"{{"model":"model-a","max_tokens":64,"messages":[{{"role":"user","content":["#,
            r#"{{"type":"document","source":{{"type":"base64","media_type":"application/pdf","data":"{}"}},"title":"Report"}},"#,
            r#"{{"type":"text","text":"Summarize."}}]}}]}}"#
        ),
        b64()
    );
    assert_eq!(String::from_utf8(r.body.clone()).unwrap(), expected);
    double.stop();
}

#[tokio::test]
async fn a_spec_names_a_pdf_by_media_type_and_data() {
    let spec: RequestSpec = serde_json::from_value(json!({
        "model": "model-a",
        "prompt": "Summarize.",
        "max_output_tokens": 64,
        "documents": [
            {"media_type": "application/pdf", "data": b64()},
            {"title": "Note", "text": "Plain."}
        ]
    }))
    .unwrap();
    let req = spec.clone().build().unwrap();
    assert_eq!(req.documents[0], Document::pdf(PDF));
    assert_eq!(req.documents[1], Document::titled("Note", "Plain."));
    let back: RequestSpec = serde_json::from_value(serde_json::to_value(&spec).unwrap()).unwrap();
    assert_eq!(back, spec);
    let both = serde_json::from_value::<Document>(
        json!({"text": "x", "media_type": "application/pdf", "data": "eA=="}),
    );
    assert!(both.is_err());
    let unknown =
        serde_json::from_value::<Document>(json!({"media_type": "image/jpeg", "data": "eA=="}));
    assert!(unknown.is_err());
}

/// The reference adapter with other capabilities.
struct Limited {
    name: &'static str,
    documents: Option<DocumentLimits>,
}

impl Provider for Limited {
    fn name(&self) -> &'static str {
        self.name
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            base64_documents: self.documents,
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

async fn refused(provider: Limited, req: InferenceRequest) -> InferenceError {
    let double = Double::start().await;
    let (c, _) = client_with(
        &double,
        provider,
        StaticKey(ApiKey::new(SENTINEL_KEY)),
        BIG_CAP,
    );
    let err = c.call(req.clone()).await.unwrap_err();
    let Err(batch) = c.submit_batch(vec![("a".into(), req)]).await else {
        panic!("the batch is refused too");
    };
    assert_eq!(batch.kind(), err.kind());
    assert_eq!(double.count(), 0, "nothing reached the double");
    assert_eq!(c.ledger().reserved_micros, 0, "nothing was reserved");
    double.stop();
    err
}

fn pdf_request() -> InferenceRequest {
    InferenceRequest::new("model-a", "Summarize.", 64).document(Document::pdf(PDF))
}

#[tokio::test]
async fn an_adapter_without_base64_documents_refuses_one_by_name() {
    let err = refused(
        Limited {
            name: "text-only",
            documents: None,
        },
        pdf_request(),
    )
    .await;
    match &err {
        InferenceError::UnsupportedDocument {
            provider,
            media_type,
        } => assert_eq!((*provider, *media_type), ("text-only", "application/pdf")),
        other => panic!("{other:?}"),
    }
    assert_eq!(err.kind(), "inference.unsupported_document");
    assert!(err.to_string().contains("text-only"), "{err}");
}

#[tokio::test]
async fn an_over_size_document_is_refused_before_send() {
    let limit = b64().len() as u64;
    let err = refused(
        Limited {
            name: "small",
            documents: Some(DocumentLimits {
                max_request_bytes: limit,
                max_pages: 100,
            }),
        },
        pdf_request(),
    )
    .await;
    match err {
        InferenceError::DocumentTooLarge {
            provider,
            bytes,
            limit: l,
        } => {
            assert_eq!(provider, "small");
            assert_eq!(l, limit);
            assert_eq!(bytes, limit + "Summarize.".len() as u64);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn documents_over_the_page_limit_are_refused_before_send() {
    let err = refused(
        Limited {
            name: "few-pages",
            documents: Some(DocumentLimits {
                max_request_bytes: 1_000_000,
                max_pages: 3,
            }),
        },
        pdf_request().document(Document::pdf(PDF)),
    )
    .await;
    match err {
        InferenceError::DocumentTooManyPages {
            provider,
            pages,
            limit,
        } => assert_eq!((provider, pages, limit), ("few-pages", 4, 3)),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn bad_base64_is_refused_before_send() {
    let err = refused(
        Limited {
            name: "reference",
            documents: Some(melt_inference::MESSAGES_DOCUMENT_LIMITS),
        },
        InferenceRequest::new("model-a", "Summarize.", 64)
            .document(Document::pdf_base64("not base64!")),
    )
    .await;
    assert_eq!(err.kind(), "inference.invalid_request");
}

#[cfg(feature = "bought-adapter")]
#[test]
fn the_bought_adapter_encodes_a_pdf_as_a_base64_document_block() {
    let p = melt_inference::bought::RigProvider::anthropic("model-a");
    assert!(p.capabilities().base64_documents.is_some());
    let wire = p.encode_call(&pdf_request()).unwrap();
    let body: serde_json::Value = serde_json::from_slice(&wire.body).unwrap();
    assert_eq!(
        body["messages"][0]["content"][0],
        json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": b64()}})
    );
}
