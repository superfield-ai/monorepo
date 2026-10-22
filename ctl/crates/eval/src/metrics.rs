//! Metric extraction: raw record in, typed metrics out.
//!
//! The rule for every metric: a value that could not be measured is
//! [`Measured::Unknown`]. It is never `0`, never a default, and it is left out
//! of distributions (reported as a separate unknown count). A measured zero is
//! `Known(0)` and means the thing was observed to be absent.
//!
//! Definitions (the one place they are written down):
//!
//! - **coordination calls**: the number of coordination round trips the run
//!   made (calls between the worker, the forge and any coordinator, counted by
//!   the capture). Known only when the capture recorded the count.
//! - **tokens**: tokens the vendor reported spending for the run, read from
//!   the vendor's `usage_tokens_field`. Unknown when the vendor reported none.
//! - **cost**: micro-USD the vendor reported, from `usage_cost_field`.
//!   Unknown when the vendor reported none.
//! - **duplicate work**: the number of attempts whose work fingerprint equals
//!   the fingerprint of an earlier attempt in the same run (the first
//!   occurrence is not a duplicate). Unknown when attempts are not recorded or
//!   any attempt lacks a fingerprint, since a missing fingerprint could hide a
//!   duplicate. No attempts at all is `Known(0)`.
//! - **spin**: seconds spent on attempts that did not progress, that is the
//!   sum of `secs` over attempts with `progressed == false`. Unknown when
//!   attempts are not recorded, any attempt lacks `progressed`, or a
//!   non-progressing attempt lacks `secs`.
//! - **time to merge**: `merged_at - started_at` in seconds. Known only for a
//!   run whose outcome is `merged` with both timestamps present and in order.
//!   A run that never merged has no time to merge, which is `Unknown`, never
//!   zero.
//! - **parked causes**: the sorted park reasons recorded for the run. Unknown
//!   when the capture did not record park state. `Known([])` means observed
//!   and never parked.
//! - **correctness**: whether the merged result was verified correct. Unknown
//!   when no verification was recorded.

use crate::record::{Outcome, RawRecord};
use std::collections::BTreeSet;

/// A value that is either measured or unknown. There is no default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Measured<T> {
    Known(T),
    Unknown,
}

impl<T> Measured<T> {
    pub fn from_option(v: Option<T>) -> Self {
        match v {
            Some(v) => Measured::Known(v),
            None => Measured::Unknown,
        }
    }

    pub fn known(&self) -> Option<&T> {
        match self {
            Measured::Known(v) => Some(v),
            Measured::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metrics {
    pub coordination_calls: Measured<u64>,
    pub tokens: Measured<u64>,
    pub cost_micro_usd: Measured<u64>,
    pub duplicate_work: Measured<u64>,
    pub spin_secs: Measured<u64>,
    pub time_to_merge_secs: Measured<u64>,
    pub parked_causes: Measured<Vec<String>>,
    pub correct: Measured<bool>,
}

/// Turn one raw record into its metrics.
pub fn extract(record: &RawRecord) -> Metrics {
    let o = &record.observation;
    Metrics {
        coordination_calls: Measured::from_option(o.coordination_calls),
        tokens: Measured::from_option(o.tokens),
        cost_micro_usd: Measured::from_option(o.cost_micro_usd),
        duplicate_work: duplicate_work(record),
        spin_secs: spin_secs(record),
        time_to_merge_secs: time_to_merge(record),
        parked_causes: match &o.parked_causes {
            Some(c) => {
                let mut c = c.clone();
                c.sort();
                Measured::Known(c)
            }
            None => Measured::Unknown,
        },
        correct: Measured::from_option(o.correct),
    }
}

fn duplicate_work(record: &RawRecord) -> Measured<u64> {
    let Some(attempts) = &record.observation.attempts else {
        return Measured::Unknown;
    };
    let mut seen = BTreeSet::new();
    let mut dupes = 0u64;
    for a in attempts {
        let Some(fp) = &a.work_fingerprint else {
            return Measured::Unknown;
        };
        if !seen.insert(fp.as_str()) {
            dupes += 1;
        }
    }
    Measured::Known(dupes)
}

fn spin_secs(record: &RawRecord) -> Measured<u64> {
    let Some(attempts) = &record.observation.attempts else {
        return Measured::Unknown;
    };
    let mut total = 0u64;
    for a in attempts {
        match a.progressed {
            None => return Measured::Unknown,
            Some(true) => {}
            Some(false) => match a.secs {
                Some(s) => total = total.saturating_add(s),
                None => return Measured::Unknown,
            },
        }
    }
    Measured::Known(total)
}

fn time_to_merge(record: &RawRecord) -> Measured<u64> {
    let o = &record.observation;
    if o.outcome != Outcome::Merged {
        return Measured::Unknown;
    }
    match (o.started_at_secs, o.merged_at_secs) {
        (Some(start), Some(end)) if end >= start => Measured::Known(end - start),
        _ => Measured::Unknown,
    }
}

/// Count, min, median, p90 and max over the known values of one metric.
///
/// Percentiles use the nearest-rank method on the sorted known values:
/// `sorted[ceil(p * n / 100) - 1]`. Median is the 50th percentile (the lower
/// middle for an even count) and p90 the 90th. All integer arithmetic. When
/// nothing was measured every statistic is `None`, which renders as unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Distribution {
    /// How many runs had a known value.
    pub count: usize,
    /// How many runs had this metric unknown.
    pub unknown: usize,
    pub min: Option<u64>,
    pub median: Option<u64>,
    pub p90: Option<u64>,
    pub max: Option<u64>,
}

impl Distribution {
    pub fn of(values: &[Measured<u64>]) -> Distribution {
        let mut known: Vec<u64> = values.iter().filter_map(|v| v.known().copied()).collect();
        known.sort_unstable();
        let unknown = values.len() - known.len();
        let rank = |pct: usize| -> Option<u64> {
            if known.is_empty() {
                return None;
            }
            let idx = (pct * known.len()).div_ceil(100).max(1) - 1;
            Some(known[idx])
        };
        Distribution {
            count: known.len(),
            unknown,
            min: known.first().copied(),
            median: rank(50),
            p90: rank(90),
            max: known.last().copied(),
        }
    }
}
