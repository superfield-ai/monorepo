//! `fetch_content`: one file's body through a URL that redirects once to a pre-authenticated download host, such as
//! Microsoft Graph's `/drives/{drive}/items/{item}/content`, which answers 302 to a short-lived URL on another host.
//!
//! Two (or three) in-process HTTP/1.1 servers on 127.0.0.1 stand for the API and the download host. Each records the
//! path and the `Authorization` header of every request, so a test sees which host got the bearer token. The waits
//! between tries run on a test clock (`ItemFetcher::with_sleep`). No database: these tests build without `store`.

use melt_core::Redacted;
use melt_etl::graph::{GraphDeltaConfig, GraphDeltaSource};
use melt_etl::http::{HttpApiConfig, IdentitySource, ItemBody, ItemFetcher};
use melt_etl::source::token_digest;
use melt_http::StaticToken;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOKEN: &str = "tok-REDIRECT-SECRET-7f1";
const BEARER: &str = "Bearer tok-REDIRECT-SECRET-7f1";
const MAX_ATTEMPTS: u32 = 3;
const REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];

/// What a server does with one request.
#[derive(Clone, Debug)]
enum Reply {
    /// A status with a small body, and a `Retry-After` when given.
    Status(u16, Option<&'static str>),
    /// 200 with this body and its `Content-Length`.
    Body(Vec<u8>),
    /// A redirect status with this `Location`, or with none.
    Redirect(u16, Option<String>),
}

#[derive(Default)]
struct State {
    script: VecDeque<Reply>,
    /// Served once the script is empty.
    always: Option<Reply>,
    paths: Vec<String>,
    auth: Vec<Option<String>>,
}

struct Server {
    addr: SocketAddr,
    st: Arc<Mutex<State>>,
}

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
        self.st.lock().unwrap().paths.len()
    }

    fn paths(&self) -> Vec<String> {
        self.st.lock().unwrap().paths.clone()
    }

    fn auth(&self) -> Vec<Option<String>> {
        self.st.lock().unwrap().auth.clone()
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
    let path = head
        .lines()
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .unwrap_or_default()
        .to_owned();
    let auth = head
        .lines()
        .find_map(|l| {
            l.strip_prefix("authorization: ")
                .or_else(|| l.strip_prefix("Authorization: "))
        })
        .map(str::to_owned);
    let reply = {
        let mut s = st.lock().unwrap();
        s.paths.push(path);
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
        Reply::Redirect(code, location) => {
            let loc = location
                .map(|l| format!("location: {l}\r\n"))
                .unwrap_or_default();
            let _ = write!(
                conn,
                "HTTP/1.1 {code} Moved\r\n{loc}content-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    }
    let _ = conn.flush();
}

fn cfg(api: &Server) -> HttpApiConfig {
    HttpApiConfig {
        bearer: Some(Redacted::new(TOKEN.into())),
        max_attempts: MAX_ATTEMPTS,
        backoff_base: Duration::from_millis(10),
        backoff_cap: Duration::from_secs(30),
        timeout: Duration::from_secs(5),
        ..HttpApiConfig::new(
            "files",
            &api.url("/items"),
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

fn failed(got: ItemBody) -> String {
    match got {
        ItemBody::Failed(reason) => reason,
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[test]
fn a_302_is_followed_once_and_the_download_host_never_sees_the_bearer() {
    let dl = Server::new(vec![Reply::Body(b"the file".to_vec())], None);
    let location = dl.url("/download/sealed?tempauth=abc");
    let api = Server::new(vec![Reply::Redirect(302, Some(location))], None);
    let (f, clock) = fetcher(&cfg(&api));

    let got = f.fetch_content(&api.url("/drives/d/items/i/content"), 1024);

    assert_eq!(got, ItemBody::Fetched(b"the file"[..].into()));
    assert_eq!(
        api.auth(),
        [Some(BEARER.to_string())],
        "the API saw the bearer"
    );
    assert_eq!(
        dl.auth(),
        [None],
        "the download host saw no Authorization header"
    );
    assert_eq!(dl.paths(), ["/download/sealed?tempauth=abc"]);
    assert!(clock.lock().unwrap().is_empty(), "no wait: nothing failed");

    // Every redirect status is followed the same way.
    for code in REDIRECTS {
        let dl = Server::new(vec![Reply::Body(b"ok".to_vec())], None);
        let api = Server::new(vec![Reply::Redirect(code, Some(dl.url("/d")))], None);
        let (f, _) = fetcher(&cfg(&api));
        assert_eq!(
            f.fetch_content(&api.url("/c"), 1024),
            ItemBody::Fetched(b"ok"[..].into()),
            "{code}"
        );
        assert_eq!(api.auth(), [Some(BEARER.to_string())], "{code}");
        assert_eq!(dl.auth(), [None], "{code}");
    }
}

#[test]
fn a_second_redirect_is_failed_and_never_followed() {
    let third = Server::new(vec![], Some(Reply::Body(b"never".to_vec())));
    let dl = Server::new(
        vec![],
        Some(Reply::Redirect(302, Some(third.url("/again")))),
    );
    let api = Server::new(vec![Reply::Redirect(302, Some(dl.url("/download")))], None);
    let (f, _) = fetcher(&cfg(&api));

    let reason = failed(f.fetch_content(&api.url("/content"), 1024));

    assert!(reason.contains("302"), "{reason}");
    assert_eq!(api.requests(), 1);
    assert_eq!(
        dl.requests(),
        1,
        "one hop, and a redirect from it is not retried"
    );
    assert_eq!(third.requests(), 0, "the second redirect is never followed");
    assert_eq!(dl.auth(), [None]);
}

#[test]
fn a_location_outside_the_hop_rule_is_failed_with_no_request() {
    let dl = Server::new(vec![], Some(Reply::Body(b"never".to_vec())));
    let port = dl.addr.port();
    let cases: Vec<(&str, Option<String>, bool)> = vec![
        ("relative", Some("/download/x".into()), false),
        (
            "scheme-relative",
            Some(format!("//127.0.0.1:{port}/download/x")),
            false,
        ),
        ("missing", None, false),
        // The fetcher trusts the public roots, so https passes the trust rule: only the scheme rule refuses it.
        (
            "another scheme",
            Some(format!("https://127.0.0.1:{port}/download/x")),
            true,
        ),
        (
            "plain http off loopback",
            Some("http://download.example.com/x".into()),
            false,
        ),
    ];
    for (name, location, public_roots) in cases {
        let api = Server::new(vec![Reply::Redirect(302, location)], None);
        let c = HttpApiConfig {
            trust_public_roots: public_roots,
            ..cfg(&api)
        };
        let (f, clock) = fetcher(&c);
        let reason = failed(f.fetch_content(&api.url("/content"), 1024));
        assert!(!reason.is_empty(), "{name}");
        assert_eq!(
            api.requests(),
            1,
            "{name}: the redirect itself is not retried"
        );
        assert!(clock.lock().unwrap().is_empty(), "{name}");
    }
    assert_eq!(
        dl.requests(),
        0,
        "no Location outside the rule gets a request"
    );
}

#[test]
fn the_hop_keeps_the_retry_bound_and_the_byte_cap() {
    // A 503 then 200 from the download host is retried under the backoff.
    let dl = Server::new(
        vec![
            Reply::Status(503, Some("2")),
            Reply::Body(b"the file".to_vec()),
        ],
        None,
    );
    let api = Server::new(vec![Reply::Redirect(302, Some(dl.url("/d")))], None);
    let (f, clock) = fetcher(&cfg(&api));
    assert_eq!(
        f.fetch_content(&api.url("/c"), 1024),
        ItemBody::Fetched(b"the file"[..].into())
    );
    assert_eq!(
        api.requests(),
        1,
        "the API is asked once: the hop retries on its own"
    );
    assert_eq!(
        dl.auth(),
        [None, None],
        "no try of the hop carries the bearer"
    );
    let waits = clock.lock().unwrap().clone();
    assert_eq!(
        waits,
        [Duration::from_secs(2)],
        "Retry-After is honoured on the hop"
    );

    // A download host that keeps failing spends the bound and no more.
    let dl = Server::new(vec![], Some(Reply::Status(503, None)));
    let api = Server::new(vec![Reply::Redirect(302, Some(dl.url("/d")))], None);
    let (f, _) = fetcher(&cfg(&api));
    let reason = failed(f.fetch_content(&api.url("/c"), 1024));
    assert!(reason.contains("retry bound"), "{reason}");
    assert_eq!(dl.requests(), MAX_ATTEMPTS as usize);
    assert_eq!(api.requests(), 1);

    // A body over the cap from the download host is OverCap, and is not retried.
    let dl = Server::new(vec![], Some(Reply::Body(vec![b'x'; 100])));
    let api = Server::new(vec![Reply::Redirect(302, Some(dl.url("/d")))], None);
    let (f, _) = fetcher(&cfg(&api));
    assert_eq!(
        f.fetch_content(&api.url("/c"), 10),
        ItemBody::OverCap(Some(100))
    );
    assert_eq!(dl.requests(), 1);

    // A 401 from the download host is not the bearer's to fix: it fails at once.
    let dl = Server::new(vec![], Some(Reply::Status(401, None)));
    let api = Server::new(vec![Reply::Redirect(302, Some(dl.url("/d")))], None);
    let (f, _) = fetcher(&cfg(&api));
    assert!(failed(f.fetch_content(&api.url("/c"), 1024)).contains("401"));
    assert_eq!(dl.requests(), 1);
    assert_eq!(api.requests(), 1);
}

#[test]
fn a_failed_hop_names_only_the_digest_of_the_location() {
    const PATH: &str = "/download/SECRET-PATH-91c";
    const QUERY: &str = "tempauth=SECRET-QUERY-e40";
    let check = |name: &str, location: &str, reason: &str| {
        assert!(!reason.contains("SECRET-PATH"), "{name}: {reason}");
        assert!(!reason.contains("SECRET-QUERY"), "{name}: {reason}");
        assert!(!reason.contains(TOKEN), "{name}: {reason}");
        assert!(
            reason.contains(&token_digest(location)),
            "{name}: the reason names the digest: {reason}"
        );
    };

    // The download host fails: a second redirect, the retry bound, a 404.
    for (name, reply) in [
        (
            "second redirect",
            Reply::Redirect(302, Some("http://127.0.0.1:9/x".into())),
        ),
        ("retry bound", Reply::Status(503, None)),
        ("404", Reply::Status(404, None)),
    ] {
        let dl = Server::new(vec![], Some(reply));
        let location = dl.url(&format!("{PATH}?{QUERY}"));
        let api = Server::new(vec![Reply::Redirect(302, Some(location.clone()))], None);
        let (f, _) = fetcher(&cfg(&api));
        check(
            name,
            &location,
            &failed(f.fetch_content(&api.url("/c"), 1024)),
        );
    }

    // The Location is refused before any request.
    for (name, location, public_roots) in [
        ("relative", format!("{PATH}?{QUERY}"), false),
        (
            "another scheme",
            format!("https://127.0.0.1:9{PATH}?{QUERY}"),
            true,
        ),
        (
            "plain http off loopback",
            format!("http://download.example.com{PATH}?{QUERY}"),
            false,
        ),
        (
            "https without trust",
            format!("https://127.0.0.1:9{PATH}?{QUERY}"),
            false,
        ),
    ] {
        let api = Server::new(vec![Reply::Redirect(302, Some(location.clone()))], None);
        let c = HttpApiConfig {
            trust_public_roots: public_roots,
            ..cfg(&api)
        };
        let (f, _) = fetcher(&c);
        check(
            name,
            &location,
            &failed(f.fetch_content(&api.url("/c"), 1024)),
        );
    }
}

#[test]
fn graph_fetch_content_reads_a_drive_item_through_its_redirect() {
    let dl = Server::new(vec![Reply::Body(b"%PDF-1.7 bytes".to_vec())], None);
    let graph = Server::new(
        vec![Reply::Redirect(
            302,
            Some(dl.url("/personal/sealed?tempauth=x")),
        )],
        None,
    );
    let cfg = GraphDeltaConfig {
        max_attempts: MAX_ATTEMPTS,
        backoff_base: Duration::from_millis(10),
        timeout: Duration::from_secs(5),
        ..GraphDeltaConfig::new(
            "lib",
            &graph.url("/v1.0"),
            "b!drive",
            Arc::new(StaticToken::new(TOKEN.to_string())),
        )
    };
    let source = GraphDeltaSource::new(cfg).unwrap().with_sleep(|_| {});

    let got = source.fetch_content("01AB/C D", 1024);

    assert_eq!(got, ItemBody::Fetched(b"%PDF-1.7 bytes"[..].into()));
    assert_eq!(
        graph.paths(),
        ["/v1.0/drives/b!drive/items/01AB%2FC%20D/content"],
        "the item id is escaped as one path segment"
    );
    assert_eq!(
        graph.auth(),
        [Some(BEARER.to_string())],
        "Graph saw the provider's token"
    );
    assert_eq!(dl.auth(), [None], "the download host saw no bearer");
}

#[test]
fn fetch_item_still_fails_a_redirect() {
    for code in REDIRECTS {
        let dl = Server::new(vec![], Some(Reply::Body(b"never".to_vec())));
        let api = Server::new(vec![Reply::Redirect(code, Some(dl.url("/d")))], None);
        let (f, clock) = fetcher(&cfg(&api));
        let reason = failed(f.fetch_item(&api.url("/c"), 1024));
        assert!(reason.contains(&code.to_string()), "{code}: {reason}");
        assert_eq!(api.requests(), 1, "{code}: not retried");
        assert_eq!(
            dl.requests(),
            0,
            "{code}: fetch_item sends no second request"
        );
        assert!(clock.lock().unwrap().is_empty());
    }
}

// ---- through the relay (feature `melt-http-outside-egress-connects-through-relay-port`) ----------------------------

#[path = "../../melt-http/tests/relay_support/mod.rs"]
mod relay_support;

const RELAY_CHILD: &str =
    "a_302_through_the_relay_reaches_a_declared_file_host_and_never_an_undeclared_one";

/// Graph and its file host as outside `.test` hosts behind fastenv's relay, with `MELT_OUTSIDE_EGRESS` naming both.
/// The fetcher builds its own melt-http client, which reads the variable, so no config field routes it. A 302 to the
/// declared file host is followed over that host's own listen port with no `Authorization` header. A 302 to a host
/// the map does not name fails by `host:port` alone, never the `Location`'s path or its query token, and that host,
/// routed live in the relay's resolver, sees no connection. The child run is this test binary re-run with the
/// variable set (`relay_support::run_child`).
#[test]
fn a_302_through_the_relay_reaches_a_declared_file_host_and_never_an_undeclared_one() {
    use relay_support::{is_child, run_child, Pki, Relay, Reply as R, Seen, Server as S};
    if is_child(RELAY_CHILD) {
        return relay_child();
    }
    assert!(std::env::var_os("MELT_OUTSIDE_EGRESS").is_none());
    let pki = Pki::new("fetch-redirect-test-ca");
    let files = S::tls(
        &pki.leaf("files.share.test"),
        Arc::new(|_: &Seen| R::ok("the file")),
    );
    let undeclared = S::tls(
        &pki.leaf("undeclared.share.test"),
        Arc::new(|_: &Seen| R::ok("never")),
    );
    let to_files = format!(
        "https://files.share.test:{}/download/sealed?tempauth=abc",
        files.port()
    );
    let to_undeclared = format!(
        "https://undeclared.share.test:{}/download/SECRET-PATH-5d0?tempauth=SECRET-QUERY-a19",
        undeclared.port()
    );
    let graph = S::tls(
        &pki.leaf("graph.api.test"),
        Arc::new(move |s: &Seen| {
            if s.path.ends_with("/items/declared/content") {
                R::redirect(302, &to_files)
            } else {
                R::redirect(302, &to_undeclared)
            }
        }),
    );
    let relay = Relay::start(
        "fetch",
        &[
            ("graph.api.test", graph.addr),
            ("files.share.test", files.addr),
        ],
        &[("undeclared.share.test", undeclared.addr)],
    );
    run_child(
        RELAY_CHILD,
        &[
            ("MELT_OUTSIDE_EGRESS", relay.map_text()),
            ("OE_CA", pki.ca_pem.clone()),
            (
                "OE_GRAPH",
                format!("https://graph.api.test:{}/v1.0", graph.port()),
            ),
            (
                "OE_UNDECLARED",
                format!("undeclared.share.test:{}", undeclared.port()),
            ),
        ],
    );
    let g = graph.seen();
    assert_eq!(g.len(), 2, "{g:?}");
    assert!(
        g.iter().all(|s| s.auth.as_deref() == Some(BEARER)),
        "Graph saw the bearer"
    );
    assert!(g.iter().all(|s| s.sni.as_deref() == Some("graph.api.test")));
    let f = files.seen();
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].auth, None, "the file host saw no Authorization header");
    assert_eq!(f[0].sni.as_deref(), Some("files.share.test"));
    assert_eq!(f[0].path, "/download/sealed?tempauth=abc");
    assert_eq!(
        undeclared.accepts(),
        0,
        "the undeclared host saw no connection"
    );
}

fn relay_child() {
    use relay_support::{child_var, CHILD_PASSED};
    let base = child_var("OE_GRAPH");
    let c = HttpApiConfig {
        bearer: Some(Redacted::new(TOKEN.into())),
        trust_pem: Some(child_var("OE_CA").into_bytes()),
        max_attempts: MAX_ATTEMPTS,
        backoff_base: Duration::from_millis(10),
        timeout: Duration::from_secs(5),
        ..HttpApiConfig::new(
            "files",
            &format!("{base}/items"),
            IdentitySource::Fixed("v1".into()),
        )
    };
    let (f, clock) = fetcher(&c);
    assert_eq!(
        f.fetch_content(&format!("{base}/drives/d/items/declared/content"), 1024),
        ItemBody::Fetched(b"the file"[..].into())
    );
    let reason = failed(f.fetch_content(&format!("{base}/drives/d/items/other/content"), 1024));
    assert!(reason.contains(&child_var("OE_UNDECLARED")), "{reason}");
    assert!(!reason.contains("SECRET-PATH"), "{reason}");
    assert!(!reason.contains("SECRET-QUERY"), "{reason}");
    assert!(!reason.contains(TOKEN), "{reason}");
    assert!(
        clock.lock().unwrap().is_empty(),
        "the refusal is not retried"
    );
    println!("{CHILD_PASSED}");
}
