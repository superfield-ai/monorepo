//! vamp — the publication checks a Chord surface must pass before Studio
//! publishes it (`docs/protocol.md` §10, C8; strategy milestone M8: only a
//! checked surface reaches a customer).
//!
//! [`run_checks`] runs every check on one surface and returns a
//! [`VampReport`]. Every check always runs, so a report names every failure,
//! not just the first:
//!
//! - `schema-valid` — the spec passes [`validate_spec`] with no `schema` or
//!   `version-skew` diagnostic. The validator folds an unknown component or
//!   capability into `schema` too, as the reference gate does.
//! - `bindings-resolved` — every surface node's `bind` path starts at a
//!   declared entity or at `session` (`docs/protocol.md` §3.3, C4).
//! - `vocabulary-known` — every component is in `chord/schema.json`, every
//!   declared action's capability is in `chord/capabilities.json`, and every
//!   node `action`, `props.rowAction`, and view `rowAction` names a declared
//!   action or the reserved nav intent `open` (C3).
//! - `console-clean` — no actor receives an `error` frame while the journeys
//!   below run. This crate has no renderer, so the console here is the
//!   session's diagnostic stream (chord/frames.md §5), not a browser console.
//! - `journey-cross-actor` — over the server's own frame routing, an author
//!   publishes the surface with a `spec-op`, a second actor receives it in a
//!   `state` frame, and a `nav` from the second actor reaches the author.
//! - `journey-unprivileged-denied` — an actor whose role lacks `entity.save`
//!   sends a `spec-op`, receives `denied`, and the surface stays unchanged
//!   (C6).
//!
//! [`publish`] runs the checks and writes the surface as a version-of-record
//! fixture (C15) only when every check passes. A failing check returns
//! [`PublishError::Blocked`] and writes nothing.
//!
//! Accessibility and capability-intent checks are not here yet. They need a
//! renderer, which is Wham's.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::path_contain::contained_path;
use crate::pin::verify_contract_pin;
use crate::server::{route_text, AppState, BuildOpts, Joined};
use crate::ticket::{mint_join_ticket, unix_now, JoinTicketKey};
use crate::{capability_registry, component_registry, validate_spec, DiagnosticKind};

/// Nav intents that are valid action references without a declared action
/// (the reference registry's `NAV_INTENTS`; the baseline `docList` uses
/// `rowAction: "open"`).
const NAV_INTENTS: [&str; 1] = ["open"];

/// The role the unprivileged-denial journey joins with. No baseline grants
/// it anything, so the frozen authority gate must deny its `spec-op`.
const UNPRIVILEGED_ROLE: &str = "vamp-unprivileged";

/// The pinned `chord/` contract the checks grade against.
pub struct Contract {
    pub chord_dir: PathBuf,
    pub schema_json: Value,
    pub capabilities_json: Value,
    known_components: BTreeSet<String>,
    // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) ADD: field `schema_validator: jsonschema::Validator`
    // (or the chosen crate's type), compiled once in Contract::load and passed as &self.schema_validator in run_checks.
    known_capabilities: BTreeSet<String>,
}

impl Contract {
    /// Load `chord_dir` after checking it against its `runtimeVersion` 1
    /// pin. A drifted contract is refused, so no check grades against it.
    pub fn load(chord_dir: &Path) -> Result<Self, String> {
        verify_contract_pin(chord_dir).map_err(|err| format!("chord/ pin check failed: {err}"))?;
        let schema_json = read_json(&chord_dir.join("schema.json"))?;
        let capabilities_json = read_json(&chord_dir.join("capabilities.json"))?;
        Ok(Contract {
            chord_dir: chord_dir.to_path_buf(),
            // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) ADD: compile `schema_validator` from schema_json
            // here and return Err when the schema does not compile.
            known_components: component_registry(&schema_json),
            known_capabilities: capability_registry(&capabilities_json),
            schema_json,
            capabilities_json,
        })
    }
}

/// Read and parse one JSON file, naming the path on failure.
pub fn read_json(path: &Path) -> Result<Value, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    serde_json::from_str(&raw).map_err(|err| format!("failed to parse {}: {err}", path.display()))
}

/// One surface to check. `base_spec` is the project's baseline: it fixes
/// who may mutate the session (frames.md §10.2). `author_role` is the role
/// the author joins with to publish the surface.
pub struct Surface<'a> {
    pub spec: &'a Value,
    pub base_spec: &'a Value,
    pub doc_seed: &'a Value,
    pub author_role: &'a str,
}

/// The outcome of one check. `detail` names each failure, or what passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub pass: bool,
    pub detail: Vec<String>,
}

impl Check {
    fn from_failures(id: &'static str, failures: Vec<String>, ok: &str) -> Self {
        if failures.is_empty() {
            Check {
                id,
                pass: true,
                detail: vec![ok.to_string()],
            }
        } else {
            Check {
                id,
                pass: false,
                detail: failures,
            }
        }
    }
}

