//! Batch landing, local half (`forgectl-merge-feature-lands-batch-local`).
//!
//! `batch-compose` merges an ordered list of finished features onto trunk as
//! one chain of `merge: <id>` commits and points `integration/<name>` at the
//! tip. `batch-record` binds one hand-run `gate-packages` or `gate-lane` line
//! to that tip.
//! `merge-feature --batch <name> --no-push` lands the whole batch: trunk moves
//! once, by compare-and-swap, to the tested commit, and every member is marked
//! merged in the same save. No member lands alone on the batch's evidence.
//!
//! The chain is the queue's composition ([`compose_chain`]). The ref move goes
//! through [`TrunkRef::promote`] and the landed record is an
//! [`AdmissionRecord`]: this module is the first caller of `forge_core::lanes`.
//!
//! `forgectl-batch-ci-through-flowd` adds the flowd half: `run-ci --batch`
//! ([`run_ci_batch`]) runs the CI command on the tip through flowd, with the
//! ledger line under the tip sha and the verdict on the batch record, and the
//! push path of `merge-feature --batch` sends flowd the tip as `head_sha`.

use crate::speculative_queue::{cas_disabled, compose_chain, crash_point, CrashPoint};
use forge_core::batches::{
    batch_branch, BatchEvidence, BatchMember, BatchRecord, BatchState, FLOWD_SOURCE,
};
use forge_core::lanes::{AdmissionRecord, TrunkRef};
use forge_core::{Database, FeatureStatus};

mod lane;

/// The checkout git commands run in: the project root.
pub fn repo_dir(db: &Database) -> Option<String> {
    db.config()
        .project_root
        .as_ref()
        .and_then(|p| p.to_str())
        .map(str::to_string)
}

fn resolve(rev: &str, dir: Option<&str>) -> Option<String> {
    let r = forge_git::run_in(
        "git",
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
        dir,
    );
    let sha = r.stdout.trim();
    (r.exit_ok && !sha.is_empty()).then(|| sha.to_string())
}

/// Build the batch `name` from `ids`, in order, and point `integration/<name>`
/// at its tip. Nothing is written when it refuses: the record is returned for
/// the caller to store, and the branch is the last thing this touches.
pub fn compose_batch(
    db: &Database,
    name: &str,
    ids: &[String],
    now: u64,
    dir: Option<&str>,
) -> Result<BatchRecord, String> {
    let branch = batch_branch(name);
    if name.trim().is_empty()
        || !forge_git::run_in("git", &["check-ref-format", "--branch", &branch], dir).exit_ok
    {
        return Err(format!(
            "{name}: not a usable batch name ({branch} is not a valid branch)"
        ));
    }
    if db.records_shared {
        forge_core::plan::schema::validate_entity_id("batch", name)?;
    }
    if db.features.contains_key(name) {
        return Err(format!(
            "{name}: is a feature id; a batch needs a name of its own"
        ));
    }
    if db
        .batch(name)
        .is_some_and(|b| b.state == BatchState::Landed)
    {
        return Err(format!("{name}: already landed; compose under a new name"));
    }
    if ids.is_empty() {
        return Err(format!(
            "{name}: names no member; pass --feature <id> for each"
        ));
    }
    let mut chain: Vec<(String, String)> = Vec::new();
    let mut members: Vec<BatchMember> = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        if ids[..index].contains(id) {
            return Err(format!("{id}: listed twice in batch {name}"));
        }
        let Some(f) = db.features.get(id) else {
            return Err(format!("{id}: unknown feature"));
        };
        if f.status.is_done() || f.status == FeatureStatus::MergedPendingCriteria {
            return Err(format!("{id}: already done ({:?})", f.status));
        }
        if f.draft {
            return Err(format!("{id}: is a draft (its branch has no commits)"));
        }
        if let Some(other) = db.live_batch_of(id).filter(|b| b.name != name) {
            return Err(format!("{id}: already in the live batch {}", other.name));
        }
        if db.queue_position(id).is_some() {
            return Err(format!(
                "{id}: is in the merge queue; a queued feature cannot join a batch"
            ));
        }
        for dep in &f.dependencies {
            let open = db.features.get(dep).is_none_or(|d| !d.status.is_done());
            if open && !ids[..index].contains(dep) {
                return Err(format!(
                    "{id}: depends on {dep}, which is open and not earlier in batch {name}"
                ));
            }
        }
        let Some(tip) = resolve(&f.branch_name, dir) else {
            return Err(format!("{id}: branch {} has no commit", f.branch_name));
        };
        if f.branch_sha.as_deref() != Some(tip.as_str()) {
            return Err(format!(
                "{id}: branch {} is at {tip}, but the plan last synced {}; run `forgectl sync-branch {id}` first",
                f.branch_name,
                f.branch_sha.as_deref().unwrap_or("nothing")
            ));
        }
        chain.push((id.clone(), tip.clone()));
        members.push(BatchMember {
            id: id.clone(),
            branch: f.branch_name.clone(),
            branch_sha: tip,
            position: index + 1,
            merge_commit: String::new(),
        });
    }
    let trunk = db.effective_default_branch().to_string();
    let Some(expected_trunk) = resolve(&trunk, dir) else {
        return Err(format!("could not resolve trunk '{trunk}'"));
    };
    let links = compose_chain(&expected_trunk, &chain, "merge: ", dir).map_err(|c| {
        format!(
            "{}: merge conflicts in batch {name}: {}",
            c.conflicting_feature,
            c.conflicting_paths.join(", ")
        )
    })?;
    for (member, (_, commit)) in members.iter_mut().zip(&links) {
        member.merge_commit = commit.clone();
    }
    let (tip_tree, tip_commit) = links.last().cloned().expect("a batch has a member");
    let set = forge_git::run_in(
        "git",
        &["update-ref", &format!("refs/heads/{branch}"), &tip_commit],
        dir,
    );
    if !set.exit_ok {
        return Err(format!(
            "could not point {branch} at {tip_commit}: {}",
            set.stderr.trim()
        ));
    }
    Ok(BatchRecord {
        name: name.to_string(),
        expected_trunk,
        tip_commit,
        tip_tree,
        state: BatchState::Composed,
        members,
        evidence: None,
        composed_at: now,
        landed: None,
        composer: None,
    })
}

