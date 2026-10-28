//! Full-path efficiency measurement record seam. Proposal only: no benchmark, clock or sampler is added,
//! and the existing `fastenv bench` (`bench.rs`) is unchanged.
use std::num::NonZeroU64;

// Plan: runtime-efficiency-bench
// Intent: reproducible launch, prepare-to-ready and queue-to-first-useful-work measurements with
//         independent clocks, warm/cold/concurrent conditions, and failed or censored attempts kept in the
//         denominator.
// Approach: one record per attempt; a phase without an independent observation is `None`, never zero.
//           Energy stays unproven until a documented power method exists.
// Status: record shape only; nothing produces or publishes these records, and no number is claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    Warm,
    Cold,
    Concurrent { workers: NonZeroU64 },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    Succeeded,
    Failed { reason: String },
    Censored { reason: String },
}
#[derive(Debug, Clone)]
pub struct AttemptRecord {
    pub run: u32,
    pub condition: Condition,
    pub launch_us: Option<u64>,
    pub prepare_to_ready_us: Option<u64>,
    pub queue_to_first_useful_work_us: Option<u64>,
    pub telemetry_dropped: bool,
    pub outcome: AttemptOutcome,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnergyClaim {
    Unproven,
}
