//! Draws a read-only board from a Chord spec an agent wrote: spec, pinned validator, role scope, wire nodes.
//!
//! A board is one view a person follows along on. It is built from eight of Chord's components and nothing else, it
//! holds no action and no capability, and it binds only to entities its host names and to the entries an agent posts
//! ([`BOARD_ENTRY`]). [`ReadOnlyBoard::new`] refuses everything else by rule and JSON path, so the host can tell an
//! agent what to fix. [`crate::html::render_html`] turns the result into script-free HTML.

use std::fmt;

use serde_json::Value;

use super::{printable, EntityModel, FieldModel, MAX_CELL};
use crate::service::{UiService, UiServiceError};
use crate::surface::SurfaceClass;
use crate::wire::{Column, Entry, ListItem, Node, Row, StatusTone, Tone, WireMessage};

// Plan: platform-forge-agent-pages (forge prototype plan, owner decision 22, 23 December 2026; §5 Melt "Generated
//       surfaces that can draw the forge's read-only pages")
// Intent: an agent extends what a person reads with a bounded set of components, and no control, script or markup can
//         appear.
// Approach: the board is a Chord `runtimeVersion` 1 domain spec that the pinned validator accepts. On top of the
//           contract this type allows eight components, one role with no action, a tree two levels deep, and a closed
//           list of props for each component. Each component maps to one wire node the HTML renderer already draws.
//           No wire node of a board is a form, a file input, a button or a tab row.
// Status: implemented, compile only, untested. Platform's forge draws it at `/projects/<id>/board`. It ran on the
//         development host's demo, no test.
/// The components a board may hold. The first is the root, exactly once.
pub const BOARD_COMPONENTS: [&str; 8] = [
    "stack",
    "heading",
    "text",
    "badge",
    "key-value",
    "list",
    "timeline",
    "data-table",
];

/// The one role of a board. It holds no action.
pub const BOARD_ROLE: &str = "reader";

/// The rows an agent posts for a board. The host sets `id`, `at` and `actor`.
pub const BOARD_ENTRY: EntityModel = EntityModel {
    name: "BoardEntry",
    read_operation: "pages.entries",
    fields: &[
        FieldModel {
            name: "id",
            label: "id",
        },
        FieldModel {
            name: "at",
            label: "at",
        },
        FieldModel {
            name: "actor",
            label: "by",
        },
        FieldModel {
            name: "topic",
            label: "topic",
        },
        FieldModel {
            name: "title",
            label: "title",
        },
        FieldModel {
            name: "detail",
            label: "detail",
        },
        FieldModel {
            name: "state",
            label: "state",
        },
    ],
};

/// The most nodes under the root.
pub const MAX_BOARD_NODES: usize = 40;
/// The most headings. The first is the board's title.
pub const MAX_BOARD_HEADINGS: usize = 12;
/// The most rows one table, list, key-value block or timeline draws.
pub const MAX_BOARD_ROWS: usize = 50;
/// The most columns of one table.
pub const MAX_BOARD_COLUMNS: usize = 8;
/// The longest heading, note and topic, in characters.
pub const MAX_HEADING: usize = 80;
pub const MAX_TEXT: usize = 500;
pub const MAX_TOPIC: usize = 40;

/// Why a board was refused: the rule, where in the spec, what was found and what is allowed there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardRefusal {
    pub rule: &'static str,
    /// A JSON pointer into the spec.
    pub path: String,
    pub got: String,
    pub allowed: Vec<String>,
}

impl BoardRefusal {
    fn new(rule: &'static str, path: impl Into<String>, got: impl fmt::Display) -> Self {
        BoardRefusal {
            rule,
            path: path.into(),
            got: got.to_string(),
            allowed: Vec::new(),
        }
    }

    fn allowing<S: AsRef<str>>(mut self, allowed: impl IntoIterator<Item = S>) -> Self {
        self.allowed = allowed
            .into_iter()
            .map(|s| s.as_ref().to_string())
            .collect();
        self
    }
}

impl fmt::Display for BoardRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}: {}", self.rule, self.path, self.got)
    }
}

impl std::error::Error for BoardRefusal {}

/// One entry an agent posted, newest first in every list of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardEntryRow {
    /// The host's id of the entry. Never the agent's text.
    pub id: String,
    pub at: String,
    pub actor: String,
    pub topic: String,
    pub title: String,
    pub detail: String,
    pub state: StatusTone,
}

