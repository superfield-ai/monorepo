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
//! The environment cases re-run this test binary with `MELT_OUTSIDE_EGRESS` set (`relay_support::run_child`), so the
//! client that `oauth::ClientCredentials` builds inside itself, with no config change, is the one under test.
//!
//! Defeat runs: `defeat_run_without_the_map_no_request_reaches_any_server` is the four-host case with no map. By hand
//! (the feature's handoff records each): the connector passing an unmapped host to the inner `HttpConnector` fails
//! the undeclared-host case, and the TLS server name taken from the rewritten loopback URI fails the four-host case.

#[path = "relay_support/mod.rs"]
mod relay_support;

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use melt_cred::kms::{Kms, KEY_LEN};
use melt_cred::lease::{LeasePolicy, LeaseStore, SystemClock};
use melt_cred::socket::{LeaseServer, ServerOptions};
use melt_http::oauth::{ClientCredentials, ClientCredentialsConfig, CredentialKind, LeaseScope};
use melt_http::{Client, ClientError, OutsideEgress, TokenProvider, OUTSIDE_EGRESS_VAR};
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

const CLIENT_ID: &str = "00000000-1111-2222-3333-444444444444";
const LEASE_SCOPE: &str = "idp-client-secret";
const SECRET: &str = "sec-OUTSIDE-EGRESS-91d";
const TOKEN: &str = "tok-OUTSIDE-EGRESS-4ae";

/// A directory under `$XDG_RUNTIME_DIR` or `$HOME/tmp` for the lease socket, removed when dropped.
struct SockDir(PathBuf);

impl SockDir {
    fn new() -> SockDir {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|d| d.is_dir())
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp"));
        let p = base.join(format!(
            "moe{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&p).unwrap();
        SockDir(p)
    }
}

impl Drop for SockDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ENV_CHILD: &str =
    "the_environment_map_reaches_oauth_and_a_plain_client_with_no_config_change";

/// `ClientBuilder::build` with no `outside_egress` call takes `MELT_OUTSIDE_EGRESS` from the environment, so
/// `oauth::ClientCredentials`, which builds its client inside itself, fetches a token from a TLS token endpoint at
/// an outside `.test` host through the relay with no config change, and so does a plain client.
#[test]
fn the_environment_map_reaches_oauth_and_a_plain_client_with_no_config_change() {
    if is_child(ENV_CHILD) {
        return env_child();
    }
    no_env_map();
    let pki = Pki::new("outside-egress-test-ca");
    let token = Server::tls(
        &pki.leaf("login.idp.test"),
        Arc::new(|_: &Seen| {
            Reply::json(&format!(
                r#"{{"token_type":"Bearer","expires_in":3600,"access_token":"{TOKEN}"}}"#
            ))
        }),
    );
    let graph = server(&pki, "graph.api.test", "graph.api.test");
    let relay = Relay::start(
        "env",
        &[
            ("login.idp.test", token.addr),
            ("graph.api.test", graph.addr),
        ],
        &[],
    );

    let dir = SockDir::new();
    let me = std::fs::metadata(&dir.0).unwrap().uid();
    let store = Arc::new(LeaseStore::new(
        Kms::new(vec![(1, [7u8; KEY_LEN])]).unwrap(),
        LeasePolicy::new().allow(me, LEASE_SCOPE, Duration::from_secs(60)),
        Arc::new(SystemClock),
    ));
    store.put(LEASE_SCOPE, SECRET.as_bytes()).unwrap();
    let lease = LeaseServer::bind(&dir.0.join("cred.sock"), store, ServerOptions::default())
        .unwrap()
        .spawn()
        .unwrap();

    run_child(
        ENV_CHILD,
        &[
            (OUTSIDE_EGRESS_VAR, relay.map_text()),
            ("OE_CA", pki.ca_pem.clone()),
            (
                "OE_TOKEN_URL",
                url("login.idp.test", &token, "/tenant/oauth2/v2.0/token"),
            ),
            ("OE_GRAPH_URL", url("graph.api.test", &graph, "/v1.0/me")),
            ("OE_LEASE", lease.path().display().to_string()),
        ],
    );
    assert_saw_own_host("login.idp.test", &token, "/tenant/oauth2/v2.0/token");
    let body = String::from_utf8_lossy(&token.seen()[0].body).into_owned();
    assert!(body.contains("grant_type=client_credentials"), "{body}");
    assert_saw_own_host("graph.api.test", &graph, "/v1.0/me");
}

fn env_child() {
    let ca = child_var("OE_CA");
    let cfg = ClientCredentialsConfig {
        trust_pem: Some(ca.clone().into_bytes()),
        timeout: Duration::from_secs(10),
        max_attempts: 1,
        ..ClientCredentialsConfig::new(
            &child_var("OE_TOKEN_URL"),
            CLIENT_ID,
            "https://graph.api.test/.default",
            CredentialKind::Secret,
            LeaseScope {
                socket: PathBuf::from(child_var("OE_LEASE")),
                scope: LEASE_SCOPE.into(),
            },
        )
    };
    rt().block_on(async {
        let provider = ClientCredentials::new(cfg).expect("the provider");
        let token = provider.token().await.expect("a token through the relay");
        assert_eq!(token.expose(), TOKEN);
        let client = Client::builder().trust_pem(ca.as_bytes()).unwrap().build();
        let resp = client
            .get(&child_var("OE_GRAPH_URL"), None)
            .await
            .expect("graph");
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
