//! Evidence clusters (`ctx-governed-proposals`, `docs/contextctl/architecture.md`
//! §10): originating events, known derivative copies, consumed deliveries and
//! unknown ancestry.
//!
//! Causation ids, no-op detection and depth limits constrain feedback loops;
//! they do not establish independence. A cluster does. Twenty reports of one
//! event are one origin with nineteen copies. A report written by someone who
//! consumed a delivery of the very knowledge under challenge, or a synthetic
//! re-import of earlier output, is derivative however many times it is
//! repeated. A report whose ancestry cannot be observed stays `unknown` and is
//! never counted as independent. Only distinct first-hand originating events
//! count, and the count is a floor a target's policy compares against.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// What a report says about where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReportOrigin {
    /// First-hand observation of the originating event `event`.
    Original { event: String },
    /// A copy of another report in the cluster, by that report's id.
    Copy { of: String },
    /// Written by a consumer of a delivery of knowledge. It reflects what the
    /// delivery said, not an independent observation of the world.
    ConsumedDelivery { delivery: String },
    /// Known synthetic output imported again as if it were observation.
    SyntheticReimport { of: String },
    /// Ancestry the service cannot observe.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub id: String,
    pub reporter: String,
    pub origin: ReportOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClusterError {
    /// The same report id with different content.
    ConflictingReport(String),
}

impl std::fmt::Display for ClusterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClusterError::ConflictingReport(id) => {
                write!(
                    f,
                    "report {id} is already in the cluster with different content"
                )
            }
        }
    }
}

impl std::error::Error for ClusterError {}

/// What a cluster establishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterSummary {
    /// Distinct first-hand originating events.
    pub originating_events: BTreeSet<String>,
    /// Reports that are known copies, by the event they trace to.
    pub derivative_copies: BTreeMap<String, usize>,
    /// Deliveries whose consumers are among the reporters.
    pub consumed_deliveries: BTreeSet<String>,
    /// Synthetic re-imports.
    pub synthetic_reimports: usize,
    /// Reports whose ancestry cannot be traced.
    pub unknown_ancestry: BTreeSet<String>,
}

impl ClusterSummary {
    /// The number of independent confirmations: distinct originating events.
    /// Copies, consumed-delivery reports, re-imports and unknown ancestry add
    /// nothing, whatever their number.
    pub fn independent_confirmations(&self) -> usize {
        self.originating_events.len()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceCluster {
    reports: BTreeMap<String, Report>,
}

impl EvidenceCluster {
    pub fn new() -> Self {
        EvidenceCluster::default()
    }

    /// Add a report. The same report again is a no-op; the same id with other
    /// content is refused.
    pub fn add(&mut self, report: Report) -> Result<bool, ClusterError> {
        match self.reports.get(&report.id) {
            Some(existing) if *existing == report => Ok(false),
            Some(_) => Err(ClusterError::ConflictingReport(report.id)),
            None => {
                self.reports.insert(report.id.clone(), report);
                Ok(true)
            }
        }
    }

    pub fn reports(&self) -> impl Iterator<Item = &Report> {
        self.reports.values()
    }

    pub fn len(&self) -> usize {
        self.reports.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reports.is_empty()
    }

    /// Follow copies to what they trace to: `Ok(event)` for an original,
    /// `Err(true)` for a synthetic re-import or consumed delivery, `Err(false)`
    /// for an unknown or missing ancestor or a cycle.
    fn trace(&self, start: &str) -> Result<String, bool> {
        let mut seen = BTreeSet::new();
        let mut current = start.to_string();
        loop {
            if !seen.insert(current.clone()) {
                return Err(false);
            }
            match self.reports.get(&current).map(|r| &r.origin) {
                Some(ReportOrigin::Original { event }) => return Ok(event.clone()),
                Some(ReportOrigin::Copy { of }) => current = of.clone(),
                Some(ReportOrigin::SyntheticReimport { .. })
                | Some(ReportOrigin::ConsumedDelivery { .. }) => return Err(true),
                Some(ReportOrigin::Unknown) | None => return Err(false),
            }
        }
    }

    pub fn summarize(&self) -> ClusterSummary {
        let mut s = ClusterSummary {
            originating_events: BTreeSet::new(),
            derivative_copies: BTreeMap::new(),
            consumed_deliveries: BTreeSet::new(),
            synthetic_reimports: 0,
            unknown_ancestry: BTreeSet::new(),
        };
        for r in self.reports.values() {
            match &r.origin {
                ReportOrigin::Original { event } => {
                    s.originating_events.insert(event.clone());
                }
                ReportOrigin::Copy { .. } => match self.trace(&r.id) {
                    Ok(event) => *s.derivative_copies.entry(event).or_default() += 1,
                    Err(true) => s.synthetic_reimports += 1,
                    Err(false) => {
                        s.unknown_ancestry.insert(r.id.clone());
                    }
                },
                ReportOrigin::ConsumedDelivery { delivery } => {
                    s.consumed_deliveries.insert(delivery.clone());
                }
                ReportOrigin::SyntheticReimport { .. } => s.synthetic_reimports += 1,
                ReportOrigin::Unknown => {
                    s.unknown_ancestry.insert(r.id.clone());
                }
            }
        }
        s
    }

    /// Whether the cluster holds at least `n` independent confirmations.
    pub fn confirms(&self, n: usize) -> bool {
        self.summarize().independent_confirmations() >= n
    }
}
