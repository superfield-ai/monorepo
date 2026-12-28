//! Agent-styled pages and one follow-along board per project (forge prototype plan, owner decision 22).
//!
//! Owner, 23 December 2026: "include the ability for the agent to style the pages and extend components for the human
//! to view and follow along."
//!
//! An agent sets one **page document** per project through the API. It has two optional parts.
//!
//! - `style`: three closed tokens, `scheme`, `accent` and `density`. Platform wrote every CSS rule ([`STYLE_SHEET`]).
//!   A token is matched to a constant class name. No text of an agent is ever part of a style sheet.
//! - `board`: one Chord `runtimeVersion` 1 domain spec that `melt_ui::read_only_page::ReadOnlyBoard` accepts: eight
//!   components, no action, no capability. It is drawn at `/projects/<id>/board` by `melt_ui::render_html`.
//!
//! A document is an immutable version named by its digest. One live pointer per project moves by compare-and-swap.
//! An agent also posts **entries**, the rows a board binds to.
//!
//! **Off by default.** The forge's file needs a `pages` block (`config.rs`). Without it nothing here is reached.
//!
//! **Files, not tables.** `<pages.root>/<tenant id>/<project id>/` holds `versions/<hex>.json`, `live.json` and
//! `entries.jsonl`. Both ids come from the database row of the project, never from a request.

// Plan: platform-forge-agent-pages (forge prototype plan, owner decision 22; §4.8, §4.10)
// Intent: an agent styles its project's pages and adds one board a person follows, and no script, markup, remote
//         asset or control can reach a browser.
// Approach: every rule is in `check`, which the API runs before it stores and the page runs again before it draws.
//           The store is three files per project behind one lock. The board is drawn by Melt and framed by Platform.
// Status: implemented. `tests/forge_tenants.rs` tests that another organization reads and changes none of it. What it
//         draws and refuses is untested, and ran on the development host's demo. Everything in it is
//         deduced from canon, not decided by the owner, except the requirement itself.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, TryLockError};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use melt_ui::read_only_page::{
    control_in, valid_topic, BoardContent, BoardEntryRow, BoardRefusal, BoardTable, EntityModel,
    ReadOnlyBoard, ViewContent, BOARD_COMPONENTS, BOARD_ENTRY, BOARD_ROLE, MAX_BOARD_COLUMNS,
    MAX_BOARD_HEADINGS, MAX_BOARD_NODES, MAX_BOARD_ROWS, MAX_HEADING, MAX_TEXT, MAX_TOPIC,
};
use melt_ui::{render_html, Row, StatusTone};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::pages::{self, PageRows};
use super::ProjectRef;
use crate::surface_text::{executable_content, REFUSED_IN_TEXT};

/// The format of a page document.
pub const FORMAT: u64 = 1;
/// The largest canonical document.
pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024;
/// The versions a project keeps.
pub const MAX_VERSIONS: usize = 200;
/// The entries a project keeps, newest first.
pub const MAX_ENTRIES: usize = 500;
/// The moves of the live pointer a project remembers.
pub const MAX_MOVES: usize = 50;
/// The most publishes and posts one project takes in a minute.
pub const PUBLISHES_PER_MINUTE: usize = 10;
pub const POSTS_PER_MINUTE: usize = 60;
/// How often the board page asks for itself again, in seconds. Platform sets it, and no document can.
pub const REFRESH_SECS: u32 = 30;
/// The longest title and detail of an entry, in characters.
pub const MAX_ENTRY_TITLE: usize = 120;
pub const MAX_ENTRY_DETAIL: usize = 500;

/// The path segment of the board page.
pub const BOARD_PAGE: &str = "board";
/// The tab's label.
pub const BOARD_TITLE: &str = "BOARD";

// ---- The look ----

pub const SCHEMES: [&str; 2] = ["paper", "ink"];
pub const ACCENTS: [&str; 6] = ["none", "blue", "green", "amber", "red", "violet"];
pub const DENSITIES: [&str; 3] = ["compact", "regular", "roomy"];
pub const STATES: [&str; 5] = ["neutral", "info", "success", "warning", "error"];

/// The three tokens of a project. Each is one of Platform's own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    pub scheme: &'static str,
    pub accent: &'static str,
    pub density: &'static str,
}

impl Default for Look {
    fn default() -> Self {
        Look {
            scheme: "paper",
            accent: "none",
            density: "regular",
        }
    }
}

impl Look {
    /// The class names on `<html>`. Each is a constant of this file.
    pub fn classes(&self) -> String {
        format!("s-{} a-{} d-{}", self.scheme, self.accent, self.density)
    }

    pub fn to_json(&self) -> Value {
        json!({ "scheme": self.scheme, "accent": self.accent, "density": self.density })
    }
}

