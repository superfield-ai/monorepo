//! Date parsing and validation, plus the `date_field` widget.
//!
//! The field is typed text with the placeholder `YYYY-MM-DD`. It reuses
//! `text_input`, so editing, selection and clipboard work as for any text box.
//! The widget yields the ISO date string only when the text is a real date.

use std::fmt;

use wham_core::batch::{Material, Quad};
use wham_core::types::Rect;
use wham_elements::text::TextBuffer;

use super::Ui;

/// A calendar date in the proleptic Gregorian calendar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsoDate {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

/// Why a string is not an ISO date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateError {
    /// Not exactly `YYYY-MM-DD` with ASCII digits.
    Format,
    /// Year is 0000.
    Year,
    /// Month is not 01 to 12.
    Month,
    /// Day does not exist in that month and year.
    Day,
}

impl fmt::Display for IsoDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Whether `year` is a leap year in the Gregorian calendar.
pub fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

/// Number of days in `month` (1 to 12) of `year`. Returns 0 for any other month.
pub fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Parses strict `YYYY-MM-DD` text. No surrounding whitespace is accepted.
pub fn parse_iso_date(text: &str) -> Result<IsoDate, DateError> {
    let b = text.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return Err(DateError::Format);
    }
    let digits = |s: &[u8]| -> Option<u32> {
        s.iter().try_fold(0u32, |acc, &c| {
            c.is_ascii_digit().then(|| acc * 10 + u32::from(c - b'0'))
        })
    };
    let (Some(year), Some(month), Some(day)) =
        (digits(&b[0..4]), digits(&b[5..7]), digits(&b[8..10]))
    else {
        return Err(DateError::Format);
    };
    let (year, month, day) = (year as u16, month as u8, day as u8);
    if year == 0 {
        return Err(DateError::Year);
    }
    if !(1..=12).contains(&month) {
        return Err(DateError::Month);
    }
    if day == 0 || day > days_in_month(year, month) {
        return Err(DateError::Day);
    }
    Ok(IsoDate { year, month, day })
}

impl Ui {
    /// Emits a date field backed by `buffer` and returns the ISO date (`YYYY-MM-DD`)
    /// when the text is a real date, otherwise `None`.
    ///
    /// Empty text is `None` and not flagged. Non-empty text that is not a real date
    /// is flagged invalid in the widget info and underlined in the error colour.
    pub fn date_field(&mut self, label: &str, buffer: &mut TextBuffer) -> Option<String> {
        self.text_input(label, buffer, "YYYY-MM-DD");
        let parsed = parse_iso_date(buffer.text());
        let invalid = !buffer.text().is_empty() && parsed.is_err();
        if invalid {
            if let Some(w) = self.widgets.last_mut() {
                w.state.invalid = true;
                let r = w.rect;
                let clip = self.active_clip;
                self.batch.push_quad(
                    Quad {
                        rect: Rect::new(r.x, r.y + r.h - 2.0, r.w, 2.0),
                        uv: Rect::new(0.0, 0.0, 1.0, 1.0),
                        color: self.theme.colors.error,
                        flags: 0,
                    },
                    Material::Solid,
                    clip,
                );
            }
        }
        parsed.ok().map(|d| d.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wham_core::input::{InputEvent, Modifiers, PointerEvent, TextInputEvent};
    use wham_core::theme::Theme;
    use wham_core::types::Vec2;

    #[test]
    fn accepts_real_dates() {
        let d = parse_iso_date("2026-10-13").unwrap();
        assert_eq!((d.year, d.month, d.day), (2026, 10, 13));
        assert_eq!(d.to_string(), "2026-10-13");
        assert!(parse_iso_date("0001-01-01").is_ok());
        assert!(parse_iso_date("9999-12-31").is_ok());
    }

    #[test]
    fn rejects_month_and_day_out_of_range() {
        assert_eq!(parse_iso_date("2026-13-01"), Err(DateError::Month));
        assert_eq!(parse_iso_date("2026-00-10"), Err(DateError::Month));
        assert_eq!(parse_iso_date("2026-01-00"), Err(DateError::Day));
        assert_eq!(parse_iso_date("2026-01-32"), Err(DateError::Day));
        assert_eq!(parse_iso_date("2026-04-31"), Err(DateError::Day));
        assert_eq!(parse_iso_date("0000-01-01"), Err(DateError::Year));
    }

    #[test]
    fn leap_years() {
        assert!(parse_iso_date("2024-02-29").is_ok());
        assert!(parse_iso_date("2000-02-29").is_ok());
        assert_eq!(parse_iso_date("2026-02-29"), Err(DateError::Day));
        assert_eq!(parse_iso_date("1900-02-29"), Err(DateError::Day));
        assert_eq!(parse_iso_date("2026-02-30"), Err(DateError::Day));
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
        assert_eq!(days_in_month(2026, 13), 0);
    }

    #[test]
    fn rejects_bad_format() {
        for s in [
            "",
            "2026-1-01",
            "2026/10/13",
            "20261013",
            " 2026-10-13",
            "2026-10-13 ",
            "2026-10-1x",
            "+026-10-13",
            "2026-10-133",
            "２０２６-10-13",
        ] {
            assert_eq!(parse_iso_date(s), Err(DateError::Format), "{s:?}");
        }
    }

    fn frame(ui: &mut Ui, buf: &mut TextBuffer, events: Vec<InputEvent>) -> Option<String> {
        ui.begin_frame(events, 800.0, 600.0, 1.0, 0.0);
        let out = ui.date_field("Evaluation date", buf);
        ui.end_frame();
        out
    }

    fn click(pos: Vec2) -> Vec<InputEvent> {
        let ev = PointerEvent {
            pos,
            button: Some(wham_core::input::PointerButton::Left),
            modifiers: Modifiers::default(),
        };
        vec![InputEvent::PointerDown(ev), InputEvent::PointerUp(ev)]
    }

    #[test]
    fn typing_yields_iso_date_only_when_valid() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        let mut buf = TextBuffer::new("");
        assert_eq!(frame(&mut ui, &mut buf, vec![]), None);
        // Focus the field by clicking it.
        let rect = ui.widgets()[0].rect;
        frame(
            &mut ui,
            &mut buf,
            click(Vec2::new(rect.x + 5.0, rect.y + 5.0)),
        );
        let type_text = |t: &str| {
            vec![InputEvent::TextInput(TextInputEvent {
                text: t.to_string(),
            })]
        };
        assert_eq!(frame(&mut ui, &mut buf, type_text("2026-02-3")), None);
        assert!(ui.widgets()[0].state.invalid);
        assert_eq!(buf.text(), "2026-02-3");
        assert_eq!(frame(&mut ui, &mut buf, type_text("0")), None);
        assert!(ui.widgets()[0].state.invalid, "Feb 30 is not a date");
        buf.set_text("2026-02-28");
        assert_eq!(
            frame(&mut ui, &mut buf, vec![]),
            Some("2026-02-28".to_string())
        );
        let w = &ui.widgets()[0];
        assert!(!w.state.invalid);
        assert_eq!(w.value.as_deref(), Some("2026-02-28"));
    }

    #[test]
    fn empty_is_none_and_not_invalid() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        let mut buf = TextBuffer::new("");
        assert_eq!(frame(&mut ui, &mut buf, vec![]), None);
        assert!(!ui.widgets()[0].state.invalid);
    }
}
