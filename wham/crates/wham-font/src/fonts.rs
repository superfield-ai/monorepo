//! The font registry: named families, faces by weight and style, variable axes, fallback chains
//! and text shaping.
//!
//! A host declares each face once, like a CSS `@font-face` rule, from the font's bytes. TTF, OTF,
//! WOFF and WOFF2 load. A variable font declares one face that serves every weight on its `wght`
//! axis. A text style (`TextStyle`: family, weight, slant) then selects a face, and the size
//! comes from the text run. Each family has a fallback chain, and the registry's default family
//! ends every chain.
//!
//! Text is shaped with HarfRust (kerning, ligatures, any OpenType feature), so advances are
//! measured from the font and never guessed. Wham ships no product fonts. Apps and kits declare
//! their own.
//!
//! Bought, not built: `wuff` unwraps WOFF2, `harfrust` shapes, `skrifa` parses and scales. See
//! "Font dependencies" in `wham/ARCHITECTURE.md`.

use std::collections::HashMap;

use wham_core::batch::{FontStyle, TextStyle};

use crate::glyph::Font;

/// Advance, in pixels, of the placeholder glyph the atlas draws while no font is loaded. It is
/// what is on screen, so measuring uses it too.
pub const NO_FONT_ADVANCE: f32 = 8.0;

/// Family that `set_font_bytes` fills and that ends every fallback chain.
pub const DEFAULT_FAMILY: &str = "default";

/// Why a face was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontLoadError {
    /// The WOFF or WOFF2 wrapper is damaged.
    BadWrapper(String),
    /// The bytes are not a parseable TrueType or OpenType font.
    NotAFont,
}

impl std::fmt::Display for FontLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FontLoadError::BadWrapper(why) => write!(f, "damaged WOFF data: {why}"),
            FontLoadError::NotAFont => f.write_str("not a TrueType, OpenType, WOFF or WOFF2 font"),
        }
    }
}

impl std::error::Error for FontLoadError {}

/// Unwrap WOFF2 (and WOFF when built with it) to the sfnt bytes. TTF and OTF pass through.
pub fn decode_font_bytes(bytes: Vec<u8>) -> Result<Vec<u8>, FontLoadError> {
    match bytes.get(..4) {
        Some(b"wOF2") => {
            wuff::decompress_woff2(&bytes).map_err(|e| FontLoadError::BadWrapper(format!("{e:?}")))
        }
        _ => Ok(bytes),
    }
}

/// What a host declares, like the descriptors of a CSS `@font-face` rule.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceDescriptor {
    pub family: String,
    /// Weights the face serves, `(min, max)`. `None` reads the font: a variable font serves its
    /// `wght` axis range and a static font serves 400.
    pub weight: Option<(u16, u16)>,
    pub style: FontStyle,
}

impl FaceDescriptor {
    pub fn new(family: impl Into<String>) -> Self {
        Self {
            family: family.into(),
            weight: None,
            style: FontStyle::Normal,
        }
    }

    pub fn weight(mut self, weight: u16) -> Self {
        self.weight = Some((weight, weight));
        self
    }

    pub fn weight_range(mut self, min: u16, max: u16) -> Self {
        self.weight = Some((min.min(max), min.max(max)));
        self
    }

    pub fn italic(mut self) -> Self {
        self.style = FontStyle::Italic;
        self
    }
}

/// A declared face.
pub type FaceId = usize;
/// A face at one weight. Static faces have one instance. A variable face has one per weight used.
pub type InstanceId = u32;

#[derive(Debug)]
struct Face {
    font: Font,
    weight: (u16, u16),
    style: FontStyle,
    /// Whether the weight comes from a `wght` axis.
    variable: bool,
}

#[derive(Debug)]
struct Instance {
    font: Font,
}

/// Whether text is shaped. Turning it off leaves one glyph per character at its nominal
/// advance: no kerning, no ligatures. The kerning test uses it as its defeat run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shaping {
    Full,
    Off,
}

