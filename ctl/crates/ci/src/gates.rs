//! The gate records of a CI run (`forgectl-ci-shows-progress-cheapest-first`).
//!
//! A CI command that runs several gates prints one marker line when each gate
//! starts and one when it ends, in the form
//!
//! ```text
//! ::forge-gate:: start <epoch-secs> <name>
//! ::forge-gate:: end <epoch-secs> <duration-secs> <ok|fail> <name>
//! ```
//!
//! `scripts/ci-gates.sh` prints them. The marker is data on the job's own
//! stdout, so it needs no new channel through flowd. [`crate::watch`] reads the
//! lines from the live container and writes a `gate_start` or `gate_end`
//! record to the run's jsonl as each one appears. [`events_in`] reads the same
//! lines from the finished output, which is how a gate the watcher missed
//! still reaches the log.

use std::collections::HashSet;

/// The text every marker line begins with.
pub const MARKER: &str = "::forge-gate::";

/// One gate boundary a CI command reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateEvent {
    Start {
        name: String,
        at: u64,
    },
    End {
        name: String,
        at: u64,
        duration_secs: u64,
        ok: bool,
    },
}

impl GateEvent {
    pub fn name(&self) -> &str {
        match self {
            GateEvent::Start { name, .. } | GateEvent::End { name, .. } => name,
        }
    }

    pub fn at(&self) -> u64 {
        match self {
            GateEvent::Start { at, .. } | GateEvent::End { at, .. } => *at,
        }
    }

    /// The record kind this event is filed under in the run's jsonl.
    pub fn kind(&self) -> &'static str {
        match self {
            GateEvent::Start { .. } => "gate_start",
            GateEvent::End { .. } => "gate_end",
        }
    }

    /// The fields of the jsonl record, beside `ts`, `run` and `kind`.
    pub fn fields(&self) -> serde_json::Value {
        match self {
            GateEvent::Start { name, .. } => serde_json::json!({ "gate": name }),
            GateEvent::End {
                name,
                duration_secs,
                ok,
                ..
            } => serde_json::json!({
                "gate": name,
                "duration_secs": duration_secs,
                "ok": ok,
            }),
        }
    }
}

/// The event a line carries, or `None` for any other line. Docker's own
/// `--timestamps` prefix is not expected: callers pass the job's raw line.
pub fn parse_line(line: &str) -> Option<GateEvent> {
    let rest = line.trim().strip_prefix(MARKER)?.trim_start();
    let (word, rest) = rest.split_once(' ')?;
    match word {
        "start" => {
            let (at, name) = rest.trim_start().split_once(' ')?;
            let at = at.parse().ok()?;
            let name = name.trim();
            (!name.is_empty()).then(|| GateEvent::Start {
                name: name.to_string(),
                at,
            })
        }
        "end" => {
            let mut parts = rest.trim_start().splitn(4, ' ');
            let at = parts.next()?.parse().ok()?;
            let duration_secs = parts.next()?.parse().ok()?;
            let ok = match parts.next()? {
                "ok" => true,
                "fail" => false,
                _ => return None,
            };
            let name = parts.next()?.trim();
            (!name.is_empty()).then(|| GateEvent::End {
                name: name.to_string(),
                at,
                duration_secs,
                ok,
            })
        }
        _ => None,
    }
}

/// Every gate event in `text`, in the order printed.
pub fn events_in(text: &str) -> Vec<GateEvent> {
    text.lines().filter_map(parse_line).collect()
}

/// Remembers which marker lines were already seen, so reading the same stretch
/// of a container's log twice records each gate once.
#[derive(Debug, Default, Clone)]
pub struct Tracker {
    seen: HashSet<String>,
    live: Option<String>,
}

