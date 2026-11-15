//! A local payment provider for tests that run the real Platform binary: an HTTP server on loopback that
//! speaks the contract in `src/payment_http.rs`. It opens sessions and verifies the instrument tokens the test
//! tells it about. It names no vendor, needs no network and no account. This is the fixture tier of evidence.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{json, Value};

pub const NAME: &str = "fixture";

pub struct Provider {
    url: String,
    notice_key: String,
    instruments: Arc<Mutex<HashMap<String, String>>>,
}

impl Provider {
    pub fn start() -> Provider {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let instruments = Arc::new(Mutex::new(HashMap::new()));
        let shared = instruments.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(stream, &shared);
            }
        });
        // The notice key is never used to sign here: these tests settle nothing.
        let key = melt_auth::token::generate_signing_key().unwrap();
        let notice_key =
            URL_SAFE_NO_PAD.encode(key.verifying_key().to_sec1_point(false).as_bytes());
        Provider {
            url,
            notice_key,
            instruments,
        }
    }

    /// Point `cmd` (the Platform binary) at this provider.
    pub fn configure(&self, cmd: &mut Command) {
        cmd.env("PLATFORM_PAYMENT_PROVIDER_URL", &self.url)
            .env("PLATFORM_PAYMENT_PROVIDER_NAME", NAME)
            .env("PLATFORM_PAYMENT_NOTICE_KEY", &self.notice_key);
    }

    /// The payer's instrument is verified: `token` now verifies as `instrument_id`.
    pub fn verify_token(&self, token: &str, instrument_id: &str) {
        self.instruments
            .lock()
            .unwrap()
            .insert(token.into(), instrument_id.into());
    }
}

fn serve(stream: TcpStream, instruments: &Mutex<HashMap<String, String>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let route = line.trim().to_string();
    let mut length = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let doc: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (status, answer) = if route.starts_with("POST /instruments/verify ") {
        let found = doc["token"]
            .as_str()
            .and_then(|t| instruments.lock().unwrap().get(t).cloned());
        (
            "200 OK",
            match found {
                Some(id) => json!({"verified": true, "instrument_id": id}),
                None => json!({"verified": false}),
            }
            .to_string(),
        )
    } else if route.starts_with("POST /sessions ") {
        let id = format!("fx-{}", doc["payment_id"].as_str().unwrap_or("?"));
        (
            "200 OK",
            json!({"session_id": id, "pay_url": format!("https://pay.invalid/{id}")}).to_string(),
        )
    } else {
        ("404 Not Found", String::new())
    };
    let mut out = stream;
    let _ = write!(
        out,
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
    );
}
