//! `fetch_item`: one item's body by URL under the source's retry policy (ETL-P-004) and a byte cap (ETL-D-005),
//! against an in-process HTTP/1.1 server on 127.0.0.1. No database: these tests build without `store`.
//!
//! The waits between tries run on a test clock (`ItemFetcher::with_sleep`), which records each wait and spends none,
//! so a `Retry-After` of seconds is checked without the test waiting for it.

use melt_core::Redacted;
use melt_etl::http::{
    fetch_item, HttpApiConfig, HttpApiSource, IdentitySource, ItemBody, ItemFetcher,
};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "tok-ITEM-SECRET-4d2";
const MAX_ATTEMPTS: u32 = 3;

/// What the server does with one request.
#[derive(Clone, Debug)]
enum Reply {
    /// A status with a small body, and a `Retry-After` when given.
    Status(u16, Option<&'static str>),
    /// 200 with this body and its `Content-Length`.
    Body(Vec<u8>),
    /// Read the request and say nothing for this long, then close.
    Stall(Duration),
    /// 200 with a chunked body that never ends, written until the client goes away.
    Endless,
    /// 200 declaring this `Content-Length`, then a little of the body, then silence.
    Declared(u64),
}

#[derive(Default)]
struct State {
    script: VecDeque<Reply>,
    /// Served once the script is empty.
    always: Option<Reply>,
    requests: usize,
    auth: Vec<Option<String>>,
    /// Bytes of body written by `Endless`, and whether it stopped because the client went away.
    endless_written: usize,
    endless_stopped: bool,
}

struct Server {
    addr: SocketAddr,
    st: Arc<Mutex<State>>,
}

/// `Endless` gives up on its own past this many bytes, so a client that reads everything still ends the test.
const ENDLESS_LIMIT: usize = 256 * 1024 * 1024;

impl Server {
    fn new(script: Vec<Reply>, always: Option<Reply>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::new(Mutex::new(State {
            script: script.into(),
            always,
            ..State::default()
        }));
        let shared = st.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { return };
                let st = shared.clone();
                std::thread::spawn(move || serve(conn, st));
            }
        });
        Server { addr, st }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn requests(&self) -> usize {
        self.st.lock().unwrap().requests
    }
}

fn read_head(conn: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        match conn.read(&mut byte) {
            Ok(1) => buf.push(byte[0]),
            _ => return None,
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn serve(mut conn: TcpStream, st: Arc<Mutex<State>>) {
    let Some(head) = read_head(&mut conn) else {
        return;
    };
    let auth = head
        .lines()
        .find_map(|l| {
            l.strip_prefix("authorization: ")
                .or_else(|| l.strip_prefix("Authorization: "))
        })
        .map(str::to_owned);
    let reply = {
        let mut s = st.lock().unwrap();
        s.requests += 1;
        s.auth.push(auth);
        s.script
            .pop_front()
            .or_else(|| s.always.clone())
            .unwrap_or(Reply::Status(500, None))
    };
    match reply {
        Reply::Status(code, retry_after) => {
            let ra = retry_after
                .map(|v| format!("retry-after: {v}\r\n"))
                .unwrap_or_default();
            let _ = write!(
                conn,
                "HTTP/1.1 {code} X\r\n{ra}content-length: 2\r\nconnection: close\r\n\r\nno"
            );
        }
        Reply::Body(body) => {
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = conn.write_all(&body);
        }
        Reply::Stall(d) => std::thread::sleep(d),
        Reply::Endless => {
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
            );
            let chunk = vec![b'x'; 64 * 1024];
            let mut written = 0usize;
            let mut stopped = false;
            while written < ENDLESS_LIMIT {
                let frame = [
                    format!("{:x}\r\n", chunk.len()).as_bytes(),
                    &chunk[..],
                    b"\r\n",
                ]
                .concat();
                if conn.write_all(&frame).is_err() {
                    stopped = true;
                    break;
                }
                written += chunk.len();
            }
            let mut s = st.lock().unwrap();
            s.endless_written = written;
            s.endless_stopped = stopped;
        }
        Reply::Declared(len) => {
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nconnection: close\r\n\r\nabc"
            );
            std::thread::sleep(Duration::from_secs(5));
        }
    }
    let _ = conn.flush();
}

