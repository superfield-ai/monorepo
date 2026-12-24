//! Dynamic lanes, pending batches, bounded pre-admission splitting, and global barriers.
//!
//! Chapter 6 of `docs/technical/agentic-development/06-integration-and-admission.md`.
//! Everything here is pure: it decides an order to check and records why. It never moves
//! trunk. Promotion stays a compare-and-swap ([`TrunkRef::promote`]) the caller performs only
//! with a batch that passed on a fresh, complete run. There is no scheduled backstop.
//!
//! Lanes are not stored. A lane is a view of the live graph ([`LiveGraph::streams`]), and
//! whether two changes may validate at once is [`LiveGraph::concurrent`].

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

pub use crate::batches::{Interference, InterferenceEdge};

/// What a pending change is known to touch. `known == false` is an unplaceable change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Footprint {
    pub known: bool,
    /// Symbols or interfaces the change writes.
    pub writes: BTreeSet<String>,
    /// Symbols or interfaces the change reads.
    pub reads: BTreeSet<String>,
    /// Stable shared resource identities (a database, a browser pool).
    pub resources: BTreeSet<String>,
    /// Repository paths changed, used for global barrier detection.
    pub paths: BTreeSet<String>,
}

/// One pending change. Position in the input slice is arrival order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingChange {
    pub id: String,
    /// Mandatory plan prerequisites.
    pub depends_on: BTreeSet<String>,
    pub footprint: Footprint,
}

/// Why a path forces full-set validation, if it does.
pub fn global_barrier_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        name,
        "Cargo.lock"
            | "bun.lock"
            | "bun.lockb"
            | "package-lock.json"
            | "rust-toolchain"
            | "rust-toolchain.toml"
    ) || path == "Cargo.toml"
        || path == "package.json"
        || path.starts_with("ci/")
        || path.starts_with("scripts/ci-")
        || path.starts_with(".github/workflows/")
}

/// Derive every edge between pending changes, each with the reason it exists.
/// Earlier arrival is `left`, except a plan dependency where the prerequisite is `left`.
pub fn derive_edges(changes: &[PendingChange]) -> Vec<InterferenceEdge> {
    let mut edges = Vec::new();
    for (i, a) in changes.iter().enumerate() {
        for b in &changes[i + 1..] {
            let mut push = |l: &str, r: &str, reason: Interference| {
                edges.push(InterferenceEdge {
                    left: l.into(),
                    right: r.into(),
                    reason,
                })
            };
            if b.depends_on.contains(&a.id) {
                push(&a.id, &b.id, Interference::Dependency);
            }
            if a.depends_on.contains(&b.id) {
                push(&b.id, &a.id, Interference::Dependency);
            }
            // A barrier orders all affected work, in arrival order.
            let barrier = [a, b]
                .iter()
                .find_map(|c| c.footprint.paths.iter().find(|p| global_barrier_path(p)));
            if let Some(path) = barrier {
                push(
                    &a.id,
                    &b.id,
                    Interference::GlobalBarrier { path: path.clone() },
                );
                continue;
            }
            // Unknown effects widen conservatively.
            if !a.footprint.known || !b.footprint.known {
                push(&a.id, &b.id, Interference::UnknownFootprint);
                continue;
            }
            // A write that can invalidate the other's assumptions; shared reads do not count.
            let shared: BTreeSet<&String> = a
                .footprint
                .writes
                .iter()
                .filter(|s| b.footprint.writes.contains(*s) || b.footprint.reads.contains(*s))
                .chain(
                    b.footprint
                        .writes
                        .iter()
                        .filter(|s| a.footprint.reads.contains(*s)),
                )
                .collect();
            if let Some(sym) = shared.iter().next() {
                push(
                    &a.id,
                    &b.id,
                    Interference::SharedInterface {
                        path: (*sym).clone(),
                    },
                );
            }
            if let Some(r) = a
                .footprint
                .resources
                .intersection(&b.footprint.resources)
                .next()
            {
                push(
                    &a.id,
                    &b.id,
                    Interference::SharedResource {
                        resource: r.clone(),
                    },
                );
            }
        }
    }
    edges
}

/// The graph is versioned. Candidate identities never change under a revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveGraph {
    pub version: u64,
    pub changes: Vec<PendingChange>,
    pub edges: Vec<InterferenceEdge>,
}

