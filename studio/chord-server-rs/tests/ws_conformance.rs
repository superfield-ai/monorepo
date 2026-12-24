//! ws_conformance — in-crate integration tests over a REAL `/ws` connection
//! (issue #72 test plan), proving chord-server-rs's axum + tokio-tungstenite
//! server implements chord/frames.md's normative framework core:
//!
//!   - join broadcasts exactly one `state` frame carrying all nine §8 keys;
//!     a spec-op from a capability-holding role mutates + rebroadcasts.
//!   - an empty-role doc-op/spec-op is denied with the byte-exact reason
//!     `role '' lacks capability 'entity.save'`, with NO broadcast, while
//!     `nav` from the same connection succeeds (nav is not authority-gated).
//!   - a spec-op carrying wider roles/actions does NOT widen authority (C6):
//!     a subsequently-gated op from an unprivileged role is still denied.
//!   - a JSON-parse failure returns `{t:"error",reason:"bad-json"}` without
//!     closing the connection, and an unknown frame type returns
//!     `unknown-op:<t>`.
//!
//! Every test boots a REAL server on an OS-assigned ephemeral port and
//! drives it with a REAL `tokio-tungstenite` client connection — no mocks,
//! no in-process shortcut. A missing/broken server FAILS these tests loudly
//! (test-coverage policy invariant #1/#2): there is no skip branch.

use std::net::SocketAddr;
use std::path::PathBuf;

use chord_server_rs::server::{serve, BuildOpts};
use chord_server_rs::ticket::{mint_join_ticket, unix_now, JoinTicketKey};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn repo_root() -> PathBuf {
    std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .expect("chord-server-rs must live directly under the repo root")
        .to_path_buf()
}

fn read_json(path: &std::path::Path) -> Value {
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()))
}

/// A minimal but realistic authority fixture: `editor` holds both gated
/// capabilities; `viewer` holds neither. Injected directly (no fixtures
/// dir) so these tests are hermetic and independent of the flagship
/// project's fixtures.
fn base_spec() -> Value {
    json!({
        "name": "ws-conformance-fixture",
        "runtimeVersion": "1",
        "roles": { "editor": ["save", "go"], "viewer": [] },
        "actions": [
            { "name": "save", "capability": "entity.save", "entity": "Document" },
            { "name": "go", "capability": "view.navigate", "entity": "Document" }
        ]
    })
}

fn doc_seed() -> Value {
    json!({
        "documents": [{ "id": "d1", "title": "Original", "body": "hello" }],
        "nav": { "docId": "d1", "headingId": null },
    })
}

/// Boot a real server on an ephemeral port with the fixtures above (no
/// fixtures dir — seed loading is exercised by other tests, not needed
/// here). Returns the bound address; the server task runs for the life of
/// the process (tests don't need graceful shutdown).
async fn boot() -> SocketAddr {
    boot_with(Some(ticket_key())).await
}

/// [`boot`] with the given join-ticket key, or none.
async fn boot_with(join_ticket_key: Option<JoinTicketKey>) -> SocketAddr {
    boot_allowing(join_ticket_key, vec![]).await
}

/// [`boot_with`] with an embedder allow-list of cross-origin upgrades.
async fn boot_allowing(
    join_ticket_key: Option<JoinTicketKey>,
    allowed_origins: Vec<String>,
) -> SocketAddr {
    let chord_dir = repo_root().join("chord");
    let schema_json = read_json(&chord_dir.join("schema.json"));
    let capabilities_json = read_json(&chord_dir.join("capabilities.json"));
    let opts = BuildOpts {
        join_ticket_key,
        base_spec: base_spec(),
        doc_seed: doc_seed(),
        fixtures_dir: None,
        chord_dir,
        schema_json,
        capabilities_json,
        allowed_origins,
    };
    let (addr, fut) = serve("127.0.0.1", 0, opts)
        .await
        .unwrap_or_else(|err| panic!("failed to boot chord-server-rs: {err}"));
    tokio::spawn(fut);
    addr
}

