//! Banner, status chip and link widgets.
//!
//! `Tone` and `StatusTone` mirror the wire tones of the `banner` and `status`
//! nodes so an adapter can map them one to one. `link` takes the existing
//! `wham_elements::link::Link` model.

use wham_core::batch::{Material, Quad, TextRun};
use wham_core::input::{InputEvent, KeyCode};
use wham_core::types::{Color, Rect};
use wham_elements::accessibility::A11yState;
use wham_elements::link::Link;

use super::{Ui, WidgetInfo, WidgetKind};

/// Visual weight of a banner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Warning,
    Error,
}

/// Visual weight of a status chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Neutral,
    Info,
    Success,
    Warning,
    Error,
}

impl Tone {
    /// Lowercase name, as on the wire. Used as the widget value.
    pub fn as_str(self) -> &'static str {
        match self {
            Tone::Info => "info",
            Tone::Warning => "warning",
            Tone::Error => "error",
        }
    }
}

impl StatusTone {
    /// Lowercase name, as on the wire. Used as the widget value.
    pub fn as_str(self) -> &'static str {
        match self {
            StatusTone::Neutral => "neutral",
            StatusTone::Info => "info",
            StatusTone::Success => "success",
            StatusTone::Warning => "warning",
            StatusTone::Error => "error",
        }
    }
}

const WARNING: Color = Color {
    r: 0.85,
    g: 0.55,
    b: 0.05,
    a: 1.0,
};

impl Ui {
    fn tone_color(&self, tone: StatusTone) -> Color {
        let c = &self.theme.colors;
        match tone {
            StatusTone::Neutral => c.text_muted,
            StatusTone::Info => c.primary,
            StatusTone::Success => c.success,
            StatusTone::Warning => WARNING,
            StatusTone::Error => c.error,
        }
    }