/// One `gate-packages` or `gate-lane` line: its verdict and keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateLine {
    pub verdict: String,
    pub sha: String,
    pub tree: String,
    pub packages: Vec<String>,
    pub not_run: Vec<String>,
    /// The lane of a `gate-lane` line.
    pub lane: Option<String>,
}

fn list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// The last `gate-packages <verdict> key=value ...` line of `text`, as
/// `scripts/gate-packages.sh` writes it.
pub fn last_gate_line(text: &str) -> Option<GateLine> {
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("gate-packages "))?;
    let mut words = line.split_whitespace().skip(1);
    let verdict = words.next()?.to_string();
    let mut parsed = GateLine {
        verdict,
        sha: String::new(),
        tree: String::new(),
        packages: Vec::new(),
        not_run: Vec::new(),
        lane: None,
    };
    for word in words {
        match word.split_once('=') {
            Some(("sha", v)) => parsed.sha = v.to_string(),
            Some(("tree", v)) => parsed.tree = v.to_string(),
            Some(("packages", v)) => parsed.packages = list(v),
            Some(("not_run", v)) => parsed.not_run = list(v),
            _ => {}
        }
    }
    Some(parsed)
}

/// What `batch-record` did: whether it stored the line, and its answer.
pub struct RecordOutcome {
    pub stored: bool,
    pub result: Result<String, String>,
}

fn refuse(message: String) -> RecordOutcome {
    RecordOutcome {
        stored: false,
        result: Err(message),
    }
}

/// The checkout whose HEAD is `sha`, if any.
fn checkout_at(sha: &str, dir: Option<&str>) -> Option<String> {
    let r = forge_git::run_in("git", &["worktree", "list", "--porcelain"], dir);
    let mut path = None;
    for line in r.stdout.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p.to_string());
        } else if line.strip_prefix("HEAD ") == Some(sha) {
            return path;
        }
    }
    None
}

