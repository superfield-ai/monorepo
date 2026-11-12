//! The model-service double's batch-create reply queue: queued replies are served in order and create no batch,
//! and the default 200 resumes once the queue is empty.

use melt_test::model::{ModelDouble, Reply};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Send one `POST /v1/messages/batches` over a raw socket and return the status code and the body.
async fn create_batch(double: &ModelDouble) -> (u16, serde_json::Value) {
    let body = json!({"requests": [{"custom_id": "a", "params": {}}]}).to_string();
    let mut s = TcpStream::connect(double.addr).await.expect("connect");
    let req = format!(
        "POST /v1/messages/batches HTTP/1.1\r\nhost: {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        double.addr,
        body.len()
    );
    s.write_all(req.as_bytes()).await.expect("write");
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.expect("read");
    let text = String::from_utf8(out).expect("utf-8 reply");
    let status = text
        .split(' ')
        .nth(1)
        .expect("a status line")
        .parse()
        .expect("a status code");
    let (_, rest) = text.split_once("\r\n\r\n").expect("a header end");
    (status, serde_json::from_str(rest).expect("a json body"))
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_batch_create_replies_are_served_in_order_and_create_no_batch() {
    let double = ModelDouble::start().await;
    double.push_batch_create(Reply::json(
        400,
        json!({"type": "error", "error": {"type": "invalid_request_error"}}),
    ));
    double.push_batch_create(Reply::json(
        529,
        json!({"type": "error", "error": {"type": "overloaded_error"}}),
    ));

    let (status, body) = create_batch(&double).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        double.with(|s| s.batches.is_empty()),
        "a queued 400 created a batch"
    );

    let (status, body) = create_batch(&double).await;
    assert_eq!(status, 529);
    assert_eq!(body["error"]["type"], "overloaded_error");
    assert!(
        double.with(|s| s.batches.is_empty()),
        "a queued 529 created a batch"
    );

    let (status, body) = create_batch(&double).await;
    assert_eq!(status, 200);
    assert_eq!(body["id"], "batch_0001");
    let ids: Vec<String> = double.with(|s| s.batches.keys().cloned().collect());
    assert_eq!(ids, ["batch_0001"]);
    assert_eq!(double.count(), 3);
    double.stop();
}
