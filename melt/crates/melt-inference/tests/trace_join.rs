//! A caller's trace: with a parent (`ClientConfig::parent` or `InferenceClient::with_parent`), every span the client
//! emits is a child of the parent, in its trace, and every outgoing `traceparent` names that trace. With no parent,
//! each operation starts its own trace with no parent span, as before. Every batch span, submit, poll, cancel,
//! settle and adopt, names `gen_ai.request.model`.
//!
//! Defeat run for `a_call_with_a_parent_joins_the_parents_trace`: in `InferenceClient::open` (`src/client.rs`), pass
//! `None` to `OpenSpan::start` in place of `self.config.parent.as_ref()`. The span then starts its own trace, and the
//! test fails on the trace id.

mod common;

use anomaly::conventions::{check_span, report};
use anomaly::model::SpanRow;
use common::{client, config, http, Captured, Double};
use melt_inference::{
    parent_from_traceparent, BatchRecord, InferenceClient, InferenceRequest, ReferenceProvider,
    StaticKey,
};

const PARENT_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const PARENT_SPAN: &str = "00f067aa0ba902b7";

fn parent_tp() -> String {
    format!("00-{PARENT_TRACE}-{PARENT_SPAN}-01")
}

fn rows(captured: &Captured) -> Vec<SpanRow> {
    let rows = captured.spans();
    for r in &rows {
        let problems = check_span(r);
        assert!(problems.is_empty(), "{}: {}", r.name, report(&problems));
        r.validate().unwrap();
    }
    rows
}

fn assert_joined(r: &SpanRow) {
    assert_eq!(
        r.trace_id, PARENT_TRACE,
        "{} left the caller's trace",
        r.name
    );
    assert_eq!(
        r.parent_span_id.as_deref(),
        Some(PARENT_SPAN),
        "{} is not a child of the caller's span",
        r.name
    );
    assert_ne!(
        r.span_id, PARENT_SPAN,
        "{} reused the caller's span id",
        r.name
    );
}

fn assert_requests_joined(double: &Double) {
    let requests = double.requests();
    assert!(!requests.is_empty());
    for req in requests {
        let tp = req.header("traceparent").unwrap().to_string();
        assert!(
            tp.starts_with(&format!("00-{PARENT_TRACE}-")),
            "{} {} carried {tp}",
            req.method,
            req.path
        );
        assert!(tp.ends_with("-01"), "sampled flag lost: {tp}");
    }
}

#[tokio::test]
async fn a_call_with_a_parent_joins_the_parents_trace() {
    let double = Double::start().await;
    let (c, captured) = client(&double, common::BIG_CAP);
    let parent = parent_from_traceparent(&parent_tp()).expect("a valid traceparent");
    let traced = c.with_parent(parent);
    traced
        .call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap();
    let rows = rows(&captured);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "melt.inference.call");
    assert_joined(&rows[0]);
    // The outgoing request is a child of the inference span, in the caller's trace.
    assert_requests_joined(&double);
    // The traced view shares the ledger: its spend is the client's spend.
    assert_eq!(c.ledger().spent_micros, 105);
    double.stop();
}

#[tokio::test]
async fn a_parent_in_the_config_joins_every_batch_span_and_request() {
    let double = Double::start().await;
    let (mut cfg, captured) = config(&double, common::BIG_CAP);
    cfg.parent = parent_from_traceparent(&parent_tp());
    let c = InferenceClient::new(
        http(),
        ReferenceProvider::new(),
        StaticKey(melt_inference::ApiKey::new(common::SENTINEL_KEY)),
        cfg,
    );
    let items = vec![
        ("a".to_string(), InferenceRequest::new("model-a", "a", 20)),
        ("b".to_string(), InferenceRequest::new("model-a", "b", 20)),
    ];
    let handle = c.submit_batch(items).await.unwrap();
    c.wait_batch(&handle).await.unwrap();
    let record = handle.record();
    c.fetch_batch(handle).await.unwrap();
    // A second hold of the same record, adopted and released by cancel, covers the last two span kinds.
    let adopted = c.adopt_batch(record).unwrap();
    c.cancel_batch(adopted).await.unwrap();
    let rows = rows(&captured);
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    for name in [
        "melt.inference.batch.submit",
        "melt.inference.batch.poll",
        "melt.inference.batch.settle",
        "melt.inference.batch.adopt",
        "melt.inference.batch.cancel",
    ] {
        assert!(names.contains(&name), "no {name} in {names:?}");
    }
    for r in &rows {
        assert_joined(r);
    }
    assert_requests_joined(&double);
    double.stop();
}