/// The one style sheet of every forge page while `pages` is on. It is a constant, so one hash names it in the page's
/// policy for every look. Each accent has one color per scheme, at a contrast of 6:1 or more against its background.
pub const STYLE_SHEET: &str = "\
html{--bg:#fff;--fg:#000;--ac:#000;--mute:#555;--size:14px;--lh:1.4;background:var(--bg);color:var(--fg)}\
html.s-ink{--bg:#000;--fg:#fff;--ac:#fff;--mute:#aaa}\
html.s-paper.a-blue{--ac:#0b4fb3}html.s-ink.a-blue{--ac:#7db4ff}\
html.s-paper.a-green{--ac:#0a6b2d}html.s-ink.a-green{--ac:#5fd38a}\
html.s-paper.a-amber{--ac:#8a5200}html.s-ink.a-amber{--ac:#f2b84b}\
html.s-paper.a-red{--ac:#b00020}html.s-ink.a-red{--ac:#ff8a8a}\
html.s-paper.a-violet{--ac:#5b2bb5}html.s-ink.a-violet{--ac:#c3a3ff}\
html.d-compact{--size:13px;--lh:1.25}html.d-roomy{--size:16px;--lh:1.6}\
pre,.board{font:var(--size)/var(--lh) monospace;margin:1rem}\
a,b.tab{color:var(--ac)}\
.board{border:1px solid var(--ac);padding:0 1rem;overflow-x:auto}\
.board main{margin:0;padding:.5rem 0}\
.board h1,.board h2,.board h3{font:inherit;font-weight:bold;margin:1em 0 .5em;border-bottom:1px solid var(--ac)}\
.board table{border-collapse:collapse;font:inherit}\
.board th,.board td{text-align:left;vertical-align:top;font-weight:normal;padding:0 2ch 0 0}\
.board th,.board dt,.board time{color:var(--mute)}\
.board ol{margin:0;padding-left:4ch}\
.board dl{margin:0;display:grid;grid-template-columns:max-content 1fr;gap:0 2ch}\
.board dd{margin:0}\
.board .timeline-entry{margin:0 0 .5em}\
.board .timeline-entry p{margin:0 0 0 2ch}\
.board .banner{margin:.5em 0}\
.board .banner.warning,.board .banner.error{font-weight:bold}\
.board .status{border:1px solid var(--fg);padding:0 1ch}\
.board .status.info::before{content:\"NOW \"}\
.board .status.success::before{content:\"OK \"}\
.board .status.warning::before{content:\"WARN \"}\
.board .status.error::before{content:\"FAIL \"}";

/// The source expression that names [`STYLE_SHEET`] in a policy: `'sha256-<base64>'`.
pub fn style_source() -> String {
    let hash = Sha256::digest(STYLE_SHEET.as_bytes());
    format!(
        "'sha256-{}'",
        base64::engine::general_purpose::STANDARD.encode(hash)
    )
}

/// The policy of every forge page while `pages` is on. It names the one style sheet by hash, so a `style` attribute
/// and any other sheet are blocked even if an escape were ever wrong. Nothing else loads at all.
pub fn content_security_policy() -> String {
    format!(
        "default-src 'none'; style-src {}; form-action 'none'; frame-ancestors 'none'; base-uri 'none'",
        style_source()
    )
}

/// How a fixed page is dressed while `pages` is on.
#[derive(Debug, Clone, Default)]
pub struct Dress {
    pub look: Look,
    /// Who made the look live: `agent:<id>`. `None` for the default look.
    pub set_by: Option<String>,
}

impl Dress {
    /// The line a fixed page ends with when its look is not the default one.
    pub fn line(&self) -> Option<String> {
        if self.look == Look::default() {
            return None;
        }
        let by = self.set_by.as_deref().unwrap_or("an agent");
        Some(format!(
            "Look: {}, {}, {}. Set by {by} with pages.publish.",
            self.look.scheme, self.look.accent, self.look.density
        ))
    }
}

// ---- Refusals ----

/// A refusal of this feature, with what to fix.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewRefusal {
    pub status: u16,
    pub code: &'static str,
    pub detail: Value,
    pub retryable: bool,
}

impl ViewRefusal {
    fn new(status: u16, code: &'static str, detail: Value) -> Self {
        ViewRefusal {
            status,
            code,
            detail,
            retryable: false,
        }
    }

    /// A rule of the page document failed.
    fn rule(rule: &str, path: &str, got: impl ToString, allowed: Value) -> Self {
        Self::new(
            422,
            "forge_view_invalid",
            json!({ "rule": rule, "path": path, "got": clip(&got.to_string(), 200), "allowed": allowed }),
        )
    }

    fn entry(field: &str, rule: impl ToString) -> Self {
        Self::new(
            422,
            "forge_entry_invalid",
            json!({ "field": field, "rule": rule.to_string() }),
        )
    }

    fn store(what: &Path, e: impl std::fmt::Display) -> Self {
        eprintln!("forge: forge_pages_store_failed: {}: {e}", what.display());
        Self::new(
            500,
            "forge_pages_store_failed",
            json!("see the server's log"),
        )
    }

    pub fn to_json(&self) -> Value {
        json!({ "error": self.code, "detail": self.detail, "retryable": self.retryable })
    }

    /// One line for a page.
    pub fn line(&self) -> String {
        match (self.detail["rule"].as_str(), self.detail["path"].as_str()) {
            (Some(rule), Some(path)) => format!("{}, rule {rule} at {path}", self.code),
            _ => self.code.to_string(),
        }
    }
}

