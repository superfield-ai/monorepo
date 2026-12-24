//! The serial queue of a hosted plan (`ctl-serial-queue-for-hosted-plan`): enter, leave, park, answer, compose the
//! candidate of a ticket, and say whether flowd passed it.
//!
//! A candidate is trunk plus the tickets ahead plus the ticket. It is stored as a batch record named
//! `queue-<ticket>`, so the run is the existing `forgectl run-ci queue-<ticket> --batch` and the landing is the
//! existing `merge-feature --batch`. This module composes and refuses. It never writes a verdict of its own:
//! [`adopt_tip_verdict`] and [`adopt_ledger_red`] copy one from flowd's run ledger, and [`adopt_attempt`] and
//! [`adopt_attempt_red`] take one from a protected attempt that `forge_core::attempt_proof` checked.
//!
//! Who merges the tickets is a [`CandidateComposer`]. [`PlainGit`] is `git merge-tree`. [`SharpProgram`] runs
//! `sharp`. The queue checks what a composer hands back ([`check_report`]) and trusts none.
//!
//! Status: implemented, compile only, untested. Every change here is to the database in memory, and the caller saves it once. The one exception is the branch
//! `integration/queue-<ticket>`, which moves first. A candidate whose save was refused is composed again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use forge_core::attempt_proof::{is_red, AttemptProof, AttemptRed};
use forge_core::batches::{batch_branch, BatchEvidence, BatchMember, BatchRecord, BatchState};
use forge_core::batches::{FLOWD_SOURCE, PLAIN_GIT};
use forge_core::bound::wire::LedgerVerdictLine;
use forge_core::hosted_plan::{HostedPlanError, HostedState};
use forge_core::lanes::{split_failed_batch, Fault, SplitOutcome, Verdict};
use forge_core::{hosted_plan, Database, FailedRun, ParkedTicket, QueueEntry, TermAnswer};

mod sharp_program;
pub use sharp_program::SharpProgram;

use crate::batch::BatchRunError;
use crate::ledger_adopt::{ledger_project, line_is_partial};

type Outcome<T> = Result<T, HostedPlanError>;

fn refused<T>(code: &'static str, detail: impl Into<String>) -> Outcome<T> {
    Err(HostedPlanError::refused(code, detail))
}

// --- The composer ---

/// One ticket to merge, at the commit it entered the line with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateMember {
    pub ticket: String,
    /// The full ref, such as `refs/heads/ticket/login`.
    pub branch_ref: String,
    pub head_oid: String,
}

/// What to compose: `members` in order, onto `trunk_oid`.
#[derive(Debug, Clone)]
pub struct CandidateRequest {
    pub repo: PathBuf,
    pub trunk_ref: String,
    pub trunk_oid: String,
    pub members: Vec<CandidateMember>,
    /// The answers agents gave, by term: the blob that settles the term's path.
    pub answers: BTreeMap<String, String>,
}

/// One conflict the composer cannot settle. `term` names the conflict itself, so the same one gets the same name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTerm {
    /// 64 lower case hex digits.
    pub term: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberOutcome {
    /// The candidate holds this ticket's commit.
    Merged,
    /// The candidate does not hold it: these conflicts need an answer first.
    Question { terms: Vec<OpenTerm> },
    /// The branch is not at `head_oid` any more. `None` when it is gone.
    Moved { observed_oid: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateReport {
    pub trunk_oid: String,
    /// The commit to test. `None` when no member merged.
    pub candidate_oid: Option<String>,
    /// One outcome for each member of the request, in its order.
    pub members: Vec<(String, MemberOutcome)>,
}

/// Merges tickets onto trunk. It writes objects and moves no ref. An unsettled conflict is an outcome, not an error.
pub trait CandidateComposer: Send + Sync {
    /// Its stable name. Each composer names a conflict in its own way, so an answer to one is unknown to another. The
    /// batch record keeps this name for whoever has to compose the same tickets again.
    fn name(&self) -> &'static str;

    fn compose(&self, request: &CandidateRequest) -> Result<CandidateReport, String>;
}

/// The composer ctl has today: `git merge-tree`, which settles what merges as text. A conflicted file with an answer
/// becomes the answer's blob.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlainGit;

fn git(repo: &Path, args: &[&str]) -> forge_git::CmdResult {
    forge_git::run_in("git", args, repo.to_str())
}

/// The commit `rev` names, or `None`.
fn commit_of(repo: &Path, rev: &str) -> Option<String> {
    let r = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    );
    let oid = r.stdout.trim();
    (r.exit_ok && !oid.is_empty()).then(|| oid.to_string())
}

fn holds(repo: &Path, tip: &str, commit: &str) -> bool {
    git(repo, &["merge-base", "--is-ancestor", commit, tip]).exit_ok
}

/// A merge as `git merge-tree -z` tells it: the tree, and for each conflicted path the lines `<mode> <oid> <stage>`.
fn merge_tree(
    repo: &Path,
    ours: &str,
    theirs: &str,
) -> Result<(String, BTreeMap<String, Vec<String>>), String> {
    let r = git(
        repo,
        &[
            "merge-tree",
            "--write-tree",
            "-z",
            "--no-messages",
            ours,
            theirs,
        ],
    );
    let mut fields = r.stdout.split('\0');
    let tree = fields.next().unwrap_or("").trim().to_string();
    if tree.len() != 40 || !tree.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("git merge-tree failed: {}", r.stderr.trim()));
    }
    let mut conflicts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for field in fields {
        if let Some((stage, path)) = field.split_once('\t') {
            conflicts
                .entry(path.to_string())
                .or_default()
                .push(stage.to_string());
        }
    }
    if !r.exit_ok && conflicts.is_empty() {
        return Err("git merge-tree reports a conflict and names no path".into());
    }
    Ok((tree, conflicts))
}

