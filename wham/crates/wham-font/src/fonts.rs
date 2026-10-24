//! The font registry: named families, faces by weight and style, variable axes, fallback chains
//! and text shaping.
//!
//! A host declares each face once, like a CSS `@font-face` rule, from the font's bytes. TTF, OTF,
//! WOFF and WOFF2 load. A variable font declares one face that serves every weight on its `wght`
//! axis and every value on its other axes. A text style (`TextStyle`: family, weight, slant,
//! axis values, OpenType features) then selects a face, and the size comes from the text run. Each family has a fallback chain, and the registry's default family
//! ends every chain.
//!
//! Text is shaped with HarfRust (kerning, ligatures, any OpenType feature), so advances are
//! measured from the font and never guessed. A line is itemized first: runs split at changes of
//! bidirectional level and of script, each run is shaped in its own direction, and the runs
//! are placed in visual order. Wham ships no product fonts. Apps and kits declare
//! their own.
//!
//! Bought, not built: `wuff` unwraps WOFF2, `harfrust` shapes, `skrifa` parses and scales. See
//! "Font dependencies" in `wham/ARCHITECTURE.md`.

use std::collections::HashMap;

use wham_core::batch::{FontStyle, TextStyle};

use crate::glyph::Font;
use crate::itemize::itemize;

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
/// A face at one location in its design space. Static faces have one instance. A variable face
/// has one per distinct (clamped) set of axis values used.
pub type InstanceId = u32;

/// One variable axis of a face: the range a [`TextStyle`] may set.
#[derive(Debug, Clone, PartialEq)]
pub struct FontAxis {
    /// Four-byte tag, for example `wght`, `wdth`, `opsz`, `slnt` or a custom tag.
    pub tag: String,
    pub min: f32,
    pub default: f32,
    pub max: f32,
}

/// An axis location: tag and value in thousandths, sorted by tag.
type Location = Vec<([u8; 4], i32)>;

#[derive(Debug)]
struct Face {
    font: Font,
    weight: (u16, u16),
    style: FontStyle,
}

#[derive(Debug)]
struct Instance {
    font: Font,
}

/// Whether text is shaped. Turning it off leaves one glyph per character at its nominal
/// advance: no kerning, no ligatures, no features. The kerning test uses it as its defeat run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shaping {
    Full,
    Off,
    /// Shape fully but drop the style's OpenType feature list. The feature test uses it as its
    /// defeat run.
    IgnoreFeatures,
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
    /// Whether the glyph belongs to a right-to-left run.
    pub rtl: bool,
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
    instance_of: HashMap<(FaceId, Location), InstanceId>,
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

