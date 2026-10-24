//! File input widget.
//!
//! The canvas cannot open a file picker on its own. The widget draws a
//! button-like control and, when activated, raises a [`FilePickRequest`] that
//! the host drains with [`Ui::take_file_pick_request`]. The host opens a hidden
//! `<input type="file">`, reads the chosen file, and delivers it back as an
//! [`InputEvent::FileSelected`]. The widget returns the delivered
//! [`PickedFile`] on the frame the event is processed.

use std::collections::HashMap;
use wham_core::theme::TextRole;

use wham_core::batch::{Material, Quad, TextRun};
use wham_core::input::{InputEvent, KeyCode};
use wham_core::types::{Color, Rect};
use wham_elements::accessibility::A11yState;

use super::{Ui, WidgetInfo, WidgetKind};

/// Model for one file input. Fields mirror the wire node `file_input`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInputModel {
    /// Stable id of the input. Also keys the delivered file.
    pub id: String,
    /// Visible and accessible label.
    pub label: String,
    /// Accepted media types or extensions, as for the HTML `accept` attribute.
    pub accept: Option<String>,
}

impl FileInputModel {
    /// Creates a model that accepts any file.
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            accept: None,
        }
    }

    /// Restricts the accepted media types (for example `"text/csv,.csv"`).
    pub fn with_accept(mut self, accept: impl Into<String>) -> Self {
        self.accept = Some(accept.into());
        self
    }
}

/// A request for the host to open its file picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePickRequest {
    /// Id of the [`FileInputModel`] that asked for a file.
    pub id: String,
    /// Accepted media types, passed to the hidden input's `accept` attribute.
    pub accept: Option<String>,
}

/// A file delivered by the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickedFile {
    pub name: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Per-`Ui` state for file inputs.
#[derive(Debug, Default)]
pub(super) struct FileInputState {
    /// Raised by the widget, drained by the host after the frame.
    pub(super) pick_request: Option<FilePickRequest>,
    /// Chosen file name per model id, shown in the control.
    chosen: HashMap<String, String>,
}

impl Ui {
    /// Emits a file input for `model`.
    ///
    /// Activating the control (click, or Enter/Space while focused) raises a
    /// pick request for the host. Returns the file the host delivered since
    /// the previous frame, if any. The control shows the chosen file name.
    pub fn file_input(&mut self, model: &FileInputModel) -> Option<PickedFile> {
        let rect = self
            .layout
            .next_rect(self.row_height(TextRole::Label, 40.0));
        let id = self.widget_id(&model.id);
        let hovered = self.rect_hovered(id, rect);
        let pressed = self.rect_pressed(id, rect);
        let mut activated = pressed && self.rect_released(id, rect);
        if self.focused == Some(id) {
            activated |= self.events.iter().any(|e| {
                matches!(
                    e,
                    InputEvent::KeyDown {
                        code: KeyCode::Enter,
                        ..
                    }
                ) || matches!(e, InputEvent::KeyDown { code: KeyCode::Other(c), .. } if c == "Space")
            });
        }
        if activated {
            self.focused = Some(id);
            self.file_inputs.pick_request = Some(FilePickRequest {
                id: model.id.clone(),
                accept: model.accept.clone(),
            });
        }

        // Take the delivered file out of the event so the bytes are moved, not cloned.
        let mut picked = None;
        for event in &mut self.events {
            if let InputEvent::FileSelected(ev) = event {
                if ev.id == model.id {
                    picked = Some(PickedFile {
                        name: std::mem::take(&mut ev.name),
                        content_type: std::mem::take(&mut ev.content_type),
                        bytes: std::mem::take(&mut ev.bytes),
                    });
                }
            }
        }
        if let Some(file) = &picked {
            self.file_inputs
                .chosen
                .insert(model.id.clone(), file.name.clone());
        }
        let chosen = self.file_inputs.chosen.get(&model.id).cloned();

        self.widgets.push(WidgetInfo {
            id,
            role: None,
            parent: None,
            kind: WidgetKind::Button,
            label: model.label.clone(),
            value: chosen.clone(),
            rect,
            state: A11yState {
                focused: self.focused == Some(id),
                disabled: false,
                invalid: false,
                required: false,
                expanded: false,
                selected: false,

                ..A11yState::default()
            },
        });

        let bg = if pressed || hovered {
            self.theme.colors.primary
        } else {
            self.theme.colors.surface
        };
        let fg = if pressed || hovered {
            Color::rgba(1.0, 1.0, 1.0, 1.0)
        } else {
            self.theme.colors.text
        };
        let clip = self.effective_clip();
        self.batch.push_quad(
            Quad {
                rect,
                uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                color: bg,
                flags: 0,
            },
            Material::Solid,
            clip,
        );
        let text = match &chosen {
            Some(name) => format!("{}: {}", model.label, name),
            None => format!("{}: no file chosen", model.label),
        };
        self.batch.text_runs.push(TextRun {
            style: self.theme.text_styles.label.clone(),
            rect,
            text,
            color: fg,
            font_size: self.theme.font_px(TextRole::Label, 16.0, self.scale),
            clip,
        });

        picked
    }