/// `tree` with each path of `settled` replaced by its blob, through an index of its own.
fn settle(repo: &Path, tree: &str, settled: &[(String, String, String)]) -> Result<String, String> {
    let git_dir = git(repo, &["rev-parse", "--absolute-git-dir"]);
    if !git_dir.exit_ok {
        return Err(git_dir.stderr.trim().to_string());
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let index = Path::new(git_dir.stdout.trim()).join(format!(
        "forgectl-queue-{}-{nanos}.index",
        std::process::id()
    ));
    let env = [(
        "GIT_INDEX_FILE".to_string(),
        index.to_string_lossy().to_string(),
    )];
    let run = |args: &[&str]| {
        let r = forge_git::run_in_env("git", args, repo.to_str(), &env);
        if r.exit_ok {
            Ok(r.stdout.trim().to_string())
        } else {
            Err(format!("git {}: {}", args[0], r.stderr.trim()))
        }
    };
    let done = (|| {
        run(&["read-tree", tree])?;
        for (mode, blob, path) in settled {
            run(&["update-index", "--add", "--cacheinfo", mode, blob, path])?;
        }
        run(&["write-tree"])
    })();
    let _ = std::fs::remove_file(&index);
    done
}

impl CandidateComposer for PlainGit {
    fn name(&self) -> &'static str {
        PLAIN_GIT
    }

    fn compose(&self, request: &CandidateRequest) -> Result<CandidateReport, String> {
        let repo = &request.repo;
        let mut tip = request.trunk_oid.clone();
        let mut members = Vec::new();
        for member in &request.members {
            let at = commit_of(repo, &member.branch_ref);
            if at.as_deref() != Some(member.head_oid.as_str()) {
                members.push((
                    member.ticket.clone(),
                    MemberOutcome::Moved { observed_oid: at },
                ));
                continue;
            }
            let (mut tree, conflicts) = merge_tree(repo, &tip, &member.head_oid)?;
            let mut terms = Vec::new();
            let mut settled = Vec::new();
            for (path, stages) in &conflicts {
                let mut key = vec![PLAIN_GIT.to_string(), path.clone()];
                key.extend(stages.iter().cloned());
                let term = forge_core::evidence_reuse::digest_lines(key);
                match request.answers.get(&term) {
                    Some(blob) => {
                        let mode = stages
                            .last()
                            .and_then(|s| s.split(' ').next())
                            .unwrap_or("100644");
                        settled.push((mode.to_string(), blob.clone(), path.clone()));
                    }
                    None => terms.push(OpenTerm {
                        term,
                        path: path.clone(),
                    }),
                }
            }
            if !terms.is_empty() {
                members.push((member.ticket.clone(), MemberOutcome::Question { terms }));
                continue;
            }
            if !settled.is_empty() {
                tree = settle(repo, &tree, &settled)?;
            }
            let message = format!("merge: {}", member.ticket);
            let made = git(
                repo,
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &tip,
                    "-p",
                    &member.head_oid,
                    "-m",
                    &message,
                ],
            );
            if !made.exit_ok {
                return Err(format!("git commit-tree failed: {}", made.stderr.trim()));
            }
            tip = made.stdout.trim().to_string();
            members.push((member.ticket.clone(), MemberOutcome::Merged));
        }
        let merged = members.iter().any(|(_, o)| *o == MemberOutcome::Merged);
        Ok(CandidateReport {
            trunk_oid: request.trunk_oid.clone(),
            candidate_oid: merged.then_some(tip),
            members,
        })
    }
}

