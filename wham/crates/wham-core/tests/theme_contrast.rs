//! WCAG AA contrast gate for every text token the themes define.
//!
//! Each text colour is measured against the backgrounds it is drawn on, in
//! both the light and the dark theme. Any pair under 4.5:1 fails the build.

use wham_core::theme::Theme;
use wham_core::types::Color;

const AA_NORMAL_TEXT: f64 = 4.5;

/// Muted (secondary) text tokens must reach 7:1 (WCAG AAA), not just AA.
///
/// Why: the rasterizer renders small anti-aliased glyph strokes lighter than
/// the token colour, so the effective on-screen contrast of a 14 px label is
/// below the measured token ratio. Until the rasterizer renders full-weight
/// strokes, the muted tokens carry extra margin. Lower this to AA_NORMAL_TEXT
/// only when that rasterizer fix lands.
const MUTED_TEXT: f64 = 7.0;

fn required_ratio(label: &str) -> f64 {
    if label.contains("text_muted") {
        MUTED_TEXT
    } else {
        AA_NORMAL_TEXT
    }
}

fn linear(channel: f32) -> f64 {
    let c = f64::from(channel);
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 2.x relative luminance of an opaque colour.
fn luminance(c: Color) -> f64 {
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

/// WCAG 2.x contrast ratio, always >= 1.0.
fn contrast(a: Color, b: Color) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Source-over blend of `fg` (with its own alpha scaled to `alpha`) on `bg`.
fn over(fg: Color, alpha: f32, bg: Color) -> Color {
    let mix = |f: f32, b: f32| f * alpha + b * (1.0 - alpha);
    Color::rgba(mix(fg.r, bg.r), mix(fg.g, bg.g), mix(fg.b, bg.b), 1.0)
}

/// Every (name, text colour, background) pair a theme draws text with.
fn pairs(name: &str, t: &Theme) -> Vec<(String, Color, Color)> {
    let c = &t.colors;
    let mut out = Vec::new();
    for (bg_name, bg) in [("background", c.background), ("surface", c.surface)] {
        for (tok, fg) in [
            ("text", c.text),
            ("text_muted", c.text_muted),
            ("primary", c.primary),
            ("error", c.error),
            ("success", c.success),
        ] {
            out.push((format!("{name}: {tok} on {bg_name}"), fg, bg));
        }
    }
    // Status chips draw tone-coloured text on an 18% tint of the same tone.
    for (bg_name, bg) in [("background", c.background), ("surface", c.surface)] {
        for (tok, fg) in [
            ("text_muted", c.text_muted),
            ("primary", c.primary),
            ("success", c.success),
            ("error", c.error),
        ] {
            out.push((
                format!("{name}: {tok} on its status-chip tint over {bg_name}"),
                fg,
                over(fg, 0.18, bg),
            ));
        }
    }
    out
}

#[test]
fn every_text_token_meets_wcag_aa() {
    let mut failures = Vec::new();
    for (name, theme) in [("light", Theme::light()), ("dark", Theme::dark())] {
        for (label, fg, bg) in pairs(name, &theme) {
            let ratio = contrast(fg, bg);
            println!("{label}: {ratio:.2}:1");
            let need = required_ratio(&label);
            if ratio < need {
                failures.push(format!("{label} is {ratio:.2}:1, needs {need}:1"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "contrast failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn contrast_helper_matches_wcag_reference_values() {
    let black = Color::rgba(0.0, 0.0, 0.0, 1.0);
    let white = Color::rgba(1.0, 1.0, 1.0, 1.0);
    assert!((contrast(black, white) - 21.0).abs() < 1e-9);
    assert!((contrast(white, white) - 1.0).abs() < 1e-9);
}
