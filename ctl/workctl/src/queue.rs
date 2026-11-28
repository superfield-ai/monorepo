//! The dev queue: what to work on next, in order.
//!
//! Owner decision, 12 November 2026 (`ctl/docs/decisions.md`): "forgectl
//! should not decide the next task. workctl should decide the next task based
//! on its algorithm. forgectl needs to provide different ranks and scores,
//! which workctl can use to calculate a dev queue." forgectl reports the
//! numbers (`forge_core::scores`, `forgectl scores --json`); this module
//! builds the queue from them.
//!
//! 1. Filter: dependencies closed (`deps_closed`: feature dependencies,
//!    external dependencies, barriers and group gates), not done, not merged
//!    with checklist items still open (listed as left out), and not
//!    held by a live claim of anyone but the caller. A feature forgectl's
//!    spin guard flags (handed out three times running with no branch
//!    movement) is left out too, off the same select history every forgectl
//!    selector reads.
//! 2. Order: bumped first, then `priority_rank` ascending (lower is first),
//!    then `downstream_value` descending (the work that unblocks the most
//!    cumulative priority and risk), then id.
//!
//! A feature marked host-run (`HOST_RUN_SURFACE` in `test_surfaces`) is left
//! out with that reason: the sandboxed agent cannot run its test plan.
//!
//! workctl then applies its own policy to the queue: `candidate_admitted`
//! (holds, retries, parking), the merge-ready filter of the loop, and the
//! file-overlap policy (`beside_running_refusal`). `workctl queue --json`
//! prints the queue itself; it runs no loop, no agent and no flowd, and it
//! writes nothing.

use std::cmp::Ordering;
use std::collections::HashMap;

use forge_core::barrier::Gates;
use forge_core::{Feature, FeatureScore, FeatureStatus, SelectRecord};
use serde::Serialize;

/// The order note `workctl queue --json` prints, naming the comparator.
pub const QUEUE_ORDER: &str =
    "bump, then priority_rank ascending, then downstream_value descending, then id";

/// The `test_surfaces` value that marks a feature host-run: its test plan
/// needs Docker, flowd or the network, so the sandboxed agent cannot verify
/// it. Set it with `forgectl set-test-surfaces <id> host-run ...`.
pub const HOST_RUN_SURFACE: &str = "host-run";

/// Whether a feature is marked host-run.
pub fn is_host_run(f: &Feature) -> bool {
    f.test_surfaces.iter().any(|s| s == HOST_RUN_SURFACE)
}

/// One feature in the dev queue, with the numbers that put it there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueEntry {
    pub id: String,
    pub status: String,
    pub bumped: bool,
    pub priority_rank: i64,
    pub priority_weight: u64,
    pub risk: u8,
    pub downstream_value: u64,
    pub dependents_transitive_open: Vec<String>,
    pub claimed_by: Option<String>,
}

impl QueueEntry {
    fn from_score(s: FeatureScore) -> Self {
        QueueEntry {
            id: s.id,
            status: s.status,
            bumped: s.bumped,
            priority_rank: s.priority_rank,
            priority_weight: s.priority_weight,
            risk: s.risk,
            downstream_value: s.downstream_value,
            dependents_transitive_open: s.dependents_transitive_open,
            claimed_by: s.claimed_by,
        }
    }
}

/// A feature whose dependencies are closed that the queue still left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeftOut {
    pub id: String,
    pub reason: String,
}

/// The dev queue for one caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Queue {
    pub caller: Option<String>,
    pub order: &'static str,
    pub queue: Vec<QueueEntry>,
    pub left_out: Vec<LeftOut>,
}

impl Queue {
    /// The queued ids, in queue order.
    pub fn ids(&self) -> Vec<String> {
        self.queue.iter().map(|e| e.id.clone()).collect()
    }
}

