//! Unit tests of the Forgejo adapter's request and reply handling, against a
//! scripted transport. The real Forgejo runs in
//! `tests/forgejo_provider_process.rs`.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use super::*;
use crate::provider_github::HttpResponse;

struct Scripted {
    reply: Result<(u16, String), TransportError>,
    seen: Mutex<Vec<(String, String, String, String)>>,
}

impl HttpTransport for Arc<Scripted> {
    fn send(&self, req: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let auth = req
            .headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        self.seen.lock().unwrap().push((
            req.method.to_string(),
            req.path.clone(),
            auth,
            String::from_utf8_lossy(&req.body).into_owned(),
        ));
        self.reply.clone().map(|(status, body)| HttpResponse {
            status,
            body: body.into_bytes(),
        })
    }
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn adapter(
    reply: Result<(u16, String), TransportError>,
) -> (Forgejo<Arc<Scripted>>, Arc<Scripted>) {
    let t = Arc::new(Scripted {
        reply,
        seen: Mutex::new(Vec::new()),
    });
    (
        Forgejo {
            transport: Arc::clone(&t),
            clock: Arc::new(|| 1_000),
            admin_auth: basic_auth(b"ccsd-admin:ADMIN-PASSWORD-MARK"),
            user: "ccsd-agent".into(),
            scopes: set(&["read:repository", "read:issue"]),
            min_lifetime_secs: 1,
            max_lifetime_secs: 3600,
        },
        t,
    )
}

fn intent(scopes: &[&str]) -> MintIntent {
    MintIntent {
        operation_id: [0xab; 16],
        session_id: [2; 16],
        identity: "forgejo".into(),
        path: "/app/forgejo".into(),
        scopes: set(scopes),
        requested_upstream_secs: 30,
        issued_at: 1_000,
        deadline: 1_010,
    }
}

const GOOD: &str = r#"{"id":7,"name":"x","sha1":"TOKEN-MARK-0123","token_last_eight":"x","scopes":["read:repository"]}"#;

#[test]
fn mint_asks_for_the_reserved_scopes_and_reports_what_forgejo_granted() {
    let (a, t) = adapter(Ok((201, GOOD.into())));
    let g = a.mint(&intent(&["read:repository"])).unwrap();
    assert_eq!(g.granted_scopes, set(&["read:repository"]));
    assert_eq!(g.scope_assurance, ScopeAssurance::Verified);
    assert_eq!(
        g.provider_expires_at, 1_030,
        "mint time plus the reserved lifetime"
    );
    assert_eq!(&*g.secret, b"TOKEN-MARK-0123");
    assert_eq!(&*g.handle, b"7");
    let seen = t.seen.lock().unwrap();
    let (method, path, auth, body) = &seen[0];
    assert_eq!(
        (method.as_str(), path.as_str()),
        ("POST", "/api/v1/users/ccsd-agent/tokens")
    );
    assert!(auth.starts_with("Basic "));
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["scopes"], json!(["read:repository"]));
    assert_eq!(
        body["name"],
        json!(format!("ccsd-{}-1030", "ab".repeat(16)))
    );
}

#[test]
fn a_reply_without_scopes_is_unverified_and_a_broader_one_is_reported_as_is() {
    let (a, _) = adapter(Ok((201, r#"{"id":7,"sha1":"T"}"#.into())));
    let g = a.mint(&intent(&["read:repository"])).unwrap();
    assert_eq!(g.scope_assurance, ScopeAssurance::Unverified);
    let (a, _) = adapter(Ok((
        201,
        r#"{"id":7,"sha1":"T","scopes":["read:repository","write:admin"]}"#.into(),
    )));
    let g = a.mint(&intent(&["read:repository"])).unwrap();
    // Reported as Forgejo said, so core's validator sees the broader grant.
    assert_eq!(g.granted_scopes, set(&["read:repository", "write:admin"]));
}

#[test]
fn refusals_server_errors_and_lost_answers_map_to_not_issued_or_ambiguous() {
    for (reply, want) in [
        (Ok((401, String::new())), ProviderError::NotIssued),
        (Ok((422, String::new())), ProviderError::NotIssued),
        (Ok((500, String::new())), ProviderError::Ambiguous),
        (Ok((201, "not json".into())), ProviderError::Ambiguous),
        (
            Ok((201, r#"{"id":7,"sha1":""}"#.into())),
            ProviderError::Ambiguous,
        ),
        (Err(TransportError::NotSent), ProviderError::NotIssued),
        (Err(TransportError::Ambiguous), ProviderError::Ambiguous),
    ] {
        let (a, _) = adapter(reply);
        assert_eq!(a.mint(&intent(&["read:repository"])).unwrap_err(), want);
    }
}

#[test]
fn a_scope_that_is_not_a_forgejo_read_or_write_scope_is_never_sent() {
    for bad in [
        "all",
        "sudo",
        "read:",
        "admin:repository",
        "read:Repo",
        "read:repository extra",
    ] {
        let (a, t) = adapter(Ok((201, GOOD.into())));
        assert_eq!(
            a.mint(&intent(&[bad])).unwrap_err(),
            ProviderError::NotIssued,
            "{bad}"
        );
        assert!(t.seen.lock().unwrap().is_empty(), "{bad} reached Forgejo");
    }
}

#[test]
fn revoke_deletes_the_token_by_id_and_maps_the_answer() {
    for (reply, want) in [
        (Ok((204, String::new())), RevokeOutcome::Confirmed),
        (Ok((404, String::new())), RevokeOutcome::Confirmed),
        (Ok((401, String::new())), RevokeOutcome::Failed),
        (Ok((503, String::new())), RevokeOutcome::Pending),
        (Err(TransportError::NotSent), RevokeOutcome::Failed),
        (Err(TransportError::Ambiguous), RevokeOutcome::Pending),
    ] {
        let (a, t) = adapter(reply);
        assert_eq!(a.revoke(b"7", &[0; 16]), want);
        let seen = t.seen.lock().unwrap();
        assert_eq!(
            (seen[0].0.as_str(), seen[0].1.as_str()),
            ("DELETE", "/api/v1/users/ccsd-agent/tokens/7")
        );
    }
    let (a, t) = adapter(Ok((204, String::new())));
    for bad in [&b""[..], b"0", b"x7", b"7/../1"] {
        assert_eq!(a.revoke(bad, &[0; 16]), RevokeOutcome::Failed);
    }
    assert!(t.seen.lock().unwrap().is_empty());
}

#[test]
fn the_admin_credential_is_never_printed() {
    let (a, _) = adapter(Ok((201, GOOD.into())));
    let s = format!("{a:?}");
    assert!(
        !s.contains("ADMIN-PASSWORD-MARK") && !s.contains("Basic"),
        "{s}"
    );
}

#[test]
fn names_and_scopes_are_checked() {
    assert!(forgejo_scope("read:repository") && forgejo_scope("write:issue"));
    assert!(!forgejo_scope("all") && !forgejo_scope("read:a:b"));
    assert!(valid_user("ccsd-agent") && !valid_user("") && !valid_user("a/b") && !valid_user(".x"));
}
