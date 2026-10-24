//! Banner, status chip and link widgets.
//!
//! `Tone` and `StatusTone` mirror the wire tones of the `banner` and `status`
//! nodes so an adapter can map them one to one. `link` takes the existing
//! `wham_elements::link::Link` model.

use wham_core::batch::{Material, Quad, TextRun};
use wham_core::input::{InputEvent, KeyCode};
use wham_core::theme::TextRole;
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

/// Space kept free at the right edge of a banner's text.
const BANNER_RIGHT_PAD: f32 = 12.0;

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
    /// `text` wrapped to the bar. The bar grows with the number of lines, so no
    /// text is ever clipped. Non-interactive.
    pub fn banner(&mut self, tone: Tone, text: &str) {
        let font_size = self.theme.font_px(TextRole::Body, 15.0, self.scale);
        let line_h = 20.0 * self.scale;
        let pad_y = 10.0 * self.scale;
        let text_inset = 16.0;
        // Measure against the full row width before reserving the rect.
        let text_w = (self.layout.peek_width() - text_inset - BANNER_RIGHT_PAD).max(font_size);
        let body = self.theme.text_styles.body.clone();
        let lines = self.wrap_text(text, &body, font_size, text_w);
        let height = (line_h * lines.len() as f32 + 2.0 * pad_y).max(40.0 * self.scale);
        let rect = self.layout.next_rect(height);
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
        // Centre the block of lines vertically in the bar.
        let top = rect.y + (rect.h - line_h * lines.len() as f32) / 2.0;
        for (i, line) in lines.into_iter().enumerate() {
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.body.clone(),
                rect: Rect::new(
                    rect.x + text_inset,
                    top + i as f32 * line_h,
                    rect.w - text_inset,
                    line_h,
                ),
                text: line,
                color: self.theme.colors.text,
                font_size,
                clip,
            });
        }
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

    /// Emits a short status chip sized to its `text`. Text wider than the row
    /// wraps onto more lines and the chip grows, so it never clips.
    /// Non-interactive.
    pub fn status(&mut self, tone: StatusTone, text: &str) {
        let font_size = self.theme.font_px(TextRole::Body, 13.0, self.scale);
        let line_h = 18.0 * self.scale;
        let chip_pad = 12.0;
        let max_text_w = (self.layout.peek_width() - 2.0 * chip_pad).max(font_size);
        let body = self.theme.text_styles.body.clone();
        let lines = self.wrap_text(text, &body, font_size, max_text_w);
        let height = if lines.len() > 1 {
            line_h * lines.len() as f32 + 10.0 * self.scale
        } else {
            0.0
        }
        .max(28.0 * self.scale);
        let row = self.layout.next_rect(height);
        let id = self.widget_id(text);
        let text_w = lines
            .iter()
            .map(|l| self.text_width(l, &body, font_size))
            .fold(0.0f32, f32::max);
        let rect = Rect::new(row.x, row.y, (text_w + 2.0 * chip_pad).min(row.w), row.h);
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
        let top = rect.y + (rect.h - line_h * lines.len() as f32) / 2.0;
        for (i, line) in lines.into_iter().enumerate() {
            self.batch.text_runs.push(TextRun {
                style: self.theme.text_styles.body.clone(),
                rect: Rect::new(
                    rect.x + chip_pad,
                    top + i as f32 * line_h,
                    rect.w - chip_pad,
                    line_h,
                ),
                text: line,
                color,
                font_size,
                clip,
            });
        }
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
        let row = self
            .layout
            .next_rect(self.row_height(TextRole::Label, 28.0));
        let id = self.widget_id(&link.label);
        let font_size = self.theme.font_px(TextRole::Label, 15.0, self.scale);
        let label_style = self.theme.text_styles.label.clone();
        let text_w = self.text_width(&link.label, &label_style, font_size);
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
            style: self.theme.text_styles.label.clone(),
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

    /// Text runs drawn so far, as (text, rect).
    fn runs(ui: &Ui) -> Vec<(String, Rect)> {
        ui.batch()
            .text_runs
            .iter()
            .map(|r| (r.text.clone(), r.rect))
            .collect()
    }

    const LONG: &str = "Simulated role: demo only. Actor attribution does not claim authenticated identity or production access control. Nothing here is a login or any grant.";

    fn narrow_ui(w: f32) -> Ui {
        let mut ui = Ui::new(w, 600.0, Theme::default_light());
        ui.begin_frame(vec![], w, 600.0, 1.0, 0.0);
        ui
    }

    #[test]
    fn banner_wraps_150_char_message_at_narrow_width() {
        let msg = LONG;
        assert_eq!(msg.chars().count(), 150);
        let mut ui = narrow_ui(240.0);
        ui.banner(Tone::Warning, msg);
        ui.end_frame();
        let rect = ui.widgets()[0].rect;
        let lines = runs(&ui);
        assert!(lines.len() > 2, "wrapped onto several lines");
        // Every character survives, in order.
        let joined = lines
            .iter()
            .map(|(t, _)| t.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, msg);
        // Every line sits inside the banner rect, so the bar covers all text.
        for (_, r) in &lines {
            assert!(
                r.y >= rect.y && r.y + r.h <= rect.y + rect.h + 0.01,
                "{r:?} in {rect:?}"
            );
            assert!(r.x + r.w <= rect.x + rect.w + 0.01);
        }
        assert!(rect.h > 40.0, "banner grew past one line");
    }

    #[test]
    fn banner_long_message_150_chars_is_fully_laid_out() {
        let mut ui = narrow_ui(240.0);
        ui.banner(Tone::Info, LONG);
        ui.end_frame();
        let chars: usize = ui
            .batch()
            .text_runs
            .iter()
            .map(|r| r.text.chars().count())
            .sum();
        let spaces = ui.batch().text_runs.len() - 1;
        assert_eq!(chars + spaces, LONG.chars().count());
    }

    #[test]
    fn banner_height_grows_with_line_count() {
        let mut ui = narrow_ui(800.0);
        ui.banner(Tone::Info, "Short");
        ui.end_frame();
        let short = ui.widgets()[0].rect.h;
        let mut ui = narrow_ui(200.0);
        ui.banner(Tone::Info, LONG);
        ui.end_frame();
        assert!(ui.widgets()[0].rect.h > short);
        assert_eq!(short, 40.0, "a one-line banner keeps its height");
    }

    #[test]
    fn banner_handles_very_narrow_width_and_long_words() {
        let word = "Supercalifragilisticexpialidocious";
        let mut ui = narrow_ui(60.0);
        ui.banner(Tone::Error, &format!("x {word}"));
        ui.end_frame();
        let rect = ui.widgets()[0].rect;
        let joined: String = runs(&ui)
            .iter()
            .map(|(t, _)| t.clone())
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(joined.replace(' ', ""), format!("x{word}"));
        for (_, r) in runs(&ui) {
            assert!(r.y + r.h <= rect.y + rect.h + 0.01);
        }
    }

    #[test]
    fn content_below_banner_starts_below_its_bottom_edge() {
        let mut ui = narrow_ui(240.0);
        ui.banner(Tone::Warning, LONG);
        ui.label("After the banner");
        ui.end_frame();
        let banner = ui.widgets()[0].rect;
        let after = ui.widgets()[1].rect;
        assert!(
            after.y >= banner.y + banner.h,
            "{after:?} overlaps {banner:?}"
        );
    }

    #[test]
    fn banner_a11y_bounds_cover_the_whole_banner() {
        let mut ui = narrow_ui(240.0);
        ui.banner(Tone::Info, LONG);
        let tree = ui.end_frame();
        let w = ui.widgets()[0].rect;
        let b = tree.root.children[0].bounds;
        assert_eq!((b.x, b.y, b.w, b.h), (w.x, w.y, w.w, w.h));
        let last = runs(&ui).last().unwrap().1;
        assert!(b.y + b.h >= last.y + last.h);
    }

    #[test]
    fn status_wraps_when_wider_than_the_row() {
        let text = "Awaiting evidence from the receiving warehouse supervisor";
        let mut ui = narrow_ui(160.0);
        ui.status(StatusTone::Warning, text);
        ui.label("Next");
        ui.end_frame();
        let chip = ui.widgets()[0].rect;
        assert!(chip.w <= 160.0 && chip.h > 28.0);
        let joined = runs(&ui)[..runs(&ui).len() - 1]
            .iter()
            .map(|(t, _)| t.clone())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(joined, text);
        assert!(ui.widgets()[1].rect.y >= chip.y + chip.h);
    }

    #[test]
    fn short_status_keeps_one_line_height() {
        let mut ui = narrow_ui(800.0);
        ui.status(StatusTone::Success, "Cleared");
        ui.end_frame();
        assert_eq!(ui.widgets()[0].rect.h, 28.0);
        assert_eq!(ui.batch().text_runs.len(), 1);
    }
}