fn tag_bytes(name: &str) -> [u8; 4] {
    let mut tag = [b' '; 4];
    for (slot, byte) in tag.iter_mut().zip(name.bytes()) {
        *slot = byte;
    }
    tag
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
        let weight = match (descriptor.weight, font.axis("wght")) {
            (Some(range), _) => range,
            (None, Some((lo, _, hi))) => (lo.round() as u16, hi.round() as u16),
            (None, None) => (400, 400),
        };
        let face = Face {
            font,
            weight,
            style: descriptor.style,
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

    /// The instance of `face` at the style's location: the weight on `wght`, then each axis the
    /// style sets. Values clamp to the face's ranges and axes the face lacks are ignored, so
    /// styles that land on the same location share an instance.
    fn instance(&mut self, face: FaceId, style: &TextStyle) -> InstanceId {
        let f = &self.faces[face];
        let mut location: Location = Vec::new();
        for (name, (lo, default, hi)) in f.font.axes() {
            let tag = tag_bytes(&name);
            let requested = match style.axes.binary_search_by_key(&tag, |(t, _)| *t) {
                Ok(at) => Some(style.axes[at].1 as f32 / 1000.0),
                Err(_) if &tag == b"wght" => Some(style.weight as f32),
                Err(_) => None,
            };
            if let Some(mut value) = requested {
                if &tag == b"wght" {
                    value = value.clamp(f.weight.0 as f32, f.weight.1 as f32);
                }
                let value = value.clamp(lo, hi);
                // The default location needs no setting, so it is one instance however spelled.
                if value != default {
                    location.push((tag, (value * 1000.0).round() as i32));
                }
            }
        }
        if let Some(&id) = self.instance_of.get(&(face, location.clone())) {
            return id;
        }
        let font = if location.is_empty() {
            f.font.clone()
        } else {
            let settings: Vec<(&str, f32)> = location
                .iter()
                .map(|(t, v)| (std::str::from_utf8(t).unwrap_or("????"), *v as f32 / 1000.0))
                .collect();
            f.font.with_variations(&settings)
        };
        self.instances.push(Instance { font });
        let id = (self.instances.len() - 1) as InstanceId;
        self.instance_of.insert((face, location), id);
        id
    }

    /// The variable axes of the face that draws `style`, with the range each accepts. Empty
    /// for a static face or while the registry is empty.
    pub fn axes(&self, style: &TextStyle) -> Vec<FontAxis> {
        let family = style.family.as_deref().unwrap_or(&self.default_family);
        let face = self
            .match_face(family, style.weight, style.style)
            .or_else(|| self.match_face(&self.default_family, style.weight, style.style));
        let Some(face) = face else {
            return Vec::new();
        };
        self.faces[face]
            .font
            .axes()
            .into_iter()
            .map(|(tag, (min, default, max))| FontAxis {
                tag,
                min,
                default,
                max,
            })
            .collect()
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
                let inst = self.instance(face, style);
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
    /// `text.chars().count() + 1` entries. Entry `i` is where a caret sits at the logical start
    /// of character `i`, and the last entry is the logical end of the text. In left-to-right
    /// text that is the run's width at the end. A caret between two characters that one glyph
    /// draws (the `fi` ligature) lands at the matching share of that glyph's advance, so it
    /// splits the glyph in proportion and never strays into a neighbour. In a right-to-left
    /// run the logical start of a glyph is its right edge.
    pub fn caret_offsets(&mut self, text: &str, style: &TextStyle, px: f32) -> Vec<f32> {
        let run = self.shape(text, style, px);
        let chars: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
        let mut offsets = vec![0.0f32; chars.len() + 1];
        offsets[chars.len()] = run.width;
        // A cluster ends where the next higher cluster begins, whatever the glyph order.
        let mut starts: Vec<usize> = run.glyphs.iter().map(|g| g.cluster).collect();
        starts.sort_unstable();
        starts.dedup();
        // Glyphs that share a cluster draw the same characters. Their combined advance is
        // shared out over those characters.
        let mut i = 0;
        let mut pen = 0.0f32;
        let mut last_end = None;
        let mut last_cluster = 0usize;
        while i < run.glyphs.len() {
            let cluster = run.glyphs[i].cluster;
            let rtl = run.glyphs[i].rtl;
            let mut j = i;
            let mut width = 0.0f32;
            while j < run.glyphs.len() && run.glyphs[j].cluster == cluster {
                width += run.glyphs[j].advance;
                j += 1;
            }
            let at = starts.partition_point(|&c| c <= cluster);
            let end = starts.get(at).copied().unwrap_or(text.len());
            let first = chars.partition_point(|&at| at < cluster);
            let last = chars.partition_point(|&at| at < end);
            let count = last.saturating_sub(first).max(1);
            for k in 0..count {
                if first + k < chars.len() {
                    let share = width * k as f32 / count as f32;
                    offsets[first + k] = if rtl {
                        pen + width - share
                    } else {
                        pen + share
                    };
                }
            }
            if cluster >= last_cluster {
                last_cluster = cluster;
                last_end = Some(if rtl { pen } else { pen + width });
            }
            pen += width;
            i = j;
        }
        if let Some(end) = last_end {
            offsets[chars.len()] = end;
        }
        offsets
    }

    /// Shape one line of text. The line is itemized into runs of one bidirectional level and
    /// one script, shaped run by run, and placed in visual order. Characters the family lacks
    /// come from its fallbacks, one shaping call per stretch of text that one font covers. A
    /// character no font has draws U+FFFD from the family's own face. The style's OpenType
    /// features apply to every call.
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
                    rtl: false,
                });
                run.width += NO_FONT_ADVANCE;
            }
            return run;
        }
        let features = if self.shaping == Shaping::IgnoreFeatures {
            Vec::new()
        } else {
            style
                .features
                .iter()
                .map(|(tag, value)| harfrust::Feature::new(harfrust::Tag::new(tag), *value, ..))
                .collect()
        };
        // Split into stretches covered by one font. `origin` maps each byte of a stretch back
        // to the byte of `text` it came from, since U+FFFD takes more bytes than the character
        // it stands in for.
        struct Stretch {
            pos: usize,
            text: String,
            origin: Vec<usize>,
        }
        for item in itemize(text) {
            let mut segments: Vec<Stretch> = Vec::new();
            for (at, ch) in text[item.range.clone()].char_indices() {
                let at = at + item.range.start;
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
            // A right-to-left run reads from its right edge, so its stretches go last first.
            if item.rtl() {
                segments.reverse();
            }
            for Stretch {
                pos,
                text: segment,
                origin,
            } in segments
            {
                let inst = chain[pos];
                let props = Props {
                    rtl: item.rtl(),
                    script: item.script,
                };
                let shaped = shape_segment(
                    self.font(inst),
                    &segment,
                    px,
                    self.shaping,
                    props,
                    &features,
                );
                for g in shaped {
                    run.glyphs.push(PlacedGlyph {
                        instance: inst,
                        glyph: g.glyph,
                        x: run.width + g.x_offset,
                        y: g.y_offset,
                        advance: g.advance,
                        cluster: origin.get(g.cluster).copied().unwrap_or(text.len()),
                        chain_pos: pos,
                        rtl: item.rtl(),
                    });
                    run.width += g.advance;
                }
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

/// Direction and script of the run being shaped.
#[derive(Clone, Copy)]
struct Props {
    rtl: bool,
    script: Option<harfrust::Script>,
}

/// Shape `text` in one font, returning glyphs in visual order. `Shaping::Off`, and any shaper
/// failure, fall back to one glyph per character at its nominal advance.
fn shape_segment(
    font: &Font,
    text: &str,
    px: f32,
    shaping: Shaping,
    props: Props,
    features: &[harfrust::Feature],
) -> Vec<Shaped> {
    if shaping != Shaping::Off {
        if let Some(shaped) = harfbuzz_shape(font, text, px, props, features) {
            return shaped;
        }
    }
    let mut plain: Vec<Shaped> = text
        .char_indices()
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
        .collect();
    if props.rtl {
        plain.reverse();
    }
    plain
}

fn harfbuzz_shape(
    font: &Font,
    text: &str,
    px: f32,
    props: Props,
    features: &[harfrust::Feature],
) -> Option<Vec<Shaped>> {
    let model = font.model();
    let upem = model.units_per_em().max(1) as f32;
    let scale = px / upem;
    let shaper = harfrust::ShaperFont::new(model);
    let mut buffer = harfrust::Buffer::new();
    buffer.push_str(text);
    buffer.set_direction(if props.rtl {
        harfrust::Direction::RightToLeft
    } else {
        harfrust::Direction::LeftToRight
    });
    buffer.set_script(props.script);
    buffer.guess_segment_properties();
    harfrust::shape(
        &shaper,
        &mut buffer,
        harfrust::ShapeOptions::new().features(features),
    )
    .ok()?;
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

    const AXES: &[u8] = include_bytes!("../tests/fonts/WhamTest-Axes.ttf");
    const ALEF: char = '\u{5d0}';
    const BET: char = '\u{5d1}';

    fn axes_registry() -> FontRegistry {
        let mut r = FontRegistry::new();
        r.declare_face(FaceDescriptor::new("axes"), AXES.to_vec())
            .unwrap();
        r.set_default_family("axes");
        r
    }

    #[test]
    fn a_face_reports_its_axis_ranges() {
        let r = axes_registry();
        let axes = r.axes(&TextStyle::default());
        let find = |tag: &str| axes.iter().find(|a| a.tag == tag).cloned();
        let range = |a: FontAxis| (a.min, a.default, a.max);
        assert_eq!(range(find("wdth").unwrap()), (75.0, 100.0, 125.0));
        assert_eq!(range(find("slnt").unwrap()), (-12.0, 0.0, 0.0));
        assert_eq!(range(find("WHAM").unwrap()), (0.0, 0.0, 1000.0));
        assert_eq!(range(find("wght").unwrap()), (100.0, 400.0, 900.0));
        // A static face has none.
        let mut r = FontRegistry::new();
        r.declare_face(FaceDescriptor::new("s"), REGULAR.to_vec())
            .unwrap();
        r.set_default_family("s");
        assert!(r.axes(&TextStyle::default()).is_empty());
    }

    #[test]
    fn a_second_axis_changes_advances() {
        let mut r = axes_registry();
        let w = |r: &mut FontRegistry, v: f32| {
            r.measure("A", &TextStyle::default().axis("wdth", v), 1000.0)
        };
        let (narrow, normal, wide) = (w(&mut r, 75.0), w(&mut r, 100.0), w(&mut r, 125.0));
        assert_eq!((narrow, normal, wide), (450.0, 600.0, 750.0));
        assert_eq!(r.measure("A", &TextStyle::default(), 1000.0), normal);
        // Between masters it interpolates, and past the axis it clamps.
        let mid = w(&mut r, 90.0);
        assert!(mid > narrow && mid < normal, "{mid}");
        assert_eq!(w(&mut r, 500.0), wide);
        // A custom axis, and weight alongside it.
        let custom = TextStyle::default().axis("WHAM", 1000.0);
        assert_eq!(r.measure("i", &custom, 1000.0), 500.0);
        assert_eq!(r.measure("i", &TextStyle::default(), 1000.0), 300.0);
        let both = TextStyle::default().weight(900).axis("wdth", 75.0);
        assert!(r.measure("B", &both, 1000.0) > 450.0);
        // An axis the face lacks is ignored.
        let mut st = registry();
        let plain = st.measure("A", &TextStyle::default(), 100.0);
        assert_eq!(
            st.measure("A", &TextStyle::default().axis("wdth", 75.0), 100.0),
            plain
        );
    }

    #[test]
    fn styles_on_the_same_location_share_an_instance() {
        let mut r = axes_registry();
        let a = r
            .resolve(&TextStyle::default().axis("wdth", 100.0))
            .unwrap();
        let b = r.resolve(&TextStyle::default()).unwrap();
        let c = r
            .resolve(&TextStyle::default().axis("wdth", 125.0))
            .unwrap();
        let clamped = r
            .resolve(&TextStyle::default().axis("wdth", 900.0))
            .unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(c, clamped);
    }

    #[test]
    fn the_slant_axis_changes_the_outline_not_the_advance() {
        let mut r = axes_registry();
        let upright = r.resolve(&TextStyle::default()).unwrap();
        let slanted = r
            .resolve(&TextStyle::default().axis("slnt", -12.0))
            .unwrap();
        assert_ne!(upright, slanted);
        let gid = r.font(upright).glyph_for_char('A').unwrap();
        let (m_up, _) = r.font(upright).rasterize_glyph(gid, 100.0);
        let (m_sl, _) = r.font(slanted).rasterize_glyph(gid, 100.0);
        assert!(m_sl.width > m_up.width, "{m_sl:?} vs {m_up:?}");
        let st = TextStyle::default().axis("slnt", -12.0);
        assert_eq!(
            r.measure("A", &st, 1000.0),
            r.measure("A", &TextStyle::default(), 1000.0)
        );
    }

    /// The test plan's assertion: `tnum` makes the digits one width.
    fn digit_widths(r: &mut FontRegistry, st: &TextStyle) -> (f32, f32) {
        (r.measure("1", st, 1000.0), r.measure("2", st, 1000.0))
    }

    #[test]
    fn tnum_makes_digits_equal_width_and_off_restores_proportional() {
        let mut r = axes_registry();
        let plain = TextStyle::default();
        let (one, two) = digit_widths(&mut r, &plain);
        assert_ne!(one, two, "digits are proportional by default");
        let tabular = TextStyle::default().feature("tnum", true);
        let (one, two) = digit_widths(&mut r, &tabular);
        assert_eq!((one, two), (500.0, 500.0));
        let off = tabular.clone().feature("tnum", false);
        assert_eq!(digit_widths(&mut r, &off), digit_widths(&mut r, &plain));
    }

    #[test]
    fn defeat_ignoring_the_feature_list_fails_the_tnum_assertion() {
        let mut r = axes_registry();
        r.set_shaping(Shaping::IgnoreFeatures);
        let tabular = TextStyle::default().feature("tnum", true);
        let (one, two) = digit_widths(&mut r, &tabular);
        // The tnum test above asserts equal widths. With the list ignored they differ.
        assert_ne!(one, two);
    }

    #[test]
    fn smcp_and_a_stylistic_set_substitute_glyphs() {
        let mut r = axes_registry();
        let st = TextStyle::default();
        assert_eq!(r.measure("a", &st, 1000.0), 500.0);
        assert_eq!(
            r.measure("a", &st.clone().feature("smcp", true), 1000.0),
            400.0
        );
        assert_eq!(
            r.measure("B", &st.clone().feature("ss01", true), 1000.0),
            900.0
        );
        assert_eq!(r.measure("B", &st, 1000.0), 600.0);
    }

    #[test]
    fn liga_and_kern_turn_off_by_tag() {
        let mut r = axes_registry();
        let st = TextStyle::default();
        assert_eq!(r.shape("fi", &st, 1000.0).glyphs.len(), 1);
        let no_liga = st.clone().feature("liga", false);
        assert_eq!(r.shape("fi", &no_liga, 1000.0).glyphs.len(), 2);
        let kerned = r.measure("AV", &st, 1000.0);
        let no_kern = st.clone().feature("kern", false);
        assert_eq!(r.measure("AV", &no_kern, 1000.0) - kerned, 120.0);
    }

    #[test]
    fn feature_settings_are_canonical() {
        let a = TextStyle::default()
            .feature("tnum", true)
            .feature("smcp", true);
        let b = TextStyle::default()
            .feature("smcp", true)
            .feature("tnum", true);
        assert_eq!(a, b);
        let c = TextStyle::default()
            .feature("tnum", false)
            .feature("tnum", true);
        assert_eq!(c.features.len(), 1);
        assert_eq!(c.features[0].1, 1);
    }

    fn clusters(run: &ShapedRun) -> Vec<usize> {
        run.glyphs.iter().map(|g| g.cluster).collect()
    }

    #[test]
    fn mixed_direction_text_is_shaped_per_run_in_visual_order() {
        let mut r = axes_registry();
        let st = TextStyle::default();
        // Logical: A B space alef bet space A B. The Hebrew run reads right to left.
        let text = format!("AB {ALEF}{BET} AB");
        let run = r.shape(&text, &st, 1000.0);
        let alef = text.find(ALEF).unwrap();
        let bet = text.find(BET).unwrap();
        assert_eq!(
            clusters(&run),
            vec![0, 1, 2, bet, alef, bet + 2, bet + 3, bet + 4]
        );
        let rtl: Vec<bool> = run.glyphs.iter().map(|g| g.rtl).collect();
        assert_eq!(
            rtl,
            vec![false, false, false, true, true, false, false, false]
        );
        // Glyph pens run left to right through the whole line.
        assert!(run.glyphs.windows(2).all(|w| w[0].x < w[1].x));
        assert_eq!(
            run.width,
            600.0 + 600.0 + 300.0 + 500.0 + 600.0 + 300.0 + 1200.0
        );
    }

    #[test]
    fn a_right_to_left_paragraph_puts_the_latin_run_on_the_left() {
        let mut r = axes_registry();
        let text = format!("{ALEF}{BET} AB");
        let run = r.shape(&text, &TextStyle::default(), 1000.0);
        let bet = text.find(BET).unwrap();
        // Visual: A B space bet alef.
        assert_eq!(clusters(&run), vec![bet + 3, bet + 4, bet + 2, bet, 0]);
    }

    #[test]
    fn a_line_with_several_scripts_is_shaped_per_script() {
        let mut r = axes_registry();
        let st = TextStyle::default();
        let text = "AB \u{3b1}B";
        let run = r.shape(text, &st, 1000.0);
        assert_eq!(run.glyphs.len(), 5);
        assert_eq!(run.width, 600.0 + 600.0 + 300.0 + 550.0 + 600.0);
    }

    #[test]
    fn carets_in_a_right_to_left_run_start_at_the_right_edge() {
        let mut r = axes_registry();
        let st = TextStyle::default();
        let text = format!("A{ALEF}{BET}B");
        let carets = r.caret_offsets(&text, &st, 1000.0);
        assert_eq!(carets.len(), 5);
        // Visual: A (0..600), bet (600..1100), alef (1100..1700), B (1700..2300).
        assert_eq!(carets, vec![0.0, 1700.0, 1100.0, 1700.0, 2300.0]);
    }

    #[test]
    fn shaping_off_still_places_a_right_to_left_run_in_visual_order() {
        let mut r = axes_registry();
        r.set_shaping(Shaping::Off);
        let text = format!("{ALEF}{BET}");
        let run = r.shape(&text, &TextStyle::default(), 1000.0);
        assert_eq!(clusters(&run), vec![ALEF.len_utf8(), 0]);
    }
}
