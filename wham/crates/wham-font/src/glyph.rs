//! Glyph rasterization on skrifa and ab_glyph_rasterizer.
//!
//! skrifa parses the font and scales its outlines. ab_glyph_rasterizer turns the flattened
//! outline into a coverage bitmap. Neither depends on ttf-parser, which RUSTSEC-2026-0192
//! marks unmaintained with no fixed release, so an app that audits its lock file passes without
//! ignoring the advisory. This module keeps the shape of the fontdue calls it replaced: a bitmap
//! is row major with row 0 at the top, `ymin` is the bitmap bottom measured up from the
//! baseline, and `xmin` is the bitmap left measured from the pen position.

use ab_glyph_rasterizer::{point, Point, Rasterizer};
use std::sync::Arc;

use skrifa::instance::{LocationRef, NormalizedCoord, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::raw::TableProvider;
use skrifa::{FontRef, GlyphId, MetadataProvider};

/// Font bytes that skrifa refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontError;

impl std::fmt::Display for FontError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("font bytes are not a parseable TrueType or OpenType font")
    }
}

impl std::error::Error for FontError {}

/// Placement and size of one rasterized glyph in whole pixels, plus its advance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// Bitmap width in pixels. Zero for a glyph without ink, such as a space.
    pub width: usize,
    /// Bitmap height in pixels.
    pub height: usize,
    /// Left edge of the bitmap, measured from the pen position.
    pub xmin: i32,
    /// Bottom edge of the bitmap, measured up from the baseline.
    pub ymin: i32,
    /// Horizontal advance in pixels, unrounded.
    pub advance_width: f32,
}

/// Vertical metrics of a font at one pixel size. `descent` is negative below the baseline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
    /// `ascent - descent + line_gap`, the distance between baselines.
    pub new_line_size: f32,
}

/// An owned font at one point in its design space. Clones and variable instances share the
/// font bytes. Each call parses the table directory again, which skrifa makes cheap.
#[derive(Clone)]
pub struct Font {
    data: Arc<Vec<u8>>,
    /// The shared font model, at this font's variation location. HarfRust shapes with it.
    model: skrifa::Font,
    /// Normalized variation coordinates, empty for a static font or the default location.
    coords: Vec<NormalizedCoord>,
}

impl std::fmt::Debug for Font {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Font")
            .field("bytes", &self.data.len())
            .field("axes", &self.coords.len())
            .finish()
    }
}

/// The range of one variation axis: `(min, default, max)` in user units.
pub type AxisRange = (f32, f32, f32);

impl Font {
    /// Parse a TrueType or OpenType font at its default location. The first face of a
    /// collection is used. WOFF and WOFF2 are unwrapped by `crate::fonts`, not here.
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Result<Font, FontError> {
        let data: Arc<Vec<u8>> = Arc::new(bytes.into());
        FontRef::new(data.as_slice()).map_err(|_| FontError)?;
        let shared: Arc<dyn AsRef<[u8]> + Send + Sync> = data.clone();
        let model = skrifa::Font::new(shared, 0).ok_or(FontError)?;
        Ok(Font {
            data,
            model,
            coords: Vec::new(),
        })
    }

    /// The same font at the given variation location. Axes not named keep their default, and
    /// values clamp to the axis range. A static font returns itself.
    pub fn with_variations(&self, settings: &[(&str, f32)]) -> Font {
        let base = self.model.default_instance();
        if base.axes().is_empty() {
            return self.clone();
        }
        let vars: Vec<skrifa::font::Variation> = settings
            .iter()
            .filter_map(|(tag, value)| {
                let tag = skrifa::Tag::new_checked(tag.as_bytes()).ok()?;
                Some(skrifa::font::Variation::new(tag, *value))
            })
            .collect();
        let model = base.instance_builder().variations(vars).build();
        let coords = model.normalized_coords().to_vec();
        Font {
            data: self.data.clone(),
            model,
            coords,
        }
    }

    /// The range of the variation axis `tag` (for example `wght`), or `None` when the font has
    /// no such axis.
    pub fn axis(&self, tag: &str) -> Option<AxisRange> {
        let tag = skrifa::Tag::new_checked(tag.as_bytes()).ok()?;
        let axis = self.model.axes().get_by_tag(tag)?;
        Some((axis.min_value(), axis.default_value(), axis.max_value()))
    }