impl LiveGraph {
    pub fn derive(version: u64, changes: Vec<PendingChange>) -> Self {
        let edges = derive_edges(&changes);
        LiveGraph {
            version,
            changes,
            edges,
        }
    }

    /// Re-derive after a change arrives, expands its effects, or lands. Bumps the version.
    pub fn revise(&self, changes: Vec<PendingChange>) -> Self {
        Self::derive(self.version + 1, changes)
    }

    fn adjacent(&self, a: &str, b: &str) -> bool {
        self.edges
            .iter()
            .any(|e| (e.left == a && e.right == b) || (e.left == b && e.right == a))
    }

    /// `x` must follow `y` through plan dependencies, transitively.
    fn depends_transitively(&self, x: &str, y: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut stack = vec![x.to_string()];
        while let Some(n) = stack.pop() {
            for e in &self.edges {
                if e.reason == Interference::Dependency && e.right == n {
                    if e.left == y {
                        return true;
                    }
                    if seen.insert(e.left.clone()) {
                        stack.push(e.left.clone());
                    }
                }
            }
        }
        false
    }

    /// May the two changes validate at once? Interference is not transitive: in a chain
    /// A-B-C, A and C stay concurrent. Plan dependencies are.
    pub fn concurrent(&self, a: &str, b: &str) -> bool {
        a != b
            && !self.adjacent(a, b)
            && !self.depends_transitively(a, b)
            && !self.depends_transitively(b, a)
    }

    /// Direct predecessors: what a change's candidate must be composed on top of.
    pub fn premises(&self, id: &str) -> BTreeSet<String> {
        self.edges
            .iter()
            .filter(|e| e.right == id)
            .map(|e| e.left.clone())
            .collect()
    }

    /// Lane view, for telemetry only: connected components of the graph. A shared interface
    /// change joins the streams it spans. Not a scheduling authority.
    pub fn streams(&self) -> Vec<BTreeSet<String>> {
        let mut parent: BTreeMap<String, String> = self
            .changes
            .iter()
            .map(|c| (c.id.clone(), c.id.clone()))
            .collect();
        fn find(p: &mut BTreeMap<String, String>, x: &str) -> String {
            let mut r = x.to_string();
            while p[&r] != r {
                r = p[&r].clone();
            }
            r
        }
        for e in &self.edges {
            let (a, b) = (find(&mut parent, &e.left), find(&mut parent, &e.right));
            if a != b {
                parent.insert(b, a);
            }
        }
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for c in &self.changes {
            let r = find(&mut parent, &c.id);
            out.entry(r).or_default().insert(c.id.clone());
        }
        out.into_values().collect()
    }

    /// Changes that can start now: every premise has landed (is absent from the graph).
    pub fn ready(&self) -> Vec<String> {
        self.changes
            .iter()
            .filter(|c| {
                !self
                    .edges
                    .iter()
                    .any(|e| e.right == c.id && e.reason == Interference::Dependency)
            })
            .map(|c| c.id.clone())
            .collect()
    }

    /// Everything that comes after `id` (direct and transitive, through any edge) and so
    /// has its evidence invalidated when `id` changes or fails.
    pub fn descendants(&self, id: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut stack = vec![id.to_string()];
        while let Some(n) = stack.pop() {
            for e in self.edges.iter().filter(|e| e.left == n) {
                if out.insert(e.right.clone()) {
                    stack.push(e.right.clone());
                }
            }
        }
        out
    }

    /// Remove a conservative edge once complete supported analysis shows it unnecessary.
    /// Mandatory edges (plan dependency, global barrier) can never be dropped.
    pub fn drop_unnecessary_edge(
        &self,
        left: &str,
        right: &str,
        complete_supported_analysis: bool,
    ) -> Result<LiveGraph, String> {
        if !complete_supported_analysis {
            return Err("an edge is narrowed only after complete, supported analysis".into());
        }
        let mut next = self.clone();
        let before = next.edges.len();
        let mut mandatory = false;
        next.edges.retain(|e| {
            let hit = e.left == left && e.right == right;
            if hit
                && matches!(
                    e.reason,
                    Interference::Dependency | Interference::GlobalBarrier { .. }
                )
            {
                mandatory = true;
                return true;
            }
            !hit
        });
        if mandatory {
            return Err(format!(
                "edge {left}->{right} is mandatory and cannot be dropped"
            ));
        }
        if next.edges.len() == before {
            return Err(format!("no edge {left}->{right}"));
        }
        next.version += 1;
        Ok(next)
    }
}