/// The key the test server verifies join tickets with.
fn ticket_key() -> JoinTicketKey {
    JoinTicketKey::new(&[42u8; 32]).unwrap()
}

/// `join` with a ticket minted for the frame's own session, actor and role,
/// as the app that holds the user's session would mint it.
fn ticketed(mut join: Value) -> Value {
    let field = |k: &str| join[k].as_str().unwrap_or("").to_string();
    let ticket = mint_join_ticket(
        &ticket_key(),
        &field("session"),
        &field("actor"),
        &field("role"),
        unix_now() + 300,
    );
    join["ticket"] = json!(ticket);
    join
}

async fn connect(addr: SocketAddr) -> WsStream {
    let url = format!("ws://{addr}/ws");
    let (stream, _) = tokio_tungstenite::connect_async(url)
        .await
        .unwrap_or_else(|err| panic!("failed to connect to chord-server-rs /ws: {err}"));
    stream
}

async fn send_raw(ws: &mut WsStream, text: &str) {
    ws.send(Message::Text(text.to_string().into()))
        .await
        .expect("send should not fail on a live connection");
}

async fn send(ws: &mut WsStream, v: Value) {
    send_raw(ws, &serde_json::to_string(&v).unwrap()).await;
}

/// Read the next TEXT frame, decoded as JSON. Panics (loud-fail) on stream
/// close/error or a non-text frame — every assertion in this file expects a
/// concrete reply.
async fn recv(ws: &mut WsStream) -> Value {
    match ws.next().await {
        Some(Ok(Message::Text(t))) => {
            serde_json::from_str(&t).unwrap_or_else(|err| panic!("non-JSON frame {t}: {err}"))
        }
        other => panic!("expected a text frame, got {other:?}"),
    }
}

#[tokio::test]
async fn join_broadcasts_one_state_frame_with_all_nine_keys_and_spec_op_mutates() {
    let addr = boot().await;
    let mut ws = connect(addr).await;

    send(
        &mut ws,
        ticketed(json!({ "t": "join", "session": "s1", "actor": "A", "role": "editor" })),
    )
    .await;
    let state = recv(&mut ws).await;
    assert_eq!(state["t"], "state");
    assert_eq!(state["session"], "s1");
    let mut keys: Vec<&str> = state
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    let mut expected = vec![
        "t",
        "session",
        "spec",
        "documents",
        "nav",
        "presence",
        "variants",
        "grades",
        "summary",
        "tasks",
    ];
    expected.sort();
    assert_eq!(
        keys, expected,
        "state frame must carry exactly the documented §8 keys"
    );
    assert_eq!(state["presence"], json!(["A"]));

    // A capability-holding role's spec-op mutates the active spec and
    // rebroadcasts a fresh state carrying the new spec.
    send(
        &mut ws,
        json!({ "t": "spec-op", "session": "s1", "spec": { "name": "mutated-by-editor" } }),
    )
    .await;
    let after = recv(&mut ws).await;
    assert_eq!(after["t"], "state");
    assert_eq!(after["spec"]["name"], "mutated-by-editor");
}