impl Tracker {
    /// The events in `text` not seen before. The live gate follows them.
    pub fn absorb(&mut self, text: &str) -> Vec<GateEvent> {
        let mut fresh = Vec::new();
        for line in text.lines() {
            let Some(event) = parse_line(line) else {
                continue;
            };
            if !self.seen.insert(line.trim().to_string()) {
                continue;
            }
            match &event {
                GateEvent::Start { name, .. } => self.live = Some(name.clone()),
                GateEvent::End { name, .. } => {
                    if self.live.as_deref() == Some(name.as_str()) {
                        self.live = None;
                    }
                }
            }
            fresh.push(event);
        }
        fresh
    }

    /// The gate that has started and not yet ended.
    pub fn live(&self) -> Option<&str> {
        self.live.as_deref()
    }

    /// Whether this tracker has already recorded `event`.
    pub fn has_seen_event(&self, event: &GateEvent) -> bool {
        self.seen
            .iter()
            .any(|line| parse_line(line).as_ref() == Some(event))
    }
}

/// Write `events` to the run log. Returns the first write error, if any.
pub fn write_events(log: &crate::log::RunLog, events: &[GateEvent]) -> Result<(), String> {
    for event in events {
        log.event(event.kind(), event.at(), event.fields())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_line_and_an_end_line_parse() {
        assert_eq!(
            parse_line("::forge-gate:: start 1700000000 document format"),
            Some(GateEvent::Start {
                name: "document format".into(),
                at: 1700000000
            })
        );
        assert_eq!(
            parse_line("::forge-gate:: end 1700000007 7 fail cargo test"),
            Some(GateEvent::End {
                name: "cargo test".into(),
                at: 1700000007,
                duration_secs: 7,
                ok: false
            })
        );
    }

    #[test]
    fn other_lines_and_malformed_markers_are_not_events() {
        for line in [
            "== clippy",
            "",
            "::forge-gate:: start soon clippy",
            "::forge-gate:: end 1 2 maybe clippy",
            "::forge-gate:: start 5",
            "::forge-gate:: pause 5 x",
            "   [3s] clippy",
        ] {
            assert_eq!(parse_line(line), None, "{line:?}");
        }
    }

    #[test]
    fn events_keep_the_order_they_were_printed_in() {
        let text = "noise\n::forge-gate:: start 10 a\n::forge-gate:: end 11 1 ok a\n\
                    ::forge-gate:: start 11 b\nmore noise\n";
        let names: Vec<_> = events_in(text)
            .iter()
            .map(|e| format!("{}:{}", e.kind(), e.name()))
            .collect();
        assert_eq!(names, ["gate_start:a", "gate_end:a", "gate_start:b"]);
    }

    #[test]
    fn the_tracker_reports_each_line_once_and_follows_the_live_gate() {
        let mut tracker = Tracker::default();
        let first = tracker.absorb("::forge-gate:: start 10 a\n");
        assert_eq!(first.len(), 1);
        assert_eq!(tracker.live(), Some("a"));
        // The same stretch read again records nothing new.
        assert!(tracker.absorb("::forge-gate:: start 10 a\n").is_empty());
        let next = tracker.absorb("::forge-gate:: start 10 a\n::forge-gate:: end 12 2 ok a\n");
        assert_eq!(next.len(), 1);
        assert_eq!(tracker.live(), None);
        assert!(tracker.has_seen_event(&next[0]));
    }

    #[test]
    fn events_are_written_to_the_jsonl_with_name_and_duration() {
        let root = std::env::temp_dir().join(format!("forge-gates-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let log = crate::log::RunLog::open(&root, "feat", 1_700_000_000).unwrap();
        write_events(
            &log,
            &events_in("::forge-gate:: start 5 a\n::forge-gate:: end 9 4 ok a\n"),
        )
        .unwrap();
        let text = std::fs::read_to_string(log.path()).unwrap();
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows[0]["kind"], "gate_start");
        assert_eq!(rows[0]["gate"], "a");
        assert_eq!(rows[1]["kind"], "gate_end");
        assert_eq!(rows[1]["duration_secs"], 4);
        assert_eq!(rows[1]["ok"], true);
        let _ = std::fs::remove_dir_all(&root);
    }
}