    /// Every variation axis the font has, in the order of its `fvar` table.
    pub fn axes(&self) -> Vec<(String, AxisRange)> {
        self.model
            .axes()
            .iter()
            .map(|a| {
                (
                    a.tag().to_string(),
                    (a.min_value(), a.default_value(), a.max_value()),
                )
            })
            .collect()
    }

    /// The font model, for shaping.
    pub fn model(&self) -> &skrifa::Font {
        &self.model
    }

    fn font_ref(&self) -> FontRef<'_> {
        FontRef::new(self.data.as_slice()).expect("validated in from_bytes")
    }

    fn location(&self) -> LocationRef<'_> {
        LocationRef::from(self.coords.as_slice())
    }

    /// Whether the character map names a glyph for `ch`.
    pub fn has_glyph(&self, ch: char) -> bool {
        self.font_ref().charmap().map(ch).is_some()
    }

    /// The glyph id the character map gives `ch`.
    pub fn glyph_for_char(&self, ch: char) -> Option<u32> {
        self.font_ref().charmap().map(ch).map(|g| g.to_u32())
    }

    /// The glyph for `ch`, or `.notdef` when the font lacks one.
    fn glyph_id(&self, font: &FontRef<'_>, ch: char) -> GlyphId {
        font.charmap().map(ch).unwrap_or(GlyphId::NOTDEF)
    }

    /// Metrics of `ch` at `px` pixels per em without rasterizing.
    pub fn metrics(&self, ch: char, px: f32) -> Metrics {
        self.outline(self.notdef_glyph(ch), px).0
    }

    /// The glyph for `ch`, `.notdef` when the font lacks one.
    fn notdef_glyph(&self, ch: char) -> GlyphId {
        self.glyph_id(&self.font_ref(), ch)
    }

    /// Horizontal advance of glyph `gid` in pixels at `px` pixels per em, unrounded.
    pub fn glyph_advance(&self, gid: u32, px: f32) -> f32 {
        self.font_ref()
            .glyph_metrics(Size::new(px), self.location())
            .advance_width(GlyphId::new(gid))
            .unwrap_or(0.0)
    }

    /// Rasterize `ch` at `px` pixels per em. The bitmap holds one coverage byte per pixel, row
    /// major, row 0 at the top, `width * height` bytes long.
    pub fn rasterize(&self, ch: char, px: f32) -> (Metrics, Vec<u8>) {
        self.rasterize_glyph(self.notdef_glyph(ch).to_u32(), px)
    }

    /// Rasterize glyph `gid` at `px` pixels per em, laid out like `rasterize`.
    pub fn rasterize_glyph(&self, gid: u32, px: f32) -> (Metrics, Vec<u8>) {
        let (metrics, path) = self.outline(GlyphId::new(gid), px);
        if metrics.width == 0 || metrics.height == 0 {
            return (metrics, Vec::new());
        }
        let mut raster = Rasterizer::new(metrics.width, metrics.height);
        // Outline y grows up from the baseline; bitmap rows grow down from the top edge, which
        // sits at `ymin + height` above the baseline.
        let top = (metrics.ymin + metrics.height as i32) as f32;
        let left = metrics.xmin as f32;
        let to_bitmap = |p: Point| point(p.x - left, top - p.y);
        for (a, b) in &path.lines {
            raster.draw_line(to_bitmap(*a), to_bitmap(*b));
        }
        let mut bitmap = vec![0u8; metrics.width * metrics.height];
        raster.for_each_pixel(|index, coverage| {
            bitmap[index] = (coverage.clamp(0.0, 1.0) * 255.0).round() as u8;
        });
        (metrics, bitmap)
    }

    /// Ascent, descent and line gap at `px` pixels per em. `None` when the font has no `hhea`
    /// table, which skrifa reports as zero metrics.
    pub fn horizontal_line_metrics(&self, px: f32) -> Option<LineMetrics> {
        let font = self.font_ref();
        if font.hhea().is_err() {
            return None;
        }
        let m = font.metrics(Size::new(px), self.location());
        Some(LineMetrics {
            ascent: m.ascent,
            descent: m.descent,
            line_gap: m.leading,
            new_line_size: m.ascent - m.descent + m.leading,
        })
    }

    fn outline(&self, gid: GlyphId, px: f32) -> (Metrics, FlatPath) {
        let font = self.font_ref();
        let size = Size::new(px);
        let advance_width = font
            .glyph_metrics(size, self.location())
            .advance_width(gid)
            .unwrap_or(0.0);
        let mut path = FlatPath::default();
        if let Some(glyph) = font.outline_glyphs().get(gid) {
            // A glyph whose outline fails to load draws nothing, like fontdue's empty bitmap.
            let _ = glyph.draw(DrawSettings::unhinted(size, self.location()), &mut path);
        }
        let metrics = match path.bounds() {
            Some((min_x, min_y, max_x, max_y)) => {
                let xmin = min_x.floor() as i32;
                let ymin = min_y.floor() as i32;
                let xmax = max_x.ceil() as i32;
                let ymax = max_y.ceil() as i32;
                Metrics {
                    width: (xmax - xmin).max(0) as usize,
                    height: (ymax - ymin).max(0) as usize,
                    xmin,
                    ymin,
                    advance_width,
                }
            }
            None => Metrics {
                width: 0,
                height: 0,
                xmin: 0,
                ymin: 0,
                advance_width,
            },
        };
        (metrics, path)
    }
}

