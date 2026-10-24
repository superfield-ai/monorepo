//! Tab strip widget.

use wham_core::batch::{Material, Quad, TextRun};
use wham_core::input::{InputEvent, KeyCode};
use wham_core::theme::TextRole;
use wham_core::types::Rect;
use wham_elements::accessibility::{A11yRole, A11yState};

use super::{Ui, WidgetInfo, WidgetKind};

impl Ui {
    /// Emits a tab strip with one tab per entry of `tabs`. The app owns
    /// `selected` and passes it in every frame. Returns the selection after this
    /// frame's input: a click selects the tab, and ArrowLeft / ArrowRight (with
    /// wrap) and Home / End move the selection while a tab of this strip has focus.
    /// `label` names the strip and keeps its widget ids apart from other strips.
    pub fn tabs(&mut self, label: &str, tabs: &[String], selected: usize) -> usize {
        let row = self
            .layout
            .next_rect(self.row_height(TextRole::Label, 36.0));
        let mut selected = selected.min(tabs.len().saturating_sub(1));
        if tabs.is_empty() {
            return 0;
        }
        self.push_id(label);
        let font_size = self.theme.font_px(TextRole::Label, 15.0, self.scale);
        let label_style = self.theme.text_styles.label.clone();
        let mut rects = Vec::with_capacity(tabs.len());
        let mut ids = Vec::with_capacity(tabs.len());
        let mut x = row.x;
        for (i, t) in tabs.iter().enumerate() {
            let w = (self.text_width(t, &label_style, font_size) + 32.0)
                .min((row.x + row.w - x).max(0.0));
            rects.push(Rect::new(x, row.y, w, row.h));
            x += w;
            self.push_id(i);
            ids.push(self.widget_id(t));
            self.pop_id();
        }

        // Pointer: the last tab clicked this frame wins.
        for i in 0..tabs.len() {
            if self.rect_pressed(ids[i], rects[i]) && self.rect_released(ids[i], rects[i]) {
                selected = i;
                self.focused = Some(ids[i]);
            }
        }

        // Keyboard: only when a tab of this strip has focus.
        if let Some(mut cur) = ids.iter().position(|id| Some(*id) == self.focused) {
            let n = tabs.len();
            for event in &self.events {
                if let InputEvent::KeyDown { code, .. } = event {
                    let next = match code {
                        KeyCode::ArrowRight => (cur + 1) % n,
                        KeyCode::ArrowLeft => (cur + n - 1) % n,
                        KeyCode::Home => 0,
                        KeyCode::End => n - 1,
                        _ => continue,
                    };
                    cur = next;
                    selected = next;
                }
            }
            self.focused = Some(ids[cur]);
        }

        let list_id = self.hash_id("tablist");
        self.push_a11y_node(WidgetInfo {
            id: list_id,
            role: Some(A11yRole::TabList),
            parent: None,
            kind: WidgetKind::Group,
            label: label.to_string(),
            value: None,
            rect: row,
            state: A11yState::default(),
        });

        let clip = self.effective_clip();
        let uv = Rect::new(0.0, 0.0, 1.0, 1.0);
        let c = self.theme.colors.clone();
        self.batch.push_quad(
            Quad {
                rect: Rect::new(row.x, row.y + row.h - 1.0, row.w, 1.0),
                uv,
                color: c.text_muted,
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        for (i, t) in tabs.iter().enumerate() {
            let r = rects[i];
            let is_sel = i == selected;
            if is_sel {
                self.batch.push_quad(
                    Quad {
                        rect: Rect::new(r.x, r.y + r.h - 3.0, r.w, 3.0),
                        uv,
                        color: c.primary,
                        flags: 0,
                    },
                    Material::Solid,
                    clip,
                );
            }
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.label.clone(),
                rect: Rect::new(r.x + 16.0, r.y, r.w - 16.0, r.h),
                text: t.clone(),
                color: if is_sel { c.text } else { c.text_muted },
                font_size,
                clip,
            });
            self.widgets.push(WidgetInfo {
                id: ids[i],
                role: None,
                parent: Some(list_id),
                kind: WidgetKind::Tab,
                label: t.clone(),
                value: Some(label.to_string()),
                rect: r,
                state: A11yState {
                    focused: self.focused == Some(ids[i]),
                    selected: is_sel,
                    ..A11yState::default()
                },
            });
        }
        self.pop_id();
        selected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wham_core::input::{Modifiers, PointerButton, PointerEvent};
    use wham_core::theme::Theme;
    use wham_core::types::Vec2;

    fn names() -> Vec<String> {
        ["Overview", "Policy", "History"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    fn frame(ui: &mut Ui, events: Vec<InputEvent>, sel: usize) -> usize {
        ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
        let out = ui.tabs("Case sections", &names(), sel);
        ui.end_frame();
        out
    }

    fn key(code: KeyCode) -> Vec<InputEvent> {
        vec![InputEvent::KeyDown {
            code,
            modifiers: Modifiers::default(),
        }]
    }

    fn click(rect: Rect) -> Vec<InputEvent> {
        let ev = PointerEvent {
            pos: Vec2::new(rect.x + 3.0, rect.y + 3.0),
            button: Some(PointerButton::Left),
            modifiers: Modifiers::default(),
        };
        vec![InputEvent::PointerDown(ev), InputEvent::PointerUp(ev)]
    }

    #[test]
    fn renders_one_widget_per_tab_with_selection() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        assert_eq!(frame(&mut ui, vec![], 1), 1);
        let w = ui.widgets();
        assert_eq!(w.len(), 3);
        assert!(w.iter().all(|x| x.kind == WidgetKind::Tab));
        assert_eq!(w[1].label, "Policy");
        assert_eq!(w[1].value.as_deref(), Some("Case sections"));
        assert_eq!(
            w.iter().map(|x| x.state.selected).collect::<Vec<_>>(),
            [false, true, false]
        );
        let texts: Vec<_> = ui
            .batch()
            .text_runs
            .iter()
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(texts, ["Overview", "Policy", "History"]);
    }

    #[test]
    fn click_selects_tab() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        frame(&mut ui, vec![], 0);
        let r = ui.widgets()[2].rect;
        assert_eq!(frame(&mut ui, click(r), 0), 2);
        assert_eq!(ui.focused_id(), Some(ui.widgets()[2].id));
        // The app feeds the new selection back.
        assert_eq!(frame(&mut ui, vec![], 2), 2);
        assert!(ui.widgets()[2].state.selected);
    }

    #[test]
    fn arrow_keys_move_selection_and_focus() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        frame(&mut ui, vec![], 0);
        let first = ui.widgets()[0].id;
        ui.set_focus_by_id(first);
        let mut sel = 0;
        sel = frame(&mut ui, key(KeyCode::ArrowRight), sel);
        assert_eq!(sel, 1);
        assert_eq!(ui.focused_id(), Some(ui.widgets()[1].id));
        sel = frame(&mut ui, key(KeyCode::ArrowRight), sel);
        assert_eq!(sel, 2);
        sel = frame(&mut ui, key(KeyCode::ArrowRight), sel);
        assert_eq!(sel, 0, "wraps forward");
        sel = frame(&mut ui, key(KeyCode::ArrowLeft), sel);
        assert_eq!(sel, 2, "wraps backward");
        sel = frame(&mut ui, key(KeyCode::Home), sel);
        assert_eq!(sel, 0);
        sel = frame(&mut ui, key(KeyCode::End), sel);
        assert_eq!(sel, 2);
    }

    #[test]
    fn arrows_ignored_without_focus() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        assert_eq!(frame(&mut ui, key(KeyCode::ArrowRight), 1), 1);
    }

    #[test]
    fn out_of_range_selection_is_clamped() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        assert_eq!(frame(&mut ui, vec![], 9), 2);
    }
}