/// The packages trunk's selector chooses for the diff from trunk to the tip
/// must all be in `packages`. `Ok` when trunk has no selector.
fn check_packages(db: &Database, record: &BatchRecord, packages: &[String]) -> Result<(), String> {
    let dir = repo_dir(db);
    let trunk = db.effective_default_branch().to_string();
    let has_selector = forge_git::run_in(
        "git",
        &[
            "cat-file",
            "-e",
            &format!("{trunk}:ci/affected-packages.py"),
        ],
        dir.as_deref(),
    )
    .exit_ok;
    if !has_selector {
        return Ok(());
    }
    let Some(checkout) = checkout_at(&record.tip_commit, dir.as_deref()) else {
        return Err(format!(
            "no checkout is at the batch tip {}, so trunk's selector cannot be rerun: check out {} and record again",
            record.tip_commit,
            record.branch()
        ));
    };
    let expected =
        match crate::package_scope::expected_packages(&checkout, &trunk, &record.tip_commit) {
            Ok(Some(expected)) => expected,
            Ok(None) => return Ok(()),
            Err(why) => return Err(format!("trunk's selector could not be rerun: {why}")),
        };
    let recorded = forge_core::package_selection::PackageSelection {
        mode: "scoped".to_string(),
        reason: String::new(),
        selected: packages
            .iter()
            .map(|p| (p.clone(), "batch-record".to_string()))
            .collect(),
        skipped: Default::default(),
        symbol_selection: None,
    };
    forge_core::package_selection::verify_package_selection(&expected, &recorded)
}

/// Record the last `gate-packages` or `gate-lane` line of `text` for the tip of batch `name`.
pub fn record_batch_evidence(db: &mut Database, name: &str, text: &str, now: u64) -> RecordOutcome {
    let Some(record) = db.batch(name).cloned() else {
        return refuse(format!(
            "{name}: no batch of that name; run `forgectl batch-compose` first"
        ));
    };
    if record.state == BatchState::Landed {
        return refuse(format!("{name}: already landed"));
    }
    let lane_line = match lane::last_lane_line(text) {
        Ok(line) => line,
        Err(why) => return refuse(format!("{name}: {why}")),
    };
    let Some(line) = lane_line.or_else(|| last_gate_line(text)) else {
        return refuse(format!(
            "{name}: the evidence holds no `gate-packages` or `gate-lane` line"
        ));
    };
    if line.sha != record.tip_commit {
        return refuse(format!(
            "{name}: sha mismatch: the line names {}, the batch tip is {}",
            if line.sha.is_empty() {
                "no sha"
            } else {
                &line.sha
            },
            record.tip_commit
        ));
    }
    if line.tree != record.tip_tree {
        return refuse(format!(
            "{name}: tree mismatch: the line names {}, the batch tip tree is {}",
            if line.tree.is_empty() {
                "no tree"
            } else {
                &line.tree
            },
            record.tip_tree
        ));
    }
    if has_trust_policy(db) {
        return refuse(format!(
            "{name}: this project has an executor trust policy, and a hand-run record carries no execution receipt"
        ));
    }
    let evidence = BatchEvidence {
        verdict: line.verdict.clone(),
        sha: line.sha.clone(),
        tree: line.tree.clone(),
        packages: line.packages.clone(),
        not_run: line.not_run.clone(),
        source: "hand-run".to_string(),
        recorded_at: now,
        run_id: None,
        lane: line.lane.clone(),
    };
    if line.verdict != "pass" {
        let why = match line.verdict.as_str() {
            "refused" => format!(
                "{name}: the run was refused, so it did not run: not run: {}",
                if line.not_run.is_empty() {
                    "unnamed".to_string()
                } else {
                    line.not_run.join(", ")
                }
            ),
            other => format!("{name}: the run reads {other}, so the batch reads red"),
        };
        let mut stored = record;
        stored.evidence = Some(evidence);
        db.put_batch(stored);
        return RecordOutcome {
            stored: true,
            result: Err(why),
        };
    }
    if let Some(lane) = &line.lane {
        if let Err(why) = lane::check_lane(db, &record, lane) {
            return refuse(format!("{name}: {why}"));
        }
    } else if let Err(why) = check_packages(db, &record, &line.packages) {
        return refuse(format!("{name}: package selection mismatch: {why}"));
    }
    let mut stored = record;
    stored.evidence = Some(evidence);
    let tip = stored.tip_commit.clone();
    db.put_batch(stored);
    RecordOutcome {
        stored: true,
        result: Ok(format!(
            "{name}: recorded a hand-run pass for the batch tip {tip}"
        )),
    }
}

/// The worktree trunk is checked out in, if any.
fn trunk_checkout(trunk: &str, dir: Option<&str>) -> Option<String> {
    let r = forge_git::run_in("git", &["worktree", "list", "--porcelain"], dir);
    let mut path = None;
    let want = format!("branch refs/heads/{trunk}");
    for line in r.stdout.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p.to_string());
        } else if line == want {
            return path;
        }
    }
    None
}