#[tokio::test]
async fn empty_role_is_denied_the_byte_exact_reason_with_no_broadcast_and_so_is_its_nav() {
    let addr = boot().await;
    let mut ws = connect(addr).await;

    // A ticket for the empty role -> bound role is "" (frames.md §4.1.1).
    send(
        &mut ws,
        ticketed(json!({ "t": "join", "session": "s2", "actor": "B" })),
    )
    .await;
    let joined = recv(&mut ws).await;
    assert_eq!(joined["t"], "state");

    send(
        &mut ws,
        json!({ "t": "doc-op", "session": "s2", "docId": "d1", "patch": { "title": "hijacked" } }),
    )
    .await;
    let denied = recv(&mut ws).await;
    assert_eq!(denied["t"], "denied");
    assert_eq!(denied["op"], "doc-op");
    assert_eq!(denied["reason"], "role '' lacks capability 'entity.save'");

    // spec-op is gated by the SAME capability and is denied identically.
    send(
        &mut ws,
        json!({ "t": "spec-op", "session": "s2", "spec": { "name": "x" } }),
    )
    .await;
    let denied2 = recv(&mut ws).await;
    assert_eq!(denied2["t"], "denied");
    assert_eq!(denied2["reason"], "role '' lacks capability 'entity.save'");

    // nav needs `view.navigate`: the same empty-role connection is denied.
    send(
        &mut ws,
        json!({ "t": "nav", "session": "s2", "docId": "d1", "headingId": "h1" }),
    )
    .await;
    let denied3 = recv(&mut ws).await;
    assert_eq!(denied3["t"], "denied");
    assert_eq!(denied3["op"], "nav");
    assert_eq!(
        denied3["reason"],
        "role '' lacks capability 'view.navigate'"
    );
}

#[tokio::test]
async fn a_watch_role_nav_does_not_move_the_editor_cursor() {
    let addr = boot().await;
    let mut editor = connect(addr).await;
    send(
        &mut editor,
        ticketed(json!({ "t": "join", "session": "s6", "actor": "E", "role": "editor" })),
    )
    .await;
    let _ = recv(&mut editor).await;

    let mut watcher = connect(addr).await;
    send(
        &mut watcher,
        ticketed(json!({ "t": "join", "session": "s6", "actor": "W", "role": "watch" })),
    )
    .await;
    let _ = recv(&mut watcher).await;
    let _ = recv(&mut editor).await; // the join's presence broadcast

    // The watch client's nav is denied, and nothing is broadcast.
    send(
        &mut watcher,
        json!({ "t": "nav", "session": "s6", "docId": "d1", "headingId": "from-watch" }),
    )
    .await;
    let denied = recv(&mut watcher).await;
    assert_eq!(denied["t"], "denied");
    assert_eq!(
        denied["reason"],
        "role 'watch' lacks capability 'view.navigate'"
    );

    // The editor's own nav still moves the cursor. Its state is the very
    // next frame the editor receives, so the watch nav broadcast nothing.
    send(
        &mut editor,
        json!({ "t": "nav", "session": "s6", "docId": "d1", "headingId": "from-editor" }),
    )
    .await;
    let moved = recv(&mut editor).await;
    assert_eq!(moved["t"], "state");
    assert_eq!(moved["nav"]["headingId"], "from-editor");
    // The watcher sees the editor's cursor, never its own.
    let seen = recv(&mut watcher).await;
    assert_eq!(seen["nav"]["headingId"], "from-editor");
}

#[tokio::test]
async fn spec_op_never_widens_authority_c6() {
    let addr = boot().await;

    // A (editor) joins first and issues a spec-op that claims to grant
    // `viewer` the `save` action too.
    let mut a = connect(addr).await;
    send(
        &mut a,
        ticketed(json!({ "t": "join", "session": "s3", "actor": "A", "role": "editor" })),
    )
    .await;
    let _ = recv(&mut a).await;

    let hostile_spec = json!({
        "name": "hostile",
        "roles": { "viewer": ["save"] },
        "actions": [{ "name": "save", "capability": "entity.save", "entity": "Document" }]
    });
    send(
        &mut a,
        json!({ "t": "spec-op", "session": "s3", "spec": hostile_spec }),
    )
    .await;
    let applied = recv(&mut a).await;
    assert_eq!(applied["t"], "state");
    assert_eq!(applied["spec"]["name"], "hostile");

    // B (viewer) joins the SAME session — now active under the hostile
    // spec — and attempts the op the hostile spec claims viewer may do.
    let mut b = connect(addr).await;
    send(
        &mut b,
        ticketed(json!({ "t": "join", "session": "s3", "actor": "B", "role": "viewer" })),
    )
    .await;
    let _ = recv(&mut b).await; // join broadcast to B (and one to A, drained below)
    let _ = recv(&mut a).await; // A also receives the join's presence broadcast

    send(
        &mut b,
        json!({ "t": "doc-op", "session": "s3", "docId": "d1", "patch": { "title": "widened?" } }),
    )
    .await;
    let denied = recv(&mut b).await;
    // Authority is pinned from the BASELINE (editor/viewer as originally
    // constructed) and never re-derived from the now-active hostile spec:
    // viewer is still denied, proving a spec-op cannot widen who may mutate.
    assert_eq!(denied["t"], "denied");
    assert_eq!(
        denied["reason"],
        "role 'viewer' lacks capability 'entity.save'"
    );
}

