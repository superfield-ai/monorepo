//! A failed batch item keeps the provider's error type and message, and a refused credential lease is named as a
//! lease error, not as a sealed key file error.

mod common;

use std::time::Duration;

use common::{client, client_with, Double, BIG_CAP};
use melt_inference::{
    ApiKey, CredentialError, CredentialSource, InferenceError, InferenceRequest, ItemError,
    ReferenceProvider,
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
async fn an_errored_item_in_the_providers_wrapped_shape_keeps_its_inner_type_and_message() {
    let double = Double::start().await;
    double.with(|s| {
        // The Message Batches shape: the item's `error` is `{"type":"error","error":{"type":..,"message":..}}`.
        s.item_results.insert(
            "item-0".into(),
            json!({"type": "errored", "error": {"type": "error", "error": {
                "type": "invalid_request_error", "message": "prompt is too long: 250000 tokens"}}}),
        );
        s.item_results.insert(
            "item-1".into(),
            json!({"type": "errored", "error": {"type": "error", "error": {
                "type": "overloaded_error", "message": "Overloaded"}}}),
        );
        s.item_results.insert(
            "item-2".into(),
            json!({"type": "errored", "error": {"type": "error"}}),
        );
    });
    let (c, _) = client(&double, BIG_CAP);
    let handle = c.submit_batch(items(3)).await.unwrap();
    c.wait_batch(&handle).await.unwrap();
    let results = c.fetch_batch(handle).await.unwrap();
    let err = |i: usize| results.items[i].outcome.as_ref().unwrap_err().clone();
    assert_eq!(
        err(0),
        ItemError::Errored {
            error_type: "invalid_request_error".into(),
            message: "prompt is too long: 250000 tokens".into()
        }
    );
    assert_eq!(
        err(1),
        ItemError::Errored {
            error_type: "overloaded_error".into(),
            message: "Overloaded".into()
        }
    );
    assert_eq!(
        err(2),
        ItemError::Errored {
            error_type: "unknown".into(),
            message: String::new()
        },
        "an item with no inner error is unknown, never the outer word `error`"
    );
    double.stop();
}

struct RefusedLease(CredentialError);

impl CredentialSource for RefusedLease {
    fn load(&self) -> Result<ApiKey, CredentialError> {
        Err(match &self.0 {
            CredentialError::LeaseTtl { requested, allowed } => CredentialError::LeaseTtl {
                requested: *requested,
                allowed: *allowed,
            },
            _ => unreachable!(),
        })
    }
}

#[tokio::test]
async fn a_lease_refused_for_its_length_is_a_lease_error_naming_both_lease_times() {
    let double = Double::start().await;
    let src = RefusedLease(CredentialError::LeaseTtl {
        requested: Duration::from_secs(300),
        allowed: Duration::from_secs(60),
    });
    let (c, _) = client_with(&double, ReferenceProvider::new(), src, BIG_CAP);
    let err = c
        .call(InferenceRequest::new("model-a", "q", 10))
        .await
        .unwrap_err();
    let InferenceError::Credential(CredentialError::LeaseTtl { requested, allowed }) = &err else {
        panic!("expected a lease error, got {err}");
    };
    assert_eq!(
        (*requested, *allowed),
        (Duration::from_secs(300), Duration::from_secs(60))
    );
    let text = err.to_string();
    assert!(text.contains("lease"), "{text}");
    assert!(text.contains("300s") && text.contains("60s"), "{text}");
    assert!(!text.contains("sealed key file"), "{text}");
    assert_eq!(double.count(), 0, "a refused key sends nothing");
    double.stop();
}

#[test]
fn only_a_real_file_problem_says_sealed_key_file() {
    let io = CredentialError::Io(std::io::Error::other("gone")).to_string();
    assert!(io.contains("sealed key file"), "{io}");
    let other = CredentialError::Lease {
        reason: "unknown scope".into(),
    }
    .to_string();
    assert!(
        other.contains("lease") && other.contains("unknown scope"),
        "{other}"
    );
    assert!(!other.contains("sealed key file"), "{other}");
}
