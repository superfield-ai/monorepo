//! Draws a read-only page through the Chord spec path: model, spec, pinned validator, role scope, node tree.
//!
//! The tree that is drawn comes from the spec's surface for one role, and not from the model. The model only says
//! which view each table of it is. A node that is not a stack, a heading or a table, or that carries an action, is
//! refused by name, so no control can appear on the page. [`crate::html::render_html`] turns the result into HTML.

use serde_json::{json, Value};

use super::{printable, PageModelError, ReadOnlyPageModel, ViewModel, MAX_CELL, NAVIGATE};
use crate::service::UiService;
use crate::surface::SurfaceClass;
use crate::wire::{Column, Node, Row, Tone, WireMessage};

/// The one capability a read-only page may hold.
const VIEW_NAVIGATE: &str = "view.navigate";

/// What one view shows. The rows carry stable ids, because a reader opens a row by its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceContent {
    /// One cell per column of the view, in the view's order.
    Rows(Vec<Row>),
    /// The read gave no answer. The page says so, and never shows an empty table for it.
    Unavailable(String),
}

/// Where a reader goes from a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Navigation {
    pub view: &'static str,
    /// The id of the row the reader opened. It is a claim of the browser: the reader of `view` checks it.
    pub row_id: String,
}

/// A read-only page with its accepted spec. Making one proves that `view.navigate` is all it can do.
pub struct ReadOnlySurface {
    page: ReadOnlyPageModel,
    service: UiService,
}

impl ReadOnlySurface {
    pub fn new(page: &ReadOnlyPageModel) -> Result<Self, PageModelError> {
        let service = UiService::new(page.to_domain_spec()?)
            .map_err(|e| PageModelError::Contract(e.to_string()))?;
        if let Some(action) = service
            .authority()
            .actions
            .iter()
            .find(|a| a.privileged || a.capability != VIEW_NAVIGATE)
        {
            return Err(PageModelError::Refused(format!(
                "page {} declares action {} with capability {}",
                page.id, action.name, action.capability
            )));
        }
        Ok(Self {
            page: *page,
            service,
        })
    }

