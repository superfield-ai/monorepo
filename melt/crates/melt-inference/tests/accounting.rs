//! Usage from the double's responses is summed and priced exactly. A fixed sequence of calls gives the integer
//! micro-unit totals in `tests/fixtures/accounting.json`.

mod common;

use common::{client, Double, Reply, BIG_CAP};
use melt_inference::{InferenceRequest, Rates, Usage};
use serde_json::{json, Value};

fn fixture() -> Value {
    let path = &*format!(
        "{}{}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap(),
        "/tests/fixtures/accounting.json"
    )
    .leak();
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test]
async fn totals_after_a_fixed_sequence_equal_the_fixture() {
    let fx = fixture();
    let rates: Rates = serde_json::from_value(fx["rates"].clone()).unwrap();
    assert_eq!(rates, common::RATES, "the fixture prices at the test rates");
    let double = Double::start().await;
    for call in fx["calls"].as_array().unwrap() {
        double.push(Reply::json(
            200,
            json!({
                "id": "msg",
                "type": "message",
                "role": "assistant",
                "model": "model-a",
                "content": [{"type": "text", "text": "ok"}],
                "stop_reason": "end_turn",
                "usage": call["usage"],
            }),
        ));
    }
    let (c, _) = client(&double, BIG_CAP);
    for call in fx["calls"].as_array().unwrap() {
        let out = c
            .call(InferenceRequest::new("model-a", "q", 100))
            .await
            .unwrap();
        assert_eq!(out.cost_micros, call["cost_micros"].as_u64().unwrap());
        let usage: Usage = serde_json::from_value(json!({
            "input_tokens": call["usage"]["input_tokens"],
            "output_tokens": call["usage"]["output_tokens"],
            "cache_read_input_tokens": call["usage"].get("cache_read_input_tokens").cloned().unwrap_or(json!(0)),
            "cache_creation_input_tokens": call["usage"].get("cache_creation_input_tokens").cloned().unwrap_or(json!(0)),
        }))
        .unwrap();
        assert_eq!(out.usage, usage);
        assert_eq!(rates.cost(&usage), out.cost_micros);
    }
    let t = &fx["totals"];
    let snap = c.ledger();
    assert_eq!(snap.spent_micros, t["spent_micros"].as_u64().unwrap());
    assert_eq!(snap.reserved_micros, 0);
    assert_eq!(snap.usage.input_tokens, t["input_tokens"].as_u64().unwrap());
    assert_eq!(
        snap.usage.output_tokens,
        t["output_tokens"].as_u64().unwrap()
    );
    assert_eq!(
        snap.usage.cache_read_input_tokens,
        t["cache_read_input_tokens"].as_u64().unwrap()
    );
    assert_eq!(
        snap.usage.cache_creation_input_tokens,
        t["cache_creation_input_tokens"].as_u64().unwrap()
    );
    assert_eq!(snap.settled_items, t["settled_items"].as_u64().unwrap());
    double.stop();
}

#[test]
fn cost_rounds_up_once_after_summing() {
    let r = common::RATES;
    // 1 cache-read token is 0.3 micro-units; alone it rounds up to 1, never to 0.
    let one_read = Usage {
        cache_read_input_tokens: 1,
        ..Usage::default()
    };
    assert_eq!(r.cost(&one_read), 1);
    // Three of them are 0.9, still 1: the sum is rounded, not each term.
    let three = Usage {
        cache_read_input_tokens: 3,
        ..Usage::default()
    };
    assert_eq!(r.cost(&three), 1);
    assert_eq!(r.estimate(100, 10), 300 + 150);
}
