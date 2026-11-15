//! server — the axum HTTP + `/ws` boot for chord-server-rs (D3:
//! axum + tokio-tungstenite via axum's `ws` feature).
//!
//! Boots:
//!   1. `/healthz` — plain-text `ok` (200), for a boot-readiness probe.
//!   2. `/ws` — the ONLY path accepting a WebSocket upgrade (frames.md
//!      §1.2). Every other path is never upgraded.
//!   3. `/chord/<file>` — serves the frozen `chord/` artifacts (schema.json,
//!      capabilities.json, ...) as plain JSON, containment-guarded (§10.5).
//!   4. `/chord/validate` (POST) — an ADDITIVE, non-normative endpoint (NOT
//!      a `/ws` frame, so it adds no wire vocabulary to the frames.md
//!      contract) that runs this crate's own `validate_spec` (issue #71) on
//!      a posted spec and returns its `Observation` as JSON. This is what
//!      lets a conformance client grade chord-server-rs's verdict-level
//!      behaviour against `chord/conformance/vectors/verdict/` from a live,
//!      booted process (issue #72), without inventing a new `/ws` frame
//!      type — the frames.md wire-frame contract governs only the `/ws`
//!      protocol (§1.1); this is a separate HTTP route, exactly like
//!      `/healthz` and the static `/chord/*` artifacts already are.
//!
//! A `join` binds the role its app-signed `ticket` carries
//! ([`crate::ticket`], frames.md §4.1.1), never the role the frame names.
//!
//! The `/ws` connection speaks ONLY the four normative inbound frames
//! (`join`/`doc-op`/`spec-op`/`nav`) and the three normative outbound frames
//! (`state`/`denied`/`error`) per chord/frames.md — no studio/tooling frame,
//! no extension seam (this crate is the bare framework core with no
//! extension composed).

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::path_contain::contained_path;
use crate::session::{ClientHandle, Hub, OpResult, Outbox, Session, OUTBOUND_QUEUE_CAP};
use crate::ticket::{unix_now, verify_join_ticket, JoinTicketKey};
use crate::{capability_registry, compile_schema, component_registry, validate_spec};

/// The largest inbound WebSocket message the server accepts (frames.md §1.7).
/// A larger message closes the connection. 256 KiB holds the biggest spec-op a
/// session carries with room to spare.
pub const MAX_FRAME_BYTES: usize = 256 * 1024;

/// Everything the axum app needs, shared across connections/requests.
pub struct AppState {
    pub hub: Hub,
    pub chord_dir: PathBuf,
    pub known_components: BTreeSet<String>,
    /// `chord/schema.json`, compiled once at boot.
    pub schema_validator: jsonschema::Validator,
    pub known_capabilities: BTreeSet<String>,
    /// The key join tickets are verified with (frames.md §4.1.1). With none,
    /// every join is refused.
    pub join_ticket_key: Option<JoinTicketKey>,
    /// Origins (`scheme://host[:port]`) allowed to upgrade `/ws` besides the server's own (SUITE-3).
    /// Set by the embedder when its app page is served from another port. Empty refuses every
    /// cross-origin upgrade. No wildcard: an entry that is not an exact origin fails at boot.
    pub allowed_origins: Vec<String>,
}

/// Inputs to [`build_app`]. `schema_json`/`capabilities_json` are parsed
/// once at boot so a missing/broken normative artifact fails loudly at
/// startup rather than on the first request.
pub struct BuildOpts {
    /// The key app-minted join tickets are verified with. A join binds the
    /// role its ticket carries. With `None` every join is refused, so the
    /// server serves only `/healthz`, `/chord/*` and `/chord/validate`.
    pub join_ticket_key: Option<JoinTicketKey>,
    pub base_spec: Value,
    pub doc_seed: Value,
    pub fixtures_dir: Option<PathBuf>,
    pub chord_dir: PathBuf,
    pub schema_json: Value,
    pub capabilities_json: Value,
    /// Origins allowed to upgrade `/ws` besides the server's own. Empty by default (same-origin only).
    pub allowed_origins: Vec<String>,
}

