//! session — the authoritative in-session shared state (chord/frames.md §4,
//! §6, §7, §8, §10), a from-scratch Rust reimplementation of the semantics
//! `server/session.ts` + `server/hub.ts` describe. chord-server-rs shares
//! zero code with that TS tree (`tests/no_shared_code.rs`); this module
//! reproduces the NORMATIVE BEHAVIOUR the frames contract pins, not its
//! source.
//!
//! - [`Authority`] / [`is_allowed`] — the frozen-at-construction capability
//!   gate (§6.2, §10.2): derived ONLY from the baseline spec, never
//!   re-derived from the mutable active spec, so a spec-op can reshape
//!   surfaces but never widen who may mutate (C6).
//! - [`Session`] — one session's authoritative state: active spec, frozen
//!   authority, documents, nav, the additive collections, and connected
//!   clients (presence).
//! - [`Hub`] — the session registry: get-or-create with seed pinning (§10.4)
//!   and the per-connection `join`/op routing (§4).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::Sender;
use tokio::sync::Notify;

use crate::path_contain::contained_path;

/// The most frames one connection may have queued for its socket (frames.md
/// §1.7). A member whose queue is full is a slow consumer: it is dropped, so
/// no connection grows an unbounded queue.
pub const OUTBOUND_QUEUE_CAP: usize = 256;

/// The delivery side of one connection: a bounded queue of pre-serialized
/// frames plus a `kick` that tells the socket loop to close the connection.
#[derive(Clone)]
pub struct Outbox {
    pub tx: Sender<String>,
    pub kick: Arc<Notify>,
}

impl Outbox {
    pub fn new(tx: Sender<String>) -> Self {
        Outbox {
            tx,
            kick: Arc::new(Notify::new()),
        }
    }

    /// Queue one frame. A full queue kicks the connection and returns false.
    /// A closed queue (the socket already ended) returns false too.
    pub fn deliver(&self, text: String) -> bool {
        match self.tx.try_send(text) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.kick.notify_one();
                false
            }
            Err(TrySendError::Closed(_)) => false,
        }
    }
}

/// Fields of a document a `doc-op` is permitted to mutate (frames.md §4.2).
/// `headings` is derived and `id` is identity — neither is writable.
const EDITABLE_DOC_FIELDS: [&str; 2] = ["title", "body"];

/// The frozen `OP_CAPABILITY` map (frames.md §6.1). `None` for any other op.
pub fn op_capability(op: &str) -> Option<&'static str> {
    match op {
        "doc-op" => Some("entity.save"),
        "spec-op" => Some("entity.save"),
        "nav" => Some("view.navigate"),
        _ => None,
    }
}

/// The frozen authorization policy (frames.md §10.2): `roles` maps a role
/// string to the action names granted to it; `actions` is the baseline's
/// declared action list (each `{ name, capability, .. }`). Pinned once at
/// session construction from the BASELINE spec and never mutated.
#[derive(Clone, Debug, Default)]
pub struct Authority {
    pub roles: HashMap<String, Vec<String>>,
    pub actions: Vec<Value>,
}

