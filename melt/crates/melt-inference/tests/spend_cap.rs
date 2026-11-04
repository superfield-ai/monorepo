//! The pre-send spend check. A call whose estimate would pass the cap is refused with `CapRefused` and the double
//! records nothing. A call under the cap goes out.
//!
//! Defeat run: delete the `if total > self.cap { return Err(..) }` check in `Ledger::reserve`
//! (`src/cap.rs`). `a_call_over_the_cap_is_refused_before_any_request` then fails, because the request reaches
//! the double.

mod common;

use common::{client, Double};
use melt_inference::{CapRefused, InferenceError, InferenceRequest};

/// One input token (the prompt `q`, rounded up) at 3 and 100 output tokens at 15 per million: 3 + 1500.
const ESTIMATE: u64 = 1503;

fn req() -> InferenceRequest {
    InferenceRequest::new("model-a", "q", 100)
}

#[tokio::test]
async fn a_call_over_the_cap_is_refused_before_any_request() {
    let double = Double::start().await;
    let (c, _) = client(&double, ESTIMATE - 1);
    let err = c.call(req()).await.unwrap_err();
    match err {
        InferenceError::CapRefused(r) => assert_eq!(
            r,
            CapRefused {
                estimate: ESTIMATE,
                already_reserved: 0,
                spent: 0,
                cap: ESTIMATE - 1
            }
        ),
        other => panic!("expected CapRefused, got {other}"),
    }
    assert_eq!(double.count(), 0, "the double recorded a request");
    let snap = c.ledger();
    assert_eq!((snap.spent_micros, snap.reserved_micros), (0, 0));
    double.stop();
}

#[tokio::test]
async fn a_call_under_the_cap_goes_out_and_spent_counts_against_the_next() {
    let double = Double::start().await;
    let (c, _) = client(&double, ESTIMATE);
    let out = c.call(req()).await.unwrap();
    // The double reports 10 input and 5 output tokens: 30 + 75.
    assert_eq!(out.cost_micros, 105);
    assert_eq!(double.count(), 1);
    let err = c.call(req()).await.unwrap_err();
    assert!(
        matches!(
            err,
            InferenceError::CapRefused(CapRefused {
                estimate: ESTIMATE,
                already_reserved: 0,
                spent: 105,
                ..
            })
        ),
        "{err}"
    );
    assert_eq!(double.count(), 1);
    double.stop();
}
