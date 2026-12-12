//! `oauth::ClientCredentials` fetches a token from a TLS token endpoint at an outside `.test` host through fastenv's
//! real relay `outside` class with no config change (feature `melt-http-outside-egress-connects-through-relay-port`;
//! melt/docs/design/http.md, "Client"). The provider builds its melt-http client inside itself, so only
//! `MELT_OUTSIDE_EGRESS` in the environment can route it: this test re-runs its own binary with the variable set
//! (`relay_support::run_child`). The lease is a real melt-cred lease socket, as in `tests/oauth.rs`.
//!
//! Behind the `oauth` feature, which no CI step turns on, like `tests/oauth.rs` (`ci/not-run-in-ci.tsv`). The hand run
//! is `cargo test -p melt-http --features oauth --test outside_egress_oauth`. Every other outside egress case is in
//! `tests/outside_egress.rs`, which CI runs.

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
use melt_http::{TokenProvider, OUTSIDE_EGRESS_VAR};
use relay_support::{
    child_var, is_child, run_child, Pki, Relay, Reply, Seen, Server, CHILD_PASSED,
};

const CLIENT_ID: &str = "00000000-1111-2222-3333-444444444444";
const LEASE_SCOPE: &str = "idp-client-secret";
const SECRET: &str = "sec-OUTSIDE-EGRESS-91d";
const TOKEN: &str = "tok-OUTSIDE-EGRESS-4ae";
const HOST: &str = "login.idp.test";
const PATH: &str = "/tenant/oauth2/v2.0/token";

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

const CHILD: &str = "client_credentials_fetch_a_token_through_the_relay_with_no_config_change";

#[test]
fn client_credentials_fetch_a_token_through_the_relay_with_no_config_change() {
    if is_child(CHILD) {
        return child();
    }
    assert!(std::env::var_os(OUTSIDE_EGRESS_VAR).is_none());
    let pki = Pki::new("outside-egress-oauth-test-ca");
    let token = Server::tls(
        &pki.leaf(HOST),
        Arc::new(|_: &Seen| {
            Reply::json(&format!(
                r#"{{"token_type":"Bearer","expires_in":3600,"access_token":"{TOKEN}"}}"#
            ))
        }),
    );
    let relay = Relay::start("oauth", &[(HOST, token.addr)], &[]);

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
        CHILD,
        &[
            (OUTSIDE_EGRESS_VAR, relay.map_text()),
            ("OE_CA", pki.ca_pem.clone()),
            (
                "OE_TOKEN_URL",
                format!("https://{HOST}:{}{PATH}", token.port()),
            ),
            ("OE_LEASE", lease.path().display().to_string()),
        ],
    );
    let seen = token.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].sni.as_deref(), Some(HOST));
    assert_eq!(
        seen[0].host.as_deref(),
        Some(format!("{HOST}:{}", token.port()).as_str())
    );
    assert_eq!(seen[0].path, PATH);
    let body = String::from_utf8_lossy(&seen[0].body).into_owned();
    assert!(body.contains("grant_type=client_credentials"), "{body}");
}

fn child() {
    let cfg = ClientCredentialsConfig {
        trust_pem: Some(child_var("OE_CA").into_bytes()),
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
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let provider = ClientCredentials::new(cfg).expect("the provider");
            let token = provider.token().await.expect("a token through the relay");
            assert_eq!(token.expose(), TOKEN);
        });
    println!("{CHILD_PASSED}");
}
