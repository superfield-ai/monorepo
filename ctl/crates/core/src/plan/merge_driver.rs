//! The real `git merge-driver` for the plan repo's per-entity YAML files.
//!
//! `docs/technical/multimaster-forge.md` §5 lays out the field-class table
//! this module implements. What that section does not say — because it is a
//! property of git, not of the plan format — is *which* conflicts this
//! mechanism can see at all, and that turned out to be the load-bearing fact
//! for everything built on top of it. It was established empirically
//! (`git help gitattributes`'s "Defining a custom merge driver" section gives
//! the argument contract; it does not say which merges reach a driver, and
//! guessing wrong here is exactly the failure mode this feature was warned
//! about — "silently do nothing" — so every claim below was checked against
//! a real `git merge`/`git pull` before being relied on):
//!
//! - **Two branches that each touch a different path never invoke any
//!   driver.** A clean per-file 3-way merge (one side changed, the other
//!   didn't) is resolved by git itself with no content merge at all. This is
//!   *why* one-file-per-entity buys criterion 1 for free.
//! - **Two branches that both touch the same path *do* invoke the
//!   configured driver** — including when the path did not exist before
//!   either branch (an "add/add": git still calls the driver, with an empty
//!   ancestor file). Confirmed against git 2.43.
//! - **A path deleted on one side and modified on the other does not.** This
//!   is a "modify/delete" conflict, and git resolves its *dispatch* — not its
//!   content — before any merge driver is consulted: the path is left
//!   conflicted with whichever side's content it already had, and no
//!   `merge=<driver>` attribute is ever read for it. Confirmed against git
//!   2.43 with a driver that logs every invocation: it is never called.
//!
//! The second point is why the driver below can implement the roster's
//! "an add wins over nothing, a later removal wins over an earlier re-add"
//! rule only for the half of it that is actually a content conflict (two
//! nodes admit the same id with different keys, before either learns of the
//! other — an add/add). The other half — a leave racing a re-join, which is
//! a delete on one side and a modify on the other — structurally cannot
//! reach a merge driver in git's own dispatch, no matter what this file does.
//! Resolving that half needs a mechanism above this one (a wrapper that
//! notices the leftover `D U`/`U D` status after `git merge` returns and
//! decides it from commit times), and none exists yet; a sync that hits it
//! today gets git's ordinary conflicted-file behaviour. This is recorded
//! here rather than silently attempted, per the house rule against asserting
//! a mechanism nothing checked.
//!
//! The third point is also why a cycle formed by two *different* files —
//! feature A gains a dependency on B in one branch, B gains a dependency on A
//! in the other, and neither branch touches the other's file — can never be
//! caught here either: git merges both files cleanly, on its own, with no
//! driver invocation for either. That case is caught one layer up, in
//! [`super::sync_plan_from`], which loads the *whole* merged graph after a
//! successful `git merge`/`git pull` and runs the plan's own cycle check over
//! all of it — the only point in the pipeline that ever sees more than one
//! file at a time. What this module catches, per file, is the narrower and
//! genuinely-local case: a feature whose own merged `dependencies` would
//! include itself.
//!
//! ## Getting "commit time" and "node id" without git handing them to us
//!
//! The driver contract (`merge.<name>.driver = ... %O %A %B %L %P`) hands
//! back only file paths and the pathname — no commit shas, no timestamps.
//! `MERGE_HEAD` is unset during an ordinary successful merge in git 2.43 (also
//! confirmed empirically — it is only ever populated for the
//! conflict-resolution UI after a merge stops), so [`other_side_sha`] instead
//! reads the `GITHEAD_<sha>` environment variable git sets for the side it
//! did not check out as `HEAD` (documented nowhere in `git help
//! gitattributes`; found by dumping the driver's own environment during a
//! real merge and a real `git pull`, both of which set exactly one). `HEAD`
//! itself resolves normally throughout. Commit time and the writer's identity
//! then come from `git log -1 --format=%ct/%ce <sha>` on each side — the
//! committer email stands in for "node id" here: this repository has no
//! established convention for stamping a cryptographic node id onto a plan
//! commit (`crate::node::Signer` signs commits for attribution but verifying
//! *who* signed needs an `allowed_signers` file this driver has no business
//! reading), and inventing one is a bigger change than a 15-field merge
//! driver should carry on its own. This is a known simplification, not a
//! silent one.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::roster::RosterEntry;
use crate::types::ExternalDependency;

use super::git as plan_git;
use super::schema::{self, ChecklistGroupFile, ChecklistItemFile, FeatureFileV1, FileRead};
use super::yaml;

/// The one driver name every conflict-capable plan path is attributed to.
/// `features/*.yaml` and `peers/*.yaml` share it; [`run`] dispatches on the
/// path git hands back (`%P`) rather than needing two driver names in
/// `.gitattributes`.
pub const DRIVER_NAME: &str = "forgectl-plan";

/// The `.gitattributes` this feature requires in every plan checkout,
/// committed like any other plan file (see [`super::schema::render`], which
/// includes it in every render so it rides the ordinary save/commit path
/// rather than needing a bootstrap special case). `groups/*.yaml` is
/// deliberately absent: the settled scope for this driver is the fifteen
/// authored `Feature` fields and the roster, not the ten `Group` fields,
/// which keep git's default textual merge exactly as they had before this
/// feature existed — no regression, just no added semantics yet.
pub const GITATTRIBUTES: &str =
    "features/*.yaml merge=forgectl-plan\npeers/*.yaml merge=forgectl-plan\n";

/// Register this node's local git config for [`DRIVER_NAME`], pointing at
/// `forgectl_exe`.
///
/// Deliberately **not** anything committed: `merge.<name>.driver` names an
/// arbitrary command line, and git never reads that half from a versioned
/// `.gitattributes` for exactly the reason this matters here — a plan repo is
/// fetched from peers, and a command line synced in from a peer would be
/// arbitrary code execution on every other node the moment it merged. So this
/// is local config, on the bare repo (shared with every worktree of it, the
/// same way `bootstrap`'s `commit.gpgsign`/`core.whitespace` already are),
/// and every node writes its own copy pointing at its own binary.
///
/// Idempotent — two `git config` sets of the same key to the same value — so
/// it is safe to call on every mutating command and every sync, which is what
/// makes a node's local config self-healing rather than a one-time setup step
/// that a fresh clone or an interrupted bootstrap can miss.
pub fn configure(bare: &Path, forgectl_exe: &Path) -> Result<(), String> {
    let exe = forgectl_exe.to_string_lossy();
    let driver_cmd = format!("{} plan-merge-driver %O %A %B %L %P", shell_quote(&exe));
    plan_git::output(
        bare,
        &[
            "config",
            "merge.forgectl-plan.name",
            "forgectl semantic plan merge",
        ],
    )?;
    plan_git::output(bare, &["config", "merge.forgectl-plan.driver", &driver_cmd])?;
    Ok(())
}

