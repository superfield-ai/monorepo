//! Read-only detail widgets: a key-value detail list, an ordered event timeline and
//! a plain numbered list.
//!
//! Both widgets are immediate-mode calls on [`Ui`]. They hold no state and take
//! plain model structs that are easy to fill from the cockpit wire nodes
//! (`key_value` entries and `timeline_entry` nodes).
//!
//! Each widget registers a `List` container and one `ListItem` per row. The
//! label and value carry the accessible name and text. A list of list items is
//! used for the key-value detail because ARIA 1.2 has no description-list
//! role that browsers and screen readers support well.

use super::{Ui, WidgetInfo, WidgetKind};
use wham_core::batch::{Material, Quad, TextRun, TextStyle};
use wham_core::theme::TextRole;
use wham_core::types::Rect;
use wham_elements::accessibility::A11yRole;
use wham_elements::accessibility::A11yState;

/// One label and value pair in a [`Ui::key_value_detail`] list.
#[derive(Debug, Clone)]
pub struct KeyValueEntry {
    /// The field name, shown in the left column.
    pub label: String,
    /// The field value, shown in the right column and wrapped to fit.
    pub value: String,
}

impl KeyValueEntry {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
        }
    }
}

/// One event in a [`Ui::timeline`].
#[derive(Debug, Clone)]
pub struct TimelineEntry {
    /// UTC timestamp in ISO 8601 form, such as `2026-10-13T09:01:00Z`.
    pub at: String,
    /// Who performed the event.
    pub actor: String,
    /// Short description of the event.
    pub title: String,
    /// Optional longer text, wrapped under the title.
    pub detail: Option<String>,
}

impl TimelineEntry {
    pub fn new(
        at: impl Into<String>,
        actor: impl Into<String>,
        title: impl Into<String>,
        detail: Option<String>,
    ) -> Self {
        Self {
            at: at.into(),
            actor: actor.into(),
            title: title.into(),
            detail,
        }
    }
}

/// Fraction of the row width given to the label column of a detail list.
const LABEL_COLUMN: f32 = 0.35;
/// Gap between the label and value columns, in logical pixels.
const COLUMN_GAP: f32 = 12.0;
/// Width of the timeline marker gutter, in logical pixels.
const TIMELINE_GUTTER: f32 = 20.0;
/// Size of the timeline marker dot, in logical pixels.
const MARKER_SIZE: f32 = 8.0;