/// Longest line segment, in pixels, a curve is flattened into.
const FLATTEN_STEP: f32 = 0.25;
const MAX_CURVE_SEGMENTS: usize = 64;

/// An outline flattened to line segments in scaled font units, y up.
#[derive(Default)]
struct FlatPath {
    lines: Vec<(Point, Point)>,
    start: Point,
    current: Point,
}

impl FlatPath {
    fn push(&mut self, to: Point) {
        if to != self.current {
            self.lines.push((self.current, to));
        }
        self.current = to;
    }

    /// Tight bounds of the flattened ink, or `None` when the glyph draws nothing.
    fn bounds(&self) -> Option<(f32, f32, f32, f32)> {
        let mut b: Option<(f32, f32, f32, f32)> = None;
        for (a, c) in &self.lines {
            for p in [a, c] {
                b = Some(match b {
                    None => (p.x, p.y, p.x, p.y),
                    Some((x0, y0, x1, y1)) => (x0.min(p.x), y0.min(p.y), x1.max(p.x), y1.max(p.y)),
                });
            }
        }
        b
    }

    fn segments(control_polygon_len: f32) -> usize {
        ((control_polygon_len / FLATTEN_STEP).ceil() as usize).clamp(1, MAX_CURVE_SEGMENTS)
    }
}

fn dist(a: Point, b: Point) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

impl OutlinePen for FlatPath {
    fn move_to(&mut self, x: f32, y: f32) {
        self.close();
        self.start = point(x, y);
        self.current = self.start;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.push(point(x, y));
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        let p0 = self.current;
        let p1 = point(cx0, cy0);
        let p2 = point(x, y);
        let n = Self::segments(dist(p0, p1) + dist(p1, p2));
        for i in 1..=n {
            let t = i as f32 / n as f32;
            let u = 1.0 - t;
            let px = u * u * p0.x + 2.0 * u * t * p1.x + t * t * p2.x;
            let py = u * u * p0.y + 2.0 * u * t * p1.y + t * t * p2.y;
            self.push(point(px, py));
        }
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        let p0 = self.current;
        let p1 = point(cx0, cy0);
        let p2 = point(cx1, cy1);
        let p3 = point(x, y);
        let n = Self::segments(dist(p0, p1) + dist(p1, p2) + dist(p2, p3));
        for i in 1..=n {
            let t = i as f32 / n as f32;
            let u = 1.0 - t;
            let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            let px = a * p0.x + b * p1.x + c * p2.x + d * p3.x;
            let py = a * p0.y + b * p1.y + c * p2.y + d * p3.y;
            self.push(point(px, py));
        }
    }