/// The rows of one host entity, with the fields its cells are in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardTable {
    pub entity: &'static str,
    /// The field of each cell, in order.
    pub fields: Vec<&'static str>,
    /// The rows, or why the read gave none.
    pub rows: Result<Vec<Row>, String>,
}

/// What a board is drawn from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardContent {
    /// The entries, newest first, or why they could not be read.
    pub entries: Result<Vec<BoardEntryRow>, String>,
    /// One element for each host entity that was read. An entity with none prints as not read.
    pub tables: Vec<BoardTable>,
}

/// One node under the root, as `new` accepted it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Heading(String),
    Text(String),
    Badge(String),
    KeyValue(String),
    List(String),
    Timeline(String),
    Table {
        entity: String,
        columns: Vec<String>,
    },
}

/// A board with its accepted spec. Making one proves it holds no action and only the eight components.
pub struct ReadOnlyBoard {
    service: UiService,
    entities: Vec<EntityModel>,
}

fn tone_name(t: StatusTone) -> &'static str {
    match t {
        StatusTone::Neutral => "neutral",
        StatusTone::Info => "info",
        StatusTone::Success => "success",
        StatusTone::Warning => "warning",
        StatusTone::Error => "error",
    }
}

/// Whether `topic` is 1 to 40 of `a` to `z`, digits and `-`.
pub fn valid_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic.len() <= MAX_TOPIC
        && topic
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn text_prop(node: &Value, path: &str, max: usize) -> Result<String, BoardRefusal> {
    let at = format!("{path}/props/text");
    let text = node
        .pointer("/props/text")
        .and_then(Value::as_str)
        .ok_or_else(|| BoardRefusal::new("prop_required", &at, "no text").allowing(["text"]))?;
    let count = text.chars().count();
    if count == 0 || count > max {
        return Err(BoardRefusal::new("text_length", &at, count)
            .allowing([format!("1 to {max} characters")]));
    }
    if printable(text, usize::MAX) != text || text.trim() != text {
        return Err(BoardRefusal::new(
            "text_hidden_character",
            &at,
            "a control, direction or edge space character",
        )
        .allowing(["plain text"]));
    }
    Ok(text.to_string())
}

fn only_props(node: &Value, path: &str, allowed: &[&str]) -> Result<(), BoardRefusal> {
    let Some(props) = node.get("props") else {
        return Ok(());
    };
    let Some(props) = props.as_object() else {
        return Err(BoardRefusal::new(
            "prop_not_allowed",
            format!("{path}/props"),
            "not an object",
        ));
    };
    match props.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(key) => Err(
            BoardRefusal::new("prop_not_allowed", format!("{path}/props/{key}"), key)
                .allowing(allowed),
        ),
        None => Ok(()),
    }
}

fn no_bind(node: &Value, path: &str) -> Result<(), BoardRefusal> {
    match node.get("bind") {
        Some(b) => Err(BoardRefusal::new(
            "bind_not_allowed",
            format!("{path}/bind"),
            b,
        )),
        None => Ok(()),
    }
}

/// The shape the Chord `runtimeVersion` 1 contract gives a board, in words. A contract refusal carries it, because the
/// pinned validator names a kind of mistake and not its place.
pub const CONTRACT_SHAPE: [&str; 5] = [
    "top level: name (text), runtimeVersion \"1\", entities, surfaces, roles, and no other key",
    "entities: a list of {\"name\": \"Ticket\", \"fields\": [{\"name\": \"id\", \"type\": \"text\"}]} with one field or more",
    "surfaces: {\"desktop\": node}, and a node is {\"component\", \"props\", \"bind\", \"children\"} with no other key",
    "props: an object whose values are text, numbers, true or false, or a list of those",
    "bind: the name of one declared entity, such as BoardEntry",
];