    /// Takes the pending file pick request, leaving `None` in its place.
    ///
    /// The request is cleared at the start of each frame, so the host drains
    /// it after every `end_frame`.
    pub fn take_file_pick_request(&mut self) -> Option<FilePickRequest> {
        self.file_inputs.pick_request.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Ui;
    use wham_core::input::{FileSelectedEvent, Modifiers, PointerButton, PointerEvent};
    use wham_core::theme::Theme;
    use wham_core::types::Vec2;

    fn model() -> FileInputModel {
        FileInputModel::new("snapshot", "Receiving CSV").with_accept("text/csv,.csv")
    }

    fn click_at(pos: Vec2) -> Vec<InputEvent> {
        let ev = PointerEvent {
            pos,
            button: Some(PointerButton::Left),
            modifiers: Modifiers::default(),
        };
        vec![InputEvent::PointerDown(ev), InputEvent::PointerUp(ev)]
    }

    fn selected(id: &str, bytes: &[u8]) -> InputEvent {
        InputEvent::FileSelected(FileSelectedEvent {
            id: id.to_string(),
            name: "receiving.csv".to_string(),
            content_type: "text/csv".to_string(),
            bytes: bytes.to_vec(),
        })
    }

    fn frame(ui: &mut Ui, events: Vec<InputEvent>) -> Option<PickedFile> {
        ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
        let picked = ui.file_input(&model());
        ui.end_frame();
        picked
    }

    #[test]
    fn click_raises_pick_request_with_accept() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        assert!(frame(&mut ui, vec![]).is_none());
        let rect = ui.widgets[0].rect;
        let center = Vec2::new(rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
        assert!(ui.take_file_pick_request().is_none());
        frame(&mut ui, click_at(center));
        assert_eq!(
            ui.take_file_pick_request(),
            Some(FilePickRequest {
                id: "snapshot".to_string(),
                accept: Some("text/csv,.csv".to_string()),
            })
        );
        assert!(ui.take_file_pick_request().is_none());
    }

    #[test]
    fn request_is_cleared_on_next_frame() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        frame(&mut ui, vec![]);
        let rect = ui.widgets[0].rect;
        let center = Vec2::new(rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
        frame(&mut ui, click_at(center));
        frame(&mut ui, vec![]);
        assert!(ui.take_file_pick_request().is_none());
    }

    #[test]
    fn delivered_file_reaches_the_app_with_name_type_and_bytes() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        let picked = frame(&mut ui, vec![selected("snapshot", b"sku,qty\nA1,3\n")]);
        assert_eq!(
            picked,
            Some(PickedFile {
                name: "receiving.csv".to_string(),
                content_type: "text/csv".to_string(),
                bytes: b"sku,qty\nA1,3\n".to_vec(),
            })
        );
        // Delivered once only.
        assert!(frame(&mut ui, vec![]).is_none());
    }

    #[test]
    fn file_for_another_input_is_ignored() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        assert!(frame(&mut ui, vec![selected("other", b"x")]).is_none());
    }

    #[test]
    fn a11y_node_is_a_button_with_label_and_chosen_name() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        ui.file_input(&model());
        let tree = ui.end_frame();
        let node = &tree.root.children[0];
        assert_eq!(node.role, crate::accessibility::A11yRole::Button);
        assert_eq!(node.name, "Receiving CSV");
        assert_eq!(node.value, None);

        ui.begin_frame(vec![selected("snapshot", b"a")], 800.0, 600.0, 1.0, 0.0);
        ui.file_input(&model());
        ui.end_frame();
        // The name persists on later frames.
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        ui.file_input(&model());
        let tree = ui.end_frame();
        let node = &tree.root.children[0];
        assert_eq!(node.name, "Receiving CSV");
        assert_eq!(node.value.as_deref(), Some("receiving.csv"));
    }

    #[test]
    fn enter_on_focused_control_raises_request() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        frame(&mut ui, vec![]);
        let rect = ui.widgets[0].rect;
        let center = Vec2::new(rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
        frame(&mut ui, click_at(center));
        ui.take_file_pick_request();
        frame(
            &mut ui,
            vec![InputEvent::KeyDown {
                code: KeyCode::Enter,
                modifiers: Modifiers::default(),
            }],
        );
        assert!(ui.take_file_pick_request().is_some());
    }
}
