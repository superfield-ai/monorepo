//! The batch spend lifecycle: reserve at submit, settle each item at its actual usage, release the rest, flag an
//! overrun, refuse a submission that would pass the cap, admit atomically under concurrency, keep a dropped
//! handle's hold, release on cancel, and survive a restart through `adopt_batch`.
//!
//! Defeat run for `concurrent_admission`: in `Ledger::reserve` (`src/cap.rs`), read `reserved` and `spent` under
//! one lock, drop it, build the item map and check, then take the lock again to record. The test then admits both
//! submissions in some repetition and fails.

mod common;

use std::sync::{Arc, Barrier};

use common::{client, Double, BIG_CAP};
use melt_inference::{
    BatchRecord, CapRefused, InferenceError, InferenceRequest, ItemError, OverCap,
};
use serde_json::json;

/// 1000 input tokens at 3 and 100 output tokens at 15 per million: 3000 + 1500 micro-units.
const PER_ITEM: u64 = 4500;

fn item(id: &str) -> (String, InferenceRequest) {
    (
        id.to_string(),
        InferenceRequest::new("model-a", format!("item {id}"), 100).input_estimate(1000),
    )
}

fn items(ids: &[&str]) -> Vec<(String, InferenceRequest)> {
    ids.iter().map(|i| item(i)).collect()
}

fn succeeded(input: u64, output: u64) -> serde_json::Value {
    json!({"type": "succeeded", "message": common::message("done", input, output)})
}

#[tokio::test]
async fn reserve_at_submit_then_settle_every_outcome_and_release_the_rest() {
    let double = Double::start().await;
    double.with(|s| {
        s.item_results.insert("a".into(), succeeded(500, 50)); // 1500 + 750 = 2250
        s.item_results.insert(
            "b".into(),
            json!({"type": "errored", "error": {"type": "overloaded_error"}, "usage": {"input_tokens": 100, "output_tokens": 0}}),
        ); // 300
        s.item_results.insert("c".into(), json!({"type": "canceled"})); // 0
        s.item_results.insert(
            "d".into(),
            json!({"type": "expired", "usage": {"input_tokens": 10, "output_tokens": 0}}),
        ); // 30
        s.item_results.insert("e".into(), succeeded(2000, 300)); // 6000 + 4500 = 10500, over its 4500
    });
    let (c, _) = client(&double, BIG_CAP);
    let handle = c
        .submit_batch(items(&["a", "b", "c", "d", "e"]))
        .await
        .unwrap();
    assert_eq!(handle.reserved_micros(), 5 * PER_ITEM);
    let snap = c.ledger();
    assert_eq!((snap.reserved_micros, snap.spent_micros), (5 * PER_ITEM, 0));

    let results = c.fetch_batch(handle).await.unwrap();
    let costs: Vec<(String, u64, u64)> = results
        .items
        .iter()
        .map(|i| (i.custom_id.clone(), i.reserved_micros, i.cost_micros))
        .collect();
    assert_eq!(
        costs,
        [
            ("a".to_string(), PER_ITEM, 2250),
            ("b".to_string(), PER_ITEM, 300),
            ("c".to_string(), PER_ITEM, 0),
            ("d".to_string(), PER_ITEM, 30),
            ("e".to_string(), PER_ITEM, 10500),
        ]
    );
    assert!(results.items[0].outcome.is_ok());
    assert_eq!(
        results.items[1].outcome.as_ref().unwrap_err(),
        &ItemError::Errored {
            error_type: "overloaded_error".into(),
            message: "".into()
        }
    );
    assert_eq!(
        results.items[2].outcome.as_ref().unwrap_err(),
        &ItemError::Canceled
    );
    assert_eq!(
        results.items[3].outcome.as_ref().unwrap_err(),
        &ItemError::Expired
    );
    for i in &results.items[..4] {
        assert_eq!(i.over_cap, None);
    }
    let over = OverCap {
        reserved: PER_ITEM,
        actual: 10500,
    };
    assert_eq!(results.items[4].over_cap, Some(over));
    assert_eq!(
        results.items[4].outcome.as_ref().unwrap().over_cap,
        Some(over)
    );

    let sum_actual = 2250 + 300 + 30 + 10500;
    assert_eq!(results.settled_micros, sum_actual);
    assert_eq!(results.released_micros, 2250 + 4200 + 4500 + 4470);
    let snap = c.ledger();
    assert_eq!(
        snap.reserved_micros, 0,
        "nothing stays reserved for the batch"
    );
    assert_eq!(
        snap.spent_micros, sum_actual,
        "spent grew by the sum of actual usage"
    );
    assert!(c.outstanding_reservations().is_empty());
    double.stop();
}