    /// Draw the page for `role`. `content` holds one entry per view id. A view with no entry says it was not read.
    pub fn draw(
        &self,
        role: &str,
        class: SurfaceClass,
        content: &[(&str, SurfaceContent)],
    ) -> Result<WireMessage, PageModelError> {
        for (id, _) in content {
            if !self.page.views.iter().any(|v| v.id == *id) {
                return Err(PageModelError::Shape(format!(
                    "content names view {id}, which the page does not hold"
                )));
            }
        }
        let scoped = self
            .service
            .serve_surface(role, class)
            .map_err(|e| PageModelError::Refused(e.to_string()))?;
        if component(&scoped.surface)? != "stack" {
            return Err(PageModelError::Refused(
                "the surface is not one stack".to_string(),
            ));
        }
        let children = scoped
            .surface
            .get("children")
            .and_then(Value::as_array)
            .ok_or_else(|| PageModelError::Refused("the stack has no children".to_string()))?;

        let mut views = self.page.views.iter();
        let mut title = None;
        let mut heading = None;
        let mut sections = Vec::new();
        for child in children {
            if child.get("children").is_some() {
                return Err(PageModelError::Refused(
                    "a node inside the stack holds children".to_string(),
                ));
            }
            match component(child)? {
                "heading" => {
                    let text = child
                        .pointer("/props/text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            PageModelError::Refused("a heading has no text".to_string())
                        })?;
                    if title.is_none() {
                        title = Some(text.to_string());
                    } else if heading.replace(text.to_string()).is_some() {
                        return Err(PageModelError::Refused(
                            "a heading has no table under it".to_string(),
                        ));
                    }
                }
                "data-table" => {
                    let view = views.next().ok_or_else(|| {
                        PageModelError::Refused("the surface has more tables than views".into())
                    })?;
                    bound_to(child, view)?;
                    let title = heading.take().ok_or_else(|| {
                        PageModelError::Refused(format!("table {} has no heading", view.id))
                    })?;
                    let shown = content.iter().find(|(id, _)| *id == view.id);
                    sections.push(Node::Section {
                        title,
                        children: self.view(view, shown.map(|(_, c)| c))?,
                    });
                }
                other => {
                    return Err(PageModelError::Refused(format!(
                        "a read-only page draws no {other}"
                    )))
                }
            }
        }
        if let Some(view) = views.next() {
            return Err(PageModelError::Refused(format!(
                "the surface has no table for view {}",
                view.id
            )));
        }
        let message = WireMessage::new(Node::Screen {
            title: title
                .ok_or_else(|| PageModelError::Refused("the surface has no title".to_string()))?,
            children: sections,
        });
        // The wire's own rules, such as one row for each id, checked as a client would.
        WireMessage::from_json(&message.to_json()).map_err(|e| PageModelError::Shape(e.to_string()))
    }

    /// The views whose rows lead to another view, as `(from, to)`.
    pub fn links(&self) -> Vec<(&'static str, &'static str)> {
        self.page
            .views
            .iter()
            .filter_map(|v| v.opens.map(|to| (v.id, to)))
            .collect()
    }

    /// Open a row of `from` as `role`. The spec's authority decides. It changes nothing.
    pub fn navigate(
        &self,
        role: &str,
        from: &str,
        row_id: &str,
    ) -> Result<Navigation, PageModelError> {
        let view = self
            .links()
            .into_iter()
            .find(|(id, _)| *id == from)
            .map(|(_, to)| to)
            .ok_or_else(|| {
                PageModelError::Refused(format!("a row of view {from:?} leads nowhere"))
            })?;
        self.service
            .execute_action(
                role,
                NAVIGATE,
                Some(&json!({ "view": view, "row": row_id })),
            )
            .map_err(|e| PageModelError::Refused(e.to_string()))?;
        Ok(Navigation {
            view,
            row_id: row_id.to_string(),
        })
    }

    fn view(
        &self,
        view: &ViewModel,
        content: Option<&SurfaceContent>,
    ) -> Result<Vec<Node>, PageModelError> {
        let banner = |tone, text| vec![Node::Banner { tone, text }];
        let rows = match content {
            None => return Ok(banner(Tone::Warning, "Not read".to_string())),
            Some(SurfaceContent::Unavailable(why)) => {
                let why = printable(why, usize::MAX);
                return Ok(banner(Tone::Error, format!("Unavailable: {why}")));
            }
            Some(SurfaceContent::Rows(rows)) => rows,
        };
        let columns = view
            .columns
            .iter()
            .map(|name| Column {
                id: name.to_string(),
                label: self.page.label(view.entity, name).to_string(),
                sortable: false,
                filterable: false,
            })
            .collect();
        let mut drawn = Vec::with_capacity(rows.len());
        for row in rows {
            if row.cells.len() != view.columns.len() {
                return Err(PageModelError::Shape(format!(
                    "view {} has {} columns and a row has {}",
                    view.id,
                    view.columns.len(),
                    row.cells.len()
                )));
            }
            if printable(&row.id, usize::MAX) != row.id {
                return Err(PageModelError::Shape(format!(
                    "view {} has a row id with a hidden character",
                    view.id
                )));
            }
            drawn.push(Row {
                id: row.id.clone(),
                cells: row.cells.iter().map(|c| printable(c, MAX_CELL)).collect(),
            });
        }
        let none = drawn.is_empty();
        let mut nodes = vec![Node::Table {
            id: view.id.to_string(),
            columns,
            rows: drawn,
            sort: None,
            filters: Vec::new(),
        }];
        if none {
            nodes.extend(banner(Tone::Info, "None".to_string()));
        }
        Ok(nodes)
    }
}

/// The node's component. A node with any action on it is refused.
fn component(node: &Value) -> Result<&str, PageModelError> {
    let name = node
        .get("component")
        .and_then(Value::as_str)
        .ok_or_else(|| PageModelError::Refused("a node names no component".to_string()))?;
    let acts = node.get("action").is_some()
        || node.pointer("/props/action").is_some()
        || node.pointer("/props/rowAction").is_some();
    if acts {
        return Err(PageModelError::Refused(format!(
            "a {name} of a read-only page carries an action"
        )));
    }
    Ok(name)
}

/// The table of the spec shows exactly what the view shows.
fn bound_to(table: &Value, view: &ViewModel) -> Result<(), PageModelError> {
    let columns = table.pointer("/props/columns").and_then(Value::as_array);
    let same = table.get("bind").and_then(Value::as_str) == Some(view.entity)
        && columns.is_some_and(|c| {
            c.iter()
                .map(Value::as_str)
                .eq(view.columns.iter().map(|name| Some(*name)))
        });
    if same {
        Ok(())
    } else {
        Err(PageModelError::Refused(format!(
            "the surface's table does not match view {}",
            view.id
        )))
    }
}