impl Ui {
    /// Emits a read-only list of label and value pairs, one row per entry.
    ///
    /// Long values wrap within the value column. Entries are drawn in the
    /// order given.
    pub fn key_value_detail(&mut self, entries: &[KeyValueEntry]) {
        let font_size = self.theme.font_px(TextRole::Body, 14.0, self.scale);
        let line_h = self.row_height(TextRole::Body, 20.0);
        let list = self.begin_list("Details", entries.first().map(|e| e.label.as_str()));
        for entry in entries {
            // Measure against the full row width before reserving the rect.
            let row_w = self.layout.peek_width();
            let label_w = row_w * LABEL_COLUMN;
            let value_w = (row_w - label_w - COLUMN_GAP).max(font_size);
            let body = self.theme.text_styles.body.clone();
            let lines = self.wrap_text(&entry.value, &body, font_size, value_w);
            let rect = self.layout.next_rect(line_h * lines.len().max(1) as f32);
            let clip = self.effective_clip();

            let id = self.widget_id(&entry.label);
            self.widgets.push(WidgetInfo {
                id,
                role: Some(A11yRole::ListItem),
                parent: None,
                kind: WidgetKind::Label,
                label: entry.label.clone(),
                value: Some(entry.value.clone()),
                rect,
                state: A11yState::default(),
            });
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.label.clone(),
                rect: Rect::new(rect.x, rect.y, label_w, line_h),
                text: entry.label.clone(),
                color: self.theme.colors.text_muted,
                font_size,
                clip,
            });
            let value_x = rect.x + label_w + COLUMN_GAP;
            for (i, line) in lines.into_iter().enumerate() {
                self.batch.text_runs.push(TextRun {
                    style: self.theme.text_styles.body.clone(),
                    rect: Rect::new(value_x, rect.y + i as f32 * line_h, value_w, line_h),
                    text: line,
                    color: self.theme.colors.text,
                    font_size,
                    clip,
                });
            }
        }
        self.end_list(list);
    }

    /// Emits an ordered event timeline, one block per entry.
    ///
    /// Entries are drawn top to bottom in the order given, so the app passes
    /// them oldest first. Each entry shows its UTC timestamp and actor on one
    /// line, then the title, then the optional detail wrapped to the width.
    pub fn timeline(&mut self, entries: &[TimelineEntry]) {
        let font_size = self.theme.font_px(TextRole::Body, 14.0, self.scale);
        let title_size = self.theme.font_px(TextRole::Heading, 14.0, self.scale);
        let line_h = self
            .row_height(TextRole::Body, 20.0)
            .max(self.row_height(TextRole::Heading, 20.0));
        let list = self.begin_list("Timeline", entries.first().map(|e| e.title.as_str()));
        for entry in entries {
            let row_w = self.layout.peek_width();
            let text_w = (row_w - TIMELINE_GUTTER * self.scale).max(font_size);
            let detail_lines = match &entry.detail {
                Some(d) => {
                    let body = self.theme.text_styles.body.clone();
                    self.wrap_text(d, &body, font_size, text_w)
                }
                None => Vec::new(),
            };
            let rect = self
                .layout
                .next_rect(line_h * (2 + detail_lines.len()) as f32);
            let clip = self.effective_clip();

            let meta = format!("{} \u{b7} {}", entry.at, entry.actor);
            let id = self.widget_id(&format!("{}\u{1f}{}", entry.at, entry.title));
            self.widgets.push(WidgetInfo {
                id,
                role: Some(A11yRole::ListItem),
                parent: None,
                kind: WidgetKind::Label,
                label: entry.title.clone(),
                value: Some(meta.clone()),
                rect,
                state: A11yState::default(),
            });

            let gutter = TIMELINE_GUTTER * self.scale;
            let marker = MARKER_SIZE * self.scale;
            self.batch.push_quad(
                Quad {
                    rect: Rect::new(
                        rect.x + (gutter - marker) / 2.0 - 2.0 * self.scale,
                        rect.y + (line_h - marker) / 2.0,
                        marker,
                        marker,
                    ),
                    uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                    color: self.theme.colors.primary,
                    flags: 0,
                },
                Material::Solid,
                clip,
            );

            let text_x = rect.x + gutter;
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.body.clone(),
                rect: Rect::new(text_x, rect.y, text_w, line_h),
                text: meta,
                color: self.theme.colors.text_muted,
                font_size,
                clip,
            });
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.heading.clone(),
                rect: Rect::new(text_x, rect.y + line_h, text_w, line_h),
                text: entry.title.clone(),
                color: self.theme.colors.text,
                font_size: title_size,
                clip,
            });
            for (i, line) in detail_lines.into_iter().enumerate() {
                self.batch.text_runs.push(TextRun {
                    style: self.theme.text_styles.body.clone(),
                    rect: Rect::new(text_x, rect.y + (2 + i) as f32 * line_h, text_w, line_h),
                    text: line,
                    color: self.theme.colors.text_muted,
                    font_size,
                    clip,
                });
            }
        }
        self.end_list(list);
    }

    /// Emits a plain ordered list of text items, one numbered entry per item.
    ///
    /// Items are drawn top to bottom in the order given, each with a `1.`
    /// style marker in a gutter sized for the last number. Long items wrap
    /// within the text column so nothing clips. An empty slice draws nothing
    /// but still registers an empty `List` node, so the accessibility tree
    /// shows the list the case detail declared.
    pub fn list(&mut self, items: &[String]) {
        let font_size = self.theme.font_px(TextRole::Body, 14.0, self.scale);
        let line_h = self.row_height(TextRole::Body, 20.0);
        let gap = 6.0 * self.scale;
        let body = self.theme.text_styles.body.clone();
        let marker_w = self.text_width(&format!("{}.", items.len()), &body, font_size);
        let gutter = marker_w + gap;
        let list = self.begin_list("List", Some(items.first().map_or("", String::as_str)));
        for (i, item) in items.iter().enumerate() {
            let row_w = self.layout.peek_width();
            let text_w = (row_w - gutter).max(font_size);
            let lines = self.wrap_text(item, &body, font_size, text_w);
            let rect = self.layout.next_rect(line_h * lines.len().max(1) as f32);
            let clip = self.effective_clip();

            self.widgets.push(WidgetInfo {
                id: self.hash_id(&format!("{i}\u{1f}{item}")),
                role: Some(A11yRole::ListItem),
                parent: None,
                kind: WidgetKind::Label,
                label: item.clone(),
                value: None,
                rect,
                state: A11yState::default(),
            });
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.body.clone(),
                rect: Rect::new(rect.x, rect.y, marker_w, line_h),
                text: format!("{}.", i + 1),
                color: self.theme.colors.text_muted,
                font_size,
                clip,
            });
            for (j, line) in lines.into_iter().enumerate() {
                self.batch.text_runs.push(TextRun {
                    style: self.theme.text_styles.body.clone(),
                    rect: Rect::new(rect.x + gutter, rect.y + j as f32 * line_h, text_w, line_h),
                    text: line,
                    color: self.theme.colors.text,
                    font_size,
                    clip,
                });
            }
        }
        self.end_list(list);
    }

    /// Registers the `list` container that the entries of one detail widget
    /// nest under. `key` keeps two lists on a screen apart. `None` when empty.
    fn begin_list(&mut self, name: &str, key: Option<&str>) -> Option<usize> {
        let key = key?;
        let id = self.hash_id(&format!("list\u{1f}{name}\u{1f}{key}"));
        let node = self.push_a11y_node(WidgetInfo {
            id,
            role: Some(A11yRole::List),
            parent: None,
            kind: WidgetKind::Group,
            label: name.to_string(),
            value: None,
            rect: Rect::new(
                self.layout.cursor.x,
                self.layout.cursor.y,
                self.layout.width,
                0.0,
            ),
            state: A11yState::default(),
        });
        Some(node)
    }

    /// Nests the entries emitted since [`begin_list`](Self::begin_list) under the list.
    fn end_list(&mut self, list: Option<usize>) {
        if let Some(node) = list {
            self.adopt_since(node);
        }
    }

    /// Greedy word wrap of `text` in `style`. Every candidate line is shaped as a whole, so
    /// the wrap agrees with the drawn width, kerning and ligatures included. A word wider
    /// than `max_w` is split between characters. Always returns at least one line.
    pub(super) fn wrap_text(
        &self,
        text: &str,
        style: &TextStyle,
        font_size: f32,
        max_w: f32,
    ) -> Vec<String> {
        let width = |s: &str| self.text_width(s, style, font_size);
        let mut lines = Vec::new();
        let mut line = String::new();
        for word in text.split_whitespace() {
            if !line.is_empty() {
                let joined = format!("{line} {word}");
                if width(&joined) <= max_w {
                    line = joined;
                    continue;
                }
                lines.push(std::mem::take(&mut line));
            }
            if width(word) <= max_w {
                line.push_str(word);
                continue;
            }
            // Split an over-long word between characters.
            for c in word.chars() {
                if !line.is_empty() {
                    let mut grown = line.clone();
                    grown.push(c);
                    if width(&grown) > max_w {
                        lines.push(std::mem::take(&mut line));
                    }
                }
                line.push(c);
            }
        }
        if !line.is_empty() || lines.is_empty() {
            lines.push(line);
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wham_core::theme::Theme;

    // Fixtures from detail_s5_awaiting_evidence.json (case PO-1042-1).
    fn case_entries() -> Vec<KeyValueEntry> {
        vec![
            KeyValueEntry::new("Status", "Awaiting Evidence"),
            KeyValueEntry::new("Family", "quantity discrepancy"),
            KeyValueEntry::new("Transaction", "PO-1042-1"),
            KeyValueEntry::new("Owner", "purchasing_specialist"),
            KeyValueEntry::new("Suggested routing", "receiving/inventory"),
            KeyValueEntry::new(
                "Priority reason",
                "overdue delivery commitment: 40 motors outstanding, 4 days past due date 2026-10-09; owned, awaiting evidence",
            ),
        ]
    }

    fn history() -> Vec<TimelineEntry> {
        vec![
            TimelineEntry::new(
                "2026-10-13T09:01:00Z",
                "exception_coordinator",
                "Assigned to purchasing_specialist",
                Some("action date 2026-10-13; Detected to Assigned".to_string()),
            ),
            TimelineEntry::new(
                "2026-10-13T09:02:00Z",
                "purchasing_specialist",
                "Status set to Awaiting Evidence",
                Some("action date 2026-10-13; Assigned to Awaiting Evidence".to_string()),
            ),
        ]
    }

    fn test_ui() -> Ui {
        Ui::new(400.0, 600.0, Theme::default_light())
    }

    fn wide_ui() -> Ui {
        Ui::new(800.0, 600.0, Theme::default_light())
    }

    fn run_y(ui: &Ui, text: &str) -> f32 {
        ui.batch()
            .text_runs
            .iter()
            .find(|r| r.text == text)
            .unwrap_or_else(|| panic!("no text run {text:?}"))
            .rect
            .y
    }

    #[test]
    fn key_value_detail_renders_pairs() {
        let mut ui = test_ui();
        let entries = case_entries();
        ui.key_value_detail(&entries);

        let infos = ui.widgets();
        assert_eq!(infos.len(), entries.len());
        for (info, entry) in infos.iter().zip(&entries) {
            assert_eq!(info.kind, WidgetKind::Label);
            assert_eq!(info.label, entry.label);
            assert_eq!(info.value.as_deref(), Some(entry.value.as_str()));
        }
        let runs = &ui.batch().text_runs;
        for text in [
            "Status",
            "Awaiting Evidence",
            "Owner",
            "purchasing_specialist",
        ] {
            assert!(runs.iter().any(|r| r.text == text), "missing run {text}");
        }
        // Rows are in the order given.
        assert!(run_y(&ui, "Status") < run_y(&ui, "Family"));
        assert!(run_y(&ui, "Family") < run_y(&ui, "Owner"));
    }

    #[test]
    fn key_value_detail_wraps_long_values() {
        let mut ui = test_ui();
        let entries = case_entries();
        ui.key_value_detail(&entries);

        let long = &entries[5].value;
        assert!(
            !ui.batch().text_runs.iter().any(|r| &r.text == long),
            "long value must not be a single run"
        );
        let label_y = run_y(&ui, "Priority reason");
        let value_lines: Vec<_> = ui
            .batch()
            .text_runs
            .iter()
            .filter(|r| r.rect.x > 100.0 && r.rect.y >= label_y)
            .collect();
        assert!(value_lines.len() > 1);
        // Wrapped lines rejoin to the original value and stay within the column.
        let joined: Vec<&str> = value_lines.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(&joined.join(" "), long);
        for r in &value_lines {
            assert!(ui.text_width(&r.text, &r.style, r.font_size) <= r.rect.w + 0.01);
        }
        // The info rect covers every wrapped line.
        let info = &ui.widgets()[5];
        let last = value_lines.last().unwrap();
        assert!(info.rect.y + info.rect.h >= last.rect.y + last.rect.h - 0.01);
    }

    #[test]
    fn timeline_renders_actor_and_timestamp_per_entry() {
        let mut ui = wide_ui();
        ui.timeline(&history());

        let infos = ui.widgets();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].label, "Assigned to purchasing_specialist");
        assert_eq!(
            infos[0].value.as_deref(),
            Some("2026-10-13T09:01:00Z \u{b7} exception_coordinator")
        );
        assert_eq!(infos[1].label, "Status set to Awaiting Evidence");
        assert_eq!(
            infos[1].value.as_deref(),
            Some("2026-10-13T09:02:00Z \u{b7} purchasing_specialist")
        );
        let runs = &ui.batch().text_runs;
        for text in [
            "2026-10-13T09:01:00Z \u{b7} exception_coordinator",
            "Assigned to purchasing_specialist",
            "action date 2026-10-13; Detected to Assigned",
            "2026-10-13T09:02:00Z \u{b7} purchasing_specialist",
            "Status set to Awaiting Evidence",
        ] {
            assert!(runs.iter().any(|r| r.text == text), "missing run {text}");
        }
    }

    #[test]
    fn timeline_draws_entries_in_given_order() {
        let mut ui = wide_ui();
        ui.timeline(&history());

        let first = run_y(&ui, "2026-10-13T09:01:00Z \u{b7} exception_coordinator");
        let second = run_y(&ui, "2026-10-13T09:02:00Z \u{b7} purchasing_specialist");
        assert!(first < second, "oldest entry must be above the newest");
        assert!(ui.widgets()[0].rect.y < ui.widgets()[1].rect.y);
        // Within an entry: stamp line, title, then detail.
        let title = run_y(&ui, "Assigned to purchasing_specialist");
        let detail = run_y(&ui, "action date 2026-10-13; Detected to Assigned");
        assert!(first < title && title < detail && detail < second);
    }

    #[test]
    fn timeline_without_detail_is_shorter() {
        let mut ui = wide_ui();
        ui.timeline(&[TimelineEntry::new("2026-10-13T09:01:00Z", "a", "t", None)]);
        let short = ui.widgets()[0].rect.h;
        let mut ui = wide_ui();
        ui.timeline(&history()[..1]);
        assert!(ui.widgets()[0].rect.h > short);
    }

    fn items(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("PO-{i:04}")).collect()
    }

    #[test]
    fn list_renders_zero_one_and_many_items_in_order() {
        for n in [0usize, 1, 20] {
            let mut ui = test_ui();
            let items = items(n);
            ui.list(&items);

            let runs = &ui.batch().text_runs;
            // One marker run and one text run per item.
            assert_eq!(runs.len(), n * 2, "{n} items");
            for (i, item) in items.iter().enumerate() {
                assert_eq!(runs[i * 2].text, format!("{}.", i + 1));
                assert_eq!(&runs[i * 2 + 1].text, item);
                if i > 0 {
                    assert!(runs[i * 2 + 1].rect.y > runs[i * 2 - 1].rect.y);
                }
            }
            // Item widgets follow the list container in the given order.
            let labels: Vec<&str> = ui
                .widgets()
                .iter()
                .filter(|w| w.role == Some(A11yRole::ListItem))
                .map(|w| w.label.as_str())
                .collect();
            assert_eq!(labels, items.iter().map(String::as_str).collect::<Vec<_>>());
        }
    }

    #[test]
    fn list_wraps_long_items_without_clipping() {
        let mut ui = test_ui();
        let long = "PO-1042-1 receiving discrepancy 40 motors outstanding past the delivery commitment date";
        ui.list(&["R-5501".to_string(), long.to_string(), "R-5502".to_string()]);

        let runs = &ui.batch().text_runs;
        assert!(!runs.iter().any(|r| r.text == long), "long item must wrap");
        let wrapped: Vec<&str> = runs
            .iter()
            .filter(|r| !r.text.ends_with('.') && r.text != "R-5501" && r.text != "R-5502")
            .map(|r| r.text.as_str())
            .collect();
        assert!(wrapped.len() > 1);
        assert_eq!(wrapped.join(" "), long);
        for r in runs {
            assert!(ui.text_width(&r.text, &r.style, r.font_size) <= r.rect.w + 0.01);
            assert!(r.rect.x + r.rect.w <= 400.0 + 0.01);
        }
        // The item after the wrapped one starts below its last line.
        let last = runs
            .iter()
            .rfind(|r| wrapped.contains(&r.text.as_str()))
            .unwrap();
        assert!(run_y(&ui, "R-5502") >= last.rect.y + last.rect.h - 0.01);
    }

    #[test]
    fn list_nests_items_under_one_list_node() {
        let mut ui = test_ui();
        let items = items(3);
        ui.list(&items);
        let tree = ui.end_frame();
        let lists: Vec<_> = tree
            .flatten()
            .into_iter()
            .filter(|n| n.role == A11yRole::List)
            .collect();
        assert_eq!(lists.len(), 1);
        let kids: Vec<(A11yRole, &str)> = lists[0]
            .children
            .iter()
            .map(|n| (n.role, n.name.as_str()))
            .collect();
        assert_eq!(
            kids,
            [
                (A11yRole::ListItem, "PO-0001"),
                (A11yRole::ListItem, "PO-0002"),
                (A11yRole::ListItem, "PO-0003"),
            ]
        );
    }

    #[test]
    fn empty_list_registers_an_empty_list_node() {
        let mut ui = test_ui();
        ui.list(&[]);
        assert!(ui.batch().text_runs.is_empty());
        let tree = ui.end_frame();
        let nodes = tree.flatten();
        let lists: Vec<_> = nodes.iter().filter(|n| n.role == A11yRole::List).collect();
        assert_eq!(lists.len(), 1);
        assert!(lists[0].children.is_empty());
    }
}
