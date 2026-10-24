use serde::Serialize;
use wasm_bindgen::JsValue;
use web_sys::HtmlCanvasElement;

use ui_core::app::FormApp;
use ui_core::form::Form;
use ui_core::icon::IconPack;
use ui_core::input::{
    FileSelectedEvent, InputEvent, KeyCode, Modifiers, PointerButton, PointerEvent, TextInputEvent,
};
use ui_core::theme::Theme;
use ui_core::types::Vec2;
use ui_core::ui::{FilePickRequest, Ui, WidgetKind};

use ui_core::batch::TextStyle;

use crate::fonts::{FaceDescriptor, FontLoadError};
use crate::renderer::{resolve_text_runs, Renderer};

/// A reusable runtime that drives any `FormApp` implementation in the browser.
///
/// `WasmRuntime` owns the `Ui`, `Renderer`, `Form`, event queue, and the
/// application itself. It provides the frame loop, event forwarding,
/// accessibility tree export, and clipboard request plumbing so that
/// `FormApp` implementations only need to define *what* to render.
pub struct WasmRuntime<A: FormApp> {
    app: A,
    ui: Ui,
    renderer: Renderer,
    form: Form,
    events: Vec<InputEvent>,
    width: f32,
    height: f32,
    scale: f32,
    clipboard_request: Option<String>,
    file_pick_request: Option<FilePickRequest>,
}

impl<A: FormApp> WasmRuntime<A> {
    /// Create a new runtime for the given `FormApp`.
    ///
    /// Initializes the `Ui`, `Renderer`, and `Form` (from `app.schema()`).
    pub fn new(
        canvas: &HtmlCanvasElement,
        width: f32,
        height: f32,
        scale: f32,
        app: A,
    ) -> Result<Self, JsValue> {
        let renderer = Renderer::new(canvas, width, height)?;
        let theme = Theme::default_light();
        let mut ui = Ui::new(width, height, theme);
        // Caret placement and click-to-position measure with the fonts that draw: the same
        // registry the atlas shapes with, never a guessed ratio of the size.
        let registry = renderer.registry();
        ui.set_char_advance(Box::new(move |ch, font_size| {
            registry
                .borrow_mut()
                .char_advance(&TextStyle::default(), ch, font_size)
        }));
        let form = Form::new(app.schema());
        Ok(Self {
            app,
            ui,
            renderer,
            form,
            events: Vec::new(),
            width,
            height,
            scale,
            clipboard_request: None,
            file_pick_request: None,
        })
    }

    /// Return a mutable reference to the application.
    pub fn app_mut(&mut self) -> &mut A {
        &mut self.app
    }

    /// Run one frame: begin, build UI, end, resolve text, render.
    ///
    /// Returns the accessibility tree as a `JsValue` for the a11y mirror.
    pub fn frame(&mut self, timestamp_ms: f64) -> Result<JsValue, JsValue> {
        let events = std::mem::take(&mut self.events);
        self.ui
            .begin_frame(events, self.width, self.height, self.scale, timestamp_ms);

        self.app.build(&mut self.ui, &mut self.form);

        let a11y = self.ui.end_frame();
        self.clipboard_request = self.ui.take_clipboard_request();
        // Latch the request until the host takes it, so a second frame before
        // the host drains it cannot drop it.
        if let Some(request) = self.ui.take_file_pick_request() {
            self.file_pick_request = Some(request);
        }
        let mut batch = self.ui.take_batch();

        // Advance the atlas frame counter for LRU tracking, then resolve
        // text runs into vertex quads (rasterization + quad generation)
        // BEFORE the render pass, so the renderer receives a complete batch.
        self.renderer.atlas_mut().begin_frame();
        resolve_text_runs(&mut batch, self.renderer.atlas_mut());

        let dirty = self.ui.dirty_tracker();
        self.renderer.render_with_dirty(&batch, Some(dirty))?;

        let serializer =
            serde_wasm_bindgen::Serializer::new().serialize_large_number_types_as_bigints(true);
        let a11y_json = a11y.serialize(&serializer).unwrap_or(JsValue::NULL);
        Ok(a11y_json)
    }

    /// Resize the renderer and update stored dimensions.
    pub fn resize(&mut self, width: f32, height: f32, scale: f32) {
        self.width = width;
        self.height = height;
        self.scale = scale;
        self.renderer.resize(width, height);
        // Window resize invalidates every widget's position/size — force a
        // full rebuild on the next frame.
        self.ui.invalidate_all();
    }

    /// Forward a font to the renderer's text atlas.
    pub fn set_font_bytes(&mut self, bytes: Vec<u8>) {
        self.renderer.set_font_bytes(bytes);
        self.ui.invalidate_all();
    }