impl From<BoardRefusal> for ViewRefusal {
    fn from(r: BoardRefusal) -> Self {
        if r.rule == "chord_pin_unverified" {
            return ViewRefusal::new(500, "chord_pin_unverified", json!(r.got));
        }
        ViewRefusal::rule(
            r.rule,
            &format!("/board{}", r.path),
            r.got,
            json!(r.allowed),
        )
    }
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

// ---- The document ----

/// The forge entities a board's table may bind to: what the fixed pages already show a reader. A commit list is left
/// out, because its read needs a branch and a board has no parameter.
pub const BOARD_ENTITIES: [&str; 8] = [
    "Branch",
    "Workflow",
    "Run",
    "Ticket",
    "QueueEntry",
    "Landing",
    "Question",
    "CacheStats",
];

/// A column a table of an entity must show. A landing's receipt prints `UNPROTECTED` for a prototype landing, and a
/// board may not leave that out (forge prototype plan, owner decision 14).
pub const REQUIRED_COLUMNS: [(&str, &str); 1] = [("Landing", "receipt")];

/// What a heading or a note may not be: a tab's name, or a line that reads as Platform's own.
const RESERVED_WORDS: [&str; 6] = ["CODE", "CI", "TICKETS", "QUEUE", "TICKET", BOARD_TITLE];
const RESERVED_STARTS: [&str; 4] = ["superfield", "agent board", "preview", "look:"];

/// The forge's entities a board may bind to, with the fields the fixed pages show.
pub fn board_entities() -> Vec<EntityModel> {
    let mut out: Vec<EntityModel> = Vec::new();
    for name in BOARD_ENTITIES {
        let found = pages::PAGES
            .into_iter()
            .flat_map(|p| p.entities)
            .find(|e| e.name == name);
        if let Some(entity) = found {
            out.push(*entity);
        }
    }
    out
}

/// `v` with every object's keys in order, as text. Two documents with the same content have the same text.
pub fn canonical(v: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let ordered: BTreeMap<&String, &Value> = m.iter().collect();
                let mut out = Map::new();
                for (k, x) in ordered {
                    out.insert(k.clone(), sorted(x));
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(v).to_string()
}

fn digest_of(canonical: &str) -> String {
    format!(
        "sha256:{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    )
}

/// The 64 hex digits of a version's name, or `None` when `digest` is not one.
pub fn digest_hex(digest: &str) -> Option<&str> {
    let hex = digest.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(hex)
}

/// The JSON path of the first string or key with a hidden or direction character.
fn hidden_character(v: &Value, path: &str) -> Option<String> {
    let hidden = |s: &str| {
        s.chars().any(|c| {
            matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
        })
    };
    match v {
        Value::String(s) => hidden(s).then(|| path.to_string()),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .find_map(|(i, x)| hidden_character(x, &format!("{path}/{i}"))),
        Value::Object(m) => m.iter().find_map(|(k, x)| {
            hidden(k)
                .then(|| format!("{path}/{k}"))
                .or_else(|| hidden_character(x, &format!("{path}/{k}")))
        }),
        _ => None,
    }
}

/// The rule for every string an agent sends here: nothing that could be markup, a script, a remote address or a
/// hidden character.
fn plain_text(v: &Value) -> Result<(), ViewRefusal> {
    let found = executable_content(v, "").or_else(|| hidden_character(v, ""));
    match found {
        Some(path) => Err(ViewRefusal::new(
            422,
            "executable_content",
            json!({ "path": path, "refused_in_text": REFUSED_IN_TEXT, "also": "hidden and direction characters" }),
        )),
        None => Ok(()),
    }
}

fn reserved(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    RESERVED_WORDS
        .iter()
        .any(|w| w.eq_ignore_ascii_case(text.trim()))
        || RESERVED_STARTS.iter().any(|s| lower.starts_with(s))
}

/// A page document that passed every rule.
pub struct Checked {
    /// The document as it is stored and hashed.
    pub document: Value,
    pub canonical: String,
    pub digest: String,
    pub look: Look,
    pub board: Option<ReadOnlyBoard>,
}

impl Checked {
    /// What the document would draw, for an agent to read before it stores anything.
    pub fn outline(&self) -> Value {
        json!({
            "fixed_pages": { "look": self.look.to_json(), "classes": self.look.classes() },
            "board": self.board.as_ref().map(ReadOnlyBoard::outline),
        })
    }
}

fn token(
    style: &Map<String, Value>,
    key: &str,
    allowed: &[&'static str],
    default: &'static str,
) -> Result<&'static str, ViewRefusal> {
    match style.get(key) {
        None => Ok(default),
        Some(v) => allowed
            .iter()
            .find(|word| v.as_str() == Some(**word))
            .copied()
            .ok_or_else(|| {
                ViewRefusal::rule("style_token", &format!("/style/{key}"), v, json!(allowed))
            }),
    }
}

/// Every rule of a page document, in order: size, shape, strings, style, the Chord contract, read-only, vocabulary,
/// bindings, reserved text. The API runs it before it stores, and a page runs it again before it draws.
pub fn check(doc: &Value) -> Result<Checked, ViewRefusal> {
    let text = canonical(doc);
    if text.len() > MAX_DOCUMENT_BYTES {
        return Err(ViewRefusal::new(
            413,
            "forge_view_too_large",
            json!({ "bytes": text.len(), "allowed": MAX_DOCUMENT_BYTES }),
        ));
    }
    let top = doc.as_object().ok_or_else(|| {
        ViewRefusal::rule(
            "shape",
            "",
            "not an object",
            json!(["format", "style", "board"]),
        )
    })?;
    if let Some(key) = top
        .keys()
        .find(|k| !["format", "style", "board"].contains(&k.as_str()))
    {
        return Err(ViewRefusal::rule(
            "unknown_field",
            &format!("/{key}"),
            key,
            json!(["format", "style", "board"]),
        ));
    }
    if top.get("format").and_then(Value::as_u64) != Some(FORMAT) {
        let got = top
            .get("format")
            .map_or("none".to_string(), Value::to_string);
        return Err(ViewRefusal::rule("format", "/format", got, json!([FORMAT])));
    }
    plain_text(doc)?;
    let mut look = Look::default();
    if let Some(style) = top.get("style") {
        let style = style.as_object().ok_or_else(|| {
            ViewRefusal::rule(
                "shape",
                "/style",
                "not an object",
                json!(["scheme", "accent", "density"]),
            )
        })?;
        if let Some(key) = style
            .keys()
            .find(|k| !["scheme", "accent", "density"].contains(&k.as_str()))
        {
            return Err(ViewRefusal::rule(
                "unknown_field",
                &format!("/style/{key}"),
                key,
                json!(["scheme", "accent", "density"]),
            ));
        }
        look = Look {
            scheme: token(style, "scheme", &SCHEMES, look.scheme)?,
            accent: token(style, "accent", &ACCENTS, look.accent)?,
            density: token(style, "density", &DENSITIES, look.density)?,
        };
    }
    let board = match top.get("board") {
        None => None,
        Some(spec) => {
            let board = ReadOnlyBoard::new(spec, &board_entities())?;
            for (entity, column) in REQUIRED_COLUMNS {
                if board
                    .columns_of(entity)
                    .iter()
                    .any(|columns| !columns.iter().any(|c| c == column))
                {
                    return Err(ViewRefusal::rule(
                        "required_column",
                        "/board/surfaces/desktop",
                        format!("a table of {entity} without {column}"),
                        json!([column]),
                    ));
                }
            }
            let children = spec
                .pointer("/surfaces/desktop/children")
                .and_then(Value::as_array);
            for (i, child) in children.into_iter().flatten().enumerate() {
                if let Some(text) = child.pointer("/props/text").and_then(Value::as_str) {
                    if reserved(text) {
                        return Err(ViewRefusal::rule(
                            "reserved_text",
                            &format!("/board/surfaces/desktop/children/{i}/props/text"),
                            text,
                            json!("any text that is not a tab's name and does not start with Superfield, Agent board, Preview or Look:"),
                        ));
                    }
                }
            }
            Some(board)
        }
    };
    Ok(Checked {
        document: doc.clone(),
        digest: digest_of(&text),
        canonical: text,
        look,
        board,
    })
}

/// Everything an agent needs to write a document without guessing: the tokens, the components with their props, the
/// entities with their fields, the entry's fields and every limit.
pub fn vocabulary() -> Value {
    let entities: Vec<Value> = board_entities()
        .iter()
        .chain([&BOARD_ENTRY])
        .map(|e| {
            let required: Vec<&str> = REQUIRED_COLUMNS.iter().filter(|(n, _)| *n == e.name).map(|(_, c)| *c).collect();
            json!({
                "name": e.name,
                "read_operation": e.read_operation,
                "fields": e.fields.iter().map(|f| json!({ "name": f.name, "type": "text", "label": f.label })).collect::<Vec<_>>(),
                "a_table_must_show": required,
            })
        })
        .collect();
    json!({
        "format": FORMAT,
        "style": {
            "scheme": { "values": SCHEMES, "default": "paper", "changes": "black on white, or white on black" },
            "accent": { "values": ACCENTS, "default": "none", "changes": "links, the current tab, the board's border and its rules" },
            "density": { "values": DENSITIES, "default": "regular", "changes": "font size and line height: 13px/1.25, 14px/1.4, 16px/1.6" },
            "fixed": "Monospace stays. The fixed pages keep every column, label and row. No other key is taken.",
        },
        "board": {
            "is": "one Chord runtimeVersion 1 domain spec: name, runtimeVersion \"1\", entities, surfaces.desktop, roles",
            "roles": { BOARD_ROLE: [] },
            "root": "surfaces.desktop is one stack. Its children hold no children. The first child is a heading.",
            "no": ["actions", "session", "views", "action on a node", "children under a child", "a mobile surface that differs from desktop"],
            "components": [
                { "component": "stack", "props": [], "bind": null, "draws": "the root, exactly once" },
                { "component": "heading", "props": { "text": format!("1 to {MAX_HEADING} characters") }, "bind": null, "draws": "the first is the board's title, each later one opens a section" },
                { "component": "text", "props": { "text": format!("1 to {MAX_TEXT} characters") }, "bind": null, "draws": "a note" },
                { "component": "badge", "props": { "topic": "a topic" }, "bind": "BoardEntry", "draws": "the newest entry of the topic, as a status with its state" },
                { "component": "key-value", "props": { "topic": "a topic" }, "bind": "BoardEntry", "draws": "the newest entry of each title of the topic: title as label, detail as value" },
                { "component": "list", "props": { "topic": "a topic" }, "bind": "BoardEntry", "draws": "the titles of the topic, newest first" },
                { "component": "timeline", "props": { "topic": "a topic" }, "bind": "BoardEntry", "draws": "the entries of the topic, newest first, with time and agent. One timeline under one heading." },
                { "component": "data-table", "props": { "columns": format!("1 to {MAX_BOARD_COLUMNS} declared fields of the bound entity") }, "bind": "any entity below", "draws": "a table of the rows the person's fixed pages already show" },
            ],
            "components_refused": ["container", "grid", "form", "field", "markdown-editor", "markdown-preview", "outline", "tree", "chart", "action", "placeholder"],
            "entities": entities,
            "declare": "entities is a list. Each entity a node binds to is one item: {\"name\": \"Ticket\", \"fields\": [{\"name\": \"id\", \"type\": \"text\"}]}, with the fields it uses, each of type text.",
            "shape": melt_ui::read_only_page::CONTRACT_SHAPE,
        },
        "example": example(),
        "entry": {
            "topic": format!("1 to {MAX_TOPIC} of a to z, 0 to 9 and -"),
            "title": format!("1 to {MAX_ENTRY_TITLE} characters"),
            "detail": format!("0 to {MAX_ENTRY_DETAIL} characters, optional"),
            "state": { "values": STATES, "default": "neutral" },
            "set_by_the_server": ["id", "at", "actor"],
        },
        "text": {
            "refused_anywhere": REFUSED_IN_TEXT,
            "also_refused": "hidden and direction characters, a heading or note that is a tab's name, and one that starts with Superfield, Agent board, Preview or Look:",
            "drawn_as": "text. No string becomes a link, an image, a style, a class or an element.",
        },
        "limits": {
            "document_bytes": MAX_DOCUMENT_BYTES,
            "boards_per_project": 1,
            "nodes_under_the_root": MAX_BOARD_NODES,
            "headings": MAX_BOARD_HEADINGS,
            "rows_drawn_per_component": MAX_BOARD_ROWS,
            "entries_kept": MAX_ENTRIES,
            "versions_kept": MAX_VERSIONS,
            "publishes_per_minute": PUBLISHES_PER_MINUTE,
            "posts_per_minute": POSTS_PER_MINUTE,
            "board_refresh_secs": REFRESH_SECS,
        },
        "components_allowed": BOARD_COMPONENTS,
    })
}

/// One whole page document with every kind of component. `pages.read` answers it, so an agent starts from a document
/// the rules accept.
pub fn example() -> Value {
    let text = |names: &[&str]| -> Vec<Value> {
        names
            .iter()
            .map(|n| json!({ "name": n, "type": "text" }))
            .collect()
    };
    json!({
        "format": FORMAT,
        "style": { "scheme": "ink", "accent": "green", "density": "regular" },
        "board": {
            "name": "board",
            "runtimeVersion": "1",
            "entities": [
                { "name": "BoardEntry", "fields": text(&["title", "detail", "state", "at", "actor"]) },
                { "name": "Ticket", "fields": text(&["id", "state", "title"]) },
                { "name": "Run", "fields": text(&["commit_short_id", "commit_subject", "view"]) },
            ],
            "surfaces": { "desktop": { "component": "stack", "children": [
                { "component": "heading", "props": { "text": "What I am doing" } },
                { "component": "text", "props": { "text": "A note in plain words." } },
                { "component": "badge", "bind": "BoardEntry", "props": { "topic": "now" } },
                { "component": "heading", "props": { "text": "Plan" } },
                { "component": "key-value", "bind": "BoardEntry", "props": { "topic": "plan" } },
                { "component": "heading", "props": { "text": "Done" } },
                { "component": "list", "bind": "BoardEntry", "props": { "topic": "done" } },
                { "component": "heading", "props": { "text": "Log" } },
                { "component": "timeline", "bind": "BoardEntry", "props": { "topic": "log" } },
                { "component": "heading", "props": { "text": "Open tickets" } },
                { "component": "data-table", "bind": "Ticket", "props": { "columns": ["id", "state", "title"] } },
                { "component": "heading", "props": { "text": "CI runs" } },
                { "component": "data-table", "bind": "Run", "props": { "columns": ["commit_short_id", "commit_subject", "view"] } },
            ] } },
            "roles": { BOARD_ROLE: [] },
        },
    })
}

// ---- Entries ----

/// One entry as it is stored.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredEntry {
    pub id: String,
    pub at: String,
    pub unix: u64,
    pub actor: String,
    pub topic: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    pub state: String,
    /// The idempotency key of the post. It is not shown.
    #[serde(default)]
    pub key: String,
}

impl StoredEntry {
    pub fn to_json(&self) -> Value {
        json!({ "id": self.id, "at": self.at, "actor": self.actor, "topic": self.topic, "title": self.title,
            "detail": self.detail, "state": self.state })
    }

    fn row(&self) -> BoardEntryRow {
        BoardEntryRow {
            id: self.id.clone(),
            at: self.at.clone(),
            actor: short_actor(&self.actor),
            topic: self.topic.clone(),
            title: self.title.clone(),
            detail: self.detail.clone(),
            state: match self.state.as_str() {
                "info" => StatusTone::Info,
                "success" => StatusTone::Success,
                "warning" => StatusTone::Warning,
                "error" => StatusTone::Error,
                _ => StatusTone::Neutral,
            },
        }
    }
}

/// The checked fields of a new entry: topic, title, detail, state.
pub fn check_entry(body: &Value) -> Result<(String, String, String, String), ViewRefusal> {
    let map = body
        .as_object()
        .ok_or_else(|| ViewRefusal::entry("", "the body is an object"))?;
    if let Some(key) = map
        .keys()
        .find(|k| !["topic", "title", "detail", "state"].contains(&k.as_str()))
    {
        return Err(ViewRefusal::entry(
            key,
            "unknown field. The fields are topic, title, detail and state",
        ));
    }
    plain_text(body)?;
    let field = |name: &str| map.get(name).map(|v| v.as_str().map(str::to_string));
    let topic = field("topic").flatten().unwrap_or_default();
    if !valid_topic(&topic) {
        return Err(ViewRefusal::entry(
            "topic",
            format!("1 to {MAX_TOPIC} of a to z, 0 to 9 and -"),
        ));
    }
    let title = field("title").flatten().unwrap_or_default();
    let count = title.chars().count();
    if count == 0 || count > MAX_ENTRY_TITLE || title.trim() != title {
        return Err(ViewRefusal::entry(
            "title",
            format!("1 to {MAX_ENTRY_TITLE} characters, with no space at either end"),
        ));
    }
    if reserved(&title) {
        return Err(ViewRefusal::entry(
            "title",
            "not a tab's name, and not a start with Superfield, Agent board, Preview or Look:",
        ));
    }
    let detail = match field("detail") {
        None => String::new(),
        Some(Some(d)) if d.chars().count() <= MAX_ENTRY_DETAIL => d,
        Some(_) => {
            return Err(ViewRefusal::entry(
                "detail",
                format!("text of 0 to {MAX_ENTRY_DETAIL} characters"),
            ))
        }
    };
    let state = match field("state") {
        None => "neutral".to_string(),
        Some(Some(s)) if STATES.contains(&s.as_str()) => s,
        Some(_) => {
            return Err(ViewRefusal::entry(
                "state",
                format!("one of {}", STATES.join(", ")),
            ))
        }
    };
    Ok((topic, title, detail, state))
}

// ---- The store ----

/// One stored version.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StoredVersion {
    pub digest: String,
    pub created_by: String,
    pub created_at: String,
    pub created_unix: u64,
    pub document: Value,
}

/// One move of the live pointer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Move {
    pub at: String,
    pub unix: u64,
    pub by: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// Where the live pointer is, and how it got there.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Live {
    pub live: Option<String>,
    #[serde(default)]
    pub moves: Vec<Move>,
}