/// Refuse a report that does not answer the request, or a candidate that leaves out trunk or a ticket it says it
/// merged. A ticket's branch is deleted once it lands, so a ticket the candidate does not hold would be lost work.
pub fn check_report(request: &CandidateRequest, report: &CandidateReport) -> Result<(), String> {
    let asked: Vec<&String> = request.members.iter().map(|m| &m.ticket).collect();
    let answered: Vec<&String> = report.members.iter().map(|(t, _)| t).collect();
    if report.trunk_oid != request.trunk_oid || asked != answered {
        return Err("the composer answered for another trunk or other tickets".into());
    }
    let merged: Vec<&CandidateMember> = request
        .members
        .iter()
        .zip(&report.members)
        .filter(|(_, (_, outcome))| *outcome == MemberOutcome::Merged)
        .map(|(member, _)| member)
        .collect();
    let Some(candidate) = &report.candidate_oid else {
        return if merged.is_empty() {
            Ok(())
        } else {
            Err("the composer merged tickets and named no candidate".into())
        };
    };
    if merged.is_empty() {
        return Err("the composer named a candidate and merged nothing".into());
    }
    if !holds(&request.repo, candidate, &request.trunk_oid) {
        return Err(format!("the candidate {candidate} does not hold trunk"));
    }
    match merged
        .iter()
        .find(|m| !holds(&request.repo, candidate, &m.head_oid))
    {
        Some(m) => Err(format!(
            "the candidate {candidate} does not hold ticket {} at {}",
            m.ticket, m.head_oid
        )),
        None => Ok(()),
    }
}

// --- The line ---

/// The name of the batch record that holds the candidate of `ticket`.
pub fn candidate_name(ticket: &str) -> String {
    format!("queue-{ticket}")
}

/// Put `ticket` in the line at `head`, which has to be its branch's tip now. Returns its position, from 1.
///
/// Entering again at the same commit changes nothing. Entering at a newer commit keeps the place in the line, and
/// takes a parked ticket back in: a new commit is a new chance to merge.
pub fn enter(db: &mut Database, ticket: &str, head: &str, by: &str, now: u64) -> Outcome<usize> {
    db.thaw_feature(ticket).map_err(HostedPlanError::Failed)?;
    let (_, shown) = hosted_plan::find(db, ticket)?;
    if shown.state == HostedState::Merged {
        return refused("ticket_merged", format!("ticket {ticket} is merged"));
    }
    crate::sync_branch(db, ticket)
        .map_err(|why| HostedPlanError::refused("branch_unreadable", why))?;
    let feature = &db.features[ticket];
    let branch = feature.branch_name.clone();
    if feature.status.is_done() {
        return refused("ticket_merged", format!("ticket {ticket} is merged"));
    }
    if feature.branch_sha.as_deref() != Some(head) {
        let at = feature.branch_sha.as_deref().unwrap_or("no commit");
        return refused(
            "branch_moved",
            format!("branch {branch} is at {at}, not at {head}"),
        );
    }
    if feature.draft {
        return refused(
            "ticket_has_no_work",
            format!("branch {branch} has no commit of its own"),
        );
    }
    let dependencies = feature.dependencies.clone();
    let ahead: Vec<&str> = db
        .merge_queue
        .iter()
        .map(|e| e.feature_id.as_str())
        .take_while(|id| *id != ticket)
        .collect();
    let open = |dep: &String| db.features.get(dep).is_none_or(|d| !d.status.is_done());
    if let Some(dep) = dependencies
        .iter()
        .find(|dep| open(dep) && !ahead.contains(&dep.as_str()))
    {
        return refused(
            "dependency_not_ahead",
            format!(
                "{ticket} depends on {dep}, which is neither merged nor ahead of it in the line"
            ),
        );
    }
    if let Some(batch) = db
        .batches
        .values()
        .filter(|b| b.state == BatchState::Composed && !b.name.starts_with("queue-"))
        .find(|b| b.members.iter().any(|m| m.id == ticket))
    {
        return refused(
            "ticket_in_batch",
            format!("{ticket} lands with the batch {}", batch.name),
        );
    }
    if let Some(parked) = db.parked.get(ticket) {
        if let Some(run) = parked
            .failed_run
            .as_ref()
            .filter(|_| parked.branch_sha == head)
        {
            // On another trunk the same commit is another candidate, so its run may end another way.
            let trunk = forge_git::git_head_sha(db.effective_default_branch());
            if trunk.as_deref().is_none_or(|now| now == run.trunk_oid) {
                return refused(
                    "run_failed",
                    format!(
                        "{}. Push a commit. Taking {ticket} out and entering it again composes the same candidate, and a service that files one run per candidate answers with the same failed run",
                        failed_text(ticket, run)
                    ),
                );
            }
        } else if parked.branch_sha == head {
            return refused(
                "question_open",
                format!(
                    "{ticket} waits for an answer on {}; answer it or push a commit",
                    parked.path
                ),
            );
        }
        db.parked.remove(ticket);
    }
    let known = db.queue_entry(ticket).is_some_and(|e| e.branch_sha == head);
    let position = db.queue_add(ticket, &branch, head, now);
    if let Some(entry) = db.queue_entry_mut(ticket).filter(|_| !known) {
        entry.entered_by = Some(by.to_string());
    }
    Ok(position)
}