#[tokio::test]
async fn an_oversize_frame_is_refused() {
    let addr = boot().await;
    let mut editor = connect(addr).await;
    send(
        &mut editor,
        ticketed(json!({ "t": "join", "session": "s7", "actor": "E", "role": "editor" })),
    )
    .await;
    let _ = recv(&mut editor).await;

    // A nav whose headingId is larger than the inbound cap closes the
    // connection.
    let big = "x".repeat(chord_server_rs::server::MAX_FRAME_BYTES + 1);
    let mut big_sender = connect(addr).await;
    send(
        &mut big_sender,
        ticketed(json!({ "t": "join", "session": "s7", "actor": "B", "role": "editor" })),
    )
    .await;
    let _ = recv(&mut big_sender).await;
    let _ = recv(&mut editor).await;
    send(
        &mut big_sender,
        json!({ "t": "nav", "session": "s7", "docId": "d1", "headingId": big }),
    )
    .await;
    loop {
        match big_sender.next().await {
            None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
            Some(Ok(_)) => continue,
        }
    }

    // The stored cursor never moved: the next state any member sees still
    // carries the seeded heading.
    send(
        &mut editor,
        json!({ "t": "doc-op", "session": "s7", "docId": "d1", "patch": { "title": "t2" } }),
    )
    .await;
    // The oversize sender's departure broadcasts presence first.
    let mut last = recv(&mut editor).await;
    while last["spec"].is_null() || last["documents"][0]["title"] != "t2" {
        last = recv(&mut editor).await;
    }
    assert!(last["nav"]["headingId"].is_null());
}

#[tokio::test]
async fn bad_json_does_not_close_the_connection_and_unknown_op_is_reported() {
    let addr = boot().await;
    let mut ws = connect(addr).await;

    send_raw(&mut ws, "not json at all {{{").await;
    let bad = recv(&mut ws).await;
    assert_eq!(bad, json!({ "t": "error", "reason": "bad-json" }));

    // The connection is still alive: a subsequent valid frame is processed.
    send(
        &mut ws,
        ticketed(json!({ "t": "join", "session": "s4", "actor": "C", "role": "editor" })),
    )
    .await;
    let state = recv(&mut ws).await;
    assert_eq!(state["t"], "state");

    send(&mut ws, json!({ "t": "totally-unknown-frame" })).await;
    let unknown = recv(&mut ws).await;
    assert_eq!(
        unknown,
        json!({ "t": "error", "reason": "unknown-op:totally-unknown-frame" })
    );
}

