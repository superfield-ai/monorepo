//! When a named CI profile starts without a person: a clock schedule or a
//! release tag pattern (`ci-scheduled-and-tag-triggered-runs`).
//!
//! This module is the pure part: it parses a trigger spec and answers when it
//! is next due, or whether a tag matches. Nothing here starts a run. flowd
//! owns the clock and the tag stream, and feeds the answers into the same run
//! path a feature run uses.
//!
//! Specs are written in `.forgectl.yaml` profiles:
//!
//! - `every <N>m`: every N minutes, aligned to the Unix epoch (N >= 1).
//! - `daily HH:MM`: once a day at that UTC wall-clock time.
//! - tag pattern: a release tag glob where `*` matches any run of characters.

use std::fmt;

const MINUTES_PER_DAY: u64 = 24 * 60;

/// A parsed clock schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    /// Due at every minute that is a multiple of `minutes` since the epoch.
    EveryMinutes { minutes: u64 },
    /// Due once a day at `hour:minute` UTC.
    Daily { hour: u8, minute: u8 },
}

/// Why a trigger spec was refused. The message names the bad part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecError(pub String);

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SpecError {}

impl Schedule {
    /// Parse `every <N>m` or `daily HH:MM`.
    pub fn parse(spec: &str) -> Result<Self, SpecError> {
        let spec = spec.trim();
        if let Some(rest) = spec.strip_prefix("every ") {
            let digits = rest
                .strip_suffix('m')
                .ok_or_else(|| SpecError(format!("schedule {spec:?}: expected `every <N>m`")))?;
            let minutes: u64 = digits.parse().map_err(|_| {
                SpecError(format!(
                    "schedule {spec:?}: {digits:?} is not a number of minutes"
                ))
            })?;
            if minutes == 0 {
                return Err(SpecError(format!(
                    "schedule {spec:?}: minutes must be at least 1"
                )));
            }
            return Ok(Self::EveryMinutes { minutes });
        }
        if let Some(rest) = spec.strip_prefix("daily ") {
            let (h, m) = rest
                .split_once(':')
                .ok_or_else(|| SpecError(format!("schedule {spec:?}: expected `daily HH:MM`")))?;
            let hour: u8 = h
                .parse()
                .map_err(|_| SpecError(format!("schedule {spec:?}: bad hour")))?;
            let minute: u8 = m
                .parse()
                .map_err(|_| SpecError(format!("schedule {spec:?}: bad minute")))?;
            if hour > 23 || minute > 59 {
                return Err(SpecError(format!("schedule {spec:?}: time out of range")));
            }
            return Ok(Self::Daily { hour, minute });
        }
        Err(SpecError(format!(
            "schedule {spec:?}: must start with `every ` or `daily `"
        )))
    }

    /// The first minute strictly after `after_minute` at which this schedule
    /// is due. Minutes are whole minutes since the Unix epoch.
    pub fn next_due_after(&self, after_minute: u64) -> u64 {
        match *self {
            Self::EveryMinutes { minutes } => (after_minute / minutes + 1) * minutes,
            Self::Daily { hour, minute } => {
                let offset = u64::from(hour) * 60 + u64::from(minute);
                let day_start = after_minute - after_minute % MINUTES_PER_DAY;
                let today = day_start + offset;
                if today > after_minute {
                    today
                } else {
                    today + MINUTES_PER_DAY
                }
            }
        }
    }
}

/// Whether a release tag name matches a `*` glob. `*` matches any run of
/// characters, including none and `/`. Every other character matches itself.
pub fn tag_matches(pattern: &str, tag: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    // With no `*` the pattern must equal the tag exactly.
    if parts.len() == 1 {
        return pattern == tag;
    }
    let (first, rest) = (parts[0], &parts[1..]);
    let Some(mut remaining) = tag.strip_prefix(first) else {
        return false;
    };
    let (last, middle) = match rest.split_last() {
        Some((last, middle)) => (*last, middle),
        None => return false,
    };
    for part in middle {
        match remaining.find(part) {
            Some(at) => remaining = &remaining[at + part.len()..],
            None => return false,
        }
    }
    remaining.ends_with(last) && remaining.len() >= last.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_minutes_runs_at_each_aligned_minute() {
        let every = Schedule::parse("every 1m").unwrap();
        assert_eq!(every.next_due_after(100), 101);
        assert_eq!(every.next_due_after(101), 102);
    }

    #[test]
    fn every_five_minutes_skips_to_the_next_multiple() {
        let every = Schedule::parse("every 5m").unwrap();
        assert_eq!(every.next_due_after(100), 105);
        assert_eq!(every.next_due_after(104), 105);
        assert_eq!(every.next_due_after(105), 110);
    }

    #[test]
    fn daily_runs_at_the_utc_time_today_or_tomorrow() {
        let nightly = Schedule::parse("daily 02:30").unwrap();
        let day = 20_000 * MINUTES_PER_DAY;
        let at_0200 = day + 2 * 60;
        assert_eq!(nightly.next_due_after(at_0200), day + 2 * 60 + 30);
        assert_eq!(
            nightly.next_due_after(day + 2 * 60 + 30),
            day + MINUTES_PER_DAY + 2 * 60 + 30
        );
    }

    #[test]
    fn daily_rolls_over_when_the_time_has_passed() {
        let nightly = Schedule::parse("daily 02:30").unwrap();
        let day = 20_000 * MINUTES_PER_DAY;
        assert_eq!(
            nightly.next_due_after(day + 23 * 60),
            day + MINUTES_PER_DAY + 2 * 60 + 30
        );
    }

    #[test]
    fn malformed_specs_are_refused_by_name() {
        for bad in [
            "every 0m",
            "every 5",
            "every x m",
            "daily 24:00",
            "daily 1230",
            "weekly 02:00",
            "",
        ] {
            let err = Schedule::parse(bad).expect_err(bad);
            assert!(err.0.contains(bad.trim()), "{err}");
        }
    }

    #[test]
    fn release_tag_glob_matches_the_pattern_and_refuses_others() {
        assert!(tag_matches("v*", "v0.5.0"));
        assert!(tag_matches("release/*", "release/2026.10.19"));
        assert!(tag_matches("v*.0", "v1.2.0"));
        assert!(!tag_matches("v*.0", "v1.2.1"));
        assert!(!tag_matches("v*", "evals/v1"));
        assert!(!tag_matches("v1.2.0", "v1.2.0-rc1"));
        assert!(tag_matches("v1.2.0", "v1.2.0"));
    }

    #[test]
    fn tag_glob_handles_several_wildcards_in_order() {
        assert!(tag_matches("a*b*c", "axxbxxc"));
        assert!(tag_matches("a*b*c", "abc"));
        assert!(!tag_matches("a*b*c", "acb"));
        assert!(!tag_matches("a*b*c", "ab"));
    }
}