impl Live {
    /// The move that set the pointer where it is.
    pub fn last(&self) -> Option<&Move> {
        self.moves.first()
    }
}

/// What a publish did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub live: Option<String>,
    pub previous: Option<String>,
    pub changed: bool,
}

/// The time now, as seconds and as text in UTC.
pub fn now() -> (u64, String) {
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let text = time::OffsetDateTime::from_unix_timestamp(i64::try_from(unix).unwrap_or(0))
        .map(|t| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                t.year(),
                u8::from(t.month()),
                t.day(),
                t.hour(),
                t.minute(),
                t.second()
            )
        })
        .unwrap_or_default();
    (unix, text)
}

fn lock_of(dir: &Path) -> &'static Mutex<()> {
    static LOCKS: Mutex<BTreeMap<PathBuf, &'static Mutex<()>>> = Mutex::new(BTreeMap::new());
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    locks
        .entry(dir.to_path_buf())
        .or_insert_with(|| Box::leak(Box::default()))
}

/// The page documents and entries on this host: `pages.root` of the forge's file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PagesStore {
    root: PathBuf,
}

impl PagesStore {
    /// The store at `root`, which must be an absolute directory that exists.
    pub fn checked(root: &str) -> Result<PagesStore, String> {
        let path = PathBuf::from(root);
        if !path.is_absolute() || !path.is_dir() {
            return Err("pages.root must be an absolute directory that exists".to_string());
        }
        Ok(PagesStore { root: path })
    }