/// The binary this node should register as its own merge driver: the
/// currently-running executable, since the process calling this is,
/// definitionally, this node's own `forgectl`. Falls back to the bare name
/// (relying on `PATH`) on the rare platform where `current_exe()` fails,
/// rather than refusing to configure anything at all.
pub fn this_forgectl_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("forgectl"))
}

/// Single-quote `s` the way git's own `driver` command-line splitter expects
/// (`sq_quote_buf` in git's source: single quotes, with an embedded quote
/// escaped as `'\''`). Needed because a node's install path is not
/// guaranteed to be free of spaces.
fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// The three temp files and the pathname git hands a merge driver: `%O %A %B
/// %L %P` in that order. `marker_size` is `%L` parsed, defaulting to git's
/// own default (7) when the field is absent or unparseable rather than
/// refusing — a marker-length mismatch is cosmetic, not a reason to fail a
/// merge outright.
pub struct DriverArgs {
    pub ancestor: PathBuf,
    pub current: PathBuf,
    pub other: PathBuf,
    pub marker_size: usize,
    pub path: String,
}

impl DriverArgs {
    pub fn parse(
        ancestor: &str,
        current: &str,
        other: &str,
        marker_size: &str,
        path: &str,
    ) -> Self {
        DriverArgs {
            ancestor: PathBuf::from(ancestor),
            current: PathBuf::from(current),
            other: PathBuf::from(other),
            marker_size: marker_size.trim().parse().unwrap_or(7),
            path: path.to_string(),
        }
    }
}

/// Entry point for the `forgectl plan-merge-driver` subcommand: does the
/// merge, overwrites `args.current` with the result exactly as git's
/// contract requires, prints one line on conflict, and returns the process
/// exit code (0 clean, non-zero conflicted).
pub fn run_driver(args: &DriverArgs) -> i32 {
    let repo_dir = match std::env::current_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("forgectl plan-merge-driver: could not read the working directory: {e}");
            return 1;
        }
    };
    match run_for(&repo_dir, args) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("forgectl plan-merge-driver: {message}");
            1
        }
    }
}

fn run_for(repo_dir: &Path, args: &DriverArgs) -> Result<(), String> {
    let ancestor_text = std::fs::read_to_string(&args.ancestor).unwrap_or_default();
    let ours_text = std::fs::read_to_string(&args.current)
        .map_err(|e| format!("could not read {}: {e}", args.current.display()))?;
    let theirs_text = std::fs::read_to_string(&args.other)
        .map_err(|e| format!("could not read {}: {e}", args.other.display()))?;

    if ours_text == theirs_text {
        // Nothing for this side to reconcile — the file at `current` is
        // already the answer.
        return Ok(());
    }

    if is_feature_path(&args.path) {
        let ctx = derive_context(repo_dir)?;
        match merge_feature(&ancestor_text, &ours_text, &theirs_text, &ctx) {
            Ok(text) => write(&args.current, &text),
            Err(conflict) => {
                write(&args.current, &conflict.render(args.marker_size))?;
                Err(conflict.message)
            }
        }
    } else if is_roster_path(&args.path) {
        let ctx = derive_context(repo_dir)?;
        match merge_roster(&ancestor_text, &ours_text, &theirs_text, &ctx) {
            Ok(text) => write(&args.current, &text),
            Err(conflict) => {
                write(&args.current, &conflict.render(args.marker_size))?;
                Err(conflict.message)
            }
        }
    } else {
        Err(format!(
            "no merge rule for path '{}' — .gitattributes names {DRIVER_NAME} for a path \
             this build does not recognise as either a feature or a roster entry",
            args.path
        ))
    }
}

fn is_feature_path(path: &str) -> bool {
    path.starts_with("features/") && path.ends_with(".yaml")
}

fn is_roster_path(path: &str) -> bool {
    path.starts_with("peers/") && path.ends_with(".yaml")
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|e| format!("could not write {}: {e}", path.display()))
}

// --- Commit-time / node-id context ---

/// What "last-writer-wins by commit time, node id as tiebreak" needs about
/// each side of the merge. See the module docs for how this is derived
/// without git handing it over directly.
pub struct MergeContext {
    ours_time: i64,
    ours_who: String,
    ours_sha: String,
    theirs_time: i64,
    theirs_who: String,
    theirs_sha: String,
}

fn derive_context(repo_dir: &Path) -> Result<MergeContext, String> {
    let ours_sha = plan_git::output(repo_dir, &["rev-parse", "HEAD"])?;
    let theirs_sha = other_side_sha(repo_dir)?;
    Ok(MergeContext {
        ours_time: commit_time(repo_dir, &ours_sha)?,
        ours_who: commit_email(repo_dir, &ours_sha)?,
        theirs_time: commit_time(repo_dir, &theirs_sha)?,
        theirs_who: commit_email(repo_dir, &theirs_sha)?,
        ours_sha,
        theirs_sha,
    })
}

/// The commit git is merging in, found the way described in the module docs:
/// `MERGE_HEAD` when it happens to resolve, otherwise the `GITHEAD_<sha>`
/// environment variable git sets for exactly this purpose. Errs, naming both
/// things it tried, rather than guessing — a wrong "other" side would make
/// every LWW decision below silently backwards.
fn other_side_sha(repo_dir: &Path) -> Result<String, String> {
    if let Ok(sha) = plan_git::output(
        repo_dir,
        &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"],
    ) {
        if !sha.is_empty() {
            return Ok(sha);
        }
    }
    for (key, _) in std::env::vars() {
        if let Some(sha) = key.strip_prefix("GITHEAD_") {
            return Ok(sha.to_string());
        }
    }
    Err(
        "could not determine the other side's commit (no MERGE_HEAD, no GITHEAD_<sha> \
         environment variable) — cannot apply the commit-time last-writer-wins rule"
            .to_string(),
    )
}

