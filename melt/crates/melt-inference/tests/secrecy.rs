//! A sentinel API key never appears in `Debug`, `Display`, an error, a span attribute or a captured log, on the
//! success, 4xx, 5xx and timeout paths. A sentinel document text never appears in them either, on the citations,
//! grounded-structured and batch-submit paths. The key does reach the double, in the one header that carries it.

mod common;

use std::time::Duration;

use common::{client, config, Captured, Double, Reply, BIG_CAP, SENTINEL_KEY};
use melt_inference::{
    ApiKey, Document, InferenceClient, InferenceRequest, JsonPointer, ReferenceProvider,
    RetryPolicy, StaticKey,
};
use serde_json::json;

const DOC_SENTINEL: &str = "DOC-SENTINEL-confidential-clause-91";

fn assert_clean(what: &str, text: &str) {
    assert!(!text.contains(SENTINEL_KEY), "{what} leaks the key: {text}");
    assert!(
        !text.contains("SENTINEL-7f3a9c"),
        "{what} leaks part of the key: {text}"
    );
    assert!(
        !text.contains(DOC_SENTINEL),
        "{what} leaks document text: {text}"
    );
}

fn assert_all_clean(c: &InferenceClient, captured: &Captured) {
    assert_clean("client Debug", &format!("{c:?}"));
    assert_clean("spans and logs", &captured.text());
    for s in captured.spans() {
        assert_clean("span row Debug", &format!("{s:?}"));
    }
    for l in captured.logs() {
        assert_clean("log row Debug", &format!("{l:?}"));
    }
}

fn req() -> InferenceRequest {
    InferenceRequest::new("model-a", "q", 10)
}

#[tokio::test]
async fn the_key_stays_out_of_every_output_on_success_4xx_and_5xx() {
    let double = Double::start().await;
    let (c, captured) = client(&double, BIG_CAP);
    let ok = c.call(req()).await;
    let ok_debug = format!("{ok:?}");
    double.push(Reply::json(
        401,
        json!({"type": "error", "echo": SENTINEL_KEY}),
    ));
    let e4 = c.call(req()).await.unwrap_err();
    for _ in 0..3 {
        double.push(Reply::raw(500, SENTINEL_KEY));
    }
    let e5 = c.call(req()).await.unwrap_err();
    assert!(ok_debug.contains("Ok"), "{ok_debug}");
    assert!(matches!(
        e4,
        melt_inference::InferenceError::Rejected { status: 401 }
    ));
    assert!(matches!(e5, melt_inference::InferenceError::Server { .. }));
    for e in [&e4, &e5] {
        assert_clean("error Display", &e.to_string());
        assert_clean("error Debug", &format!("{e:?}"));
    }
    assert_clean("success Debug", &ok_debug);
    assert_all_clean(&c, &captured);
    assert_eq!(captured.logs().len(), 2, "one ERROR log per failed call");
    // The key travelled, once per request, in the authorization header only.
    for r in double.requests() {
        assert_eq!(
            r.header("authorization"),
            Some(format!("Bearer {SENTINEL_KEY}").as_str())
        );
        assert!(!String::from_utf8_lossy(&r.body).contains(SENTINEL_KEY));
    }
    assert_clean("ApiKey Debug", &format!("{:?}", ApiKey::new(SENTINEL_KEY)));
    assert_clean("ApiKey Display", &ApiKey::new(SENTINEL_KEY).to_string());
    double.stop();
}

#[tokio::test]
async fn the_key_stays_out_on_the_timeout_path() {
    let double = Double::start().await;
    for _ in 0..2 {
        double.push(
            Reply::json(200, common::message("late", 1, 1)).delayed(Duration::from_millis(300)),
        );
    }
    let (mut cfg, captured) = config(&double, BIG_CAP);
    cfg.retry = RetryPolicy {
        max_attempts: 2,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
    };
    let http = melt_http::Client::builder()
        .timeout(Duration::from_millis(80))
        .build();
    let c = InferenceClient::new(
        http,
        ReferenceProvider::new(),
        StaticKey(ApiKey::new(SENTINEL_KEY)),
        cfg,
    );
    let e = c.call(req()).await.unwrap_err();
    assert!(
        matches!(e, melt_inference::InferenceError::Timeout { .. }),
        "{e}"
    );
    assert_clean("error Display", &e.to_string());
    assert_clean("error Debug", &format!("{e:?}"));
    assert_all_clean(&c, &captured);
    double.stop();
}

#[tokio::test]
async fn document_text_stays_out_on_the_citations_grounded_and_batch_paths() {
    let double = Double::start().await;
    let source = format!("Clause one. {DOC_SENTINEL}. Clause three.");
    // Citations: the provider cites the sentinel text.
    double.push(Reply::json(
        200,
        json!({
            "id": "m", "type": "message", "role": "assistant", "model": "model-a",
            "content": [{"type": "text", "text": "It says so.", "citations": [{
                "type": "char_location", "cited_text": DOC_SENTINEL, "document_index": 0,
                "start_char_index": 12, "end_char_index": 47
            }]}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 9, "output_tokens": 3}
        }),
    ));
    // Grounded structured: one real quote and one invented one, both near the sentinel.
    let structured = json!({"quotes": [DOC_SENTINEL, format!("{DOC_SENTINEL} invented")]});
    double.push(Reply::json(
        200,
        common::message(&structured.to_string(), 9, 3),
    ));
    let (c, captured) = client(&double, BIG_CAP);

    let cited = c
        .call(
            InferenceRequest::new("model-a", "Cite it.", 50)
                .document(Document::new(source.clone()))
                .citations(),
        )
        .await
        .unwrap();
    assert_eq!(cited.citations[0].cited_text, DOC_SENTINEL);
    assert_clean("citations Debug", &format!("{cited:?}"));

    let grounded = c
        .structured_grounded(
            InferenceRequest::new("model-a", "Quote it.", 50)
                .document(Document::new(source.clone()))
                .structured(json!({"type": "object"}))
                .quote_paths(vec![JsonPointer::new("/quotes").unwrap()]),
            &source,
        )
        .await
        .unwrap();
    assert!(!grounded.report.all_grounded());
    assert_clean("grounding report Debug", &format!("{:?}", grounded.report));
    assert_clean("completion Debug", &format!("{:?}", grounded.completion));

    let request =
        InferenceRequest::new("model-a", "Batch it.", 50).document(Document::new(source.clone()));
    assert_clean("request Debug", &format!("{request:?}"));
    let handle = c.submit_batch(vec![("a".into(), request)]).await.unwrap();
    assert_clean("handle Debug", &format!("{handle:?}"));
    assert_clean("handle record", &serde_json::to_string(&handle).unwrap());

    // A refused batch carries no document text in its error either.
    let (small, small_captured) = client(&double, 1);
    let refused = small
        .submit_batch(vec![(
            "b".into(),
            InferenceRequest::new("model-a", DOC_SENTINEL, 50)
                .document(Document::new(source.clone())),
        )])
        .await
        .unwrap_err();
    assert_clean("refusal Display", &refused.to_string());
    assert_clean("refusal Debug", &format!("{refused:?}"));
    assert_all_clean(&small, &small_captured);

    assert_all_clean(&c, &captured);
    double.stop();
}
