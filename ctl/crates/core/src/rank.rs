//! The one comparator every forgectl selector lists eligible work with.
//!
//! **forgectl reports scores and lists in plan-data order; workctl builds the
//! dev queue.** Owner decision, 12 November 2026 (`ctl/docs/decisions.md`):
//! "forgectl should not decide the next task. workctl should decide the next
//! task based on its algorithm. forgectl needs to provide different ranks and
//! scores, which workctl can use to calculate a dev queue." So the order here
//! is a listing of the plan's own marks, not a recommendation. The numbers a
//! dev queue is built from are `forgectl scores` ([`crate::scores`]), and the
//! queue itself is `workctl queue` (`workctl/src/queue.rs`).
//!
//! Eligibility is decided elsewhere (`dag::selectable`: dependencies, group
//! gates, spin, foreign live claims) and nothing here can widen it. What this
//! module decides is the listing order *among* the features that passed, and
//! it reads exactly three inputs, in this precedence:
//!
//! 1. `bumped` — `bump-now` work first, the owner's explicit do-now mark.
//! 2. `priority_rank` — the explicit per-feature rank, lower first, default 0.
//! 3. `id` — the stable tie-break, so two runs over the same `HashMap` agree.
//!
//! Nothing forgectl derives enters the order: no group position, no `risk`,
//! no dependents. The legacy plan score (leaf-group position times ten plus
//! risk) left the comparator with `workctl-dev-queue-from-forgectl-scores`;
//! the group-to-rank migration preview keeps a private copy of it, because it
//! previews the legacy selector by definition (`crate::migrate`).

use std::cmp::Ordering;

/// What forgectl's pick commands say about their own order. Their `--json`
/// output carries it under `order`, so a consumer reading forgectl's head as
/// a pick is told where the pick lives.
pub const ORDER_NOTE: &str = "listing, not a recommendation; the dev queue is workctl queue";

/// Every input the comparator reads for one eligible candidate, in the
/// order it reads them. `select-batch --explain` prints one of these per
/// candidate, so what the selector weighed is on the page rather than
/// inferred from the result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderingKey {
    pub id: String,
    pub bumped: bool,
    pub priority_rank: i64,
}

impl OrderingKey {
    /// Bump first, then rank ascending, then id ascending. Total, so a sort
    /// over it is deterministic.
    pub fn cmp_order(&self, other: &Self) -> Ordering {
        other
            .bumped
            .cmp(&self.bumped)
            .then_with(|| self.priority_rank.cmp(&other.priority_rank))
            .then_with(|| self.id.cmp(&other.id))
    }

    /// The inputs, one line, for `--explain`.
    pub fn explain(&self) -> String {
        format!(
            "{}: bump={} rank={} tie-break=id",
            self.id,
            if self.bumped { "now" } else { "none" },
            self.priority_rank,
        )
    }
}

/// Sort keys into listing order. The sort is stable and the comparator is
/// total, so the input order never leaks into the result.
pub fn sort_keys(keys: &mut [OrderingKey]) {
    keys.sort_by(OrderingKey::cmp_order);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str, bumped: bool, rank: i64) -> OrderingKey {
        OrderingKey {
            id: id.to_string(),
            bumped,
            priority_rank: rank,
        }
    }

    fn ids(keys: &[OrderingKey]) -> Vec<&str> {
        keys.iter().map(|k| k.id.as_str()).collect()
    }

    #[test]
    fn lower_rank_sorts_first() {
        let mut keys = vec![key("b", false, 5), key("a", false, -3)];
        sort_keys(&mut keys);
        assert_eq!(ids(&keys), ["a", "b"]);
    }

    #[test]
    fn a_bump_outranks_any_rank() {
        let mut keys = vec![
            key("ranked", false, i64::MIN),
            key("bumped", true, i64::MAX),
        ];
        sort_keys(&mut keys);
        assert_eq!(ids(&keys), ["bumped", "ranked"]);
    }

    /// The listing order is bump, rank, id and nothing else: two features at
    /// one rank list by id, whatever else differs about them.
    #[test]
    fn equal_ranks_list_by_id() {
        let mut keys = vec![key("z", false, 0), key("y", false, 0), key("x", false, 1)];
        sort_keys(&mut keys);
        assert_eq!(ids(&keys), ["y", "z", "x"]);
    }

    #[test]
    fn id_breaks_a_full_tie_and_the_input_order_does_not() {
        let mut forward = vec![key("a", true, 2), key("b", true, 2)];
        let mut backward = vec![key("b", true, 2), key("a", true, 2)];
        sort_keys(&mut forward);
        sort_keys(&mut backward);
        assert_eq!(ids(&forward), ["a", "b"]);
        assert_eq!(forward, backward);
    }

    #[test]
    fn the_comparator_is_antisymmetric_and_total() {
        let a = key("a", false, 1);
        let b = key("b", true, 1);
        assert_eq!(a.cmp_order(&b), Ordering::Greater);
        assert_eq!(b.cmp_order(&a), Ordering::Less);
        assert_eq!(a.cmp_order(&a), Ordering::Equal);
    }

    #[test]
    fn explain_names_every_input_and_no_plan_order() {
        let line = key("f", true, -2).explain();
        assert_eq!(line, "f: bump=now rank=-2 tie-break=id");
        assert!(key("g", false, 0).explain().contains("bump=none"));
        assert!(!line.contains("plan_order"));
    }

    #[test]
    fn the_order_note_says_listing_not_recommendation() {
        assert!(ORDER_NOTE.contains("listing, not a recommendation"));
        assert!(ORDER_NOTE.contains("workctl queue"));
    }
}