    /// One project's folder. Both ids are the database's.
    fn dir(&self, project: &ProjectRef) -> PathBuf {
        self.root
            .join(project.tenant.to_string())
            .join(project.project.to_string())
    }

    fn made(&self, project: &ProjectRef) -> Result<PathBuf, ViewRefusal> {
        let dir = self.dir(project);
        let versions = dir.join("versions");
        if !versions.is_dir() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&versions)
                .map_err(|e| ViewRefusal::store(&versions, e))?;
        }
        Ok(dir)
    }

    /// The project's lock. A writer that cannot take it is told to send the call again.
    fn lock(
        &self,
        project: &ProjectRef,
    ) -> Result<std::sync::MutexGuard<'static, ()>, ViewRefusal> {
        match lock_of(&self.dir(project)).try_lock() {
            Ok(held) => Ok(held),
            Err(TryLockError::Poisoned(p)) => Ok(p.into_inner()),
            Err(TryLockError::WouldBlock) => Err(ViewRefusal {
                status: 409,
                code: "forge_pages_busy",
                detail: json!(
                    "another write of this project's pages is under way. Send the call again"
                ),
                retryable: true,
            }),
        }
    }

    fn write_whole(path: &Path, bytes: &[u8]) -> Result<(), ViewRefusal> {
        let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
        let written = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .and_then(|mut f| {
                f.write_all(bytes)?;
                f.sync_all()
            })
            .and_then(|()| fs::rename(&temp, path));
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written.map_err(|e| ViewRefusal::store(path, e))
    }

    /// One version, when it is stored and still hashes to its name. A file that does not is not served.
    pub fn version(
        &self,
        project: &ProjectRef,
        digest: &str,
    ) -> Result<Option<StoredVersion>, ViewRefusal> {
        let Some(hex) = digest_hex(digest) else {
            return Ok(None);
        };
        let path = self
            .dir(project)
            .join("versions")
            .join(format!("{hex}.json"));
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(ViewRefusal::store(&path, e)),
        };
        let stored: StoredVersion =
            serde_json::from_slice(&bytes).map_err(|e| ViewRefusal::store(&path, e))?;
        if stored.digest != digest || digest_of(&canonical(&stored.document)) != digest {
            eprintln!(
                "forge: a page document no longer hashes to its name: {}",
                path.display()
            );
            return Ok(None);
        }
        Ok(Some(stored))
    }

    /// The stored versions, newest first.
    pub fn versions(&self, project: &ProjectRef) -> Result<Vec<StoredVersion>, ViewRefusal> {
        let dir = self.dir(project).join("versions");
        let listed = match fs::read_dir(&dir) {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(ViewRefusal::store(&dir, e)),
        };
        let mut out = Vec::new();
        for item in listed.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            if let Some(hex) = name.strip_suffix(".json") {
                if let Some(v) = self.version(project, &format!("sha256:{hex}"))? {
                    out.push(v);
                }
            }
        }
        out.sort_by(|a, b| (b.created_unix, &b.digest).cmp(&(a.created_unix, &a.digest)));
        Ok(out)
    }

    /// Where the live pointer is.
    pub fn live(&self, project: &ProjectRef) -> Result<Live, ViewRefusal> {
        let path = self.dir(project).join("live.json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| ViewRefusal::store(&path, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Live::default()),
            Err(e) => Err(ViewRefusal::store(&path, e)),
        }
    }

    /// Store a checked document as a version. It is not live. The same content answers the same digest, and
    /// `created` says whether this call wrote it.
    pub fn put(
        &self,
        project: &ProjectRef,
        checked: &Checked,
        by: &str,
    ) -> Result<(StoredVersion, bool), ViewRefusal> {
        let _held = self.lock(project)?;
        if let Some(found) = self.version(project, &checked.digest)? {
            return Ok((found, false));
        }
        let dir = self.made(project)?;
        let mut held = self.versions(project)?;
        if held.len() >= MAX_VERSIONS {
            // The oldest version that is not live and that no remembered move names makes room.
            let live = self.live(project)?;
            let was_live = |d: &str| {
                live.live.as_deref() == Some(d)
                    || live
                        .moves
                        .iter()
                        .any(|m| m.to.as_deref() == Some(d) || m.from.as_deref() == Some(d))
            };
            held.reverse();
            let Some(oldest) = held.iter().find(|v| !was_live(&v.digest)) else {
                return Err(ViewRefusal::new(
                    409,
                    "forge_view_versions_full",
                    json!({ "kept": MAX_VERSIONS, "why": "every stored version was live" }),
                ));
            };
            let gone = dir
                .join("versions")
                .join(format!("{}.json", digest_hex(&oldest.digest).unwrap_or("")));
            fs::remove_file(&gone).map_err(|e| ViewRefusal::store(&gone, e))?;
        }
        let (unix, at) = now();
        let stored = StoredVersion {
            digest: checked.digest.clone(),
            created_by: by.to_string(),
            created_at: at,
            created_unix: unix,
            document: checked.document.clone(),
        };
        let path = dir.join("versions").join(format!(
            "{}.json",
            digest_hex(&checked.digest).unwrap_or("")
        ));
        let bytes = serde_json::to_vec(&stored).map_err(|e| ViewRefusal::store(&path, e))?;
        Self::write_whole(&path, &bytes)?;
        Ok((stored, true))
    }

    /// Move the live pointer to `target`, or to `None` for the fixed pages alone. It moves only from `expect`.
    /// A pointer that already holds the target is left alone and answered as such.
    pub fn publish(
        &self,
        project: &ProjectRef,
        target: Option<&str>,
        expect: Option<&str>,
        by: &str,
    ) -> Result<Published, ViewRefusal> {
        let _held = self.lock(project)?;
        let mut live = self.live(project)?;
        let previous = live.live.clone();
        if previous.as_deref() == target {
            return Ok(Published {
                live: previous.clone(),
                previous,
                changed: false,
            });
        }
        if previous.as_deref() != expect {
            return Err(ViewRefusal::new(
                409,
                "forge_view_live_moved",
                json!({ "live": previous, "expect_live": expect }),
            ));
        }
        let (unix, at) = now();
        let recent = live.moves.iter().filter(|m| m.unix + 60 > unix).count();
        if recent >= PUBLISHES_PER_MINUTE {
            let oldest = live
                .moves
                .iter()
                .filter(|m| m.unix + 60 > unix)
                .map(|m| m.unix)
                .min()
                .unwrap_or(unix);
            return Err(rate_limited(
                PUBLISHES_PER_MINUTE,
                "publishes",
                (oldest + 60).saturating_sub(unix),
            ));
        }
        if let Some(digest) = target {
            let stored = self
                .version(project, digest)?
                .ok_or_else(|| not_found(digest))?;
            // A version stored under older rules is not made live under today's.
            check(&stored.document)?;
        }
        let dir = self.made(project)?;
        live.moves.insert(
            0,
            Move {
                at,
                unix,
                by: by.to_string(),
                from: previous.clone(),
                to: target.map(str::to_string),
            },
        );
        live.moves.truncate(MAX_MOVES);
        live.live = target.map(str::to_string);
        let path = dir.join("live.json");
        let bytes = serde_json::to_vec(&live).map_err(|e| ViewRefusal::store(&path, e))?;
        Self::write_whole(&path, &bytes)?;
        Ok(Published {
            live: live.live,
            previous,
            changed: true,
        })
    }

    /// The entries, newest first.
    pub fn entries(&self, project: &ProjectRef) -> Result<Vec<StoredEntry>, ViewRefusal> {
        let path = self.dir(project).join("entries.jsonl");
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(ViewRefusal::store(&path, e)),
        };
        let mut out: Vec<StoredEntry> = Vec::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            out.push(serde_json::from_str(line).map_err(|e| ViewRefusal::store(&path, e))?);
        }
        out.reverse();
        Ok(out)
    }

    /// Append one entry. The same idempotency key answers the entry it stored first, and `repeat` says so.
    pub fn post_entry(
        &self,
        project: &ProjectRef,
        fields: (String, String, String, String),
        by: &str,
        key: &str,
    ) -> Result<(StoredEntry, bool), ViewRefusal> {
        let _held = self.lock(project)?;
        let mut entries = self.entries(project)?;
        if let Some(found) = entries.iter().find(|e| e.key == key && e.actor == by) {
            return Ok((found.clone(), true));
        }
        let (unix, at) = now();
        let recent: Vec<u64> = entries
            .iter()
            .filter(|e| e.unix + 60 > unix)
            .map(|e| e.unix)
            .collect();
        if recent.len() >= POSTS_PER_MINUTE {
            let oldest = recent.iter().min().copied().unwrap_or(unix);
            return Err(rate_limited(
                POSTS_PER_MINUTE,
                "posts",
                (oldest + 60).saturating_sub(unix),
            ));
        }
        let (topic, title, detail, state) = fields;
        let entry = StoredEntry {
            id: Uuid::new_v4().to_string(),
            at,
            unix,
            actor: by.to_string(),
            topic,
            title,
            detail,
            state,
            key: key.to_string(),
        };
        let dir = self.made(project)?;
        let path = dir.join("entries.jsonl");
        entries.insert(0, entry.clone());
        entries.truncate(MAX_ENTRIES);
        // Oldest first in the file, written whole, so a cut write never leaves half a line.
        let mut bytes = Vec::new();
        for e in entries.iter().rev() {
            serde_json::to_writer(&mut bytes, e).map_err(|e| ViewRefusal::store(&path, e))?;
            bytes.push(b'\n');
        }
        Self::write_whole(&path, &bytes)?;
        Ok((entry, false))
    }
}