/// A candidate running under an immutable identity and the premises it was composed on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlight {
    pub change: String,
    pub candidate: String,
    pub graph_version: u64,
    pub premises: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InFlightFate {
    /// Recorded premises still hold: the result stays valid.
    Keep,
    /// Premises moved: finish as obsolete and prepare a new candidate. Never relabel.
    Obsolete,
}

pub fn revalidate_in_flight(graph: &LiveGraph, run: &InFlight) -> InFlightFate {
    if graph.changes.iter().any(|c| c.id == run.change)
        && graph.premises(&run.change) == run.premises
    {
        InFlightFate::Keep
    } else {
        InFlightFate::Obsolete
    }
}

/// The trunk ref. Promotion is a compare-and-swap, so a lost race recomposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrunkRef {
    pub head: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostCas {
    pub expected: String,
    pub actual: String,
}

impl TrunkRef {
    pub fn promote(&mut self, expected: &str, new_head: &str) -> Result<(), LostCas> {
        if self.head != expected {
            return Err(LostCas {
                expected: expected.into(),
                actual: self.head.clone(),
            });
        }
        self.head = new_head.into();
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
    /// A mixed or unknown outcome. Never clearance.
    Unresolved,
}

/// How a member that joins a passing prefix and fails is classified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    /// Passes alone and fails with the admitted prefix: an interaction, not a broken change.
    Interaction { member: String, with: Vec<String> },
    /// Fails on its own against trunk.
    Individual { member: String },
    /// Left undiagnosed when the budget ran out or the outcome was unresolved.
    Undiagnosed { members: Vec<String> },
}

/// What splitting a failed pending batch decided. Trunk is untouched by splitting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitOutcome {
    pub batch: Vec<String>,
    /// Maximal dependency-valid prefix that passed a fresh run, safe to admit in this order.
    pub admit: Vec<String>,
    /// Parked with evidence; not marked individually defective unless `faults` says so.
    pub parked: Vec<String>,
    pub faults: Vec<Fault>,
    /// Fresh runs spent. Each subset is run again; no larger-batch pass is reused.
    pub runs: u32,
    pub budget_exhausted: bool,
}

// Plan: ctl-failed-batch-split-wired (docs/prototypes/forge-prototype-plan.md §4.5 "Gap: splitting", §5 ctl)
// Intent: a hosted queue splits a failed batch itself, within a per-project budget.
// Approach: `forge_workflow::hosted_queue::split_failed` calls this for a red candidate, each subset as a fresh flowd
//           run. `forgectl queue-split` starts it, with the composer that made the candidate. The budget is the
//           project's `queue_split_budget`, or the caller names it.
// Status: implemented, compile only, untested.
/// Split a failed batch before admission. `members` are in dependency-valid order.
/// `run` validates `trunk + subset` privately and must be a fresh, complete run.
/// At most `budget` runs are spent. A prefix is used, so dependencies stay with dependents.
pub fn split_failed_batch<F>(members: &[String], budget: u32, mut run: F) -> SplitOutcome
where
    F: FnMut(&[String]) -> Verdict,
{
    let mut runs = 0u32;
    let mut exhausted = false;
    let mut try_run =
        |subset: &[String], runs: &mut u32, exhausted: &mut bool| -> Option<Verdict> {
            if *runs >= budget {
                *exhausted = true;
                return None;
            }
            *runs += 1;
            Some(run(subset))
        };
    // Largest passing prefix by bisection over the known-failing whole.
    let (mut lo, mut hi) = (0usize, members.len()); // prefix lo passes (empty trivially), hi fails
    let mut unresolved = false;
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        match try_run(&members[..mid], &mut runs, &mut exhausted) {
            Some(Verdict::Pass) => lo = mid,
            Some(Verdict::Fail) => hi = mid,
            Some(Verdict::Unresolved) => {
                unresolved = true;
                break;
            }
            None => break,
        }
    }
    let decided = !exhausted && !unresolved && hi - lo == 1;
    let admit: Vec<String> = members[..lo].to_vec();
    let mut faults = Vec::new();
    let parked: Vec<String> = members[lo..].to_vec();
    if decided {
        let culprit = members[lo].clone();
        if lo == 0 {
            faults.push(Fault::Individual { member: culprit });
        } else {
            // Does the culprit fail on its own against trunk?
            match try_run(std::slice::from_ref(&culprit), &mut runs, &mut exhausted) {
                Some(Verdict::Pass) => faults.push(Fault::Interaction {
                    member: culprit,
                    with: admit.clone(),
                }),
                Some(Verdict::Fail) => faults.push(Fault::Individual { member: culprit }),
                _ => faults.push(Fault::Undiagnosed {
                    members: vec![culprit],
                }),
            }
        }
        if members.len() > lo + 1 {
            faults.push(Fault::Undiagnosed {
                members: members[lo + 1..].to_vec(),
            });
        }
    } else {
        faults.push(Fault::Undiagnosed {
            members: parked.clone(),
        });
    }
    SplitOutcome {
        batch: members.to_vec(),
        admit,
        parked,
        faults,
        runs,
        budget_exhausted: exhausted,
    }
}

