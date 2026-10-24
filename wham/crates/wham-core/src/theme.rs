use crate::batch::{TextStyle, WEIGHT_BOLD};
use crate::tokens::{names, TextToken, TokenSet, TokenTable};
use crate::types::Color;

/// Which default text style a widget draws and measures with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextRole {
    /// Running text: field values, table cells, list items, notes.
    Body,
    /// Short captions and controls: labels, buttons, tabs, menu items.
    Label,
    /// Titles: banner and table column titles, timeline entry titles.
    Heading,
}

impl TextRole {
    /// The neutral default size of the role in logical pixels. Widgets draw at their own
    /// fixed sizes (12 to 16) relative to this size, so the default keeps those sizes.
    pub const fn default_size(self) -> f32 {
        match self {
            TextRole::Body | TextRole::Label => 15.0,
            TextRole::Heading => 16.0,
        }
    }
}

/// The default [`TextStyle`] of each [`TextRole`]. Every widget draws and measures with the
/// style of its role, so a host that sets a family or weight here restyles the whole UI and
/// layout follows.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyles {
    pub body: TextStyle,
    pub label: TextStyle,
    pub heading: TextStyle,
    /// Size in logical pixels of each role, before `font_scale` and the display scale. The
    /// neutral default is [`TextRole::default_size`].
    pub body_size: f32,
    pub label_size: f32,
    pub heading_size: f32,
}

impl Default for TextStyles {
    fn default() -> Self {
        Self {
            body: TextStyle::default(),
            label: TextStyle::default(),
            heading: TextStyle::default().weight(WEIGHT_BOLD),
            body_size: TextRole::Body.default_size(),
            label_size: TextRole::Label.default_size(),
            heading_size: TextRole::Heading.default_size(),
        }
    }
}

impl TextStyles {
    pub fn get(&self, role: TextRole) -> &TextStyle {
        match role {
            TextRole::Body => &self.body,
            TextRole::Label => &self.label,
            TextRole::Heading => &self.heading,
        }
    }