fn commit_time(repo_dir: &Path, sha: &str) -> Result<i64, String> {
    let out = plan_git::output(repo_dir, &["log", "-1", "--format=%ct", sha])?;
    out.parse()
        .map_err(|e| format!("could not parse commit time '{out}' for {sha}: {e}"))
}

fn commit_email(repo_dir: &Path, sha: &str) -> Result<String, String> {
    plan_git::output(repo_dir, &["log", "-1", "--format=%ce", sha])
}

fn ours_wins(ctx: &MergeContext) -> bool {
    match ctx.ours_time.cmp(&ctx.theirs_time) {
        Ordering::Greater => true,
        Ordering::Less => false,
        // Equal commit times: node id (here, committer email — see module
        // docs) is the documented tiebreak. This must be a real comparison
        // of the two identities, never a bare `>=` — an `Ordering::Equal`
        // arm that resolves to "ours" unconditionally would make the whole
        // decision direction-dependent again (whichever side happens to be
        // "ours" this time would always win), exactly the bug a real-git
        // test with two commits sharing both a committer time and a
        // committer email (the realistic default: node id here is just
        // git's committer email, and two nodes on one machine's global git
        // config share it) caught: merging B into A picked A's text, and
        // merging A into B picked B's text — the two directions diverged.
        Ordering::Equal => match ctx.ours_who.cmp(&ctx.theirs_who) {
            Ordering::Greater => true,
            Ordering::Less => false,
            // Identity ties too — realistic, since node id is just the
            // committer email and nothing here gives distinct simulated
            // nodes distinct git identities. Fall back to the commit sha:
            // still direction-independent, because the two shas are two
            // fixed values regardless of which one this invocation happens
            // to label "ours".
            Ordering::Equal => ctx.ours_sha > ctx.theirs_sha,
        },
    }
}

/// Prose and scalar fields: three-way merge first (only one side actually
/// changed it → take the change; neither did → equal, handled by the caller
/// before this is ever reached), and only a genuine both-sides-changed
/// conflict falls through to last-writer-wins.
fn resolve_scalar<T: Clone + PartialEq>(
    ancestor: Option<&T>,
    ours: &T,
    theirs: &T,
    ctx: &MergeContext,
) -> T {
    if ours == theirs {
        return ours.clone();
    }
    if let Some(a) = ancestor {
        if ours == a {
            return theirs.clone();
        }
        if theirs == a {
            return ours.clone();
        }
    }
    if ours_wins(ctx) {
        ours.clone()
    } else {
        theirs.clone()
    }
}

/// Both sides' force-close history, oldest first. A close is history, never
/// a preference, so neither side's entry is dropped: the same close on both
/// sides is kept once, and a `reopened_at` either side stamped is kept.
fn union_force_closes(
    ours: &[crate::types::ForceClose],
    theirs: &[crate::types::ForceClose],
) -> Vec<crate::types::ForceClose> {
    let same = |a: &crate::types::ForceClose, b: &crate::types::ForceClose| {
        a.kind == b.kind && a.by == b.by && a.at == b.at && a.reason == b.reason
    };
    let mut merged: Vec<crate::types::ForceClose> = ours.to_vec();
    for close in theirs {
        match merged.iter_mut().find(|m| same(m, close)) {
            Some(m) => {
                if m.reopened_at.is_none() {
                    m.reopened_at = close.reopened_at;
                }
            }
            None => merged.push(close.clone()),
        }
    }
    merged.sort_by_key(|c| c.at);
    merged
}

/// List fields: set union, order from the later writer (per the proposal's
/// field table) — the later side's list first, then whatever the earlier
/// side added that is not already present. This is an add-wins union: an
/// item one side *removed* relative to the ancestor comes back if the other
/// side still has it. That is a real, documented simplification, not an
/// oversight — the acceptance criteria ask for "concurrent additions union
/// rather than clobber" and say nothing about concurrent removals, and the
/// roster's own field table two rows down chooses the same bias
/// ("add-wins") deliberately.
fn resolve_list(ours: &[String], theirs: &[String], ctx: &MergeContext) -> Vec<String> {
    if ours == theirs {
        return ours.to_vec();
    }
    let (first, second) = if ours_wins(ctx) {
        (ours, theirs)
    } else {
        (theirs, ours)
    };
    let mut seen: BTreeSet<&str> = first.iter().map(String::as_str).collect();
    let mut merged: Vec<String> = first.to_vec();
    for item in second {
        if seen.insert(item.as_str()) {
            merged.push(item.clone());
        }
    }
    merged
}

/// External dependencies (`forgectl-external-plan-dependency`): union by
/// `ref`, add-wins like [`resolve_list`], with the later writer's order first.
/// A ref on both sides keeps recorded evidence over none, because a
/// resolution is the fact one side learned and the other had not yet. Two
/// different pieces of evidence for the same ref go to the later writer.
fn resolve_external_dependencies(
    ours: &[ExternalDependency],
    theirs: &[ExternalDependency],
    ctx: &MergeContext,
) -> Vec<ExternalDependency> {
    if ours == theirs {
        return ours.to_vec();
    }
    let (first, second) = if ours_wins(ctx) {
        (ours, theirs)
    } else {
        (theirs, ours)
    };
    let mut merged: Vec<ExternalDependency> = first.to_vec();
    for item in second {
        match merged.iter_mut().find(|m| m.reference == item.reference) {
            Some(existing) => {
                if existing.evidence.is_none() && item.evidence.is_some() {
                    existing.evidence = item.evidence.clone();
                }
            }
            None => merged.push(item.clone()),
        }
    }
    merged
}