    /// Append a fallback font to the renderer's text atlas fallback chain.
    pub fn add_fallback_font(&mut self, bytes: Vec<u8>) {
        self.renderer.add_fallback_font(bytes);
        self.ui.invalidate_all();
    }

    /// Declare a font face (TTF, OTF or WOFF2 bytes) in a family. Text measured before the face
    /// arrived is laid out again.
    pub fn declare_font_face(
        &mut self,
        descriptor: FaceDescriptor,
        bytes: Vec<u8>,
    ) -> Result<(), FontLoadError> {
        let result = self.renderer.atlas_mut().declare_face(descriptor, bytes);
        self.ui.invalidate_all();
        result
    }

    /// Set the families tried, in order, after `family`.
    pub fn set_font_fallback(&mut self, family: &str, chain: &[&str]) {
        self.renderer.atlas_mut().set_fallback(family, chain);
        self.ui.invalidate_all();
    }

    /// Set the family that unstyled text uses and that ends every fallback chain.
    pub fn set_default_font_family(&mut self, family: &str) {
        self.renderer.atlas_mut().set_default_family(family);
        self.ui.invalidate_all();
    }

    /// Load an icon pack from raw RGBA pixel data and a JSON manifest.
    pub fn load_icon_pack(
        &mut self,
        rgba_pixels: Vec<u8>,
        width: u32,
        height: u32,
        metadata_json: &str,
    ) -> Result<(), String> {
        let pack = IconPack::from_manifest(metadata_json)?;
        self.ui.set_icon_pack(pack.clone());
        self.renderer
            .icon_atlas_mut()
            .load(rgba_pixels, width, height, pack);
        Ok(())
    }

    // -----------------------------------------------------------------
    // Event forwarding
    // -----------------------------------------------------------------

    pub fn handle_pointer_down(&mut self, x: f32, y: f32, button: u16, modifiers: Modifiers) {
        self.events.push(InputEvent::PointerDown(PointerEvent {
            pos: Vec2::new(x, y),
            button: Some(map_button(button)),
            modifiers,
        }));
    }

    pub fn handle_pointer_up(&mut self, x: f32, y: f32, button: u16, modifiers: Modifiers) {
        self.events.push(InputEvent::PointerUp(PointerEvent {
            pos: Vec2::new(x, y),
            button: Some(map_button(button)),
            modifiers,
        }));
    }

    pub fn handle_pointer_move(
        &mut self,
        x: f32,
        y: f32,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) {
        self.events.push(InputEvent::PointerMove(PointerEvent {
            pos: Vec2::new(x, y),
            button: None,
            modifiers: Modifiers {
                ctrl,
                alt,
                shift,
                meta,
            },
        }));
    }

    pub fn handle_wheel(&mut self, x: f32, y: f32, dx: f32, dy: f32, modifiers: Modifiers) {
        self.events.push(InputEvent::PointerWheel {
            pos: Vec2::new(x, y),
            delta: Vec2::new(dx, dy),
            modifiers,
        });
    }

    pub fn handle_key_down(&mut self, code: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) {
        self.events.push(InputEvent::KeyDown {
            code: KeyCode::from_code_str(code),
            modifiers: Modifiers {
                ctrl,
                alt,
                shift,
                meta,
            },
        });
    }

    pub fn handle_key_up(&mut self, code: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) {
        self.events.push(InputEvent::KeyUp {
            code: KeyCode::from_code_str(code),
            modifiers: Modifiers {
                ctrl,
                alt,
                shift,
                meta,
            },
        });
    }

    pub fn handle_text_input(&mut self, text: String) {
        self.events
            .push(InputEvent::TextInput(TextInputEvent { text }));
    }

    pub fn handle_composition_start(&mut self) {
        self.events.push(InputEvent::CompositionStart);
    }

    pub fn handle_composition_update(&mut self, text: String) {
        self.events.push(InputEvent::CompositionUpdate(text));
    }

    pub fn handle_composition_end(&mut self, text: String) {
        self.events.push(InputEvent::CompositionEnd(text));
    }

    pub fn handle_paste(&mut self, text: String) {
        self.events.push(InputEvent::Paste(text));
    }

    /// Deliver a file chosen in the host's hidden file input.
    ///
    /// `id` is the id from the [`FilePickRequest`] that opened the picker.
    pub fn handle_file_selected(
        &mut self,
        id: String,
        name: String,
        content_type: String,
        bytes: Vec<u8>,
    ) {
        self.events
            .push(InputEvent::FileSelected(FileSelectedEvent {
                id,
                name,
                content_type,
                bytes,
            }));
    }

    // -----------------------------------------------------------------
    // Focus & accessibility queries
    // -----------------------------------------------------------------