fn cfg(server: &Server) -> HttpApiConfig {
    HttpApiConfig {
        bearer: Some(Redacted::new(TOKEN.into())),
        max_attempts: MAX_ATTEMPTS,
        backoff_base: Duration::from_millis(10),
        backoff_cap: Duration::from_secs(30),
        timeout: Duration::from_secs(5),
        ..HttpApiConfig::new(
            "docs",
            &server.url("/items"),
            IdentitySource::Fixed("v1".into()),
        )
    }
}

type Clock = Arc<Mutex<Vec<Duration>>>;

/// A fetcher whose waits are recorded on a test clock and never spent.
fn fetcher(c: &HttpApiConfig) -> (ItemFetcher, Clock) {
    let clock: Clock = Arc::default();
    let rec = clock.clone();
    let f = ItemFetcher::new(c)
        .unwrap()
        .with_sleep(move |d| rec.lock().unwrap().push(d));
    (f, clock)
}

fn waits(clock: &Clock) -> Vec<Duration> {
    clock.lock().unwrap().clone()
}

#[test]
fn a_429_with_retry_after_is_retried_once_after_waiting_at_least_retry_after() {
    let s = Server::new(
        vec![
            Reply::Status(429, Some("2")),
            Reply::Body(b"the body".to_vec()),
        ],
        None,
    );
    let (f, clock) = fetcher(&cfg(&s));
    let got = f.fetch_item(&s.url("/items/1/body"), 1024);
    assert_eq!(got, ItemBody::Fetched(b"the body"[..].into()));
    assert_eq!(s.requests(), 2, "one retry");
    let w = waits(&clock);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0] >= Duration::from_secs(2),
        "the wait honours Retry-After, not the 10ms backoff: {w:?}"
    );
}