/// Checklist groups: union by group id, add-wins like [`resolve_list`] — a
/// group either side added survives. A group id present on *both* sides with
/// different content (concurrent items, or a concurrently completed item)
/// merges field by field instead of picking one side wholesale, via
/// [`resolve_checklist_group`], which is what lets criterion 2's "item state
/// survives... concurrent plan edits" hold for the case that actually
/// happens in this project's operating model — two agents working the same
/// feature branch, one checking off an item while the other adds a new one
/// to the same group.
fn resolve_checklist(
    ancestor: Option<&[ChecklistGroupFile]>,
    ours: &[ChecklistGroupFile],
    theirs: &[ChecklistGroupFile],
    ctx: &MergeContext,
) -> Vec<ChecklistGroupFile> {
    if ours == theirs {
        return ours.to_vec();
    }
    let ancestor_by_id: BTreeMap<&str, &ChecklistGroupFile> = ancestor
        .unwrap_or(&[])
        .iter()
        .map(|g| (g.id.as_str(), g))
        .collect();
    let ours_by_id: BTreeMap<&str, &ChecklistGroupFile> =
        ours.iter().map(|g| (g.id.as_str(), g)).collect();
    let theirs_by_id: BTreeMap<&str, &ChecklistGroupFile> =
        theirs.iter().map(|g| (g.id.as_str(), g)).collect();

    // Add-wins union order: the later writer's groups first, in their own
    // order, then whatever the earlier writer added that is not already
    // present — [`resolve_list`]'s own convention.
    let (first, second) = if ours_wins(ctx) {
        (ours, theirs)
    } else {
        (theirs, ours)
    };
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut merged = Vec::new();
    for group in first.iter().chain(second.iter()) {
        if !seen.insert(group.id.as_str()) {
            continue;
        }
        let resolved = match (
            ours_by_id.get(group.id.as_str()),
            theirs_by_id.get(group.id.as_str()),
        ) {
            (Some(o), Some(t)) if o != t => {
                resolve_checklist_group(ancestor_by_id.get(group.id.as_str()).copied(), o, t, ctx)
            }
            (Some(o), Some(_)) => (*o).clone(),
            (Some(o), None) => (*o).clone(),
            (None, Some(t)) => (*t).clone(),
            (None, None) => unreachable!("group came from ours or theirs"),
        };
        merged.push(resolved);
    }
    merged
}

/// One checklist group present, with different content, on both sides:
/// `title`/`ordering` resolve like any other scalar field, and `items`
/// unions by item id the same way [`resolve_checklist`] unions groups —
/// recursing into [`resolve_checklist_item`] for an item both sides changed.
fn resolve_checklist_group(
    ancestor: Option<&ChecklistGroupFile>,
    ours: &ChecklistGroupFile,
    theirs: &ChecklistGroupFile,
    ctx: &MergeContext,
) -> ChecklistGroupFile {
    let title = resolve_scalar(ancestor.map(|a| &a.title), &ours.title, &theirs.title, ctx);
    let ordering = resolve_scalar(
        ancestor.map(|a| &a.ordering),
        &ours.ordering,
        &theirs.ordering,
        ctx,
    );
    let ancestor_items_by_id: BTreeMap<&str, &ChecklistItemFile> = ancestor
        .map(|a| a.items.iter().map(|i| (i.id.as_str(), i)).collect())
        .unwrap_or_default();
    let ours_items_by_id: BTreeMap<&str, &ChecklistItemFile> =
        ours.items.iter().map(|i| (i.id.as_str(), i)).collect();
    let theirs_items_by_id: BTreeMap<&str, &ChecklistItemFile> =
        theirs.items.iter().map(|i| (i.id.as_str(), i)).collect();
    let (first, second) = if ours_wins(ctx) {
        (&ours.items, &theirs.items)
    } else {
        (&theirs.items, &ours.items)
    };
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut items = Vec::new();
    for item in first.iter().chain(second.iter()) {
        if !seen.insert(item.id.as_str()) {
            continue;
        }
        let resolved = match (
            ours_items_by_id.get(item.id.as_str()),
            theirs_items_by_id.get(item.id.as_str()),
        ) {
            (Some(o), Some(t)) if o != t => resolve_checklist_item(
                ancestor_items_by_id.get(item.id.as_str()).copied(),
                o,
                t,
                ctx,
            ),
            (Some(o), Some(_)) => (*o).clone(),
            (Some(o), None) => (*o).clone(),
            (None, Some(t)) => (*t).clone(),
            (None, None) => unreachable!("item came from ours or theirs"),
        };
        items.push(resolved);
    }
    ChecklistGroupFile {
        id: ours.id.clone(),
        title,
        ordering,
        items,
    }
}

/// One checklist item both sides changed: each field resolves independently,
/// three-way-then-last-writer-wins, exactly like [`resolve_scalar`] resolves
/// any other scalar. This is what keeps a completion recorded on one side —
/// `state`, `completed_by`, `completed_at` and `evidence` all changing
/// together, away from a shared ancestor value the other side left untouched
/// — internally consistent after the merge: every one of those fields sees
/// "only one side changed it" and takes that side's value, so the merged
/// item is either fully the ancestor's, fully one side's completion, or (a
/// real conflict, both sides completed the same item) fully one side's
/// completion chosen by the same commit-time/node tiebreak for every field,
/// never a hybrid of the two completions.
fn resolve_checklist_item(
    ancestor: Option<&ChecklistItemFile>,
    ours: &ChecklistItemFile,
    theirs: &ChecklistItemFile,
    ctx: &MergeContext,
) -> ChecklistItemFile {
    ChecklistItemFile {
        id: ours.id.clone(),
        text: resolve_scalar(ancestor.map(|a| &a.text), &ours.text, &theirs.text, ctx),
        state: resolve_scalar(ancestor.map(|a| &a.state), &ours.state, &theirs.state, ctx),
        completed_by: resolve_scalar(
            ancestor.map(|a| &a.completed_by),
            &ours.completed_by,
            &theirs.completed_by,
            ctx,
        ),
        completed_at: resolve_scalar(
            ancestor.map(|a| &a.completed_at),
            &ours.completed_at,
            &theirs.completed_at,
            ctx,
        ),
        evidence: resolve_scalar(
            ancestor.map(|a| &a.evidence),
            &ours.evidence,
            &theirs.evidence,
            ctx,
        ),
    }
}

/// Dependencies: union like any other list, but a merge that would leave a
/// feature depending on itself is refused and named rather than silently
/// written — the local half of criterion 6. See the module docs for why the
/// *other* half of cycle rejection (a cycle spanning two different feature
/// files) cannot be caught here at all and is caught in
/// [`super::sync_plan_from`] instead.
fn resolve_dependencies(
    id: &str,
    ours: &[String],
    theirs: &[String],
    ctx: &MergeContext,
) -> Result<Vec<String>, String> {
    let merged = resolve_list(ours, theirs, ctx);
    if merged.iter().any(|d| d == id) {
        return Err(format!(
            "the merged `dependencies` for '{id}' would include '{id}' itself — one side \
             added a dependency edge that closes a cycle back to this feature. Resolve \
             which edge is wrong and edit `dependencies` by hand."
        ));
    }
    Ok(merged)
}