/// Every reason batch `name` cannot land, one line each, in the words both
/// `check-merge-ready --batch` and `merge-feature --batch` print. Empty means
/// it may land.
pub fn batch_refusals(db: &Database, name: &str) -> Vec<String> {
    let dir = repo_dir(db);
    let dir = dir.as_deref();
    let Some(record) = db.batch(name) else {
        return vec![format!(
            "{name}: NOT ready — no-such-batch: run `forgectl batch-compose {name}` first"
        )];
    };
    if record.state == BatchState::Landed {
        return vec![format!("{name}: NOT ready — already-landed")];
    }
    let mut lines = Vec::new();
    let branch = record.branch();
    let at = resolve(&branch, dir);
    if at.as_deref() != Some(record.tip_commit.as_str()) {
        lines.push(format!(
            "{name}: NOT ready — batch-tip-moved: {branch} is at {}, the recorded tip is {}",
            at.as_deref().unwrap_or("nothing"),
            record.tip_commit
        ));
    }
    let trust_policy = has_trust_policy(db);
    if !record.is_green_under(trust_policy) {
        let why = match &record.evidence {
            None => "no evidence is recorded for the tip".to_string(),
            Some(_) if record.is_green() => {
                "this project has an executor trust policy, and only a flowd run counts, never a hand-run record".to_string()
            }
            Some(e) => format!("the recorded run reads {}", e.verdict),
        };
        let hint = if trust_policy {
            format!("run `forgectl run-ci {name} --batch`")
        } else {
            format!("run `forgectl run-ci {name} --batch`, or run the gate on {branch} and `forgectl batch-record {name} --evidence <file>`")
        };
        lines.push(format!(
            "{name}: NOT ready — batch-not-green: {why}; {hint}"
        ));
    }
    // Under a policy the receipts of the batch's own run on the tip stand in
    // for each member's (`forgectl-batch-ci-through-flowd`).
    if trust_policy {
        let blockers = forge_core::executor_trust::sha_blockers(db.config(), &record.tip_commit);
        if !blockers.is_empty() {
            lines.push(format!("{name}: NOT ready — {}", blockers.join(", ")));
        }
    }
    for member in &record.members {
        let mut reasons: Vec<String> = db
            .check_merge_ready_as_batch_member(&member.id)
            .into_iter()
            .map(str::to_string)
            .collect();
        if let Some(f) = db.features.get(&member.id) {
            let open = f.open_checklist_items().len();
            if open > 0 && !f.status.is_done() {
                reasons.push(format!("open-criteria: {open} open checklist item(s)"));
            }
        }
        if !reasons.is_empty() {
            lines.push(format!("{}: NOT ready — {}", member.id, reasons.join(", ")));
        }
    }
    for member in &record.members {
        let now = resolve(&member.branch, dir);
        if now.as_deref() != Some(member.branch_sha.as_str()) {
            lines.push(format!(
                "{name}: NOT ready — batch-member-moved: {} ({} is at {}, composed at {})",
                member.id,
                member.branch,
                now.as_deref().unwrap_or("nothing"),
                member.branch_sha
            ));
        }
    }
    let trunk = db.effective_default_branch().to_string();
    let current = resolve(&trunk, dir);
    if current.as_deref() != Some(record.expected_trunk.as_str()) {
        lines.push(format!(
            "{name}: NOT ready — {}",
            run_stale(
                &record.expected_trunk,
                current.as_deref().unwrap_or("nothing")
            )
        ));
    }
    if let Some(checkout) = trunk_checkout(&trunk, dir) {
        let status = forge_git::run_in(
            "git",
            &["status", "--porcelain", "--untracked-files=no"],
            Some(&checkout),
        );
        if !status.stdout.trim().is_empty() {
            lines.push(format!(
                "{name}: NOT ready — trunk-checkout-dirty: {checkout} has uncommitted changes to tracked files"
            ));
        }
    }
    lines
}

/// Whether the project has an executor trust policy. A policy file that
/// cannot be read counts as one, so the gate fails closed.
fn has_trust_policy(db: &Database) -> bool {
    db.config()
        .store_path
        .as_ref()
        .is_some_and(|store| !matches!(forge_core::executor_trust::read_policy(store), Ok(None)))
}

