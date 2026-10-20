//! Data table widget: column headers, sort, row selection and a virtualized
//! scroll region.
//!
//! The application owns the data ([`TableModel`]) and the view state
//! ([`TableState`]). The widget draws only the rows that fit inside the scroll
//! region, so a 1,000-row table costs the same per frame as a screenful of rows.
//! Sorting is a pure function ([`sort_order`]) that yields a display order of
//! row indices. The rows themselves are never copied or reordered.

use std::cmp::Ordering;

use wham_core::batch::{Material, Quad, TextRun};
use wham_core::input::{InputEvent, KeyCode, PointerButton};
use wham_core::types::{Color, Rect};
use wham_elements::accessibility::A11yState;

use wham_elements::accessibility::{A11yRole, A11ySort};

use super::{Ui, WidgetInfo, WidgetKind};

/// Height of a data row in logical pixels.
pub const TABLE_ROW_HEIGHT: f32 = 28.0;
/// Height of the column header strip in logical pixels.
pub const TABLE_HEADER_HEIGHT: f32 = 32.0;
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
        }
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
    /// Selected row as an index into [`TableModel::rows`].
    pub selected: Option<usize>,
    /// Display order: `order[i]` is the model row drawn at position `i`.
    order: Vec<usize>,
    /// Cached tallest-cell line count: `(rows, text width bits, font size bits, lines)`.
    /// Cleared by [`TableState::reorder`], so a changed model re-measures.
    wrap_cache: Option<(usize, u32, u32, usize)>,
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

        // Rows share one height so scrolling, hit tests and virtualization stay O(1). The height
        // fits the cell that wraps to the most lines.
        let ncols = model.columns.len().max(1);
        let col_w = table_w / ncols as f32;
        let text_w = (col_w - CELL_PAD_X * self.scale).max(1.0);
        let font_size = 14.0 * self.theme.font_scale * self.scale;
        let lines = self.table_row_lines(model, state, text_w, font_size);
        let row_h =
            TABLE_ROW_HEIGHT * self.scale + (lines - 1) as f32 * font_size * CELL_LINE_HEIGHT;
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
            w.state.row_count = Some(n as u32 + 1);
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
                let slot_h = TABLE_ROW_HEIGHT * self.scale;
                let wrapped = self.wrap_cell(cell, text_w, font_size, TABLE_MAX_CELL_LINES);
                self.batch.text_runs.push(TextRun {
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
                    // One-based, after the header row.
                    row_index: Some(pos as u32 + 2),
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

    /// Draws the column header strip and handles header clicks.
    fn table_header(
        &mut self,
        label: &str,
        table_id: u64,
        model: &TableModel,
        state: &mut TableState,
        response: &mut TableResponse,
    ) -> f32 {
        let rect = self.layout.next_rect(TABLE_HEADER_HEIGHT * self.scale);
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
        let font_size = 14.0 * self.theme.font_scale * self.scale;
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
        let key = (model.rows.len(), text_w.to_bits(), font_size.to_bits());
        if let Some((n, w, f, lines)) = state.wrap_cache {
            if (n, w, f) == key {
                return lines;
            }
        }
        let lines = model
            .rows
            .iter()
            .flatten()
            .map(|cell| {
                self.wrap_cell(cell, text_w, font_size, TABLE_MAX_CELL_LINES)
                    .len()
            })
            .max()
            .unwrap_or(1)
            .max(1);
        state.wrap_cache = Some((key.0, key.1, key.2, lines));
        lines
    }

    /// Greedy word wrap of `text` to lines no wider than `max_w`, using the host's glyph
    /// advances. A word wider than a line breaks between characters. Text that needs more than
    /// `max_lines` lines ends its last line in an explicit `...`.
    pub(super) fn wrap_cell(
        &self,
        text: &str,
        max_w: f32,
        font_size: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let adv = |c: char| (self.char_advance)(c, font_size);
        let mut lines: Vec<String> = Vec::new();
        let mut line = String::new();
        let mut line_w = 0.0f32;
        let mut truncated = false;
        'words: for word in text.split_whitespace() {
            let space_w = if line.is_empty() { 0.0 } else { adv(' ') };
            let word_w: f32 = word.chars().map(adv).sum();
            if line_w + space_w + word_w <= max_w {
                if !line.is_empty() {
                    line.push(' ');
                }
                line.push_str(word);
                line_w += space_w + word_w;
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                line_w = 0.0;
            }
            for c in word.chars() {
                let w = adv(c);
                if line_w + w > max_w && !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                    line_w = 0.0;
                }
                if lines.len() >= max_lines {
                    truncated = true;
                    break 'words;
                }
                line.push(c);
                line_w += w;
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
                let dots = 3.0 * adv('.');
                while !last.is_empty() && last.chars().map(adv).sum::<f32>() + dots > max_w {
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
        let lines = ui.wrap_cell(PO_REASON, 220.0, 14.0, TABLE_MAX_CELL_LINES);
        assert!(lines.len() > 1);
        assert_eq!(lines.join(" "), PO_REASON);
        for l in &lines {
            assert!(ui.text_width(l, 14.0) <= 220.0, "{l:?} is too wide");
        }
    }

    #[test]
    fn wrap_cell_breaks_a_word_wider_than_the_line() {
        let ui = ui();
        let lines = ui.wrap_cell("ABCDEFGHIJKLMNOPQRSTUVWXYZ", 50.0, 14.0, 8);
        assert!(lines.len() > 1);
        assert_eq!(lines.concat(), "ABCDEFGHIJKLMNOPQRSTUVWXYZ");
    }

    #[test]
    fn wrap_cell_marks_truncation_with_an_ellipsis() {
        let ui = ui();
        let lines = ui.wrap_cell(PO_REASON, 120.0, 14.0, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].ends_with("..."));
        assert!(ui.text_width(&lines[1], 14.0) <= 120.0);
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