/// Take `ticket` out of the line, or out of the parked ones, with the candidate that was its own.
pub fn leave(db: &mut Database, ticket: &str, dir: &Path) -> Outcome<()> {
    if db.queue_remove(ticket).is_none() && db.parked.remove(ticket).is_none() {
        return refused("not_in_queue", format!("{ticket} is not in the line"));
    }
    drop_candidate(db, ticket, dir);
    Ok(())
}

fn drop_candidate(db: &mut Database, ticket: &str, dir: &Path) {
    let name = candidate_name(ticket);
    if db
        .batch(&name)
        .is_some_and(|b| b.state == BatchState::Composed)
    {
        db.batches.remove(&name);
        let _ = git(dir, &["branch", "-D", &batch_branch(&name)]);
    }
}

/// Take `ticket` out of the line until `term` is answered. The tickets behind it move up. One that depends on it keeps its
/// place and has no candidate until `ticket` lands ([`hosted_plan::HostedQueueEntry::waits_for`]).
pub fn park(db: &mut Database, ticket: &str, term: &str, path: &str, now: u64) -> Outcome<()> {
    if db.parked.get(ticket).is_some_and(|p| p.term == term) {
        return Ok(());
    }
    let Some(entry) = db.queue_remove(ticket) else {
        return refused("not_in_queue", format!("{ticket} is not in the line"));
    };
    db.parked.insert(
        ticket.to_string(),
        ParkedTicket {
            ticket: ticket.to_string(),
            term: term.to_string(),
            path: path.to_string(),
            failed_run: None,
            branch: entry.branch,
            branch_sha: entry.branch_sha,
            entered_by: entry.entered_by,
            parked_at: now,
        },
    );
    Ok(())
}

fn failed_text(ticket: &str, run: &FailedRun) -> String {
    format!(
        "flowd's run {} of {ticket}'s candidate {} failed: {}",
        run.run_id, run.candidate_oid, run.detail
    )
}

/// Take `ticket` out of the line because the run of its own candidate failed. The tickets behind it move up, as after
/// [`park`]. `run` comes
/// from [`adopt_ledger_red`] or [`adopt_attempt_red`]. A candidate that holds another ticket is refused: its failure
/// names nobody until it is split.
pub fn park_failed(
    db: &mut Database,
    ticket: &str,
    run: &FailedRun,
    dir: &Path,
    now: u64,
) -> Outcome<()> {
    let name = candidate_name(ticket);
    let alone = db.batch(&name).is_some_and(|b| {
        b.tip_commit == run.candidate_oid && b.members.len() == 1 && b.members[0].id == ticket
    });
    if !alone {
        return refused(
            "failure_names_no_ticket",
            format!("the failed candidate of {ticket} is not {ticket} alone"),
        );
    }
    let Some(entry) = db.queue_remove(ticket) else {
        return refused("not_in_queue", format!("{ticket} is not in the line"));
    };
    db.parked.insert(
        ticket.to_string(),
        ParkedTicket {
            ticket: ticket.to_string(),
            term: String::new(),
            path: String::new(),
            failed_run: Some(run.clone()),
            branch: entry.branch,
            branch_sha: entry.branch_sha,
            entered_by: entry.entered_by,
            parked_at: now,
        },
    );
    drop_candidate(db, ticket, dir);
    Ok(())
}

/// Keep the answer to `term`, for this ticket and for the next one that meets the same term, and put the ticket back
/// at the end of the line.
pub fn answer(
    db: &mut Database,
    ticket: &str,
    term: &str,
    blob: &str,
    member: &str,
    dir: &Path,
    now: u64,
) -> Outcome<()> {
    let Some(parked) = db.parked.get(ticket).filter(|p| p.term == term).cloned() else {
        if db
            .answers
            .get(term)
            .is_some_and(|a| a.ticket == ticket && a.resolution_blob == blob)
        {
            return Ok(());
        }
        return refused(
            "no_such_question",
            format!("{ticket} has no open question {term}"),
        );
    };
    let kind = git(dir, &["cat-file", "-t", blob]);
    if kind.stdout.trim() != "blob" {
        return refused(
            "resolution_missing",
            format!("{blob} is not a blob in this repository; push it first"),
        );
    }
    db.answers.insert(
        term.to_string(),
        TermAnswer {
            term: term.to_string(),
            path: parked.path,
            resolution_blob: blob.to_string(),
            ticket: ticket.to_string(),
            member: member.to_string(),
            answered_at: now,
        },
    );
    db.parked.remove(ticket);
    db.queue_add(ticket, &parked.branch, &parked.branch_sha, now);
    if let Some(entry) = db.queue_entry_mut(ticket) {
        entry.entered_by = parked.entered_by;
    }
    Ok(())
}

