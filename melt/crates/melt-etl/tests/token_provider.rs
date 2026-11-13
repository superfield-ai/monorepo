//! The HTTP API source and `fetch_item` under a `melt_http::TokenProvider`: a 401 to a stale token calls
//! `invalidate()` and retries that request once with a fresh token; a second 401 fails and is never retried again.
//! Against an in-process HTTP/1.1 server on 127.0.0.1 that accepts one token at a time. No database: these tests
//! build without `store`. The runner side (nothing committed for the failed page) is in `tests/http_api.rs`.

use melt_core::Redacted;
use melt_etl::http::{HttpApiConfig, HttpApiSource, IdentitySource, ItemBody, ItemFetcher};
use melt_etl::{Cursor, Source, SourceError};
use melt_http::{AccessToken, TokenFuture, TokenProvider};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CANARY: &str = "tok-ETL-CANARY-3e9a";

/// A provider whose token changes on each `invalidate()`: `<prefix>-1`, then `<prefix>-2`, and so on.
#[derive(Default)]
struct Rotating {
    generation: AtomicUsize,
    issued: AtomicUsize,
    invalidated: AtomicUsize,
}

impl std::fmt::Debug for Rotating {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Rotating")
    }
}

impl Rotating {
    fn current(&self) -> String {
        format!("{CANARY}-{}", self.generation.load(Ordering::SeqCst) + 1)
    }
}

impl TokenProvider for Rotating {
    fn token(&self) -> TokenFuture<'_> {
        self.issued.fetch_add(1, Ordering::SeqCst);
        let t = self.current();
        Box::pin(async move { Ok(AccessToken::new(t)) })
    }

    fn invalidate(&self) {
        self.invalidated.fetch_add(1, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct State {
    /// The one `Authorization` value answered 200. Every other one is answered 401.
    valid: String,
    auths: Vec<Option<String>>,
}

struct Api {
    addr: SocketAddr,
    st: Arc<Mutex<State>>,
}

impl Api {
    fn new(valid: &str) -> Api {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::new(Mutex::new(State {
            valid: format!("Bearer {valid}"),
            ..State::default()
        }));
        let shared = st.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = shared.clone();
                std::thread::spawn(move || serve(stream, &st));
            }
        });
        Api { addr, st }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn auths(&self) -> Vec<Option<String>> {
        self.st.lock().unwrap().auths.clone()
    }
}

