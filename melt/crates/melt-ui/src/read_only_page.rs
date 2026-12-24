//! A read-only page as data: the entities, fields and views it shows. Hero Pass candidate
//! (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! The model is the shape a Chord domain spec binds to (catalog entities and their fields), so a product can
//! draw a page as fixed text today and hand the same model to a generated surface ([`ReadOnlySurface`]) later. No
//! route of this crate reads the model. Only Platform's isolated library builds one.

use std::fmt;

use serde_json::{json, Map, Value};

use crate::validator::{Validator, Verdict};

mod board;
mod surface;

pub use board::{
    control_in, valid_topic, BoardContent, BoardEntryRow, BoardRefusal, BoardTable, ReadOnlyBoard,
    BOARD_COMPONENTS, BOARD_ENTRY, BOARD_ROLE, CONTRACT_SHAPE, MAX_BOARD_COLUMNS,
    MAX_BOARD_HEADINGS, MAX_BOARD_NODES, MAX_BOARD_ROWS, MAX_HEADING, MAX_TEXT, MAX_TOPIC,
};
pub use surface::{Navigation, ReadOnlySurface, SurfaceContent};

// Plan: melt-ui-read-only-page-surface (forge plan §5 Melt, §4.8; decision 1)
// Intent: one page model that a fixed page and a generated surface both draw from.
// Approach: the model names catalog entities and fields only. It has no action type at all, so a page built
//           from it can hold no control that changes state. `to_domain_spec` emits a Chord `runtimeVersion` 1
//           spec whose one capability is `view.navigate`, and passes it through the pinned validator like any
//           other spec. `render_text` draws the same model as monospace text from rows a caller supplies.
//           `ReadOnlySurface` serves that spec for a role and draws its tree as the existing wire nodes.
// Status: implemented, compile only, untested. No route serves it. A product still needs the entities in its own
//         catalog: `platform/src/surfaces.rs` refuses a table bound to an entity that is not there.
/// One field of an entity, by the name the catalog gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldModel {
    pub name: &'static str,
    pub label: &'static str,
}

/// One catalog entity a page reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityModel {
    pub name: &'static str,
    /// The catalog operation that reads its rows.
    pub read_operation: &'static str,
    pub fields: &'static [FieldModel],
}

/// One view of a page: a table of one entity. `opens` names the view a row leads to, which is the only
/// thing a reader can do. It moves a cursor and writes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewModel {
    pub id: &'static str,
    pub title: &'static str,
    pub entity: &'static str,
    /// The fields shown, in order. Each is a field of `entity`.
    pub columns: &'static [&'static str],
    pub opens: Option<&'static str>,
}

/// A read-only page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOnlyPageModel {
    pub id: &'static str,
    pub title: &'static str,
    pub entities: &'static [EntityModel],
    pub views: &'static [ViewModel],
}

/// What a page shows in one view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewContent {
    /// One row per entity, one cell per column of the view, in the view's order.
    Rows(Vec<Vec<String>>),
    /// The read gave no answer. The page says so, and never shows an empty table for it.
    Unavailable(String),
}

/// Why a page model could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageModelError {
    /// A view names an entity, a field or a view the model does not hold, or a row has the wrong width.
    Shape(String),
    /// The pinned Chord contract could not be loaded, or it rejects the emitted spec.
    Contract(String),
    /// The surface would show or do something a read-only page may not.
    Refused(String),
}

impl fmt::Display for PageModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PageModelError::Shape(what) => write!(f, "page model shape: {what}"),
            PageModelError::Contract(what) => write!(f, "page model contract: {what}"),
            PageModelError::Refused(what) => write!(f, "page model refused: {what}"),
        }
    }
}

impl std::error::Error for PageModelError {}

/// The one action an emitted spec declares. It moves the reader to another view.
const NAVIGATE: &str = "navigate";
/// The longest cell a text page prints, in characters.
const MAX_CELL: usize = 72;