/// Why `run-ci --batch` refused, or why the run it started answered no verdict.
#[derive(Debug)]
pub enum BatchRunError {
    /// No run started: exit 6.
    Refused(String),
    /// The run could not be carried out.
    Failed(String),
}

/// The reason `run-ci --batch <name>` starts no run, if any: an unknown or
/// landed batch, a moved `integration/<name>`, or a trunk that is not the
/// expected trunk.
pub fn batch_run_refusal(db: &Database, name: &str) -> Option<String> {
    let dir = repo_dir(db);
    let dir = dir.as_deref();
    let Some(record) = db.batch(name) else {
        return Some(format!(
            "{name}: NOT ready — no-such-batch: run `forgectl batch-compose {name}` first"
        ));
    };
    if record.state == BatchState::Landed {
        return Some(format!("{name}: NOT ready — already-landed"));
    }
    let branch = record.branch();
    let at = resolve(&branch, dir);
    if at.as_deref() != Some(record.tip_commit.as_str()) {
        return Some(format!(
            "{name}: NOT ready — batch-tip-moved: {branch} is at {}, the recorded tip is {}",
            at.as_deref().unwrap_or("nothing"),
            record.tip_commit
        ));
    }
    let trunk = db.effective_default_branch().to_string();
    let current = resolve(&trunk, dir);
    if current.as_deref() != Some(record.expected_trunk.as_str()) {
        return Some(format!(
            "{name}: NOT ready — {}",
            run_stale(
                &record.expected_trunk,
                current.as_deref().unwrap_or("nothing")
            )
        ));
    }
    None
}

/// `run-ci --batch <name>`: run the project's CI command on the batch tip
/// through flowd, as `run-ci <id>` does for a branch. The ledger line is
/// written under the tip sha, and the verdict goes on the batch record.
pub fn run_ci_batch(
    db: &mut Database,
    name: &str,
    options: crate::CiOptions,
) -> Result<String, BatchRunError> {
    if let Some(why) = batch_run_refusal(db, name) {
        return Err(BatchRunError::Refused(why));
    }
    let record = db.batch(name).expect("batch_run_refusal found it");
    let subject = crate::BatchSubject {
        branch: record.branch(),
        tip: record.tip_commit.clone(),
        tree: record.tip_tree.clone(),
    };
    crate::run_ci_batch_with(db, name, &subject, options).map_err(BatchRunError::Failed)
}

/// Store a finished run's verdict on batch `name`: `pass` or `fail`, the tip
/// it ran on and the run id. A lost run is not a verdict, so it leaves the
/// record as it was. A red run leaves the batch composed: nothing is ejected.
pub(crate) fn store_run_verdict(
    db: &mut Database,
    name: &str,
    subject: &crate::BatchSubject,
    ci: &forge_ci::CiResult,
    run_id: Option<String>,
    now: u64,
) {
    if ci.interrupted {
        return;
    }
    let Some(mut record) = db.batch(name).cloned() else {
        return;
    };
    record.evidence = Some(BatchEvidence {
        verdict: if ci.green { "pass" } else { "fail" }.to_string(),
        sha: subject.tip.clone(),
        tree: subject.tree.clone(),
        packages: Vec::new(),
        not_run: Vec::new(),
        source: FLOWD_SOURCE.to_string(),
        recorded_at: now,
        run_id,
        lane: None,
    });
    db.put_batch(record);
}

fn run_stale(expected: &str, current: &str) -> String {
    format!(
        "run-stale: trunk moved under the tested batch (expected {expected}, current {current}); compose again"
    )
}

/// Why a landing stopped.
#[derive(Debug)]
pub enum LandError {
    /// Nothing changed.
    Refused(String),
}

