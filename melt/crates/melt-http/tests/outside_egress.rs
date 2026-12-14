//! A `melt_http::Client` with an outside egress map reaches each declared outside host through fastenv's real relay
//! `outside` class, on that endpoint's own loopback listen port, while TLS, SNI and the `Host` header stay the real
//! host's (feature `melt-http-outside-egress-connects-through-relay-port`; melt/docs/design/deploy.md, "Egress to an
//! outside host"; melt/docs/design/http.md, "Client").
//!
//! What is real: the client, fastenv's relay with its setup-time socketpairs and its outside class, the relay agent
//! forked as its own process, and TLS servers presenting certificates from a test authority for `.test` names. The
//! relay's fixture resolver routes each name to its server's loopback address. `.test` never resolves, so a request
//! that is not routed through a listen port reaches no server.
//!
//! The environment cases re-run this test binary with `MELT_OUTSIDE_EGRESS` set (`relay_support::run_child`), so a
//! client built with no egress setting is the one under test. The `oauth::ClientCredentials` case, whose client is
//! built inside the provider, is `tests/outside_egress_oauth.rs`, behind the `oauth` feature.
//!
//! Defeat runs: `defeat_run_without_the_map_no_request_reaches_any_server` is the four-host case with no map. By hand
//! (the feature's handoff records each): the connector passing an unmapped host to the inner `HttpConnector` fails
//! the undeclared-host case, and the TLS server name taken from the rewritten loopback URI fails the four-host case.

#[path = "relay_support/mod.rs"]
mod relay_support;

use std::sync::Arc;
use std::time::Duration;

use melt_http::{Client, ClientError, OutsideEgress, OUTSIDE_EGRESS_VAR};
use relay_support::{
    child_var, is_child, run_child, Pki, Relay, Reply, Seen, Server, CHILD_PASSED,
};

/// The token, Graph, file and model hosts of a consumer, as `.test` stand-ins.
const HOSTS: [&str; 4] = [
    "login.idp.test",
    "graph.api.test",
    "files.share.test",
    "model.ai.test",
];

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn no_env_map() {
    assert!(
        std::env::var_os(OUTSIDE_EGRESS_VAR).is_none(),
        "these tests run with {OUTSIDE_EGRESS_VAR} unset"
    );
}

/// A server for `host` presenting `pki`'s leaf for `name`, answering with the host it stands for.
fn server(pki: &Pki, host: &'static str, name: &str) -> Server {
    Server::tls(&pki.leaf(name), Arc::new(move |_: &Seen| Reply::ok(host)))
}

fn url(host: &str, s: &Server, path: &str) -> String {
    format!("https://{host}:{}{path}", s.port())
}

fn assert_saw_own_host(host: &str, s: &Server, path: &str) {
    let seen = s.seen();
    assert_eq!(seen.len(), 1, "{host}: exactly its own request: {seen:?}");
    assert_eq!(seen[0].sni.as_deref(), Some(host), "{host}: the SNI it saw");
    assert_eq!(
        seen[0].host.as_deref(),
        Some(format!("{host}:{}", s.port()).as_str()),
        "{host}: the Host header names the real host"
    );
    assert_eq!(seen[0].path, path, "{host}");
}

#[test]
fn four_outside_hosts_each_get_their_own_request_through_their_own_relay_port() {
    no_env_map();
    let pki = Pki::new("outside-egress-test-ca");
    let servers: Vec<Server> = HOSTS.iter().map(|h| server(&pki, h, h)).collect();
    let decl: Vec<(&str, _)> = HOSTS
        .iter()
        .copied()
        .zip(servers.iter().map(|s| s.addr))
        .collect();
    let relay = Relay::start("four", &decl, &[]);
    let map = OutsideEgress::parse(&relay.map_text()).unwrap();
    // Four endpoints, four listen ports, none of them a server's port.
    let ports: std::collections::BTreeSet<u16> = map.entries().map(|(_, _, l)| l).collect();
    assert_eq!(ports.len(), 4);
    assert!(servers.iter().all(|s| !ports.contains(&s.port())));

    rt().block_on(async {
        let client = Client::builder()
            .trust_pem(pki.ca_pem.as_bytes())
            .unwrap()
            .outside_egress(map.clone())
            .build();
        for (host, s) in HOSTS.iter().zip(&servers) {
            let path = format!("/{}/v1?q=1", host.split('.').next().unwrap());
            let resp = client
                .get(&url(host, s, &path), None)
                .await
                .unwrap_or_else(|e| panic!("{host}: {e}"));
            assert_eq!(resp.status(), 200, "{host}");
            assert_eq!(&resp.bytes(1024).await.unwrap()[..], host.as_bytes());
        }
    });
    for (host, s) in HOSTS.iter().zip(&servers) {
        let path = format!("/{}/v1?q=1", host.split('.').next().unwrap());
        assert_saw_own_host(host, s, &path);
    }
    let st = relay.stats();
    assert!(st.opened >= 4, "every host went through the relay: {st:?}");
}

