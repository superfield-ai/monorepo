//! The exact path, headers and body bytes the client sends for a single call, a document block and a structured
//! output request, as the double recorded them.

mod common;

use common::{client, Double, BIG_CAP, SENTINEL_KEY};
use melt_inference::{Document, InferenceRequest};
use serde_json::json;

/// The headers every call carries: the fixed ones exactly, the per-call trace ones by shape.
fn assert_headers(r: &common::Recorded, body_len: usize) {
    let mut names: Vec<&str> = r.headers.iter().map(|(k, _)| k.as_str()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "authorization",
            "content-length",
            "content-type",
            "host",
            "traceparent",
            "x-request-id"
        ]
    );
    assert_eq!(
        r.header("authorization"),
        Some(format!("Bearer {SENTINEL_KEY}").as_str())
    );
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(
        r.header("content-length"),
        Some(body_len.to_string().as_str())
    );
    let tp = r.header("traceparent").unwrap();
    let parts: Vec<&str> = tp.split('-').collect();
    assert_eq!(parts.len(), 4, "{tp}");
    assert_eq!(
        (parts[0], parts[1].len(), parts[2].len(), parts[3]),
        ("00", 32, 16, "01")
    );
    assert!(r.header("x-request-id").unwrap().starts_with("inference-"));
}

#[tokio::test]
async fn a_single_call_sends_these_bytes() {
    let double = Double::start().await;
    let (c, _) = client(&double, BIG_CAP);
    let out = c
        .call(InferenceRequest::new("model-a", "Say ok.", 64).system("Be brief."))
        .await
        .unwrap();
    assert_eq!(out.text, "ok");
    let reqs = double.requests();
    assert_eq!(reqs.len(), 1);
    let r = &reqs[0];
    assert_eq!(
        (r.method.as_str(), r.path.as_str()),
        ("POST", "/v1/messages")
    );
    let expected = r#"{"model":"model-a","max_tokens":64,"system":"Be brief.","messages":[{"role":"user","content":[{"type":"text","text":"Say ok."}]}]}"#;
    assert_eq!(String::from_utf8(r.body.clone()).unwrap(), expected);
    assert_headers(r, expected.len());
    double.stop();
}

#[tokio::test]
async fn a_document_block_is_a_typed_part_before_the_prompt() {
    let double = Double::start().await;
    let (c, _) = client(&double, BIG_CAP);
    c.call(
        InferenceRequest::new("model-a", "Summarize.", 128)
            .document(Document::titled("Lease", "The tenant pays rent monthly."))
            .document(Document::new("Second doc.")),
    )
    .await
    .unwrap();
    let r = &double.requests()[0];
    assert_eq!(r.path, "/v1/messages");
    let expected = concat!(
        r#"{"model":"model-a","max_tokens":128,"messages":[{"role":"user","content":["#,
        r#"{"type":"document","source":{"type":"text","media_type":"text/plain","data":"The tenant pays rent monthly."},"title":"Lease"},"#,
        r#"{"type":"document","source":{"type":"text","media_type":"text/plain","data":"Second doc."}},"#,
        r#"{"type":"text","text":"Summarize."}]}]}"#
    );
    assert_eq!(String::from_utf8(r.body.clone()).unwrap(), expected);
    assert_headers(r, expected.len());
    double.stop();
}

#[tokio::test]
async fn a_structured_request_sends_the_schema_and_decodes_the_output() {
    let double = Double::start().await;
    double.push(common::Reply::json(
        200,
        common::message(r#"{"risk":"low"}"#, 20, 7),
    ));
    let (c, _) = client(&double, BIG_CAP);
    let schema = json!({"type": "object"});
    let out = c
        .call(InferenceRequest::new("model-a", "Rate it.", 32).structured(schema))
        .await
        .unwrap();
    assert_eq!(out.structured, Some(json!({"risk": "low"})));
    let r = &double.requests()[0];
    assert_eq!(r.path, "/v1/messages");
    let expected = r#"{"model":"model-a","max_tokens":32,"messages":[{"role":"user","content":[{"type":"text","text":"Rate it."}]}],"output_config":{"format":{"type":"json_schema","schema":{"type":"object"}}}}"#;
    assert_eq!(String::from_utf8(r.body.clone()).unwrap(), expected);
    assert_headers(r, expected.len());
    double.stop();
}

#[tokio::test]
async fn an_image_and_a_container_upload_are_typed_parts_with_the_tool_once() {
    let double = Double::start().await;
    let (c, _) = client(&double, BIG_CAP);
    let file = c
        .upload_file("report.docx", "application/x-test", b"PK")
        .await
        .unwrap();
    c.call(
        InferenceRequest::new("model-a", "Compare.", 128)
            .document(Document::png(b"\x89PNG"))
            .document(Document::container_upload(&file)),
    )
    .await
    .unwrap();
    let r = &double.requests()[1];
    assert_eq!(r.path, "/v1/messages");
    let expected = concat!(
        r#"{"model":"model-a","max_tokens":128,"messages":[{"role":"user","content":["#,
        r#"{"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw=="}},"#,
        r#"{"type":"container_upload","file_id":"file_1"},"#,
        r#"{"type":"text","text":"Compare."}]}],"#,
        r#""tools":[{"type":"code_execution_20260521","name":"code_execution"}]}"#
    );
    assert_eq!(String::from_utf8(r.body.clone()).unwrap(), expected);
    assert_headers(r, expected.len());
    double.stop();
}
