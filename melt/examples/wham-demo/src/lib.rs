//! Adapter from the melt-ui wire message to wham's form model, and the toggle between the HTML
//! renderer and wham for the same message.
//!
//! The adapter is plain data: [`adapt`] turns a [`WireMessage`] into [`Adapted`] blocks that carry
//! wham's own models (`FormSchema`, `TableModel`, `KeyValueEntry`, `TimelineEntry`, `FileInputModel`).
//! [`draw`] emits them through wham's immediate-mode `Ui`. Nothing here changes wham. A wire shape
//! wham cannot draw is refused with an [`AdaptError`], and the caller keeps the HTML renderer for it.
//! The list of such shapes is in `docs/design/ui.md`.

use std::collections::{BTreeSet, HashMap};

use melt_ui::wire::{Entry, FieldKind, Node, SortDir, StatusTone as WireStatus, Tone as WireTone};
use melt_ui::{render_html, WireMessage};
use ui_core::form::{FieldType, FieldValue, Form, FormPath, FormSchema};
use ui_core::ui::{
    FileInputModel, FilterKey, KeyValueEntry, SortDirection, SortKey, StatusTone, TableColumn,
    TableModel, TableState, TimelineEntry, Tone,
};
use ui_core::Ui;

/// The action ids the server offered to this viewer. An action button or form outside the set is
/// unprivileged for the viewer. In `melt-ui` the server prunes such actions from the surface, so
/// one that still reaches a renderer is a server fault. Wham has no disabled button, so the
/// adapter refuses the message instead of drawing the control.
#[derive(Debug, Clone, Default)]
pub struct Offered(BTreeSet<String>);

impl Offered {
    pub fn from_ids<I, S>(ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Offered(ids.into_iter().map(Into::into).collect())
    }

    pub fn allows(&self, id: &str) -> bool {
        self.0.contains(id)
    }
}

/// Why the adapter refused a message.
#[derive(Debug, PartialEq, Eq)]
pub enum AdaptError {
    /// An action button or form submit names an action the viewer was not offered.
    UnprivilegedAction(String),
    /// A `screen` nested in another node. Wham has one page, not nested screens.
    NestedScreen,
}

impl std::fmt::Display for AdaptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdaptError::UnprivilegedAction(id) => {
                write!(f, "action {id} is not offered to this viewer")
            }
            AdaptError::NestedScreen => write!(f, "wham cannot draw a screen inside a screen"),
        }
    }
}

impl std::error::Error for AdaptError {}

/// One field of an adapted form.
#[derive(Debug, Clone)]
pub struct AdaptedField {
    pub id: String,
    pub label: String,
    pub kind: FieldKind,
    pub value: String,
}

/// One drawable block, in wire order.
#[derive(Debug, Clone)]
pub enum Block {
    /// A screen or section title. `region` is true for a section, which opens a landmark.
    Heading {
        text: String,
        region: bool,
    },
    EndRegion,
    Form {
        id: String,
        schema: FormSchema,
        fields: Vec<AdaptedField>,
        submit_label: String,
    },
    Table {
        id: String,
        model: TableModel,
        /// Wire row ids in model order. Wham rows carry no id, so the adapter keeps them.
        row_ids: Vec<String>,
        sort: Vec<SortKey>,
        filters: Vec<FilterKey>,
    },
    List(Vec<String>),
    Timeline(Vec<TimelineEntry>),
    KeyValue(Vec<KeyValueEntry>),
    Banner(Tone, String),
    Status(StatusTone, String),
    FileInput(FileInputModel),
    Action {
        id: String,
        label: String,
    },
    Tabs {
        id: String,
        tabs: Vec<String>,
        selected: usize,
    },
}

/// A wire message in wham's models.
#[derive(Debug, Clone)]
pub struct Adapted {
    pub blocks: Vec<Block>,
}

/// Turns a wire message into wham's models. Refuses an unprivileged action.
pub fn adapt(msg: &WireMessage, offered: &Offered) -> Result<Adapted, AdaptError> {
    let mut blocks = Vec::new();
    walk(&msg.root, true, offered, &mut blocks)?;
    Ok(Adapted { blocks })
}

