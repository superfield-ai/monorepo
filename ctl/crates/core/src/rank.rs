//! The one comparator every selector orders eligible work with.
//!
//! Eligibility is decided elsewhere (`dag::selectable`: dependencies, group
//! gates, spin, foreign live claims) and nothing here can widen it. What this
//! module decides is the order *among* the features that passed, and it reads
//! exactly four inputs, in this precedence:
//!
//! 1. `bumped` — `bump-now` work first, as it always has been.
//! 2. `priority_rank` — the explicit per-feature rank, lower first, default 0.
//! 3. `plan_order` — the legacy plan score (leaf-group position, then `risk`),
//!    kept as the tie-break beneath an equal rank so a plan in which nobody
//!    has set a rank is ordered exactly as it was before the key existed.
//!    This is the rung the migration in
//!    `docs/code-reivew/20260917-134455-astra/05-groups-priority-and-migration.md`
//!    replaces with explicit ranks; until then it is what keeps an upgrade
//!    from reshuffling a live plan.
//! 4. `id` — the stable tie-break, so two runs over the same `HashMap` agree.
//!
//! `risk` enters only through (3), under an equal rank, and only as the
//! legacy tie-break it already was. A rank never consults it, and no rank
//! or bump reaches a feature whose dependencies are open.

use std::cmp::Ordering;

/// Every input the comparator reads for one eligible candidate, in the
/// order it reads them. `select-batch --explain` prints one of these per
/// candidate, so what the selector weighed is on the page rather than
/// inferred from the result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderingKey {
    pub id: String,
    pub bumped: bool,
    pub priority_rank: i64,
    /// The legacy plan score — `group_index * 10 + risk`, ungrouped work far
    /// last. Opaque here on purpose: it is compared, never interpreted.
    pub plan_order: u32,
}

impl OrderingKey {
    /// Bump first, then rank ascending, then legacy plan order ascending, then
    /// id ascending. Total, so a sort over it is deterministic.
    pub fn cmp_order(&self, other: &Self) -> Ordering {
        other
            .bumped
            .cmp(&self.bumped)
            .then_with(|| self.priority_rank.cmp(&other.priority_rank))
            .then_with(|| self.plan_order.cmp(&other.plan_order))
            .then_with(|| self.id.cmp(&other.id))
    }

    /// The inputs, one line, for `--explain`.
    pub fn explain(&self) -> String {
        format!(
            "{}: bump={} rank={} plan_order={} tie-break=id",
            self.id,
            if self.bumped { "now" } else { "none" },
            self.priority_rank,
            self.plan_order
        )
    }
}

/// Sort keys into pick order. The sort is stable and the comparator is total,
/// so the input order never leaks into the result.
pub fn sort_keys(keys: &mut [OrderingKey]) {
    keys.sort_by(OrderingKey::cmp_order);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str, bumped: bool, rank: i64, plan_order: u32) -> OrderingKey {
        OrderingKey {
            id: id.to_string(),
            bumped,
            priority_rank: rank,
            plan_order,
        }
    }

    fn ids(keys: &[OrderingKey]) -> Vec<&str> {
        keys.iter().map(|k| k.id.as_str()).collect()
    }

    #[test]
    fn lower_rank_sorts_first() {
        let mut keys = vec![key("b", false, 5, 0), key("a", false, -3, 0)];
        sort_keys(&mut keys);
        assert_eq!(ids(&keys), ["a", "b"]);
    }

    #[test]
    fn a_bump_outranks_any_rank() {
        let mut keys = vec![
            key("ranked", false, i64::MIN, 0),
            key("bumped", true, i64::MAX, 99),
        ];
        sort_keys(&mut keys);
        assert_eq!(ids(&keys), ["bumped", "ranked"]);
    }

    #[test]
    fn rank_outranks_legacy_plan_order() {
        // A later group and a higher risk lose to a lower rank.
        let mut keys = vec![
            key("early-group", false, 0, 1),
            key("late-group", false, -1, 999),
        ];
        sort_keys(&mut keys);
        assert_eq!(ids(&keys), ["late-group", "early-group"]);
    }

    #[test]
    fn equal_ranks_fall_back_to_legacy_plan_order_then_id() {
        let mut keys = vec![
            key("z", false, 0, 10),
            key("y", false, 0, 10),
            key("x", false, 0, 20),
        ];
        sort_keys(&mut keys);
        assert_eq!(ids(&keys), ["y", "z", "x"]);
    }

    #[test]
    fn id_breaks_a_full_tie_and_the_input_order_does_not() {
        let mut forward = vec![key("a", true, 2, 7), key("b", true, 2, 7)];
        let mut backward = vec![key("b", true, 2, 7), key("a", true, 2, 7)];
        sort_keys(&mut forward);
        sort_keys(&mut backward);
        assert_eq!(ids(&forward), ["a", "b"]);
        assert_eq!(forward, backward);
    }

    #[test]
    fn the_comparator_is_antisymmetric_and_total() {
        let a = key("a", false, 1, 0);
        let b = key("b", true, 1, 0);
        assert_eq!(a.cmp_order(&b), Ordering::Greater);
        assert_eq!(b.cmp_order(&a), Ordering::Less);
        assert_eq!(a.cmp_order(&a), Ordering::Equal);
    }

    #[test]
    fn explain_names_every_input() {
        let line = key("f", true, -2, 13).explain();
        assert_eq!(line, "f: bump=now rank=-2 plan_order=13 tie-break=id");
        assert!(key("g", false, 0, 0).explain().contains("bump=none"));
    }
}