/// One glyph placed by the shaper, in pixels from the run's origin.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedGlyph {
    pub instance: InstanceId,
    pub glyph: u32,
    /// Horizontal pen position of the glyph origin, including the shaper's offset.
    pub x: f32,
    /// Vertical offset, positive up.
    pub y: f32,
    pub advance: f32,
    /// Byte offset in the run's text of the cluster this glyph draws.
    pub cluster: usize,
    /// Position of the glyph's font in the fallback chain, 0 for the family's own face.
    pub chain_pos: usize,
}

/// A shaped run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ShapedRun {
    pub glyphs: Vec<PlacedGlyph>,
    /// Sum of the advances in pixels.
    pub width: f32,
}

#[derive(Debug)]
pub struct FontRegistry {
    faces: Vec<Face>,
    /// Lower-cased family name to its faces.
    families: HashMap<String, Vec<FaceId>>,
    /// Lower-cased family name to the families tried after it.
    fallbacks: HashMap<String, Vec<String>>,
    default_family: String,
    instances: Vec<Instance>,
    instance_of: HashMap<(FaceId, u16), InstanceId>,
    shaping: Shaping,
    /// Bumped whenever a face is declared, so caches built on the registry know to reset.
    generation: u64,
}

impl Default for FontRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

impl FontRegistry {
    pub fn new() -> Self {
        Self {
            faces: Vec::new(),
            families: HashMap::new(),
            fallbacks: HashMap::new(),
            default_family: DEFAULT_FAMILY.to_string(),
            instances: Vec::new(),
            instance_of: HashMap::new(),
            shaping: Shaping::Full,
            generation: 0,
        }
    }

