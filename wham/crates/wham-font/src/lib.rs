//! `wham-font` — the font registry and text shaping shared by layout and drawing.
//!
//! Layout (`ui-core`) and drawing (`ui-wasm`) both measure text here, so a width measured
//! while laying out equals the width drawn, kerning and ligatures included. Shaping is
//! HarfRust, parsing is `skrifa`: bought, not built. See "Font dependencies" in
//! `wham/ARCHITECTURE.md`.

pub mod fonts;
pub mod glyph;
pub mod itemize;

use fonts::{FaceDescriptor, FontRegistry};

/// Wham's synthetic regular test face. It is drawn from rectangles by
/// `scripts/gen-test-fonts.py`, covers space, `A`, `V`, `B`, `f`, `i` and the `fi` ligature,
/// and is dual licensed like wham. Every other character measures as `.notdef`, half an em.
pub const TEST_FONT: &[u8] = include_bytes!("../tests/fonts/WhamTest-Regular.ttf");

/// Family name of [`TEST_FONT`].
pub const TEST_FAMILY: &str = "Wham Test";

impl FontRegistry {
    /// A registry holding only the synthetic test font as the default family. A headless `Ui`
    /// starts with it, so a host-less layout is measured from a real font, never guessed from
    /// the size.
    pub fn with_test_font() -> Self {
        let mut registry = FontRegistry::new();
        registry
            .declare_face(FaceDescriptor::new(TEST_FAMILY), TEST_FONT.to_vec())
            .expect("the bundled test font parses");
        registry.set_default_family(TEST_FAMILY);
        registry
    }
}
