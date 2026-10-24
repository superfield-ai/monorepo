//! What a run can see and touch (`docs/technical/ci-docker-proxy.md`,
//! "Label stamping and ownership").
//!
//! Two layers, each enough on its own:
//!
//! - **Lists** carry the job's `filters` plus `label=forge.ci.run=<run>`.
//!   Docker ANDs label filters, so the daemon returns only this run's
//!   objects. The response is then filtered again by the label.
//! - **By reference** (inspect, kill, stop, remove, ...), the proxy resolves
//!   the reference itself, checks the run label on what it found, and
//!   answers a foreign object exactly as a missing one. It then acts on the
//!   full id it resolved, never on the job's reference.

use super::engine::{encode, Engine, Response};
use super::{RunScope, LABEL_RUN};
use serde_json::{Map, Value};

/// The kinds of object a run owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Container,
    Volume,
    Network,
}

impl Kind {
    fn collection(self) -> &'static str {
        match self {
            Kind::Container => "containers",
            Kind::Volume => "volumes",
            Kind::Network => "networks",
        }
    }
    fn noun(self) -> &'static str {
        match self {
            Kind::Container => "container",
            Kind::Volume => "volume",
            Kind::Network => "network",
        }
    }
}

/// A reference the run may not see. Rendered as docker's own 404.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotFound {
    pub kind: Kind,
    pub reference: String,
}

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "No such {}: {}", self.kind.noun(), self.reference)
    }
}

/// The job's `filters` query value (URL-decoded JSON) with this run's label
/// added. Accepts the current form (`{"label": ["a=b"]}`) and the legacy one
/// (`{"label": {"a=b": true}}`). An unparseable value is refused.
pub fn scoped_filters(filters: Option<&str>, run_id: &str) -> Result<String, String> {
    let mut map: Map<String, Value> = match filters {
        None | Some("") => Map::new(),
        Some(text) => serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .ok_or_else(|| format!("filters '{text}' is not a JSON object"))?,
    };
    let mut normal = Map::new();
    for (key, value) in map.iter_mut() {
        let list: Vec<Value> = match value {
            Value::Array(a) => a.clone(),
            Value::Object(o) => o
                .iter()
                .filter(|(_, on)| on.as_bool() == Some(true))
                .map(|(k, _)| Value::String(k.clone()))
                .collect(),
            _ => return Err(format!("filter '{key}' is neither a list nor a map")),
        };
        if list.iter().any(|v| !v.is_string()) {
            return Err(format!("filter '{key}' holds a non-string value"));
        }
        normal.insert(key.clone(), Value::Array(list));
    }
    let labels = normal
        .entry("label")
        .or_insert_with(|| Value::Array(Vec::new()));
    labels
        .as_array_mut()
        .expect("normalized to a list")
        .push(Value::String(format!("{LABEL_RUN}={run_id}")));
    Ok(Value::Object(normal).to_string())
}

fn labels_of(kind: Kind, item: &Value) -> Option<&Map<String, Value>> {
    let labels = match kind {
        Kind::Container => item
            .get("Labels")
            .or_else(|| item.pointer("/Config/Labels")),
        Kind::Volume | Kind::Network => item.get("Labels"),
    };
    labels.and_then(Value::as_object)
}

/// True when `item` (a list entry or an inspect body) carries this run.
pub fn is_owned(kind: Kind, item: &Value, run_id: &str) -> bool {
    labels_of(kind, item)
        .and_then(|l| l.get(LABEL_RUN))
        .and_then(Value::as_str)
        == Some(run_id)
}

/// Drop every entry of a list response that lacks this run's label.
pub fn filter_list_response(kind: Kind, body: Value, run_id: &str) -> Value {
    let keep = |v: &Value| is_owned(kind, v, run_id);
    match (kind, body) {
        (Kind::Volume, Value::Object(mut o)) => {
            if let Some(Value::Array(list)) = o.get_mut("Volumes") {
                list.retain(keep);
            }
            Value::Object(o)
        }
        (_, Value::Array(mut list)) => {
            list.retain(keep);
            Value::Array(list)
        }
        (_, other) => other,
    }
}

