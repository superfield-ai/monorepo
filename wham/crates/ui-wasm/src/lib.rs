//! `ui-wasm` — browser-specific layer of the wham GPU-rendered forms library: the WebGL2
//! renderer, the glyph and icon atlases, and the `wasm-bindgen` surface the host page calls.
//!
//! This crate is not a CI test target. `docs/engineering-strategy.md` ("What CI evidence covers")
//! at the repository root records three atlas unit tests that failed natively; the unit tests pass
//! on the host as of 28 October 2026, so bringing the crate into CI needs only a plan feature.

mod atlas;
mod demo;
pub use wham_font::fonts;
pub use wham_font::glyph;
mod icon_atlas;
mod renderer;
pub mod runtime;
mod vertex_upload;

use demo::DemoApp;
use fonts::FaceDescriptor;
use runtime::WasmRuntime;
use ui_core::input::Modifiers;
use wasm_bindgen::prelude::*;
use web_sys::HtmlCanvasElement;

#[wasm_bindgen]
pub struct WasmApp {
    runtime: WasmRuntime<DemoApp>,
}

#[wasm_bindgen]
impl WasmApp {
    #[wasm_bindgen(constructor)]
    pub fn new(
        canvas: HtmlCanvasElement,
        width: f32,
        height: f32,
        scale: f32,
    ) -> Result<WasmApp, JsValue> {
        let app = DemoApp::new();
        let runtime = WasmRuntime::new(&canvas, width, height, scale, app)?;
        Ok(Self { runtime })
    }

    pub fn resize(&mut self, width: f32, height: f32, scale: f32) {
        self.runtime.resize(width, height, scale);
    }

    pub fn set_font_bytes(&mut self, bytes: Vec<u8>) {
        self.runtime.set_font_bytes(bytes);
    }

    /// Append a fallback font to the font chain.
    ///
    /// When a glyph is missing from the primary font (and any earlier
    /// fallbacks), the atlas will try rasterizing from this font before
    /// falling back to the Unicode replacement character (U+FFFD).
    pub fn add_fallback_font(&mut self, bytes: Vec<u8>) {
        self.runtime.add_fallback_font(bytes);
    }

    /// Declare a font face, like a CSS `@font-face` rule. `bytes` is a TTF, OTF or WOFF2 file.
    ///
    /// `weight_min` and `weight_max` give the weights the face serves. Pass 0 for both to read
    /// them from the font: a variable font serves its whole `wght` axis, a static font serves
    /// 400. `italic` marks an italic face. Text selects the face with a text style's family,
    /// weight and slant. Returns an error that names why the bytes were refused.
    pub fn declare_font_face(
        &mut self,
        family: &str,
        weight_min: u16,
        weight_max: u16,
        italic: bool,
        bytes: Vec<u8>,
    ) -> Result<(), JsValue> {
        let mut descriptor = FaceDescriptor::new(family);
        if weight_min != 0 || weight_max != 0 {
            descriptor = descriptor.weight_range(weight_min, weight_max);
        }
        if italic {
            descriptor = descriptor.italic();
        }
        self.runtime
            .declare_font_face(descriptor, bytes)
            .map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Set the families tried, in order, after `family` for characters it lacks.
    pub fn set_font_fallback(&mut self, family: &str, chain: Vec<String>) {
        let chain: Vec<&str> = chain.iter().map(String::as_str).collect();
        self.runtime.set_font_fallback(family, &chain);
    }

    /// Set the family that unstyled text uses. It also ends every fallback chain.
    pub fn set_default_font_family(&mut self, family: &str) {
        self.runtime.set_default_font_family(family);
    }

    /// Load an icon pack from a sprite sheet PNG (raw RGBA bytes) and a JSON
    /// manifest describing the icon positions within the texture.
    ///
    /// The manifest format is:
    /// ```json
    /// {
    ///   "name": "my-icons",
    ///   "texture_size": [512, 512],
    ///   "icons": [
    ///     { "name": "check", "x": 0, "y": 0, "w": 24, "h": 24 },
    ///     ...
    ///   ]
    /// }
    /// ```
    pub fn load_icon_pack(
        &mut self,
        rgba_pixels: Vec<u8>,
        width: u32,
        height: u32,
        metadata_json: &str,
    ) -> Result<(), JsValue> {
        self.runtime
            .load_icon_pack(rgba_pixels, width, height, metadata_json)
            .map_err(|e| JsValue::from_str(&e))
    }

    pub fn frame(&mut self, timestamp_ms: f64) -> Result<JsValue, JsValue> {
        self.runtime.frame(timestamp_ms)
    }

    // The argument list is the JavaScript call signature of the exported method, so a parameter
    // struct would break callers.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_pointer_down(
        &mut self,
        x: f32,
        y: f32,
        button: u16,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) {
        self.runtime.handle_pointer_down(
            x,
            y,
            button,
            Modifiers {
                ctrl,
                alt,
                shift,
                meta,
            },
        );
    }