fn serve(mut stream: TcpStream, st: &Mutex<State>) {
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&head).to_string();
    let auth = text
        .split("\r\n")
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.trim().to_string());
    let ok = {
        let mut s = st.lock().unwrap();
        s.auths.push(auth.clone());
        auth.as_deref() == Some(s.valid.as_str())
    };
    let (status, body) = if ok {
        (200, r#"[{"id":"a","position":1},{"id":"b","position":2}]"#)
    } else {
        (401, r#"{"error":"invalid_token"}"#)
    };
    let out = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(out.as_bytes());
}

fn cfg(api: &Api, provider: Option<Arc<dyn TokenProvider>>) -> HttpApiConfig {
    HttpApiConfig {
        token_provider: provider,
        timeout: Duration::from_secs(10),
        max_attempts: 3,
        backoff_base: Duration::from_millis(1),
        backoff_cap: Duration::from_millis(5),
        ..HttpApiConfig::new(
            "docs",
            &api.url("/items"),
            IdentitySource::Fixed("v1".into()),
        )
    }
}

#[test]
fn a_stale_token_is_invalidated_and_the_page_succeeds_once_with_a_fresh_one() {
    let p = Arc::new(Rotating::default());
    let api = Api::new(&format!("{CANARY}-2"));
    let mut src = HttpApiSource::new(cfg(&api, Some(p.clone()))).unwrap();
    src.identity().unwrap();
    let got = src.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(
        api.auths(),
        [
            Some(format!("Bearer {CANARY}-1")),
            Some(format!("Bearer {CANARY}-2"))
        ],
        "one 401 with the stale token, then one request with the fresh one"
    );
    assert_eq!(p.invalidated.load(Ordering::SeqCst), 1);
    // The fresh token stays in use: the next page needs no refresh.
    src.fetch_after(Cursor::START, 10).unwrap();
    assert_eq!(api.auths().len(), 3);
    assert_eq!(p.invalidated.load(Ordering::SeqCst), 1);
}

#[test]
fn an_api_that_always_answers_401_fails_after_exactly_one_retry() {
    let p = Arc::new(Rotating::default());
    let api = Api::new("never-valid");
    let mut src = HttpApiSource::new(cfg(&api, Some(p.clone()))).unwrap();
    src.identity().unwrap();
    match src.fetch_after(Cursor::START, 10) {
        Err(SourceError::Unavailable(m)) => {
            assert!(m.contains("401"), "{m}");
            assert!(!m.contains(CANARY), "{m}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(api.auths().len(), 2, "the first try and exactly one retry");
    assert_eq!(p.invalidated.load(Ordering::SeqCst), 1);
}

#[test]
fn fetch_item_retries_a_stale_token_once_and_fails_on_a_second_401() {
    let p = Arc::new(Rotating::default());
    let api = Api::new(&format!("{CANARY}-2"));
    let f = ItemFetcher::new(&cfg(&api, Some(p.clone()))).unwrap();
    assert!(matches!(
        f.fetch_item(&api.url("/item/a"), 1024),
        ItemBody::Fetched(_)
    ));
    assert_eq!(api.auths().len(), 2);

    let p = Arc::new(Rotating::default());
    let api = Api::new("never-valid");
    let f = ItemFetcher::new(&cfg(&api, Some(p.clone()))).unwrap();
    match f.fetch_item(&api.url("/item/a"), 1024) {
        ItemBody::Failed(m) => {
            assert!(m.contains("401"), "{m}");
            assert!(!m.contains(CANARY), "{m}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(api.auths().len(), 2, "never retried again");
    assert_eq!(p.invalidated.load(Ordering::SeqCst), 1);
}

#[test]
fn a_fixed_bearer_keeps_working_and_its_401_is_not_retried() {
    let api = Api::new("tok-fixed");
    let mut src = HttpApiSource::new(HttpApiConfig {
        bearer: Some(Redacted::new("tok-fixed".into())),
        ..cfg(&api, None)
    })
    .unwrap();
    src.identity().unwrap();
    assert_eq!(src.fetch_after(Cursor::START, 10).unwrap().len(), 2);
    assert_eq!(api.auths(), [Some("Bearer tok-fixed".to_string())]);

    let api = Api::new("another-token");
    let mut src = HttpApiSource::new(HttpApiConfig {
        bearer: Some(Redacted::new("tok-fixed".into())),
        ..cfg(&api, None)
    })
    .unwrap();
    src.identity().unwrap();
    assert!(matches!(
        src.fetch_after(Cursor::START, 10),
        Err(SourceError::Unavailable(m)) if m.contains("HTTP 401, which is not retried")
    ));
    assert_eq!(
        api.auths().len(),
        1,
        "a fixed token cannot refresh, so no retry"
    );
}

#[test]
fn a_config_with_both_a_bearer_and_a_provider_is_refused() {
    let api = Api::new("x");
    let e = HttpApiSource::new(HttpApiConfig {
        bearer: Some(Redacted::new("tok-fixed".into())),
        ..cfg(&api, Some(Arc::new(Rotating::default())))
    })
    .unwrap_err();
    assert!(e.contains("not both"), "{e}");
    assert!(api.auths().is_empty());
}

#[test]
fn canary_the_provider_token_never_shows_in_debug_or_errors() {
    let p = Arc::new(Rotating::default());
    let api = Api::new("never-valid");
    let mut src = HttpApiSource::new(cfg(&api, Some(p.clone()))).unwrap();
    let f = ItemFetcher::new(&cfg(&api, Some(p))).unwrap();
    let mut shown = vec![format!("{src:?}"), format!("{f:?}")];
    src.identity().unwrap();
    let e = src.fetch_after(Cursor::START, 10).unwrap_err();
    shown.push(format!("{e} {e:?}"));
    shown.push(format!("{:?}", f.fetch_item(&api.url("/item/a"), 1024)));
    let all = shown.join("\n");
    assert!(!all.contains(CANARY), "{all}");
}