fn not_found(digest: &str) -> ViewRefusal {
    ViewRefusal::new(
        404,
        "forge_view_not_found",
        json!({ "digest": clip(digest, 80), "why": "this project stores no such version" }),
    )
}

/// The refusal for a digest this project does not store.
pub fn version_not_found(digest: &str) -> ViewRefusal {
    not_found(digest)
}

fn rate_limited(cap: usize, what: &str, wait: u64) -> ViewRefusal {
    ViewRefusal {
        status: 429,
        code: "forge_pages_rate_limited",
        detail: json!({ "cap": format!("{cap} {what} a minute for one project"), "retry_after_secs": wait.max(1) }),
        retryable: true,
    }
}

// ---- The pages ----

fn short_actor(actor: &str) -> String {
    match actor.strip_prefix("agent:") {
        Some(id) => format!("agent {}", clip(id, 8)),
        None => clip(actor, 16),
    }
}

/// What the board page shows.
pub enum BoardView<'a> {
    /// No document is live, or the live one has no board.
    None,
    /// The document is not shown, and why.
    NotShown(String),
    /// A board, with who stored it and when.
    Board {
        checked: &'a Checked,
        stored: &'a StoredVersion,
        /// The version is not the live one: the page says so.
        preview: bool,
        entries: Result<Vec<StoredEntry>, String>,
        rows: &'a PageRows,
    },
}