/// Durable record of one admission: graph version, why each edge exists, order, and what
/// failed batches were isolated before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionRecord {
    pub expected_trunk: String,
    pub new_trunk: String,
    pub graph_version: u64,
    /// Members in admission order.
    pub order: Vec<String>,
    /// Edges among the members and their provenance.
    pub edges: Vec<InterferenceEdge>,
    pub isolated_failures: Vec<SplitOutcome>,
}

/// Promote `split.admit` (already freshly validated as `new_trunk`) by CAS and record it.
/// A split with nothing to admit changes nothing and returns `None`.
pub fn admit_split(
    trunk: &mut TrunkRef,
    graph: &LiveGraph,
    split: SplitOutcome,
    new_trunk: &str,
) -> Result<Option<AdmissionRecord>, LostCas> {
    if split.admit.is_empty() {
        return Ok(None);
    }
    let expected = trunk.head.clone();
    trunk.promote(&expected, new_trunk)?;
    let members: BTreeSet<&String> = split.admit.iter().collect();
    let edges = graph
        .edges
        .iter()
        .filter(|e| members.contains(&e.left) && members.contains(&e.right))
        .cloned()
        .collect();
    Ok(Some(AdmissionRecord {
        expected_trunk: expected,
        new_trunk: new_trunk.into(),
        graph_version: graph.version,
        order: split.admit.clone(),
        edges,
        isolated_failures: vec![split],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(writes: &[&str], reads: &[&str]) -> Footprint {
        Footprint {
            known: true,
            writes: writes.iter().map(|s| s.to_string()).collect(),
            reads: reads.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }
    fn ch(id: &str, f: Footprint) -> PendingChange {
        PendingChange {
            id: id.into(),
            depends_on: BTreeSet::new(),
            footprint: f,
        }
    }
    fn with_path(mut c: PendingChange, p: &str) -> PendingChange {
        c.footprint.paths.insert(p.into());
        c
    }
    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn two_independent_changes_in_one_crate_validate_concurrently() {
        let a = with_path(ch("A", fp(&["krate::f"], &[])), "crates/k/src/lib.rs");
        let b = with_path(ch("B", fp(&["krate::g"], &[])), "crates/k/src/lib.rs");
        let g = LiveGraph::derive(1, vec![a, b]);
        assert!(g.edges.is_empty());
        assert!(g.concurrent("A", "B"));
        assert_eq!(g.streams().len(), 2);
    }

    #[test]
    fn shared_interface_change_joins_streams_and_removing_the_edge_restores_them() {
        let a = ch("A", fp(&["k::f"], &["k::iface"]));
        let b = ch("B", fp(&["k::g"], &["k::iface"]));
        let c = ch("C", fp(&["k::iface"], &[]));
        let g = LiveGraph::derive(1, vec![a.clone(), b.clone(), c.clone()]);
        assert_eq!(g.streams().len(), 1, "C joins A and B");
        assert!(
            g.concurrent("A", "B"),
            "A and B stay independent of each other"
        );
        assert!(!g.concurrent("A", "C") && !g.concurrent("B", "C"));
        assert!(g.edges.iter().all(
            |e| matches!(&e.reason, Interference::SharedInterface { path } if path == "k::iface")
        ));
        // Conservative edge removed after complete analysis: concurrency returns.
        let g2 = g.drop_unnecessary_edge("A", "C", true).unwrap();
        assert_eq!(g2.version, 2);
        assert!(g2.concurrent("A", "C"));
        assert!(g.drop_unnecessary_edge("B", "C", false).is_err());
    }

    #[test]
    fn interference_chain_does_not_serialize_a_and_c() {
        let a = ch("A", fp(&["x"], &[]));
        let b = ch("B", fp(&["y"], &["x", "z"]));
        let c = ch("C", fp(&["z"], &[]));
        let g = LiveGraph::derive(1, vec![a, b, c]);
        assert!(!g.concurrent("A", "B") && !g.concurrent("B", "C"));
        assert!(g.concurrent("A", "C"));
    }

    #[test]
    fn plan_dependency_is_transitive_and_mandatory() {
        let a = ch("A", fp(&["a"], &[]));
        let mut b = ch("B", fp(&["b"], &[]));
        b.depends_on.insert("A".into());
        let mut c = ch("C", fp(&["c"], &[]));
        c.depends_on.insert("B".into());
        let g = LiveGraph::derive(1, vec![a, b, c]);
        assert!(!g.concurrent("A", "C"));
        assert_eq!(g.ready(), ids(&["A"]));
        assert!(g.drop_unnecessary_edge("A", "B", true).is_err());
    }

    #[test]
    fn unknown_footprint_widens_conservatively() {
        let a = ch("A", fp(&["a"], &[]));
        let u = ch("U", Footprint::default());
        let g = LiveGraph::derive(1, vec![a, u]);
        assert_eq!(g.edges[0].reason, Interference::UnknownFootprint);
    }

    #[test]
    fn lockfile_toolchain_selector_and_ci_policy_are_global_barriers() {
        for p in [
            "Cargo.lock",
            "ctl/Cargo.lock",
            "rust-toolchain.toml",
            "ci/select-packages.sh",
            "ci/Dockerfile",
            "scripts/ci-gates.sh",
            ".github/workflows/ci.yml",
            "bun.lock",
        ] {
            assert!(global_barrier_path(p), "{p}");
        }
        assert!(!global_barrier_path("crates/k/src/lib.rs"));
        let a = ch("A", fp(&["a"], &[]));
        let bar = with_path(ch("L", fp(&["l"], &[])), "Cargo.lock");
        let z = ch("Z", fp(&["z"], &[]));
        let g = LiveGraph::derive(1, vec![a, bar, z]);
        assert!(!g.concurrent("A", "L") && !g.concurrent("L", "Z"));
        assert!(g
            .edges
            .iter()
            .any(|e| matches!(e.reason, Interference::GlobalBarrier { .. })));
        // Descendants of the barrier (arrived later) are invalidated.
        assert!(g.descendants("L").contains("Z"));
        assert!(g.drop_unnecessary_edge("L", "Z", true).is_err());
    }

    #[test]
    fn in_flight_candidate_is_obsolete_when_premises_change() {
        let a = ch("A", fp(&["a"], &[]));
        let b = ch("B", fp(&["b"], &[]));
        let g1 = LiveGraph::derive(1, vec![a.clone(), b.clone()]);
        let run = InFlight {
            change: "B".into(),
            candidate: "cand-1".into(),
            graph_version: 1,
            premises: g1.premises("B"),
        };
        assert_eq!(revalidate_in_flight(&g1, &run), InFlightFate::Keep);
        let b2 = ch("B", fp(&["b", "a"], &[]));
        let g2 = g1.revise(vec![a, b2]);
        assert_eq!(revalidate_in_flight(&g2, &run), InFlightFate::Obsolete);
        assert_eq!(run.graph_version, 1, "the run keeps its identity");
    }

    #[test]
    fn failed_three_member_batch_leaves_trunk_unchanged_until_passing_subset_admitted() {
        let members = ids(&["A", "B", "C"]);
        let mut trunk = TrunkRef { head: "T".into() };
        let mut seen_heads = Vec::new();
        let head_probe = trunk.head.clone();
        let split = split_failed_batch(&members, 8, |s| {
            seen_heads.push(head_probe.clone());
            if s.iter().any(|m| m == "C") {
                Verdict::Fail
            } else {
                Verdict::Pass
            }
        });
        assert!(seen_heads.iter().all(|h| h == "T"));
        assert_eq!(trunk.head, "T", "splitting never moves trunk");
        assert_eq!(split.admit, ids(&["A", "B"]));
        assert_eq!(split.parked, ids(&["C"]));
        assert_eq!(split.faults, vec![Fault::Individual { member: "C".into() }]);
        let g = LiveGraph::derive(3, vec![ch("A", fp(&["a"], &[])), ch("B", fp(&["b"], &[]))]);
        let rec = admit_split(&mut trunk, &g, split, "T+AB").unwrap().unwrap();
        assert_eq!(trunk.head, "T+AB");
        assert_eq!(rec.order, ids(&["A", "B"]));
        assert_eq!(rec.graph_version, 3);
        assert_eq!(rec.isolated_failures[0].parked, ids(&["C"]));
    }

    #[test]
    fn ab_interaction_failure_is_not_blamed_on_one_member() {
        // A and B pass alone, fail together.
        let members = ids(&["A", "B"]);
        let split = split_failed_batch(&members, 8, |s| {
            if s.len() == 2 {
                Verdict::Fail
            } else {
                Verdict::Pass
            }
        });
        assert_eq!(split.admit, ids(&["A"]));
        assert_eq!(
            split.faults,
            vec![Fault::Interaction {
                member: "B".into(),
                with: ids(&["A"])
            }]
        );
    }

    #[test]
    fn broken_first_member_admits_nothing_and_trunk_is_unchanged() {
        let members = ids(&["A", "B"]);
        let mut trunk = TrunkRef { head: "T".into() };
        let split = split_failed_batch(&members, 8, |s| {
            if s.iter().any(|m| m == "A") {
                Verdict::Fail
            } else {
                Verdict::Pass
            }
        });
        assert!(split.admit.is_empty());
        let g = LiveGraph::derive(1, vec![]);
        assert_eq!(admit_split(&mut trunk, &g, split, "X").unwrap(), None);
        assert_eq!(trunk.head, "T");
    }

    #[test]
    fn exhausted_budget_parks_the_unresolved_subset() {
        let members = ids(&["A", "B", "C", "D"]);
        let split = split_failed_batch(&members, 1, |_| Verdict::Pass);
        assert!(split.budget_exhausted);
        assert!(split.runs <= 1);
        assert!(split.admit.len() <= 2);
        assert!(matches!(
            split.faults.last(),
            Some(Fault::Undiagnosed { .. })
        ));
        assert!(split.parked.iter().all(|p| !split.admit.contains(p)));
    }

    #[test]
    fn unresolved_outcome_is_never_clearance() {
        let members = ids(&["A", "B", "C"]);
        let split = split_failed_batch(&members, 8, |_| Verdict::Unresolved);
        assert!(split.admit.is_empty());
        assert_eq!(split.parked, members);
    }

    #[test]
    fn lost_cas_refuses_and_leaves_trunk() {
        let mut trunk = TrunkRef { head: "T2".into() };
        let err = trunk.promote("T", "X").unwrap_err();
        assert_eq!(err.actual, "T2");
        assert_eq!(trunk.head, "T2");
    }

    #[test]
    fn failure_in_one_lane_does_not_hold_an_unrelated_lane() {
        let g = LiveGraph::derive(
            1,
            vec![
                ch("A", fp(&["a"], &[])),
                ch("B", fp(&["b"], &["a"])),
                ch("Z", fp(&["z"], &[])),
            ],
        );
        let held = g.descendants("A");
        assert!(held.contains("B") && !held.contains("Z"));
    }

    #[test]
    fn defeat_naive_component_serialization_is_not_the_scheduler() {
        // Defeat run: if concurrency were derived from streams() the chain would serialize.
        let g = LiveGraph::derive(
            1,
            vec![
                ch("A", fp(&["x"], &[])),
                ch("B", fp(&["y"], &["x", "z"])),
                ch("C", fp(&["z"], &[])),
            ],
        );
        assert_eq!(g.streams().len(), 1);
        assert!(g.concurrent("A", "C"));
    }
}