/// What one composition did to the line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Composed {
    /// The candidate's batch name. `None` when `ticket` itself is not in one.
    pub name: Option<String>,
    /// Tickets this composition parked.
    pub parked: Vec<String>,
    /// Tickets that left the line because their branch moved. Their agents enter them again.
    pub moved: Vec<String>,
}

/// Compose the candidate of `ticket`: trunk, the tickets ahead of it in the line, then it.
///
/// A ticket with an unsettled conflict is parked, and one whose branch moved leaves the line. A ticket whose
/// dependency is not in the candidate is left out of it and stays in the line. The candidate that is already there
/// is kept, with its evidence, while trunk and the tickets are the same.
pub fn compose(
    db: &mut Database,
    composer: &dyn CandidateComposer,
    ticket: &str,
    dir: &Path,
    now: u64,
) -> Outcome<Composed> {
    hosted_plan::require_shared_records(db)?;
    let mut done = Composed::default();
    if db.queue_position(ticket).is_none() {
        return match db.parked.get(ticket) {
            Some(ParkedTicket {
                failed_run: Some(run),
                ..
            }) => refused("run_failed", failed_text(ticket, run)),
            Some(p) => refused(
                "question_open",
                format!("{ticket} waits for an answer on {}", p.path),
            ),
            None => refused("not_in_queue", format!("{ticket} is not in the line")),
        };
    }
    let name = candidate_name(ticket);
    if db.features.contains_key(&name) {
        return refused("candidate_name_taken", format!("{name} is a ticket"));
    }
    let trunk = db.effective_default_branch().to_string();
    let Some(trunk_oid) = commit_of(dir, &format!("refs/heads/{trunk}")) else {
        return refused("no_trunk", format!("branch {trunk} has no commit"));
    };
    // A ticket that falls away can take its dependents with it, so this runs until nothing more does.
    loop {
        let Some(at) = db.queue_position(ticket) else {
            return Ok(done);
        };
        let through: Vec<QueueEntry> = db.merge_queue[..at].to_vec();
        let mut taken: Vec<QueueEntry> = Vec::new();
        for entry in through {
            let ahead: Vec<&QueueEntry> = taken.iter().collect();
            let missing = hosted_plan::missing_dependency(db, &entry.feature_id, &ahead);
            match missing {
                Some(dep) if entry.feature_id == ticket => {
                    let detail =
                        format!("{ticket} depends on {dep}, which is not in its candidate");
                    // The parked ticket and the moved one still have to be saved, so this is an answer.
                    if done == Composed::default() {
                        return refused("dependency_not_ahead", detail);
                    }
                    return Ok(done);
                }
                Some(_) => {}
                None => taken.push(entry),
            }
        }
        let live = db.batch(&name).filter(|b| b.state == BatchState::Composed);
        let same = live.is_some_and(|b| {
            b.expected_trunk == trunk_oid
                && b.members.len() == taken.len()
                && b.members
                    .iter()
                    .zip(&taken)
                    .all(|(m, e)| m.id == e.feature_id && m.branch_sha == e.branch_sha)
                && commit_of(dir, &b.branch()).as_deref() == Some(b.tip_commit.as_str())
        });
        let unmoved = |e: &QueueEntry| {
            commit_of(dir, &format!("refs/heads/{}", e.branch)).as_deref() == Some(&e.branch_sha)
        };
        if same && taken.iter().all(unmoved) {
            done.name = Some(name);
            return Ok(done);
        }
        let request = request_for(db, dir, &trunk, &trunk_oid, &taken);
        let report = composer
            .compose(&request)
            .and_then(|report| check_report(&request, &report).map(|()| report))
            .map_err(|why| HostedPlanError::refused("composition_failed", why))?;
        let mut fell_away = false;
        for (id, outcome) in &report.members {
            match outcome {
                MemberOutcome::Merged => {}
                MemberOutcome::Question { terms } => {
                    let Some(first) = terms.first() else {
                        return refused(
                            "composition_failed",
                            format!("{id} has a question with no term"),
                        );
                    };
                    park(db, id, &first.term, &first.path, now)?;
                    done.parked.push(id.clone());
                    fell_away = true;
                }
                MemberOutcome::Moved { .. } => {
                    db.queue_remove(id);
                    done.moved.push(id.clone());
                    fell_away = true;
                }
            }
        }
        if fell_away {
            continue;
        }
        let Some(candidate) = report.candidate_oid else {
            return Ok(done);
        };
        let maker = composer.name();
        let record = record_of(db, &name, &request, &taken, &candidate, maker, dir, now)?;
        db.put_batch(record);
        done.name = Some(name);
        return Ok(done);
    }
}