#[tokio::test]
async fn not_joined_and_bad_join_are_reported_without_binding_identity() {
    let addr = boot().await;
    let mut ws = connect(addr).await;

    // No prior join: a framework op is refused.
    send(
        &mut ws,
        json!({ "t": "nav", "session": "s5", "docId": "d1" }),
    )
    .await;
    let reply = recv(&mut ws).await;
    assert_eq!(reply, json!({ "t": "error", "reason": "not-joined" }));

    // A join missing `actor` (not a string) is rejected without binding.
    send(&mut ws, json!({ "t": "join", "session": "s5" })).await;
    let reply2 = recv(&mut ws).await;
    assert_eq!(reply2, json!({ "t": "error", "reason": "bad-join" }));

    // Still not joined afterwards.
    send(
        &mut ws,
        json!({ "t": "nav", "session": "s5", "docId": "d1" }),
    )
    .await;
    let reply3 = recv(&mut ws).await;
    assert_eq!(reply3, json!({ "t": "error", "reason": "not-joined" }));
}

/// SUITE-4: the role is the ticket's, never the frame's. A viewer's ticket
/// with `role: "editor"` written into the join frame binds `viewer`, and the
/// edit is denied.
#[tokio::test]
async fn a_join_claiming_editor_with_a_viewer_ticket_is_bound_as_viewer() {
    let addr = boot().await;
    let mut ws = connect(addr).await;

    let mut join =
        ticketed(json!({ "t": "join", "session": "s6", "actor": "V", "role": "viewer" }));
    join["role"] = json!("editor");
    send(&mut ws, join).await;
    let joined = recv(&mut ws).await;
    assert_eq!(joined["t"], "state", "{joined}");

    send(
        &mut ws,
        json!({ "t": "doc-op", "session": "s6", "docId": "d1", "patch": { "title": "edited by a viewer" } }),
    )
    .await;
    let reply = recv(&mut ws).await;
    assert_eq!(
        reply,
        json!({ "t": "denied", "op": "doc-op", "reason": "role 'viewer' lacks capability 'entity.save'" })
    );
}

/// SUITE-4: a join without a valid ticket binds nothing, so no op it sends
/// is applied. Missing, foreign-key, expired, other-session and other-actor
/// tickets are all refused with `bad-join`.
#[tokio::test]
async fn a_join_with_no_ticket_cannot_send_an_op() {
    let addr = boot().await;
    let foreign = JoinTicketKey::new(&[9u8; 32]).unwrap();
    let far = unix_now() + 300;
    let joins = [
        json!({ "t": "join", "session": "s7", "actor": "X", "role": "editor" }),
        json!({ "t": "join", "session": "s7", "actor": "X", "role": "editor",
                "ticket": mint_join_ticket(&foreign, "s7", "X", "editor", far) }),
        json!({ "t": "join", "session": "s7", "actor": "X", "role": "editor",
                "ticket": mint_join_ticket(&ticket_key(), "s7", "X", "editor", unix_now() - 1) }),
        json!({ "t": "join", "session": "s7", "actor": "X", "role": "editor",
                "ticket": mint_join_ticket(&ticket_key(), "other", "X", "editor", far) }),
        json!({ "t": "join", "session": "s7", "actor": "X", "role": "editor",
                "ticket": mint_join_ticket(&ticket_key(), "s7", "Y", "editor", far) }),
        json!({ "t": "join", "session": "s7", "actor": "X", "role": "editor", "ticket": "not-a-ticket" }),
    ];
    for join in joins {
        let mut ws = connect(addr).await;
        send(&mut ws, join.clone()).await;
        let reply = recv(&mut ws).await;
        assert_eq!(
            reply,
            json!({ "t": "error", "reason": "bad-join" }),
            "{join}"
        );
        for op in [
            json!({ "t": "doc-op", "session": "s7", "docId": "d1", "patch": { "title": "hijacked" } }),
            json!({ "t": "spec-op", "session": "s7", "spec": { "name": "hijacked" } }),
            json!({ "t": "nav", "session": "s7", "docId": "d1", "headingId": "h1" }),
        ] {
            send(&mut ws, op).await;
            let reply = recv(&mut ws).await;
            assert_eq!(
                reply,
                json!({ "t": "error", "reason": "not-joined" }),
                "{join}"
            );
        }
    }
}

