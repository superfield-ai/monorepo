//! Strict ISO `YYYY-MM-DD` date parsing.
//!
//! Pure functions with no dependency on the UI. The form model validates date
//! fields with them and `ui-core` re-exports them as `ui_core::ui::date`.

use std::fmt;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
