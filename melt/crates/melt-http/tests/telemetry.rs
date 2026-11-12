//! The spans the server reports, turned into rows and held to the telemetry conventions (`anomaly::conventions`).

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anomaly::conventions::{check_span, report, Resource};
use melt_auth::authenticator::{Authenticator, RevocationStore};
use melt_auth::token::{generate_signing_key, IssueRequest, Issuer, TokenKind, Verifier};
use melt_http::{bearer_auth, text, Client, Router, Server, Span, StatusCode};

use common::start;

/// The one bearer check needs an Authenticator. These tests are not about revocation, so it has no database
/// (`RevocationStore::without_database`); `session_cookie.rs` drives revocation against Postgres.
fn authenticator(issuer: &Issuer) -> Arc<Authenticator> {
    Arc::new(Authenticator::new(
        Verifier::new(vec![("k1".into(), issuer.verifying_key())]),
        RevocationStore::without_database(),
    ))
}

fn resource() -> Resource {
    Resource::new("melt-http-test", "0.1.0", "acme", "shop").with_deployment("dep-1")
}

async fn serve(layer_auth: Option<Arc<Authenticator>>) -> (common::Running, Arc<Mutex<Vec<Span>>>) {
    let spans: Arc<Mutex<Vec<Span>>> = Arc::default();
    let sink = spans.clone();
    let app = Router::new()
        .get("/users/:id", |_| async { text(StatusCode::OK, "u") })
        .get("/boom", |_| async {
            text(StatusCode::INTERNAL_SERVER_ERROR, "boom")
        });
    let mut server = Server::new(app)
        .drain_timeout(Duration::from_millis(100))
        .on_span(Arc::new(move |s: &Span| {
            sink.lock().unwrap().push(s.clone())
        }));
    if let Some(v) = layer_auth {
        server = server.layer(bearer_auth(v, None));
    }
    (start(server).await, spans)
}

fn conforming(spans: &Arc<Mutex<Vec<Span>>>) -> Vec<anomaly::model::SpanRow> {
    let rows: Vec<_> = spans
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.to_row(&resource()))
        .collect();
    for r in &rows {
        let problems = check_span(r);
        assert!(problems.is_empty(), "{}: {}", r.name, report(&problems));
        r.validate().unwrap();
    }
    rows
}

#[tokio::test]
async fn ok_unmatched_and_failing_requests_conform_and_the_route_is_the_template() {
    let (srv, spans) = serve(None).await;
    let client = Client::builder().build();
    let base = format!("http://{}", srv.addr);
    for path in ["/users/12345678", "/nothing/here/1234", "/boom"] {
        client.get(&format!("{base}{path}"), None).await.unwrap();
    }
    let rows = conforming(&spans);
    let routes: Vec<&str> = rows
        .iter()
        .map(|r| r.attributes["http.route"].as_str().unwrap())
        .collect();
    assert_eq!(routes, ["/users/:id", "unmatched", "/boom"]);
    assert_eq!(rows[2].status_code, 2);
    assert_eq!(rows[2].attributes["exception.type"], "http.server.error");
    assert!(rows[2].attributes["code.file.path"]
        .as_str()
        .unwrap()
        .ends_with("telemetry.rs"));
    let text = serde_json::to_string(&rows[0].attributes).unwrap();
    assert!(!text.contains("12345678"), "no raw path in {text}");
    srv.stop().await;
}

#[tokio::test]
async fn an_authenticated_request_carries_a_pseudonym_never_the_subject() {
    let issuer = Issuer::new(generate_signing_key().unwrap(), "k1");
    let verifier = authenticator(&issuer);
    let (srv, spans) = serve(Some(verifier)).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (tok, _) = issuer
        .issue(&IssueRequest::new(TokenKind::User, "alice", 600, now))
        .unwrap();
    let client = Client::builder().bearer(tok).build();
    let url = format!("http://{}/users/1", srv.addr);
    assert_eq!(
        client.get(&url, None).await.unwrap().status(),
        StatusCode::OK
    );
    let rows = conforming(&spans);
    let pseudo = rows[0].attributes["enduser.pseudo.id"].as_str().unwrap();
    assert_eq!(pseudo, resource().pseudonymize("alice"));
    assert!(!serde_json::to_string(&rows[0].attributes)
        .unwrap()
        .contains("alice"));
    srv.stop().await;
}