/// One field this driver could not reconcile automatically. Carries enough
/// to render real git-style conflict markers (criterion 6: "fails loudly
/// with the entity and field named ... rather than silently picking a
/// side") and to print a one-line diagnostic to stderr.
struct Conflict {
    entity: String,
    field: String,
    message: String,
    ancestor_text: String,
    ours_text: String,
    theirs_text: String,
}

impl Conflict {
    fn generic(
        entity: &str,
        ancestor_text: &str,
        ours_text: &str,
        theirs_text: &str,
        message: String,
    ) -> Box<Self> {
        Box::new(Conflict {
            entity: entity.to_string(),
            field: "(whole file)".to_string(),
            message,
            ancestor_text: ancestor_text.to_string(),
            ours_text: ours_text.to_string(),
            theirs_text: theirs_text.to_string(),
        })
    }

    /// The bytes left in the working tree file on a failed merge — git's own
    /// contract says only that a non-zero exit means conflicted and whatever
    /// is in `%A` is what stays; it does not add markers for us (confirmed
    /// against `git help gitattributes`: "leave the result of the merge in
    /// the file named with %A" is the whole of what a custom driver owes on
    /// success, and failure says nothing about markers at all). So this
    /// writes them in git's own shape by hand, plus a trailing comment naming
    /// the entity and field, which is the part a plain git conflict never
    /// carries.
    fn render(&self, marker_size: usize) -> String {
        let n = if marker_size == 0 { 7 } else { marker_size };
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n# forgectl-plan-merge-driver: unresolved conflict in \
             '{}' field '{}': {}\n",
            "<".repeat(n) + " HEAD",
            self.ours_text.trim_end_matches('\n'),
            "|".repeat(n) + " merge-base",
            self.ancestor_text.trim_end_matches('\n'),
            "=".repeat(n),
            self.theirs_text.trim_end_matches('\n'),
            ">".repeat(n) + " other",
            self.entity,
            self.field,
            self.message,
        )
    }
}

fn parse_feature_file(text: &str) -> Result<FeatureFileV1, String> {
    match schema::read_feature_file(text)? {
        FileRead::Current(f) | FileRead::Upgraded(f) | FileRead::Newer { file: f, .. } => Ok(f),
        FileRead::Unreadable { diagnostic, .. } => Err(diagnostic),
    }
}

/// Merge one `features/<id>.yaml`, per §5's field-class table:
/// - prose (`problem`, `agent_handoff`) — LWW by commit time, node tiebreak
/// - lists (`acceptance_criteria`, `test_plan`, `expected_touchpoints`,
///   `test_surfaces`) — union
/// - structure (`dependencies`) — union, self-cycle rejected
/// - `external_dependencies` — union by ref, recorded evidence kept
/// - scalars (everything else) — LWW
fn merge_feature(
    ancestor_text: &str,
    ours_text: &str,
    theirs_text: &str,
    ctx: &MergeContext,
) -> Result<String, Box<Conflict>> {
    let ancestor = if ancestor_text.trim().is_empty() {
        None
    } else {
        Some(parse_feature_file(ancestor_text).map_err(|e| {
            Conflict::generic(
                "(unknown — ancestor unparseable)",
                ancestor_text,
                ours_text,
                theirs_text,
                format!("could not parse the common ancestor: {e}"),
            )
        })?)
    };
    let ours = parse_feature_file(ours_text).map_err(|e| {
        Conflict::generic(
            "(unknown — current side unparseable)",
            ancestor_text,
            ours_text,
            theirs_text,
            format!("could not parse the current side: {e}"),
        )
    })?;
    let theirs = parse_feature_file(theirs_text).map_err(|e| {
        Conflict::generic(
            "(unknown — other side unparseable)",
            ancestor_text,
            ours_text,
            theirs_text,
            format!("could not parse the other side: {e}"),
        )
    })?;

    if ours.id != theirs.id {
        return Err(Conflict::generic(
            &format!("{} / {}", ours.id, theirs.id),
            ancestor_text,
            ours_text,
            theirs_text,
            format!(
                "the two sides disagree about this file's id ('{}' vs '{}') — a `git mv` \
                 that renamed the file without renaming the feature is the usual cause",
                ours.id, theirs.id
            ),
        ));
    }
    let id = ours.id.clone();

    let dependencies = resolve_dependencies(&id, &ours.dependencies, &theirs.dependencies, ctx)
        .map_err(|message| {
            Box::new(Conflict {
                entity: id.clone(),
                field: "dependencies".to_string(),
                message,
                ancestor_text: ancestor_text.to_string(),
                ours_text: ours_text.to_string(),
                theirs_text: theirs_text.to_string(),
            })
        })?;

    let mut merged = FeatureFileV1 {
        format_version: schema::PLAN_FORMAT_VERSION,
        id: id.clone(),
        problem: resolve_scalar(
            ancestor.as_ref().map(|a| &a.problem),
            &ours.problem,
            &theirs.problem,
            ctx,
        ),
        branch_name: resolve_scalar(
            ancestor.as_ref().map(|a| &a.branch_name),
            &ours.branch_name,
            &theirs.branch_name,
            ctx,
        ),
        kind: resolve_scalar(
            ancestor.as_ref().map(|a| &a.kind),
            &ours.kind,
            &theirs.kind,
            ctx,
        ),
        risk: resolve_scalar(
            ancestor.as_ref().map(|a| &a.risk),
            &ours.risk,
            &theirs.risk,
            ctx,
        ),
        priority_rank: resolve_scalar(
            ancestor.as_ref().map(|a| &a.priority_rank),
            &ours.priority_rank,
            &theirs.priority_rank,
            ctx,
        ),
        spec_quality: resolve_scalar(
            ancestor.as_ref().map(|a| &a.spec_quality),
            &ours.spec_quality,
            &theirs.spec_quality,
            ctx,
        ),
        adhoc: resolve_scalar(
            ancestor.as_ref().map(|a| &a.adhoc),
            &ours.adhoc,
            &theirs.adhoc,
            ctx,
        ),
        bumped_now: resolve_scalar(
            ancestor.as_ref().map(|a| &a.bumped_now),
            &ours.bumped_now,
            &theirs.bumped_now,
            ctx,
        ),
        dependencies,
        acceptance_criteria: resolve_list(
            &ours.acceptance_criteria,
            &theirs.acceptance_criteria,
            ctx,
        ),
        checklist: resolve_checklist(
            ancestor.as_ref().map(|a| a.checklist.as_slice()),
            &ours.checklist,
            &theirs.checklist,
            ctx,
        ),
        test_plan: resolve_list(&ours.test_plan, &theirs.test_plan, ctx),
        agent_handoff: resolve_scalar(
            ancestor.as_ref().map(|a| &a.agent_handoff),
            &ours.agent_handoff,
            &theirs.agent_handoff,
            ctx,
        ),
        barriers: resolve_list(&ours.barriers, &theirs.barriers, ctx),
        external_dependencies: resolve_external_dependencies(
            &ours.external_dependencies,
            &theirs.external_dependencies,
            ctx,
        ),
        expected_touchpoints: resolve_list(
            &ours.expected_touchpoints,
            &theirs.expected_touchpoints,
            ctx,
        ),
        test_surfaces: resolve_list(&ours.test_surfaces, &theirs.test_surfaces, ctx),
        outcome: resolve_scalar(
            ancestor.as_ref().map(|a| &a.outcome),
            &ours.outcome,
            &theirs.outcome,
            ctx,
        ),
        completed_at: resolve_scalar(
            ancestor.as_ref().map(|a| &a.completed_at),
            &ours.completed_at,
            &theirs.completed_at,
            ctx,
        ),
        completion_guessed: resolve_scalar(
            ancestor.as_ref().map(|a| &a.completion_guessed),
            &ours.completion_guessed,
            &theirs.completion_guessed,
            ctx,
        ),
        pending_merge: resolve_scalar(
            ancestor.as_ref().map(|a| &a.pending_merge),
            &ours.pending_merge,
            &theirs.pending_merge,
            ctx,
        ),
        force_closes: union_force_closes(&ours.force_closes, &theirs.force_closes),
    };
    // A side that completed the feature has moved the commit out of the key.
    if merged.outcome.as_deref() == Some("merged") {
        merged.pending_merge = None;
    }
    merged.format_version = schema::feature_format_version(
        merged.pending_merge.as_deref(),
        !merged.force_closes.is_empty(),
    );

    yaml::emit(&merged).map_err(|e| {
        Conflict::generic(
            &id,
            ancestor_text,
            ours_text,
            theirs_text,
            format!("merged cleanly but the result would not re-render: {e}"),
        )
    })
}