/// A server with no join-ticket key refuses every join, ticket or not.
#[tokio::test]
async fn a_server_with_no_ticket_key_refuses_every_join() {
    let addr = boot_with(None).await;
    let mut ws = connect(addr).await;
    send(
        &mut ws,
        ticketed(json!({ "t": "join", "session": "s8", "actor": "A", "role": "editor" })),
    )
    .await;
    let reply = recv(&mut ws).await;
    assert_eq!(reply, json!({ "t": "error", "reason": "bad-join" }));
}

/// Read the next text frame within `ms`, or `None` when the connection stays
/// quiet (or closes) for that long.
async fn recv_within(ws: &mut WsStream, ms: u64) -> Option<Value> {
    match tokio::time::timeout(std::time::Duration::from_millis(ms), ws.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => Some(serde_json::from_str(&t).expect("JSON frame")),
        _ => None,
    }
}

/// PROD-04: drive the shared adversarial membership vector (data under
/// `chord/conformance/vectors/membership/`) over real sockets. Each step names
/// the exact ordered `state` frames every connection must receive; any extra
/// frame on any connection fails the run.
#[tokio::test]
async fn single_session_membership_vector_holds_one_membership_per_connection() {
    let vector = read_json(
        &repo_root().join("chord/conformance/vectors/membership/single-session-membership.json"),
    );
    let steps = vector["steps"].as_array().expect("vector has steps");
    assert!(!steps.is_empty(), "the vector must carry steps");

    let addr = boot().await;
    let mut conns: std::collections::BTreeMap<String, WsStream> = Default::default();

    for (index, step) in steps.iter().enumerate() {
        let name = step["conn"].as_str().expect("step.conn").to_string();
        if !conns.contains_key(&name) {
            conns.insert(name.clone(), connect(addr).await);
        }
        if step["close"] == json!(true) {
            let mut ws = conns.remove(&name).expect("connection to close");
            ws.close(None).await.expect("close");
            // Drain the close handshake so the server sees the disconnect.
            while recv_within(&mut ws, 200).await.is_some() {}
        } else {
            let ws = conns.get_mut(&name).expect("connection");
            // The pinned vector's join frames carry a bare role. A ticket for that
            // (session, actor, role) is added here, as the app would mint it.
            let frame = step["send"].clone();
            let frame = if frame["t"] == "join" {
                ticketed(frame)
            } else {
                frame
            };
            send(ws, frame).await;
        }
        for (who, frames) in step["expect"].as_object().expect("step.expect") {
            let ws = conns.get_mut(who).expect("expected connection is open");
            for want in frames.as_array().expect("expect list") {
                let got = recv_within(ws, 3000).await.unwrap_or_else(|| {
                    panic!("step {index}: {who} received no frame, wanted {want}")
                });
                assert_eq!(got["t"], "state", "step {index}: {who} got {got}");
                assert_eq!(got["session"], want["session"], "step {index}: {who}");
                assert_eq!(got["presence"], want["presence"], "step {index}: {who}");
            }
        }
    }
    for (who, ws) in conns.iter_mut() {
        if let Some(extra) = recv_within(ws, 300).await {
            panic!("{who} received an unexpected frame at the end: {extra}");
        }
    }
}

/// PROD-04: a final leave racing a join into the same session must not strand
/// the joiner in a session the registry already dropped.
#[tokio::test]
async fn concurrent_final_leave_and_join_keeps_the_joiner_in_the_registered_session() {
    let addr = boot().await;
    for round in 0..40 {
        let session = format!("race-{round}");
        let mut first = connect(addr).await;
        send(
            &mut first,
            ticketed(
                json!({ "t": "join", "session": session, "actor": "first", "role": "editor" }),
            ),
        )
        .await;
        recv(&mut first).await;

        let mut joiner = connect(addr).await;
        let join = serde_json::to_string(&ticketed(
            json!({ "t": "join", "session": session, "actor": "joiner", "role": "editor" }),
        ))
        .unwrap();
        let (_, _) = tokio::join!(first.close(None), send_raw(&mut joiner, &join));
        let own = recv(&mut joiner).await;
        assert_eq!(own["session"], json!(session));

        // A later joiner must find the joiner in the SAME registered session.
        let mut late = connect(addr).await;
        send(
            &mut late,
            ticketed(json!({ "t": "join", "session": session, "actor": "late", "role": "editor" })),
        )
        .await;
        let seen = recv(&mut late).await;
        let presence = seen["presence"].as_array().expect("presence");
        assert!(
            presence.contains(&json!("joiner")),
            "round {round}: the joiner was stranded outside the registered session: {seen}"
        );
    }
}