impl Authority {
    pub fn from_base_spec(base_spec: &Value) -> Self {
        let roles = base_spec
            .get("roles")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .filter_map(|(role, granted)| {
                        let list: Vec<String> = granted
                            .as_array()?
                            .iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect();
                        Some((role.clone(), list))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let actions = base_spec
            .get("actions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Authority { roles, actions }
    }
}

/// `isAllowed(policy, role, requiredCapability)` (frames.md §6.2). Pure,
/// deterministic, deny-by-default: true iff the policy declares an action
/// that both carries `required_capability` AND is granted to `role`.
pub fn is_allowed(policy: &Authority, role: &str, required_capability: &str) -> bool {
    let granted = match policy.roles.get(role) {
        Some(g) => g,
        None => return false,
    };
    for action in &policy.actions {
        let Some(obj) = action.as_object() else {
            continue;
        };
        let cap = obj.get("capability").and_then(Value::as_str);
        let name = obj.get("name").and_then(Value::as_str);
        if cap == Some(required_capability) {
            if let Some(name) = name {
                if granted.iter().any(|g| g == name) {
                    return true;
                }
            }
        }
    }
    false
}

/// The reference implementation interpolates a raw (possibly-missing) field
/// directly into a JS template literal (`${msg && msg.docId}`), so an absent
/// field renders as the literal string `"undefined"`, not an empty tail
/// (frames.md §11.5). Reproduced verbatim for byte-compatible reason strings.
fn raw_interpolate(v: Option<&Value>) -> String {
    match v {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

/// Shared session/view cursor state (frames.md §4.4, §8).
#[derive(Clone, Debug, Default)]
pub struct Nav {
    pub doc_id: Option<String>,
    pub heading_id: Option<String>,
}

impl Nav {
    fn from_seed(seed_nav: Option<&Value>) -> Self {
        match seed_nav.and_then(Value::as_object) {
            Some(obj) => Nav {
                doc_id: obj.get("docId").and_then(Value::as_str).map(String::from),
                heading_id: obj
                    .get("headingId")
                    .and_then(Value::as_str)
                    .map(String::from),
            },
            None => Nav::default(),
        }
    }

    fn to_value(&self) -> Value {
        json!({ "docId": self.doc_id, "headingId": self.heading_id })
    }
}

/// A transport-agnostic connected client (presence + wire fan-out target).
/// `sender` delivers pre-serialized JSON text frames (§7.1); a send to a
/// dead connection's channel is a no-op error, swallowed by the caller
/// (§7.3 dead-connection isolation).
pub struct ClientHandle {
    pub conn_id: u64,
    pub actor: Option<String>,
    pub role: String,
    pub sender: Outbox,
}

/// The outcome of one mutating op (frames.md §6.3). `Applied` has already
/// broadcast a fresh `state` to the whole session; the other variants carry
/// the diagnostic frame the caller sends to the ORIGINATING connection only
/// (never broadcast, §5, §7.4).
pub enum OpResult {
    Applied,
    Denied { op: String, reason: String },
    Error { reason: String },
}

/// One session's authoritative state (frames.md §8, §10).
pub struct Session {
    pub id: String,
    pub spec: Value,
    pub authority: Authority,
    pub documents: Vec<Value>,
    pub nav: Nav,
    pub variants: Vec<Value>,
    pub grades: Vec<Value>,
    pub summary: Value,
    pub tasks: Vec<Value>,
    pub clients: Vec<ClientHandle>,
    /// The version-of-record fixture this session was seeded from
    /// ('baseline' when unseeded). Descriptive only; the authority floor is
    /// always the baseline (§10.2) regardless of this value.
    pub seed_name: String,
}

impl Session {
    /// `base_spec` pins `authority` (§10.2, NEVER re-derived). `seed_spec`
    /// (from a join's `seed` field, resolved by the hub) seeds the ACTIVE
    /// spec ONLY — `None` means the default path: `spec = clone(base_spec)`.
    /// `doc_seed` is the project's deterministic `seed.json` (documents/nav/
    /// variants/grades/summary/tasks) — identical for every session of this
    /// hub, never influenced by the join's `seed` field.
    pub fn new(
        id: String,
        base_spec: &Value,
        seed_spec: Option<Value>,
        doc_seed: &Value,
        seed_name: String,
    ) -> Self {
        let spec = seed_spec.unwrap_or_else(|| base_spec.clone());
        let authority = Authority::from_base_spec(base_spec);
        let documents = doc_seed
            .get("documents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let nav = Nav::from_seed(doc_seed.get("nav"));
        let variants = doc_seed
            .get("variants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let grades = doc_seed
            .get("grades")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let summary = doc_seed.get("summary").cloned().unwrap_or(Value::Null);
        let tasks = doc_seed
            .get("tasks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Session {
            id,
            spec,
            authority,
            documents,
            nav,
            variants,
            grades,
            summary,
            tasks,
            clients: Vec::new(),
            seed_name,
        }
    }

    /// Unique actor ids in first-seen order, excluding `watch` (C14) and
    /// clients with no bound actor (frames.md §9).
    pub fn presence(&self) -> Vec<String> {
        let mut seen: Vec<String> = Vec::new();
        for c in &self.clients {
            if c.role == "watch" {
                continue;
            }
            if let Some(actor) = &c.actor {
                if !seen.contains(actor) {
                    seen.push(actor.clone());
                }
            }
        }
        seen
    }

    /// The full authoritative `state` frame (frames.md §8) — all nine
    /// normative keys, always present.
    pub fn snapshot(&self) -> Value {
        json!({
            "t": "state",
            "session": self.id,
            "spec": self.spec,
            "documents": self.documents,
            "nav": self.nav.to_value(),
            "presence": self.presence(),
            "variants": self.variants,
            "grades": self.grades,
            "summary": self.summary,
            "tasks": self.tasks,
        })
    }

    /// Broadcast one fresh `state` snapshot to every client in the session
    /// (§7.1, §7.2: built once, sent identically to all). Dead-connection
    /// sends are silently dropped (§7.3); they never abort the fan-out.
    pub fn broadcast(&mut self) {
        let frame = self.snapshot();
        let text = serde_json::to_string(&frame).expect("state frame is always serializable");
        // A member whose bounded queue is full is a slow consumer: it is
        // kicked and removed, never queued for without limit (frames.md §1.7).
        let mut dropped = Vec::new();
        for c in &self.clients {
            if c.sender.tx.is_closed() {
                continue;
            }
            if !c.sender.deliver(text.clone()) {
                dropped.push(c.conn_id);
            }
        }
        if !dropped.is_empty() {
            self.clients.retain(|c| !dropped.contains(&c.conn_id));
            // Presence changed: the remaining members see it.
            self.broadcast();
        }
    }

    /// Attach a joined client and broadcast fresh state to all (presence
    /// update for existing members, full state for the joiner).
    /// A connection holds ONE membership per session: a repeated join by the
    /// same connection replaces its handle (latest actor/role wins), so a
    /// connection id never appears twice (PROD-04).
    pub fn join(&mut self, client: ClientHandle) {
        self.clients.retain(|c| c.conn_id != client.conn_id);
        self.clients.push(client);
        self.broadcast();
    }

    /// Detach a client by connection id; broadcast updated presence to the
    /// rest if it was actually present. Returns whether it was removed.
    pub fn leave(&mut self, conn_id: u64) -> bool {
        let before = self.clients.len();
        self.clients.retain(|c| c.conn_id != conn_id);
        let removed = self.clients.len() != before;
        if removed {
            self.broadcast();
        }
        removed
    }

    pub fn is_empty(&self) -> bool {
        self.clients.is_empty()
    }

    /// Handle one mutating op from an already-joined connection (frames.md
    /// §6.3). The role checked is the CONNECTION-BOUND role from `join`,
    /// never a field on the op frame (C5).
    pub fn handle(&mut self, conn_id: u64, msg: &Value) -> OpResult {
        let role = self
            .clients
            .iter()
            .find(|c| c.conn_id == conn_id)
            .map(|c| c.role.clone())
            .unwrap_or_default();
        let op = msg.get("t").and_then(Value::as_str).unwrap_or("");

        let cap = match op_capability(op) {
            Some(cap) => cap,
            None => {
                return OpResult::Error {
                    reason: format!("unknown-op:{op}"),
                }
            }
        };

        // Every op, `nav` included, needs the capability its OP_CAPABILITY
        // entry names, granted to the connection-bound role (§6.3, §6.4).
        // `watch` is observe-only (§2): it is denied every op even when a
        // baseline grants its role an action.
        if role == "watch" || !is_allowed(&self.authority, &role, cap) {
            return OpResult::Denied {
                op: op.to_string(),
                reason: format!("role '{role}' lacks capability '{cap}'"),
            };
        }

        let apply_result = match op {
            "doc-op" => self.apply_doc_op(msg),
            "spec-op" => self.apply_spec_op(msg),
            "nav" => {
                self.apply_nav(msg);
                Ok(())
            }
            _ => unreachable!("op_capability already filtered to the three known ops"),
        };

        match apply_result {
            Ok(()) => {
                self.broadcast();
                OpResult::Applied
            }
            Err(reason) => OpResult::Error { reason },
        }
    }

    /// Last-writer-wins on `title`/`body` only, string-or-null only (§4.2,
    /// C11): no merge, no conflict detection.
    fn apply_doc_op(&mut self, msg: &Value) -> Result<(), String> {
        let doc_id_field = msg.get("docId");
        let doc_id_str = doc_id_field.and_then(Value::as_str);
        let doc_index = doc_id_str.and_then(|id| {
            self.documents
                .iter()
                .position(|d| d.get("id").and_then(Value::as_str) == Some(id))
        });
        let Some(doc_index) = doc_index else {
            return Err(format!("unknown-doc:{}", raw_interpolate(doc_id_field)));
        };
        let patch: &Map<String, Value> = match msg.get("patch").and_then(Value::as_object) {
            Some(p) => p,
            None => return Err("bad-patch".to_string()),
        };
        // Clone the patch entries we intend to apply up-front so we don't
        // hold two borrows of `self.documents` simultaneously.
        let updates: Vec<(String, Value)> = patch
            .iter()
            .filter(|(k, v)| {
                EDITABLE_DOC_FIELDS.contains(&k.as_str()) && (v.is_string() || v.is_null())
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(obj) = self.documents[doc_index].as_object_mut() {
            for (k, v) in updates {
                obj.insert(k, v);
            }
        }
        Ok(())
    }

    /// Unvalidated replace (§4.3, §10.2): the incoming spec becomes the new
    /// active spec verbatim. No schema validation/repair. Authority is
    /// NEVER touched here — `self.authority` was pinned at construction and
    /// this function does not read or write it, so a spec-op (however wide
    /// its own `roles`/`actions` claims) can never widen who may mutate (C6).
    fn apply_spec_op(&mut self, msg: &Value) -> Result<(), String> {
        match msg.get("spec") {
            Some(spec @ Value::Object(_)) => {
                self.spec = spec.clone();
                Ok(())
            }
            _ => Err("bad-spec".to_string()),
        }
    }

    /// `docId` defaults to the current doc if not a string; `headingId`
    /// defaults to `null` if not a string (§4.4). Always succeeds.
    fn apply_nav(&mut self, msg: &Value) {
        let doc_id = msg
            .get("docId")
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| self.nav.doc_id.clone());
        let heading_id = msg
            .get("headingId")
            .and_then(Value::as_str)
            .map(String::from);
        self.nav = Nav { doc_id, heading_id };
    }
}

/// The session registry (frames.md §10.4). Transport-agnostic: callers hand
/// it a `ClientHandle` whose `sender` delivers to whatever transport is in
/// use (a real `/ws` connection, or an in-process test double).
pub struct Hub {
    sessions: Mutex<HashMap<String, Arc<Mutex<Session>>>>,
    base_spec: Value,
    doc_seed: Value,
    fixtures_dir: Option<PathBuf>,
    next_conn_id: AtomicU64,
}

impl Hub {
    pub fn new(base_spec: Value, doc_seed: Value, fixtures_dir: Option<PathBuf>) -> Self {
        Hub {
            sessions: Mutex::new(HashMap::new()),
            base_spec,
            doc_seed,
            fixtures_dir,
            next_conn_id: AtomicU64::new(1),
        }
    }

    pub fn next_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Resolve a named fixture (`<name>.json`) inside `fixtures_dir` through
    /// the containment guard (frames.md §10.5). `None` on any miss/escape —
    /// the caller LOUD-warns and falls back to baseline; a hostile seed
    /// never silently wins.
    fn load_seed_fixture(&self, name: &str) -> Option<Value> {
        let dir = self.fixtures_dir.as_ref()?;
        let file_name = if name.ends_with(".json") {
            name.to_string()
        } else {
            format!("{name}.json")
        };
        let abs = contained_path(dir, &file_name)?;
        let raw = std::fs::read_to_string(abs).ok()?;
        let parsed: Value = serde_json::from_str(&raw).ok()?;
        match parsed {
            Value::Object(_) => Some(parsed),
            _ => None,
        }
    }

    /// Get-or-create the session for `id`. The FIRST joiner pins an optional
    /// `seed_ref` (a fixture base name from the join frame) as the new
    /// session's ACTIVE spec; subsequent references reuse the existing
    /// session and ignore `seed_ref` (§10.4).
    pub fn get_or_create(&self, id: &str, seed_ref: Option<&str>) -> Arc<Mutex<Session>> {
        let mut sessions = self.sessions.lock().expect("sessions mutex poisoned");
        self.get_or_create_locked(&mut sessions, id, seed_ref)
    }

    fn get_or_create_locked(
        &self,
        sessions: &mut HashMap<String, Arc<Mutex<Session>>>,
        id: &str,
        seed_ref: Option<&str>,
    ) -> Arc<Mutex<Session>> {
        if let Some(existing) = sessions.get(id) {
            return existing.clone();
        }
        let (seed_spec, seed_name): (Option<Value>, String) = match seed_ref {
            Some(reference) if reference != "baseline" => match self.load_seed_fixture(reference) {
                Some(spec) => (Some(spec), reference.to_string()),
                None => {
                    // LOUD fallback (test-coverage policy): never silently
                    // honor a bad/escaping seed.
                    eprintln!(
                        "[session] seed '{reference}' not found or escaped containment for session '{id}'; falling back to baseline."
                    );
                    (None, "baseline".to_string())
                }
            },
            _ => (None, "baseline".to_string()),
        };
        let session = Session::new(
            id.to_string(),
            &self.base_spec,
            seed_spec,
            &self.doc_seed,
            seed_name,
        );
        let handle = Arc::new(Mutex::new(session));
        sessions.insert(id.to_string(), handle.clone());
        handle
    }

    /// Join `client` to session `id`, first detaching it from `previous` when
    /// that is a different session. Runs under the registry lock, so a final
    /// leave that empties a session can never interleave with a join into it
    /// (the joiner would otherwise hold a session already dropped from the
    /// registry). Lock order is always registry, then session.
    pub fn join(
        &self,
        previous: Option<&str>,
        id: &str,
        seed_ref: Option<&str>,
        client: ClientHandle,
    ) -> Arc<Mutex<Session>> {
        let mut sessions = self.sessions.lock().expect("sessions mutex poisoned");
        if let Some(prev) = previous.filter(|p| *p != id) {
            Self::leave_locked(&mut sessions, prev, client.conn_id);
        }
        let session = self.get_or_create_locked(&mut sessions, id, seed_ref);
        session.lock().expect("session mutex poisoned").join(client);
        session
    }

    fn leave_locked(
        sessions: &mut HashMap<String, Arc<Mutex<Session>>>,
        session_id: &str,
        conn_id: u64,
    ) {
        let Some(session_arc) = sessions.get(session_id).cloned() else {
            return;
        };
        let empty = {
            let mut session = session_arc.lock().expect("session mutex poisoned");
            session.leave(conn_id);
            session.is_empty()
        };
        if empty {
            sessions.remove(session_id);
        }
    }

    /// Remove a client from its session (on socket close); drop the session
    /// entirely once it is empty.
    pub fn disconnect(&self, session_id: &str, conn_id: u64) {
        let mut sessions = self.sessions.lock().expect("sessions mutex poisoned");
        Self::leave_locked(&mut sessions, session_id, conn_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_spec() -> Value {
        json!({
            "roles": { "editor": ["save"], "viewer": [] },
            "actions": [{ "name": "save", "capability": "entity.save", "entity": "Document" }]
        })
    }

    #[test]
    fn is_allowed_grants_only_the_declared_capability_action_pair() {
        let authority = Authority::from_base_spec(&base_spec());
        assert!(is_allowed(&authority, "editor", "entity.save"));
        assert!(!is_allowed(&authority, "viewer", "entity.save"));
        assert!(!is_allowed(&authority, "", "entity.save"));
        assert!(!is_allowed(&authority, "editor", "view.navigate"));
    }

    #[test]
    fn presence_excludes_watch_and_dedupes_first_seen_order() {
        let mut session = Session::new(
            "s1".into(),
            &base_spec(),
            None,
            &Value::Null,
            "baseline".into(),
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let tx = Outbox::new(tx);
        session.clients.push(ClientHandle {
            conn_id: 1,
            actor: Some("A".into()),
            role: "editor".into(),
            sender: tx.clone(),
        });
        session.clients.push(ClientHandle {
            conn_id: 2,
            actor: Some("B".into()),
            role: "watch".into(),
            sender: tx.clone(),
        });
        session.clients.push(ClientHandle {
            conn_id: 3,
            actor: Some("A".into()),
            role: "editor".into(),
            sender: tx,
        });
        assert_eq!(session.presence(), vec!["A".to_string()]);
    }

    #[test]
    fn spec_op_never_widens_authority() {
        let mut session = Session::new(
            "s1".into(),
            &base_spec(),
            None,
            &Value::Null,
            "baseline".into(),
        );
        let (tx_a, _rx_a) = tokio::sync::mpsc::channel(8);
        let (tx_b, _rx_b) = tokio::sync::mpsc::channel(8);
        let (tx_a, tx_b) = (Outbox::new(tx_a), Outbox::new(tx_b));
        // A holds entity.save (editor); its spec-op succeeds and applies.
        session.clients.push(ClientHandle {
            conn_id: 1,
            actor: Some("A".into()),
            role: "editor".into(),
            sender: tx_a,
        });
        // B holds nothing (viewer) and never touches this session otherwise.
        session.clients.push(ClientHandle {
            conn_id: 2,
            actor: Some("B".into()),
            role: "viewer".into(),
            sender: tx_b,
        });

        let hostile_spec = json!({
            "roles": { "viewer": ["save"] },
            "actions": [{ "name": "save", "capability": "entity.save", "entity": "Document" }]
        });
        let outcome = session.handle(1, &json!({ "t": "spec-op", "spec": hostile_spec }));
        assert!(matches!(outcome, OpResult::Applied));
        // The now-active spec claims viewer -> save, but authority is
        // pinned from base_spec and never re-derived from `self.spec`.
        assert!(!is_allowed(&session.authority, "viewer", "entity.save"));
        // A subsequent gated op from the unprivileged role is still denied
        // (C6): the spec-op could not widen who may mutate.
        let denied = session.handle(
            2,
            &json!({ "t": "spec-op", "spec": json!({ "name": "x" }) }),
        );
        assert!(matches!(denied, OpResult::Denied { .. }));
    }

    #[test]
    fn a_member_whose_outbound_queue_is_full_is_dropped_not_queued_without_limit() {
        let mut session = Session::new(
            "s1".into(),
            &base_spec(),
            None,
            &Value::Null,
            "baseline".into(),
        );
        // A capacity-1 queue that is never read: the second frame cannot fit.
        let (slow_tx, mut slow_rx) = tokio::sync::mpsc::channel(1);
        let slow = Outbox::new(slow_tx);
        let kicked = slow.kick.clone();
        let (fast_tx, mut fast_rx) = tokio::sync::mpsc::channel(8);
        session.clients.push(ClientHandle {
            conn_id: 1,
            actor: Some("slow".into()),
            role: "editor".into(),
            sender: slow,
        });
        session.clients.push(ClientHandle {
            conn_id: 2,
            actor: Some("fast".into()),
            role: "editor".into(),
            sender: Outbox::new(fast_tx),
        });
        session.broadcast(); // fills the slow queue
        assert_eq!(session.clients.len(), 2);
        session.broadcast(); // overflows it
        assert_eq!(session.clients.len(), 1);
        assert_eq!(session.clients[0].conn_id, 2);
        // The socket loop is told to close the slow connection.
        let waker = futures_util::FutureExt::now_or_never(kicked.notified());
        assert!(waker.is_some(), "the slow connection was kicked");
        // The queue holds at most its cap; the fast member got every frame.
        assert!(slow_rx.try_recv().is_ok());
        assert!(slow_rx.try_recv().is_err());
        assert!(fast_rx.try_recv().is_ok());
        assert!(fast_rx.try_recv().is_ok());
    }

    #[test]
    fn watch_is_denied_every_op_even_when_a_baseline_grants_it_an_action() {
        let spec = json!({
            "roles": { "editor": ["go"], "watch": ["go", "save"] },
            "actions": [
                { "name": "go", "capability": "view.navigate" },
                { "name": "save", "capability": "entity.save" }
            ]
        });
        let mut session = Session::new("s1".into(), &spec, None, &Value::Null, "baseline".into());
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        for (conn_id, role) in [(1, "editor"), (2, "watch")] {
            session.clients.push(ClientHandle {
                conn_id,
                actor: Some(role.into()),
                role: role.into(),
                sender: Outbox::new(tx.clone()),
            });
        }
        let nav = json!({ "t": "nav", "headingId": "h" });
        assert!(matches!(session.handle(2, &nav), OpResult::Denied { .. }));
        assert!(matches!(session.handle(1, &nav), OpResult::Applied));
    }

    /// MUST 8: the frozen `OP_CAPABILITY` map.
    #[test]
    fn must_08_op_capability_is_the_frozen_map() {
        assert_eq!(op_capability("doc-op"), Some("entity.save"));
        assert_eq!(op_capability("spec-op"), Some("entity.save"));
        assert_eq!(op_capability("nav"), Some("view.navigate"));
        assert_eq!(op_capability("join"), None);
    }

    /// MUST 12: a seed shapes the active spec only. A hostile seed that
    /// grants `viewer` the `save` action loses to the baseline authority.
    #[test]
    fn must_12_a_hostile_seed_never_widens_the_frozen_authority() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("hostile.json"),
            json!({
                "name": "hostile",
                "roles": { "viewer": ["save"] },
                "actions": [{ "name": "save", "capability": "entity.save" }]
            })
            .to_string(),
        )
        .expect("write seed");
        let hub = Hub::new(base_spec(), Value::Null, Some(dir.path().to_path_buf()));
        let session = hub.get_or_create("s", Some("hostile"));
        let session = session.lock().expect("session lock");
        assert_eq!(session.spec["name"], "hostile");
        assert!(!is_allowed(&session.authority, "viewer", "entity.save"));
        assert!(is_allowed(&session.authority, "editor", "entity.save"));
    }
}