/// Every check's outcome for one surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VampReport {
    pub pass: bool,
    pub checks: Vec<Check>,
}

impl VampReport {
    pub fn check(&self, id: &str) -> Option<&Check> {
        self.checks.iter().find(|c| c.id == id)
    }

    pub fn failed_ids(&self) -> Vec<&'static str> {
        self.checks
            .iter()
            .filter(|c| !c.pass)
            .map(|c| c.id)
            .collect()
    }
}

/// Run every publication check on `surface`.
pub fn run_checks(contract: &Contract, surface: &Surface) -> VampReport {
    let spec = surface.spec;
    // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: the `schema-valid` check rests on this call; pass the
    // compiled chord/schema.json validator (from Contract) once validate_spec takes it, so a banned key fails here (SUITE-5).
    let observed = validate_spec(
        spec,
        &contract.known_components,
        &contract.known_capabilities,
    );

    let mut schema_failures = Vec::new();
    for kind in [DiagnosticKind::Schema, DiagnosticKind::VersionSkew] {
        if observed.diagnostic_kinds.contains(&kind) {
            schema_failures.push(format!("validator reports {}", kind_name(kind)));
        }
    }

    let nodes = surface_nodes(spec);
    let bind_roots = bind_roots(spec);
    let mut binding_failures = Vec::new();
    for (path, node) in &nodes {
        if let Some(Value::String(bind)) = node.get("bind") {
            let root = bind.split('.').next().unwrap_or("");
            if !bind_roots.contains(root) {
                binding_failures.push(format!("{path}.bind \"{bind}\" has no source \"{root}\""));
            }
        }
    }

    let vocabulary_failures =
        vocabulary_failures(contract, spec, &nodes, &observed.diagnostic_kinds);
    let journey = run_journeys(contract, surface);

    let checks = vec![
        Check::from_failures(
            "schema-valid",
            schema_failures,
            "spec passes the chord/ validator",
        ),
        Check::from_failures("bindings-resolved", binding_failures, "every bind resolves"),
        Check::from_failures(
            "vocabulary-known",
            vocabulary_failures,
            "every component, capability, and action reference is known",
        ),
        Check::from_failures(
            "console-clean",
            journey.console,
            "no actor received an error frame",
        ),
        Check::from_failures(
            "journey-cross-actor",
            journey.cross_actor,
            "the author published, a second actor received it, and its nav reached the author",
        ),
        Check::from_failures(
            "journey-unprivileged-denied",
            journey.unprivileged,
            "an unprivileged spec-op was denied and the surface stayed",
        ),
    ];
    VampReport {
        pass: checks.iter().all(|c| c.pass),
        checks,
    }
}