/// The request that merges `taken` onto `trunk_oid`, with every answer the plan keeps.
fn request_for(
    db: &Database,
    dir: &Path,
    trunk: &str,
    trunk_oid: &str,
    taken: &[QueueEntry],
) -> CandidateRequest {
    CandidateRequest {
        repo: dir.to_path_buf(),
        trunk_ref: format!("refs/heads/{trunk}"),
        trunk_oid: trunk_oid.to_string(),
        members: taken
            .iter()
            .map(|e| CandidateMember {
                ticket: e.feature_id.clone(),
                branch_ref: format!("refs/heads/{}", e.branch),
                head_oid: e.branch_sha.clone(),
            })
            .collect(),
        answers: db
            .answers
            .values()
            .map(|a| (a.term.clone(), a.resolution_blob.clone()))
            .collect(),
    }
}

/// The batch record of a candidate, with `integration/<name>` moved to it. It holds no evidence.
#[allow(clippy::too_many_arguments)]
fn record_of(
    db: &Database,
    name: &str,
    request: &CandidateRequest,
    taken: &[QueueEntry],
    candidate: &str,
    composer: &str,
    dir: &Path,
    now: u64,
) -> Outcome<BatchRecord> {
    if db
        .batch(name)
        .is_some_and(|b| b.state == BatchState::Landed)
    {
        return refused("candidate_name_taken", format!("{name} already landed"));
    }
    let failed = |r: forge_git::CmdResult| HostedPlanError::Failed(r.stderr.trim().to_string());
    let tree = git(dir, &["rev-parse", &format!("{candidate}^{{tree}}")]);
    if !tree.exit_ok {
        return Err(failed(tree));
    }
    let range = format!("{}..{candidate}", request.trunk_oid);
    let chain = git(dir, &["rev-list", "--first-parent", "--reverse", &range]);
    let chain: Vec<&str> = chain.stdout.split_whitespace().collect();
    let members = taken
        .iter()
        .enumerate()
        .map(|(i, entry)| BatchMember {
            id: entry.feature_id.clone(),
            branch: entry.branch.clone(),
            branch_sha: entry.branch_sha.clone(),
            position: i + 1,
            // One commit for each ticket is the chain a composer usually makes. Any other shape landed them at once.
            merge_commit: if chain.len() == taken.len() {
                chain[i].to_string()
            } else {
                candidate.to_string()
            },
        })
        .collect();
    let branch = format!("refs/heads/{}", batch_branch(name));
    let moved = git(dir, &["update-ref", &branch, candidate]);
    if !moved.exit_ok {
        return Err(failed(moved));
    }
    Ok(BatchRecord {
        name: name.to_string(),
        expected_trunk: request.trunk_oid.clone(),
        tip_commit: candidate.to_string(),
        tip_tree: tree.stdout.trim().to_string(),
        state: BatchState::Composed,
        members,
        evidence: None,
        composed_at: now,
        landed: None,
        composer: (composer != PLAIN_GIT).then(|| composer.to_string()),
    })
}

// --- The evidence ---

/// Take flowd's verdict on the tip of batch `name` from flowd's own run ledger, or refuse.
///
/// The plan's record is not enough: anyone who can write the plan can write a pass into it. flowd's ledger is what
/// `merge-feature` with a push already demands.
pub fn adopt_tip_verdict(db: &mut Database, name: &str, now: u64) -> Outcome<()> {
    let record = recorded(db, name)?;
    let not_green = |why: String| {
        refused(
            "candidate_not_green",
            format!("{why}; run `forgectl run-ci {name} --batch`"),
        )
    };
    let Some(line) = ledger_line(db, &record)? else {
        return not_green(format!(
            "flowd ran nothing on {} under this workflow",
            record.tip_commit
        ));
    };
    if line.exit_code != Some(0) || line.stopped_by.is_some() {
        return not_green(format!(
            "flowd's run {} on {} did not pass",
            line.run_id, record.tip_commit
        ));
    }
    if record.is_green_under(true) {
        return Ok(());
    }
    if line_is_partial(line.workflow_source.as_deref()) {
        return not_green(format!(
            "flowd's run {} was one part of a run, and no whole run is recorded",
            line.run_id
        ));
    }
    keep_verdict(db, record, "pass", line.run_id, now);
    Ok(())
}

/// Take the failure of batch `name`'s tip from flowd's own run ledger, or refuse. A run that was stopped, or whose command
/// could not run, judged nothing.
pub fn adopt_ledger_red(db: &mut Database, name: &str, now: u64) -> Outcome<FailedRun> {
    let record = recorded(db, name)?;
    let line = ledger_line(db, &record)?.filter(|line| line.stopped_by.is_none());
    let Some((line, code)) = line.and_then(|l| l.exit_code.map(|code| (l, code))) else {
        return refused(
            "candidate_not_red",
            format!("flowd ended no run on {}", record.tip_commit),
        );
    };
    if !is_red(code) {
        return refused(
            "candidate_not_red",
            format!(
                "flowd's run {} ended with exit code {code}, which fails no check",
                line.run_id
            ),
        );
    }
    let run = failed_run(&record, line.run_id.clone(), format!("exit code {code}"));
    keep_verdict(db, record, "fail", line.run_id, now);
    Ok(run)
}

