//! `Database`'s read entry points for `forgectl show` and `forgectl next`.
//! The logic is in [`crate::view`]; these only hand it the plan's own maps.

use super::Database;

impl Database {
    /// The one ready set (`forgectl show --ready`, `next`, `status-summary`).
    /// See [`crate::view::ready_ids`].
    pub fn ready_ids(&self, caller: Option<&str>, now: u64, include_claimed: bool) -> Vec<String> {
        crate::view::ready_ids(
            &self.features,
            &self.gated(),
            &self.select_history,
            caller,
            now,
            include_claimed,
        )
    }

    /// `forgectl show`: classified, filtered rows and the counts of those
    /// rows. Archived stubs are not live and are left out unless
    /// `include_archived`, which the caller sets after `thaw_all`.
    pub fn show_view(
        &self,
        caller: Option<&str>,
        now: u64,
        filter: &crate::view::ShowFilter,
        include_archived: bool,
    ) -> Result<crate::view::ShowView, String> {
        crate::view::show_view(
            &self.features,
            &self.gated(),
            &self.select_history,
            caller,
            now,
            filter,
            &|id| !include_archived && self.feature_archived(id),
        )
    }

    /// `forgectl next -n N`. See [`crate::view::next_n`].
    pub fn next_n(&self, caller: Option<&str>, now: u64, n: usize) -> crate::view::NextSelection {
        crate::view::next_n(
            &self.features,
            &self.gated(),
            &self.select_history,
            caller,
            now,
            n,
            &|id| self.feature_archived(id),
        )
    }

    /// Whether nothing blocks `id` (not done, dependencies closed, group and
    /// barriers clear): the half of "ready" that claims do not touch.
    pub fn unblocked(&self, id: &str) -> bool {
        crate::view::unblocked(&self.features, &self.gated(), id)
    }
}