impl AppState {
    /// Build the shared state from the boot inputs. [`build_app`] serves it
    /// over `/ws`; [`crate::vamp`] drives the same state in process.
    pub fn new(opts: BuildOpts) -> Self {
        let schema_validator =
            compile_schema(&opts.schema_json).expect("chord/schema.json must compile at boot");
        AppState {
            schema_validator,
            known_components: component_registry(&opts.schema_json),
            known_capabilities: capability_registry(&opts.capabilities_json),
            hub: Hub::new(opts.base_spec, opts.doc_seed, opts.fixtures_dir),
            chord_dir: opts.chord_dir,
            join_ticket_key: opts.join_ticket_key,
            allowed_origins: opts
                .allowed_origins
                .iter()
                .map(|o| {
                    normalize_origin(o).unwrap_or_else(|e| panic!("allowed origin {o:?}: {e}"))
                })
                .collect(),
        }
    }
}

pub fn build_app(opts: BuildOpts) -> Router {
    let state = Arc::new(AppState::new(opts));

    Router::new()
        .route("/healthz", get(healthz))
        .route("/ws", get(ws_upgrade))
        .route("/chord/validate", post(validate_handler))
        .route("/chord/{*path}", get(chord_static))
        .with_state(state)
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

/// Serve one frozen `chord/` artifact as plain JSON. Containment-guarded
/// (frames.md §10.5) exactly like the seed-fixture loader; a directory, a
/// missing file, or an escape all resolve to 404 (never a silent fallback
/// that serves the wrong file).
async fn chord_static(
    State(state): State<Arc<AppState>>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    let Some(abs) = contained_path(&state.chord_dir, &path) else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };
    match tokio::fs::read(&abs).await {
        Ok(bytes) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            bytes,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "Not Found").into_response(),
    }
}

/// Additive, non-normative verdict endpoint — see the module doc comment.
async fn validate_handler(State(state): State<Arc<AppState>>, Json(spec): Json<Value>) -> Response {
    let observed = validate_spec(
        &spec,
        &state.schema_validator,
        &state.known_components,
        &state.known_capabilities,
    );
    Json(observed).into_response()
}

/// An allow-list entry in its compared form: an exact `scheme://host[:port]`, lowercased. A wildcard,
/// a path, or a bare host is refused, so the list can never widen into "any origin".
fn normalize_origin(origin: &str) -> Result<String, &'static str> {
    let Some((scheme, authority)) = origin.split_once("://") else {
        return Err("must be scheme://host[:port]");
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']');
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        || authority.is_empty()
        || !authority.chars().all(plain)
    {
        return Err("must be an exact origin with no wildcard or path");
    }
    Ok(origin.to_ascii_lowercase())
}

/// True when an upgrade carries no `Origin` (not a browser), an `Origin` whose host:port equals the
/// request's `Host`, or an `Origin` the embedder listed in `allowed` (already normalized). Anything
/// else is a cross-origin upgrade (SUITE-3) and is refused with a 403.
fn origin_allowed(headers: &HeaderMap, allowed: &[String]) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some(origin) = origin.to_str().ok() else {
        return false;
    };
    if allowed.iter().any(|a| a.eq_ignore_ascii_case(origin)) {
        return true;
    }
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    // `Origin` is `scheme://host[:port]`; compare its authority to `Host`, ignoring case.
    let authority = origin.split_once("://").map(|(_, rest)| rest).unwrap_or("");
    !authority.is_empty() && !authority.contains('/') && authority.eq_ignore_ascii_case(host)
}

async fn ws_upgrade(
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> Response {
    if !origin_allowed(&headers, &state.allowed_origins) {
        return (StatusCode::FORBIDDEN, "cross-origin upgrade refused").into_response();
    }
    ws.max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state))
}