/// Keep what a protected attempt proved about batch `name`'s tip. The proof is flowd's, read by ctl itself.
pub fn adopt_attempt(db: &mut Database, name: &str, proof: &AttemptProof, now: u64) -> Outcome<()> {
    let record = recorded(db, name)?;
    if proof.source_oid() != record.tip_commit {
        return refused("candidate_not_green", "the attempt passed another commit");
    }
    keep_verdict(db, record, "pass", proof.execution_id().to_string(), now);
    Ok(())
}

/// Keep that a protected attempt failed batch `name`'s tip.
pub fn adopt_attempt_red(
    db: &mut Database,
    name: &str,
    red: &AttemptRed,
    now: u64,
) -> Outcome<FailedRun> {
    let record = recorded(db, name)?;
    if red.source_oid() != record.tip_commit {
        return refused("candidate_not_red", "the attempt failed another commit");
    }
    let id = red.execution_id().to_string();
    let detail = format!(
        "step {} ended with exit code {}",
        red.step(),
        red.exit_code()
    );
    let run = failed_run(&record, id.clone(), detail);
    keep_verdict(db, record, "fail", id, now);
    Ok(run)
}

fn recorded(db: &Database, name: &str) -> Outcome<BatchRecord> {
    match db.batch(name) {
        Some(record) => Ok(record.clone()),
        None => refused("no_candidate", format!("there is no candidate {name}")),
    }
}

fn failed_run(record: &BatchRecord, run_id: String, detail: String) -> FailedRun {
    FailedRun {
        candidate_oid: record.tip_commit.clone(),
        trunk_oid: record.expected_trunk.clone(),
        run_id,
        detail,
    }
}

fn keep_verdict(
    db: &mut Database,
    mut record: BatchRecord,
    verdict: &str,
    run_id: String,
    now: u64,
) {
    record.evidence = Some(BatchEvidence {
        verdict: verdict.into(),
        sha: record.tip_commit.clone(),
        tree: record.tip_tree.clone(),
        packages: Vec::new(),
        not_run: Vec::new(),
        source: FLOWD_SOURCE.into(),
        recorded_at: now,
        run_id: Some(run_id),
        lane: None,
    });
    db.put_batch(record);
}

/// The line flowd's v1 ledger holds for the record's tip under this project's workflow. `None` when it holds none.
fn ledger_line(db: &Database, record: &BatchRecord) -> Outcome<Option<LedgerVerdictLine>> {
    let config = db.config();
    let unavailable = |why: String| {
        Err(HostedPlanError::Refused {
            code: "evidence_unavailable",
            detail: format!(
                "flowd's verdict on {} cannot be read: {why}",
                record.tip_commit
            ),
            retryable: true,
        })
    };
    if !config.is_flowd_v1() || !config.flowd_socket.is_set() {
        return unavailable("this node names no flowd.socket to ask".into());
    }
    let socket = config.flowd_socket.value.clone();
    let hash = config.ci_cost_workflow_hash();
    let project = ledger_project(db);
    forge_ci::lazy_spawn::ensure_flowd_reachable(&socket);
    let caller = "forgectl hosted queue";
    let answer =
        forge_core::bound::ledger_verdict(&socket, &project, &record.tip_commit, &hash, caller);
    match answer {
        Ok(Some(answer)) => Ok(answer.matched),
        Ok(None) => unavailable("this flowd does not know the request".into()),
        Err(e) => unavailable(e.to_string()),
    }
}

/// Whether the candidate still holds what the line holds: each of its tickets is in the line, at the same commit and
/// in the same order. A ticket that left or was parked may not land.
pub fn still_in_line(db: &Database, record: &BatchRecord) -> bool {
    let mut from = 0;
    record.members.iter().all(|m| {
        let at = db.merge_queue[from..]
            .iter()
            .position(|e| e.feature_id == m.id && e.branch_sha == m.branch_sha);
        at.is_some_and(|at| {
            from += at + 1;
            true
        })
    })
}

// --- The split ---