#[test]
fn a_503_is_retried_with_backoff_until_the_bound_then_fails() {
    let s = Server::new(vec![], Some(Reply::Status(503, None)));
    let (f, clock) = fetcher(&cfg(&s));
    match f.fetch_item(&s.url("/items/1/body"), 1024) {
        ItemBody::Failed(reason) => {
            assert!(reason.contains("retry bound"), "{reason}");
            assert!(reason.contains("503"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        s.requests(),
        MAX_ATTEMPTS as usize,
        "the first try plus the retries the bound allows, and not one more"
    );
    assert_eq!(
        waits(&clock),
        [Duration::from_millis(10), Duration::from_millis(20)],
        "the backoff doubles between tries"
    );
}

#[test]
fn a_404_fails_after_one_attempt_with_no_retry() {
    let s = Server::new(vec![], Some(Reply::Status(404, None)));
    let (f, clock) = fetcher(&cfg(&s));
    match f.fetch_item(&s.url("/items/1/body"), 1024) {
        ItemBody::Failed(reason) => assert!(reason.contains("404"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(s.requests(), 1, "a 404 is never retried");
    assert!(waits(&clock).is_empty());
}

#[test]
fn other_4xx_statuses_fail_at_once_too() {
    for code in [400u16, 401, 403, 410] {
        let s = Server::new(vec![], Some(Reply::Status(code, Some("1"))));
        let (f, clock) = fetcher(&cfg(&s));
        assert!(
            matches!(f.fetch_item(&s.url("/x"), 1024), ItemBody::Failed(r) if r.contains(&code.to_string())),
            "{code}"
        );
        assert_eq!(s.requests(), 1, "{code} is not retried");
        assert!(waits(&clock).is_empty());
    }
}

#[test]
fn a_timeout_is_retried_and_the_next_try_succeeds() {
    let s = Server::new(
        vec![
            Reply::Stall(Duration::from_secs(3)),
            Reply::Body(b"late".to_vec()),
        ],
        None,
    );
    let c = HttpApiConfig {
        timeout: Duration::from_millis(400),
        ..cfg(&s)
    };
    let (f, clock) = fetcher(&c);
    let got = f.fetch_item(&s.url("/items/1/body"), 1024);
    assert_eq!(got, ItemBody::Fetched(b"late"[..].into()));
    assert_eq!(s.requests(), 2);
    assert_eq!(waits(&clock), [Duration::from_millis(10)]);
}

#[test]
fn a_streamed_body_over_the_cap_is_over_cap_and_its_read_is_bounded() {
    let s = Server::new(vec![Reply::Endless], None);
    let (f, clock) = fetcher(&cfg(&s));
    let started = Instant::now();
    let got = f.fetch_item(&s.url("/items/1/body"), 4096);
    assert_eq!(got, ItemBody::OverCap(None));
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the read stops at the cap, not at the deadline"
    );
    assert_eq!(s.requests(), 1, "over the cap is never retried");
    assert!(waits(&clock).is_empty());
    drop(f);
    // The server writes until the client hangs up. A client that read the whole body would let it reach the limit.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = s.st.lock().unwrap();
        if st.endless_stopped {
            assert!(
                st.endless_written < ENDLESS_LIMIT / 4,
                "the client stopped reading early: {} bytes written",
                st.endless_written
            );
            break;
        }
        drop(st);
        assert!(Instant::now() < deadline, "the client never hung up");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_declared_length_over_the_cap_is_over_cap_before_the_body_is_read() {
    let s = Server::new(vec![Reply::Declared(50 * 1024 * 1024)], None);
    let (f, _clock) = fetcher(&cfg(&s));
    let started = Instant::now();
    assert_eq!(
        f.fetch_item(&s.url("/items/1/body"), 4096),
        ItemBody::OverCap(Some(50 * 1024 * 1024))
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the body was not waited for"
    );
    assert_eq!(s.requests(), 1);
}

#[test]
fn a_body_at_the_cap_is_fetched_whole_with_the_bearer() {
    let body = vec![b'b'; 4096];
    let s = Server::new(vec![Reply::Body(body.clone())], None);
    let (f, _clock) = fetcher(&cfg(&s));
    assert_eq!(
        f.fetch_item(&s.url("/items/1/body"), 4096),
        ItemBody::Fetched(body.into())
    );
    let auth = s.st.lock().unwrap().auth.clone();
    assert_eq!(auth, [Some(format!("Bearer {TOKEN}"))]);
}

#[test]
fn a_url_outside_the_source_trust_rule_fails_with_no_request() {
    let s = Server::new(vec![], Some(Reply::Body(b"x".to_vec())));
    let (f, _clock) = fetcher(&cfg(&s));
    for url in [
        "http://api.example.com/items/1",
        "https://api.example.com/items/1",
        "ftp://127.0.0.1/x",
        "",
    ] {
        assert!(
            matches!(f.fetch_item(url, 1024), ItemBody::Failed(_)),
            "{url:?}"
        );
    }
    assert_eq!(s.requests(), 0);
}

#[test]
fn the_source_and_the_one_off_call_share_the_same_policy() {
    let s = Server::new(
        vec![Reply::Status(502, None), Reply::Body(b"ok".to_vec())],
        None,
    );
    let clock: Clock = Arc::default();
    let rec = clock.clone();
    let src = HttpApiSource::new(cfg(&s))
        .unwrap()
        .with_sleep(move |d| rec.lock().unwrap().push(d));
    assert_eq!(
        src.fetch_item(&s.url("/items/1/body"), 16),
        ItemBody::Fetched(b"ok"[..].into())
    );
    assert_eq!(waits(&clock), [Duration::from_millis(10)]);

    let one = Server::new(vec![Reply::Status(404, None)], None);
    assert!(matches!(
        fetch_item(&cfg(&one), &one.url("/items/1/body"), 16),
        ItemBody::Failed(_)
    ));
    assert_eq!(one.requests(), 1);
    let refused = HttpApiConfig {
        max_attempts: 0,
        ..cfg(&one)
    };
    assert!(
        matches!(fetch_item(&refused, &one.url("/x"), 16), ItemBody::Failed(r) if r.contains("max_attempts"))
    );
}