/// A reference the job wrote: a name or id, never a path.
fn plain_reference(reference: &str) -> bool {
    !reference.is_empty()
        && reference.len() <= 256
        && reference
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// Resolve `reference` and return its full id (a volume's name) when this
/// run owns it. Anything else, a daemon error included, is [`NotFound`].
pub fn resolve_owned(
    engine: &Engine,
    kind: Kind,
    reference: &str,
    scope: &RunScope,
) -> Result<String, NotFound> {
    let not_found = || NotFound {
        kind,
        reference: reference.to_string(),
    };
    if !plain_reference(reference) {
        return Err(not_found());
    }
    let path = format!("/{}/{}", kind.collection(), encode(reference));
    let path = if kind == Kind::Container {
        format!("{path}/json")
    } else {
        path
    };
    let found = engine
        .request("GET", &path, None)
        .ok()
        .filter(|r| r.status == 200)
        .and_then(|r| r.json().ok())
        .ok_or_else(not_found)?;
    if !is_owned(kind, &found, &scope.run_id) {
        return Err(not_found());
    }
    let id_key = if kind == Kind::Volume { "Name" } else { "Id" };
    found
        .get(id_key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(not_found)
}

/// A scoped list: `GET /<kind>?filters=...` with the run label added and the
/// response filtered again.
pub fn list(
    engine: &Engine,
    kind: Kind,
    scope: &RunScope,
    filters: Option<&str>,
    all: bool,
) -> Result<Value, String> {
    let filters = scoped_filters(filters, &scope.run_id)?;
    let mut path = format!("/{}", kind.collection());
    if kind == Kind::Container {
        path.push_str("/json");
    }
    path.push_str(&format!("?filters={}", encode(&filters)));
    if all && kind == Kind::Container {
        path.push_str("&all=1");
    }
    let r = engine.request("GET", &path, None)?;
    if r.status != 200 {
        return Err(format!("docker list failed ({}): {}", r.status, lossy(&r)));
    }
    Ok(filter_list_response(kind, r.json()?, &scope.run_id))
}

/// Inspect an owned object, by the full id resolved.
pub fn inspect(
    engine: &Engine,
    kind: Kind,
    reference: &str,
    scope: &RunScope,
) -> Result<Value, NotFound> {
    let id = resolve_owned(engine, kind, reference, scope)?;
    let suffix = if kind == Kind::Container { "/json" } else { "" };
    engine
        .request(
            "GET",
            &format!("/{}/{}{suffix}", kind.collection(), encode(&id)),
            None,
        )
        .ok()
        .filter(|r| r.status == 200)
        .and_then(|r| r.json().ok())
        .ok_or(NotFound {
            kind,
            reference: reference.to_string(),
        })
}

/// An action on an owned object: `POST /containers/<id>/kill`, `DELETE
/// /containers/<id>?force=1&v=1`, and the like. `action` is the path after
/// the id (`/kill`, `` for a delete), `query` already encoded.
pub fn act(
    engine: &Engine,
    method: &str,
    kind: Kind,
    reference: &str,
    action: &str,
    query: &str,
    scope: &RunScope,
) -> Result<Response, ActError> {
    let id = resolve_owned(engine, kind, reference, scope).map_err(ActError::NotFound)?;
    let mut path = format!("/{}/{}{action}", kind.collection(), encode(&id));
    if !query.is_empty() {
        path.push('?');
        path.push_str(query);
    }
    engine
        .request(method, &path, None)
        .map_err(ActError::Engine)
}

/// Why [`act`] did nothing.
#[derive(Debug)]
pub enum ActError {
    NotFound(NotFound),
    Engine(String),
}

fn lossy(r: &Response) -> String {
    String::from_utf8_lossy(&r.body).trim().to_string()
}