    /// Emits a full-width banner: a tinted bar with a solid stripe on the left and
    /// one line of `text`. Non-interactive.
    pub fn banner(&mut self, tone: Tone, text: &str) {
        let rect = self.layout.next_rect(40.0 * self.scale);
        let id = self.widget_id(text);
        let color = self.tone_color(match tone {
            Tone::Info => StatusTone::Info,
            Tone::Warning => StatusTone::Warning,
            Tone::Error => StatusTone::Error,
        });
        let clip = self.effective_clip();
        let uv = Rect::new(0.0, 0.0, 1.0, 1.0);
        self.batch.push_quad(
            Quad {
                rect,
                uv,
                color: Color::rgba(color.r, color.g, color.b, 0.15),
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        self.batch.push_quad(
            Quad {
                rect: Rect::new(rect.x, rect.y, 4.0, rect.h),
                uv,
                color,
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        self.batch.text_runs.push(TextRun {
            rect: Rect::new(rect.x + 16.0, rect.y, rect.w - 16.0, rect.h),
            text: text.to_string(),
            color: self.theme.colors.text,
            font_size: 15.0 * self.theme.font_scale * self.scale,
            clip,
        });
        self.widgets.push(WidgetInfo {
            id,
            role: None,
            parent: None,
            kind: WidgetKind::Banner,
            label: text.to_string(),
            value: Some(tone.as_str().to_string()),
            rect,
            state: A11yState::default(),
        });
    }

    /// Emits a short status chip sized to its `text`. Non-interactive.
    pub fn status(&mut self, tone: StatusTone, text: &str) {
        let row = self.layout.next_rect(28.0 * self.scale);
        let id = self.widget_id(text);
        let font_size = 13.0 * self.theme.font_scale * self.scale;
        let text_w = self.text_width(text, font_size);
        let rect = Rect::new(row.x, row.y, (text_w + 24.0).min(row.w), row.h);
        let color = self.tone_color(tone);
        let clip = self.effective_clip();
        self.batch.push_quad(
            Quad {
                rect,
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: Color::rgba(color.r, color.g, color.b, 0.18),
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        self.batch.text_runs.push(TextRun {
            rect: Rect::new(rect.x + 12.0, rect.y, rect.w - 12.0, rect.h),
            text: text.to_string(),
            color,
            font_size,
            clip,
        });
        self.widgets.push(WidgetInfo {
            id,
            role: None,
            parent: None,
            kind: WidgetKind::Status,
            label: text.to_string(),
            value: Some(tone.as_str().to_string()),
            rect,
            state: A11yState::default(),
        });
    }

    /// Emits a link. Returns `true` on the frame it is followed: a click, or Enter
    /// while it has focus. The caller reads `link.href` and navigates.
    pub fn link(&mut self, link: &Link) -> bool {
        let row = self.layout.next_rect(28.0 * self.scale);
        let id = self.widget_id(&link.label);
        let font_size = 15.0 * self.theme.font_scale * self.scale;
        let text_w = self.text_width(&link.label, font_size);
        let rect = Rect::new(row.x, row.y, text_w.min(row.w), row.h);
        let clicked = self.rect_pressed(id, rect) && self.rect_released(id, rect);
        if clicked {
            self.focused = Some(id);
        }
        let focused = self.focused == Some(id);
        let entered = focused
            && self.events.iter().any(|e| {
                matches!(
                    e,
                    InputEvent::KeyDown {
                        code: KeyCode::Enter,
                        ..
                    }
                )
            });
        let color = self.theme.colors.primary;
        let clip = self.effective_clip();
        self.batch.text_runs.push(TextRun {
            rect,
            text: link.label.clone(),
            color,
            font_size,
            clip,
        });
        self.batch.push_quad(
            Quad {
                rect: Rect::new(rect.x, rect.y + rect.h - 6.0, rect.w, 1.0),
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color,
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        self.widgets.push(WidgetInfo {
            id,
            role: None,
            parent: None,
            kind: WidgetKind::Link,
            label: link.label.clone(),
            value: Some(link.href.clone()),
            rect,
            state: A11yState {
                focused,
                selected: link.state.current,
                ..A11yState::default()
            },
        });
        clicked || entered
    }

    /// Width in pixels of `text` at `font_size`, using the host's glyph advances.
    pub(super) fn text_width(&self, text: &str, font_size: f32) -> f32 {
        text.chars()
            .map(|c| (self.char_advance)(c, font_size))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wham_core::input::{Modifiers, PointerButton, PointerEvent};
    use wham_core::theme::Theme;
    use wham_core::types::Vec2;

    fn ui() -> Ui {
        Ui::new(800.0, 600.0, Theme::default_light())
    }

    fn click(rect: Rect) -> Vec<InputEvent> {
        let ev = PointerEvent {
            pos: Vec2::new(rect.x + 3.0, rect.y + 3.0),
            button: Some(PointerButton::Left),
            modifiers: Modifiers::default(),
        };
        vec![InputEvent::PointerDown(ev), InputEvent::PointerUp(ev)]
    }

    fn enter() -> Vec<InputEvent> {
        vec![InputEvent::KeyDown {
            code: KeyCode::Enter,
            modifiers: Modifiers::default(),
        }]
    }

    #[test]
    fn repeated_text_gets_unique_ids() {
        let mut ui = ui();
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        ui.banner(Tone::Info, "Saved");
        ui.banner(Tone::Info, "Saved");
        ui.status(StatusTone::Info, "Saved");
        ui.end_frame();
        let ids: Vec<u64> = ui.widgets().iter().map(|w| w.id).collect();
        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[1], ids[2]);
        assert_ne!(ids[0], ids[2]);
    }

    #[test]
    fn banner_renders_text_and_tone() {
        for (tone, name) in [
            (Tone::Info, "info"),
            (Tone::Warning, "warning"),
            (Tone::Error, "error"),
        ] {
            let mut ui = ui();
            ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
            ui.banner(tone, "Simulated role: approver");
            let tree = ui.end_frame();
            assert_eq!(ui.batch().text_runs[0].text, "Simulated role: approver");
            assert!(ui.batch().vertices.len() >= 8, "tint plus stripe");
            let w = &ui.widgets()[0];
            assert_eq!(w.kind, WidgetKind::Banner);
            assert_eq!(w.label, "Simulated role: approver");
            assert_eq!(w.value.as_deref(), Some(name));
            assert_eq!(tree.root.children.len(), 1);
        }
    }

    #[test]
    fn banner_tones_use_distinct_colors() {
        let ui = ui();
        let a = ui.tone_color(StatusTone::Info);
        let b = ui.tone_color(StatusTone::Warning);
        let c = ui.tone_color(StatusTone::Error);
        assert_ne!((a.r, a.g, a.b), (b.r, b.g, b.b));
        assert_ne!((b.r, b.g, b.b), (c.r, c.g, c.b));
    }

    #[test]
    fn status_renders_chip_sized_to_text() {
        let mut ui = ui();
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        ui.status(StatusTone::Success, "Cleared");
        ui.status(StatusTone::Error, "Awaiting evidence from the warehouse");
        ui.end_frame();
        let (a, b) = (&ui.widgets()[0], &ui.widgets()[1]);
        assert_eq!(a.kind, WidgetKind::Status);
        assert_eq!(a.value.as_deref(), Some("success"));
        assert_eq!(b.value.as_deref(), Some("error"));
        assert!(a.rect.w < b.rect.w);
        assert!(b.rect.w < 800.0);
        assert_eq!(ui.batch().text_runs[0].text, "Cleared");
    }

    #[test]
    fn link_click_follows() {
        let link = Link::new("Open case", "/cases/PO-1042-1");
        let mut ui = ui();
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        assert!(!ui.link(&link));
        ui.end_frame();
        let w = ui.widgets()[0].clone();
        assert_eq!(w.kind, WidgetKind::Link);
        assert_eq!(w.value.as_deref(), Some("/cases/PO-1042-1"));
        ui.begin_frame(click(w.rect), 800.0, 600.0, 1.0, 0.0);
        assert!(ui.link(&link));
        ui.end_frame();
        assert_eq!(ui.focused_id(), Some(w.id));
    }

    #[test]
    fn link_enter_follows_only_when_focused() {
        let link = Link::new("Open case", "/c").current();
        let mut ui = ui();
        ui.begin_frame(enter(), 800.0, 600.0, 1.0, 0.0);
        assert!(!ui.link(&link), "unfocused link ignores Enter");
        ui.end_frame();
        assert!(ui.widgets()[0].state.selected, "current link is marked");
        let id = ui.widgets()[0].id;
        ui.set_focus_by_id(id);
        ui.begin_frame(enter(), 800.0, 600.0, 1.0, 0.0);
        assert!(ui.link(&link));
        ui.end_frame();
    }
}