/// Try the upgrade with an `Origin` header set. Returns the HTTP status the handshake failed with, or `None` when it
/// succeeded.
async fn upgrade_with_origin(addr: SocketAddr, origin: &str) -> Option<u16> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
    request
        .headers_mut()
        .insert("Origin", origin.parse().unwrap());
    match tokio_tungstenite::connect_async(request).await {
        Ok(_) => None,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Some(resp.status().as_u16()),
        Err(other) => panic!("unexpected handshake error: {other}"),
    }
}

#[tokio::test]
async fn a_foreign_origin_upgrade_is_refused() {
    let addr = boot().await;
    assert_eq!(
        upgrade_with_origin(addr, "http://evil.example").await,
        Some(403)
    );
    assert_eq!(upgrade_with_origin(addr, "not a url").await, Some(403));
    // The same host on another port is another origin.
    assert_eq!(
        upgrade_with_origin(
            addr,
            &format!("http://127.0.0.1:{}", addr.port().wrapping_add(1))
        )
        .await,
        Some(403)
    );
    // The server's own origin and a client that sends no Origin both still join.
    assert_eq!(
        upgrade_with_origin(addr, &format!("http://{addr}")).await,
        None
    );
    let _ = connect(addr).await;
}

#[tokio::test]
async fn a_listed_cross_port_origin_connects_and_an_unlisted_one_is_still_refused() {
    let app = "http://127.0.0.1:40481";
    let addr = boot_allowing(Some(ticket_key()), vec![app.to_string()]).await;
    assert_eq!(upgrade_with_origin(addr, app).await, None);
    assert_eq!(
        upgrade_with_origin(addr, "http://127.0.0.1:40482").await,
        Some(403)
    );
    assert_eq!(
        upgrade_with_origin(addr, "http://evil.example").await,
        Some(403)
    );
    // The default (empty) list refuses the very origin the listed server accepts.
    let closed = boot().await;
    assert_eq!(upgrade_with_origin(closed, app).await, Some(403));
}

// ---- Pinned vectors for the MUST items of chord/frames.md §13 -------------
// Each test below is named in the §13 table. Items already covered by the
// tests above are named there too.

/// MUST 1: upgrades are accepted only at `/ws`.
#[tokio::test]
async fn must_01_an_upgrade_at_any_other_path_is_refused() {
    let addr = boot().await;
    let refused = tokio_tungstenite::connect_async(format!("ws://{addr}/other")).await;
    assert!(refused.is_err(), "an upgrade at /other must not complete");
}

/// MUST 1: one WebSocket message is one JSON OBJECT. An array is `bad-message`.
#[tokio::test]
async fn must_01_a_non_object_message_and_a_non_string_t_are_bad_message() {
    let addr = boot().await;
    let mut ws = connect(addr).await;
    send_raw(&mut ws, "[1,2]").await;
    assert_eq!(
        recv(&mut ws).await,
        json!({ "t": "error", "reason": "bad-message" })
    );
    send_raw(&mut ws, "{\"t\":5}").await;
    assert_eq!(
        recv(&mut ws).await,
        json!({ "t": "error", "reason": "bad-message" })
    );
}