    fn close(&mut self) {
        if self.current != self.start {
            self.push(self.start);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FONT: &[u8] = include_bytes!("../../wham-test/assets/Fallback.ttf");

    fn font() -> Font {
        Font::from_bytes(FONT).expect("test font parses")
    }

    #[test]
    fn invalid_bytes_are_refused() {
        assert_eq!(Font::from_bytes(vec![0u8; 10]).err(), Some(FontError));
        assert_eq!(Font::from_bytes(Vec::new()).err(), Some(FontError));
    }

    #[test]
    fn has_glyph_follows_the_character_map() {
        let f = font();
        assert!(f.has_glyph('A'));
        assert!(f.has_glyph('_'));
        assert!(!f.has_glyph('\u{10FFFF}'));
    }

    #[test]
    fn a_missing_character_rasterizes_notdef_without_panicking() {
        let f = font();
        let (m, bitmap) = f.rasterize('\u{10FFFF}', 16.0);
        assert_eq!(bitmap.len(), m.width * m.height);
    }

    #[test]
    fn bitmap_is_width_by_height_and_fits_the_ink() {
        // The bounds are the flattened outline's extremes rounded out to whole pixels, so ink
        // reaches every edge, except that a sharp corner on an edge can round to zero coverage.
        let f = font();
        for size in [14.0f32, 16.0] {
            for ch in ('!'..='~').chain(['\u{FFFD}']) {
                let (m, bitmap) = f.rasterize(ch, size);
                assert_eq!(bitmap.len(), m.width * m.height, "{ch:?} at {size}px");
                assert!(m.width > 0 && m.height > 0, "{ch:?} at {size}px has no ink");
                let inked = |x: usize, y: usize| bitmap[y * m.width + x] > 0;
                let rows: Vec<usize> = (0..m.height)
                    .filter(|&y| (0..m.width).any(|x| inked(x, y)))
                    .collect();
                let cols: Vec<usize> = (0..m.width)
                    .filter(|&x| (0..m.height).any(|y| inked(x, y)))
                    .collect();
                let (top, bottom) = (rows[0], rows[rows.len() - 1]);
                let (left, right) = (cols[0], cols[cols.len() - 1]);
                assert!(
                    top <= 1 && bottom + 2 >= m.height,
                    "{ch:?} at {size}px: rows {top}..={bottom} of {}",
                    m.height
                );
                assert!(
                    left <= 1 && right + 2 >= m.width,
                    "{ch:?} at {size}px: cols {left}..={right} of {}",
                    m.width
                );
            }
        }
    }

    #[test]
    fn space_has_an_advance_and_no_bitmap() {
        let (m, bitmap) = font().rasterize(' ', 16.0);
        assert!(bitmap.is_empty());
        assert_eq!((m.width, m.height), (0, 0));
        assert!(m.advance_width > 0.0);
    }

    #[test]
    fn descenders_hang_below_the_baseline_and_flat_letters_sit_on_it() {
        let f = font();
        for size in [14.0f32, 16.0] {
            for ch in ['g', 'p', 'y'] {
                assert!(f.metrics(ch, size).ymin <= -2, "{ch:?} at {size}px");
            }
            for ch in ['x', 'n', 'H'] {
                assert_eq!(f.metrics(ch, size).ymin, 0, "{ch:?} at {size}px");
            }
            let hyphen = f.metrics('-', size);
            let x = f.metrics('x', size);
            assert!(hyphen.ymin > 0 && hyphen.ymin + (hyphen.height as i32) < x.height as i32);
        }
    }

    #[test]
    fn a_full_stem_reaches_full_coverage() {
        // 'H' at 32 px has stems wider than a pixel, so some texel is fully covered.
        let (_, bitmap) = font().rasterize('H', 32.0);
        assert_eq!(bitmap.iter().max(), Some(&255));
    }

    #[test]
    fn line_metrics_scale_with_size() {
        let f = font();
        let m16 = f.horizontal_line_metrics(16.0).unwrap();
        let m32 = f.horizontal_line_metrics(32.0).unwrap();
        assert!(m16.ascent > 0.0 && m16.descent < 0.0);
        assert!((m32.ascent - 2.0 * m16.ascent).abs() < 1e-3);
        assert!((m16.new_line_size - (m16.ascent - m16.descent + m16.line_gap)).abs() < 1e-5);
    }
}
