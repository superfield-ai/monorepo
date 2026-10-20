//! Date parsing and validation, plus the `date_field` widget.
//!
//! The field is typed text with the placeholder `YYYY-MM-DD`. It reuses
//! `text_input`, so editing, selection and clipboard work as for any text box.
//! The widget yields the ISO date string only when the text is a real date.

use wham_core::batch::{Material, Quad};
use wham_core::types::Rect;
use wham_elements::accessibility::A11yRole;
use wham_elements::form::{FieldValue, Form, FormPath};
use wham_elements::text::TextBuffer;

use super::Ui;

/// Format hint shown as the placeholder and appended to the accessible name.
const FORMAT_HINT: &str = "YYYY-MM-DD";

pub use wham_elements::date::{days_in_month, is_leap_year, parse_iso_date, DateError, IsoDate};

impl Ui {
    /// Emits a date field backed by `buffer` and returns the ISO date (`YYYY-MM-DD`)
    /// when the text is a real date, otherwise `None`.
    ///
    /// Empty text is `None` and not flagged. Non-empty text that is not a real date
    /// is flagged invalid in the widget info and underlined in the error colour.
    pub fn date_field(&mut self, label: &str, buffer: &mut TextBuffer) -> Option<String> {
        self.text_input(label, buffer, FORMAT_HINT);
        let parsed = parse_iso_date(buffer.text());
        let invalid = !buffer.text().is_empty() && parsed.is_err();
        if let Some(w) = self.widgets.last_mut() {
            // The id was hashed from `label`; only the exposed name carries the format.
            w.role = Some(A11yRole::DateField);
            w.label = format!("{label} ({FORMAT_HINT})");
            if invalid {
                w.state.invalid = true;
                let r = w.rect;
                let clip = self.active_clip;
                self.batch.push_quad(
                    Quad {
                        rect: Rect::new(r.x, r.y + r.h - 2.0, r.w, 2.0),
                        uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                        color: self.theme.colors.error,
                        flags: 0,
                    },
                    Material::Solid,
                    clip,
                );
            }
        }
        parsed.ok().map(|d| d.to_string())
    }

    /// Date field bound to the [`FieldType::Date`](wham_elements::form::FieldType::Date)
    /// field at `path`. Edits are written back to the form as text, so
    /// [`Form::validate`] sees what the user typed. Returns the ISO date when it is real.
    pub fn date_field_for(
        &mut self,
        form: &mut Form,
        path: &FormPath,
        label: &str,
    ) -> Option<String> {
        let mut buf = self.form_buffers.remove(path).unwrap_or_else(|| {
            let initial = match form.state().get_field(path).map(|fs| &fs.value) {
                Some(FieldValue::Text(s)) => s.clone(),
                _ => String::new(),
            };
            TextBuffer::new(initial)
        });
        let before = buf.text().to_string();
        let out = self.date_field(label, &mut buf);
        if buf.text() != before {
            form.set_value(path, FieldValue::Text(buf.text().to_string()));
        }
        self.form_buffers.insert(path.clone(), buf);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wham_core::input::{InputEvent, Modifiers, PointerEvent, TextInputEvent};
    use wham_core::theme::Theme;
    use wham_core::types::Vec2;

    fn frame(ui: &mut Ui, buf: &mut TextBuffer, events: Vec<InputEvent>) -> Option<String> {
        ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
        let out = ui.date_field("Evaluation date", buf);
        ui.end_frame();
        out
    }

    fn click(pos: Vec2) -> Vec<InputEvent> {
        let ev = PointerEvent {
            pos,
            button: Some(wham_core::input::PointerButton::Left),
            modifiers: Modifiers::default(),
        };
        vec![InputEvent::PointerDown(ev), InputEvent::PointerUp(ev)]
    }

    #[test]
    fn typing_yields_iso_date_only_when_valid() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        let mut buf = TextBuffer::new("");
        assert_eq!(frame(&mut ui, &mut buf, vec![]), None);
        // Focus the field by clicking it.
        let rect = ui.widgets()[0].rect;
        frame(
            &mut ui,
            &mut buf,
            click(Vec2::new(rect.x + 5.0, rect.y + 5.0)),
        );
        let type_text = |t: &str| {
            vec![InputEvent::TextInput(TextInputEvent {
                text: t.to_string(),
            })]
        };
        assert_eq!(frame(&mut ui, &mut buf, type_text("2026-02-3")), None);
        assert!(ui.widgets()[0].state.invalid);
        assert_eq!(buf.text(), "2026-02-3");
        assert_eq!(frame(&mut ui, &mut buf, type_text("0")), None);
        assert!(ui.widgets()[0].state.invalid, "Feb 30 is not a date");
        buf.set_text("2026-02-28");
        assert_eq!(
            frame(&mut ui, &mut buf, vec![]),
            Some("2026-02-28".to_string())
        );
        let w = &ui.widgets()[0];
        assert!(!w.state.invalid);
        assert_eq!(w.value.as_deref(), Some("2026-02-28"));
    }

    #[test]
    fn empty_is_none_and_not_invalid() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        let mut buf = TextBuffer::new("");
        assert_eq!(frame(&mut ui, &mut buf, vec![]), None);
        assert!(!ui.widgets()[0].state.invalid);
    }

    #[test]
    fn date_field_has_its_own_role_and_a_named_format() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        let mut buf = TextBuffer::new("");
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        ui.date_field("Evaluation date", &mut buf);
        let tree = ui.end_frame();
        let node = &tree.root.children[0];
        assert_eq!(node.role, A11yRole::DateField);
        assert_eq!(node.name, "Evaluation date (YYYY-MM-DD)");
    }

    #[test]
    fn bound_date_field_writes_text_to_the_form() {
        use wham_elements::form::{FieldType, FormSchema};
        let schema = FormSchema::new("policy")
            .field("evaluated_on", FieldType::Date)
            .required("evaluated_on");
        let mut form = Form::new(schema);
        let path = FormPath::root().push("evaluated_on");
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        let run = |ui: &mut Ui, form: &mut Form, events: Vec<InputEvent>| {
            ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
            let out = ui.date_field_for(form, &path, "Evaluation date");
            ui.end_frame();
            out
        };
        run(&mut ui, &mut form, vec![]);
        let rect = ui.widgets()[0].rect;
        run(
            &mut ui,
            &mut form,
            click(Vec2::new(rect.x + 5.0, rect.y + 5.0)),
        );
        let type_text = |t: &str| {
            vec![InputEvent::TextInput(TextInputEvent {
                text: t.to_string(),
            })]
        };
        assert_eq!(run(&mut ui, &mut form, type_text("2026-02-30")), None);
        assert!(
            form.validate().is_err(),
            "Feb 30 reaches the form and is refused"
        );
        // A new buffer starts from the form's value.
        ui.form_buffers.remove(&path);
        form.set_value(&path, FieldValue::Text("2026-02-28".into()));
        let out = run(&mut ui, &mut form, vec![]);
        assert_eq!(out.as_deref(), Some("2026-02-28"));
        assert!(form.validate().is_ok());
        assert_eq!(form.date_value(&path).as_deref(), Some("2026-02-28"));
    }
}