fn walk(n: &Node, top: bool, offered: &Offered, out: &mut Vec<Block>) -> Result<(), AdaptError> {
    match n {
        Node::Screen { title, children } => {
            if !top {
                return Err(AdaptError::NestedScreen);
            }
            out.push(Block::Heading {
                text: title.clone(),
                region: false,
            });
            children_of(children, offered, out)?;
        }
        Node::Section { title, children } => {
            out.push(Block::Heading {
                text: title.clone(),
                region: true,
            });
            children_of(children, offered, out)?;
            out.push(Block::EndRegion);
        }
        Node::Table {
            id,
            columns,
            rows,
            sort,
            filters,
        } => {
            let model = TableModel {
                columns: columns
                    .iter()
                    .map(|c| {
                        TableColumn::new(&c.id, &c.label, c.sortable).with_filterable(c.filterable)
                    })
                    .collect(),
                rows: rows.iter().map(|r| r.cells.clone()).collect(),
            };
            out.push(Block::Table {
                id: id.clone(),
                model,
                row_ids: rows.iter().map(|r| r.id.clone()).collect(),
                sort: sort
                    .iter()
                    .map(|s| {
                        let d = match s.dir {
                            SortDir::Asc => SortDirection::Ascending,
                            SortDir::Desc => SortDirection::Descending,
                        };
                        SortKey::new(&s.column, d)
                    })
                    .collect(),
                filters: filters
                    .iter()
                    .map(|f| FilterKey::new(&f.column, &f.value))
                    .collect(),
            });
        }
        Node::List { items } => {
            out.push(Block::List(items.iter().map(|i| i.text.clone()).collect()))
        }
        Node::TimelineEntry {
            at,
            actor,
            title,
            detail,
            ..
        } => {
            let e = TimelineEntry::new(
                at,
                actor,
                title,
                (!detail.is_empty()).then(|| detail.clone()),
            );
            // Consecutive entries are one timeline. Wham has no entry id, so it is dropped here.
            match out.last_mut() {
                Some(Block::Timeline(v)) => v.push(e),
                _ => out.push(Block::Timeline(vec![e])),
            }
        }
        Node::KeyValue { entries } => out.push(Block::KeyValue(
            entries
                .iter()
                .map(|Entry { label, value }| KeyValueEntry::new(label, value))
                .collect(),
        )),
        Node::Banner { tone, text } => {
            let t = match tone {
                WireTone::Info => Tone::Info,
                WireTone::Warning => Tone::Warning,
                WireTone::Error => Tone::Error,
            };
            out.push(Block::Banner(t, text.clone()));
        }
        Node::Form {
            id,
            fields,
            submit_label,
        } => {
            if !offered.allows(id) {
                return Err(AdaptError::UnprivilegedAction(id.clone()));
            }
            let mut schema = FormSchema::new(id);
            let mut adapted = Vec::new();
            for f in fields {
                let ft = match &f.kind {
                    FieldKind::Text => FieldType::Text,
                    FieldKind::Date => FieldType::Date,
                    FieldKind::Select { options } => FieldType::Select {
                        options: options.clone(),
                    },
                };
                schema = schema.field(&f.id, ft).with_label(&f.id, &f.label);
                if f.required {
                    schema = schema.required(&f.id);
                }
                adapted.push(AdaptedField {
                    id: f.id.clone(),
                    label: f.label.clone(),
                    kind: f.kind.clone(),
                    value: f.value.clone(),
                });
            }
            out.push(Block::Form {
                id: id.clone(),
                schema,
                fields: adapted,
                submit_label: submit_label.clone(),
            });
        }
        Node::FileInput { id, label, accept } => {
            let mut m = FileInputModel::new(id, label);
            if !accept.is_empty() {
                m = m.with_accept(accept.join(","));
            }
            out.push(Block::FileInput(m));
        }
        Node::ActionButton { id, label, .. } => {
            if !offered.allows(id) {
                return Err(AdaptError::UnprivilegedAction(id.clone()));
            }
            out.push(Block::Action {
                id: id.clone(),
                label: label.clone(),
            });
        }
        Node::Tabs { id, tabs, selected } => out.push(Block::Tabs {
            id: id.clone(),
            tabs: tabs.clone(),
            selected: *selected,
        }),
        Node::Status { tone, text } => {
            let t = match tone {
                WireStatus::Neutral => StatusTone::Neutral,
                WireStatus::Info => StatusTone::Info,
                WireStatus::Success => StatusTone::Success,
                WireStatus::Warning => StatusTone::Warning,
                WireStatus::Error => StatusTone::Error,
            };
            out.push(Block::Status(t, text.clone()));
        }
    }
    Ok(())
}

fn children_of(c: &[Node], offered: &Offered, out: &mut Vec<Block>) -> Result<(), AdaptError> {
    c.iter().try_for_each(|n| walk(n, false, offered, out))
}

/// What the user did in one frame. Wham reports ids only, as the renderer contract requires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Action(String),
    /// A form passed wham's validation and was submitted, with its field values by field id.
    Submit {
        form: String,
        values: Vec<(String, String)>,
    },
    Tab {
        id: String,
        selected: usize,
    },
    SortRequest {
        table: String,
    },
    FilterRequest {
        table: String,
    },
    RowActivated {
        table: String,
        row_id: String,
    },
}

/// State wham keeps between frames for an [`Adapted`] page.
pub struct State {
    forms: HashMap<String, Form>,
    selects: HashMap<(String, String), String>,
    tables: HashMap<String, TableState>,
    tabs: HashMap<String, usize>,
}

