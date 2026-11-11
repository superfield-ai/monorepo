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
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedSender;

use crate::path_contain::contained_path;
use crate::session::{ClientHandle, Hub, OpResult, Session};
use crate::{capability_registry, component_registry, validate_spec};

/// Everything the axum app needs, shared across connections/requests.
pub struct AppState {
    pub hub: Hub,
    pub chord_dir: PathBuf,
    pub known_components: BTreeSet<String>,
    // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) ADD: `pub schema_validator: jsonschema::Validator`
    // (or the chosen crate's type), compiled once in AppState::new and passed to validate_spec in validate_handler.
    // SCOUT(web-reference-server-bound-chord-role) ADD: `pub join_ticket_key: Option<JoinTicketKey>`, copied from
    // opts in AppState::new and read by handle_join.
    pub known_capabilities: BTreeSet<String>,
}

/// Inputs to [`build_app`]. `schema_json`/`capabilities_json` are parsed
/// once at boot so a missing/broken normative artifact fails loudly at
/// startup rather than on the first request.
pub struct BuildOpts {
    // SCOUT(web-reference-server-bound-chord-role) ADD: `pub join_ticket_key: Option<JoinTicketKey>` (the
    // verifying key for app-minted join tickets), copied into AppState and checked in handle_join.
    pub base_spec: Value,
    pub doc_seed: Value,
    pub fixtures_dir: Option<PathBuf>,
    pub chord_dir: PathBuf,
    pub schema_json: Value,
    pub capabilities_json: Value,
}

// SCOUT(web-reference-server-bound-chord-role) EDIT: copy `opts.join_ticket_key` into AppState in AppState::new
// (the field is marked in AppState above), and ADD the verifier
// `pub fn verify_join_ticket(key: &JoinTicketKey, ticket: &str, now: u64) -> Option<(String, String, String)>`
// returning (session, actor, role) for a valid, unexpired ticket; handle_join calls it.
impl AppState {
    /// Build the shared state from the boot inputs. [`build_app`] serves it
    /// over `/ws`; [`crate::vamp`] drives the same state in process.
    pub fn new(opts: BuildOpts) -> Self {
        AppState {
            // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: compile opts.schema_json once here into
            // `schema_validator` and fail loudly at boot if the schema does not compile.
            known_components: component_registry(&opts.schema_json),
            known_capabilities: capability_registry(&opts.capabilities_json),
            hub: Hub::new(opts.base_spec, opts.doc_seed, opts.fixtures_dir),
            chord_dir: opts.chord_dir,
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
    // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: pass the compiled schema validator held in AppState
    // once validate_spec takes it.
    let observed = validate_spec(&spec, &state.known_components, &state.known_capabilities);
    Json(observed).into_response()
}

// SCOUT(studio-token-gate-origin-and-baseline) EDIT: read the Origin header (take `headers: HeaderMap`) and answer 403
// before the upgrade when Origin is present and is not this server's own origin (SUITE-3).
// SCOUT(studio-token-gate-origin-and-baseline) TEST: add `a_foreign_origin_upgrade_is_refused` in tests/ws_conformance.rs.
// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: cap inbound frames with
// `ws.max_message_size(MAX_FRAME_BYTES).max_frame_size(MAX_FRAME_BYTES)` (a few hundred KiB; SUITE-6).
async fn ws_upgrade(ws: WebSocketUpgrade, State(state): State<Arc<AppState>>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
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
    // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: replace the unbounded channel with
    // `tokio::sync::mpsc::channel::<String>(OUTBOUND_QUEUE_CAP)`; a full queue (try_send Err) drops the slow connection (SUITE-6).
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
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

    while let Some(next) = ws_receiver.next().await {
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

// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: take the bounded `Sender<String>` and use `try_send`;
// every `UnboundedSender<String>` parameter in this file (route_text, handle_join) changes with it.
fn send_frame(tx: &UnboundedSender<String>, frame: Value) {
    if let Ok(text) = serde_json::to_string(&frame) {
        let _ = tx.send(text);
    }
}

/// Decode one inbound message and route it (frames.md §1.3, §1.6, §4-§6).
/// The `/ws` read loop and [`crate::vamp`]'s in-process actors both call it,
/// so a Vamp journey runs the exact frame routing a socket gets.
pub(crate) fn route_text(
    state: &Arc<AppState>,
    conn_id: u64,
    tx: &UnboundedSender<String>,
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
    tx: &UnboundedSender<String>,
    joined: &mut Option<Joined>,
    obj: &serde_json::Map<String, Value>,
) {
    let session_field = obj.get("session").and_then(Value::as_str);
    let actor_field = obj.get("actor").and_then(Value::as_str);
    let (Some(session_id), Some(actor)) = (session_field, actor_field) else {
        send_frame(tx, json!({ "t": "error", "reason": "bad-join" }));
        return;
    };
    // SCOUT(web-reference-server-bound-chord-role) EDIT: stop binding the role the join frame claims. Verify an
    // app-minted signed join ticket (`ticket` field carrying session, actor, role, expiry) with a key held in AppState,
    // and take role and actor from it; a join with no valid ticket is refused (`bad-join`) or bound to `watch` (SUITE-4).
    // SCOUT(web-reference-server-bound-chord-role) TEST: add `a_join_claiming_editor_with_a_viewer_ticket_is_bound_as_viewer`
    // and `a_join_with_no_ticket_cannot_send_an_op` in tests/ws_conformance.rs.
    let role = obj
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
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