/// The connection-bound join state (frames.md §1.5): blank until a valid
/// `join`, then holds the joined session so later ops route directly to it
/// without a fresh hub lookup.
pub(crate) struct Joined {
    session_id: String,
    session: Arc<std::sync::Mutex<Session>>,
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>) {
    let (mut ws_sender, mut ws_receiver) = socket.split();
    let (queue, mut rx) = tokio::sync::mpsc::channel::<String>(OUTBOUND_QUEUE_CAP);
    let tx = Outbox::new(queue);
    let kick = tx.kick.clone();
    let conn_id = state.hub.next_conn_id();

    // Forward whatever the session broadcasts (or a direct diagnostic frame)
    // to the real socket. Decoupled from the read loop so a slow/dead sink
    // never blocks processing of other connections' broadcasts (§7.3/§7.4).
    let send_task = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            if ws_sender.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });

    let mut joined: Option<Joined> = None;

    loop {
        // A full outbound queue kicks the connection: stop reading, close.
        let next = tokio::select! {
            next = ws_receiver.next() => next,
            _ = kick.notified() => break,
        };
        let Some(next) = next else { break };
        // An oversize message makes the read an error: the connection closes.
        let Ok(msg) = next else { break };
        match msg {
            Message::Text(text) => {
                route_text(&state, conn_id, &tx, &mut joined, text.as_str());
            }
            Message::Close(_) => break,
            _ => {} // binary/ping/pong frames are not part of the frames.md contract
        }
    }

    if let Some(Joined { session_id, .. }) = joined {
        state.hub.disconnect(&session_id, conn_id);
    }
    send_task.abort();
}

fn send_frame(tx: &Outbox, frame: Value) {
    if let Ok(text) = serde_json::to_string(&frame) {
        tx.deliver(text);
    }
}

/// Decode one inbound message and route it (frames.md §1.3, §1.6, §4-§6).
/// The `/ws` read loop and [`crate::vamp`]'s in-process actors both call it,
/// so a Vamp journey runs the exact frame routing a socket gets.
pub(crate) fn route_text(
    state: &Arc<AppState>,
    conn_id: u64,
    tx: &Outbox,
    joined: &mut Option<Joined>,
    text: &str,
) {
    let parsed: Result<Value, _> = serde_json::from_str(text);
    let msg = match parsed {
        Ok(v) => v,
        Err(_) => {
            send_frame(tx, json!({ "t": "error", "reason": "bad-json" }));
            return;
        }
    };

    let Some(obj) = msg.as_object() else {
        send_frame(tx, json!({ "t": "error", "reason": "bad-message" }));
        return;
    };
    let Some(t) = obj.get("t").and_then(Value::as_str) else {
        send_frame(tx, json!({ "t": "error", "reason": "bad-message" }));
        return;
    };

    if t == "join" {
        handle_join(state, conn_id, tx, joined, obj);
        return;
    }

    if t == "doc-op" || t == "spec-op" || t == "nav" {
        let Some(Joined { session, .. }) = joined.as_ref() else {
            send_frame(tx, json!({ "t": "error", "reason": "not-joined" }));
            return;
        };
        let outcome = {
            let mut session = session.lock().expect("session mutex poisoned");
            session.handle(conn_id, &msg)
        };
        match outcome {
            OpResult::Applied => {}
            OpResult::Denied { op, reason } => {
                send_frame(tx, json!({ "t": "denied", "op": op, "reason": reason }))
            }
            OpResult::Error { reason } => send_frame(tx, json!({ "t": "error", "reason": reason })),
        }
        return;
    }

    // No extension seam is composed onto this bare framework core (frames.md
    // §12): every other frame type is unconditionally unknown.
    send_frame(
        tx,
        json!({ "t": "error", "reason": format!("unknown-op:{t}") }),
    );
}

