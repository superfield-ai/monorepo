//! Tests for the bought transport: the WebSocket handshake, framing, and the
//! HTTP call to Chromium's /json/list. Each test runs a local server on
//! loopback, so no browser is needed.
//!
//! The servers below write raw HTTP on purpose. They are test fixtures that
//! play a broken or a plain server. The client under test never hand-writes
//! HTTP or WebSocket.

use crate::launch::fetch_ws_url;
use crate::transport::{CdpClient, WebSocket};
use base64::Engine as _;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// What the fake handshake server puts in Sec-WebSocket-Accept.
#[derive(Clone, Copy)]
enum Accept {
    /// The value RFC 6455 derives from the client's key.
    Matching,
    /// A well-formed value for some other key.
    Wrong,
    /// No Sec-WebSocket-Accept header at all.
    Missing,
}

/// Read one HTTP request head, up to the blank line.
fn read_head(stream: &mut TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

/// A server that answers `connections` WebSocket handshakes with 101 and the
/// chosen Sec-WebSocket-Accept. It sends each client key it sees on the channel.
fn handshake_server(accept: Accept, connections: usize) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (keys, rx) = mpsc::channel();
    thread::spawn(move || {
        for _ in 0..connections {
            let (mut stream, _) = listener.accept().unwrap();
            let head = read_head(&mut stream);
            let key = header(&head, "Sec-WebSocket-Key").unwrap_or_default();
            let accept_line = match accept {
                Accept::Matching => format!(
                    "Sec-WebSocket-Accept: {}\r\n",
                    tungstenite::handshake::derive_accept_key(key.as_bytes())
                ),
                // The accept value for RFC 6455's sample key. It is right for
                // that key and wrong for any random one.
                Accept::Wrong => "Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n".into(),
                Accept::Missing => String::new(),
            };
            let _ = keys.send(key);
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n{}\r\n",
                    accept_line
                )
                .as_bytes(),
            );
            // Hold the socket until the client hangs up.
            let mut sink = [0u8; 64];
            while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
        }
    });
    (format!("ws://127.0.0.1:{}/devtools/page/test", port), rx)
}

#[test]
fn refuses_a_wrong_sec_websocket_accept() {
    let (url, _keys) = handshake_server(Accept::Wrong, 1);
    let err = WebSocket::connect(&url)
        .err()
        .expect("the client accepted a server whose Sec-WebSocket-Accept is wrong");
    assert!(
        err.contains("Sec-WebSocket-Accept"),
        "unexpected error: {}",
        err
    );
}

#[test]
fn refuses_a_missing_sec_websocket_accept() {
    let (url, _keys) = handshake_server(Accept::Missing, 1);
    let err = WebSocket::connect(&url)
        .err()
        .expect("the client accepted a server that sent no Sec-WebSocket-Accept");
    assert!(
        err.contains("Sec-WebSocket-Accept"),
        "unexpected error: {}",
        err
    );
}

/// The control for the two refusals: the same server with the right value
/// is accepted. So the refusals come from the accept value alone.
#[test]
fn accepts_the_matching_sec_websocket_accept() {
    let (url, _keys) = handshake_server(Accept::Matching, 1);
    WebSocket::connect(&url).expect("the client refused a correct handshake");
}

#[test]
fn each_connection_sends_a_fresh_random_key() {
    let (url, keys) = handshake_server(Accept::Matching, 2);
    // The fixture serves one connection at a time, so each one closes first.
    drop(WebSocket::connect(&url).unwrap());
    drop(WebSocket::connect(&url).unwrap());
    let a = keys.recv_timeout(Duration::from_secs(5)).unwrap();
    let b = keys.recv_timeout(Duration::from_secs(5)).unwrap();
    for key in [&a, &b] {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(key)
            .expect("Sec-WebSocket-Key is not base64");
        assert_eq!(raw.len(), 16, "Sec-WebSocket-Key must be 16 bytes");
        assert_ne!(
            key.as_str(),
            "dGhlIHNhbXBsZSBub25jZQ==",
            "the RFC sample key is fixed"
        );
    }
    assert_ne!(a, b, "two connections sent the same Sec-WebSocket-Key");
}