    /// Set focus to the widget with the given ID.
    pub fn set_focus(&mut self, id: u64) {
        self.ui.set_focus_by_id(id);
    }

    /// Returns `true` if any widget currently has focus.
    pub fn has_focused_widget(&self) -> bool {
        self.ui.focused_id().is_some()
    }

    /// Returns the kind of the focused widget as a string, or `None`.
    pub fn focused_widget_kind_str(&self) -> Option<&'static str> {
        self.ui.focused_widget_kind().map(|k| match k {
            WidgetKind::Label => "label",
            WidgetKind::Button => "button",
            WidgetKind::Checkbox => "checkbox",
            WidgetKind::Radio => "radio",
            WidgetKind::TextInput => "textinput",
            WidgetKind::Select => "select",
            WidgetKind::Group => "group",
            _ => "unknown",
        })
    }

    /// Returns the bounding rect [x, y, w, h] of the focused widget, or `None`.
    pub fn focused_widget_rect(&self) -> Option<[f32; 4]> {
        self.ui.focused_widget_rect().map(|r| [r.x, r.y, r.w, r.h])
    }

    /// Take the clipboard request, if any.
    pub fn take_clipboard_request(&mut self) -> Option<String> {
        self.clipboard_request.take()
    }

    /// Take the file pick request, if any.
    pub fn take_file_pick_request(&mut self) -> Option<FilePickRequest> {
        self.file_pick_request.take()
    }

    // -----------------------------------------------------------------
    // Safe area
    // -----------------------------------------------------------------

    /// Update the safe area insets in logical (CSS) pixels.
    ///
    /// Should be called on initial load, on every `resize` event, and on
    /// every `orientationchange` event so that layout always reflects the
    /// current hardware cutout geometry.
    ///
    /// `top`, `right`, `bottom`, `left` correspond to
    /// `env(safe-area-inset-top/right/bottom/left)`.
    pub fn set_safe_area_insets(&mut self, top: f32, right: f32, bottom: f32, left: f32) {
        self.ui.set_safe_area_insets([top, right, bottom, left]);
    }

    // -----------------------------------------------------------------
    // Theming
    // -----------------------------------------------------------------

    /// Switch to the built-in dark (`dark = true`) or light (`dark = false`) theme.
    ///
    /// Call this from JS whenever `prefers-color-scheme` changes or when the
    /// user toggles the theme manually.
    pub fn set_theme(&mut self, dark: bool) {
        let theme = if dark { Theme::dark() } else { Theme::light() };
        *self.ui.theme_mut() = theme;
    }

    /// Apply a fully custom theme via individual RGBA color components.
    ///
    /// All channel values should be in `[0.0, 1.0]`.  Accessibility
    /// preferences (reduced_motion, high_contrast, font_scale) stored on
    /// the current theme are preserved so they are not silently overwritten.
    #[allow(clippy::too_many_arguments)]
    pub fn set_custom_theme(
        &mut self,
        bg_r: f32,
        bg_g: f32,
        bg_b: f32,
        surface_r: f32,
        surface_g: f32,
        surface_b: f32,
        text_r: f32,
        text_g: f32,
        text_b: f32,
        text_muted_r: f32,
        text_muted_g: f32,
        text_muted_b: f32,
        primary_r: f32,
        primary_g: f32,
        primary_b: f32,
        error_r: f32,
        error_g: f32,
        error_b: f32,
        success_r: f32,
        success_g: f32,
        success_b: f32,
        focus_ring_r: f32,
        focus_ring_g: f32,
        focus_ring_b: f32,
        focus_ring_a: f32,
    ) {
        use ui_core::types::Color;
        let t = self.ui.theme_mut();
        t.colors.background = Color::rgba(bg_r, bg_g, bg_b, 1.0);
        t.colors.surface = Color::rgba(surface_r, surface_g, surface_b, 1.0);
        t.colors.text = Color::rgba(text_r, text_g, text_b, 1.0);
        t.colors.text_muted = Color::rgba(text_muted_r, text_muted_g, text_muted_b, 1.0);
        t.colors.primary = Color::rgba(primary_r, primary_g, primary_b, 1.0);
        t.colors.error = Color::rgba(error_r, error_g, error_b, 1.0);
        t.colors.success = Color::rgba(success_r, success_g, success_b, 1.0);
        t.colors.focus_ring = Color::rgba(focus_ring_r, focus_ring_g, focus_ring_b, focus_ring_a);
    }

    // -----------------------------------------------------------------
    // Autofill / password-manager bridge
    // -----------------------------------------------------------------

    /// Return the current text value of a form field identified by its dot-path
    /// string (e.g. `"email"` or `"profile.name"`).
    ///
    /// Returns an empty string when the path does not exist or when the field
    /// holds a non-text value (booleans, numbers, selections, groups).
    ///
    /// Called by the JS `AutofillBridge` when it needs to sync the current
    /// WASM-side value back to a hidden DOM `<input>` after a programmatic
    /// field update (e.g. to trigger the browser's save-password prompt).
    pub fn get_field_value(&self, field_id: &str) -> String {
        use ui_core::form::{FieldValue, FormPath};
        let parts: Vec<String> = field_id.split('.').map(|s| s.to_string()).collect();
        let path = FormPath(parts);
        if let Some(field_state) = self.form.state().get_field(&path) {
            if let FieldValue::Text(ref v) = field_state.value {
                return v.clone();
            }
        }
        String::new()
    }

    /// Set the text value of a form field, forwarding an autofill value from
    /// a hidden DOM `<input>` into the WASM form model.
    ///
    /// The `field_id` is the dot-separated path string for the field
    /// (e.g. `"email"` or `"profile.name"`).  Non-existent paths are silently
    /// ignored.  Only `FieldValue::Text` fields are updated; calling this on a
    /// numeric or boolean field is a no-op.
    ///
    /// The update goes through `Form::set_value`, so it creates a history
    /// snapshot and marks the field as touched/dirty, exactly as if the user
    /// had typed the value themselves.
    pub fn set_field_value(&mut self, field_id: &str, value: &str) {
        use ui_core::form::{FieldValue, FormPath};
        let parts: Vec<String> = field_id.split('.').map(|s| s.to_string()).collect();
        let path = FormPath(parts);
        // Only update if the field exists and holds a Text value.
        if let Some(field_state) = self.form.state().get_field(&path) {
            if matches!(field_state.value, FieldValue::Text(_)) {
                let _ = self
                    .form
                    .set_value(&path, FieldValue::Text(value.to_string()));
            }
        }
    }

    /// Return a JSON array describing all form fields that have an autofill
    /// hint set.  The JS `AutofillBridge` calls this once at init time to
    /// know which hidden `<input>` elements to create.
    ///
    /// Each element in the array is an object with the shape:
    /// ```json
    /// { "id": "email", "autocomplete": "email", "type": "email" }
    /// ```
    ///
    /// Returns `JsValue::NULL` on serialisation failure (should not happen in
    /// practice).
    pub fn list_autofill_fields(&self) -> JsValue {
        // Build a JSON array of { id, autocomplete, type } objects for all
        // fields that carry an AutocompleteHint, then serialise to JsValue.
        let schema = self.form.schema();
        let arr = Self::collect_autofill_json(schema.fields.as_slice(), "");
        // `serde_json::Value` objects serialise as JS `Map`s by default, which
        // the bridge cannot destructure.  Emit plain objects.
        let serializer = serde_wasm_bindgen::Serializer::new().serialize_maps_as_objects(true);
        match arr.serialize(&serializer) {
            Ok(v) => v,
            Err(_) => JsValue::NULL,
        }
    }

    /// Recursive helper that collects autofill-annotated fields into a
    /// `Vec<serde_json::Value>`, walking into `Group` fields.
    fn collect_autofill_json(
        fields: &[ui_core::form::FieldSchema],
        prefix: &str,
    ) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for field in fields {
            let full_id: String = if prefix.is_empty() {
                field.id.clone()
            } else {
                format!("{}.{}", prefix, field.id)
            };

            if let Some(ref hint) = field.autocomplete {
                out.push(serde_json::json!({
                    "id": full_id,
                    "autocomplete": hint.as_str(),
                    "type": hint.input_type(),
                }));
            }

            if let ui_core::form::FieldType::Group {
                fields: ref children,
                ..
            } = field.field_type
            {
                let child_prefix: String = if prefix.is_empty() {
                    field.id.clone()
                } else {
                    format!("{}.{}", prefix, field.id)
                };
                out.extend(Self::collect_autofill_json(children, &child_prefix));
            }
        }
        out
    }

    // -----------------------------------------------------------------
    // Context loss
    // -----------------------------------------------------------------

    /// Notify the renderer that the WebGL context has been lost.
    pub fn notify_context_lost(&mut self) {
        self.renderer.notify_context_lost();
    }

    /// Recreate all GPU resources after a WebGL context restoration.
    pub fn reinitialize_renderer(&mut self) -> Result<(), JsValue> {
        self.renderer.reinitialize()
    }
}

fn map_button(button: u16) -> PointerButton {
    match button {
        0 => PointerButton::Left,
        1 => PointerButton::Middle,
        2 => PointerButton::Right,
        other => PointerButton::Other(other),
    }
}
