//! Data table widget: column headers, sort, row selection and a virtualized
//! scroll region.
//!
//! The application owns the data ([`TableModel`]) and the view state
//! ([`TableState`]). The widget draws only the rows that fit inside the scroll
//! region, so a 1,000-row table costs the same per frame as a screenful of rows.
//! Sorting is a pure function ([`sort_order`]) that yields a display order of
//! row indices. The rows themselves are never copied or reordered.

use std::cmp::Ordering;
use std::collections::HashMap;
use wham_core::theme::TextRole;

use wham_core::batch::{Material, Quad, TextRun, TextStyle};
use wham_core::input::{InputEvent, KeyCode, PointerButton};
use wham_core::types::{Color, Rect};
use wham_elements::accessibility::A11yState;

use wham_elements::text::TextBuffer;

use wham_elements::accessibility::{A11yRole, A11ySort};

use super::{Ui, WidgetInfo, WidgetKind};

/// Height of a data row in logical pixels.
pub const TABLE_ROW_HEIGHT: f32 = 28.0;
/// Height of the column header strip in logical pixels.
pub const TABLE_HEADER_HEIGHT: f32 = 32.0;
/// Height of the filter row under the header in logical pixels.
pub const TABLE_FILTER_HEIGHT: f32 = 32.0;
/// Most lines a cell wraps to. Text beyond it ends in an explicit `...`; the full text stays in
/// the accessibility mirror.
pub const TABLE_MAX_CELL_LINES: usize = 8;
/// Line height as a multiple of the font size. Matches the text renderer's line advance.
const CELL_LINE_HEIGHT: f32 = 1.4;
/// Horizontal padding inside a cell, both sides together.
const CELL_PAD_X: f32 = 12.0;

/// One column of a [`TableModel`]. Mirrors the wire `table.columns` entries.
#[derive(Clone, Debug)]
pub struct TableColumn {
    /// Stable column identifier, referenced by [`SortKey::column`].
    pub id: String,
    /// Header text.
    pub label: String,
    /// Whether clicking the header requests a sort on this column.
    pub sortable: bool,
    /// How cells of this column compare when sorting.
    pub sort_mode: SortMode,
    /// Whether the filter row offers a control for this column.
    pub filterable: bool,
    /// The values of an enumerated column. When set, the filter row offers a
    /// select over these values instead of a free text input.
    pub filter_options: Option<Vec<String>>,
}

/// How a column's cells compare when sorting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortMode {
    /// Digit runs by numeric value, other text case-insensitively ([`natural_cmp`]).
    #[default]
    Natural,
    /// The leading integer decides, the rest of the cell is ignored. Cells
    /// without a leading integer sort after those with one, by [`natural_cmp`].
    /// Fits priority groups such as `"1 (also 3)"`, which is group 1.
    LeadingNumber,
}

impl TableColumn {
    pub fn new(id: &str, label: &str, sortable: bool) -> Self {
        Self {
            id: id.to_string(),
            label: label.to_string(),
            sortable,
            sort_mode: SortMode::Natural,
            filterable: false,
            filter_options: None,
        }
    }

    /// Marks the column as filterable: the filter row shows a control for it.
    pub fn with_filterable(mut self, filterable: bool) -> Self {
        self.filterable = filterable;
        self
    }

    /// Marks the column as an enumerated filterable column: the filter row
    /// shows a select over `options`, plus an empty choice that clears it.
    pub fn with_filter_options(mut self, options: &[&str]) -> Self {
        self.filterable = true;
        self.filter_options = Some(options.iter().map(|o| o.to_string()).collect());
        self
    }

    /// Sets how this column's cells compare when sorting.
    pub fn with_sort_mode(mut self, mode: SortMode) -> Self {
        self.sort_mode = mode;
        self
    }
}

/// Columns and string cells. The application owns this data.
#[derive(Clone, Debug, Default)]
pub struct TableModel {
    pub columns: Vec<TableColumn>,
    /// One `Vec<String>` per row, one cell per column.
    pub rows: Vec<Vec<String>>,
}

/// Sort direction for one [`SortKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortDirection {
    Ascending,
    Descending,
}

impl SortDirection {
    fn flipped(self) -> Self {
        match self {
            SortDirection::Ascending => SortDirection::Descending,
            SortDirection::Descending => SortDirection::Ascending,
        }
    }
}

/// One level of a multi-key sort: a column id and a direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortKey {
    pub column: String,
    pub direction: SortDirection,
}

impl SortKey {
    pub fn new(column: &str, direction: SortDirection) -> Self {
        Self {
            column: column.to_string(),
            direction,
        }
    }
}

/// One active column filter: a column id and the text it filters on. The
/// server applies filters. The table never filters rows itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterKey {
    pub column: String,
    pub value: String,
}

impl FilterKey {
    pub fn new(column: &str, value: &str) -> Self {
        Self {
            column: column.to_string(),
            value: value.to_string(),
        }
    }
}

/// View state for one table, owned by the application between frames.
#[derive(Clone, Debug, Default)]
pub struct TableState {
    /// Sort keys, most significant first. Empty means model order. In
    /// [`server_sorted`](Self::server_sorted) mode these are the keys the server
    /// echoed, set through [`set_echoed_sort`](Self::set_echoed_sort).
    pub sort: Vec<SortKey>,
    /// The server orders the rows. The model order is the display order, the
    /// header indicator shows the echoed sort and a header click only reports
    /// a `sort_request`.
    server_sorted: bool,
    /// Filters the server echoed on the wire. Shown in the filter inputs and
    /// never applied to the rows.
    filters: Vec<FilterKey>,
    /// The full filter set last submitted, which the next submit builds on.
    /// Equals `filters` until the user submits a change.
    requested: Vec<FilterKey>,
    /// One edit buffer per filterable column, keyed by column id.
    filter_buffers: HashMap<String, TextBuffer>,
    /// Column whose filter input had focus last frame, to detect blur.
    filter_focus: Option<String>,
    /// The echoed filters changed: unfocused inputs take the new text.
    filters_dirty: bool,
    /// Selected row as an index into [`TableModel::rows`].
    pub selected: Option<usize>,
    /// Display order: `order[i]` is the model row drawn at position `i`.
    order: Vec<usize>,
    /// Cached tallest-cell line count: `(rows, text width bits, font size bits, font key, lines)`. The font key
    /// changes when a face is declared or the body style changes.
    /// Cleared by [`TableState::reorder`], so a changed model re-measures.
    wrap_cache: Option<(usize, u32, u32, u64, usize)>,
}

impl TableState {
    pub fn new() -> Self {
        Self::default()
    }

    /// A table whose rows are ordered by the server. Rows are never reordered
    /// locally: the display order is the model order.
    pub fn server_sorted() -> Self {
        Self {
            server_sorted: true,
            ..Self::default()
        }
    }

    /// Whether the server orders the rows.
    pub fn is_server_sorted(&self) -> bool {
        self.server_sorted
    }

    /// Records the sort the server echoed on the wire. The header indicator
    /// follows it, even when it differs from the last `sort_request`. Rows keep
    /// model order.
    pub fn set_echoed_sort(&mut self, keys: Vec<SortKey>) {
        self.sort = keys;
    }

    /// The filters the server echoed.
    pub fn filters(&self) -> &[FilterKey] {
        &self.filters
    }