    /// Number of declared faces.
    pub fn face_count(&self) -> usize {
        self.faces.len()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn shaping(&self) -> Shaping {
        self.shaping
    }

    pub fn set_shaping(&mut self, shaping: Shaping) {
        self.shaping = shaping;
    }

    /// The family a style with no family uses, and the one that ends every chain.
    pub fn set_default_family(&mut self, family: &str) {
        self.default_family = family.trim().to_string();
    }

    pub fn default_family(&self) -> &str {
        &self.default_family
    }

    /// Declare a face from font bytes (TTF, OTF, WOFF2). Declaring again with the same family,
    /// weight range and style replaces the earlier face.
    pub fn declare_face(
        &mut self,
        descriptor: FaceDescriptor,
        bytes: Vec<u8>,
    ) -> Result<FaceId, FontLoadError> {
        let font =
            Font::from_bytes(decode_font_bytes(bytes)?).map_err(|_| FontLoadError::NotAFont)?;
        let axis = font.axis("wght");
        let (weight, variable) = match (descriptor.weight, axis) {
            (Some(range), axis) => (range, axis.is_some()),
            (None, Some((lo, _, hi))) => ((lo.round() as u16, hi.round() as u16), true),
            (None, None) => ((400, 400), false),
        };
        let face = Face {
            font,
            weight,
            style: descriptor.style,
            variable,
        };
        let family = key(&descriptor.family);
        let ids = self.families.entry(family).or_default();
        let id =
            match ids.iter().copied().find(|&i| {
                self.faces[i].weight == weight && self.faces[i].style == descriptor.style
            }) {
                Some(existing) => {
                    self.faces[existing] = face;
                    // Instances built from the old face are stale.
                    self.instance_of.retain(|(f, _), _| *f != existing);
                    existing
                }
                None => {
                    self.faces.push(face);
                    let id = self.faces.len() - 1;
                    ids.push(id);
                    id
                }
            };
        self.generation += 1;
        Ok(id)
    }

    /// Set the families tried, in order, after `family` for characters it lacks.
    pub fn set_fallback(&mut self, family: &str, chain: &[&str]) {
        self.fallbacks
            .insert(key(family), chain.iter().map(|f| key(f)).collect());
        self.generation += 1;
    }

    /// Append one family to `family`'s fallback chain.
    pub fn add_fallback(&mut self, family: &str, fallback: &str) {
        self.fallbacks
            .entry(key(family))
            .or_default()
            .push(key(fallback));
        self.generation += 1;
    }

    /// The face of `family` that best matches the style, as CSS does. An exact slant wins. The
    /// weight is the closest the family has, searching lighter first below 400 and heavier first
    /// above 500. A variable face counts as every weight in its range.
    fn match_face(&self, family: &str, weight: u16, style: FontStyle) -> Option<FaceId> {
        let ids = self.families.get(&key(family))?;
        let same_slant: Vec<FaceId> = ids
            .iter()
            .copied()
            .filter(|&i| self.faces[i].style == style)
            .collect();
        let pool = if same_slant.is_empty() {
            ids.clone()
        } else {
            same_slant
        };
        let weight = weight.clamp(1, 1000);
        let distance = |id: FaceId| -> (u32, u32) {
            let (lo, hi) = self.faces[id].weight;
            let (lo, hi) = (lo as i32, hi as i32);
            let w = weight as i32;
            let (gap, wrong_way) = if w < lo {
                (lo - w, weight > 500)
            } else if w > hi {
                (w - hi, weight <= 500)
            } else {
                (0, false)
            };
            (gap as u32, wrong_way as u32)
        };
        // Smallest gap first. At an equal gap, the CSS direction wins: lighter below 400,
        // heavier above 500.
        pool.into_iter().min_by_key(|&id| {
            let (gap, wrong_way) = distance(id);
            (gap, wrong_way, id)
        })
    }

    fn instance(&mut self, face: FaceId, weight: u16) -> InstanceId {
        let f = &self.faces[face];
        let w = if f.variable {
            weight.clamp(f.weight.0, f.weight.1)
        } else {
            0
        };
        if let Some(&id) = self.instance_of.get(&(face, w)) {
            return id;
        }
        let font = if f.variable {
            f.font.with_variations(&[("wght", w as f32)])
        } else {
            f.font.clone()
        };
        self.instances.push(Instance { font });
        let id = (self.instances.len() - 1) as InstanceId;
        self.instance_of.insert((face, w), id);
        id
    }

    /// The faces that draw `style`, in order: the family, its fallbacks, then the default
    /// family. A family the registry does not know is skipped.
    pub fn chain(&mut self, style: &TextStyle) -> Vec<InstanceId> {
        let primary = style
            .family
            .clone()
            .unwrap_or_else(|| self.default_family.clone());
        let mut order: Vec<String> = vec![key(&primary)];
        let mut i = 0;
        while i < order.len() {
            if let Some(next) = self.fallbacks.get(&order[i]) {
                for f in next.clone() {
                    if !order.contains(&f) {
                        order.push(f);
                    }
                }
            }
            i += 1;
        }
        let default = key(&self.default_family);
        if !order.contains(&default) {
            order.push(default.clone());
            if let Some(next) = self.fallbacks.get(&default).cloned() {
                for f in next {
                    if !order.contains(&f) {
                        order.push(f);
                    }
                }
            }
        }
        let mut chain = Vec::new();
        for family in order {
            if let Some(face) = self.match_face(&family, style.weight, style.style) {
                let inst = self.instance(face, style.weight);
                if !chain.contains(&inst) {
                    chain.push(inst);
                }
            }
        }
        chain
    }

    /// The face that draws `style`, or `None` while the registry is empty.
    pub fn resolve(&mut self, style: &TextStyle) -> Option<InstanceId> {
        self.chain(style).first().copied()
    }

    pub fn font(&self, instance: InstanceId) -> &Font {
        &self.instances[instance as usize].font
    }

    /// Whether any font is loaded.
    pub fn is_empty(&self) -> bool {
        self.faces.is_empty()
    }

    /// The first font in the chain that maps `ch`: its instance, glyph and chain position.
    pub fn glyph_for_char(
        &mut self,
        style: &TextStyle,
        ch: char,
    ) -> Option<(InstanceId, u32, usize)> {
        self.chain(style)
            .into_iter()
            .enumerate()
            .find_map(|(pos, inst)| self.font(inst).glyph_for_char(ch).map(|g| (inst, g, pos)))
    }

    /// Advance of one character at `px` pixels per em, measured from the font. Before any font
    /// loads it is the placeholder's advance.
    pub fn char_advance(&mut self, style: &TextStyle, ch: char, px: f32) -> f32 {
        if self.is_empty() {
            return NO_FONT_ADVANCE;
        }
        match self.glyph_for_char(style, ch) {
            Some((inst, gid, _)) => self.font(inst).glyph_advance(gid, px),
            None => {
                let chain = self.chain(style);
                match chain.first() {
                    Some(&inst) => {
                        let f = self.font(inst);
                        let gid = f.glyph_for_char('\u{FFFD}').unwrap_or(0);
                        f.glyph_advance(gid, px)
                    }
                    None => NO_FONT_ADVANCE,
                }
            }
        }
    }

    /// Width of `text` shaped at `px`.
    pub fn measure(&mut self, text: &str, style: &TextStyle, px: f32) -> f32 {
        self.shape(text, style, px).width
    }

    /// Caret x offsets of `text` shaped at `px`: one per character boundary, so the result has
    /// `text.chars().count() + 1` entries. Entry `i` is where a caret sits before character `i`
    /// and the last entry is the run's width. A caret between two characters that one glyph
    /// draws (the `fi` ligature) lands at the matching share of that glyph's advance, so it
    /// splits the glyph in proportion and never strays into a neighbour.
    pub fn caret_offsets(&mut self, text: &str, style: &TextStyle, px: f32) -> Vec<f32> {
        let run = self.shape(text, style, px);
        let chars: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
        let mut offsets = vec![0.0f32; chars.len() + 1];
        offsets[chars.len()] = run.width;
        // Glyphs that share a cluster draw the same characters. Their combined advance is
        // shared out over those characters.
        let mut i = 0;
        let mut pen = 0.0f32;
        while i < run.glyphs.len() {
            let cluster = run.glyphs[i].cluster;
            let mut j = i;
            let mut width = 0.0f32;
            while j < run.glyphs.len() && run.glyphs[j].cluster == cluster {
                width += run.glyphs[j].advance;
                j += 1;
            }
            // The cluster covers the characters up to the next glyph's cluster.
            let end = run.glyphs.get(j).map_or(text.len(), |g| g.cluster);
            let first = chars.partition_point(|&at| at < cluster);
            let last = chars.partition_point(|&at| at < end);
            let count = last.saturating_sub(first).max(1);
            for k in 0..count {
                if first + k < chars.len() {
                    offsets[first + k] = pen + width * k as f32 / count as f32;
                }
            }
            pen += width;
            i = j;
        }
        offsets
    }

    /// Shape one line of text. Characters the family lacks come from its fallbacks, one shaping
    /// call per stretch of text that one font covers. A character no font has draws U+FFFD from
    /// the family's own face.
    pub fn shape(&mut self, text: &str, style: &TextStyle, px: f32) -> ShapedRun {
        let mut run = ShapedRun::default();
        let chain = self.chain(style);
        if chain.is_empty() {
            for (cluster, _) in text.char_indices() {
                run.glyphs.push(PlacedGlyph {
                    instance: InstanceId::MAX,
                    glyph: 0,
                    x: run.width,
                    y: 0.0,
                    advance: NO_FONT_ADVANCE,
                    cluster,
                    chain_pos: 0,
                });
                run.width += NO_FONT_ADVANCE;
            }
            return run;
        }
        // Split into stretches covered by one font. `origin` maps each byte of a stretch back
        // to the byte of `text` it came from, since U+FFFD takes more bytes than the character
        // it stands in for.
        struct Stretch {
            pos: usize,
            text: String,
            origin: Vec<usize>,
        }
        let mut segments: Vec<Stretch> = Vec::new();
        for (at, ch) in text.char_indices() {
            let found = chain.iter().position(|&inst| self.font(inst).has_glyph(ch));
            let (pos, ch) = match found {
                Some(p) => (p, ch),
                None => (0, '\u{FFFD}'),
            };
            match segments.last_mut() {
                Some(s) if s.pos == pos => {
                    s.text.push(ch);
                    s.origin.extend(std::iter::repeat_n(at, ch.len_utf8()));
                }
                _ => segments.push(Stretch {
                    pos,
                    text: ch.to_string(),
                    origin: vec![at; ch.len_utf8()],
                }),
            }
        }
        for Stretch {
            pos,
            text: segment,
            origin,
        } in segments
        {
            let inst = chain[pos];
            let shaped = shape_segment(self.font(inst), &segment, px, self.shaping);
            for g in shaped {
                run.glyphs.push(PlacedGlyph {
                    instance: inst,
                    glyph: g.glyph,
                    x: run.width + g.x_offset,
                    y: g.y_offset,
                    advance: g.advance,
                    cluster: origin.get(g.cluster).copied().unwrap_or(text.len()),
                    chain_pos: pos,
                });
                run.width += g.advance;
            }
        }
        run
    }
}

struct Shaped {
    glyph: u32,
    advance: f32,
    x_offset: f32,
    y_offset: f32,
    cluster: usize,
}

/// Shape `text` in one font. `Shaping::Off`, and any shaper failure, fall back to one glyph per
/// character at its nominal advance.
fn shape_segment(font: &Font, text: &str, px: f32, shaping: Shaping) -> Vec<Shaped> {
    if shaping == Shaping::Full {
        if let Some(shaped) = harfbuzz_shape(font, text, px) {
            return shaped;
        }
    }
    text.char_indices()
        .map(|(cluster, ch)| {
            let glyph = font.glyph_for_char(ch).unwrap_or(0);
            Shaped {
                glyph,
                advance: font.glyph_advance(glyph, px),
                x_offset: 0.0,
                y_offset: 0.0,
                cluster,
            }
        })
        .collect()
}

fn harfbuzz_shape(font: &Font, text: &str, px: f32) -> Option<Vec<Shaped>> {
    let model = font.model();
    let upem = model.units_per_em().max(1) as f32;
    let scale = px / upem;
    let shaper = harfrust::ShaperFont::new(model);
    let mut buffer = harfrust::Buffer::new();
    buffer.push_str(text);
    buffer.guess_segment_properties();
    harfrust::shape(&shaper, &mut buffer, harfrust::ShapeOptions::new()).ok()?;
    let infos = buffer.glyph_infos();
    let positions = buffer.glyph_positions();
    Some(
        infos
            .iter()
            .zip(positions)
            .map(|(info, pos)| Shaped {
                glyph: info.glyph_id,
                advance: pos.x_advance as f32 * scale,
                x_offset: pos.x_offset as f32 * scale,
                y_offset: pos.y_offset as f32 * scale,
                cluster: info.cluster as usize,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGULAR: &[u8] = include_bytes!("../tests/fonts/WhamTest-Regular.ttf");
    const BOLD: &[u8] = include_bytes!("../tests/fonts/WhamTest-Bold.ttf");
    const ITALIC: &[u8] = include_bytes!("../tests/fonts/WhamTest-Italic.ttf");
    const OTF: &[u8] = include_bytes!("../tests/fonts/WhamTest-Regular.otf");
    const WOFF2: &[u8] = include_bytes!("../tests/fonts/WhamTest-Regular.woff2");
    const VAR: &[u8] = include_bytes!("../tests/fonts/WhamTest-Var.ttf");
    const VAR_WOFF2: &[u8] = include_bytes!("../tests/fonts/WhamTest-Var.woff2");

    fn registry() -> FontRegistry {
        let mut r = FontRegistry::new();
        r.declare_face(FaceDescriptor::new("Wham Test"), REGULAR.to_vec())
            .unwrap();
        r.declare_face(FaceDescriptor::new("Wham Test").weight(700), BOLD.to_vec())
            .unwrap();
        r.declare_face(FaceDescriptor::new("Wham Test").italic(), ITALIC.to_vec())
            .unwrap();
        r.set_default_family("Wham Test");
        r
    }

    fn style(weight: u16) -> TextStyle {
        TextStyle::default().weight(weight)
    }

    #[test]
    fn ttf_otf_and_woff2_all_load_and_measure_the_same() {
        let mut widths = Vec::new();
        for (name, bytes) in [("ttf", REGULAR), ("otf", OTF), ("woff2", WOFF2)] {
            let mut r = FontRegistry::new();
            r.declare_face(FaceDescriptor::new("t"), bytes.to_vec())
                .unwrap_or_else(|e| panic!("{name} refused: {e}"));
            r.set_default_family("t");
            widths.push(r.measure("BB", &TextStyle::default(), 100.0));
        }
        assert_eq!(widths, vec![120.0, 120.0, 120.0]);
    }

    #[test]
    fn bad_bytes_are_refused_with_a_reason() {
        let mut r = FontRegistry::new();
        assert_eq!(
            r.declare_face(FaceDescriptor::new("x"), vec![0; 12]),
            Err(FontLoadError::NotAFont)
        );
        let mut damaged = WOFF2.to_vec();
        damaged.truncate(40);
        assert!(matches!(
            r.declare_face(FaceDescriptor::new("x"), damaged),
            Err(FontLoadError::BadWrapper(_))
        ));
        assert_eq!(r.face_count(), 0);
    }

    #[test]
    fn weights_pick_the_matching_static_face() {
        let mut r = registry();
        let regular = r.measure("B", &style(400), 100.0);
        let bold = r.measure("B", &style(700), 100.0);
        assert_eq!((regular, bold), (60.0, 70.0));
        // 600 and above 500 search heavier first, 300 searches lighter first.
        assert_eq!(r.measure("B", &style(600), 100.0), 70.0);
        assert_eq!(r.measure("B", &style(300), 100.0), 60.0);
    }

    #[test]
    fn italic_selects_the_italic_face_and_falls_back_to_upright() {
        let mut r = registry();
        let italic = r.resolve(&TextStyle::default().italic()).unwrap();
        let upright = r.resolve(&TextStyle::default()).unwrap();
        assert_ne!(italic, upright);
        // Bold italic is not declared: the italic face stays, no synthetic bold.
        assert_eq!(
            r.resolve(&TextStyle::default().weight(700).italic()),
            Some(italic)
        );
    }

    #[test]
    fn a_variable_font_serves_any_weight_on_its_axis() {
        for bytes in [VAR, VAR_WOFF2] {
            let mut r = FontRegistry::new();
            r.declare_face(FaceDescriptor::new("v"), bytes.to_vec())
                .unwrap();
            r.set_default_family("v");
            assert_eq!(r.face_count(), 1, "one face serves every weight");
            let w = |r: &mut FontRegistry, wt| r.measure("B", &style(wt), 1000.0);
            let (w100, w400, w900) = (w(&mut r, 100), w(&mut r, 400), w(&mut r, 900));
            assert_eq!((w100, w400, w900), (500.0, 600.0, 800.0));
            // Between masters it interpolates, and past the axis it clamps.
            let w250 = w(&mut r, 250);
            assert!(w250 > w100 && w250 < w400, "250 gave {w250}");
            assert_eq!(w(&mut r, 1000), w900);
            assert_eq!(w(&mut r, 1), w100);
        }
    }

    #[test]
    fn two_weights_of_a_variable_font_rasterize_differently() {
        let mut r = FontRegistry::new();
        r.declare_face(FaceDescriptor::new("v"), VAR_WOFF2.to_vec())
            .unwrap();
        r.set_default_family("v");
        let thin = r.resolve(&style(100)).unwrap();
        let heavy = r.resolve(&style(900)).unwrap();
        assert_ne!(thin, heavy);
        let gid = r.font(thin).glyph_for_char('B').unwrap();
        let (m_thin, _) = r.font(thin).rasterize_glyph(gid, 100.0);
        let (m_heavy, _) = r.font(heavy).rasterize_glyph(gid, 100.0);
        assert!(m_heavy.width > m_thin.width, "{m_heavy:?} vs {m_thin:?}");
    }

    /// The test plan's kerning assertion. Returns how much the shaped width falls short of the
    /// sum of the two glyphs' own advances.
    fn kerning_gain(r: &mut FontRegistry) -> f32 {
        let st = TextStyle::default();
        let sum = r.measure("A", &st, 1000.0) + r.measure("V", &st, 1000.0);
        sum - r.measure("AV", &st, 1000.0)
    }

    #[test]
    fn kerning_pair_av_advances_less_than_the_sum_of_its_glyph_advances() {
        let mut r = registry();
        let st = TextStyle::default();
        let sum = r.measure("A", &st, 1000.0) + r.measure("V", &st, 1000.0);
        let pair = r.measure("AV", &st, 1000.0);
        assert!(pair < sum, "AV measured {pair}, A + V measured {sum}");
        assert_eq!(kerning_gain(&mut r), 120.0);
        // Other pairs are untouched.
        assert_eq!(
            r.measure("AB", &st, 1000.0),
            r.measure("A", &st, 1000.0) + r.measure("B", &st, 1000.0)
        );
    }

    #[test]
    fn defeat_without_shaping_the_kerning_assertion_fails() {
        let mut r = registry();
        r.set_shaping(Shaping::Off);
        // This is the assertion above: with shaping off there is no gain, so it would fail.
        assert_eq!(kerning_gain(&mut r), 0.0);
    }

    #[test]
    fn the_fi_ligature_replaces_two_glyphs_with_one() {
        let mut r = registry();
        let st = TextStyle::default();
        let run = r.shape("fi", &st, 1000.0);
        assert_eq!(run.glyphs.len(), 1);
        assert_eq!(run.width, 620.0);
        r.set_shaping(Shaping::Off);
        let plain = r.shape("fi", &st, 1000.0);
        assert_eq!(plain.glyphs.len(), 2);
        assert_eq!(plain.width, 690.0);
    }

    #[test]
    fn advances_scale_with_size_and_come_from_the_font() {
        let mut r = registry();
        let st = TextStyle::default();
        let near = |a: f32, b: f32| assert!((a - b).abs() < 1e-3, "{a} vs {b}");
        near(r.char_advance(&st, 'A', 20.0), 12.0);
        near(r.char_advance(&st, 'f', 20.0), 7.0);
        near(r.char_advance(&st, ' ', 10.0), 3.0);
        // A different size changes the advance by the size ratio.
        near(r.char_advance(&st, 'A', 40.0), 24.0);
    }

    #[test]
    fn no_advance_is_a_fixed_ratio_of_the_size() {
        // The old guess was 0.6 x size for every character. Measured advances differ by glyph.
        let mut r = registry();
        let st = TextStyle::default();
        let ratios: Vec<f32> = ['A', 'f', 'i', ' ']
            .iter()
            .map(|&c| r.char_advance(&st, c, 100.0) / 100.0)
            .collect();
        assert!(ratios.windows(2).any(|w| w[0] != w[1]), "{ratios:?}");
    }

    #[test]
    fn fallback_families_cover_missing_characters_in_order() {
        let mut r = FontRegistry::new();
        r.declare_face(FaceDescriptor::new("main"), REGULAR.to_vec())
            .unwrap();
        // The var font has no 'f' ligature, and a second family stands in for the first.
        r.declare_face(FaceDescriptor::new("extra"), VAR.to_vec())
            .unwrap();
        r.set_default_family("main");
        r.set_fallback("main", &["extra"]);
        let run = r.shape("A", &TextStyle::default().family("main"), 100.0);
        assert_eq!(run.glyphs[0].chain_pos, 0);
        // A character neither font has draws U+FFFD from the first face, as .notdef.
        let run = r.shape("\u{10FFFF}", &TextStyle::default().family("main"), 100.0);
        assert_eq!(run.glyphs.len(), 1);
        assert_eq!(run.glyphs[0].chain_pos, 0);
    }

    #[test]
    fn a_family_falls_back_to_the_default_family() {
        let mut r = FontRegistry::new();
        r.declare_face(
            FaceDescriptor::new("only-bold-a").weight(700),
            BOLD.to_vec(),
        )
        .unwrap();
        r.declare_face(FaceDescriptor::new("base"), REGULAR.to_vec())
            .unwrap();
        r.set_default_family("base");
        let chain = r.chain(&TextStyle::default().family("only-bold-a"));
        assert_eq!(chain.len(), 2);
        // An unknown family still draws with the default.
        assert_eq!(r.chain(&TextStyle::default().family("nope")).len(), 1);
    }

    #[test]
    fn shaping_reports_the_cluster_of_every_glyph() {
        let mut r = registry();
        let run = r.shape("AB fi", &TextStyle::default(), 10.0);
        let clusters: Vec<usize> = run.glyphs.iter().map(|g| g.cluster).collect();
        assert_eq!(clusters, vec![0, 1, 2, 3]);
    }

    #[test]
    fn an_empty_registry_measures_the_placeholder() {
        let mut r = FontRegistry::new();
        assert_eq!(
            r.char_advance(&TextStyle::default(), 'x', 30.0),
            NO_FONT_ADVANCE
        );
        assert_eq!(
            r.measure("ab", &TextStyle::default(), 30.0),
            2.0 * NO_FONT_ADVANCE
        );
    }

    #[test]
    fn caret_offsets_split_a_ligature_in_proportion() {
        let mut r = registry();
        let st = TextStyle::default();
        let carets = r.caret_offsets("AfiB", &st, 100.0);
        assert_eq!(carets.len(), 5);
        let expect = [0.0, 60.0, 91.0, 122.0, 182.0];
        for (got, want) in carets.iter().zip(expect) {
            assert!((got - want).abs() < 1e-3, "{carets:?}");
        }
        // Without shaping `fi` is two glyphs and the caret sits on the edge between them.
        r.set_shaping(Shaping::Off);
        let carets = r.caret_offsets("fi", &st, 100.0);
        assert!((carets[1] - 35.0).abs() < 1e-3, "{carets:?}");
    }

    #[test]
    fn caret_offsets_survive_a_replacement_character() {
        // 'é' is two bytes, U+FFFD is three. Clusters still map to the original text.
        let mut r = registry();
        let st = TextStyle::default();
        let carets = r.caret_offsets("A\u{e9}B", &st, 100.0);
        assert_eq!(carets.len(), 4);
        assert!(carets.windows(2).all(|w| w[0] < w[1]), "{carets:?}");
        assert!((carets[3] - r.measure("A\u{e9}B", &st, 100.0)).abs() < 1e-3);
        let run = r.shape("A\u{e9}B", &st, 100.0);
        let clusters: Vec<usize> = run.glyphs.iter().map(|g| g.cluster).collect();
        assert_eq!(clusters, vec![0, 1, 3]);
    }

    #[test]
    fn redeclaring_a_face_replaces_it() {
        let mut r = registry();
        let before = r.face_count();
        r.declare_face(
            FaceDescriptor::new("Wham Test").weight(700),
            REGULAR.to_vec(),
        )
        .unwrap();
        assert_eq!(r.face_count(), before);
        assert_eq!(r.measure("B", &style(700), 100.0), 60.0);
    }
}