impl ReadOnlyBoard {
    /// Accept `spec` as a board over `entities`, the host's entities a table may bind to. [`BOARD_ENTRY`] is always
    /// one more.
    pub fn new(spec: &Value, entities: &[EntityModel]) -> Result<Self, BoardRefusal> {
        // The contract's validator answers with a kind and no place. The two mistakes an author makes most are named
        // here first, with their place, so that the refusal can be acted on. The validator still runs on every spec.
        if let Some(found) = spec.get("entities") {
            let listed = found.as_array().is_some_and(|list| {
                list.iter().all(|e| {
                    e.get("name").is_some_and(Value::is_string)
                        && e.get("fields").is_some_and(Value::is_array)
                })
            });
            if !listed {
                let got = if found.is_array() {
                    "an item without name or without a fields list"
                } else {
                    "not a list"
                };
                return Err(BoardRefusal::new("entities_shape", "/entities", got)
                    .allowing([CONTRACT_SHAPE[1]]));
            }
        }
        let nodes = spec
            .pointer("/surfaces/desktop/children")
            .and_then(Value::as_array);
        for (i, node) in nodes.into_iter().flatten().enumerate() {
            let name = node.get("component").and_then(Value::as_str).unwrap_or("");
            if !BOARD_COMPONENTS.contains(&name) {
                return Err(BoardRefusal::new(
                    "component_not_allowed",
                    format!("/surfaces/desktop/children/{i}/component"),
                    name,
                )
                .allowing(BOARD_COMPONENTS));
            }
        }
        let service = UiService::new(spec.clone()).map_err(|e| match e {
            UiServiceError::Pin(pin) => BoardRefusal::new("chord_pin_unverified", "", pin),
            UiServiceError::InvalidSpec(seen) => {
                BoardRefusal::new("chord_contract", "", format!("{:?}", seen.diagnostic_kinds))
                    .allowing(CONTRACT_SHAPE)
            }
            other => BoardRefusal::new("chord_contract", "", other),
        })?;
        let mut all: Vec<EntityModel> = entities.to_vec();
        all.push(BOARD_ENTRY);
        let board = ReadOnlyBoard {
            service,
            entities: all,
        };
        board.parts(spec)?;
        Ok(board)
    }

    fn entity(&self, name: &str) -> Option<&EntityModel> {
        self.entities.iter().find(|e| e.name == name)
    }