    /// Records the filters the server echoed on the wire. The inputs show them
    /// (except one being edited). Rows are not touched.
    pub fn set_echoed_filters(&mut self, filters: Vec<FilterKey>) {
        self.requested = filters.clone();
        self.filters = filters;
        self.filters_dirty = true;
    }

    /// Recomputes the display order from the model and the current sort keys.
    /// Call after the model rows change or after setting `sort` directly. In
    /// server-sorted mode the order is always the model order.
    pub fn reorder(&mut self, model: &TableModel) {
        self.order = if self.server_sorted {
            (0..model.rows.len()).collect()
        } else {
            sort_order(model, &self.sort)
        };
        self.wrap_cache = None;
    }

    /// The current display order (model row indices).
    pub fn order(&self) -> &[usize] {
        &self.order
    }

    fn ensure_order(&mut self, model: &TableModel) {
        if self.order.len() != model.rows.len() {
            self.reorder(model);
        }
    }
}

/// What happened in the table this frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableResponse {
    /// A sortable header was clicked: the new sort keys. Already applied to
    /// the [`TableState`]; reported so the caller can persist or re-query. In
    /// server-sorted mode nothing is applied: the keys are only a request.
    pub sort_request: Option<Vec<SortKey>>,
    /// The selection moved: the newly selected model row.
    pub selection_changed: Option<usize>,
    /// Enter was pressed on the selected row: its model row index.
    pub activated: Option<usize>,
    /// A filter input was submitted (Enter or blur): the full filter set, in
    /// column order, without empty values. Nothing is applied locally.
    pub filter_request: Option<Vec<FilterKey>>,
}

/// Compares two strings so that digit runs compare by numeric value and other
/// text compares case-insensitively. `"2 days" < "10 days"`, `"PO-9" < "PO-10"`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ca), Some(&cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let (da, ra) = split_digits(a);
                    let (db, rb) = split_digits(b);
                    let da = trim_zeros(da);
                    let db = trim_zeros(db);
                    let ord = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                    a = ra;
                    b = rb;
                } else {
                    let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
                    if ord != Ordering::Equal {
                        return ord;
                    }
                    a = &a[1..];
                    b = &b[1..];
                }
            }
        }
    }
}

/// The integer at the start of `s` after leading spaces, if any.
fn leading_number(s: &str) -> Option<u64> {
    let t = s.trim_start();
    let n = t.bytes().take_while(u8::is_ascii_digit).count();
    t[..n].parse().ok()
}

fn compare_cells(a: &str, b: &str, mode: SortMode) -> Ordering {
    match mode {
        SortMode::Natural => natural_cmp(a, b),
        SortMode::LeadingNumber => match (leading_number(a), leading_number(b)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => natural_cmp(a, b),
        },
    }
}

fn split_digits(s: &[u8]) -> (&[u8], &[u8]) {
    let n = s.iter().take_while(|c| c.is_ascii_digit()).count();
    s.split_at(n)
}

fn trim_zeros(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|&&c| c == b'0').count();
    &s[n.min(s.len().saturating_sub(1))..]
}

/// Computes the display order for `model` under `keys`: a stable multi-key
/// sort. Earlier keys dominate. Rows equal under every key keep model order.
/// Keys naming an unknown column are ignored.
pub fn sort_order(model: &TableModel, keys: &[SortKey]) -> Vec<usize> {
    let resolved: Vec<(usize, SortDirection, SortMode)> = keys
        .iter()
        .filter_map(|k| {
            model
                .columns
                .iter()
                .position(|c| c.id == k.column)
                .map(|col| (col, k.direction, model.columns[col].sort_mode))
        })
        .collect();
    let mut order: Vec<usize> = (0..model.rows.len()).collect();
    if resolved.is_empty() {
        return order;
    }
    order.sort_by(|&a, &b| compare_rows(&model.rows[a], &model.rows[b], &resolved));
    order
}