#[tokio::test]
async fn with_no_parent_each_operation_starts_its_own_trace() {
    let double = Double::start().await;
    let (c, captured) = client(&double, common::BIG_CAP);
    c.call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap();
    c.call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap();
    let rows = rows(&captured);
    assert_eq!(rows.len(), 2);
    for r in &rows {
        assert_eq!(r.parent_span_id, None, "{} has a parent", r.name);
        assert_ne!(r.trace_id, PARENT_TRACE);
    }
    assert_ne!(
        rows[0].trace_id, rows[1].trace_id,
        "two calls share a trace"
    );
    let requests = double.requests();
    for (req, row) in requests.iter().zip(&rows) {
        let tp = req.header("traceparent").unwrap().to_string();
        assert!(tp.starts_with(&format!("00-{}-", row.trace_id)), "{tp}");
    }
    double.stop();
}

#[tokio::test]
async fn every_batch_span_names_the_model() {
    let double = Double::start().await;
    let (c, captured) = client(&double, common::BIG_CAP);
    let items = vec![
        ("a".to_string(), InferenceRequest::new("model-b", "a", 20)),
        ("b".to_string(), InferenceRequest::new("model-a", "b", 20)),
        ("c".to_string(), InferenceRequest::new("model-b", "c", 20)),
    ];
    let handle = c.submit_batch(items).await.unwrap();
    let record = handle.record();
    assert_eq!(record.models, ["model-a", "model-b"]);
    c.wait_batch(&handle).await.unwrap();
    c.fetch_batch(handle).await.unwrap();
    // The record survives a restart with its models, so the adopted batch's spans still name them.
    let stored = serde_json::to_string(&record).unwrap();
    let back: BatchRecord = serde_json::from_str(&stored).unwrap();
    let adopted = c.adopt_batch(back).unwrap();
    c.cancel_batch(adopted).await.unwrap();
    let rows = rows(&captured);
    let batch_rows: Vec<&SpanRow> = rows
        .iter()
        .filter(|r| r.name.starts_with("melt.inference.batch."))
        .collect();
    let mut names: Vec<&str> = batch_rows.iter().map(|r| r.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(
        names,
        [
            "melt.inference.batch.adopt",
            "melt.inference.batch.cancel",
            "melt.inference.batch.poll",
            "melt.inference.batch.settle",
            "melt.inference.batch.submit",
        ]
    );
    for r in batch_rows {
        assert_eq!(
            r.attributes["gen_ai.request.model"], "model-a,model-b",
            "{}",
            r.name
        );
    }
    double.stop();
}

#[tokio::test]
async fn a_record_stored_before_models_existed_still_adopts_and_names_unknown() {
    let double = Double::start().await;
    let (c, captured) = client(&double, common::BIG_CAP);
    let record: BatchRecord = serde_json::from_str(
        r#"{"batch_id":"batch_9","reserved_micros":{"a":1},"submitted_at":7}"#,
    )
    .unwrap();
    assert!(record.models.is_empty());
    c.adopt_batch(record).unwrap();
    let rows = rows(&captured);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].attributes["gen_ai.request.model"], "unknown");
    double.stop();
}

#[test]
fn only_a_well_formed_traceparent_becomes_a_parent() {
    let p = parent_from_traceparent(&parent_tp()).unwrap();
    assert_eq!(p.trace_id, PARENT_TRACE);
    assert_eq!(p.span_id, PARENT_SPAN);
    assert!(p.sampled);
    assert!(
        !parent_from_traceparent(&format!("00-{PARENT_TRACE}-{PARENT_SPAN}-00"))
            .unwrap()
            .sampled
    );
    for bad in [
        "",
        "garbage",
        &format!("01-{PARENT_TRACE}-{PARENT_SPAN}-01"),
        &format!("00-{}-{PARENT_SPAN}-01", "0".repeat(32)),
        &format!("00-{PARENT_TRACE}-{}-01", "0".repeat(16)),
        &format!("00-{PARENT_TRACE}-{PARENT_SPAN}"),
        &format!("00-{PARENT_TRACE}-{PARENT_SPAN}-01-extra"),
        &format!("00-{PARENT_TRACE}x-{PARENT_SPAN}-01"),
        &format!("00-{}-{PARENT_SPAN}-01", "g".repeat(32)),
    ] {
        assert!(
            parent_from_traceparent(bad).is_none(),
            "{bad:?} was accepted"
        );
    }
}