/// Split the failed candidate of `ticket` within `budget` fresh flowd runs (`ctl-failed-batch-split-wired`).
///
/// [`split_failed_batch`] chooses each subset. Each one is composed on the same trunk and run through
/// [`crate::batch::run_ci_batch`], so flowd's ledger holds its verdict. A subset that is a prefix of the candidate is
/// the candidate of its last ticket and is stored as that, so what passed can be admitted with no other run. A ticket
/// the split finds at fault leaves the line. One it could not judge stays. Nothing lands here.
///
/// `composer` has to be the one that made the candidate. Another one merges the same tickets into another tree, and it
/// does not know the answers the line holds, so its runs would say nothing about this failure.
///
/// The caller saves `db` once. The runs are long, so another writer may be first to a record, and that save is
/// refused by name.
pub fn split_failed(
    db: &mut Database,
    composer: &dyn CandidateComposer,
    ticket: &str,
    budget: u32,
    options: crate::CiOptions,
    dir: &Path,
    now: u64,
) -> Outcome<SplitOutcome> {
    hosted_plan::require_shared_records(db)?;
    let name = candidate_name(ticket);
    let Some(failed) = db
        .batch(&name)
        .filter(|b| b.state == BatchState::Composed)
        .cloned()
    else {
        return refused("no_candidate", format!("{ticket} has no candidate"));
    };
    let red = failed.evidence.as_ref().is_some_and(|e| {
        e.verdict == "fail" && e.source == FLOWD_SOURCE && e.sha == failed.tip_commit
    });
    if !red {
        return refused(
            "candidate_not_red",
            format!("flowd recorded no failed run of {name}; there is nothing to split"),
        );
    }
    if failed.composer() != composer.name() {
        return refused(
            "candidate_composer_differs",
            format!(
                "{} composed {name}, and this split would compose with {}; split with the same composer",
                failed.composer(),
                composer.name()
            ),
        );
    }
    if !still_in_line(db, &failed) {
        return refused(
            "line_changed",
            format!("a ticket of this candidate left the line or moved; compose {ticket} again"),
        );
    }
    if let Some(why) = crate::batch::batch_run_refusal(db, &name) {
        return refused("candidate_not_ready", why);
    }
    let ids = failed.member_ids();
    let outcome = split_failed_batch(&ids, budget, |subset| {
        match run_subset(db, composer, &failed, subset, options, dir, now) {
            Ok(verdict) => verdict,
            Err(why) => {
                eprintln!("queue-split: {} is not judged: {why}", subset.join(", "));
                Verdict::Unresolved
            }
        }
    });
    for fault in &outcome.faults {
        if let Fault::Interaction { member, .. } | Fault::Individual { member } = fault {
            db.queue_remove(member);
            drop_candidate(db, member, dir);
        }
    }
    Ok(outcome)
}

/// Compose `subset` of the failed candidate on its trunk and run it. Only a verdict flowd gave this very commit
/// counts. Everything else is unresolved.
fn run_subset(
    db: &mut Database,
    composer: &dyn CandidateComposer,
    failed: &BatchRecord,
    subset: &[String],
    options: crate::CiOptions,
    dir: &Path,
    now: u64,
) -> Result<Verdict, String> {
    let ids = failed.member_ids();
    let last = subset.last().ok_or("the subset is empty")?;
    let prefix = ids.starts_with(subset);
    let name = if prefix {
        candidate_name(last)
    } else {
        format!("queue-split-{last}")
    };
    if db.features.contains_key(&name) {
        return Err(format!("{name} is a ticket"));
    }
    let taken: Vec<QueueEntry> = db
        .merge_queue
        .iter()
        .filter(|e| subset.contains(&e.feature_id))
        .cloned()
        .collect();
    let trunk = db.effective_default_branch().to_string();
    let request = request_for(db, dir, &trunk, &failed.expected_trunk, &taken);
    let report = composer.compose(&request)?;
    check_report(&request, &report)?;
    if let Some((id, _)) = report
        .members
        .iter()
        .find(|(_, outcome)| *outcome != MemberOutcome::Merged)
    {
        return Err(format!("{id} does not merge in this subset"));
    }
    let candidate = report.candidate_oid.ok_or("nothing merged")?;
    let maker = composer.name();
    let record = record_of(db, &name, &request, &taken, &candidate, maker, dir, now)
        .map_err(|e| e.to_string())?;
    db.put_batch(record);
    let ran = crate::batch::run_ci_batch(db, &name, options);
    let evidence = db.batch(&name).and_then(|b| b.evidence.clone());
    if !prefix {
        db.batches.remove(&name);
        let _ = git(dir, &["branch", "-D", &batch_branch(&name)]);
    }
    match evidence.filter(|e| e.source == FLOWD_SOURCE && e.sha == candidate) {
        Some(e) if e.verdict == "pass" => Ok(Verdict::Pass),
        Some(e) if e.verdict == "fail" => Ok(Verdict::Fail),
        _ => Err(match ran {
            Ok(said) => format!("the run left no verdict: {said}"),
            Err(BatchRunError::Refused(why) | BatchRunError::Failed(why)) => why,
        }),
    }
}
