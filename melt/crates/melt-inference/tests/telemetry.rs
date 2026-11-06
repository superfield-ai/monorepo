//! Each call emits exactly one span row, and `anomaly::conventions::check_span` finds nothing wrong with it. A batch
//! submit, a batch settle and a citations call each emit one row too, with the reserved and settled micro-units as
//! numeric attributes and no document or quote text in any attribute.

mod common;

use anomaly::conventions::{check_log, check_span, report};
use anomaly::model::SpanRow;
use common::{client, Captured, Double, Reply, BIG_CAP};
use melt_inference::{Document, InferenceRequest};
use serde_json::json;

const DOC: &str = "Telemetry-document-text-that-must-not-appear";

fn conforming(captured: &Captured) -> Vec<SpanRow> {
    let rows = captured.spans();
    for r in &rows {
        let problems = check_span(r);
        assert!(problems.is_empty(), "{}: {}", r.name, report(&problems));
        r.validate().unwrap();
        let attrs = serde_json::to_string(&r.attributes).unwrap();
        assert!(
            !attrs.contains(DOC),
            "{} carries document text: {attrs}",
            r.name
        );
    }
    for l in captured.logs() {
        let problems = check_log(&l);
        assert!(problems.is_empty(), "log: {}", report(&problems));
        l.validate().unwrap();
    }
    rows
}

fn named<'a>(rows: &'a [SpanRow], name: &str) -> Vec<&'a SpanRow> {
    rows.iter().filter(|r| r.name == name).collect()
}

#[tokio::test]
async fn each_call_emits_one_conforming_span_and_the_request_joins_its_trace() {
    let double = Double::start().await;
    let (c, captured) = client(&double, BIG_CAP);
    c.call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap();
    c.call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap();
    let rows = conforming(&captured);
    assert_eq!(rows.len(), 2, "one span per call");
    let r = &rows[0];
    assert_eq!(r.name, "melt.inference.call");
    assert_eq!(r.status_code, 1);
    assert_eq!(r.attributes["gen_ai.request.model"], "model-a");
    assert_eq!(r.attributes["gen_ai.usage.input_tokens"], 10);
    assert_eq!(r.attributes["gen_ai.usage.output_tokens"], 5);
    assert!(r.attributes["superfield.inference.reserved_micros"].is_u64());
    assert_eq!(r.attributes["superfield.inference.settled_micros"], 105);
    // melt-http sent the request as a child of this span, in the same trace.
    let tp = double.requests()[0]
        .header("traceparent")
        .unwrap()
        .to_string();
    assert!(
        tp.starts_with(&format!("00-{}-", r.trace_id)),
        "{tp} vs {}",
        r.trace_id
    );
    double.stop();
}

#[tokio::test]
async fn a_failed_call_emits_one_failing_span_that_still_conforms() {
    let double = Double::start().await;
    let (c, captured) = client(&double, 1);
    c.call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap_err();
    let rows = conforming(&captured);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status_code, 2);
    assert_eq!(
        rows[0].attributes["exception.type"],
        "inference.cap_refused"
    );
    assert_eq!(captured.logs().len(), 1);
    double.stop();
}

#[tokio::test]
async fn batch_submit_batch_settle_and_a_citations_call_each_emit_one_row() {
    let double = Double::start().await;
    double.push(Reply::json(
        200,
        json!({
            "id": "m", "type": "message", "role": "assistant", "model": "model-a",
            "content": [{"type": "text", "text": "Yes.", "citations": [{
                "type": "char_location", "cited_text": DOC, "document_index": 0,
                "start_char_index": 0, "end_char_index": 10
            }]}],
            "stop_reason": "end_turn", "usage": {"input_tokens": 4, "output_tokens": 2}
        }),
    ));
    let (c, captured) = client(&double, BIG_CAP);
    c.call(
        InferenceRequest::new("model-a", "Cite.", 20)
            .document(Document::new(DOC))
            .citations(),
    )
    .await
    .unwrap();
    let items = vec![
        (
            "x".to_string(),
            InferenceRequest::new("model-a", "a", 20).document(Document::new(DOC)),
        ),
        ("y".to_string(), InferenceRequest::new("model-a", "b", 20)),
    ];
    let handle = c.submit_batch(items).await.unwrap();
    let reserved = handle.reserved_micros();
    let results = c.fetch_batch(handle).await.unwrap();
    let rows = conforming(&captured);

    let citations = named(&rows, "melt.inference.call");
    assert_eq!(citations.len(), 1);
    assert_eq!(
        citations[0].attributes["superfield.inference.mode"],
        "citations"
    );

    let submits = named(&rows, "melt.inference.batch.submit");
    assert_eq!(submits.len(), 1);
    assert_eq!(
        submits[0].attributes["superfield.inference.reserved_micros"].as_u64(),
        Some(reserved)
    );
    assert_eq!(submits[0].attributes["superfield.inference.items"], 2);

    let settles = named(&rows, "melt.inference.batch.settle");
    assert_eq!(settles.len(), 1);
    assert_eq!(
        settles[0].attributes["superfield.inference.settled_micros"].as_u64(),
        Some(results.settled_micros)
    );
    assert_eq!(
        settles[0].attributes["superfield.inference.reserved_micros"].as_u64(),
        Some(reserved)
    );
    assert!(settles[0].attributes["superfield.inference.released_micros"].is_u64());
    double.stop();
}

/// The sink scrubs every row (`anomaly::scrub::scrub_row`). The token counts on the call span survive it, because they
/// sit under the GenAI keys the scrubber exempts for integers only (melt/docs/design/telemetry.md, "Token counts").
#[tokio::test]
async fn the_call_span_keeps_its_token_counts_through_the_sink_scrubber() {
    use anomaly::model::Row;
    use anomaly::scrub::scrub_row;
    use melt_inference::span::{INPUT_TOKENS, OUTPUT_TOKENS};
    let double = Double::start().await;
    let (c, captured) = client(&double, BIG_CAP);
    c.call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap();
    let rows = conforming(&captured);
    let Row::Span(scrubbed) = scrub_row(&Row::Span(rows[0].clone())) else {
        panic!("a span stays a span");
    };
    assert_eq!(scrubbed.attributes[INPUT_TOKENS], 10);
    assert_eq!(scrubbed.attributes[OUTPUT_TOKENS], 5);
    double.stop();
}