impl State {
    pub fn new(page: &Adapted) -> Self {
        let mut s = State {
            forms: HashMap::new(),
            selects: HashMap::new(),
            tables: HashMap::new(),
            tabs: HashMap::new(),
        };
        for b in &page.blocks {
            match b {
                Block::Form {
                    id, schema, fields, ..
                } => {
                    let mut form = Form::new(schema.clone());
                    for f in fields {
                        match f.kind {
                            FieldKind::Select { .. } => {
                                s.selects
                                    .insert((id.clone(), f.id.clone()), f.value.clone());
                            }
                            _ => {
                                form.set_value(
                                    &FormPath::root().push(f.id.as_str()),
                                    FieldValue::Text(f.value.clone()),
                                );
                            }
                        }
                    }
                    s.forms.insert(id.clone(), form);
                }
                Block::Table {
                    id, sort, filters, ..
                } => {
                    let mut t = TableState::server_sorted();
                    t.set_echoed_sort(sort.clone());
                    t.set_echoed_filters(filters.clone());
                    s.tables.insert(id.clone(), t);
                }
                Block::Tabs { id, selected, .. } => {
                    s.tabs.insert(id.clone(), *selected);
                }
                _ => {}
            }
        }
        s
    }
}

/// Table height in logical pixels.
const TABLE_HEIGHT: f32 = 240.0;

/// Draws the page through wham's `Ui` and returns what the user did this frame.
pub fn draw(page: &Adapted, state: &mut State, ui: &mut Ui) -> Vec<Event> {
    let mut ev = Vec::new();
    for b in &page.blocks {
        match b {
            Block::Heading { text, region } => {
                ui.label(text);
                if *region {
                    ui.begin_region(text);
                }
            }
            Block::EndRegion => ui.end_region(),
            Block::Form {
                id,
                fields,
                submit_label,
                ..
            } => {
                let form = state.forms.get_mut(id).expect("state built from the page");
                for f in fields {
                    let path = FormPath::root().push(f.id.as_str());
                    match &f.kind {
                        FieldKind::Text => {
                            ui.text_input_for(form, &path, &f.label, "");
                        }
                        FieldKind::Date => {
                            ui.date_field_for(form, &path, &f.label);
                        }
                        FieldKind::Select { options } => {
                            let v = state.selects.get_mut(&(id.clone(), f.id.clone())).unwrap();
                            ui.select(&f.label, options, v);
                        }
                    }
                }
                if ui.button(submit_label) && form.validate().is_ok() {
                    let values = fields
                        .iter()
                        .map(|f| {
                            let v = match f.kind {
                                FieldKind::Select { .. } => {
                                    state.selects[&(id.clone(), f.id.clone())].clone()
                                }
                                _ => match form
                                    .state()
                                    .fields()
                                    .get(&FormPath::root().push(f.id.as_str()))
                                    .map(|s| &s.value)
                                {
                                    Some(FieldValue::Text(t)) => t.clone(),
                                    _ => String::new(),
                                },
                            };
                            (f.id.clone(), v)
                        })
                        .collect();
                    ev.push(Event::Submit {
                        form: id.clone(),
                        values,
                    });
                }
            }
            Block::Table {
                id, model, row_ids, ..
            } => {
                let t = state.tables.get_mut(id).expect("state built from the page");
                let r = ui.table(id, model, t, TABLE_HEIGHT);
                if r.sort_request.is_some() {
                    ev.push(Event::SortRequest { table: id.clone() });
                }
                if r.filter_request.is_some() {
                    ev.push(Event::FilterRequest { table: id.clone() });
                }
                if let Some(i) = r.activated {
                    ev.push(Event::RowActivated {
                        table: id.clone(),
                        row_id: row_ids[i].clone(),
                    });
                }
            }
            Block::List(items) => ui.list(items),
            Block::Timeline(entries) => ui.timeline(entries),
            Block::KeyValue(entries) => ui.key_value_detail(entries),
            Block::Banner(t, text) => ui.banner(*t, text),
            Block::Status(t, text) => ui.status(*t, text),
            Block::FileInput(m) => {
                ui.file_input(m);
            }
            Block::Action { id, label } => {
                if ui.button(label) {
                    ev.push(Event::Action(id.clone()));
                }
            }
            Block::Tabs { id, tabs, .. } => {
                let cur = state.tabs[id];
                let now = ui.tabs(id, tabs, cur);
                if now != cur {
                    state.tabs.insert(id.clone(), now);
                    ev.push(Event::Tab {
                        id: id.clone(),
                        selected: now,
                    });
                }
            }
        }
    }
    ev
}

/// Which renderer shows the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Html,
    Wham,
}

/// The page in the chosen renderer.
pub enum Rendered {
    Html(String),
    Wham(Adapted),
}

/// One wire message, drawn by either renderer. `toggle` switches between them.
pub struct Demo {
    msg: WireMessage,
    offered: Offered,
    view: View,
}

impl Demo {
    pub fn new(msg: WireMessage, offered: Offered) -> Self {
        Demo {
            msg,
            offered,
            view: View::Html,
        }
    }

    pub fn view(&self) -> View {
        self.view
    }

    pub fn toggle(&mut self) -> View {
        self.view = match self.view {
            View::Html => View::Wham,
            View::Wham => View::Html,
        };
        self.view
    }

    /// Renders in the current view. If wham refuses the message, the HTML renderer answers.
    pub fn render(&self) -> Result<Rendered, AdaptError> {
        match self.view {
            View::Html => Ok(Rendered::Html(render_html(&self.msg))),
            View::Wham => adapt(&self.msg, &self.offered).map(Rendered::Wham),
        }
    }
}