#[tokio::test]
async fn a_submission_that_would_pass_the_cap_is_refused_and_sends_nothing() {
    let double = Double::start().await;
    // Room for exactly one single call's actual spend (105) and two batch items.
    let cap = 105 + 2 * PER_ITEM;
    let (c, _) = client(&double, cap);
    c.call(InferenceRequest::new("model-a", "q", 100).input_estimate(1000))
        .await
        .unwrap();
    assert_eq!(c.ledger().spent_micros, 105);
    let held = c.submit_batch(items(&["a", "b"])).await.unwrap();
    let before = double.count();

    let err = c.submit_batch(items(&["c"])).await.unwrap_err();
    match err {
        InferenceError::CapRefused(r) => assert_eq!(
            r,
            CapRefused {
                estimate: PER_ITEM,
                already_reserved: 2 * PER_ITEM,
                spent: 105,
                cap
            }
        ),
        other => panic!("expected CapRefused, got {other}"),
    }
    // A single call made while the batch holds its reservation counts that reservation.
    let single = c
        .call(InferenceRequest::new("model-a", "q", 1).input_estimate(1))
        .await
        .unwrap_err();
    assert!(
        matches!(single, InferenceError::CapRefused(CapRefused { already_reserved, .. }) if already_reserved == 2 * PER_ITEM),
        "{single}"
    );
    assert_eq!(double.count(), before, "the refusals sent nothing");
    drop(held);
    double.stop();
}

#[test]
fn concurrent_admission() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let double = rt.block_on(Double::start());
    // Each submission alone fits under the cap. Together they do not.
    let n = 400usize;
    let ids: Vec<String> = (0..n).map(|i| format!("i{i:04}")).collect();
    let cap = (n as u64) * PER_ITEM * 3 / 2;
    for rep in 0..200 {
        let (c, _) = {
            let _guard = rt.enter();
            client(&double, cap)
        };
        let c = Arc::new(c);
        let before = double.count();
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = (0..2)
            .map(|t| {
                let (c, barrier, handle) = (c.clone(), barrier.clone(), rt.handle().clone());
                let batch: Vec<(String, InferenceRequest)> = ids
                    .iter()
                    .map(|id| {
                        (
                            id.clone(),
                            InferenceRequest::new("model-a", format!("t{t}"), 100)
                                .input_estimate(1000),
                        )
                    })
                    .collect();
                std::thread::spawn(move || {
                    barrier.wait();
                    handle.block_on(c.submit_batch(batch))
                })
            })
            .collect();
        let outcomes: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let admitted = outcomes.iter().filter(|o| o.is_ok()).count();
        let refused = outcomes
            .iter()
            .filter(|o| matches!(o, Err(InferenceError::CapRefused(_))))
            .count();
        assert_eq!(
            (admitted, refused),
            (1, 1),
            "repetition {rep}: {outcomes:?}"
        );
        let sent: Vec<_> = double.requests()[before..].to_vec();
        assert_eq!(
            sent.len(),
            1,
            "repetition {rep}: only the admitted submission reaches the double"
        );
        assert_eq!(c.ledger().reserved_micros, n as u64 * PER_ITEM);
    }
    double.stop();
}