/// Compares two rows under resolved `(column index, direction, mode)` keys.
fn compare_rows(a: &[String], b: &[String], keys: &[(usize, SortDirection, SortMode)]) -> Ordering {
    for &(col, dir, mode) in keys {
        let ca = a.get(col).map(String::as_str).unwrap_or("");
        let cb = b.get(col).map(String::as_str).unwrap_or("");
        let ord = compare_cells(ca, cb, mode);
        let ord = match dir {
            SortDirection::Ascending => ord,
            SortDirection::Descending => ord.reverse(),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Computes the sort keys after a click on `column`'s header.
///
/// A plain click makes `column` the only key: ascending first, then toggling.
/// With `extend` (shift-click) the column is appended as a lower-priority key,
/// or toggled in place when already a key.
pub fn next_sort(current: &[SortKey], column: &str, extend: bool) -> Vec<SortKey> {
    let existing = current.iter().position(|k| k.column == column);
    if extend {
        let mut keys = current.to_vec();
        match existing {
            Some(i) => keys[i].direction = keys[i].direction.flipped(),
            None => keys.push(SortKey::new(column, SortDirection::Ascending)),
        }
        keys
    } else {
        let direction = match existing {
            Some(0) => current[0].direction.flipped(),
            _ => SortDirection::Ascending,
        };
        vec![SortKey::new(column, direction)]
    }
}

/// Moves a display position for a navigation key. `None` when the key is not
/// a navigation key. `page` is the number of rows per page.
fn nav_target(code: &KeyCode, pos: Option<usize>, len: usize, page: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len - 1;
    match code {
        KeyCode::ArrowDown => Some(pos.map_or(0, |p| (p + 1).min(last))),
        KeyCode::ArrowUp => Some(pos.map_or(0, |p| p.saturating_sub(1))),
        KeyCode::PageDown => Some(pos.map_or(0, |p| (p + page).min(last))),
        KeyCode::PageUp => Some(pos.map_or(0, |p| p.saturating_sub(page))),
        KeyCode::Home => Some(0),
        KeyCode::End => Some(last),
        _ => None,
    }
}

impl Ui {
    /// Emits a data table with sortable column headers, single row selection
    /// and a virtualized scroll region of `height` logical pixels.
    ///
    /// Only rows intersecting the scroll region are drawn and registered as
    /// widgets. Clicking a sortable header (shift-click to add a secondary key)
    /// updates `state.sort` and the display order. Clicking a row selects it.
    /// When the table has focus, arrow keys, Page Up/Down, Home and End move
    /// the selection and Enter activates it. The returned [`TableResponse`]
    /// reports what changed this frame.
    pub fn table(
        &mut self,
        label: &str,
        model: &TableModel,
        state: &mut TableState,
        height: f32,
    ) -> TableResponse {
        let mut response = TableResponse::default();
        state.ensure_order(model);
        let n = state.order.len();
        let table_id = self.hash_id(label);

        let table_w = self.table_header(label, table_id, model, state, &mut response);
        let has_filters = model.columns.iter().any(|c| c.filterable);
        if has_filters {
            self.table_filter_row(label, table_id, model, state, &mut response);
        }
        // Rows after the header row, and after the filter row when there is one.
        let first_row_index = if has_filters { 3 } else { 2 };

        // Rows share one height so scrolling, hit tests and virtualization stay O(1). The height
        // fits the cell that wraps to the most lines.
        let ncols = model.columns.len().max(1);
        let col_w = table_w / ncols as f32;
        let text_w = (col_w - CELL_PAD_X * self.scale).max(1.0);
        let font_size = self.theme.font_px(TextRole::Body, 14.0, self.scale);
        let lines = self.table_row_lines(model, state, text_w, font_size);
        let row_h = self.row_height(TextRole::Body, TABLE_ROW_HEIGHT)
            + (lines - 1) as f32 * font_size * CELL_LINE_HEIGHT;
        let content_h = n as f32 * row_h;

        // Keyboard: move selection before the scroll container reads its offset.
        let focused = self.focused == Some(table_id);
        if focused {
            let page = ((height / row_h) as usize).max(1);
            let mut moved_to: Option<usize> = None;
            let mut enter = false;
            for event in &self.events {
                if let InputEvent::KeyDown { code, .. } = event {
                    let pos = moved_to.or_else(|| {
                        state
                            .selected
                            .and_then(|s| state.order.iter().position(|&r| r == s))
                    });
                    if let Some(t) = nav_target(code, pos, n, page) {
                        moved_to = Some(t);
                    } else if *code == KeyCode::Enter {
                        enter = true;
                    }
                }
            }
            if let Some(pos) = moved_to {
                let row = state.order[pos];
                if state.selected != Some(row) {
                    state.selected = Some(row);
                    response.selection_changed = Some(row);
                }
                let sc = self.scroll_states.entry(table_id).or_default();
                sc.container_height = height;
                sc.content_height = content_h;
                let top = pos as f32 * row_h;
                if top < sc.offset {
                    sc.offset = top;
                } else if top + row_h > sc.offset + height {
                    sc.offset = top + row_h - height;
                }
                sc.clamp_offset();
            }
            if enter {
                response.activated = state.selected;
            }
        }
        // Pre-size so wheel clamping in `begin_scroll` sees the real extent.
        let sc = self.scroll_states.entry(table_id).or_default();
        sc.content_height = content_h;
        sc.container_height = height;

        let widget_idx = self.widgets.len();
        let scroll_id = self.begin_scroll(label, height);
        debug_assert_eq!(scroll_id, table_id);
        let body = self.widgets[widget_idx].rect;
        let offset = self.scroll_states[&table_id].offset;
        {
            let w = &mut self.widgets[widget_idx];
            w.value = Some(format!("{} rows", n));
            w.role = Some(A11yRole::Table);
            // The header row counts, so a screen reader hears the full size
            // although only the visible rows are mirrored.
            w.state.row_count = Some(n as u32 + first_row_index - 1);
            w.state.focused = self.focused == Some(table_id);
        }

        // Row click: one exact hit test against the body, not per-row touch rects.
        let mut clicked_pos: Option<usize> = None;
        for event in &self.events {
            if let InputEvent::PointerDown(ev) = event {
                if ev.button == Some(PointerButton::Left) && body.contains(ev.pos) {
                    let pos = ((ev.pos.y - body.y + offset) / row_h) as usize;
                    if pos < n {
                        clicked_pos = Some(pos);
                    }
                }
            }
        }
        if let Some(pos) = clicked_pos {
            let row = state.order[pos];
            self.focused = Some(table_id);
            self.widgets[widget_idx].state.focused = true;
            if state.selected != Some(row) {
                state.selected = Some(row);
                response.selection_changed = Some(row);
            }
        }

        // Virtualization: draw only rows that intersect the body.
        let first = (offset / row_h) as usize;
        let last = (((offset + body.h) / row_h).ceil() as usize).min(n);
        let clip = self.effective_clip();
        let text_color = self.theme.colors.text;
        let primary = self.theme.colors.primary;
        let surface = self.theme.colors.surface;
        for pos in first..last {
            let row = state.order[pos];
            let y = body.y - offset + pos as f32 * row_h;
            let rect = Rect::new(body.x, y, body.w, row_h);
            let selected = state.selected == Some(row);
            let color = if selected {
                Color::rgba(primary.r, primary.g, primary.b, 0.25)
            } else if pos % 2 == 1 {
                Color::rgba(surface.r, surface.g, surface.b, 0.6)
            } else {
                Color::rgba(0.0, 0.0, 0.0, 0.0)
            };
            if color.a > 0.0 {
                self.batch.push_quad(
                    Quad {
                        rect,
                        uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                        color,
                        flags: 0,
                    },
                    Material::Solid,
                    clip,
                );
            }
            let cells = &model.rows[row];
            for (c, cell) in cells.iter().enumerate().take(ncols) {
                let cell_rect = Rect::new(body.x + c as f32 * col_w, y, col_w, row_h);
                // The run rect is one slot tall so the first baseline matches a single-line
                // row. The renderer advances later lines by 1.4 x the font size.
                let slot_h = self.row_height(TextRole::Body, TABLE_ROW_HEIGHT);
                let cell_style = self.theme.text_styles.body.clone();
                let wrapped =
                    self.wrap_cell(cell, &cell_style, text_w, font_size, TABLE_MAX_CELL_LINES);
                self.batch.text_runs.push(TextRun {
                    style: self.theme.text_styles.body.clone(),
                    rect: Rect::new(cell_rect.x + 6.0, cell_rect.y, cell_rect.w - 12.0, slot_h),
                    text: wrapped.join("\n"),
                    color: text_color,
                    font_size,
                    clip: self.merge_clip(Some(cell_rect)),
                });
            }
            self.push_id(row);
            let id = self.hash_id("row");
            self.widgets.push(WidgetInfo {
                id,
                role: Some(A11yRole::Row),
                parent: Some(table_id),
                kind: WidgetKind::Group,
                label: cells.join(", "),
                value: None,
                rect,
                state: A11yState {
                    selected,
                    // One-based, after the header row and the filter row.
                    row_index: Some(pos as u32 + first_row_index),
                    ..A11yState::default()
                },
            });
            for (c, cell) in cells.iter().enumerate().take(ncols) {
                self.push_id(c);
                let cell_id = self.hash_id("cell");
                self.pop_id();
                self.push_a11y_node(WidgetInfo {
                    id: cell_id,
                    role: Some(A11yRole::Cell),
                    parent: Some(id),
                    kind: WidgetKind::Label,
                    label: cell.clone(),
                    value: None,
                    rect: Rect::new(body.x + c as f32 * col_w, y, col_w, row_h),
                    state: A11yState::default(),
                });
            }
            self.pop_id();
        }

        // Advance the inner layout past all rows so `end_scroll` measures the
        // full content height and draws the scrollbar for it.
        self.layout.cursor.y += content_h;
        self.end_scroll();
        response
    }

    /// Draws the filter row under the header: one text input per filterable
    /// column. An input submits on Enter or when it loses focus, never per
    /// keystroke, and reports the full filter set in `response.filter_request`.
    /// Rows are never filtered here: the server applies the filters.
    fn table_filter_row(
        &mut self,
        label: &str,
        table_id: u64,
        model: &TableModel,
        state: &mut TableState,
        response: &mut TableResponse,
    ) {
        let rect = self.layout.next_rect(TABLE_FILTER_HEIGHT * self.scale);
        self.push_id(label);
        let row_id = self.hash_id("filter-row");
        self.pop_id();
        self.push_a11y_node(WidgetInfo {
            id: row_id,
            role: Some(A11yRole::Row),
            parent: Some(table_id),
            kind: WidgetKind::Group,
            label: "Column filters".to_string(),
            value: None,
            rect,
            state: A11yState {
                row_index: Some(2),
                ..A11yState::default()
            },
        });
        let ncols = model.columns.len().max(1);
        let col_w = rect.w / ncols as f32;

        // Take the echoed text into inputs that are not being edited.
        let dirty = std::mem::take(&mut state.filters_dirty);
        let mut focus_now: Option<String> = None;
        let mut enter = false;
        let mut submit: Option<String> = None;
        let mut submit_now: Option<(String, String)> = None;
        for (c, col) in model.columns.iter().enumerate() {
            let cell = Rect::new(rect.x + c as f32 * col_w, rect.y, col_w, rect.h);
            self.push_id(label);
            self.push_id("filter-cell");
            let cell_id = self.hash_id(&col.id);
            self.pop_id();
            self.pop_id();
            self.push_a11y_node(WidgetInfo {
                id: cell_id,
                role: Some(A11yRole::Cell),
                parent: Some(row_id),
                kind: WidgetKind::Group,
                label: String::new(),
                value: None,
                rect: cell,
                state: A11yState::default(),
            });
            if !col.filterable {
                continue;
            }
            let echoed = state
                .filters
                .iter()
                .find(|f| f.column == col.id)
                .map_or("", |f| f.value.as_str());
            let mut buffer = state
                .filter_buffers
                .remove(&col.id)
                .unwrap_or_else(|| TextBuffer::new(echoed));
            self.push_id(label);
            self.push_id("filter");
            self.push_id(&col.id);
            let input_id = self.hash_id(&format!("Filter {}", col.label));
            self.pop_id();
            self.pop_id();
            self.pop_id();
            if let Some(options) = &col.filter_options {
                let shown = state
                    .requested
                    .iter()
                    .find(|f| f.column == col.id)
                    .map_or(echoed, |f| f.value.as_str())
                    .to_string();
                if let Some(value) =
                    self.table_filter_select(label, cell, cell_id, col, options, shown)
                {
                    submit_now = Some((col.id.clone(), value));
                }
                continue;
            }
            let was_focused = self.focused == Some(input_id);
            if dirty && !was_focused {
                buffer.set_text(echoed);
            }
            if was_focused {
                enter |= self.events.iter().any(
                    |e| matches!(e, InputEvent::KeyDown { code, .. } if *code == KeyCode::Enter),
                );
            }
            self.push_id(label);
            self.push_id("filter");
            self.push_id(&col.id);
            let widget_idx = self.widgets.len();
            self.text_input_in_rect(
                Rect::new(cell.x + 2.0, cell.y, cell.w - 4.0, cell.h),
                &format!("Filter {}", col.label),
                &mut buffer,
                "Filter",
                false,
                false,
            );
            self.pop_id();
            self.pop_id();
            self.pop_id();
            self.widgets[widget_idx].parent = Some(cell_id);
            if self.focused == Some(self.widgets[widget_idx].id) {
                focus_now = Some(col.id.clone());
                if enter {
                    submit = Some(col.id.clone());
                }
            }
            state.filter_buffers.insert(col.id.clone(), buffer);
        }
        // Blur: the input focused last frame is not focused now.
        if let Some(prev) = state.filter_focus.take() {
            if focus_now.as_deref() != Some(prev.as_str()) && submit.is_none() {
                submit = Some(prev);
            }
        }
        state.filter_focus = focus_now;
        if let Some((column, value)) = submit_now {
            Self::submit_filter(&column, value, model, state, response);
        } else if let Some(column) = submit {
            if let Some(buffer) = state.filter_buffers.get(&column) {
                let value = buffer.text().trim().to_string();
                Self::submit_filter(&column, value, model, state, response);
            }
        }
    }

    /// Draws the select for an enumerated column. Choosing a value submits at
    /// once, since a select has no partial edit. The first, empty choice
    /// clears the column's filter.
    /// Returns the chosen value on the frame it changes.
    fn table_filter_select(
        &mut self,
        label: &str,
        cell: Rect,
        cell_id: u64,
        col: &TableColumn,
        options: &[String],
        mut value: String,
    ) -> Option<String> {
        let mut choices = Vec::with_capacity(options.len() + 1);
        choices.push(String::new());
        choices.extend(options.iter().cloned());
        self.push_id(label);
        self.push_id("filter");
        self.push_id(&col.id);
        let widget_idx = self.widgets.len();
        let changed = self.select_in_rect(
            Rect::new(cell.x + 2.0, cell.y, cell.w - 4.0, cell.h),
            &format!("Filter {}", col.label),
            &choices,
            &mut value,
        );
        self.pop_id();
        self.pop_id();
        self.pop_id();
        self.widgets[widget_idx].parent = Some(cell_id);
        changed.then_some(value)
    }

    /// Builds the full filter set after the input for `column` was submitted.
    /// Sets `response.filter_request` when the text differs from the set last
    /// requested. The echoed filters stay as they are until the server echoes.
    fn submit_filter(
        column: &str,
        value: String,
        model: &TableModel,
        state: &mut TableState,
        response: &mut TableResponse,
    ) {
        let current = state
            .requested
            .iter()
            .find(|f| f.column == column)
            .map_or("", |f| f.value.as_str());
        if current == value {
            return;
        }
        let keys: Vec<FilterKey> = model
            .columns
            .iter()
            .filter(|c| c.filterable)
            .filter_map(|c| {
                let v = if c.id == column {
                    value.clone()
                } else {
                    state
                        .requested
                        .iter()
                        .find(|f| f.column == c.id)
                        .map(|f| f.value.clone())
                        .unwrap_or_default()
                };
                (!v.is_empty()).then(|| FilterKey {
                    column: c.id.clone(),
                    value: v,
                })
            })
            .collect();
        state.requested = keys.clone();
        response.filter_request = Some(keys);
    }

    /// Draws the column header strip and handles header clicks.
    fn table_header(
        &mut self,
        label: &str,
        table_id: u64,
        model: &TableModel,
        state: &mut TableState,
        response: &mut TableResponse,
    ) -> f32 {
        let rect = self
            .layout
            .next_rect(self.row_height(TextRole::Heading, TABLE_HEADER_HEIGHT));
        self.push_id(label);
        let header_id = self.hash_id("header-row");
        self.pop_id();
        self.push_a11y_node(WidgetInfo {
            id: header_id,
            role: Some(A11yRole::Row),
            parent: Some(table_id),
            kind: WidgetKind::Group,
            label: "Column headers".to_string(),
            value: None,
            rect,
            state: A11yState {
                row_index: Some(1),
                ..A11yState::default()
            },
        });
        let ncols = model.columns.len().max(1);
        let col_w = rect.w / ncols as f32;
        let font_size = self.theme.font_px(TextRole::Heading, 14.0, self.scale);
        let clip = self.effective_clip();
        self.batch.push_quad(
            Quad {
                rect,
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: self.theme.colors.surface,
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        let mut click: Option<(usize, bool)> = None;
        for (c, col) in model.columns.iter().enumerate() {
            let cell = Rect::new(rect.x + c as f32 * col_w, rect.y, col_w, rect.h);
            self.push_id(label);
            self.push_id("header");
            let id = self.hash_id(&col.id);
            self.pop_id();
            self.pop_id();
            let sorted = state.sort.iter().find(|k| k.column == col.id);
            let mut title = col.label.clone();
            if let Some(k) = sorted {
                title.push_str(match k.direction {
                    SortDirection::Ascending => " ^",
                    SortDirection::Descending => " v",
                });
            }
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.heading.clone(),
                rect: Rect::new(cell.x + 6.0, cell.y, cell.w - 12.0, cell.h),
                text: title,
                color: self.theme.colors.text,
                font_size,
                clip: self.merge_clip(Some(cell)),
            });
            if col.sortable {
                for event in &self.events {
                    match event {
                        InputEvent::PointerDown(ev)
                            if ev.button == Some(PointerButton::Left) && cell.contains(ev.pos) =>
                        {
                            click = Some((c, ev.modifiers.shift));
                        }
                        InputEvent::KeyDown { code, modifiers }
                            if *code == KeyCode::Enter && self.focused == Some(id) =>
                        {
                            click = Some((c, modifiers.shift));
                        }
                        _ => {}
                    }
                }
            }
            let value = sorted.map(|k| match k.direction {
                SortDirection::Ascending => "ascending".to_string(),
                SortDirection::Descending => "descending".to_string(),
            });
            self.widgets.push(WidgetInfo {
                id,
                role: Some(A11yRole::ColumnHeader),
                parent: Some(header_id),
                kind: if col.sortable {
                    WidgetKind::Button
                } else {
                    WidgetKind::Label
                },
                label: col.label.clone(),
                value,
                rect: cell,
                state: A11yState {
                    focused: self.focused == Some(id),
                    sort: col.sortable.then_some(match sorted.map(|k| k.direction) {
                        Some(SortDirection::Ascending) => A11ySort::Ascending,
                        Some(SortDirection::Descending) => A11ySort::Descending,
                        None => A11ySort::None,
                    }),
                    ..A11yState::default()
                },
            });
        }
        if let Some((c, extend)) = click {
            let keys = next_sort(&state.sort, &model.columns[c].id, extend);
            if !state.server_sorted {
                state.sort = keys.clone();
                state.reorder(model);
            }
            response.sort_request = Some(keys);
        }
        rect.w
    }

    /// Line count of the tallest cell in the table at `text_w`, at least 1. Measured once per
    /// model, width and font size, then cached in `state`.
    fn table_row_lines(
        &self,
        model: &TableModel,
        state: &mut TableState,
        text_w: f32,
        font_size: f32,
    ) -> usize {
        let body = self.theme.text_styles.body.clone();
        let font_key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            self.font_registry().borrow().generation().hash(&mut h);
            body.hash(&mut h);
            h.finish()
        };
        let key = (
            model.rows.len(),
            text_w.to_bits(),
            font_size.to_bits(),
            font_key,
        );
        if let Some((n, w, f, k, lines)) = state.wrap_cache {
            if (n, w, f, k) == key {
                return lines;
            }
        }
        let lines = model
            .rows
            .iter()
            .flatten()
            .map(|cell| {
                self.wrap_cell(cell, &body, text_w, font_size, TABLE_MAX_CELL_LINES)
                    .len()
            })
            .max()
            .unwrap_or(1)
            .max(1);
        state.wrap_cache = Some((key.0, key.1, key.2, key.3, lines));
        lines
    }

    /// Greedy word wrap of `text` to lines no wider than `max_w`, shaped in `style` so the
    /// wrap agrees with the drawn width. A word wider than a line breaks between characters.
    /// Text that needs more than `max_lines` lines ends its last line in an explicit `...`.
    pub(super) fn wrap_cell(
        &self,
        text: &str,
        style: &TextStyle,
        max_w: f32,
        font_size: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let width = |s: &str| self.text_width(s, style, font_size);
        let mut lines: Vec<String> = Vec::new();
        let mut line = String::new();
        let mut truncated = false;
        'words: for word in text.split_whitespace() {
            if line.is_empty() {
                if width(word) <= max_w {
                    line.push_str(word);
                    continue;
                }
            } else {
                let joined = format!("{line} {word}");
                if width(&joined) <= max_w {
                    line = joined;
                    continue;
                }
                lines.push(std::mem::take(&mut line));
            }
            for c in word.chars() {
                if !line.is_empty() {
                    let mut grown = line.clone();
                    grown.push(c);
                    if width(&grown) > max_w {
                        lines.push(std::mem::take(&mut line));
                    }
                }
                if lines.len() >= max_lines {
                    truncated = true;
                    break 'words;
                }
                line.push(c);
            }
        }
        if !line.is_empty() || lines.is_empty() {
            lines.push(line);
        }
        if lines.len() > max_lines {
            lines.truncate(max_lines);
            truncated = true;
        }
        if truncated {
            if let Some(last) = lines.last_mut() {
                while !last.is_empty() && width(&format!("{last}...")) > max_w {
                    last.pop();
                }
                last.push_str("...");
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wham_core::input::{Modifiers, PointerEvent};
    use wham_core::theme::Theme;
    use wham_core::types::Vec2;

    fn model(rows: &[&[&str]]) -> TableModel {
        TableModel {
            columns: vec![
                TableColumn::new("a", "A", true),
                TableColumn::new("b", "B", true),
                TableColumn::new("c", "C", false),
            ],
            rows: rows
                .iter()
                .map(|r| r.iter().map(|s| s.to_string()).collect())
                .collect(),
        }
    }

    fn asc(c: &str) -> SortKey {
        SortKey::new(c, SortDirection::Ascending)
    }

    fn desc(c: &str) -> SortKey {
        SortKey::new(c, SortDirection::Descending)
    }

    #[test]
    fn natural_cmp_orders_numbers_by_value() {
        assert_eq!(natural_cmp("2 days", "10 days"), Ordering::Less);
        assert_eq!(natural_cmp("PO-1042-1", "PO-1042-1"), Ordering::Equal);
        assert_eq!(natural_cmp("PO-9", "PO-10"), Ordering::Less);
        assert_eq!(natural_cmp("007", "7"), Ordering::Equal);
        assert_eq!(natural_cmp("abc", "ABD"), Ordering::Less);
        assert_eq!(natural_cmp("", "a"), Ordering::Less);
    }

    #[test]
    fn sort_ascending_and_descending() {
        let m = model(&[&["b", "", ""], &["a", "", ""], &["c", "", ""]]);
        assert_eq!(sort_order(&m, &[asc("a")]), vec![1, 0, 2]);
        assert_eq!(sort_order(&m, &[desc("a")]), vec![2, 0, 1]);
        assert_eq!(sort_order(&m, &[]), vec![0, 1, 2]);
    }

    #[test]
    fn leading_number_mode_ignores_suffix() {
        let mut m = model(&[&["1 (also 3)", "9", ""], &["1", "5", ""], &["2", "1", ""]]);
        m.columns[0] = TableColumn::new("a", "A", true).with_sort_mode(SortMode::LeadingNumber);
        // Group 1 rows tie on the first key, so the second key decides.
        assert_eq!(sort_order(&m, &[asc("a"), asc("b")]), vec![1, 0, 2]);
        assert_eq!(sort_order(&m, &[asc("a"), desc("b")]), vec![0, 1, 2]);
    }

    #[test]
    fn sort_is_stable_and_multi_key() {
        let m = model(&[
            &["1", "9", "r0"],
            &["2", "1", "r1"],
            &["1", "3", "r2"],
            &["1", "3", "r3"],
            &["2", "1", "r4"],
        ]);
        // Primary a asc, secondary b desc. Ties (rows 2/3 and 1/4) keep model order.
        assert_eq!(sort_order(&m, &[asc("a"), desc("b")]), vec![0, 2, 3, 1, 4]);
        // Single key leaves ties in model order.
        assert_eq!(sort_order(&m, &[asc("a")]), vec![0, 2, 3, 1, 4]);
        // Unknown column is ignored.
        assert_eq!(sort_order(&m, &[asc("zzz")]), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn next_sort_cycles_and_extends() {
        let k = next_sort(&[], "a", false);
        assert_eq!(k, vec![asc("a")]);
        let k = next_sort(&k, "a", false);
        assert_eq!(k, vec![desc("a")]);
        let k = next_sort(&k, "b", false);
        assert_eq!(k, vec![asc("b")]);
        let k = next_sort(&k, "a", true);
        assert_eq!(k, vec![asc("b"), asc("a")]);
        let k = next_sort(&k, "a", true);
        assert_eq!(k, vec![asc("b"), desc("a")]);
    }

    #[test]
    fn nav_target_clamps() {
        assert_eq!(nav_target(&KeyCode::ArrowDown, None, 5, 3), Some(0));
        assert_eq!(nav_target(&KeyCode::ArrowDown, Some(4), 5, 3), Some(4));
        assert_eq!(nav_target(&KeyCode::ArrowUp, Some(0), 5, 3), Some(0));
        assert_eq!(nav_target(&KeyCode::PageDown, Some(1), 5, 3), Some(4));
        assert_eq!(nav_target(&KeyCode::End, Some(0), 5, 3), Some(4));
        assert_eq!(nav_target(&KeyCode::Tab, Some(0), 5, 3), None);
        assert_eq!(nav_target(&KeyCode::Home, None, 0, 3), None);
    }

    fn ui() -> Ui {
        Ui::new(800.0, 600.0, Theme::default_light())
    }

    fn frame(
        ui: &mut Ui,
        events: Vec<InputEvent>,
        m: &TableModel,
        s: &mut TableState,
    ) -> TableResponse {
        ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
        let r = ui.table("grid", m, s, 120.0);
        ui.end_frame();
        r
    }

    fn click(x: f32, y: f32) -> Vec<InputEvent> {
        vec![InputEvent::PointerDown(PointerEvent {
            pos: Vec2::new(x, y),
            button: Some(PointerButton::Left),
            modifiers: Modifiers::default(),
        })]
    }

    fn key(code: KeyCode) -> Vec<InputEvent> {
        vec![InputEvent::KeyDown {
            code,
            modifiers: Modifiers::default(),
        }]
    }

    fn rows(n: usize) -> TableModel {
        let mut m = model(&[]);
        m.rows = (0..n)
            .map(|i| vec![format!("{}", n - i), "x".into(), "y".into()])
            .collect();
        m
    }

    #[test]
    fn header_click_requests_sort_and_reorders() {
        let m = rows(5);
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        // Header strip starts at (24, 24); first column spans x 24..(24+752/3).
        let r = frame(&mut u, click(40.0, 40.0), &m, &mut s);
        assert_eq!(r.sort_request, Some(vec![asc("a")]));
        assert_eq!(s.order(), &[4, 3, 2, 1, 0]);
        let r = frame(&mut u, click(40.0, 40.0), &m, &mut s);
        assert_eq!(r.sort_request, Some(vec![desc("a")]));
        assert_eq!(s.order(), &[0, 1, 2, 3, 4]);
        // Non-sortable third column does nothing.
        let r = frame(&mut u, click(700.0, 40.0), &m, &mut s);
        assert_eq!(r.sort_request, None);
    }

    #[test]
    fn server_sorted_header_click_requests_without_reordering() {
        let m = rows(5);
        let mut s = TableState::server_sorted();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        let r = frame(&mut u, click(40.0, 40.0), &m, &mut s);
        assert_eq!(r.sort_request, Some(vec![asc("a")]));
        assert_eq!(s.order(), &[0, 1, 2, 3, 4]);
        assert!(s.sort.is_empty());
    }

    #[test]
    fn server_sorted_indicator_follows_the_echo() {
        let m = rows(5);
        let mut s = TableState::server_sorted();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        let indicator = |u: &Ui, col: &str| {
            u.widgets()
                .iter()
                .find(|w| w.role == Some(A11yRole::ColumnHeader) && w.label == col)
                .and_then(|w| w.value.clone())
        };
        assert_eq!(indicator(&u, "A"), None);
        // The request is ascending on a, the server echoes descending on b.
        let r = frame(&mut u, click(40.0, 40.0), &m, &mut s);
        assert_eq!(r.sort_request, Some(vec![asc("a")]));
        s.set_echoed_sort(vec![desc("b")]);
        frame(&mut u, vec![], &m, &mut s);
        assert_eq!(indicator(&u, "B").as_deref(), Some("descending"));
        assert_eq!(indicator(&u, "A"), None);
        // A repeat click on a asks for ascending: the echo has no sort on a.
        let r = frame(&mut u, click(40.0, 40.0), &m, &mut s);
        assert_eq!(r.sort_request, Some(vec![asc("a")]));
        // Once the echo is ascending on a, a repeat click asks for descending.
        s.set_echoed_sort(vec![asc("a")]);
        let r = frame(&mut u, click(40.0, 40.0), &m, &mut s);
        assert_eq!(r.sort_request, Some(vec![desc("a")]));
        assert_eq!(s.order(), &[0, 1, 2, 3, 4]);
    }

    #[test]
    fn row_click_selects_and_focuses() {
        let m = rows(5);
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        // Body starts at y = 24 + 32 + 10 = 66. Row 2 spans y 122..150.
        let r = frame(&mut u, click(100.0, 130.0), &m, &mut s);
        assert_eq!(r.selection_changed, Some(2));
        assert_eq!(s.selected, Some(2));
        // Clicking the same row again reports no change.
        let r = frame(&mut u, click(100.0, 130.0), &m, &mut s);
        assert_eq!(r.selection_changed, None);
        let sel = u.widgets().iter().filter(|w| w.state.selected).count();
        assert_eq!(sel, 1);
    }

    #[test]
    fn selection_follows_model_row_through_sort() {
        let m = rows(5);
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        frame(&mut u, click(100.0, 70.0), &m, &mut s);
        assert_eq!(s.selected, Some(0));
        frame(&mut u, click(40.0, 40.0), &m, &mut s); // sort a asc
        assert_eq!(s.selected, Some(0));
    }

    #[test]
    fn arrow_keys_move_selection_and_enter_activates() {
        let m = rows(50);
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        frame(&mut u, click(100.0, 70.0), &m, &mut s);
        let r = frame(&mut u, key(KeyCode::ArrowDown), &m, &mut s);
        assert_eq!(r.selection_changed, Some(1));
        let r = frame(&mut u, key(KeyCode::ArrowDown), &m, &mut s);
        assert_eq!(r.selection_changed, Some(2));
        let r = frame(&mut u, key(KeyCode::ArrowUp), &m, &mut s);
        assert_eq!(r.selection_changed, Some(1));
        let r = frame(&mut u, key(KeyCode::Enter), &m, &mut s);
        assert_eq!(r.activated, Some(1));
        let r = frame(&mut u, key(KeyCode::End), &m, &mut s);
        assert_eq!(r.selection_changed, Some(49));
        let id = u.focused_id().unwrap();
        assert!(
            u.scroll_states[&id].offset > 0.0,
            "selection scrolled into view"
        );
    }

    #[test]
    fn keys_ignored_without_focus() {
        let m = rows(5);
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        let r = frame(&mut u, key(KeyCode::ArrowDown), &m, &mut s);
        assert_eq!(r, TableResponse::default());
        assert_eq!(s.selected, None);
    }

    #[test]
    fn only_visible_rows_are_drawn_and_registered() {
        let m = rows(1000);
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        // 120px body / 28px rows = at most 5 rows, times 3 cells, plus 3 header runs.
        assert!(u.batch().text_runs.len() <= 5 * 3 + 3);
        let rows_reg = u
            .widgets()
            .iter()
            .filter(|w| w.kind == WidgetKind::Group)
            .count();
        assert!(rows_reg <= 5);
        let id = u
            .widgets()
            .iter()
            .find(|w| w.kind == WidgetKind::ScrollContainer)
            .unwrap()
            .id;
        assert!(u.scroll_states[&id].content_height >= 1000.0 * TABLE_ROW_HEIGHT);
    }

    #[test]
    fn registers_header_widgets_with_sort_value() {
        let m = rows(3);
        let mut s = TableState::new();
        s.sort = vec![desc("a")];
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        let h = u.widgets().iter().find(|w| w.label == "A").unwrap();
        assert_eq!(h.kind, WidgetKind::Button);
        assert_eq!(h.value.as_deref(), Some("descending"));
        let c = u.widgets().iter().find(|w| w.label == "C").unwrap();
        assert_eq!(c.kind, WidgetKind::Label);
    }

    fn filter_model(n: usize) -> TableModel {
        let mut m = rows(n);
        m.columns = vec![
            TableColumn::new("a", "A", true).with_filterable(true),
            TableColumn::new("b", "B", true).with_filterable(true),
            TableColumn::new("c", "C", false),
        ];
        m
    }

    fn center_of(u: &Ui, label: &str) -> (f32, f32) {
        let r = u.widgets().iter().find(|w| w.label == label).unwrap().rect;
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    fn click_up_down(x: f32, y: f32) -> Vec<InputEvent> {
        let ev = PointerEvent {
            pos: Vec2::new(x, y),
            button: Some(PointerButton::Left),
            modifiers: Modifiers::default(),
        };
        vec![InputEvent::PointerDown(ev), InputEvent::PointerUp(ev)]
    }

    fn typed(text: &str) -> Vec<InputEvent> {
        vec![InputEvent::TextInput(wham_core::input::TextInputEvent {
            text: text.to_string(),
        })]
    }

    fn focus_filter(u: &mut Ui, label: &str, m: &TableModel, s: &mut TableState) {
        let (x, y) = center_of(u, label);
        frame(u, click_up_down(x, y), m, s);
    }

    #[test]
    fn filterable_columns_get_controls_and_others_none() {
        let m = filter_model(3);
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        let inputs: Vec<&str> = u
            .widgets()
            .iter()
            .filter(|w| w.kind == WidgetKind::TextInput)
            .map(|w| w.label.as_str())
            .collect();
        assert_eq!(inputs, ["Filter A", "Filter B"]);
        // No filterable column, no filter row.
        let plain = rows(3);
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &plain, &mut s);
        assert!(u.widgets().iter().all(|w| w.kind != WidgetKind::TextInput));
    }

    #[test]
    fn editing_a_filter_requests_on_enter_and_leaves_rows_alone() {
        let m = filter_model(5);
        let before = m.rows.clone();
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        focus_filter(&mut u, "Filter A", &m, &mut s);
        // Typing alone does not submit.
        let r = frame(&mut u, typed("PO"), &m, &mut s);
        assert_eq!(r.filter_request, None);
        let r = frame(&mut u, key(KeyCode::Enter), &m, &mut s);
        assert_eq!(r.filter_request, Some(vec![FilterKey::new("a", "PO")]));
        assert_eq!(m.rows, before);
        assert_eq!(s.order(), &[0, 1, 2, 3, 4]);
        let drawn = u
            .widgets()
            .iter()
            .filter(|w| w.role == Some(A11yRole::Row))
            .count();
        assert_eq!(drawn, 5, "every data row is still drawn");
        // Enter again with the same text asks for nothing.
        let r = frame(&mut u, key(KeyCode::Enter), &m, &mut s);
        assert_eq!(r.filter_request, None);
    }

    #[test]
    fn blur_submits_the_full_filter_set_and_empty_removes() {
        let m = filter_model(5);
        let mut s = TableState::new();
        s.set_echoed_filters(vec![FilterKey::new("b", "x")]);
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        // The echoed value shows in its input.
        let b = u.widgets().iter().find(|w| w.label == "Filter B").unwrap();
        assert_eq!(b.value.as_deref(), Some("x"));
        focus_filter(&mut u, "Filter A", &m, &mut s);
        frame(&mut u, typed("PO"), &m, &mut s);
        // Focus moves to the other filter: blur submits A with B kept.
        let (x, y) = center_of(&u, "Filter B");
        let r = frame(&mut u, click_up_down(x, y), &m, &mut s);
        let r2 = frame(&mut u, vec![], &m, &mut s);
        let req = r.filter_request.or(r2.filter_request);
        assert_eq!(
            req,
            Some(vec![FilterKey::new("a", "PO"), FilterKey::new("b", "x")])
        );
        // Clearing B and pressing Enter removes only B's filter.
        let sel_all = vec![InputEvent::KeyDown {
            code: KeyCode::A,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        }];
        frame(&mut u, sel_all, &m, &mut s);
        frame(&mut u, key(KeyCode::Backspace), &m, &mut s);
        let r = frame(&mut u, key(KeyCode::Enter), &m, &mut s);
        assert_eq!(r.filter_request, Some(vec![FilterKey::new("a", "PO")]));
    }

    fn enum_model(n: usize) -> TableModel {
        let mut m = rows(n);
        m.columns = vec![
            TableColumn::new("a", "A", true).with_filterable(true),
            TableColumn::new("b", "B", true).with_filter_options(&["open", "closed"]),
            TableColumn::new("c", "C", false),
        ];
        m
    }

    #[test]
    fn enumerated_column_gets_a_select_and_free_column_a_text_input() {
        let m = enum_model(3);
        let mut s = TableState::new();
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        let controls: Vec<(WidgetKind, &str)> = u
            .widgets()
            .iter()
            .filter(|w| matches!(w.kind, WidgetKind::TextInput | WidgetKind::Select))
            .map(|w| (w.kind, w.label.as_str()))
            .collect();
        assert_eq!(
            controls,
            [
                (WidgetKind::TextInput, "Filter A"),
                (WidgetKind::Select, "Filter B")
            ]
        );
    }

    #[test]
    fn choosing_a_select_value_requests_it_and_empty_clears_it() {
        let m = enum_model(5);
        let before = m.rows.clone();
        let mut s = TableState::new();
        s.set_echoed_filters(vec![FilterKey::new("a", "PO")]);
        let mut u = ui();
        frame(&mut u, vec![], &m, &mut s);
        // Open the select, move to "open", choose it.
        focus_filter(&mut u, "Filter B", &m, &mut s);
        let r = frame(&mut u, key(KeyCode::ArrowDown), &m, &mut s);
        assert_eq!(
            r.filter_request, None,
            "moving the highlight asks for nothing"
        );
        let r = frame(&mut u, key(KeyCode::Enter), &m, &mut s);
        assert_eq!(
            r.filter_request,
            Some(vec![FilterKey::new("a", "PO"), FilterKey::new("b", "open")])
        );
        assert_eq!(m.rows, before);
        assert_eq!(s.order(), &[0, 1, 2, 3, 4]);
        let drawn = u
            .widgets()
            .iter()
            .filter(|w| w.role == Some(A11yRole::Row))
            .count();
        assert_eq!(drawn, 5, "every data row is still drawn");
        let b = u.widgets().iter().find(|w| w.label == "Filter B").unwrap();
        assert_eq!(b.value.as_deref(), Some("open"));
        // Reopen and pick the empty choice: B's filter is removed.
        focus_filter(&mut u, "Filter B", &m, &mut s);
        frame(&mut u, key(KeyCode::ArrowUp), &m, &mut s);
        let r = frame(&mut u, key(KeyCode::Enter), &m, &mut s);
        assert_eq!(r.filter_request, Some(vec![FilterKey::new("a", "PO")]));
    }

    #[test]
    fn filter_row_has_its_own_a11y_row_and_shifts_row_indexes() {
        let m = filter_model(3);
        let mut s = TableState::new();
        let mut u = ui();
        u.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        u.table("grid", &m, &mut s, 120.0);
        let tree = u.end_frame();
        let table = &tree.root.children[0];
        assert_eq!(table.state.row_count, Some(3 + 2));
        let idx: Vec<_> = table.children.iter().map(|r| r.state.row_index).collect();
        assert_eq!(idx, [Some(1), Some(2), Some(3), Some(4), Some(5)]);
        let filter_row = &table.children[1];
        assert_eq!(filter_row.role, A11yRole::Row);
        assert_eq!(filter_row.children.len(), 3, "a cell per column");
        assert!(filter_row.children.iter().all(|c| c.role == A11yRole::Cell));
        let boxes: Vec<_> = filter_row
            .children
            .iter()
            .flat_map(|c| c.children.iter())
            .map(|t| (t.role, t.name.as_str()))
            .collect();
        assert_eq!(
            boxes,
            [
                (A11yRole::TextBox, "Filter A"),
                (A11yRole::TextBox, "Filter B")
            ]
        );
    }

    /// A 120-character reason, the length the 14 Oct 2026 browser run could not read.
    const PO_REASON: &str = "overdue delivery commitment: 40 of 100 motors are still on the dock and the customer expects them by Friday at noon UTC.";

    fn wrap_ui() -> (Ui, TableModel) {
        let ui = Ui::new(1400.0, 600.0, Theme::default_light());
        let m = TableModel {
            columns: vec![
                TableColumn::new("group", "Priority group", true),
                TableColumn::new("reason", "Reason", true),
                TableColumn::new("transaction", "Transaction", true),
                TableColumn::new("owner", "Owner", true),
                TableColumn::new("status", "Status", true),
                TableColumn::new("age", "Age", true),
            ],
            rows: vec![
                vec![
                    "1".into(),
                    PO_REASON.into(),
                    "PO-1042-1".into(),
                    "Dana".into(),
                    "open".into(),
                    "4 days (overdue age beyond the 48 hour commitment)".into(),
                ],
                vec![
                    "2".into(),
                    "short".into(),
                    "PO-7".into(),
                    "Lee".into(),
                    "open".into(),
                    "1 day".into(),
                ],
            ],
        };
        (ui, m)
    }

    fn wrap_frame(ui: &mut Ui, m: &TableModel, s: &mut TableState) {
        ui.begin_frame(vec![], 1400.0, 600.0, 1.0, 0.0);
        ui.table("queue", m, s, 400.0);
        ui.end_frame();
    }

    #[test]
    fn wrap_cell_keeps_every_word_and_fits_the_width() {
        assert_eq!(PO_REASON.chars().count(), 120);
        let ui = ui();
        let lines = ui.wrap_cell(
            PO_REASON,
            &TextStyle::default(),
            220.0,
            14.0,
            TABLE_MAX_CELL_LINES,
        );
        assert!(lines.len() > 1);
        assert_eq!(lines.join(" "), PO_REASON);
        for l in &lines {
            assert!(
                ui.text_width(l, &TextStyle::default(), 14.0) <= 220.0,
                "{l:?} is too wide"
            );
        }
    }

    #[test]
    fn wrap_cell_breaks_a_word_wider_than_the_line() {
        let ui = ui();
        let lines = ui.wrap_cell(
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
            &TextStyle::default(),
            50.0,
            14.0,
            8,
        );
        assert!(lines.len() > 1);
        assert_eq!(lines.concat(), "ABCDEFGHIJKLMNOPQRSTUVWXYZ");
    }

    #[test]
    fn wrap_cell_marks_truncation_with_an_ellipsis() {
        let ui = ui();
        let lines = ui.wrap_cell(PO_REASON, &TextStyle::default(), 120.0, 14.0, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].ends_with("..."));
        assert!(ui.text_width(&lines[1], &TextStyle::default(), 14.0) <= 120.0);
    }

    #[test]
    fn long_reason_wraps_at_1400px_and_rows_grow_to_fit() {
        let (mut ui, m) = wrap_ui();
        let mut s = TableState::new();
        wrap_frame(&mut ui, &m, &mut s);
        // The reason run holds the whole reason, spread over several lines.
        let run = ui
            .batch()
            .text_runs
            .iter()
            .find(|r| r.text.replace('\n', " ") == PO_REASON)
            .expect("the full 120-character reason is drawn");
        let lines = run.text.split('\n').count();
        assert!(lines >= 3, "expected a wrapped reason, got {lines} line(s)");
        // The age cell is complete too.
        assert!(ui.batch().text_runs.iter().any(|r| r
            .text
            .replace('\n', " ")
            .starts_with("4 days (overdue age")
            && r.text.replace('\n', " ").ends_with("commitment)")));
        // Row height fits the tallest cell: both rows are taller than a one-line row.
        let rows: Vec<_> = ui
            .widgets()
            .iter()
            .filter(|w| w.role == Some(A11yRole::Row) && w.state.row_index.unwrap_or(0) >= 2)
            .map(|w| w.rect.h)
            .collect();
        assert_eq!(rows.len(), 2);
        let font = 14.0;
        let want = TABLE_ROW_HEIGHT + (lines - 1) as f32 * font * 1.4;
        for h in rows {
            assert!(h >= want - 0.01, "row {h} is shorter than {want}");
        }
    }

    #[test]
    fn short_text_keeps_the_single_line_row_height() {
        let ui_m = {
            let (ui, mut m) = wrap_ui();
            m.rows.remove(0);
            (ui, m)
        };
        let (mut ui, m) = ui_m;
        let mut s = TableState::new();
        wrap_frame(&mut ui, &m, &mut s);
        let h = ui
            .widgets()
            .iter()
            .find(|w| w.role == Some(A11yRole::Row) && w.state.row_index == Some(2))
            .map(|w| w.rect.h)
            .unwrap();
        assert_eq!(h, TABLE_ROW_HEIGHT);
    }
}