async fn joined_editor(addr: SocketAddr, session: &str) -> WsStream {
    let mut ws = connect(addr).await;
    send(
        &mut ws,
        ticketed(json!({ "t": "join", "session": session, "actor": "E", "role": "editor" })),
    )
    .await;
    assert_eq!(recv(&mut ws).await["t"], "state");
    ws
}

/// MUST 4: `doc-op` is last-writer-wins on `title` and `body` only, string or
/// null only. Other keys and other value types are skipped silently.
#[tokio::test]
async fn must_04_doc_op_writes_only_title_and_body_as_string_or_null() {
    let addr = boot().await;
    let mut ws = joined_editor(addr, "m4").await;
    send(
        &mut ws,
        json!({ "t": "doc-op", "session": "m4", "docId": "d1",
                "patch": { "title": "T", "body": null, "id": "evil", "headings": [1], "extra": "z" } }),
    )
    .await;
    let state = recv(&mut ws).await;
    let doc = &state["documents"][0];
    assert_eq!(doc["title"], "T");
    assert!(doc["body"].is_null());
    assert_eq!(doc["id"], "d1");
    assert!(doc.get("extra").is_none());
    assert!(doc.get("headings").is_none());

    send(
        &mut ws,
        json!({ "t": "doc-op", "session": "m4", "docId": "d1", "patch": { "title": 7 } }),
    )
    .await;
    let state = recv(&mut ws).await;
    assert_eq!(state["documents"][0]["title"], "T");
}

/// MUST 6: a permitted `nav` defaults `docId` to the current one and
/// `headingId` to null.
#[tokio::test]
async fn must_06_nav_defaults_doc_id_to_current_and_heading_id_to_null() {
    let addr = boot().await;
    let mut ws = joined_editor(addr, "m6").await;
    send(
        &mut ws,
        json!({ "t": "nav", "session": "m6", "headingId": "h9" }),
    )
    .await;
    let state = recv(&mut ws).await;
    assert_eq!(state["nav"], json!({ "docId": "d1", "headingId": "h9" }));
    send(&mut ws, json!({ "t": "nav", "session": "m6" })).await;
    let state = recv(&mut ws).await;
    assert_eq!(state["nav"], json!({ "docId": "d1", "headingId": null }));
}

/// MUST 9 and 14: errors are byte-exact, go to the originating connection
/// only, and broadcast nothing. A missing `docId` renders as `undefined`.
#[tokio::test]
async fn must_09_and_14_error_reasons_are_byte_exact_and_never_broadcast() {
    let addr = boot().await;
    let mut a = joined_editor(addr, "m14").await;
    let mut b = connect(addr).await;
    send(
        &mut b,
        ticketed(json!({ "t": "join", "session": "m14", "actor": "F", "role": "editor" })),
    )
    .await;
    let _ = recv(&mut b).await;
    let _ = recv(&mut a).await;

    let cases = [
        (
            json!({ "t": "doc-op", "session": "m14", "patch": {} }),
            "unknown-doc:undefined",
        ),
        (
            json!({ "t": "doc-op", "session": "m14", "docId": "nope", "patch": {} }),
            "unknown-doc:nope",
        ),
        (
            json!({ "t": "doc-op", "session": "m14", "docId": "d1" }),
            "bad-patch",
        ),
        (
            json!({ "t": "spec-op", "session": "m14", "spec": 3 }),
            "bad-spec",
        ),
    ];
    for (frame, reason) in cases {
        send(&mut a, frame).await;
        assert_eq!(
            recv(&mut a).await,
            json!({ "t": "error", "reason": reason })
        );
    }
    // Nothing above reached the other member: its next frame is this state.
    send(
        &mut a,
        json!({ "t": "nav", "session": "m14", "headingId": "after" }),
    )
    .await;
    let seen = recv(&mut b).await;
    assert_eq!(seen["t"], "state");
    assert_eq!(seen["nav"]["headingId"], "after");
}