fn handle_join(
    state: &Arc<AppState>,
    conn_id: u64,
    tx: &Outbox,
    joined: &mut Option<Joined>,
    obj: &serde_json::Map<String, Value>,
) {
    let session_field = obj.get("session").and_then(Value::as_str);
    let actor_field = obj.get("actor").and_then(Value::as_str);
    let (Some(session_id), Some(actor)) = (session_field, actor_field) else {
        send_frame(tx, json!({ "t": "error", "reason": "bad-join" }));
        return;
    };
    // The role comes from the app-signed ticket, never from the frame's own
    // `role` field (frames.md §4.1.1, SUITE-4). A join with no valid ticket
    // for this session and actor is refused and binds nothing.
    let ticket = obj.get("ticket").and_then(Value::as_str);
    let verified = match (&state.join_ticket_key, ticket) {
        (Some(key), Some(ticket)) => verify_join_ticket(key, ticket, unix_now()),
        _ => None,
    };
    let Some(verified) = verified.filter(|t| t.session == session_id && t.actor == actor) else {
        send_frame(tx, json!({ "t": "error", "reason": "bad-join" }));
        return;
    };
    let role = verified.role;
    let seed_ref = obj.get("seed").and_then(Value::as_str);

    // One membership per connection (PROD-04): the hub detaches the
    // connection from its previous session, then joins the new one, under
    // one registry lock.
    let previous = joined.as_ref().map(|j| j.session_id.as_str());
    let session = state.hub.join(
        previous,
        session_id,
        seed_ref,
        ClientHandle {
            conn_id,
            actor: Some(actor.to_string()),
            role,
            sender: tx.clone(),
        },
    );
    *joined = Some(Joined {
        session_id: session_id.to_string(),
        session,
    });
}

/// Boot the server on `host:port` (0 => OS-assigned ephemeral port). Returns
/// the bound address and a future that serves forever — the caller awaits
/// it (or spawns it) after logging/using the bound address.
pub async fn serve(
    host: &str,
    port: u16,
    opts: BuildOpts,
) -> std::io::Result<(SocketAddr, impl std::future::Future<Output = ()>)> {
    let app = build_app(opts);
    let listener = TcpListener::bind((host, port)).await?;
    let addr = listener.local_addr()?;
    let fut = async move {
        axum::serve(listener, app)
            .await
            .expect("axum server crashed");
    };
    Ok((addr, fut))
}

#[cfg(test)]
mod origin_tests {
    use super::*;

    fn headers(origin: Option<&str>, host: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, host.parse().unwrap());
        if let Some(o) = origin {
            h.insert(header::ORIGIN, o.parse().unwrap());
        }
        h
    }

    fn list(entries: &[&str]) -> Vec<String> {
        entries
            .iter()
            .map(|e| normalize_origin(e).unwrap())
            .collect()
    }

    #[test]
    fn a_listed_origin_is_allowed() {
        let h = headers(Some("http://127.0.0.1:40481"), "127.0.0.1:43073");
        assert!(origin_allowed(&h, &list(&["http://127.0.0.1:40481"])));
        assert!(origin_allowed(&h, &list(&["HTTP://127.0.0.1:40481"])));
    }

    #[test]
    fn an_unlisted_origin_is_refused() {
        let h = headers(Some("http://evil.example"), "127.0.0.1:43073");
        assert!(!origin_allowed(&h, &list(&["http://127.0.0.1:40481"])));
    }

    #[test]
    fn the_empty_list_still_refuses_a_cross_port_origin() {
        let h = headers(Some("http://127.0.0.1:40481"), "127.0.0.1:43073");
        assert!(!origin_allowed(&h, &[]));
    }

    #[test]
    fn same_origin_and_no_origin_are_allowed_with_an_empty_list() {
        assert!(origin_allowed(&headers(Some("http://h:1"), "h:1"), &[]));
        assert!(origin_allowed(&headers(None, "h:1"), &[]));
    }

    #[test]
    fn a_wildcard_or_inexact_entry_is_refused_at_boot() {
        for bad in [
            "*",
            "http://*",
            "http://a.example/",
            "a.example",
            "http://a.example/x",
        ] {
            assert!(normalize_origin(bad).is_err(), "{bad}");
        }
    }
}
