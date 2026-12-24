//! The model-service double's options for a consumer's dev run: it listens on a given address, and it answers every
//! unscripted batch item with a default result loaded from a JSON file.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use melt_test::model::{message, ModelDouble};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Send one request over a raw socket to `addr` and return the status code and the body.
async fn send(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.expect("connect");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nhost: {addr}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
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
    (status, rest.to_string())
}

/// Submit one batch of these custom ids and return its id.
async fn submit(double: &ModelDouble, ids: &[&str]) -> String {
    let requests: Vec<Value> = ids
        .iter()
        .map(|id| json!({"custom_id": id, "params": {}}))
        .collect();
    let body = json!({ "requests": requests }).to_string();
    let (status, reply) = send(double.addr, "POST", "/v1/messages/batches", &body).await;
    assert_eq!(status, 200, "{reply}");
    let reply: Value = serde_json::from_str(&reply).expect("a json body");
    reply["id"].as_str().expect("a batch id").to_string()
}

/// A batch's results, as `(custom_id, result)` pairs in the order served.
async fn results(double: &ModelDouble, batch: &str) -> Vec<(String, Value)> {
    let path = format!("/v1/messages/batches/{batch}/results");
    let (status, body) = send(double.addr, "GET", &path, "").await;
    assert_eq!(status, 200, "{body}");
    body.lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).expect("a result line");
            let id = v["custom_id"].as_str().expect("a custom id").to_string();
            (id, v["result"].clone())
        })
        .collect()
}

/// A loopback address whose port was free a moment ago. Its IP is not the one `start` binds, so a double that kept
/// only the port would not be found there.
fn free_address() -> SocketAddr {
    let probe = std::net::TcpListener::bind((Ipv4Addr::new(127, 0, 0, 2), 0)).expect("a free port");
    probe.local_addr().expect("the probe's address")
}

/// A scratch file holding `text`, under cargo's per-target scratch directory.
fn scratch_file(name: &str, text: &str) -> PathBuf {
    let path = PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!("{}-{name}", std::process::id()));
    std::fs::write(&path, text).expect("write the scratch file");
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn the_double_listens_on_a_given_address() {
    // Another process can take the port between the probe and the bind, so a taken port is tried again.
    let mut attempts = 0;
    let (wanted, double) = loop {
        let wanted = free_address();
        match ModelDouble::start_on(wanted).await {
            Ok(double) => break (wanted, double),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempts < 5 => attempts += 1,
            Err(e) => panic!("cannot start on {wanted}: {e}"),
        }
    };
    assert_eq!(double.addr, wanted);
    assert_eq!(double.url(), format!("http://{wanted}"));
    let (status, body) = send(wanted, "POST", "/v1/messages", "{}").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        double.count(),
        1,
        "the request at {wanted} was not the double's"
    );

    // A taken address is refused, so the double never serves somewhere else in silence.
    let refused = ModelDouble::start_on(wanted).await.err().map(|e| e.kind());
    assert_eq!(refused, Some(std::io::ErrorKind::AddrInUse));
    double.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unscripted_batch_item_gets_the_default_result_and_a_scripted_one_keeps_its_script() {
    // The consumer's answer, with its own spacing and final newline, which the double serves unchanged.
    let answer = "{\n  \"risk\": \"low\",\n  \"issues\": []\n}\n";
    let file = scratch_file("default-result.json", answer);
    let double = ModelDouble::start().await;
    double
        .load_default_result_file(&file)
        .expect("the default result loads");
    let scripted = json!({"type": "succeeded", "message": message("its own script", 7, 3)});
    let errored = json!({"type": "errored", "error": {"type": "invalid_request_error"}});
    double.with(|s| s.item_results.insert("scripted".into(), scripted.clone()));
    let line = json!({"custom_id": "recorded", "result": errored}).to_string();
    double.load_results(&line).expect("the results file loads");

    let batch = submit(&double, &["first", "scripted", "recorded", "second"]).await;
    let got = results(&double, &batch).await;
    let ids: Vec<&str> = got.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["recorded", "first", "scripted", "second"]);
    // The documented usage of an unscripted item: 10 input tokens and 5 output tokens, and nothing else.
    let default = json!({"type": "succeeded", "message": message(answer, 10, 5)});
    assert_eq!(
        default["message"]["usage"],
        json!({"input_tokens": 10, "output_tokens": 5})
    );
    assert_eq!(got[0].1, errored);
    assert_eq!(got[1].1, default);
    assert_eq!(got[2].1, scripted);
    assert_eq!(got[3].1, default);
    assert_eq!(got[1].1["message"]["content"][0]["text"], answer);

    // A canceled batch still cancels its unscripted items, and one that ran before the cancel gets the default.
    double.with(|s| {
        s.polls_before_end = 1;
        s.ran_before_cancel = vec!["ran".into()];
    });
    let batch = submit(&double, &["ran", "stopped", "scripted"]).await;
    let path = format!("/v1/messages/batches/{batch}/cancel");
    assert_eq!(send(double.addr, "POST", &path, "").await.0, 200);
    let got = results(&double, &batch).await;
    assert_eq!(
        got,
        [
            ("ran".to_string(), default),
            ("stopped".to_string(), json!({"type": "canceled"})),
            ("scripted".to_string(), scripted),
        ]
    );
    double.stop();
    std::fs::remove_file(&file).expect("remove the scratch file");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_default_result_that_is_not_json_or_not_there_is_refused_and_changes_nothing() {
    let double = ModelDouble::start().await;
    double
        .load_default_result("{\"risk\": \"low\"}")
        .expect("the default result loads");

    let bad = double
        .load_default_result("{\n  \"risk\": low\n}")
        .expect_err("not JSON");
    assert_eq!(bad.line, 2, "{bad}");
    assert!(bad.reason.starts_with("default result: "), "{bad}");

    let missing = PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("no-such-default-result.json");
    let gone = double
        .load_default_result_file(&missing)
        .expect_err("no such file");
    assert_eq!(gone.line, 0, "{gone}");
    assert!(
        gone.reason.contains("no-such-default-result.json"),
        "{gone}"
    );

    let batch = submit(&double, &["a"]).await;
    let got = results(&double, &batch).await;
    assert_eq!(
        got[0].1["message"]["content"][0]["text"],
        "{\"risk\": \"low\"}"
    );
    double.stop();
}