/// Defeat run 1: the same four requests from a client with no map. `.test` does not resolve, so every request fails
/// and no server sees a connection: the four-host test above passes only through the relay.
#[test]
fn defeat_run_without_the_map_no_request_reaches_any_server() {
    no_env_map();
    let pki = Pki::new("outside-egress-test-ca");
    let servers: Vec<Server> = HOSTS.iter().map(|h| server(&pki, h, h)).collect();
    let decl: Vec<(&str, _)> = HOSTS
        .iter()
        .copied()
        .zip(servers.iter().map(|s| s.addr))
        .collect();
    let _relay = Relay::start("defeat", &decl, &[]);
    rt().block_on(async {
        let client = Client::builder()
            .trust_pem(pki.ca_pem.as_bytes())
            .unwrap()
            .connect_timeout(Duration::from_secs(3))
            .build();
        for (host, s) in HOSTS.iter().zip(&servers) {
            let got = client.get(&url(host, s, "/"), None).await;
            assert!(got.is_err(), "{host}: sent with no map");
        }
    });
    for (host, s) in HOSTS.iter().zip(&servers) {
        assert_eq!(s.accepts(), 0, "{host}: nothing goes direct");
    }
}

#[test]
fn a_mapped_server_with_another_name_or_authority_is_refused_at_the_handshake() {
    no_env_map();
    let pki = Pki::new("outside-egress-test-ca");
    let other = Pki::new("another-authority");
    // Reached as wrong.api.test, it presents a certificate for other.api.test from the trusted authority.
    let wrong_name = server(&pki, "wrong.api.test", "other.api.test");
    // Reached as foreign.api.test, it presents its own name, signed by an authority the client does not trust.
    let wrong_ca = server(&other, "foreign.api.test", "foreign.api.test");
    let relay = Relay::start(
        "badcert",
        &[
            ("wrong.api.test", wrong_name.addr),
            ("foreign.api.test", wrong_ca.addr),
        ],
        &[],
    );
    let map = OutsideEgress::parse(&relay.map_text()).unwrap();
    rt().block_on(async {
        let client = Client::builder()
            .trust_pem(pki.ca_pem.as_bytes())
            .unwrap()
            .outside_egress(map)
            .build();
        for (host, s, want) in [
            ("wrong.api.test", &wrong_name, "not valid for name"),
            ("foreign.api.test", &wrong_ca, "unknownissuer"),
        ] {
            match client.get(&url(host, s, "/"), None).await {
                Err(ClientError::Transport(m)) => {
                    let m = m.to_ascii_lowercase();
                    assert!(m.contains("certificate") && m.contains(want), "{host}: {m}");
                }
                other => panic!(
                    "{host}: expected a certificate error, got {:?}",
                    other.map(|r| r.status())
                ),
            }
        }
    });
    for (host, s) in [
        ("wrong.api.test", &wrong_name),
        ("foreign.api.test", &wrong_ca),
    ] {
        assert!(
            s.accepts() >= 1,
            "{host}: the relay reached it, so the handshake was tried"
        );
        assert!(s.seen().is_empty(), "{host}: no request was handled");
    }
}

