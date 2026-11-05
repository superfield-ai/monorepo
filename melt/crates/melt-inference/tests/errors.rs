//! 429 with retry-after, 5xx, a malformed body and a timeout map to distinct typed errors, and retries stop at the
//! configured budget (three attempts in `common::config`).

mod common;

use std::time::Duration;

use common::{client, config, http, Double, Reply, BIG_CAP, SENTINEL_KEY};
use melt_inference::{
    ApiKey, InferenceClient, InferenceError, InferenceRequest, ReferenceProvider, RetryPolicy,
    StaticKey,
};

fn req() -> InferenceRequest {
    InferenceRequest::new("model-a", "q", 10)
}

#[tokio::test]
async fn a_429_with_retry_after_is_rate_limited_and_stops_at_the_budget() {
    let double = Double::start().await;
    for _ in 0..5 {
        double.push(
            Reply::json(429, serde_json::json!({"type": "error"})).header("retry-after", "7"),
        );
    }
    let (c, _) = client(&double, BIG_CAP);
    let err = c.call(req()).await.unwrap_err();
    match err {
        InferenceError::RateLimited {
            retry_after,
            attempts,
        } => {
            assert_eq!(retry_after, Some(Duration::from_secs(7)));
            assert_eq!(attempts, 3);
        }
        other => panic!("expected RateLimited, got {other}"),
    }
    assert_eq!(double.count(), 3, "three attempts, then stop");
    assert_eq!(c.ledger().reserved_micros, 0, "the reservation is released");
    double.stop();
}

#[tokio::test]
async fn a_5xx_is_a_server_error_and_a_later_success_is_returned() {
    let double = Double::start().await;
    for _ in 0..3 {
        double.push(Reply::raw(503, "busy"));
    }
    let (c, _) = client(&double, BIG_CAP);
    let err = c.call(req()).await.unwrap_err();
    assert!(
        matches!(
            err,
            InferenceError::Server {
                status: 503,
                attempts: 3
            }
        ),
        "{err}"
    );
    assert_eq!(double.count(), 3);

    double.push(Reply::raw(500, "oops"));
    let ok = c.call(req()).await.unwrap();
    assert_eq!(ok.text, "ok");
    assert_eq!(double.count(), 5, "one failure, then the default success");
    double.stop();
}

#[tokio::test]
async fn a_malformed_body_is_not_retried() {
    let double = Double::start().await;
    double.push(Reply::raw(200, "{\"content\": [unterminated"));
    let (c, _) = client(&double, BIG_CAP);
    let err = c.call(req()).await.unwrap_err();
    assert!(matches!(err, InferenceError::MalformedResponse(_)), "{err}");
    assert_eq!(double.count(), 1);
    double.stop();
}

#[tokio::test]
async fn a_timeout_is_typed_and_bounded_by_the_budget() {
    let double = Double::start().await;
    for _ in 0..3 {
        double.push(
            Reply::json(200, common::message("late", 1, 1)).delayed(Duration::from_millis(400)),
        );
    }
    let (mut cfg, _) = config(&double, BIG_CAP);
    cfg.retry = RetryPolicy {
        max_attempts: 2,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
    };
    let http = melt_http::Client::builder()
        .timeout(Duration::from_millis(100))
        .build();
    let c = InferenceClient::new(
        http,
        ReferenceProvider::new(),
        StaticKey(ApiKey::new(SENTINEL_KEY)),
        cfg,
    );
    let err = c.call(req()).await.unwrap_err();
    assert!(
        matches!(err, InferenceError::Timeout { attempts: 2 }),
        "{err}"
    );
    assert_eq!(double.count(), 2, "the budget of two attempts");
    double.stop();
}

#[tokio::test]
async fn another_4xx_is_rejected_at_once() {
    let double = Double::start().await;
    double.push(Reply::json(400, serde_json::json!({"type": "error"})));
    let (c, _) = client(&double, BIG_CAP);
    let err = c.call(req()).await.unwrap_err();
    assert!(
        matches!(err, InferenceError::Rejected { status: 400 }),
        "{err}"
    );
    assert_eq!(double.count(), 1);
    let _ = http();
    double.stop();
}

#[test]
fn the_error_kinds_are_distinct() {
    let kinds = [
        InferenceError::RateLimited {
            retry_after: None,
            attempts: 1,
        }
        .kind(),
        InferenceError::Server {
            status: 500,
            attempts: 1,
        }
        .kind(),
        InferenceError::MalformedResponse(String::new()).kind(),
        InferenceError::Timeout { attempts: 1 }.kind(),
    ];
    let mut unique = kinds.to_vec();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), kinds.len());
}