#[tokio::test]
async fn a_dropped_handle_keeps_its_hold_and_is_listed() {
    let double = Double::start().await;
    let (c, _) = client(&double, BIG_CAP);
    let handle = c.submit_batch(items(&["a", "b", "c"])).await.unwrap();
    let id = handle.batch_id().to_string();
    drop(handle);
    assert_eq!(c.ledger().reserved_micros, 3 * PER_ITEM);
    let out = c.outstanding_reservations();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].batch_id.as_deref(), Some(id.as_str()));
    assert_eq!(out[0].reserved_micros, 3 * PER_ITEM);
    assert_eq!(out[0].items, 3);
    double.stop();
}

#[tokio::test]
async fn cancel_settles_what_ran_and_releases_the_rest_after_the_provider_confirms() {
    let double = Double::start().await;
    double.with(|s| {
        s.polls_before_end = 5;
        s.ran_before_cancel = vec!["a".into()];
    });
    let (c, _) = client(&double, BIG_CAP);
    let handle = c.submit_batch(items(&["a", "b", "c"])).await.unwrap();
    let results = c.cancel_batch(handle).await.unwrap();
    // `a` ran: 10 input and 5 output tokens, 105. `b` and `c` were canceled at zero.
    assert_eq!(results.items[0].cost_micros, 105);
    assert_eq!(
        results.items[1].outcome.as_ref().unwrap_err(),
        &ItemError::Canceled
    );
    assert_eq!(
        results.items[2].outcome.as_ref().unwrap_err(),
        &ItemError::Canceled
    );
    let snap = c.ledger();
    assert_eq!((snap.reserved_micros, snap.spent_micros), (0, 105));
    assert!(c.outstanding_reservations().is_empty());
    let paths: Vec<String> = double
        .requests()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        paths,
        [
            "POST /v1/messages/batches",
            "POST /v1/messages/batches/batch_0001/cancel",
            "GET /v1/messages/batches/batch_0001",
            "GET /v1/messages/batches/batch_0001/results",
        ]
    );
    double.stop();
}

#[tokio::test]
async fn restart_without_adopt_is_the_documented_gap_and_adopt_restores_the_hold() {
    let double = Double::start().await;
    double.with(|s| s.item_usage = (100, 10)); // 300 + 150 = 450 per item
    let stored = {
        let (first, _) = client(&double, BIG_CAP);
        let handle = first.submit_batch(items(&["a", "b"])).await.unwrap();
        assert_eq!(first.ledger().reserved_micros, 2 * PER_ITEM);
        serde_json::to_string(&handle).unwrap()
        // The handle and the first client are dropped here, as in a crash.
    };
    let record: BatchRecord = serde_json::from_str(&stored).unwrap();
    assert_eq!(record.batch_id, "batch_0001");
    assert_eq!(record.reserved_micros.values().sum::<u64>(), 2 * PER_ITEM);
    assert!(record.submitted_at > 0);

    let (second, _) = client(&double, BIG_CAP);
    assert_eq!(
        second.ledger().reserved_micros,
        0,
        "the documented gap: a fresh ledger knows nothing of the running batch"
    );
    let handle = second.adopt_batch(record.clone()).unwrap();
    assert_eq!(second.ledger().reserved_micros, 2 * PER_ITEM);
    assert_eq!(
        second.outstanding_reservations()[0].batch_id.as_deref(),
        Some("batch_0001")
    );
    let results = second.fetch_batch(handle).await.unwrap();
    assert_eq!(results.items.len(), 2);
    assert_eq!(results.items[0].outcome.as_ref().unwrap().text, "answer a");
    let snap = second.ledger();
    assert_eq!((snap.reserved_micros, snap.spent_micros), (0, 900));

    // A process whose cap cannot hold the adopted reservation refuses it.
    let (third, _) = client(&double, 2 * PER_ITEM - 1);
    let err = third.adopt_batch(record).unwrap_err();
    assert!(
        matches!(err, InferenceError::CapRefused(CapRefused { estimate, .. }) if estimate == 2 * PER_ITEM),
        "{err}"
    );
    assert_eq!(third.ledger().reserved_micros, 0);
    double.stop();
}
