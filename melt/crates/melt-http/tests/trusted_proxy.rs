//! The client address behind a trusted reverse proxy, over real loopback sockets. The test client's peer is always
//! 127.0.0.1, so a server that trusts 127.0.0.1 plays the app behind a proxy, and one that does not plays an app a
//! client reaches directly (`docs/design/http.md`, "Client address").

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use melt_auth::ratelimit::{BucketConfig, Decision, DelayConfig, LoginGuard, RateLimiter};
use melt_http::{
    rate_limit_paths, text, ForwardHeader, Request, Router, Server, StatusCode, TrustedProxies,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use common::start;

const ATTACKER: &str = "203.0.113.7";
const VICTIM: &str = "198.51.100.9";

/// GET `path` with `extra` header lines. Returns the status and the body.
async fn get(addr: std::net::SocketAddr, path: &str, extra: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n{extra}\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let raw = String::from_utf8_lossy(&raw).to_string();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

/// The default guard, with a first delay of a minute so a slow test host cannot outlast it.
fn guard() -> Arc<LoginGuard> {
    let delay = DelayConfig {
        base: Duration::from_secs(60),
        ..DelayConfig::default()
    };
    let bucket = |capacity| BucketConfig {
        capacity,
        refill_per_sec: 1.0,
        max_keys: 1000,
    };
    Arc::new(LoginGuard::new(bucket(20), bucket(10), delay, delay))
}

fn xff(ip: &str) -> String {
    format!("x-forwarded-for: {ip}\r\n")
}

/// A sign-in route the way a product writes one over melt-auth: the login guard's `ip` is `Ctx::client`.
/// `/sign-in/:user/fail` is a wrong password, `/sign-in/:user/ok` a right one. `/whoami` answers the client address.
fn app(guard: Arc<LoginGuard>) -> Router {
    Router::new()
        .get("/sign-in/:user/:outcome", move |req: Request| {
            let guard = guard.clone();
            async move {
                let ip = req.ctx.client.map(|a| a.to_string()).unwrap_or_default();
                let user = req.param("user").unwrap().to_string();
                if let Decision::Denied { .. } = guard.check(&ip, &user, Instant::now()) {
                    return text(StatusCode::TOO_MANY_REQUESTS, "delayed");
                }
                if req.param("outcome") == Some("fail") {
                    guard.record_failure(&ip, &user, Instant::now());
                    text(StatusCode::UNAUTHORIZED, "wrong")
                } else {
                    guard.record_success(&ip, &user);
                    text(StatusCode::OK, "signed in")
                }
            }
        })
        .get("/whoami", |req: Request| async move {
            text(
                StatusCode::OK,
                &req.ctx.client.map(|a| a.to_string()).unwrap_or_default(),
            )
        })
}

fn behind_proxy(guard: Arc<LoginGuard>) -> Server {
    Server::new(app(guard)).trusted_proxies(TrustedProxies::parse(&["127.0.0.1"]).unwrap())
}

/// Behind a trusted proxy, an attacker who has run its address into the failure delay does not delay another client
/// signing in through the same proxy. Defeat run: key the guard on `Ctx::peer` again, and the victim gets 429.
#[tokio::test]
async fn behind_a_trusted_proxy_an_attacker_in_a_failure_delay_does_not_block_another_client() {
    let srv = start(behind_proxy(guard())).await;
    // Three failures are free; the fourth starts the address delay.
    for _ in 0..4 {
        let (status, _) = get(srv.addr, "/sign-in/alice/fail", &xff(ATTACKER)).await;
        assert_eq!(status, 401);
    }
    let (status, _) = get(srv.addr, "/sign-in/mallory/fail", &xff(ATTACKER)).await;
    assert_eq!(
        status, 429,
        "the attacker's address is in its failure delay"
    );

    let (status, body) = get(srv.addr, "/sign-in/bob/ok", &xff(VICTIM)).await;
    assert_eq!(
        (status, body.as_str()),
        (200, "signed in"),
        "another client behind the same proxy is not locked out"
    );
    srv.stop().await;
}

/// A client that reaches the server directly is keyed on its peer address, whatever `X-Forwarded-For` it sends: a
/// fresh forged address on every attempt does not escape the failure delay.
#[tokio::test]
async fn a_direct_client_sending_x_forwarded_for_is_keyed_on_its_peer_address() {
    let srv = start(
        Server::new(app(guard())).trusted_proxies(TrustedProxies::parse(&["10.0.0.0/8"]).unwrap()),
    )
    .await;
    let (_, who) = get(srv.addr, "/whoami", &xff(VICTIM)).await;
    assert_eq!(who, "127.0.0.1");
    for i in 0..4 {
        let (status, _) = get(
            srv.addr,
            &format!("/sign-in/u{i}/fail"),
            &xff(&format!("192.0.2.{i}")),
        )
        .await;
        assert_eq!(status, 401);
    }
    let (status, _) = get(srv.addr, "/sign-in/fresh/fail", &xff("192.0.2.200")).await;
    assert_eq!(status, 429, "a forged header must not buy a new address");
    srv.stop().await;
}

/// With no trusted proxy configured the client address is the peer and every forwarding header is ignored: the
/// behaviour before trusted proxies existed.
#[tokio::test]
async fn with_no_trusted_proxy_the_client_is_the_peer() {
    let srv = start(Server::new(app(guard()))).await;
    for extra in [
        xff(ATTACKER),
        format!("forwarded: for={ATTACKER}\r\n"),
        String::new(),
    ] {
        let (_, who) = get(srv.addr, "/whoami", &extra).await;
        assert_eq!(who, "127.0.0.1");
    }
    srv.stop().await;
}

/// The right-most untrusted hop is the client: an address the client wrote to the left of it is never used, and the
/// trusted hops to the right of it are skipped. `Forwarded` is read only when the deployment names it.
#[tokio::test]
async fn the_right_most_untrusted_hop_is_the_client() {
    let trusted = TrustedProxies::parse(&["127.0.0.1", "10.0.0.0/8"]).unwrap();
    let srv = start(Server::new(app(guard())).trusted_proxies(trusted.clone())).await;
    let (_, who) = get(
        srv.addr,
        "/whoami",
        &xff(&format!("{VICTIM}, {ATTACKER}, 10.1.2.3")),
    )
    .await;
    assert_eq!(who, ATTACKER);
    let (_, who) = get(srv.addr, "/whoami", &format!("forwarded: for={VICTIM}\r\n")).await;
    assert_eq!(who, "127.0.0.1", "X-Forwarded-For is the configured header");
    srv.stop().await;

    let srv =
        start(Server::new(app(guard())).trusted_proxies(trusted.header(ForwardHeader::Forwarded)))
            .await;
    let (_, who) = get(
        srv.addr,
        "/whoami",
        &format!("forwarded: for={VICTIM};proto=https\r\n"),
    )
    .await;
    assert_eq!(who, VICTIM);
    srv.stop().await;
}

/// `rate_limit_paths` counts per client address, so behind a trusted proxy one client's burst does not spend
/// another's tokens.
#[tokio::test]
async fn rate_limit_paths_counts_per_client_behind_a_trusted_proxy() {
    let limiter = Arc::new(RateLimiter::new(BucketConfig {
        capacity: 1,
        refill_per_sec: 0.01,
        max_keys: 100,
    }));
    let srv = start(behind_proxy(guard()).layer(rate_limit_paths(limiter, &["/whoami"]))).await;
    assert_eq!(get(srv.addr, "/whoami", &xff(ATTACKER)).await.0, 200);
    assert_eq!(get(srv.addr, "/whoami", &xff(ATTACKER)).await.0, 429);
    assert_eq!(get(srv.addr, "/whoami", &xff(VICTIM)).await.0, 200);
    srv.stop().await;
}
