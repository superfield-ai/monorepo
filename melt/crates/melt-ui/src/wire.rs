//! The renderable UI model and its versioned JSON wire format (UX-C-017, UX-C-026).
//!
//! The server builds a [`Node`] tree per request and sends it as a [`WireMessage`]. A renderer
//! (server-side HTML or wham) draws the tree and sends nothing back except the ids of actions and
//! forms. The format is renderer-neutral and written down in `docs/design/ui.md`.

use serde::{Deserialize, Serialize};

/// The wire version this crate writes. A reader refuses any other value.
pub const WIRE_VERSION: u32 = 2;

/// Sort order of a table column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDir {
    Asc,
    Desc,
}

/// The column a table is sorted by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sort {
    pub column: String,
    pub dir: SortDir,
}

/// One active filter: a column and the exact value it shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    pub column: String,
    pub value: String,
}

/// A table column. `filterable` columns offer a filter control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Column {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub sortable: bool,
    #[serde(default)]
    pub filterable: bool,
}

/// Visual weight of a banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    Info,
    Warning,
    Error,
}

/// Visual weight of a status chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusTone {
    Neutral,
    Info,
    Success,
    Warning,
    Error,
}

/// The input a form field asks for. A field without a `kind` is `text`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum FieldKind {
    #[default]
    Text,
    /// One choice from `options`. A non-empty `value` must be one of them.
    Select { options: Vec<String> },
    /// A calendar date. The value is `YYYY-MM-DD` text or empty.
    Date,
}

impl FieldKind {
    fn is_text(&self) -> bool {
        matches!(self, FieldKind::Text)
    }
}

/// A form field. Values are text on the wire; the server parses them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "FieldKind::is_text")]
    pub kind: FieldKind,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub value: String,
}

/// A label and value pair in a detail block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub label: String,
    pub value: String,
}

/// A table row. The `id` is stable: it names the row whatever the sort or filter order, so a
/// client addresses a case by id and never by position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub id: String,
    pub cells: Vec<String>,
}

/// A list item with a stable `id`, like a [`Row`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListItem {
    pub id: String,
    pub text: String,
}

/// Every renderable node kind. The `kind` field names the variant on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Node {
    Screen {
        title: String,
        children: Vec<Node>,
    },
    Section {
        title: String,
        children: Vec<Node>,
    },
    Table {
        id: String,
        columns: Vec<Column>,
        rows: Vec<Row>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sort: Option<Sort>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        filters: Vec<Filter>,
    },
    List {
        items: Vec<ListItem>,
    },
    TimelineEntry {
        id: String,
        at: String,
        actor: String,
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
    },
    KeyValue {
        entries: Vec<Entry>,
    },
    Banner {
        tone: Tone,
        text: String,
    },
    Form {
        id: String,
        fields: Vec<Field>,
        submit_label: String,
    },
    FileInput {
        id: String,
        label: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        accept: Vec<String>,
    },
    ActionButton {
        id: String,
        label: String,
        /// The view's one visually primary action. Absent on the wire means false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        primary: bool,
    },
    /// Tab labels with the index of the selected tab. Selecting a tab sends a new tree.
    Tabs {
        id: String,
        tabs: Vec<String>,
        selected: usize,
    },
    /// A short status chip.
    Status {
        tone: StatusTone,
        text: String,
    },
}

/// Refuses an empty or repeated id: a row or item id must name exactly one row or item.
fn check_ids<'a>(what: &str, ids: impl Iterator<Item = &'a str>) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if id.is_empty() {
            return Err(format!("{what}: empty id"));
        }
        if !seen.insert(id) {
            return Err(format!("{what}: duplicate id {id}"));
        }
    }
    Ok(())
}