fn kind_name(kind: DiagnosticKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

/// Every node of `surfaces.desktop` and `surfaces.mobile`, with its path.
fn surface_nodes(spec: &Value) -> Vec<(String, &Value)> {
    fn walk<'a>(node: &'a Value, path: String, out: &mut Vec<(String, &'a Value)>) {
        if !node.is_object() {
            return;
        }
        out.push((path.clone(), node));
        if let Some(Value::Array(children)) = node.get("children") {
            for (i, child) in children.iter().enumerate() {
                walk(child, format!("{path}.children[{i}]"), out);
            }
        }
    }
    let mut out = Vec::new();
    for key in ["desktop", "mobile"] {
        if let Some(node) = spec.pointer(&format!("/surfaces/{key}")) {
            walk(node, format!("surfaces.{key}"), &mut out);
        }
    }
    out
}

/// The sources a `bind` path may start at: every declared entity, plus
/// `session`.
fn bind_roots(spec: &Value) -> BTreeSet<String> {
    let mut roots: BTreeSet<String> = spec
        .get("entities")
        .and_then(Value::as_array)
        .map(|entities| {
            entities
                .iter()
                .filter_map(|e| e.get("name").and_then(Value::as_str).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    roots.insert("session".to_string());
    roots
}

fn vocabulary_failures(
    contract: &Contract,
    spec: &Value,
    nodes: &[(String, &Value)],
    kinds: &BTreeSet<DiagnosticKind>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for (path, node) in nodes {
        if let Some(Value::String(component)) = node.get("component") {
            if !contract.known_components.contains(component) {
                failures.push(format!("{path}: unknown component \"{component}\""));
            }
        }
    }

    let mut action_names: BTreeSet<String> = NAV_INTENTS.iter().map(|s| s.to_string()).collect();
    if let Some(Value::Array(actions)) = spec.get("actions") {
        for action in actions {
            let name = action.get("name").and_then(Value::as_str).unwrap_or("");
            if !name.is_empty() {
                action_names.insert(name.to_string());
            }
            if let Some(Value::String(capability)) = action.get("capability") {
                if !contract.known_capabilities.contains(capability) {
                    failures.push(format!(
                        "action \"{name}\": unknown capability \"{capability}\""
                    ));
                }
            }
        }
    }

    let mut check_ref = |path: String, reference: Option<&Value>| {
        if let Some(Value::String(r)) = reference {
            if !action_names.contains(r) {
                failures.push(format!("{path}: \"{r}\" is not a declared action"));
            }
        }
    };
    for (path, node) in nodes {
        check_ref(format!("{path}.action"), node.get("action"));
        check_ref(
            format!("{path}.props.rowAction"),
            node.pointer("/props/rowAction"),
        );
    }
    if let Some(Value::Object(views)) = spec.get("views") {
        for (name, view) in views {
            check_ref(format!("views.{name}.rowAction"), view.get("rowAction"));
        }
    }

    // The validator's own verdict stays authoritative: a kind it reports is a
    // failure even if the walk above found nothing.
    for kind in [
        DiagnosticKind::UnknownComponent,
        DiagnosticKind::UnknownCapability,
    ] {
        if kinds.contains(&kind) && failures.is_empty() {
            failures.push(format!("validator reports {}", kind_name(kind)));
        }
    }
    failures
}

/// One in-process actor on the server's own frame routing. It holds the
/// connection-bound join state a `/ws` socket would hold, and records every
/// frame the session sends it.
struct Actor {
    conn_id: u64,
    name: &'static str,
    tx: UnboundedSender<String>,
    rx: UnboundedReceiver<String>,
    joined: Option<Joined>,
    frames: Vec<Value>,
}

impl Actor {
    fn new(state: &Arc<AppState>, name: &'static str) -> Self {
        // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: use the bounded `mpsc::channel(..)` (and the
        // Sender/Receiver types on Actor and in the `use` line) once route_text takes a bounded sender.
        let (tx, rx) = unbounded_channel();
        Actor {
            conn_id: state.hub.next_conn_id(),
            name,
            tx,
            rx,
            joined: None,
            frames: Vec::new(),
        }
    }

    fn send(&mut self, state: &Arc<AppState>, frame: Value) {
        route_text(
            state,
            self.conn_id,
            &self.tx,
            &mut self.joined,
            &frame.to_string(),
        );
    }

    fn drain(&mut self) {
        while let Ok(text) = self.rx.try_recv() {
            let frame = serde_json::from_str(&text)
                .unwrap_or_else(|_| json!({ "t": "unparsed", "raw": text }));
            self.frames.push(frame);
        }
    }

    fn last_state(&self) -> Option<&Value> {
        self.frames.iter().rev().find(|f| f["t"] == "state")
    }

    fn frames_since(&self, mark: usize, t: &str) -> Vec<&Value> {
        self.frames[mark..].iter().filter(|f| f["t"] == t).collect()
    }
}

struct JourneyFailures {
    console: Vec<String>,
    cross_actor: Vec<String>,
    unprivileged: Vec<String>,
}

/// Drive the surface through a fresh session with three actors: the author,
/// an observer, and an unprivileged actor.
fn run_journeys(contract: &Contract, surface: &Surface) -> JourneyFailures {
    // A join binds only the role its ticket carries (frames.md §4.1.1). This
    // state is never served on a socket, so a fixed in-process key mints the
    // journey actors' tickets.
    let key = JoinTicketKey::new(b"vamp-in-process-journey-ticket-key").expect("a 32-byte key");
    let state = Arc::new(AppState::new(BuildOpts {
        join_ticket_key: Some(key.clone()),
        base_spec: surface.base_spec.clone(),
        doc_seed: surface.doc_seed.clone(),
        fixtures_dir: None,
        chord_dir: contract.chord_dir.clone(),
        schema_json: contract.schema_json.clone(),
        capabilities_json: contract.capabilities_json.clone(),
    }));
    let session = "vamp";
    let mut author = Actor::new(&state, "vamp-author");
    let mut observer = Actor::new(&state, "vamp-observer");
    let mut intruder = Actor::new(&state, "vamp-intruder");
    let drain_all = |actors: &mut [&mut Actor]| actors.iter_mut().for_each(|a| a.drain());

    for (actor, role) in [
        (&mut author, surface.author_role),
        (&mut observer, "vamp-observer"),
        (&mut intruder, UNPRIVILEGED_ROLE),
    ] {
        let name = actor.name;
        let ticket = mint_join_ticket(&key, session, name, role, unix_now() + 300);
        actor.send(
            &state,
            json!({ "t": "join", "session": session, "actor": name, "role": role, "ticket": ticket }),
        );
    }
    drain_all(&mut [&mut author, &mut observer, &mut intruder]);

    let mut cross_actor = Vec::new();

    // The author publishes the surface.
    let mark = author.frames.len();
    author.send(
        &state,
        json!({ "t": "spec-op", "session": session, "spec": surface.spec }),
    );
    drain_all(&mut [&mut author, &mut observer, &mut intruder]);
    for denied in author.frames_since(mark, "denied") {
        cross_actor.push(format!(
            "the author's spec-op was denied: {}",
            denied["reason"].as_str().unwrap_or("")
        ));
    }
    if author.last_state().map(|s| &s["spec"]) != Some(surface.spec) {
        cross_actor.push("the author's state does not hold the surface".to_string());
    }

    // A second actor receives it.
    match observer.last_state() {
        Some(s) if &s["spec"] == surface.spec => {
            let presence = s["presence"].as_array().cloned().unwrap_or_default();
            for name in [author.name, observer.name] {
                if !presence.iter().any(|p| p == name) {
                    cross_actor.push(format!("the observer's presence lacks {name}"));
                }
            }
        }
        _ => cross_actor.push("the observer never received the surface".to_string()),
    }

    // SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: the observer joins with role "vamp-observer",
    // which no baseline grants `view.navigate`, so once nav is gated this step is denied and run_checks fails the
    // cross-actor check for every surface (also melt/examples/web-reference/tests/web_reference.rs and
    // platform/tests/stage5_surface.rs, which call run_checks/Contract); give the observer a role that holds
    // view.navigate in the baseline, or have the journey assert the denial.
    // The second actor's nav reaches the author.
    observer.send(
        &state,
        json!({ "t": "nav", "session": session, "headingId": "vamp-probe" }),
    );
    drain_all(&mut [&mut author, &mut observer, &mut intruder]);
    if author.last_state().map(|s| &s["nav"]["headingId"]) != Some(&json!("vamp-probe")) {
        cross_actor.push("the observer's nav did not reach the author".to_string());
    }

    // An unprivileged actor cannot replace the surface.
    let mut unprivileged = Vec::new();
    let mark = intruder.frames.len();
    let hijack =
        json!({ "name": "vamp-hijack", "runtimeVersion": "1", "entities": [], "surfaces": {} });
    intruder.send(
        &state,
        json!({ "t": "spec-op", "session": session, "spec": hijack }),
    );
    drain_all(&mut [&mut author, &mut observer, &mut intruder]);
    if !intruder
        .frames_since(mark, "denied")
        .iter()
        .any(|f| f["op"] == "spec-op")
    {
        unprivileged.push(format!(
            "role '{UNPRIVILEGED_ROLE}' was not denied a spec-op"
        ));
    }
    if author.last_state().map(|s| &s["spec"]) == Some(&hijack) {
        unprivileged.push("an unprivileged spec-op replaced the surface".to_string());
    }

    let mut console = Vec::new();
    for actor in [&author, &observer, &intruder] {
        for frame in actor.frames.iter().filter(|f| f["t"] == "error") {
            console.push(format!(
                "{} received error: {}",
                actor.name,
                frame["reason"].as_str().unwrap_or("")
            ));
        }
    }

    JourneyFailures {
        console,
        cross_actor,
        unprivileged,
    }
}

/// Why [`publish`] wrote nothing.
#[derive(Debug)]
pub enum PublishError {
    /// At least one check failed. The report names each failure.
    Blocked(VampReport),
    /// The fixture name is not a plain name, or it resolves outside the
    /// fixtures directory.
    BadName(String),
    Io(String),
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublishError::Blocked(report) => write!(
                f,
                "publication blocked by failing checks: {}",
                report.failed_ids().join(", ")
            ),
            PublishError::BadName(name) => write!(f, "refusing fixture name \"{name}\""),
            PublishError::Io(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for PublishError {}

/// Run every check on `surface`, then write it to
/// `<fixtures_dir>/<name>.json` only if every check passed. Returns the
/// written path and the report.
pub fn publish(
    contract: &Contract,
    surface: &Surface,
    fixtures_dir: &Path,
    name: &str,
) -> Result<(PathBuf, VampReport), PublishError> {
    let valid_name = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid_name {
        return Err(PublishError::BadName(name.to_string()));
    }

    let report = run_checks(contract, surface);
    if !report.pass {
        return Err(PublishError::Blocked(report));
    }

    std::fs::create_dir_all(fixtures_dir).map_err(|err| {
        PublishError::Io(format!(
            "failed to create {}: {err}",
            fixtures_dir.display()
        ))
    })?;
    let target = contained_path(fixtures_dir, &format!("{name}.json"))
        .ok_or_else(|| PublishError::BadName(name.to_string()))?;
    let body =
        serde_json::to_string_pretty(surface.spec).expect("a JSON value always serializes") + "\n";
    std::fs::write(&target, body)
        .map_err(|err| PublishError::Io(format!("failed to write {}: {err}", target.display())))?;
    Ok((target, report))
}
