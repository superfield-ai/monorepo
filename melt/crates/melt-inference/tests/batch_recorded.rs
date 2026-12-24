//! A recorded Message Batches results file, in shuffled order, loaded into the public model-service double
//! (`melt_test::model`). The double serves the file's order, as the live service may, and the client still gets
//! each item by its custom id. The submitted batch's request bytes are recorded and asserted.

mod common;

use common::{client, Double, BIG_CAP};
use melt_inference::{InferenceRequest, ItemError};

static RECORDED: std::sync::LazyLock<&str> = std::sync::LazyLock::new(|| {
    &*format!(
        "{}{}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap(),
        "/tests/fixtures/batch_results_shuffled.jsonl"
    )
    .leak()
});

#[tokio::test]
async fn a_recorded_shuffled_results_file_gives_each_item_by_custom_id() {
    let double = Double::start().await;
    let order = double.load_results_file(*RECORDED).unwrap();
    assert_eq!(
        order,
        ["doc-3", "doc-0", "doc-2", "doc-1"],
        "the file is shuffled"
    );

    let (c, _) = client(&double, BIG_CAP);
    let items: Vec<(String, InferenceRequest)> = (0..4)
        .map(|i| {
            (
                format!("doc-{i}"),
                InferenceRequest::new("model-a", format!("Evaluate document {i}"), 50),
            )
        })
        .collect();
    let handle = c.submit_batch(items).await.unwrap();
    c.wait_batch(&handle).await.unwrap();
    let results = c.fetch_batch(handle).await.unwrap();
    assert_eq!(results.items.len(), 4);

    // The double served the recorded file's order, not the submitted order.
    let reqs = double.requests();
    let last = reqs.last().unwrap();
    assert_eq!(last.path, "/v1/messages/batches/batch_0001/results");
    let wire = common::http()
        .get(&format!("{}{}", double.url(), last.path), None)
        .await
        .unwrap()
        .bytes(1 << 20)
        .await
        .unwrap();
    let served: Vec<String> = std::str::from_utf8(&wire)
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["custom_id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(served, order);

    let get = |id: &str| {
        results
            .items
            .iter()
            .find(|i| i.custom_id == id)
            .unwrap_or_else(|| panic!("no result for {id}"))
    };
    for (id, text, input, output) in [
        ("doc-0", "first document", 10, 4),
        ("doc-1", "second document", 20, 5),
        ("doc-3", "third document", 30, 7),
    ] {
        let done = get(id).outcome.as_ref().unwrap();
        assert_eq!(done.text, text, "{id}");
        assert_eq!(
            (done.usage.input_tokens, done.usage.output_tokens),
            (input, output),
            "{id}"
        );
    }
    assert_eq!(
        get("doc-2").outcome.as_ref().unwrap_err(),
        &ItemError::Errored {
            error_type: "invalid_request_error".into(),
            message: "document too long".into()
        }
    );

    // The request bytes: the submission is recorded as sent, every item in submitted order with its prompt.
    let submit = reqs
        .iter()
        .find(|r| r.method == "POST" && r.path == "/v1/messages/batches")
        .expect("the batch submission is recorded");
    let body = submit.json();
    let ids: Vec<&str> = body["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["custom_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["doc-0", "doc-1", "doc-2", "doc-3"]);
    assert_eq!(
        body["requests"][2]["params"]["messages"][0]["content"][0]["text"],
        "Evaluate document 2"
    );
    assert_eq!(
        submit.header("content-length"),
        Some(submit.body.len().to_string().as_str()),
        "every byte the client sent is recorded"
    );
    double.stop();
}

#[tokio::test]
async fn a_malformed_results_line_is_refused_with_its_line_number() {
    let double = Double::start().await;
    let err = double
        .load_results(
            "{\"custom_id\":\"a\",\"result\":{\"type\":\"expired\"}}\n\n{\"result\":{}}\n",
        )
        .unwrap_err();
    assert_eq!(err.line, 3);
    assert!(err.reason.contains("custom_id"), "{err}");
    double.stop();
}