impl Node {
    /// Checks the rules serde cannot: a tabs node has a selected tab, a select has options, row and item ids are
    /// non-empty and unique within their table or list, and timeline entry ids are
    /// non-empty and unique among the timeline entries of one parent container.
    fn check_shape(&self) -> Result<(), String> {
        match self {
            Node::Screen { children, .. } | Node::Section { children, .. } => {
                check_ids(
                    "timeline entry",
                    children.iter().filter_map(|c| match c {
                        Node::TimelineEntry { id, .. } => Some(id.as_str()),
                        _ => None,
                    }),
                )?;
                children.iter().try_for_each(Node::check_shape)
            }
            Node::Table { id, rows, .. } => check_ids(
                &format!("table {id} row"),
                rows.iter().map(|r| r.id.as_str()),
            ),
            Node::List { items } => check_ids("list item", items.iter().map(|i| i.id.as_str())),
            Node::Tabs { id, tabs, selected } if *selected >= tabs.len() => Err(format!(
                "tabs {id}: selected {selected} is outside {} tabs",
                tabs.len()
            )),
            Node::Form { fields, .. } => fields.iter().try_for_each(|f| match &f.kind {
                FieldKind::Select { options }
                    if options.is_empty()
                        || !(f.value.is_empty() || options.contains(&f.value)) =>
                {
                    Err(format!(
                        "select {}: no options or value not an option",
                        f.id
                    ))
                }
                FieldKind::Date if !(f.value.is_empty() || is_date(&f.value)) => {
                    Err(format!("date {}: value is not YYYY-MM-DD", f.id))
                }
                _ => Ok(()),
            }),
            _ => Ok(()),
        }
    }
}

/// Why a screen failed the one-primary-action rule (UX-D-002, UX-C-014).
#[derive(Debug, PartialEq, Eq)]
pub enum PrimaryActionError {
    None,
    Many(Vec<String>),
}

impl std::fmt::Display for PrimaryActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrimaryActionError::None => write!(f, "the view has no primary action"),
            PrimaryActionError::Many(ids) => {
                write!(
                    f,
                    "the view has {} primary actions: {}",
                    ids.len(),
                    ids.join(", ")
                )
            }
        }
    }
}

impl std::error::Error for PrimaryActionError {}

/// Refuses a tree with zero or more than one primary action. Wire reading does not call it,
/// because only a whole view carries the rule. The server calls it before it sends a screen.
pub fn validate_primary_action(root: &Node) -> Result<(), PrimaryActionError> {
    fn collect(n: &Node, out: &mut Vec<String>) {
        match n {
            Node::Screen { children, .. } | Node::Section { children, .. } => {
                children.iter().for_each(|c| collect(c, out))
            }
            Node::ActionButton {
                id, primary: true, ..
            } => out.push(id.clone()),
            _ => {}
        }
    }
    let mut ids = Vec::new();
    collect(root, &mut ids);
    match ids.len() {
        0 => Err(PrimaryActionError::None),
        1 => Ok(()),
        _ => Err(PrimaryActionError::Many(ids)),
    }
}

/// True for `YYYY-MM-DD` digits. The server checks the calendar.
fn is_date(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

/// A tree plus the version a reader checks before it draws anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireMessage {
    pub version: u32,
    pub root: Node,
}

/// Why a wire message was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum WireError {
    Malformed(String),
    UnsupportedVersion(u32),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WireError::Malformed(m) => write!(f, "malformed wire message: {m}"),
            WireError::UnsupportedVersion(v) => {
                write!(f, "wire version {v} is not {WIRE_VERSION}")
            }
        }
    }
}

impl std::error::Error for WireError {}

impl WireMessage {
    pub fn new(root: Node) -> Self {
        WireMessage {
            version: WIRE_VERSION,
            root,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a node tree always serializes")
    }

    /// Unknown kinds and unknown fields are refused, never ignored.
    pub fn from_json(text: &str) -> Result<Self, WireError> {
        let msg: WireMessage =
            serde_json::from_str(text).map_err(|e| WireError::Malformed(e.to_string()))?;
        if msg.version != WIRE_VERSION {
            return Err(WireError::UnsupportedVersion(msg.version));
        }
        msg.root.check_shape().map_err(WireError::Malformed)?;
        Ok(msg)
    }
}
