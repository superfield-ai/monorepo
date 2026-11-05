//! The Provider conformance suite. It is generic over `Provider`: it always runs for the reference adapter, and for
//! the bought rig-core adapter when the `bought-adapter` feature is on. It checks what the wire means, not its
//! exact bytes (those are pinned for the reference adapter in `request_shape.rs` and `citations.rs`), so a bought
//! codec's own key order and field set do not break it.

mod common;

use common::{client_with, Double, Reply, BIG_CAP, SENTINEL_KEY};
use melt_inference::{
    ApiKey, Auth, Document, InferenceError, InferenceRequest, Provider, ReferenceProvider,
    RequestMode, RequestSpec, StaticKey,
};
use serde_json::{json, Value};

const DOC: &str = "Clause 4: rent is due on the first of each month.";

fn key() -> StaticKey {
    StaticKey(ApiKey::new(SENTINEL_KEY))
}

fn assert_key_header(auth: Auth, r: &common::Recorded) {
    match auth {
        Auth::Bearer => assert_eq!(
            r.header("authorization"),
            Some(format!("Bearer {SENTINEL_KEY}").as_str())
        ),
        Auth::Header(name) => {
            assert_eq!(r.header(name), Some(SENTINEL_KEY));
            assert_eq!(r.header("authorization"), None);
        }
    }
    assert!(!String::from_utf8_lossy(&r.body).contains(SENTINEL_KEY));
}

/// Every content part of the first user message, whether the codec wrote a string or an array.
fn parts(body: &Value) -> Vec<Value> {
    let msgs = body["messages"].as_array().expect("messages");
    let user = msgs
        .iter()
        .find(|m| m["role"] == "user")
        .expect("a user message");
    match &user["content"] {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(a) => a.clone(),
        other => panic!("content is {other}"),
    }
}

async fn run_suite<P: Provider + Clone>(provider: P) {
    let auth = provider.auth();
    let caps = provider.capabilities();

    // A text call round-trips: path, key header, prompt, decoded text and usage.
    let double = Double::start().await;
    let (c, _) = client_with(&double, provider.clone(), key(), BIG_CAP);
    let out = c
        .call(InferenceRequest::new("model-a", "Say ok.", 64))
        .await
        .unwrap();
    assert_eq!(out.text, "ok");
    assert_eq!((out.usage.input_tokens, out.usage.output_tokens), (10, 5));
    assert_eq!(out.cost_micros, 105);
    let r = &double.requests()[0];
    assert_eq!(
        (r.method.as_str(), r.path.as_str()),
        ("POST", "/v1/messages")
    );
    assert_key_header(auth, r);
    let body = r.json();
    assert_eq!(body["model"], "model-a");
    assert_eq!(body["max_tokens"], 64);
    assert!(parts(&body).iter().any(|p| p["text"] == "Say ok."));

    // A document block is a typed document part carrying the text.
    c.call(InferenceRequest::new("model-a", "Summarize.", 64).document(Document::new(DOC)))
        .await
        .unwrap();
    let body = double.requests()[1].json();
    let doc = parts(&body)
        .into_iter()
        .find(|p| p["type"] == "document")
        .expect("a document part");
    assert_eq!(doc["source"]["data"], DOC);
    assert_eq!(doc["source"]["type"], "text");

    // A structured request carries the schema and decodes the output.
    assert!(caps.structured);
    double.push(Reply::json(
        200,
        common::message(r#"{"due":"first"}"#, 8, 4),
    ));
    let out = c
        .call(
            InferenceRequest::new("model-a", "When?", 64).mode(RequestMode::Structured(json!({
                "type": "object",
                "properties": {"due": {"type": "string"}},
                "required": ["due"]
            }))),
        )
        .await
        .unwrap();
    assert_eq!(out.structured, Some(json!({"due": "first"})));
    let body = double.requests()[2].json();
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    assert_eq!(body["output_config"]["format"]["schema"]["type"], "object");

    // Citations: decoded when declared, UnsupportedMode with nothing sent when not.
    let before = double.count();
    double.push(Reply::json(
        200,
        json!({
            "id": "m", "type": "message", "role": "assistant", "model": "model-a",
            "content": [{"type": "text", "text": "Due on the first.", "citations": [{
                "type": "char_location", "cited_text": "rent is due on the first",
                "document_index": 0, "start_char_index": 10, "end_char_index": 34
            }]}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 9, "output_tokens": 4}
        }),
    ));
    let cited = c
        .call(
            InferenceRequest::new("model-a", "Cite.", 64)
                .document(Document::new(DOC))
                .citations(),
        )
        .await;
    if caps.citations {
        let cited = cited.unwrap();
        assert_eq!(cited.citations.len(), 1);
        assert_eq!(cited.citations[0].cited_text, "rent is due on the first");
    } else {
        assert!(
            matches!(
                cited,
                Err(InferenceError::UnsupportedMode {
                    mode: "citations",
                    ..
                })
            ),
            "{cited:?}"
        );
        assert_eq!(double.count(), before);
        double.with(|s| s.calls.clear());
    }

    // Citations with a structured output are refused before anything is sent.
    let before = double.count();
    let ledger = c.ledger();
    let err = c
        .call_spec(RequestSpec {
            model: "model-a".into(),
            documents: vec![Document::new(DOC)],
            prompt: "Both.".into(),
            citations: true,
            output_schema: Some(json!({"type": "object"})),
            max_output_tokens: 10,
            ..RequestSpec::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, InferenceError::CitationsWithStructuredOutput),
        "{err}"
    );
    assert_eq!(double.count(), before);
    assert_eq!(c.ledger(), ledger);

    // A batch round-trips through the default Message Batches methods.
    assert!(caps.batches);
    let handle = c
        .submit_batch(vec![
            ("a".into(), InferenceRequest::new("model-a", "A?", 32)),
            ("b".into(), InferenceRequest::new("model-a", "B?", 32)),
        ])
        .await
        .unwrap();
    let submit = double.requests().last().unwrap().clone();
    assert_eq!(submit.path, "/v1/messages/batches");
    assert_key_header(auth, &submit);
    assert_eq!(submit.json()["requests"][1]["params"]["model"], "model-a");
    c.wait_batch(&handle).await.unwrap();
    let results = c.fetch_batch(handle).await.unwrap();
    let texts: Vec<String> = results
        .items
        .iter()
        .map(|i| i.outcome.as_ref().unwrap().text.clone())
        .collect();
    assert_eq!(texts, ["answer a", "answer b"]);
    assert_eq!(c.ledger().reserved_micros, 0);

    // The cap refuses before the provider encodes anything onto the wire.
    let before = double.count();
    let (small, _) = client_with(&double, provider.clone(), key(), 1);
    assert!(matches!(
        small.call(InferenceRequest::new("model-a", "q", 10)).await,
        Err(InferenceError::CapRefused(_))
    ));
    assert_eq!(double.count(), before);
    double.stop();
}

#[tokio::test]
async fn the_reference_adapter_conforms() {
    run_suite(ReferenceProvider::new()).await;
}

#[cfg(feature = "bought-adapter")]
#[tokio::test]
async fn the_bought_rig_adapter_conforms() {
    run_suite(melt_inference::bought::RigProvider::anthropic("model-a")).await;
}
