//! A refusal is typed. Against the double, a Messages `stop_reason` of `refusal` maps to `StopReason::Refused` for a
//! single call and for a batch item, which share the `Completion` type. A word no adapter knows maps to
//! `StopReason::Other` with the raw string. Every check runs for the reference adapter, and for the bought rig-core
//! adapter when the `bought-adapter` feature is on.

mod common;

use common::{client_with, Double, Reply, BIG_CAP, SENTINEL_KEY};
use melt_inference::{
    ApiKey, InferenceRequest, ItemError, Provider, ReferenceProvider, RequestMode, StaticKey,
    StopReason,
};
use serde_json::{json, Value};

const EXPLANATION: &str = "I can't help with that.";

fn key() -> StaticKey {
    StaticKey(ApiKey::new(SENTINEL_KEY))
}

/// A Messages-shaped reply that stopped for `stop_reason`.
fn stopped(text: &str, stop_reason: &str) -> Value {
    json!({
        "id": "msg_01",
        "type": "message",
        "role": "assistant",
        "model": "model-a",
        "content": [{"type": "text", "text": text}],
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {"input_tokens": 7, "output_tokens": 3}
    })
}

async fn single_call_refusal_is_refused<P: Provider + Clone>(provider: P) {
    let double = Double::start().await;
    double.with(|s| {
        s.calls
            .push_back(Reply::json(200, stopped(EXPLANATION, "refusal")))
    });
    let (c, _) = client_with(&double, provider, key(), BIG_CAP);
    let out = c
        .call(InferenceRequest::new("model-a", "Do the thing.", 64))
        .await
        .expect("a refusal is a completion, not a transport error");
    assert_eq!(out.stop_reason, Some(StopReason::Refused));
    assert!(out.refused());
    assert_eq!(out.usage.input_tokens, 7);
    assert_eq!(out.usage.output_tokens, 3);
    double.stop();
}

async fn structured_refusal_is_refused_not_malformed<P: Provider + Clone>(provider: P) {
    let double = Double::start().await;
    double.with(|s| {
        s.calls
            .push_back(Reply::json(200, stopped(EXPLANATION, "refusal")))
    });
    let (c, _) = client_with(&double, provider, key(), BIG_CAP);
    let mut req = InferenceRequest::new("model-a", "Fill the form.", 64);
    req.mode = RequestMode::Structured(json!({
        "type": "object",
        "properties": {"answer": {"type": "string"}}
    }));
    let out = c
        .call(req)
        .await
        .expect("a refused structured call is a completion, not malformed");
    assert_eq!(out.stop_reason, Some(StopReason::Refused));
    assert_eq!(out.structured, None);
    double.stop();
}

async fn batch_refusal_is_refused<P: Provider + Clone>(provider: P) {
    let double = Double::start().await;
    double.with(|s| {
        s.polls_before_end = 0;
        s.item_results.insert(
            "item-1".into(),
            json!({"type": "succeeded", "message": stopped(EXPLANATION, "refusal")}),
        );
    });
    let (c, _) = client_with(&double, provider, key(), BIG_CAP);
    let items = (0..2)
        .map(|i| {
            (
                format!("item-{i}"),
                InferenceRequest::new("model-a", format!("Question {i}"), 50),
            )
        })
        .collect();
    let handle = c.submit_batch(items).await.unwrap();
    c.wait_batch(&handle).await.unwrap();
    let results = c.fetch_batch(handle).await.unwrap();
    assert_eq!(results.items.len(), 2);
    let ok = results.items[0].outcome.as_ref().expect("item-0 answered");
    assert_eq!(ok.stop_reason, Some(StopReason::EndTurn));
    match &results.items[1].outcome {
        Err(ItemError::Refused(completion)) => {
            assert_eq!(completion.stop_reason, Some(StopReason::Refused));
            assert!(completion.refused());
            assert_eq!(completion.usage.output_tokens, 3);
        }
        other => panic!("item-1 should be refused, got {other:?}"),
    }
    assert_eq!(c.ledger().reserved_micros, 0);
    double.stop();
}

async fn unknown_stop_reason_is_other<P: Provider + Clone>(provider: P) {
    let double = Double::start().await;
    double.with(|s| {
        s.calls
            .push_back(Reply::json(200, stopped("partial", "vendor_new_reason")))
    });
    let (c, _) = client_with(&double, provider, key(), BIG_CAP);
    let out = c
        .call(InferenceRequest::new("model-a", "Say ok.", 64))
        .await
        .unwrap();
    assert_eq!(
        out.stop_reason,
        Some(StopReason::Other("vendor_new_reason".into()))
    );
    assert!(!out.refused());
    double.stop();
}

#[tokio::test]
async fn a_single_call_refusal_maps_to_refused() {
    single_call_refusal_is_refused(ReferenceProvider::new()).await;
}

#[tokio::test]
async fn a_structured_refusal_maps_to_refused_not_malformed() {
    structured_refusal_is_refused_not_malformed(ReferenceProvider::new()).await;
}

#[tokio::test]
async fn a_batch_item_refusal_maps_to_a_typed_refusal() {
    batch_refusal_is_refused(ReferenceProvider::new()).await;
}

#[tokio::test]
async fn an_unknown_stop_reason_maps_to_other_with_the_raw_string() {
    unknown_stop_reason_is_other(ReferenceProvider::new()).await;
}

#[cfg(feature = "bought-adapter")]
mod bought {
    use super::*;
    use melt_inference::bought::RigProvider;

    fn rig() -> RigProvider {
        RigProvider::anthropic("model-a")
    }

    #[tokio::test]
    async fn a_single_call_refusal_maps_to_refused() {
        single_call_refusal_is_refused(rig()).await;
    }

    #[tokio::test]
    async fn a_structured_refusal_maps_to_refused_not_malformed() {
        structured_refusal_is_refused_not_malformed(rig()).await;
    }

    #[tokio::test]
    async fn a_batch_item_refusal_maps_to_a_typed_refusal() {
        batch_refusal_is_refused(rig()).await;
    }

    #[tokio::test]
    async fn an_unknown_stop_reason_maps_to_other_with_the_raw_string() {
        unknown_stop_reason_is_other(rig()).await;
    }
}