/// Move trunk to the batch tip by compare-and-swap. The only write of the
/// landing before the save. A lost race refuses `run-stale` and moves nothing.
pub fn promote_batch(db: &Database, name: &str) -> Result<String, LandError> {
    let dir = repo_dir(db);
    let dir = dir.as_deref();
    let record = db
        .batch(name)
        .ok_or_else(|| LandError::Refused(format!("{name}: no batch of that name")))?;
    let trunk = db.effective_default_branch().to_string();
    let current = resolve(&trunk, dir).unwrap_or_default();
    let mut trunk_ref = TrunkRef { head: current };
    trunk_ref
        .promote(&record.expected_trunk, &record.tip_commit)
        .map_err(|lost| {
            LandError::Refused(format!(
                "{name}: NOT ready — {}",
                run_stale(&lost.expected, &lost.actual)
            ))
        })?;
    if crash_point() == CrashPoint::BeforePromotion {
        panic!("simulated crash before promotion");
    }
    let ref_name = format!("refs/heads/{trunk}");
    let mut args = vec!["update-ref", ref_name.as_str(), trunk_ref.head.as_str()];
    if !cas_disabled() {
        args.push(record.expected_trunk.as_str());
    }
    let moved = forge_git::run_in("git", &args, dir);
    if !moved.exit_ok {
        let now = resolve(&trunk, dir).unwrap_or_else(|| "nothing".to_string());
        return Err(LandError::Refused(format!(
            "{name}: NOT ready — {} ({})",
            run_stale(&record.expected_trunk, &now),
            moved.stderr.trim()
        )));
    }
    if crash_point() == CrashPoint::AfterPromotion {
        panic!("simulated crash after promotion");
    }
    follow_trunk(&trunk, &record.expected_trunk, &record.tip_commit, dir);
    Ok(record.tip_commit.clone())
}

/// Move the checkout that has trunk checked out from `from` to `to`, when its
/// index still holds `from`'s tree. A two-tree read-tree only moves files and
/// refuses to overwrite a local change.
fn follow_trunk(trunk: &str, from: &str, to: &str, dir: Option<&str>) {
    let Some(checkout) = trunk_checkout(trunk, dir) else {
        return;
    };
    let at_from = forge_git::run_in(
        "git",
        &["diff-index", "--cached", "--quiet", from],
        Some(&checkout),
    );
    if !at_from.exit_ok {
        return;
    }
    let r = forge_git::run_in("git", &["read-tree", "-m", "-u", from, to], Some(&checkout));
    if !r.exit_ok {
        eprintln!(
            "trunk moved to {to}, but {checkout} could not follow it: {}. Run `git reset --keep {to}` there.",
            r.stderr.trim()
        );
    }
}

/// Mark every member of batch `name` merged with its own merge commit, release
/// each claim, and record the admission. In memory: the caller saves it once.
/// Returns `(id, branch)` of each member, in order.
pub fn complete_batch(db: &mut Database, name: &str, new_trunk: &str) -> Vec<(String, String)> {
    let Some(mut record) = db.batch(name).cloned() else {
        return Vec::new();
    };
    let mut landed = Vec::new();
    for member in &record.members {
        if let Some(f) = db.features.get_mut(&member.id) {
            f.merge_commit = Some(member.merge_commit.clone());
            f.status = FeatureStatus::Merged;
            forge_core::release_claim(f);
        }
        // A member of a hosted queue's candidate is in the line until it lands (`crate::hosted_queue`).
        db.queue_remove(&member.id);
        landed.push((member.id.clone(), member.branch.clone()));
    }
    record.landed = Some(AdmissionRecord {
        expected_trunk: record.expected_trunk.clone(),
        new_trunk: new_trunk.to_string(),
        graph_version: 0,
        order: record.member_ids(),
        edges: Vec::new(),
        isolated_failures: Vec::new(),
    });
    record.state = BatchState::Landed;
    db.put_batch(record);
    landed
}

/// After a crash: a composed batch whose tip is on trunk landed and was not
/// saved, so complete it and delete its branches. A batch whose tip is not on
/// trunk is left as it is. Returns the member ids completed.
pub fn reconcile_batches(db: &mut Database) -> Vec<String> {
    let dir = repo_dir(db);
    let dir = dir.as_deref();
    let trunk = db.effective_default_branch().to_string();
    let mut names: Vec<String> = db
        .batches
        .values()
        .filter(|b| b.state == BatchState::Composed)
        .map(|b| b.name.clone())
        .collect();
    names.sort();
    let mut done = Vec::new();
    for name in names {
        let tip = db.batches[&name].tip_commit.clone();
        if !forge_git::run_in("git", &["merge-base", "--is-ancestor", &tip, &trunk], dir).exit_ok {
            continue;
        }
        let expected = db.batches[&name].expected_trunk.clone();
        follow_trunk(&trunk, &expected, &tip, dir);
        for (id, branch) in complete_batch(db, &name, &tip) {
            let _ = forge_git::git_branch_delete_freeing_worktree(&branch);
            done.push(id);
        }
        let _ = forge_git::run_in("git", &["branch", "-D", &batch_branch(&name)], dir);
    }
    done
}