    // The argument list is the JavaScript call signature of the exported method, so a parameter
    // struct would break callers.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_pointer_up(
        &mut self,
        x: f32,
        y: f32,
        button: u16,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) {
        self.runtime.handle_pointer_up(
            x,
            y,
            button,
            Modifiers {
                ctrl,
                alt,
                shift,
                meta,
            },
        );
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
        self.runtime
            .handle_pointer_move(x, y, ctrl, alt, shift, meta);
    }

    // The argument list is the JavaScript call signature of the exported method, so a parameter
    // struct would break callers.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_wheel(
        &mut self,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) {
        self.runtime.handle_wheel(
            x,
            y,
            dx,
            dy,
            Modifiers {
                ctrl,
                alt,
                shift,
                meta,
            },
        );
    }

    pub fn handle_key_down(&mut self, code: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) {
        self.runtime.handle_key_down(code, ctrl, alt, shift, meta);
    }

    pub fn handle_key_up(&mut self, code: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) {
        self.runtime.handle_key_up(code, ctrl, alt, shift, meta);
    }

    pub fn handle_text_input(&mut self, text: String) {
        self.runtime.handle_text_input(text);
    }

    pub fn handle_composition_start(&mut self) {
        self.runtime.handle_composition_start();
    }

    pub fn handle_composition_update(&mut self, text: String) {
        self.runtime.handle_composition_update(text);
    }

    pub fn handle_composition_end(&mut self, text: String) {
        self.runtime.handle_composition_end(text);
    }

    pub fn handle_paste(&mut self, text: String) {
        self.runtime.handle_paste(text);
    }

    pub fn take_clipboard_request(&mut self) -> Option<String> {
        self.runtime.take_clipboard_request()
    }

    /// Take the pending file pick request as `{ id, accept }`, or `null`.
    ///
    /// `accept` is `null` when the input accepts any file. The host opens a
    /// hidden `<input type="file">` and answers with `handle_file_selected`.
    pub fn take_file_pick_request(&mut self) -> JsValue {
        let Some(req) = self.runtime.take_file_pick_request() else {
            return JsValue::NULL;
        };
        let obj = js_sys::Object::new();
        let accept = req.accept.map_or(JsValue::NULL, |a| JsValue::from_str(&a));
        let _ = js_sys::Reflect::set(&obj, &"id".into(), &JsValue::from_str(&req.id));
        let _ = js_sys::Reflect::set(&obj, &"accept".into(), &accept);
        obj.into()
    }

    /// Deliver the file the user chose for the file input `id`.
    pub fn handle_file_selected(
        &mut self,
        id: String,
        name: String,
        content_type: String,
        bytes: Vec<u8>,
    ) {
        self.runtime
            .handle_file_selected(id, name, content_type, bytes);
    }

    /// The last file the demo app received, as `{ name, type, bytes }`, or
    /// `null`. Lets browser tests observe what reached the app.
    pub fn received_file(&mut self) -> JsValue {
        let Some(file) = self.runtime.app_mut().received_file() else {
            return JsValue::NULL;
        };
        let obj = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&obj, &"name".into(), &JsValue::from_str(&file.name));
        let _ = js_sys::Reflect::set(&obj, &"type".into(), &JsValue::from_str(&file.content_type));
        let _ = js_sys::Reflect::set(
            &obj,
            &"bytes".into(),
            &js_sys::Uint8Array::from(file.bytes.as_slice()),
        );
        obj.into()
    }

    /// Notify the renderer that the WebGL context has been lost.
    ///
    /// While the context is lost, `frame()` will skip all GPU work but
    /// continue updating application state so no user data is lost.
    pub fn notify_context_lost(&mut self) {
        self.runtime.notify_context_lost();
    }

    /// Recreate all GPU resources after a WebGL context restoration.
    ///
    /// Must be called from the `webglcontextrestored` event handler.
    /// Returns an error if resource creation fails.
    pub fn reinitialize_renderer(&mut self) -> Result<(), JsValue> {
        self.runtime.reinitialize_renderer()
    }

    /// Update the safe area insets in logical (CSS) pixels.
    ///
    /// Call this on page load, on every `resize` event, and on every
    /// `orientationchange` event. Values correspond to
    /// `env(safe-area-inset-top/right/bottom/left)`. On desktop or
    /// SE-style phones without hardware cutouts all values should be `0`.
    pub fn set_safe_area_insets(&mut self, top: f32, right: f32, bottom: f32, left: f32) {
        self.runtime.set_safe_area_insets(top, right, bottom, left);
    }

    // -----------------------------------------------------------------
    // Theming
    // -----------------------------------------------------------------

    /// Switch to the built-in dark (`dark = true`) or light (`dark = false`) theme.
    pub fn set_theme(&mut self, dark: bool) {
        self.runtime.set_theme(dark);
    }

    /// Apply a fully custom theme via individual RGBA components.
    ///
    /// All channel values should be in `[0.0, 1.0]`.  Accessibility
    /// preferences (reduced_motion, high_contrast, font_scale) stored on the
    /// current theme are preserved.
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
        self.runtime.set_custom_theme(
            bg_r,
            bg_g,
            bg_b,
            surface_r,
            surface_g,
            surface_b,
            text_r,
            text_g,
            text_b,
            text_muted_r,
            text_muted_g,
            text_muted_b,
            primary_r,
            primary_g,
            primary_b,
            error_r,
            error_g,
            error_b,
            success_r,
            success_g,
            success_b,
            focus_ring_r,
            focus_ring_g,
            focus_ring_b,
            focus_ring_a,
        );
    }

    /// Set focus to the widget with the given ID.
    /// Called from the accessibility mirror when the screen reader moves focus.
    pub fn set_focus(&mut self, id: f64) {
        self.runtime.set_focus(id as u64);
    }

    /// Returns `true` if any widget currently has focus.
    pub fn has_focused_widget(&self) -> bool {
        self.runtime.has_focused_widget()
    }

    /// Returns the kind of the focused widget as a string (e.g. "textinput",
    /// "button"), or `null` if no widget is focused.
    pub fn focused_widget_kind(&self) -> JsValue {
        match self.runtime.focused_widget_kind_str() {
            Some(kind) => JsValue::from_str(kind),
            None => JsValue::NULL,
        }
    }

    /// Returns the focused widget's bounding rect as [x, y, w, h] in canvas
    /// pixels, or `null` if no widget is focused.
    pub fn focused_widget_rect(&self) -> JsValue {
        match self.runtime.focused_widget_rect() {
            Some([x, y, w, h]) => {
                let arr = js_sys::Float32Array::new_with_length(4);
                arr.copy_from(&[x, y, w, h]);
                arr.into()
            }
            None => JsValue::NULL,
        }
    }

    // -----------------------------------------------------------------
    // Autofill / password-manager bridge
    // -----------------------------------------------------------------

    /// Return the current text value of the form field at `field_id` (a
    /// dot-separated path string such as `"email"` or `"profile.name"`).
    ///
    /// Returns an empty string when the path does not exist or when the field
    /// is not a text field.
    pub fn get_field_value(&self, field_id: &str) -> String {
        self.runtime.get_field_value(field_id)
    }

    /// Set the text value of the form field at `field_id`.
    ///
    /// This is called by the `AutofillBridge` when the browser autofill or a
    /// password manager fills a hidden DOM `<input>`, forwarding the value into
    /// the WASM form model.  Non-existent paths and non-text fields are silently
    /// ignored.
    pub fn set_field_value(&mut self, field_id: &str, value: &str) {
        self.runtime.set_field_value(field_id, value);
    }

    /// Return a JS array of `{ id, autocomplete, type }` objects describing
    /// all form fields that carry an autofill hint.
    ///
    /// The `AutofillBridge` calls this once at init time to know which hidden
    /// `<input>` elements to create so that browser autofill and third-party
    /// password managers can discover and fill the fields.
    pub fn list_autofill_fields(&self) -> JsValue {
        self.runtime.list_autofill_fields()
    }

    /// Switch the active scenario by name.
    ///
    /// Called from the host page after reading the `?scenario=` query
    /// parameter.  Recognised values: `"sign-in"`, `"checkout"`,
    /// `"notifications"`, `"dynamic"`, `"nested"`, `"upload"`, `"workspace"`.  Any other value (or no
    /// value) leaves the app in its default mode.
    pub fn set_scenario(&mut self, scenario: &str) {
        self.runtime.app_mut().set_scenario(scenario);
    }
}
