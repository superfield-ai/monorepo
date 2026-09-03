// --- The forgectl subprocess boundary ---
//
// `workctl` deliberately does not know how to create a worktree, merge a
// branch, or drive the forge's own continuous loop — that is `forgectl`'s
// job, kept out of this binary on purpose (see `ensure_worktree`'s doc
// comment in `governance.rs`, and `docs/architecture.md`'s "Coupling,
// precisely" section: shelling out keeps `workctl` free of a `forge-git`
// dependency, and worktree layout stays the forge's business). What
// `workctl` *does* own is being honest about that dependency: every
// subprocess call it can make into `forgectl` is named here, once, so "what
// does workctl need forgectl for" has one place to answer — not N scattered
// `Command::new(forge)` call sites each answering it a little differently —
// and a missing binary can be refused loudly, up front, instead of
// surfacing as a raw "No such file or directory" deep inside a run that may
// already have claimed a feature and started an agent.
//
// The bug this closes: with no `forgectl` on `PATH`, `ensure_worktree`'s
// `Command::new(forge)...output()` used to fail with a bare OS error, and by
// the time that happened `run_work`/`run_loop` had already claimed the
// feature and saved the claim to disk — stranding it for up to a lease's
// worth of hours (`ClaimState::lease_secs`) with no diagnostic pointing at
// the real problem. `require_forge` below runs before any claim is taken,
// and `release_claim_and_save` undoes one that was already taken if the
// forge turns out to be unusable before an agent ever started.

/// One subprocess call `workctl` can make into the `forgectl` binary.
///
/// This is the whole boundary. Add a variant here when a new shell-out is
/// added and nothing else has to change to notice it exists — `FORGE_OPS`
/// picks it up automatically. `docs/architecture.md`'s "Coupling, precisely"
/// section names the same operations and says which `workctl` command
/// reaches each; nothing enforces that the two stay in sync, so keep them
/// matched by hand when this list changes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ForgeOp {
    /// `ensure-worktree` — create (or find) the feature's worktree.
    EnsureWorktree,
    /// `find-worktree` — report its path once it exists.
    FindWorktree,
    /// `sync-all` — re-derive one feature's state from git and CI.
    SyncAll,
    /// `merge-feature` — merge a feature the forge certifies ready.
    MergeFeature,
    /// `cleanup-worktrees` — remove the worktrees of features that are done.
    CleanupWorktrees,
}

impl ForgeOp {
    /// The forgectl subcommand this operation runs.
    fn subcommand(self) -> &'static str {
        match self {
            ForgeOp::EnsureWorktree => "ensure-worktree",
            ForgeOp::FindWorktree => "find-worktree",
            ForgeOp::SyncAll => "sync-all",
            ForgeOp::MergeFeature => "merge-feature",
            ForgeOp::CleanupWorktrees => "cleanup-worktrees",
        }
    }
}

/// Every forgectl subprocess call `workctl` can make, in one place — the
/// full standalone boundary (criterion 1: a registry, not scattered
/// `Command::new` call sites). Nothing currently reads this as a whole; it
/// exists so the answer to "what could workctl possibly shell out to
/// forgectl for" is one array, checkable at a glance, rather than something
/// a reader has to reconstruct by grepping `Command::new(forge`.
///
/// `auto-loop` used to be here: `workctl run` supervised it as a child
/// process. `workctl-continuous-loop` replaced that with workctl's own
/// in-process continuous loop (`continuous.rs`), so `workctl` no longer has
/// any reason to invoke `forgectl auto-loop` at all — removed rather than
/// left dead, since a registry that still claims a call workctl can no
/// longer make is exactly the kind of drift this registry exists to
/// prevent.
#[cfg_attr(not(test), allow(dead_code))]
const FORGE_OPS: &[ForgeOp] = &[
    ForgeOp::EnsureWorktree,
    ForgeOp::FindWorktree,
    ForgeOp::SyncAll,
    ForgeOp::MergeFeature,
    ForgeOp::CleanupWorktrees,
];

/// Whether `forge` can actually be executed, without touching the plan.
///
/// Spawns `<forge> --version` — cheap, and side-effect-free: both binaries
/// derive `--version` from `#[command(version = ..)]`, and clap handles it
/// before any subcommand runs, so this never reads or writes a store. It
/// exercises exactly the failure this feature exists to close: `forge` not
/// on `PATH`, not executable, or not there at all — a spawn error, which is
/// what a raw "No such file or directory" used to surface as, deep inside a
/// run instead of up front.
///
/// Only spawn success is checked, not the exit status: a `--version` that
/// starts but somehow exits non-zero is not the failure mode this guards
/// against, and treating it as "unusable" would refuse a working forgectl
/// over nothing this feature is about.
fn probe_forge_binary(forge: &str) -> Result<(), String> {
    std::process::Command::new(forge)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The refusal `require_forge` prints, built as its own function so its
/// content — the binary, the flag, and the operations it named — is
/// something a unit test can check directly rather than only by capturing a
/// child process's stderr (`workctl/tests/standalone.rs` does that too, for
/// the real binary end to end).
fn forge_refusal_message(forge: &str, flag: &str, needed_for: &[ForgeOp], cause: &str) -> String {
    let ops = needed_for
        .iter()
        .map(|op| op.subcommand())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Refusing to start: the forge binary `{forge}` could not be run ({cause}).\n\
         This needs forgectl for: {ops}.\n\
         Point at it with {flag} <path>, or install forgectl on PATH.\n\
         Nothing has been claimed."
    )
}

/// Refuse up front if `forge` cannot be run — before any claim is taken and
/// before an agent starts (criterion 2). Callers pass the operations *this
/// particular invocation* might reach, so the message says which of
/// `work`/`loop`/`run`'s features are actually unavailable rather than a
/// blanket "forgectl is missing" that doesn't say why the caller should
/// care.
///
/// `flag` is the CLI flag this invocation's caller should point elsewhere:
/// `--forge` for `work`/`loop`, `--vendor` (aliased to `--forge`) for `run`.
fn require_forge(forge: &str, flag: &str, needed_for: &[ForgeOp]) -> Result<(), CommandOutcome> {
    if let Err(e) = probe_forge_binary(forge) {
        eprintln!("{}", forge_refusal_message(forge, flag, needed_for, &e));
        return Err(CommandOutcome::refused());
    }
    Ok(())
}

/// Undo the claim just taken on `feature_id`, because the work it was meant
/// to justify never started — its worktree could not be prepared (criterion
/// 4: a missing forge must not strand a claim). Saved immediately: left in
/// memory only, the claim would strand exactly as before, just with an extra
/// step nobody re-runs before the lease expires.
///
/// Scoped to failures strictly before an agent runs — the two
/// `ensure_worktree` call sites in `run_work` and `run_batch`. Once an agent
/// has actually started, releasing the claim here would be a false
/// all-clear for whoever looks next: the worktree may hold a real, if
/// incomplete, attempt, and un-claiming it would invite a second run to pick
/// the same feature up out from under the first. Nothing later in either
/// function calls this.
///
/// Best-effort: a save failure here is reported but does not change what the
/// caller returns, since the run has already failed for its own reason —
/// this is cleanup on the way out, not the thing being reported.
fn release_claim_and_save(db: &mut Database, db_path: &Path, feature_id: &str) {
    if let Some(f) = db.get_feature_mut(feature_id) {
        forge_core::release_claim(f);
    }
    if let Err(e) = db.save(db_path) {
        eprintln!(
            "Could not release the claim on {}: {}. It will sit until its lease expires ({}s).",
            feature_id,
            e,
            forge_core::ClaimState::lease_secs()
        );
    }
}