/// A real WebSocket server echoes text back. One message is larger than
/// 64 KiB, so it needs the 8-byte length form.
#[test]
fn echoes_text_through_a_real_websocket_server() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut server = tungstenite::accept(stream).unwrap();
        while let Ok(msg) = server.read() {
            if msg.is_text() {
                server.send(msg).unwrap();
            }
        }
    });
    let mut ws = WebSocket::connect(&format!("ws://127.0.0.1:{}/", port)).unwrap();
    let big = "x".repeat(200 * 1024);
    for text in ["{\"id\":1}", "", big.as_str()] {
        ws.send_text(text).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let echoed = loop {
            assert!(Instant::now() < deadline, "no echo arrived");
            if let Some(t) = ws.read_text(Duration::from_millis(100)).unwrap() {
                break t;
            }
        };
        assert_eq!(echoed.len(), text.len());
        assert_eq!(echoed, text);
    }
}

/// Chromium's /json/list read through `ureq`. The fixture uses chunked
/// transfer encoding, which a client that only splits on the blank line
/// cannot read.
#[test]
fn reads_the_json_list_through_ureq() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = format!(
        "[{{\"type\":\"page\",\"url\":\"about:blank\",\"webSocketDebuggerUrl\":\"ws://127.0.0.1:{}/devtools/page/ABC\"}}]",
        port
    );
    let (paths, rx) = mpsc::channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let head = read_head(&mut stream);
        let _ = paths.send(head.lines().next().unwrap_or_default().to_string());
        let (one, two) = body.split_at(body.len() / 2);
        let _ = stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                one.len(),
                one,
                two.len(),
                two
            )
            .as_bytes(),
        );
    });
    let ws = fetch_ws_url(port, "http://127.0.0.1:8000/index.html").unwrap();
    assert_eq!(ws, format!("ws://127.0.0.1:{}/devtools/page/ABC", port));
    let request_line = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        request_line.starts_with("GET /json/list "),
        "request line: {}",
        request_line
    );
}

/// A fake CDP peer that answers the first command after `delay`.
fn slow_cdp_peer(delay: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut server = tungstenite::accept(stream).unwrap();
        while let Ok(msg) = server.read() {
            if let tungstenite::Message::Text(text) = msg {
                let v: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                thread::sleep(delay);
                let reply = format!("{{\"id\":{},\"result\":{{}}}}", v["id"]);
                let _ = server.send(tungstenite::Message::text(reply));
            }
        }
    });
    format!("ws://127.0.0.1:{}/", port)
}

/// The default limit holds on a host where the browser answers 7 s late.
#[test]
fn a_reply_seven_seconds_late_passes_with_a_thirty_second_limit() {
    let mut ws = WebSocket::connect(&slow_cdp_peer(Duration::from_secs(7))).unwrap();
    ws.call_timeout = Duration::from_secs(30);
    let started = Instant::now();
    CdpClient::new(&mut ws)
        .call("Page.captureScreenshot", "{}")
        .expect("a reply inside the limit succeeds");
    assert!(started.elapsed() >= Duration::from_secs(7));
}

/// A short limit fails, and the error names the method, the wait, and the limit.
#[test]
fn a_timeout_names_the_method_the_elapsed_time_and_the_limit() {
    let mut ws = WebSocket::connect(&slow_cdp_peer(Duration::from_secs(7))).unwrap();
    ws.call_timeout = Duration::from_secs(1);
    let err = CdpClient::new(&mut ws)
        .call("Page.captureScreenshot", "{}")
        .unwrap_err();
    assert!(err.contains("cdp response timeout"), "{err}");
    assert!(err.contains("Page.captureScreenshot"), "{err}");
    assert!(err.contains("no reply after 1."), "{err}");
    assert!(err.contains("limit 1.0s"), "{err}");
}

#[test]
fn the_default_call_timeout_is_thirty_seconds() {
    let mut ws = WebSocket::connect(&slow_cdp_peer(Duration::ZERO)).unwrap();
    assert_eq!(ws.call_timeout, crate::transport::DEFAULT_CALL_TIMEOUT);
    assert_eq!(ws.call_timeout, Duration::from_secs(30));
    ws.call_timeout = Duration::from_secs(1);
}
