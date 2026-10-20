//! WCAG AA contrast for the text that key_value_detail and table cells draw.
//!
//! The theme token gate lives in wham-core. This test measures the colours
//! the widgets actually emit, so a widget that picks a lighter colour than its
//! token, or a token lightened later, fails the build.

use ui_core::theme::Theme;
use ui_core::ui::{KeyValueEntry, TableColumn, TableModel, TableState, Ui};
use ui_core::Color;

const AA_NORMAL_TEXT: f64 = 4.5;

fn linear(channel: f32) -> f64 {
    let c = f64::from(channel);
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance(c: Color) -> f64 {
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

fn contrast(a: Color, b: Color) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn over(fg: Color, alpha: f32, bg: Color) -> Color {
    let mix = |f: f32, b: f32| f * alpha + b * (1.0 - alpha);
    Color::rgba(mix(fg.r, bg.r), mix(fg.g, bg.g), mix(fg.b, bg.b), 1.0)
}

/// Every background a detail label or table cell can sit on.
fn backgrounds(t: &Theme) -> Vec<(&'static str, Color)> {
    let c = &t.colors;
    vec![
        ("background", c.background),
        ("surface", c.surface),
        ("striped row", over(c.surface, 0.6, c.background)),
        ("selected row", over(c.primary, 0.25, c.background)),
        ("selected row on surface", over(c.primary, 0.25, c.surface)),
    ]
}

/// Renders a detail list and a table with a selected row, then returns every
/// text run that falls under 4.5:1 on any background it can be drawn on.
fn failures(name: &str, theme: Theme) -> Vec<String> {
    let mut ui = Ui::new(800.0, 600.0, theme.clone());
    ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
    ui.key_value_detail(&[
        KeyValueEntry::new("Owner", "ops-a"),
        KeyValueEntry::new("Status", "Detected"),
    ]);
    let model = TableModel {
        columns: vec![
            TableColumn::new("ref", "Reference", true),
            TableColumn::new("owner", "Owner", true),
        ],
        rows: (0..4)
            .map(|i| vec![format!("PO-{i}"), "ops-a".to_string()])
            .collect(),
    };
    let mut state = TableState::new();
    state.selected = Some(1);
    ui.table("queue", &model, &mut state, 200.0);

    let runs = &ui.batch().text_runs;
    for text in ["Owner", "Status", "ops-a", "Reference", "PO-1"] {
        assert!(runs.iter().any(|r| r.text == text), "missing run {text}");
    }
    let mut out = Vec::new();
    for run in runs {
        for (bg_name, bg) in backgrounds(&theme) {
            let ratio = contrast(run.color, bg);
            if ratio < AA_NORMAL_TEXT {
                out.push(format!(
                    "{name}: {:?} on {bg_name} is {ratio:.2}:1",
                    run.text
                ));
            }
        }
    }
    out
}

#[test]
fn detail_labels_and_table_cells_meet_wcag_aa() {
    let mut all = failures("light", Theme::light());
    all.extend(failures("dark", Theme::dark()));
    assert!(all.is_empty(), "contrast failures:\n{}", all.join("\n"));
}

/// Defeat run: the light grey reported from the queue screen must fail.
#[test]
fn a_lightened_label_token_fails_the_gate() {
    let mut theme = Theme::light();
    theme.colors.text_muted = Color::rgba(0.62, 0.62, 0.64, 1.0);
    let found = failures("light", theme);
    assert!(
        found.iter().any(|f| f.contains("\"Owner\"")),
        "a lightened label passed: {found:?}"
    );
}