/// The rows of each forge entity `board` binds to, from the reads the fixed pages make.
fn tables(board: &ReadOnlyBoard, rows: &PageRows) -> Vec<BoardTable> {
    let mut out = Vec::new();
    for name in board.bound_entities() {
        let Some(entity) = board_entities().into_iter().find(|e| e.name == name) else {
            continue;
        };
        let Some((view, fields, content)) = rows.entity_rows(entity.name) else {
            continue;
        };
        out.push(BoardTable {
            entity: entity.name,
            fields: fields.to_vec(),
            rows: match content {
                ViewContent::Rows(rows) => Ok(rows
                    .into_iter()
                    .enumerate()
                    .map(|(i, cells)| Row {
                        id: format!("{view}-{i}"),
                        cells,
                    })
                    .collect()),
                ViewContent::Unavailable(why) => Err(why),
            },
        });
    }
    out
}

/// The board page as an HTML document. Platform's lines are in `pre`, outside the bordered region. Inside it is what
/// Melt drew from the agent's spec, and nothing else. The page holds no form, no button, no script and no link but
/// the tabs.
pub fn board_html(project: Uuid, dress: &Dress, view: &BoardView<'_>) -> String {
    let base = format!("/projects/{project}");
    let mut tabs: Vec<String> = pages::PAGES
        .iter()
        .map(|p| {
            format!(
                "<a href=\"{}\">{}</a>",
                pages::escape(&format!("{base}/{}", p.id)),
                pages::escape(p.title)
            )
        })
        .collect();
    tabs.push(format!("<b class=\"tab\">{BOARD_TITLE}</b>"));
    let mut head = format!("{}\n\n", tabs.join("  "));
    let mut region = String::new();
    let mut foot = String::new();
    match view {
        BoardView::None => {
            head.push_str("No board yet. An agent adds one with pages.put and pages.publish.\n");
        }
        BoardView::NotShown(why) => {
            head.push_str(&format!(
                "The board is not shown: {}. An agent reads pages.read.\n",
                pages::escape(why)
            ));
        }
        BoardView::Board {
            checked,
            stored,
            preview,
            entries,
            rows,
        } => {
            let drawn = checked
                .board
                .as_ref()
                .ok_or_else(|| "the document has no board".to_string())
                .and_then(|board| {
                    let content = BoardContent {
                        entries: entries
                            .clone()
                            .map(|list| list.iter().map(StoredEntry::row).collect()),
                        tables: tables(board, rows),
                    };
                    let message = board
                        .draw(BOARD_ROLE, &content)
                        .map_err(|e| e.to_string())?;
                    // The proof that the tree about to be served holds no control.
                    match control_in(&message.root) {
                        Some(kind) => Err(format!("the drawn board holds a {kind}")),
                        None => Ok(render_html(&message)),
                    }
                });
            match drawn {
                Err(why) => {
                    head.push_str(&format!(
                        "The board is not shown: {}. An agent reads pages.read.\n",
                        pages::escape(&clip(&why, 300))
                    ));
                }
                Ok(fragment) => {
                    if *preview {
                        head.push_str(
                            "PREVIEW, not live. An agent makes it live with pages.publish.\n",
                        );
                    }
                    head.push_str(&format!(
                        "AGENT BOARD. Written by {}, {}, version {}. Superfield did not write or check what it says.\n",
                        pages::escape(&short_actor(&stored.created_by)),
                        pages::escape(&stored.created_at),
                        pages::escape(&clip(digest_hex(&stored.digest).unwrap_or(""), 12)),
                    ));
                    region = format!("<div class=\"board\">{fragment}</div>\n");
                    foot.push_str("End of the agent's board.\n");
                }
            }
        }
    }
    foot.push_str("This page is read-only. An agent changes it with pages.put, pages.publish and pages.post_entry.\n");
    foot.push_str(&format!("It loads again every {REFRESH_SECS} seconds.\n"));
    if let Some(line) = dress.line() {
        foot.push_str(&pages::escape(&line));
        foot.push('\n');
    }
    format!(
        "<!doctype html>\n<html lang=\"en\" class=\"{}\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex\">\n<meta http-equiv=\"refresh\" content=\"{REFRESH_SECS}\">\n\
         <title>{BOARD_TITLE}</title>\n<style>{STYLE_SHEET}</style>\n</head>\n<body>\n<pre>{head}</pre>\n{region}<pre>{foot}</pre>\n</body>\n</html>\n",
        dress.look.classes()
    )
}