impl ReadOnlyPageModel {
    fn entity(&self, name: &str) -> Option<&'static EntityModel> {
        self.entities.iter().find(|e| e.name == name)
    }

    /// The label of a field, or its name when the model holds no such field.
    fn label(&self, entity: &str, field: &'static str) -> &'static str {
        self.entity(entity)
            .and_then(|e| e.fields.iter().find(|f| f.name == field))
            .map_or(field, |f| f.label)
    }

    /// Every reference in the model that does not resolve inside it.
    pub fn shape_errors(&self) -> Vec<PageModelError> {
        let mut errors = Vec::new();
        for view in self.views {
            match self.entity(view.entity) {
                None => errors.push(PageModelError::Shape(format!(
                    "view {} names entity {}, which the page does not hold",
                    view.id, view.entity
                ))),
                Some(entity) => {
                    for column in view.columns {
                        if !entity.fields.iter().any(|f| f.name == *column) {
                            errors.push(PageModelError::Shape(format!(
                                "view {} shows {}.{}, which is not a field",
                                view.id, view.entity, column
                            )));
                        }
                    }
                }
            }
            if let Some(next) = view.opens {
                if !self.views.iter().any(|v| v.id == next) {
                    errors.push(PageModelError::Shape(format!(
                        "view {} opens view {next}, which the page does not hold",
                        view.id
                    )));
                }
            }
        }
        errors
    }

    /// The Chord domain spec for this page, accepted by the pinned validator. Accepted means well formed. It
    /// does not mean a product will publish it.
    pub fn to_domain_spec(&self) -> Result<Value, PageModelError> {
        if let Some(e) = self.shape_errors().into_iter().next() {
            return Err(e);
        }
        let entities: Vec<Value> = self
            .entities
            .iter()
            .map(|e| {
                let fields: Vec<Value> = e
                    .fields
                    .iter()
                    .map(|f| json!({ "name": f.name, "type": "text" }))
                    .collect();
                json!({ "name": e.name, "fields": fields })
            })
            .collect();
        let mut views = Map::new();
        let mut children = vec![json!({ "component": "heading", "props": { "text": self.title } })];
        for view in self.views {
            let mut spec_view =
                json!({ "type": "list", "entity": view.entity, "columns": view.columns });
            if view.opens.is_some() {
                spec_view["rowAction"] = json!(NAVIGATE);
            }
            views.insert(view.id.to_string(), spec_view);
            children.push(json!({ "component": "heading", "props": { "text": view.title } }));
            children.push(json!({
                "component": "data-table",
                "bind": view.entity,
                "props": { "columns": view.columns },
            }));
        }
        let tree = json!({
            "component": "stack",
            "props": { "direction": "column" },
            "children": children,
        });
        let spec = json!({
            "name": format!("read-only-{}", self.id),
            "runtimeVersion": "1",
            "entities": entities,
            "views": views,
            "surfaces": { "desktop": tree, "mobile": tree },
            "actions": [{ "name": NAVIGATE, "capability": "view.navigate" }],
            "roles": { "reader": [NAVIGATE] },
        });
        let validator =
            Validator::load_embedded().map_err(|e| PageModelError::Contract(e.to_string()))?;
        let seen = validator.validate(&spec);
        if seen.verdict != Verdict::Accept {
            return Err(PageModelError::Contract(format!(
                "the pinned contract rejects the spec: {:?}",
                seen.diagnostic_kinds
            )));
        }
        Ok(spec)
    }

    /// The page as monospace text. `content` holds one entry per view id. A view with no entry is printed as
    /// not read. Cells are cut at 72 characters, and a control or direction character prints as U+FFFD, because
    /// a commit subject is text a stranger wrote. The result is text: an HTML page must still escape it.
    pub fn render_text(&self, content: &[(&str, ViewContent)]) -> Result<String, PageModelError> {
        if let Some(e) = self.shape_errors().into_iter().next() {
            return Err(e);
        }
        let mut out = format!("{}\n", self.title);
        for view in self.views {
            out.push_str(&format!("\n{}\n", view.title));
            let rows = match content.iter().find(|(id, _)| *id == view.id) {
                None => {
                    out.push_str("  not read\n");
                    continue;
                }
                Some((_, ViewContent::Unavailable(why))) => {
                    out.push_str(&format!("  unavailable: {}\n", printable(why, usize::MAX)));
                    continue;
                }
                Some((_, ViewContent::Rows(rows))) => rows,
            };
            let labels: Vec<String> = view
                .columns
                .iter()
                .map(|column| self.label(view.entity, column).to_string())
                .collect();
            let mut table = vec![labels];
            for row in rows {
                if row.len() != view.columns.len() {
                    return Err(PageModelError::Shape(format!(
                        "view {} has {} columns and a row has {}",
                        view.id,
                        view.columns.len(),
                        row.len()
                    )));
                }
                table.push(row.iter().map(|cell| printable(cell, MAX_CELL)).collect());
            }
            let widths: Vec<usize> = (0..view.columns.len())
                .map(|i| {
                    table
                        .iter()
                        .map(|row| row[i].chars().count())
                        .max()
                        .unwrap_or(0)
                })
                .collect();
            for row in &table {
                let cells: Vec<String> = row
                    .iter()
                    .zip(&widths)
                    .map(|(cell, width)| format!("{cell:<width$}", width = *width))
                    .collect();
                out.push_str(&format!("  {}\n", cells.join("  ").trim_end()));
            }
            if rows.is_empty() {
                out.push_str("  none\n");
            }
        }
        Ok(out)
    }
}

/// `text` on one line, cut at `max` characters, with nothing a terminal or a reader could be fooled by.
fn printable(text: &str, max: usize) -> String {
    let safe = |c: char| {
        let hidden = matches!(
            c,
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
        );
        if c.is_control() || hidden {
            char::REPLACEMENT_CHARACTER
        } else {
            c
        }
    };
    if text.chars().count() <= max {
        return text.chars().map(safe).collect();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(3)).map(safe).collect();
    cut.push_str("...");
    cut
}