    /// Every rule a board keeps on top of the contract, and the nodes under its root.
    fn parts(&self, spec: &Value) -> Result<Vec<Part>, BoardRefusal> {
        // Read-only: no action, no capability, no session, no view, one role that holds nothing.
        if spec
            .get("actions")
            .is_some_and(|a| a.as_array().is_none_or(|a| !a.is_empty()))
        {
            return Err(
                BoardRefusal::new("read_only", "/actions", "a board declares no action")
                    .allowing(["[]"]),
            );
        }
        for key in ["session", "views"] {
            if spec.get(key).is_some() {
                return Err(BoardRefusal::new(
                    "read_only",
                    format!("/{key}"),
                    format!("a board holds no {key}"),
                ));
            }
        }
        let one_role = spec
            .get("roles")
            .and_then(Value::as_object)
            .is_some_and(|r| {
                r.len() == 1
                    && r.get(BOARD_ROLE)
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty)
            });
        if !one_role {
            let got = spec
                .get("roles")
                .map_or("none".to_string(), Value::to_string);
            return Err(
                BoardRefusal::new("read_only", "/roles", got).allowing(["{\"reader\": []}"])
            );
        }
        if let Some(mobile) = spec.pointer("/surfaces/mobile") {
            if Some(mobile) != spec.pointer("/surfaces/desktop") {
                return Err(BoardRefusal::new(
                    "surface_class",
                    "/surfaces/mobile",
                    "differs from desktop",
                )
                .allowing(["desktop only", "mobile equal to desktop"]));
            }
        }
        // The declared entities: each one the host knows, each field one of its own, as text.
        let declared = spec
            .get("entities")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let known: Vec<&str> = self.entities.iter().map(|e| e.name).collect();
        for (i, entity) in declared.iter().enumerate() {
            let at = format!("/entities/{i}");
            let name = entity.get("name").and_then(Value::as_str).unwrap_or("");
            let Some(model) = self.entity(name) else {
                return Err(
                    BoardRefusal::new("entity_not_allowed", format!("{at}/name"), name)
                        .allowing(&known),
                );
            };
            let fields: Vec<&str> = model.fields.iter().map(|f| f.name).collect();
            for (j, field) in entity
                .get("fields")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                let field_name = field.get("name").and_then(Value::as_str).unwrap_or("");
                if !fields.contains(&field_name) {
                    return Err(BoardRefusal::new(
                        "field_not_allowed",
                        format!("{at}/fields/{j}/name"),
                        field_name,
                    )
                    .allowing(&fields));
                }
                if field.get("type").and_then(Value::as_str) != Some("text") {
                    let got = field
                        .get("type")
                        .map_or("none".to_string(), Value::to_string);
                    return Err(BoardRefusal::new(
                        "field_type",
                        format!("{at}/fields/{j}/type"),
                        got,
                    )
                    .allowing(["text"]));
                }
            }
        }
        let declares = |entity: &str, field: Option<&str>| {
            declared.iter().any(|e| {
                e.get("name").and_then(Value::as_str) == Some(entity)
                    && field.is_none_or(|f| {
                        e.get("fields")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .any(|d| d.get("name").and_then(Value::as_str) == Some(f))
                    })
            })
        };
        // The tree: one stack, and under it nodes that hold no children.
        let root = "/surfaces/desktop";
        let stack = spec.pointer(root).unwrap_or(&Value::Null);
        let component = |node: &Value| {
            node.get("component")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        if component(stack) != "stack" {
            return Err(BoardRefusal::new(
                "root_not_a_stack",
                format!("{root}/component"),
                component(stack),
            )
            .allowing(["stack"]));
        }
        only_props(stack, root, &[])?;
        no_bind(stack, root)?;
        if stack.get("action").is_some() {
            return Err(BoardRefusal::new(
                "read_only",
                format!("{root}/action"),
                "a board holds no action",
            ));
        }
        let children = stack
            .get("children")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if children.is_empty() || children.len() > MAX_BOARD_NODES {
            return Err(BoardRefusal::new(
                "node_count",
                format!("{root}/children"),
                children.len(),
            )
            .allowing([format!("1 to {MAX_BOARD_NODES} nodes")]));
        }
        let mut parts = Vec::with_capacity(children.len());
        let mut headings = 0usize;
        let mut timeline_here = false;
        for (i, child) in children.iter().enumerate() {
            let at = format!("{root}/children/{i}");
            let name = component(child);
            if child.get("children").is_some() || name == "stack" {
                return Err(BoardRefusal::new(
                    "depth",
                    &at,
                    "a node under the root holds children or is a stack",
                )
                .allowing(["two levels: the stack and its children"]));
            }
            if child.get("action").is_some() {
                return Err(BoardRefusal::new(
                    "read_only",
                    format!("{at}/action"),
                    "a board holds no action",
                ));
            }
            if !BOARD_COMPONENTS.contains(&name.as_str()) {
                return Err(BoardRefusal::new("component_not_allowed", &at, &name)
                    .allowing(BOARD_COMPONENTS));
            }
            if i == 0 && name != "heading" {
                return Err(
                    BoardRefusal::new("first_node_not_a_heading", &at, &name).allowing(["heading"])
                );
            }
            let topic = |child: &Value| -> Result<String, BoardRefusal> {
                only_props(child, &at, &["topic"])?;
                if child.get("bind").and_then(Value::as_str) != Some(BOARD_ENTRY.name) {
                    let got = child
                        .get("bind")
                        .map_or("none".to_string(), Value::to_string);
                    return Err(
                        BoardRefusal::new("bind_not_allowed", format!("{at}/bind"), got)
                            .allowing([BOARD_ENTRY.name]),
                    );
                }
                if !declares(BOARD_ENTRY.name, None) {
                    return Err(BoardRefusal::new(
                        "entity_not_declared",
                        format!("{at}/bind"),
                        BOARD_ENTRY.name,
                    )
                    .allowing(["an entity of /entities"]));
                }
                let topic = child
                    .pointer("/props/topic")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !valid_topic(topic) {
                    return Err(
                        BoardRefusal::new("topic", format!("{at}/props/topic"), topic)
                            .allowing([format!("1 to {MAX_TOPIC} of a to z, 0 to 9 and -")]),
                    );
                }
                Ok(topic.to_string())
            };
            parts.push(match name.as_str() {
                "heading" => {
                    only_props(child, &at, &["text"])?;
                    no_bind(child, &at)?;
                    headings += 1;
                    if headings > MAX_BOARD_HEADINGS {
                        return Err(BoardRefusal::new("heading_count", &at, headings)
                            .allowing([format!("at most {MAX_BOARD_HEADINGS} headings")]));
                    }
                    timeline_here = false;
                    Part::Heading(text_prop(child, &at, MAX_HEADING)?)
                }
                "text" => {
                    only_props(child, &at, &["text"])?;
                    no_bind(child, &at)?;
                    Part::Text(text_prop(child, &at, MAX_TEXT)?)
                }
                "badge" => Part::Badge(topic(child)?),
                "key-value" => Part::KeyValue(topic(child)?),
                "list" => Part::List(topic(child)?),
                "timeline" => {
                    // The wire names a timeline entry by its id among its siblings.
                    if std::mem::replace(&mut timeline_here, true) {
                        return Err(BoardRefusal::new(
                            "one_timeline_per_heading",
                            &at,
                            "a second timeline under one heading",
                        )
                        .allowing(["one timeline, then a heading"]));
                    }
                    Part::Timeline(topic(child)?)
                }
                _ => {
                    only_props(child, &at, &["columns"])?;
                    let bound = child.get("bind").and_then(Value::as_str).unwrap_or("");
                    let Some(model) = self.entity(bound) else {
                        return Err(BoardRefusal::new(
                            "bind_not_allowed",
                            format!("{at}/bind"),
                            bound,
                        )
                        .allowing(&known));
                    };
                    if !declares(bound, None) {
                        return Err(BoardRefusal::new(
                            "entity_not_declared",
                            format!("{at}/bind"),
                            bound,
                        )
                        .allowing(["an entity of /entities"]));
                    }
                    let columns: Vec<String> = child
                        .pointer("/props/columns")
                        .and_then(Value::as_array)
                        .map(|c| {
                            c.iter()
                                .map(|v| v.as_str().unwrap_or("").to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    if columns.is_empty() || columns.len() > MAX_BOARD_COLUMNS {
                        return Err(BoardRefusal::new(
                            "column_count",
                            format!("{at}/props/columns"),
                            columns.len(),
                        )
                        .allowing([format!("1 to {MAX_BOARD_COLUMNS} columns")]));
                    }
                    for (j, column) in columns.iter().enumerate() {
                        let is_field = model.fields.iter().any(|f| f.name == column);
                        if !is_field
                            || !declares(bound, Some(column))
                            || columns[..j].contains(column)
                        {
                            return Err(BoardRefusal::new(
                                "column_not_a_declared_field",
                                format!("{at}/props/columns/{j}"),
                                column,
                            )
                            .allowing(model.fields.iter().map(|f| f.name)));
                        }
                    }
                    Part::Table {
                        entity: bound.to_string(),
                        columns,
                    }
                }
            });
        }
        Ok(parts)
    }

    /// The accepted spec.
    pub fn spec(&self) -> &Value {
        self.service.baseline_spec()
    }

    /// One line for each node under the root, in order: what would be drawn.
    pub fn outline(&self) -> Vec<String> {
        self.parts(self.spec())
            .unwrap_or_default()
            .into_iter()
            .map(|part| match part {
                Part::Heading(text) => format!("heading: {text}"),
                Part::Text(_) => "text: a note".to_string(),
                Part::Badge(topic) => format!("badge: the newest entry of topic {topic}"),
                Part::KeyValue(topic) => {
                    format!("key-value: the newest entry of each title of topic {topic}")
                }
                Part::List(topic) => format!("list: the titles of topic {topic}"),
                Part::Timeline(topic) => {
                    format!("timeline: the entries of topic {topic}, newest first")
                }
                Part::Table { entity, columns } => {
                    format!("data-table: {entity} with {}", columns.join(", "))
                }
            })
            .collect()
    }

    /// The host entities the board's tables bind to, without [`BOARD_ENTRY`].
    pub fn bound_entities(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for part in self.parts(self.spec()).unwrap_or_default() {
            if let Part::Table { entity, .. } = part {
                if entity != BOARD_ENTRY.name && !out.contains(&entity) {
                    out.push(entity);
                }
            }
        }
        out
    }

    /// The columns of every table bound to `entity`.
    pub fn columns_of(&self, entity: &str) -> Vec<Vec<String>> {
        self.parts(self.spec())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|part| match part {
                Part::Table { entity: e, columns } if e == entity => Some(columns),
                _ => None,
            })
            .collect()
    }

    /// Draw the board for `role`. Only [`BOARD_ROLE`] exists.
    pub fn draw(&self, role: &str, content: &BoardContent) -> Result<WireMessage, BoardRefusal> {
        let scoped = self
            .service
            .serve_surface(role, SurfaceClass::Desktop)
            .map_err(|e| BoardRefusal::new("role", "/roles", e).allowing([BOARD_ROLE]))?;
        // The tree that is drawn is the one the role was served, checked by the same rules again.
        let mut served = self.spec().clone();
        served["surfaces"]["desktop"] = scoped.surface;
        if let Some(surfaces) = served["surfaces"].as_object_mut() {
            surfaces.remove("mobile");
        }
        let parts = self.parts(&served)?;

        let banner = |tone, text: String| Node::Banner { tone, text };
        let cut = |n: usize, op: &str| {
            banner(
                Tone::Info,
                format!("{n} more not shown. An agent reads them with {op}."),
            )
        };
        let of_topic = |topic: &str| -> Result<Vec<&BoardEntryRow>, Node> {
            match &content.entries {
                Err(why) => Err(banner(
                    Tone::Error,
                    format!("Unavailable: {}", printable(why, usize::MAX)),
                )),
                Ok(entries) => Ok(entries.iter().filter(|e| e.topic == topic).collect()),
            }
        };
        let none = |topic: &str| banner(Tone::Info, format!("No entry of topic {topic} yet."));
        let clean = |text: &str| printable(text, usize::MAX);

        let mut title: Option<String> = None;
        let mut top: Vec<Node> = Vec::new();
        let mut open: Option<(String, Vec<Node>)> = None;
        for (index, part) in parts.into_iter().enumerate() {
            let mut nodes: Vec<Node> = Vec::new();
            match part {
                Part::Heading(text) => {
                    if title.is_none() {
                        title = Some(text);
                    } else {
                        if let Some((title, children)) = open.take() {
                            top.push(Node::Section { title, children });
                        }
                        open = Some((text, Vec::new()));
                    }
                    continue;
                }
                Part::Text(text) => nodes.push(banner(Tone::Info, text)),
                Part::Badge(topic) => match of_topic(&topic) {
                    Err(node) => nodes.push(node),
                    Ok(found) => match found.first() {
                        None => nodes.push(none(&topic)),
                        Some(e) => nodes.push(Node::Status {
                            tone: e.state,
                            text: clean(&e.title),
                        }),
                    },
                },
                Part::KeyValue(topic) => match of_topic(&topic) {
                    Err(node) => nodes.push(node),
                    Ok(found) if found.is_empty() => nodes.push(none(&topic)),
                    Ok(found) => {
                        let mut entries: Vec<Entry> = Vec::new();
                        for e in found {
                            let label = clean(&e.title);
                            if !entries.iter().any(|seen| seen.label == label) {
                                entries.push(Entry {
                                    label,
                                    value: clean(&e.detail),
                                });
                            }
                        }
                        let more = entries.len().saturating_sub(MAX_BOARD_ROWS);
                        entries.truncate(MAX_BOARD_ROWS);
                        nodes.push(Node::KeyValue { entries });
                        if more > 0 {
                            nodes.push(cut(more, BOARD_ENTRY.read_operation));
                        }
                    }
                },
                Part::List(topic) => match of_topic(&topic) {
                    Err(node) => nodes.push(node),
                    Ok(found) if found.is_empty() => nodes.push(none(&topic)),
                    Ok(found) => {
                        let more = found.len().saturating_sub(MAX_BOARD_ROWS);
                        let items = found
                            .iter()
                            .take(MAX_BOARD_ROWS)
                            .map(|e| ListItem {
                                id: e.id.clone(),
                                text: clean(&e.title),
                            })
                            .collect();
                        nodes.push(Node::List { items });
                        if more > 0 {
                            nodes.push(cut(more, BOARD_ENTRY.read_operation));
                        }
                    }
                },
                Part::Timeline(topic) => match of_topic(&topic) {
                    Err(node) => nodes.push(node),
                    Ok(found) if found.is_empty() => nodes.push(none(&topic)),
                    Ok(found) => {
                        let more = found.len().saturating_sub(MAX_BOARD_ROWS);
                        for e in found.iter().take(MAX_BOARD_ROWS) {
                            nodes.push(Node::TimelineEntry {
                                id: e.id.clone(),
                                at: clean(&e.at),
                                actor: clean(&e.actor),
                                title: clean(&e.title),
                                detail: clean(&e.detail),
                            });
                        }
                        if more > 0 {
                            nodes.push(cut(more, BOARD_ENTRY.read_operation));
                        }
                    }
                },
                Part::Table { entity, columns } => {
                    let model = self.entity(&entity).copied().unwrap_or(BOARD_ENTRY);
                    let label = |name: &str| {
                        model
                            .fields
                            .iter()
                            .find(|f| f.name == name)
                            .map_or(name.to_string(), |f| f.label.to_string())
                    };
                    // The rows of the entity, and where each asked column is in a row.
                    let rows: Option<Result<(Vec<Row>, Vec<Option<usize>>), String>> =
                        if entity == BOARD_ENTRY.name {
                            Some(content.entries.clone().map(|entries| {
                                let fields: Vec<&str> =
                                    BOARD_ENTRY.fields.iter().map(|f| f.name).collect();
                                let rows = entries
                                    .iter()
                                    .map(|e| Row {
                                        id: e.id.clone(),
                                        cells: vec![
                                            e.id.clone(),
                                            e.at.clone(),
                                            e.actor.clone(),
                                            e.topic.clone(),
                                            e.title.clone(),
                                            e.detail.clone(),
                                            tone_name(e.state).to_string(),
                                        ],
                                    })
                                    .collect();
                                (
                                    rows,
                                    columns
                                        .iter()
                                        .map(|c| fields.iter().position(|f| f == c))
                                        .collect(),
                                )
                            }))
                        } else {
                            content.tables.iter().find(|t| t.entity == entity).map(|t| {
                                t.rows.clone().map(|rows| {
                                    (
                                        rows,
                                        columns
                                            .iter()
                                            .map(|c| t.fields.iter().position(|f| f == c))
                                            .collect(),
                                    )
                                })
                            })
                        };
                    match rows {
                        None => nodes.push(banner(Tone::Warning, "Not read".to_string())),
                        Some(Err(why)) => nodes.push(banner(
                            Tone::Error,
                            format!("Unavailable: {}", printable(&why, usize::MAX)),
                        )),
                        Some(Ok((rows, places))) => {
                            let more = rows.len().saturating_sub(MAX_BOARD_ROWS);
                            let drawn: Vec<Row> = rows
                                .iter()
                                .take(MAX_BOARD_ROWS)
                                .map(|row| Row {
                                    id: row.id.clone(),
                                    cells: places
                                        .iter()
                                        .map(|at| {
                                            at.and_then(|i| row.cells.get(i))
                                                .map_or(String::new(), |c| printable(c, MAX_CELL))
                                        })
                                        .collect(),
                                })
                                .collect();
                            let empty = drawn.is_empty();
                            nodes.push(Node::Table {
                                id: format!("board-{index}"),
                                columns: columns
                                    .iter()
                                    .map(|c| Column {
                                        id: c.clone(),
                                        label: label(c),
                                        sortable: false,
                                        filterable: false,
                                    })
                                    .collect(),
                                rows: drawn,
                                sort: None,
                                filters: Vec::new(),
                            });
                            if empty {
                                nodes.push(banner(Tone::Info, "None".to_string()));
                            }
                            if more > 0 {
                                nodes.push(cut(more, model.read_operation));
                            }
                        }
                    }
                }
            }
            match &mut open {
                Some((_, children)) => children.extend(nodes),
                None => top.extend(nodes),
            }
        }
        if let Some((title, children)) = open.take() {
            top.push(Node::Section { title, children });
        }
        let message = WireMessage::new(Node::Screen {
            title: title.ok_or_else(|| {
                BoardRefusal::new(
                    "first_node_not_a_heading",
                    "/surfaces/desktop/children/0",
                    "none",
                )
            })?,
            children: top,
        });
        if let Some(kind) = control_in(&message.root) {
            return Err(BoardRefusal::new("drawn_control", "", kind));
        }
        // The wire's own rules, such as one row for each id, checked as a client would.
        WireMessage::from_json(&message.to_json()).map_err(|e| BoardRefusal::new("wire", "", e))
    }
}

/// The first node of `root` that is a control: a form, a file input, a button or a tab row. A board draws none, and a
/// host checks that again on the tree it is about to serve.
pub fn control_in(root: &Node) -> Option<&'static str> {
    match root {
        Node::Screen { children, .. } | Node::Section { children, .. } => {
            children.iter().find_map(control_in)
        }
        Node::Form { .. } => Some("form"),
        Node::FileInput { .. } => Some("file_input"),
        Node::ActionButton { .. } => Some("action_button"),
        Node::Tabs { .. } => Some("tabs"),
        Node::Table { .. }
        | Node::List { .. }
        | Node::TimelineEntry { .. }
        | Node::KeyValue { .. }
        | Node::Banner { .. }
        | Node::Status { .. } => None,
    }
}