#[test]
fn an_undeclared_host_is_refused_by_name_before_any_lookup_or_connect_and_loopback_is_sent() {
    no_env_map();
    let pki = Pki::new("outside-egress-test-ca");
    let graph = server(&pki, "graph.api.test", "graph.api.test");
    let undeclared = server(&pki, "undeclared.api.test", "undeclared.api.test");
    let local = Server::plain(Arc::new(|_: &Seen| Reply::ok("local")));
    // The fixture resolver routes the undeclared name to a live server: only the client's refusal keeps it at 0.
    let relay = Relay::start(
        "undeclared",
        &[("graph.api.test", graph.addr)],
        &[("undeclared.api.test", undeclared.addr)],
    );
    let map = OutsideEgress::parse(&relay.map_text()).unwrap();
    rt().block_on(async {
        let client = Client::builder()
            .trust_pem(pki.ca_pem.as_bytes())
            .unwrap()
            .outside_egress(map)
            .build();
        let port = undeclared.port();
        let target =
            format!("https://undeclared.api.test:{port}/SECRET-PATH-3b1?tempauth=SECRET-QUERY-77c");
        let started = std::time::Instant::now();
        match client.get(&target, None).await {
            Err(e @ ClientError::EgressNotDeclared { .. }) => {
                let ClientError::EgressNotDeclared { host, port: p } = &e else {
                    unreachable!()
                };
                assert_eq!((host.as_str(), *p), ("undeclared.api.test", port));
                let text = e.to_string();
                assert!(
                    text.contains(&format!("undeclared.api.test:{port}")),
                    "{text}"
                );
                assert!(!text.contains("SECRET"), "{text}");
                assert!(!format!("{e:?}").contains("SECRET"), "{e:?}");
            }
            other => panic!(
                "expected EgressNotDeclared, got {:?}",
                other.map(|r| r.status())
            ),
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "refused at once, with no lookup"
        );
        // The declared host still works on the same client, and a loopback URL is sent as before.
        let ok = client
            .get(&url("graph.api.test", &graph, "/"), None)
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);
        let lo = client
            .get(&format!("http://{}/here", local.addr), None)
            .await
            .unwrap();
        assert_eq!(&lo.bytes(64).await.unwrap()[..], b"local");
    });
    assert_eq!(
        undeclared.accepts(),
        0,
        "the undeclared host saw no connection"
    );
    assert_eq!(local.seen().len(), 1, "the loopback request was sent");
    assert_eq!(graph.seen().len(), 1);
}

// ---- the environment ---------------------------------------------------------------

const ENV_CHILD: &str = "the_environment_map_reaches_a_plain_client_with_no_config_change";

/// `ClientBuilder::build` with no `outside_egress` call takes `MELT_OUTSIDE_EGRESS` from the environment, so a client
/// built with no egress setting reaches an outside `.test` host through the relay. `oauth::ClientCredentials`, which
/// builds its client inside itself, is the same case in `tests/outside_egress_oauth.rs`.
#[test]
fn the_environment_map_reaches_a_plain_client_with_no_config_change() {
    if is_child(ENV_CHILD) {
        return env_child();
    }
    no_env_map();
    let pki = Pki::new("outside-egress-test-ca");
    let graph = server(&pki, "graph.api.test", "graph.api.test");
    let relay = Relay::start("env", &[("graph.api.test", graph.addr)], &[]);
    run_child(
        ENV_CHILD,
        &[
            (OUTSIDE_EGRESS_VAR, relay.map_text()),
            ("OE_CA", pki.ca_pem.clone()),
            ("OE_GRAPH_URL", url("graph.api.test", &graph, "/v1.0/me")),
        ],
    );
    assert_saw_own_host("graph.api.test", &graph, "/v1.0/me");
}

fn env_child() {
    let ca = child_var("OE_CA");
    rt().block_on(async {
        let client = Client::builder().trust_pem(ca.as_bytes()).unwrap().build();
        let resp = client
            .get(&child_var("OE_GRAPH_URL"), None)
            .await
            .expect("graph through the relay");
        assert_eq!(resp.status(), 200);
        assert_eq!(&resp.bytes(64).await.unwrap()[..], b"graph.api.test");
    });
    println!("{CHILD_PASSED}");
}

const MALFORMED_CHILD: &str = "a_malformed_environment_map_fails_every_send_before_any_connect";

/// A `MELT_OUTSIDE_EGRESS` that does not parse makes every `send` fail with `ClientError::Egress` naming the variable
/// and the entry, a loopback URL included, and nothing connects: never a fallback to a direct connect.
#[test]
fn a_malformed_environment_map_fails_every_send_before_any_connect() {
    if is_child(MALFORMED_CHILD) {
        return malformed_child();
    }
    no_env_map();
    let local = Server::plain(Arc::new(|_: &Seen| Reply::ok("local")));
    run_child(
        MALFORMED_CHILD,
        &[
            (
                OUTSIDE_EGRESS_VAR,
                "graph.api.test:443=18444,*.share.test:443=18445".into(),
            ),
            ("OE_LOCAL", format!("http://{}/here", local.addr)),
        ],
    );
    assert_eq!(local.accepts(), 0, "nothing connected");
}

fn malformed_child() {
    rt().block_on(async {
        let client = Client::builder().build();
        for target in [child_var("OE_LOCAL"), "http://graph.api.test/x".to_owned()] {
            match client.get(&target, None).await {
                Err(ClientError::Egress(m)) => {
                    assert!(m.contains(OUTSIDE_EGRESS_VAR), "{m}");
                    assert!(m.contains("\"*.share.test:443=18445\""), "{m}");
                    assert!(m.contains("wildcard"), "{m}");
                }
                other => panic!(
                    "{target}: expected ClientError::Egress, got {:?}",
                    other.map(|r| r.status())
                ),
            }
        }
    });
    println!("{CHILD_PASSED}");
}
