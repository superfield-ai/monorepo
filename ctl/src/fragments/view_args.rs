/// Arguments of `forgectl show`.
///
/// Filters compose by intersection: `--ready --unclaimed`, `--claimed
/// --blocked`. The header counts are computed from the rows printed under it,
/// and `next` draws from the same functions, so the two cannot disagree.
///
/// Marks: `+` done, `>` ready, `=` unblocked but held by someone else,
/// `~` spinning (the spin guard dropped it), `.` blocked.
#[derive(clap::Args, Debug, Clone)]
pub struct ShowArgs {
    /// Only ready features: unblocked, barrier-complete, unclaimed by
    /// anyone else, in listing order (bump, then priority_rank, then id). A
    /// listing, not a recommendation: the dev queue is `workctl queue`.
    #[arg(long)]
    pub ready: bool,
    /// With `--ready`: also list unblocked features another caller holds.
    #[arg(long)]
    pub include_claimed: bool,
    /// Only done features (merged or wontfix).
    #[arg(long)]
    pub completed: bool,
    /// Only features with a live claim, whoever holds it.
    #[arg(long)]
    pub claimed: bool,
    /// Only features with no live claim.
    #[arg(long)]
    pub unclaimed: bool,
    /// Only features waiting on a dependency, a group or a barrier.
    #[arg(long)]
    pub blocked: bool,
    /// Only features at any depth under this group.
    #[arg(long)]
    pub group: Option<String>,
    /// Only features in this status (proposed, specced, in-progress,
    /// coded, qa, wontfix, merged).
    #[arg(long)]
    pub status: Option<String>,
    /// Do not hide done features.
    #[arg(long)]
    pub all: bool,
    /// The same rows as JSON, for consumption rather than reading.
    #[arg(long)]
    pub json: bool,
    /// The whole report: counts, NEXT, READY NOW with the wave width, the
    /// unblocked-but-claimed list, STACKABLE, the tree with group paths and
    /// archive markers, open flake audits, scheduled runs and the command
    /// loop. What the deprecated `show-plan` prints, byte for byte. Takes no
    /// filter.
    #[arg(long, conflicts_with_all = ["ready", "include_claimed", "completed", "claimed", "unclaimed", "blocked", "group", "status", "all"])]
    pub full: bool,
}

/// Arguments of `forgectl next`.
///
/// Names why a feature was left out (claimed, conflict, blocked) so a short
/// answer is explained. Draws from the same ready set as `show --ready`, so
/// every pick is listed there.
#[derive(clap::Args, Debug, Clone)]
pub struct NextArgs {
    /// How many features to pick.
    #[arg(short = 'n', long = "count", default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    pub n: u32,
    /// Take the picks: record this caller as `claimed_by` on each and
    /// advance them to `in-progress` if they have not started.
    #[arg(long)]
    pub claim: bool,
    /// Hand out work even though trunk has uncommitted changes.
    #[arg(long)]
    pub allow_dirty: bool,
    /// `release-hygiene-gate`: see `claim --allow-stale-release`.
    #[arg(long)]
    pub allow_stale_release: bool,
    /// The same answer as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `forgectl scores`.
///
/// Every open feature's dependency facts, claim, ranks and scores, sorted by
/// id. forgectl reports, it does not rank: plan data only (no select history,
/// no touchpoints, no caller), no filter and no sort beyond id.
/// `downstream_value` is `w(t)` plus `w(d)` over every open transitive
/// dependent through `depends_on` or a barrier naming it, each once, with
/// `w = priority_weight + risk` and `priority_weight` the dense index of the
/// feature's rank among the distinct open ranks (highest priority gets the
/// most). Read-only: writes nothing.
#[derive(clap::Args, Debug, Clone)]
pub struct ScoresArgs {
    /// Print the scores as JSON.
    #[arg(long)]
    pub json: bool,
}