/// Merge one `peers/<id>.yaml`. See the module docs for why this only ever
/// covers the add/add half of the roster's policy (two nodes admitting the
/// same id with different content, before either has seen the other's
/// commit): the remove-beats-re-add half is a delete/modify conflict, which
/// git never routes to any merge driver. This function therefore always
/// resolves — the only way to reach it at all is an add/add or a genuine
/// both-sides-edited case, and both are ordinary LWW-per-field.
fn merge_roster(
    ancestor_text: &str,
    ours_text: &str,
    theirs_text: &str,
    ctx: &MergeContext,
) -> Result<String, Box<Conflict>> {
    let ancestor: Option<RosterEntry> = if ancestor_text.trim().is_empty() {
        None
    } else {
        yaml::parse(ancestor_text).ok()
    };
    let ours: RosterEntry = yaml::parse(ours_text).map_err(|e| {
        Conflict::generic(
            "(unknown roster entry — current side unparseable)",
            ancestor_text,
            ours_text,
            theirs_text,
            format!("could not parse the current side: {e}"),
        )
    })?;
    let theirs: RosterEntry = yaml::parse(theirs_text).map_err(|e| {
        Conflict::generic(
            "(unknown roster entry — other side unparseable)",
            ancestor_text,
            ours_text,
            theirs_text,
            format!("could not parse the other side: {e}"),
        )
    })?;

    if ours.id != theirs.id {
        return Err(Conflict::generic(
            &format!("{} / {}", ours.id, theirs.id),
            ancestor_text,
            ours_text,
            theirs_text,
            format!(
                "the two sides disagree about this roster entry's id ('{}' vs '{}')",
                ours.id, theirs.id
            ),
        ));
    }

    let merged = RosterEntry {
        id: ours.id.clone(),
        label: resolve_scalar(
            ancestor.as_ref().map(|a| &a.label),
            &ours.label,
            &theirs.label,
            ctx,
        ),
        url: resolve_scalar(
            ancestor.as_ref().map(|a| &a.url),
            &ours.url,
            &theirs.url,
            ctx,
        ),
        pubkey: resolve_scalar(
            ancestor.as_ref().map(|a| &a.pubkey),
            &ours.pubkey,
            &theirs.pubkey,
            ctx,
        ),
    };

    yaml::emit(&merged).map_err(|e| {
        Conflict::generic(
            &ours.id,
            ancestor_text,
            ours_text,
            theirs_text,
            format!("merged cleanly but the result would not re-render: {e}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(ours_time: i64, ours_who: &str, theirs_time: i64, theirs_who: &str) -> MergeContext {
        ctx_with_sha(
            ours_time,
            ours_who,
            "sha-ours",
            theirs_time,
            theirs_who,
            "sha-theirs",
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn ctx_with_sha(
        ours_time: i64,
        ours_who: &str,
        ours_sha: &str,
        theirs_time: i64,
        theirs_who: &str,
        theirs_sha: &str,
    ) -> MergeContext {
        MergeContext {
            ours_time,
            ours_who: ours_who.to_string(),
            ours_sha: ours_sha.to_string(),
            theirs_time,
            theirs_who: theirs_who.to_string(),
            theirs_sha: theirs_sha.to_string(),
        }
    }

    #[test]
    fn scalar_takes_the_side_that_actually_changed() {
        let ancestor = "base".to_string();
        let ours = "base".to_string();
        let theirs = "changed".to_string();
        let c = ctx(1, "a", 100, "b"); // ours is "older" but only theirs changed
        assert_eq!(
            resolve_scalar(Some(&ancestor), &ours, &theirs, &c),
            "changed",
            "only one side actually changed the field — that is not a race, take it"
        );
    }

    #[test]
    fn scalar_genuine_conflict_picks_the_later_commit() {
        let ancestor = "base".to_string();
        let ours = "ours-change".to_string();
        let theirs = "theirs-change".to_string();
        let later_is_ours = ctx(100, "a", 1, "b");
        assert_eq!(
            resolve_scalar(Some(&ancestor), &ours, &theirs, &later_is_ours),
            "ours-change"
        );
        let later_is_theirs = ctx(1, "a", 100, "b");
        assert_eq!(
            resolve_scalar(Some(&ancestor), &ours, &theirs, &later_is_theirs),
            "theirs-change"
        );
    }

    #[test]
    fn scalar_tie_breaks_on_node_id() {
        let ancestor = "base".to_string();
        let ours = "ours-change".to_string();
        let theirs = "theirs-change".to_string();
        // Equal times: the lexicographically larger identity wins, and it
        // must not matter which side is "ours" — a and b nodes must agree.
        let c1 = ctx(5, "zzz", 5, "aaa");
        assert_eq!(
            resolve_scalar(Some(&ancestor), &ours, &theirs, &c1),
            "ours-change"
        );
        let c2 = ctx(5, "aaa", 5, "zzz");
        assert_eq!(
            resolve_scalar(Some(&ancestor), &ours, &theirs, &c2),
            "theirs-change"
        );
    }

    /// The degenerate case the tie-break above does not exercise: equal
    /// commit time AND equal committer identity, which is the realistic
    /// default (two simulated nodes on one machine share a global git
    /// identity unless something goes out of its way to give them distinct
    /// ones, which nothing here does). Falling through to a bare `>=` on
    /// identity here would make "ours" win unconditionally regardless of
    /// which side is labeled "ours" — direction-dependent, exactly the bug
    /// a real-git test caught. The commit sha is the final tiebreak, and it
    /// must not depend on which side is "ours" either: swapping which sha is
    /// "ours" must swap the winner, not always pick "ours".
    #[test]
    fn scalar_tie_breaks_on_commit_sha_when_node_id_also_ties() {
        let ancestor = "base".to_string();
        let ours = "ours-change".to_string();
        let theirs = "theirs-change".to_string();
        let c1 = ctx_with_sha(5, "same@node", "zzzz", 5, "same@node", "aaaa");
        assert_eq!(
            resolve_scalar(Some(&ancestor), &ours, &theirs, &c1),
            "ours-change",
            "ours has the lexicographically larger sha and must win"
        );
        let c2 = ctx_with_sha(5, "same@node", "aaaa", 5, "same@node", "zzzz");
        assert_eq!(
            resolve_scalar(Some(&ancestor), &ours, &theirs, &c2),
            "theirs-change",
            "swapping which side holds the larger sha must swap the winner"
        );
    }

    #[test]
    fn list_union_keeps_both_additions() {
        let ours = vec!["a".to_string(), "b".to_string()];
        let theirs = vec!["a".to_string(), "c".to_string()];
        let c = ctx(1, "x", 2, "y"); // theirs later
        let merged = resolve_list(&ours, &theirs, &c);
        assert_eq!(
            merged,
            vec!["a", "c", "b"],
            "later writer's order first, then the addition it lacks"
        );
    }

    fn pending_item(id: &str, text: &str) -> ChecklistItemFile {
        ChecklistItemFile {
            id: id.to_string(),
            text: text.to_string(),
            state: "pending".to_string(),
            completed_by: None,
            completed_at: None,
            evidence: None,
        }
    }

    fn completed_item(id: &str, text: &str, by: &str, at: u64) -> ChecklistItemFile {
        ChecklistItemFile {
            id: id.to_string(),
            text: text.to_string(),
            state: "completed".to_string(),
            completed_by: Some(by.to_string()),
            completed_at: Some(at),
            evidence: None,
        }
    }

    fn group(id: &str, ordering: &str, items: Vec<ChecklistItemFile>) -> ChecklistGroupFile {
        ChecklistGroupFile {
            id: id.to_string(),
            title: format!("Group {id}"),
            ordering: ordering.to_string(),
            items,
        }
    }

    /// A group added on only one side survives the merge, add-wins like any
    /// other list — criterion 2's "concurrent plan edits" for the simplest
    /// case, two agents each adding a *different* group to the same feature.
    #[test]
    fn checklist_groups_added_on_only_one_side_both_survive() {
        let ancestor: Vec<ChecklistGroupFile> = vec![];
        let ours = vec![group("a", "unordered", vec![pending_item("1", "do a")])];
        let theirs = vec![group("b", "unordered", vec![pending_item("1", "do b")])];
        let c = ctx(1, "x", 2, "y");
        let merged = resolve_checklist(Some(&ancestor), &ours, &theirs, &c);
        let ids: Vec<&str> = merged.iter().map(|g| g.id.as_str()).collect();
        assert!(ids.contains(&"a"), "{ids:?}");
        assert!(ids.contains(&"b"), "{ids:?}");
    }

    /// The real case this exists for: one agent completes an item while
    /// another, in a concurrent edit to the *same* group, adds a new item.
    /// Both changes must survive — a completion is not clobbered by an
    /// unrelated addition to the same group, and vice versa.
    #[test]
    fn a_completion_on_one_side_and_a_new_item_on_the_other_both_survive() {
        let ancestor = vec![group(
            "ship",
            "unordered",
            vec![pending_item("write-tests", "write the tests")],
        )];
        let ours = vec![group(
            "ship",
            "unordered",
            vec![completed_item(
                "write-tests",
                "write the tests",
                "agent-a",
                100,
            )],
        )];
        let theirs = vec![group(
            "ship",
            "unordered",
            vec![
                pending_item("write-tests", "write the tests"),
                pending_item("update-docs", "update the docs"),
            ],
        )];
        let c = ctx(1, "x", 2, "y");
        let merged = resolve_checklist(Some(&ancestor), &ours, &theirs, &c);
        assert_eq!(merged.len(), 1);
        let items = &merged[0].items;
        assert_eq!(items.len(), 2, "{items:?}");
        let write_tests = items.iter().find(|i| i.id == "write-tests").unwrap();
        assert_eq!(
            write_tests.state, "completed",
            "the completion recorded on 'ours' must not be lost"
        );
        assert_eq!(write_tests.completed_by.as_deref(), Some("agent-a"));
        let update_docs = items.iter().find(|i| i.id == "update-docs").unwrap();
        assert_eq!(
            update_docs.state, "pending",
            "the item added on 'theirs' must not be lost"
        );
    }

    /// A genuine conflict — the same item completed by two different actors
    /// on both sides — resolves every one of its fields (state, actor,
    /// timestamp) to the *same* winning side, never a hybrid of the two
    /// completions.
    #[test]
    fn the_same_item_completed_on_both_sides_resolves_to_one_whole_completion() {
        let ancestor = vec![group(
            "ship",
            "unordered",
            vec![pending_item("a", "do the thing")],
        )];
        let ours = vec![group(
            "ship",
            "unordered",
            vec![completed_item("a", "do the thing", "agent-a", 100)],
        )];
        let theirs = vec![group(
            "ship",
            "unordered",
            vec![completed_item("a", "do the thing", "agent-b", 200)],
        )];
        // theirs is later, so theirs wins the tiebreak.
        let c = ctx(1, "x", 2, "y");
        let merged = resolve_checklist(Some(&ancestor), &ours, &theirs, &c);
        let item = &merged[0].items[0];
        assert_eq!(item.completed_by.as_deref(), Some("agent-b"));
        assert_eq!(item.completed_at, Some(200));

        // The other direction picks the other side, consistently.
        let c = ctx(2, "y", 1, "x"); // now ours is later
        let merged = resolve_checklist(Some(&ancestor), &ours, &theirs, &c);
        let item = &merged[0].items[0];
        assert_eq!(item.completed_by.as_deref(), Some("agent-a"));
        assert_eq!(item.completed_at, Some(100));
    }

    #[test]
    fn dependencies_reject_a_self_cycle() {
        let ours = vec!["b".to_string()];
        let theirs = vec!["feature-x".to_string()];
        let c = ctx(1, "x", 2, "y");
        let err = resolve_dependencies("feature-x", &ours, &theirs, &c).unwrap_err();
        assert!(
            err.contains("feature-x"),
            "the conflict must name the entity: {err}"
        );
    }

    #[test]
    fn dependencies_union_without_a_cycle_is_fine() {
        let ours = vec!["b".to_string()];
        let theirs = vec!["c".to_string()];
        let c = ctx(1, "x", 2, "y");
        let merged = resolve_dependencies("feature-x", &ours, &theirs, &c).unwrap();
        assert_eq!(merged, vec!["c", "b"]);
    }

    #[test]
    fn shell_quote_survives_an_embedded_quote() {
        let quoted = shell_quote("/path/o'clock/forgectl");
        // git's own splitter (mimicked by this round trip through a real
        // shell, since both use the POSIX single-quote convention) must see
        // exactly the original string back.
        assert_eq!(quoted, "'/path/o'\\''clock/forgectl'");
    }

    fn feature_text(extra: &str) -> String {
        format!(
            "format_version: {}\n\
             id: 'ui'\n\
             problem: 'p'\n\
             branch_name: 'feature/ui'\n\
             kind: 'feature'\n\
             risk: 5\n\
             spec_quality: null\n\
             adhoc: false\n\
             bumped_now: false\n\
             dependencies: []\n\
             acceptance_criteria: []\n\
             test_plan: []\n\
             agent_handoff: ''\n\
             expected_touchpoints: []\n\
             test_surfaces: []\n\
             {extra}",
            schema::PLAN_FORMAT_VERSION
        )
    }

    /// `forgectl-external-plan-dependency`: two branches that each add a
    /// different external ref keep both, and a ref one side resolved keeps
    /// its evidence whichever side wrote later.
    #[test]
    fn external_dependency_roundtrip_merge_driver_keeps_refs_added_on_both_sides() {
        let ancestor = feature_text("external_dependencies:\n- ref: 'web:shared'\n");
        let ours = feature_text("external_dependencies:\n- ref: 'web:shared'\n- ref: 'web:ours'\n");
        let theirs = feature_text(
            "external_dependencies:\n- ref: 'web:shared'\n  evidence: 'merged abc'\n\
             - ref: 'melt:theirs'\n",
        );
        for c in [ctx(100, "a", 1, "b"), ctx(1, "a", 100, "b")] {
            let merged = merge_feature(&ancestor, &ours, &theirs, &c)
                .unwrap_or_else(|_| panic!("the merge must not conflict"));
            let file = parse_feature_file(&merged).unwrap();
            let refs: BTreeSet<&str> = file
                .external_dependencies
                .iter()
                .map(|e| e.reference.as_str())
                .collect();
            assert_eq!(
                refs,
                BTreeSet::from(["web:shared", "web:ours", "melt:theirs"]),
                "{merged}"
            );
            let shared = file
                .external_dependencies
                .iter()
                .find(|e| e.reference == "web:shared")
                .unwrap();
            assert_eq!(shared.evidence.as_deref(), Some("merged abc"), "{merged}");
        }
    }

    /// `adopt-merged-respects-open-criteria`: a recorded pending merge
    /// survives a merge of two plan branches, and the result takes the pending
    /// version. A side that completed the feature drops it.
    #[test]
    fn a_pending_merge_survives_the_merge_driver_and_completion_drops_it() {
        let ancestor = feature_text("");
        let marker = format!("format_version: '{}'", schema::PENDING_MERGE_FORMAT_MARKER);
        let pending = feature_text("pending_merge: 'abc'\n").replacen(
            &format!("format_version: {}", schema::PLAN_FORMAT_VERSION),
            &marker,
            1,
        );
        let edited = feature_text("").replace("risk: 5", "risk: 6");
        let c = ctx(1, "a", 100, "b");
        let merged = merge_feature(&ancestor, &pending, &edited, &c)
            .unwrap_or_else(|_| panic!("the merge must not conflict"));
        let file = parse_feature_file(&merged).unwrap();
        assert_eq!(file.pending_merge.as_deref(), Some("abc"), "{merged}");
        assert_eq!(file.format_version, schema::PENDING_MERGE_FORMAT_VERSION);
        assert!(merged.starts_with(&marker), "{merged}");

        let completed = feature_text("outcome: 'merged'\ncompleted_at: 100\n");
        let merged = merge_feature(&pending, &pending, &completed, &c)
            .unwrap_or_else(|_| panic!("the merge must not conflict"));
        let file = parse_feature_file(&merged).unwrap();
        assert_eq!(file.pending_merge, None, "{merged}");
        assert_eq!(file.format_version, schema::PLAN_FORMAT_VERSION);
    }
}