/// The queue comparator: bump, then rank ascending, then downstream value
/// descending, then id. Total, so a sort over it is deterministic.
pub fn cmp_queue(a: &QueueEntry, b: &QueueEntry) -> Ordering {
    b.bumped
        .cmp(&a.bumped)
        .then_with(|| a.priority_rank.cmp(&b.priority_rank))
        .then_with(|| b.downstream_value.cmp(&a.downstream_value))
        .then_with(|| a.id.cmp(&b.id))
}

/// Build the dev queue over a plan. Reads only; writes nothing.
pub fn build(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
) -> Queue {
    let mut queue = Vec::new();
    let mut left_out = Vec::new();
    for s in forge_core::scores(features, gates, now) {
        if !s.deps_closed {
            continue;
        }
        if features
            .get(&s.id)
            .is_some_and(|f| f.status == FeatureStatus::MergedPendingCriteria)
        {
            left_out.push(LeftOut {
                id: s.id,
                reason: "merged with checklist items open: tick them to complete it \
                         (`forgectl show-checklist <id>`)"
                    .to_string(),
            });
            continue;
        }
        if features.get(&s.id).is_some_and(is_host_run) {
            left_out.push(LeftOut {
                id: s.id,
                reason: format!(
                    "host-run: its test plan needs Docker, flowd or the network, which the \
                     sandboxed agent lacks (`{HOST_RUN_SURFACE}` in test_surfaces); run it on the host"
                ),
            });
            continue;
        }
        let foreign = s.claim_active && s.claimed_by.as_deref() != caller;
        if foreign {
            left_out.push(LeftOut {
                reason: format!("claimed by {}", s.claimed_by.clone().unwrap_or_default()),
                id: s.id,
            });
        } else if forge_core::is_spinning(history, &s.id) {
            left_out.push(LeftOut {
                id: s.id,
                reason: "selected repeatedly with no branch movement (spin guard)".to_string(),
            });
        } else {
            queue.push(QueueEntry::from_score(s));
        }
    }
    queue.sort_by(cmp_queue);
    Queue {
        caller: caller.map(str::to_string),
        order: QUEUE_ORDER,
        queue,
        left_out,
    }
}

/// A wave of up to `max_speculative + 1` features off the queue, in queue
/// order: every bumped feature, or else the head, then the next ones. Each
/// pick carries forgectl's touchpoint report (`forge_core::wave_report`),
/// which workctl's file policy reads; forgectl refuses nothing on it.
pub fn wave(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    history: &[SelectRecord],
    caller: Option<&str>,
    now: u64,
    max_speculative: usize,
) -> forge_core::SelectedBatch {
    let q = build(features, gates, history, caller, now);
    let bumped = q.queue.iter().take_while(|e| e.bumped).count();
    let ids = q.ids();
    let mut picks: Vec<String> = ids[..bumped.max(1).min(ids.len())].to_vec();
    for id in ids {
        if picks.len() > max_speculative {
            break;
        }
        if !picks.contains(&id) {
            picks.push(id);
        }
    }
    let reports = forge_core::wave_report(features, caller, now, &picks);
    forge_core::SelectedBatch { picks, reports }
}

/// `workctl queue`: print the dev queue. Read-only; starts no loop, agent or
/// flowd.
pub fn print(q: &Queue, json: bool) {
    if json {
        println!("{}", serde_json::to_string_pretty(q).unwrap_or_default());
        return;
    }
    if q.queue.is_empty() {
        println!(
            "The dev queue is empty: nothing has its dependencies closed and is free to take."
        );
    } else {
        println!("DEV QUEUE ({})", q.order);
        for (i, e) in q.queue.iter().enumerate() {
            println!(
                "  {:>3}. {}{}  rank={} value={} unblocks={}",
                i + 1,
                if e.bumped { "[bumped] " } else { "" },
                e.id,
                e.priority_rank,
                e.downstream_value,
                e.dependents_transitive_open.len()
            );
        }
    }
    for l in &q.left_out {
        println!("  LEFT OUT {}: {}", l.id, l.reason);
    }
}
