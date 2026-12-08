//! A batch is submitted, polled until it ends, and fetched, against the double. A failed item comes back as a typed
//! per-item error, and an expired batch's items come back as expired.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use common::{client, client_with, Double, BIG_CAP, SENTINEL_KEY};
use melt_inference::{
    ApiKey, CredentialError, CredentialSource, Document, InferenceError, InferenceRequest,
    ItemError, Provider, ReferenceProvider,
};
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
                    error_type: "invalid_request_error".into(),
                    message: "bad".into()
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

/// A key source that counts its loads, and refuses every load when `refuses`.
#[derive(Clone, Default)]
struct CountedKey {
    loads: Arc<AtomicUsize>,
    refuses: bool,
}

impl CredentialSource for CountedKey {
    fn load(&self) -> Result<ApiKey, CredentialError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        if self.refuses {
            return Err(CredentialError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "the lease was refused",
            )));
        }
        Ok(ApiKey::new(SENTINEL_KEY))
    }
}

#[tokio::test]
async fn a_prepared_batch_sends_nothing_until_sent_and_loads_the_key_once() {
    let double = Double::start().await;
    let key = CountedKey::default();
    let (c, captured) = client_with(&double, ReferenceProvider::new(), key.clone(), BIG_CAP);
    let prepared = c.prepare_batch(items(2)).await.unwrap();
    assert_eq!(
        key.loads.load(Ordering::SeqCst),
        1,
        "preparation loads the key"
    );
    assert_eq!(double.count(), 0, "preparation sends nothing");
    let held = c.ledger().reserved_micros;
    assert!(held > 0, "preparation reserves");
    assert!(captured.spans().is_empty(), "the submission is not over");
    let handle = prepared.send().await.unwrap();
    assert_eq!(key.loads.load(Ordering::SeqCst), 1, "the send loads no key");
    assert_eq!(double.count(), 1);
    assert_eq!(c.ledger().reserved_micros, held);
    assert_eq!(
        c.outstanding_reservations()[0].batch_id.as_deref(),
        Some(handle.batch_id())
    );
    let spans = captured.spans();
    assert_eq!(spans.len(), 1, "one submit span");
    assert_eq!(spans[0].name, "melt.inference.batch.submit");
    double.stop();
}

#[tokio::test]
async fn a_dropped_prepared_batch_releases_its_reservation_and_sends_nothing() {
    let double = Double::start().await;
    let (c, captured) = client(&double, BIG_CAP);
    let prepared = c.prepare_batch(items(2)).await.unwrap();
    assert!(c.ledger().reserved_micros > 0);
    drop(prepared);
    assert_eq!(c.ledger().reserved_micros, 0);
    assert!(c.outstanding_reservations().is_empty());
    assert_eq!(double.count(), 0);
    assert!(captured.spans().is_empty());
    double.stop();
}

#[tokio::test]
async fn a_refused_key_fails_preparation_and_leaves_the_ledger_as_it_was() {
    let double = Double::start().await;
    let key = CountedKey {
        refuses: true,
        ..CountedKey::default()
    };
    let (c, captured) = client_with(&double, ReferenceProvider::new(), key, BIG_CAP);
    let err = c.prepare_batch(items(2)).await.unwrap_err();
    assert!(matches!(err, InferenceError::Credential(_)), "{err}");
    assert_eq!(c.ledger().reserved_micros, 0);
    assert!(c.outstanding_reservations().is_empty());
    assert_eq!(double.count(), 0);
    assert_eq!(
        captured.spans().len(),
        1,
        "the failed submission has its span"
    );
    double.stop();
}
