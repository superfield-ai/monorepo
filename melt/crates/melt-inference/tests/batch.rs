//! A batch is submitted, polled until it ends, and fetched, against the double. A failed item comes back as a typed
//! per-item error, and an expired batch's items come back as expired.

mod common;

use common::{client, Double, BIG_CAP};
use melt_inference::{Document, InferenceRequest, ItemError, Provider, ReferenceProvider};
use serde_json::json;

fn items(n: usize) -> Vec<(String, InferenceRequest)> {
    (0..n)
        .map(|i| {
            (
                format!("item-{i}"),
                InferenceRequest::new("model-a", format!("Question {i}"), 50),
            )
        })
        .collect()
}

#[tokio::test]
async fn n_requests_are_polled_to_completion_and_return_n_results_with_a_typed_failure() {
    let double = Double::start().await;
    double.with(|s| {
        s.polls_before_end = 3;
        s.item_results.insert(
            "item-1".into(),
            json!({"type": "errored", "error": {"type": "invalid_request_error", "message": "bad"}}),
        );
    });
    let (c, _) = client(&double, BIG_CAP);
    let handle = c.submit_batch(items(4)).await.unwrap();
    assert_eq!(handle.batch_id(), "batch_0001");
    assert_eq!(handle.len(), 4);
    let status = c.wait_batch(&handle).await.unwrap();
    assert!(status.ended());
    let results = c.fetch_batch(handle).await.unwrap();
    assert_eq!(results.items.len(), 4);
    let ids: Vec<&str> = results.items.iter().map(|i| i.custom_id.as_str()).collect();
    assert_eq!(ids, ["item-0", "item-1", "item-2", "item-3"]);
    for (i, item) in results.items.iter().enumerate() {
        if i == 1 {
            assert_eq!(
                item.outcome.as_ref().unwrap_err(),
                &ItemError::Errored {
                    error_type: "invalid_request_error".into()
                }
            );
        } else {
            assert_eq!(
                item.outcome.as_ref().unwrap().text,
                format!("answer item-{i}")
            );
        }
    }
    let reqs = double.requests();
    let paths: Vec<(&str, &str)> = reqs
        .iter()
        .map(|r| (r.method.as_str(), r.path.as_str()))
        .collect();
    assert_eq!(
        paths,
        [
            ("POST", "/v1/messages/batches"),
            ("GET", "/v1/messages/batches/batch_0001"),
            ("GET", "/v1/messages/batches/batch_0001"),
            ("GET", "/v1/messages/batches/batch_0001"),
            ("GET", "/v1/messages/batches/batch_0001"),
            ("GET", "/v1/messages/batches/batch_0001/results"),
        ]
    );
    let submitted = reqs[0].json();
    assert_eq!(submitted["requests"].as_array().unwrap().len(), 4);
    assert_eq!(submitted["requests"][2]["custom_id"], "item-2");
    assert_eq!(
        submitted["requests"][2]["params"]["messages"][0]["content"][0]["text"],
        "Question 2"
    );
    assert_eq!(c.ledger().reserved_micros, 0);
    double.stop();
}

#[tokio::test]
async fn an_expired_batch_returns_every_item_as_expired() {
    let double = Double::start().await;
    double.with(|s| {
        for i in 0..3 {
            s.item_results
                .insert(format!("item-{i}"), json!({"type": "expired"}));
        }
    });
    let (c, _) = client(&double, BIG_CAP);
    let handle = c.submit_batch(items(3)).await.unwrap();
    c.wait_batch(&handle).await.unwrap();
    let results = c.fetch_batch(handle).await.unwrap();
    assert_eq!(results.items.len(), 3);
    for item in &results.items {
        assert_eq!(item.outcome.as_ref().unwrap_err(), &ItemError::Expired);
        assert_eq!(item.cost_micros, 0);
    }
    let snap = c.ledger();
    assert_eq!((snap.reserved_micros, snap.spent_micros), (0, 0));
    double.stop();
}

#[tokio::test]
async fn polling_gives_up_after_the_configured_number_of_polls() {
    let double = Double::start().await;
    double.with(|s| s.polls_before_end = 1000);
    let (c, _) = client(&double, BIG_CAP);
    let handle = c.submit_batch(items(1)).await.unwrap();
    let err = c.wait_batch(&handle).await.unwrap_err();
    assert!(
        matches!(err, melt_inference::InferenceError::Batch(_)),
        "{err}"
    );
    assert_eq!(double.count(), 1 + 50);
    double.stop();
}

#[tokio::test]
async fn an_item_with_an_image_or_a_container_upload_is_its_single_call_body() {
    let double = Double::start().await;
    let (c, _) = client(&double, BIG_CAP);
    let file = c
        .upload_file("figures.xlsx", "application/x-test", b"PK")
        .await
        .unwrap();
    let batch = vec![
        (
            "png".to_string(),
            InferenceRequest::new("model-a", "Chart?", 50).document(Document::png(b"\x89PNG")),
        ),
        (
            "xlsx".to_string(),
            InferenceRequest::new("model-a", "Sheet?", 50)
                .document(Document::container_upload(&file)),
        ),
    ];
    let handle = c.submit_batch(batch.clone()).await.unwrap();
    let submitted = double.requests()[1].json();
    for (i, (id, req)) in batch.iter().enumerate() {
        let single: serde_json::Value =
            serde_json::from_slice(&ReferenceProvider::new().encode_call(req).unwrap().body)
                .unwrap();
        assert_eq!(submitted["requests"][i]["custom_id"], id.as_str());
        assert_eq!(submitted["requests"][i]["params"], single);
    }
    assert!(submitted["requests"][0]["params"].get("tools").is_none());
    assert_eq!(
        submitted["requests"][1]["params"]["tools"][0]["type"],
        "code_execution_20260521"
    );
    c.wait_batch(&handle).await.unwrap();
    let results = c.fetch_batch(handle).await.unwrap();
    assert!(results.items.iter().all(|i| i.outcome.is_ok()));
    double.stop();
}