    /// The size in logical pixels of `role`.
    pub fn size(&self, role: TextRole) -> f32 {
        match role {
            TextRole::Body => self.body_size,
            TextRole::Label => self.label_size,
            TextRole::Heading => self.heading_size,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Theme {
    pub font_scale: f32,
    pub high_contrast: bool,
    pub reduced_motion: bool,
    pub colors: ThemeColors,
    /// Default text style per role.
    pub text_styles: TextStyles,
    /// Every named token the host or kit supplied: lengths, radii, text styles and any colours.
    /// The fields above are what widgets read. Empty in the neutral default.
    pub tokens: TokenSet,
    /// Blend progress between light and dark themes.
    /// 0.0 = fully light, 1.0 = fully dark.
    pub transition_progress: f32,
}

#[derive(Clone, Debug)]
pub struct ThemeColors {
    pub background: Color,
    pub surface: Color,
    pub text: Color,
    pub text_muted: Color,
    pub primary: Color,
    pub error: Color,
    pub success: Color,
    pub focus_ring: Color,
}

impl Theme {
    /// Light theme — the default appearance.
    pub fn light() -> Self {
        Self {
            font_scale: 1.0,
            high_contrast: false,
            reduced_motion: false,
            transition_progress: 0.0,
            text_styles: TextStyles::default(),
            tokens: TokenSet::default(),
            colors: ThemeColors {
                background: Color::rgba(0.97, 0.97, 0.96, 1.0),
                surface: Color::rgba(1.0, 1.0, 1.0, 1.0),
                text: Color::rgba(0.1, 0.1, 0.12, 1.0),
                text_muted: Color::rgba(0.25, 0.25, 0.29, 1.0),
                primary: Color::rgba(0.16, 0.36, 0.72, 1.0),
                error: Color::rgba(0.70, 0.16, 0.16, 1.0),
                success: Color::rgba(0.12, 0.43, 0.18, 1.0),
                focus_ring: Color::rgba(0.2, 0.45, 0.9, 0.8),
            },
        }
    }

    /// Dark theme — suitable for `prefers-color-scheme: dark`.
    pub fn dark() -> Self {
        Self {
            font_scale: 1.0,
            high_contrast: false,
            reduced_motion: false,
            transition_progress: 1.0,
            text_styles: TextStyles::default(),
            tokens: TokenSet::default(),
            colors: ThemeColors {
                // ~#1a1a1a
                background: Color::rgba(0.102, 0.102, 0.102, 1.0),
                // ~#252525
                surface: Color::rgba(0.145, 0.145, 0.145, 1.0),
                // ~#e8e8e8
                text: Color::rgba(0.91, 0.91, 0.91, 1.0),
                // ~#e0e0e0
                text_muted: Color::rgba(0.88, 0.88, 0.88, 1.0),
                // slightly brighter accent so it pops on dark surfaces
                primary: Color::rgba(0.40, 0.66, 1.0, 1.0),
                error: Color::rgba(1.0, 0.49, 0.49, 1.0),
                success: Color::rgba(0.27, 0.82, 0.38, 1.0),
                focus_ring: Color::rgba(0.35, 0.58, 0.98, 0.85),
            },
        }
    }

    /// Build a theme from `table`: the neutral light or dark default, with every token of the
    /// chosen variant laid over it. The kit supplies the palette, lengths, radii and text styles.
    pub fn from_table(table: &TokenTable, dark: bool) -> Self {
        let base = if dark { Self::dark() } else { Self::light() };
        base.with_tokens(table.variant(dark))
    }

    /// This theme with `tokens` laid over it. Tokens named in [`names`] set the colours and the
    /// per-role text styles widgets read. All tokens are kept in [`Theme::tokens`].
    pub fn with_tokens(mut self, tokens: &TokenSet) -> Self {
        let c = &mut self.colors;
        for (name, slot) in [
            (names::BACKGROUND, &mut c.background),
            (names::SURFACE, &mut c.surface),
            (names::TEXT, &mut c.text),
            (names::TEXT_MUTED, &mut c.text_muted),
            (names::PRIMARY, &mut c.primary),
            (names::ERROR, &mut c.error),
            (names::SUCCESS, &mut c.success),
            (names::FOCUS_RING, &mut c.focus_ring),
        ] {
            if let Some(v) = tokens.colors.get(name) {
                *slot = *v;
            }
        }
        for (name, slot, size) in [
            (
                names::BODY,
                &mut self.text_styles.body,
                &mut self.text_styles.body_size,
            ),
            (
                names::LABEL,
                &mut self.text_styles.label,
                &mut self.text_styles.label_size,
            ),
            (
                names::HEADING,
                &mut self.text_styles.heading,
                &mut self.text_styles.heading_size,
            ),
        ] {
            if let Some(t) = tokens.text_styles.get(name) {
                *slot = t.style.clone();
                *size = t.size;
            }
        }
        self.tokens.merge(tokens);
        self
    }

    /// The named colour token, if the host or kit supplied it.
    pub fn color_token(&self, name: &str) -> Option<Color> {
        self.tokens.colors.get(name).copied()
    }

    /// The named length token in logical pixels.
    pub fn length_token(&self, name: &str) -> Option<f32> {
        self.tokens.lengths.get(name).copied()
    }

    /// The named radius token in logical pixels.
    pub fn radius_token(&self, name: &str) -> Option<f32> {
        self.tokens.radii.get(name).copied()
    }

    /// The named text-style token (family, weight, slant and size).
    pub fn text_token(&self, name: &str) -> Option<&TextToken> {
        self.tokens.text_styles.get(name)
    }

    /// The default text style of `role`.
    pub fn text_style(&self, role: TextRole) -> &TextStyle {
        self.text_styles.get(role)
    }

    /// Pixel size of text drawn in `role` for a widget whose neutral size is `base` logical
    /// pixels: the role's token size scaled by `base` over the role's neutral size, times
    /// `font_scale` and the display `scale`. With the neutral default this is
    /// `base * font_scale * scale`.
    pub fn font_px(&self, role: TextRole, base: f32, scale: f32) -> f32 {
        self.text_styles.size(role) * (base / role.default_size()) * self.font_scale * scale
    }

    /// How much a row of `role` text grows: the token size over the neutral size, never below
    /// 1.0. A host that enlarges a token gets taller rows and hit areas, a smaller token keeps
    /// the neutral height.
    pub fn size_growth(&self, role: TextRole) -> f32 {
        (self.text_styles.size(role) / role.default_size()).max(1.0)
    }

    /// Backwards-compatible alias for `Theme::light()`.
    #[inline]
    pub fn default_light() -> Self {
        Self::light()
    }

    /// Linearly interpolate all color channels and scalar fields between two
    /// themes.  `t = 0.0` returns a copy of `a`; `t = 1.0` returns a copy of
    /// `b`.  `t` is clamped to `[0.0, 1.0]`.
    pub fn interpolate(a: &Theme, b: &Theme, t: f32) -> Theme {
        let t = t.clamp(0.0, 1.0);
        Theme {
            font_scale: lerp(a.font_scale, b.font_scale, t),
            high_contrast: if t < 0.5 {
                a.high_contrast
            } else {
                b.high_contrast
            },
            reduced_motion: if t < 0.5 {
                a.reduced_motion
            } else {
                b.reduced_motion
            },
            transition_progress: t,
            text_styles: if t < 0.5 {
                a.text_styles.clone()
            } else {
                b.text_styles.clone()
            },
            tokens: lerp_tokens(&a.tokens, &b.tokens, t),
            colors: ThemeColors {
                background: lerp_color(a.colors.background, b.colors.background, t),
                surface: lerp_color(a.colors.surface, b.colors.surface, t),
                text: lerp_color(a.colors.text, b.colors.text, t),
                text_muted: lerp_color(a.colors.text_muted, b.colors.text_muted, t),
                primary: lerp_color(a.colors.primary, b.colors.primary, t),
                error: lerp_color(a.colors.error, b.colors.error, t),
                success: lerp_color(a.colors.success, b.colors.success, t),
                focus_ring: lerp_color(a.colors.focus_ring, b.colors.focus_ring, t),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn lerp_map(
    a: &std::collections::BTreeMap<String, f32>,
    b: &std::collections::BTreeMap<String, f32>,
    t: f32,
) -> std::collections::BTreeMap<String, f32> {
    a.iter()
        .map(|(k, &v)| (k.clone(), b.get(k).map_or(v, |&w| lerp(v, w, t))))
        .collect()
}

/// Colours, lengths and radii named in both sets blend. Names only in `a` keep `a`'s value.
/// Text styles switch at the midpoint, like `Theme::text_styles`.
fn lerp_tokens(a: &TokenSet, b: &TokenSet, t: f32) -> TokenSet {
    TokenSet {
        colors: a
            .colors
            .iter()
            .map(|(k, &v)| {
                (
                    k.clone(),
                    b.colors.get(k).map_or(v, |&w| lerp_color(v, w, t)),
                )
            })
            .collect(),
        lengths: lerp_map(&a.lengths, &b.lengths, t),
        radii: lerp_map(&a.radii, &b.radii, t),
        text_styles: if t < 0.5 {
            a.text_styles.clone()
        } else {
            b.text_styles.clone()
        },
    }
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    Color::rgba(
        lerp(a.r, b.r, t),
        lerp(a.g, b.g, t),
        lerp(a.b, b.b, t),
        lerp(a.a, b.a, t),
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    #[test]
    fn light_defaults() {
        let t = Theme::light();
        assert!(approx_eq(t.transition_progress, 0.0));
        assert!(!t.reduced_motion);
        assert!(!t.high_contrast);
        // Background should be close to white.
        assert!(t.colors.background.r > 0.9);
        assert!(t.colors.background.b > 0.9);
        // Text should be dark.
        assert!(t.colors.text.r < 0.2);
    }

    #[test]
    fn dark_defaults() {
        let t = Theme::dark();
        assert!(approx_eq(t.transition_progress, 1.0));
        assert!(!t.reduced_motion);
        // Background should be dark.
        assert!(t.colors.background.r < 0.2);
        // Text should be light.
        assert!(t.colors.text.r > 0.8);
    }

    #[test]
    fn default_light_alias() {
        let a = Theme::default_light();
        let b = Theme::light();
        assert!(approx_eq(a.transition_progress, b.transition_progress));
        assert!(approx_eq(a.colors.background.r, b.colors.background.r));
    }

    #[test]
    fn interpolate_at_zero_matches_a() {
        let a = Theme::light();
        let b = Theme::dark();
        let mid = Theme::interpolate(&a, &b, 0.0);
        assert!(approx_eq(mid.colors.background.r, a.colors.background.r));
        assert!(approx_eq(mid.colors.text.r, a.colors.text.r));
        assert!(approx_eq(mid.transition_progress, 0.0));
    }

    #[test]
    fn interpolate_at_one_matches_b() {
        let a = Theme::light();
        let b = Theme::dark();
        let mid = Theme::interpolate(&a, &b, 1.0);
        assert!(approx_eq(mid.colors.background.r, b.colors.background.r));
        assert!(approx_eq(mid.colors.text.r, b.colors.text.r));
        assert!(approx_eq(mid.transition_progress, 1.0));
    }

    #[test]
    fn interpolate_midpoint() {
        let a = Theme::light();
        let b = Theme::dark();
        let mid = Theme::interpolate(&a, &b, 0.5);
        let expected_bg_r = (a.colors.background.r + b.colors.background.r) * 0.5;
        assert!(approx_eq(mid.colors.background.r, expected_bg_r));
        assert!(approx_eq(mid.transition_progress, 0.5));
    }

    #[test]
    fn interpolate_clamps_t() {
        let a = Theme::light();
        let b = Theme::dark();
        let over = Theme::interpolate(&a, &b, 2.0);
        assert!(approx_eq(over.transition_progress, 1.0));
        let under = Theme::interpolate(&a, &b, -1.0);
        assert!(approx_eq(under.transition_progress, 0.0));
    }

    #[test]
    fn reduced_motion_flag_propagates() {
        let mut a = Theme::light();
        a.reduced_motion = true;
        let b = Theme::dark();
        // At t < 0.5 reduced_motion comes from a.
        let mid = Theme::interpolate(&a, &b, 0.3);
        assert!(mid.reduced_motion);
        // At t >= 0.5 reduced_motion comes from b.
        let mid2 = Theme::interpolate(&a, &b, 0.7);
        assert!(!mid2.reduced_motion);
    }

    // --- tokens ---------------------------------------------------------------------------

    use crate::batch::TextStyle;
    use crate::tokens::{contrast_ratio, names, to_hex, TextToken, TokenSet, TokenTable};

    /// A test kit: neutral invented names and values, not a brand.
    fn test_kit() -> TokenTable {
        let set = |bg, surface, text, muted| {
            TokenSet::new()
                .color_hex(names::BACKGROUND, bg)
                .unwrap()
                .color_hex(names::SURFACE, surface)
                .unwrap()
                .color_hex(names::TEXT, text)
                .unwrap()
                .color_hex(names::TEXT_MUTED, muted)
                .unwrap()
                .color_hex("accent_extra", "#336699")
                .unwrap()
                .length("gap", 12.0)
                .radius("card", 6.0)
                .text_style(
                    names::BODY,
                    TextToken::new(TextStyle::default().family("Kit Sans").weight(450), 17.0),
                )
                .text_style(
                    names::HEADING,
                    TextToken::new(TextStyle::default().family("Kit Serif").weight(700), 24.0),
                )
        };
        TokenTable {
            light: set("#fafafa", "#ffffff", "#111111", "#444444"),
            dark: set("#101010", "#1c1c1c", "#f2f2f2", "#cccccc"),
        }
    }

    #[test]
    fn token_table_values_reach_the_theme_in_light_and_dark() {
        let table = test_kit();
        for (dark, bg, surface, text, muted) in [
            (false, "#fafafa", "#ffffff", "#111111", "#444444"),
            (true, "#101010", "#1c1c1c", "#f2f2f2", "#cccccc"),
        ] {
            let t = Theme::from_table(&table, dark);
            assert_eq!(to_hex(t.colors.background), bg);
            assert_eq!(to_hex(t.colors.surface), surface);
            assert_eq!(to_hex(t.colors.text), text);
            assert_eq!(to_hex(t.colors.text_muted), muted);
            assert_eq!(to_hex(t.color_token("accent_extra").unwrap()), "#336699");
            assert_eq!(t.length_token("gap"), Some(12.0));
            assert_eq!(t.radius_token("card"), Some(6.0));
            assert_eq!(t.transition_progress, if dark { 1.0 } else { 0.0 });
        }
    }

    #[test]
    fn unnamed_tokens_fall_back_to_the_neutral_default() {
        let t = Theme::from_table(&test_kit(), false);
        // The kit named no `primary`: the neutral default stays.
        assert_eq!(t.colors.primary.r, Theme::light().colors.primary.r);
        assert!(t.color_token("primary").is_none());
        // An empty table is the neutral default.
        let n = Theme::from_table(&TokenTable::default(), true);
        assert_eq!(n.colors.background.r, Theme::dark().colors.background.r);
    }

    #[test]
    fn text_style_tokens_name_family_weight_and_size() {
        let t = Theme::from_table(&test_kit(), false);
        let body = t.text_token(names::BODY).unwrap();
        assert_eq!(body.style.family.as_deref(), Some("Kit Sans"));
        assert_eq!(body.style.weight, 450);
        assert_eq!(body.size, 17.0);
        // Widgets read the role style: family and weight follow the token.
        assert_eq!(
            t.text_style(TextRole::Body).family.as_deref(),
            Some("Kit Sans")
        );
        assert_eq!(t.text_style(TextRole::Heading).weight, 700);
        // No label token: the neutral default role style stays.
        assert_eq!(*t.text_style(TextRole::Label), TextStyle::default());
    }

    #[test]
    fn interpolating_blends_token_colours_and_lengths() {
        let a = Theme::from_table(&test_kit(), false);
        let b = Theme::from_table(&test_kit(), true);
        let mid = Theme::interpolate(&a, &b, 0.5);
        let want = (a.colors.text.r + b.colors.text.r) * 0.5;
        assert!(approx_eq(mid.color_token(names::TEXT).unwrap().r, want));
        assert_eq!(mid.length_token("gap"), Some(12.0));
    }

    #[test]
    fn neutral_default_ships_no_palette_beyond_the_eight_widget_colours() {
        for t in [Theme::light(), Theme::dark()] {
            assert!(t.tokens.colors.is_empty());
            assert!(t.tokens.lengths.is_empty());
            assert!(t.tokens.radii.is_empty());
            assert!(t.tokens.text_styles.is_empty());
        }
    }

    /// Body-size text must reach 4.5:1 (WCAG AA) on both the page and the card surface.
    fn contrast_failures(t: &Theme) -> Vec<String> {
        let c = &t.colors;
        let mut bad = Vec::new();
        for (name, fg) in [
            ("text", c.text),
            ("text_muted", c.text_muted),
            ("primary", c.primary),
            ("error", c.error),
            ("success", c.success),
        ] {
            for (bg_name, bg) in [("background", c.background), ("surface", c.surface)] {
                let r = contrast_ratio(fg, bg);
                if r < 4.5 {
                    bad.push(format!("{name} on {bg_name}: {r:.2}:1"));
                }
            }
        }
        bad
    }

    #[test]
    fn default_themes_meet_4_5_to_1_in_light_and_dark() {
        assert_eq!(contrast_failures(&Theme::light()), Vec::<String>::new());
        assert_eq!(contrast_failures(&Theme::dark()), Vec::<String>::new());
        let kit = test_kit();
        assert_eq!(
            contrast_failures(&Theme::from_table(&kit, false)),
            Vec::<String>::new()
        );
        assert_eq!(
            contrast_failures(&Theme::from_table(&kit, true)),
            Vec::<String>::new()
        );
    }

    /// Defeat run: lighten secondary text below 4.5:1 and the contrast test reports it.
    #[test]
    fn defeat_lightened_secondary_text_fails_the_contrast_check() {
        for dark in [false, true] {
            let mut t = if dark { Theme::dark() } else { Theme::light() };
            // Light: #b0b0b0 on white-ish; dark: #555555 on near-black. Both under 4.5:1.
            t.colors.text_muted = if dark {
                crate::tokens::parse_hex("#555555").unwrap()
            } else {
                crate::tokens::parse_hex("#b0b0b0").unwrap()
            };
            let bad = contrast_failures(&t);
            assert!(bad.iter().any(|m| m.starts_with("text_muted")), "{bad:?}");
        }
    }
}
