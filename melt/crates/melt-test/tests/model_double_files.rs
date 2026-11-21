//! The model-service double's Files API: an upload is held byte for byte under a new id, a delete removes it and a
//! second delete is 404, and a single call or batch item with a container upload it cannot serve is answered 400.

use melt_test::model::{ModelDouble, Reply};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Send one request over a raw socket and return the status code and the body as JSON.
async fn send(
    double: &ModelDouble,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
) -> (u16, Value) {
    let mut s = TcpStream::connect(double.addr).await.expect("connect");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: {}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        double.addr,
        body.len()
    );
    s.write_all(head.as_bytes()).await.expect("write");
    s.write_all(body).await.expect("write");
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

const BOUNDARY: &str = "test-boundary-7d1c";

fn upload_body(filename: &str, media_type: &str, bytes: &[u8]) -> Vec<u8> {
    let mut b = format!(
        "--{BOUNDARY}\r\ncontent-disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\ncontent-type: {media_type}\r\n\r\n"
    )
    .into_bytes();
    b.extend_from_slice(bytes);
    b.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    b
}

async fn upload(double: &ModelDouble, bytes: &[u8]) -> String {
    let (status, body) = send(
        double,
        "POST",
        "/v1/files",
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        &upload_body("sheet.xlsx", "application/x-test", bytes),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body["id"].as_str().expect("an id").to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_is_held_and_a_delete_removes_it() {
    let double = ModelDouble::start().await;
    let bytes = b"PK\x03\x04\r\n--almost\r\n\x00\xff".to_vec();
    let (status, body) = send(
        &double,
        "POST",
        "/v1/files",
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        &upload_body("sheet.xlsx", "application/x-test", &bytes),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["id"], "file_1");
    assert_eq!(body["type"], "file");
    assert_eq!(body["filename"], "sheet.xlsx");
    assert_eq!(body["mime_type"], "application/x-test");
    assert_eq!(body["size_bytes"], bytes.len());
    assert!(body["created_at"].is_string());
    let held = double.files();
    let file = &held["file_1"];
    assert_eq!(file.bytes, bytes);
    assert_eq!(file.filename, "sheet.xlsx");
    assert_eq!(file.media_type, "application/x-test");

    let (status, body) = send(
        &double,
        "DELETE",
        "/v1/files/file_1",
        "application/json",
        b"",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"id": "file_1", "type": "file_deleted"}));
    assert!(double.files().is_empty());
    let (status, _) = send(
        &double,
        "DELETE",
        "/v1/files/file_1",
        "application/json",
        b"",
    )
    .await;
    assert_eq!(status, 404, "a second delete");
    let (status, _) = send(
        &double,
        "DELETE",
        "/v1/files/file_77",
        "application/json",
        b"",
    )
    .await;
    assert_eq!(status, 404, "an unknown file");

    let (status, _) = send(
        &double,
        "POST",
        "/v1/files",
        "application/json",
        br#"{"file": "x"}"#,
    )
    .await;
    assert_eq!(status, 400, "an upload that is not multipart");
    assert_eq!(double.count(), 5, "every request is recorded");
    double.stop();
}

fn params(file_id: &str, tools: Option<Value>) -> Value {
    let mut p = json!({
        "model": "model-a",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": [
            {"type": "container_upload", "file_id": file_id},
            {"type": "text", "text": "Read it."}
        ]}]
    });
    if let Some(t) = tools {
        p["tools"] = t;
    }
    p
}

fn tool() -> Value {
    json!([{"type": "code_execution_20260521", "name": "code_execution"}])
}

async fn call(double: &ModelDouble, body: &Value) -> u16 {
    send(
        double,
        "POST",
        "/v1/messages",
        "application/json",
        body.to_string().as_bytes(),
    )
    .await
    .0
}

async fn batch(double: &ModelDouble, item: &Value) -> u16 {
    let body = json!({"requests": [
        {"custom_id": "plain", "params": {"model": "model-a", "max_tokens": 16, "messages": []}},
        {"custom_id": "item", "params": item}
    ]});
    send(
        double,
        "POST",
        "/v1/messages/batches",
        "application/json",
        body.to_string().as_bytes(),
    )
    .await
    .0
}

#[tokio::test(flavor = "multi_thread")]
async fn the_double_refuses_a_container_upload_it_cannot_serve() {
    let double = ModelDouble::start().await;
    let held = upload(&double, b"held").await;
    let deleted = upload(&double, b"deleted").await;
    let (status, _) = send(
        &double,
        "DELETE",
        &format!("/v1/files/{deleted}"),
        "application/json",
        b"",
    )
    .await;
    assert_eq!(status, 200);

    let refused = [
        ("an unknown file", params("file_404", Some(tool()))),
        ("a deleted file", params(&deleted, Some(tool()))),
        ("no code execution tool", params(&held, None)),
        (
            "another tool only",
            params(
                &held,
                Some(json!([{"type": "web_search_20250305", "name": "web_search"}])),
            ),
        ),
    ];
    for (why, p) in &refused {
        assert_eq!(call(&double, p).await, 400, "single call: {why}");
        assert_eq!(batch(&double, p).await, 400, "batch item: {why}");
    }
    assert!(
        double.with(|s| s.batches.is_empty()),
        "a refused batch created no batch"
    );

    // What the double can serve passes: a held file with the tool, and an image block.
    let good = params(&held, Some(tool()));
    assert_eq!(call(&double, &good).await, 200);
    assert_eq!(batch(&double, &good).await, 200);
    let image = json!({
        "model": "model-a",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw=="}},
            {"type": "text", "text": "Read it."}
        ]}]
    });
    assert_eq!(call(&double, &image).await, 200);
    assert_eq!(batch(&double, &image).await, 200);

    // A queued reply still answers a call the checks pass.
    double.push(Reply::json(529, json!({"type": "error"})));
    assert_eq!(call(&double, &good).await, 529);
    double.stop();
}
