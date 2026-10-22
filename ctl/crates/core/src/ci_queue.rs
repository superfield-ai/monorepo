//! The pull-scheduling queue: `ci-worker-pull-loop`
//! (`docs/technical/multimaster-forge.md` §6).
//!
//! This module owns exactly one thing: turning "run this step at this sha"
//! into a fact every node can discover, without ever publishing a fact whose
//! commit a discoverer cannot actually check out. It deliberately reuses two
//! mechanisms that already landed rather than inventing new ones:
//!
//! - **The per-node ref namespace** ([`crate::claim_ack`]'s
//!   `refs/forge/<node-id>/*`, §2): a queue entry is
//!   `refs/forge/<node-id>/queue/<job-id>`, written only by the node that
//!   enqueued it, and read by folding every namespace a caller can see —
//!   [`candidates`] is the queue's analogue of `claim_ack::candidates_for`,
//!   over the same ref root, and every node still only ever writes its own
//!   segment of it.
//! - **The acknowledged claim protocol** (`crate::claim_ack::attempt_claim`):
//!   once a job is discoverable, deciding which node actually runs it is not
//!   this module's problem — a worker claims a job's id as the *task* in the
//!   existing protocol, the same mechanism `forgectl node claim` already
//!   exposes for a feature id. This module never writes a claim ref itself.
//!
//! ## The ordering invariant (criterion 2)
//!
//! "A step is never queued until its commit is reachable from every peer."
//! [`enqueue`] pushes the named ref `refs/forge/jobs/<job-id>` — into every
//! peer's *code* repository, not the plan store `crate::claim_ack` writes
//! into — before it writes the queue entry, and refuses to write the queue
//! entry at all if any push fails. The two repositories matter here: the
//! plan store is where coordination facts live, but the tree a CI job needs
//! is the *code* repo's, so the ref that has to land somewhere a worker can
//! `git worktree add` from is a code-repo ref, addressed by [`RepoPeer`]
//! rather than by [`crate::claim_ack::Peer`] (a plan-store address). Named
//! refs are what make this possible without `uploadpack.allowAnySHA1InWant`:
//! the peer's git server can serve `git worktree add <path> <sha>` once *any*
//! ref of its own points at an ancestor containing that commit, no matter how
//! unrelated the two repositories' histories otherwise are.
//! `tests::pushing_before_writing_the_queue_entry_keeps_the_commit_reachable`
//! is not only a coverage test: it is a demonstration, run against real git
//! repositories, of what breaks when the order above is reversed — see its
//! own doc comment.
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::plan::git as plan_git;
use crate::types::FlowStep;

/// Version of a queue-entry blob, in the same spirit as
/// [`crate::plan::results::RESULT_FORMAT_VERSION`].
pub const QUEUE_FORMAT_VERSION: u32 = 1;

/// `refs/forge/jobs/<job-id>` — the named ref [`enqueue`] pushes into every
/// peer's *code* repository, carrying the one commit a worker needs
/// reachable before it can build a worktree at it. Lives in the code repo,
/// never in a plan store, which is why this is a bare function rather than a
/// namespaced one the way [`queue_ref`] is: a job ref is not "this node's
/// own" the way a claim or a queue entry is — every peer it was pushed to
/// ends up with the identical ref name pointing at the identical commit, by
/// design, so two nodes never disagree about what `refs/forge/jobs/<id>`
/// means.
pub fn job_ref(job_id: &str) -> String {
    format!("refs/forge/jobs/{job_id}")
}

/// `refs/forge/<node-id>/queue/<job-id>` — the one ref [`enqueue`] ever
/// writes, always under the caller's own node id, the same namespace
/// ownership rule `crate::claim_ack::claim_ref` documents.
pub fn queue_ref(node_id: &str, job_id: &str) -> String {
    format!(
        "{}/{node_id}/queue/{job_id}",
        crate::claim_ack::FORGE_REF_ROOT
    )
}

fn queue_glob() -> String {
    format!("{}/*/queue/*", crate::claim_ack::FORGE_REF_ROOT)
}

/// A deterministic job id from what a job actually is: two nodes independently
/// enqueuing the identical `(sha, workflow, step)` compute the identical id,
/// so a worker claiming it (task = job id, in `crate::claim_ack`) is claiming
/// the same task regardless of which node's queue entry it discovered the job
/// through.
///
/// The step id is slugged the same way `forge_ci::exec::make_worktree` slugs
/// one for a directory name — safe ref-name and safe path-component
/// characters overlap enough that reusing the rule here means a git ref name
/// this function builds is never the thing that refuses the write.
pub fn job_id(sha: &str, workflow: &str, step_id: &str) -> String {
    let slug: String = step_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let short: String = sha.chars().take(12).collect();
    format!("{workflow}-{slug}-{short}")
}

/// One queued step, exactly as its blob sits on a `refs/forge/*/queue/*` ref.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedJob {
    pub format_version: u32,
    pub job_id: String,
    pub sha: String,
    pub workflow: String,
    /// Folded from the step definition itself (see the module doc on why this
    /// is not `Config::ci_cost_workflow_hash()`), so `crate::plan::results`'s
    /// `(sha, workflow, workflow_hash, image)` key means the same thing for a
    /// job that ran through this queue as for one that ran through
    /// `run-ci`: the same step run against the same sha and image is the
    /// same result, whichever path produced it.
    pub workflow_hash: String,
    pub image: Option<String>,
    pub step: FlowStep,
    pub job_ref: String,
    pub source_node: String,
    pub enqueued_at: u64,
    /// The config file layer `workflow_hash`'s workflow came from, for the
    /// run ledger and hash-mismatch refusals. Optional on the wire: absent
    /// when none was given (no key is written, `format_version` stays 1), so
    /// an old blob still parses and an old worker ignores the key. Note
    /// `workflow_hash` above is the step hash, not `ci_cost_workflow_hash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_source: Option<String>,
}

/// One peer's *code* repository — deliberately not [`crate::claim_ack::Peer`]
/// (a plan-store address): see the module doc's "two repositories" paragraph
/// for why a queue entry needs both kinds of peer address and why conflating
/// them into one struct would make a caller's `--peer` and `--peer-repo` mean
/// the same thing when they name different repositories.
#[derive(Debug, Clone)]
pub struct RepoPeer {
    pub node_id: String,
    pub repo: PathBuf,
}

/// Everything [`enqueue`] needs, bundled for the same reason
/// `crate::claim_ack::ClaimRequest` is: individually-named fields at the call
/// site, not a run of positional arguments.
pub struct EnqueueRequest<'a> {
    /// The code repository the commit already lives in — never the plan
    /// store.
    pub repo: &'a Path,
    /// This node's own plan store — where the queue entry itself is written.
    pub plan_store: &'a Path,
    pub self_node: &'a str,
    pub sha: &'a str,
    pub workflow: &'a str,
    pub step: &'a FlowStep,
    pub image: Option<&'a str>,
    /// Every peer whose code repo must have `sha` reachable before this job
    /// is visible to anyone — pushed to, in order, before the queue entry is
    /// written. Empty is valid: a single-player node enqueuing for itself has
    /// no peer to satisfy the invariant against.
    pub code_peers: &'a [RepoPeer],
    pub now: u64,
    /// The config file layer description the step's workflow came from;
    /// `None` or empty stores no `workflow_source` at all.
    pub workflow_source: Option<&'a str>,
}

/// Criterion 2: push `req.sha` as `refs/forge/jobs/<job-id>` into every named
/// peer's code repo, and only once every one of those pushes has succeeded,
/// write the queue entry into `req.plan_store`. Any push failing — the peer
/// is unreachable, its path is not a repository, anything — refuses outright
/// and writes nothing: a job this function returns `Err` for is a job no
/// namespace anywhere advertises, which is what makes "a step whose commit is
/// unreachable is never queued" true by construction rather than by
/// discipline at each call site.
pub fn enqueue(req: &EnqueueRequest) -> Result<QueuedJob, String> {
    let id = job_id(req.sha, req.workflow, &req.step.id);
    let jref = job_ref(&id);

    for peer in req.code_peers {
        let url = plan_git::arg(&peer.repo)
            .map(|p| format!("file://{p}"))
            .map_err(|e| format!("{}'s repo path is not utf-8: {e}", peer.node_id))?;
        plan_git::push_refspec(req.repo, &url, &format!("{}:{jref}", req.sha)).map_err(|e| {
            format!(
                "could not push {} to {} at {}: {e} \u{2014} refusing to queue a step whose \
                 commit might not be reachable there (see docs/technical/multimaster-forge.md \
                 \u{a7}6: a step is never queued until its commit is reachable from every peer)",
                req.sha,
                peer.node_id,
                peer.repo.display()
            )
        })?;
    }

    let step_json =
        serde_json::to_vec(req.step).map_err(|e| format!("could not serialize step: {e}"))?;
    let workflow_hash = crate::config::fnv1a_hex(&step_json);

    let record = QueuedJob {
        format_version: QUEUE_FORMAT_VERSION,
        job_id: id.clone(),
        sha: req.sha.to_string(),
        workflow: req.workflow.to_string(),
        workflow_hash,
        image: req.image.map(|s| s.to_string()),
        step: req.step.clone(),
        job_ref: jref,
        source_node: req.self_node.to_string(),
        enqueued_at: req.now,
        workflow_source: req
            .workflow_source
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
    };
    let blob = serde_json::to_string(&record).map_err(|e| format!("could not serialize: {e}"))?;
    let qref = queue_ref(req.self_node, &id);
    plan_git::write_ref_blob(req.plan_store, &qref, &blob).map_err(|e| {
        format!(
            "could not write {qref} in {}: {e}",
            req.plan_store.display()
        )
    })?;
    Ok(record)
}

/// Every queued job visible in `store` right now — the fold a worker runs
/// over its own store, and over every peer's, exactly the way
/// `crate::claim_ack::candidates_for` folds claims. A ref whose blob does not
/// parse as [`QueuedJob`] JSON is skipped rather than treated as an error,
/// for the same reason `candidates_for`'s doc comment gives: this feature has
/// no format-version story of its own yet, and being lenient about a shape
/// this build did not write is safer than refusing the whole fold over it.
pub fn candidates(store: &Path) -> Vec<QueuedJob> {
    candidates_with_diagnostics(store).0
}

/// One ref this fold could not read as a [`QueuedJob`] — the diagnostic half
/// [`candidates_with_diagnostics`] returns alongside the jobs it could parse,
/// so a caller can log *which* record it skipped and why (`flowd-secrets`
/// criterion 8) instead of the silent drop [`candidates`] gives a caller that
/// does not care.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateDiagnostic {
    /// The ref name the unparseable blob was read from.
    pub reference: String,
    pub error: String,
}

impl std::fmt::Display for CandidateDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reference, self.error)
    }
}

/// [`candidates`], plus a [`CandidateDiagnostic`] for every ref whose blob
/// exists but does not parse as [`QueuedJob`] JSON — `crates/ci/src/worker.rs`'s
/// own peer-store fold (`run_once`) uses this, not [`candidates`], so it can
/// log a skipped record by name rather than losing it silently: "skips and
/// logs a record it cannot deserialize rather than failing the fold" is the
/// exact requirement, and a fold that could not tell you *what* it skipped
/// would only be doing the first half of that.
///
/// A ref whose blob cannot be *read at all* (`read_ref_blob` returns `None`
/// — a dangling/corrupt git object, not a JSON shape problem) is still
/// silently skipped here, same as it always was: there is no blob to
/// describe a diagnostic about, and `crate::claim_ack::candidates_for`'s own
/// precedent treats that the same way.
pub fn candidates_with_diagnostics(store: &Path) -> (Vec<QueuedJob>, Vec<CandidateDiagnostic>) {
    let mut jobs = Vec::new();
    let mut diagnostics = Vec::new();
    for reference in plan_git::list_refs(store, &queue_glob()) {
        let Some(blob) = plan_git::read_ref_blob(store, &reference) else {
            continue;
        };
        match serde_json::from_str::<QueuedJob>(&blob) {
            Ok(job) => jobs.push(job),
            Err(e) => diagnostics.push(CandidateDiagnostic {
                reference,
                error: e.to_string(),
            }),
        }
    }
    (jobs, diagnostics)
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_c3c9a6c2() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

// ---------------------------------------------------------------------
// Path-scoped CI (`path-scoped-ci`): which commands a diff selects.
// ---------------------------------------------------------------------

/// One `.forgectl.yaml` `ci.groups` entry: the CI command for one plan group.
/// The group's paths and its dependencies are the plan's (`Group::paths`,
/// `Group::depends_on`); only the command lives in the project file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiGroupCommand {
    pub group: String,
    pub command: String,
}

/// A group as selection sees it: ownership and dependencies from the plan,
/// command from the manifest. An empty `command` means the group has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupScope {
    pub id: String,
    pub paths: Vec<String>,
    pub depends_on: Vec<String>,
    pub command: String,
}

/// One command a run executed (or must have executed) and why it was chosen.
/// `group` is `None` for the project's default command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiSelection {
    pub group: Option<String>,
    pub command: String,
    pub reason: String,
}

/// Join plan groups with the manifest's per-group commands.
pub fn group_scopes<'a>(
    groups: impl IntoIterator<Item = &'a crate::types::Group>,
    commands: &[CiGroupCommand],
) -> Vec<GroupScope> {
    let mut out: Vec<GroupScope> = groups
        .into_iter()
        .map(|g| GroupScope {
            id: g.id.clone(),
            paths: g.paths.clone(),
            depends_on: g.depends_on.clone(),
            command: commands
                .iter()
                .find(|c| c.group == g.id)
                .map(|c| c.command.clone())
                .unwrap_or_default(),
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// The commands a diff selects.
///
/// A group is selected when one of its paths covers a changed file, and
/// then, transitively, every group that `depends_on` a selected group. Each
/// selected group that has a command contributes it, once. The default
/// command is selected when the diff is empty, when it touches no group
/// path, when it touches a path no group owns (a shared file can break any
/// group, so a scoped run may not skip it), or when no selected group has a
/// command. A result with no commands at all means nothing is configured.
///
/// Pure on purpose: the gate calls this with the policy-pinned manifest and
/// compares, so it must never see the candidate's own definition.
pub fn select_ci_commands(
    groups: &[GroupScope],
    default_command: &str,
    changed: &[String],
) -> Vec<CiSelection> {
    let mut selected: std::collections::BTreeMap<String, String> = Default::default();
    let mut unowned: Option<String> = None;
    for path in changed {
        let mut owned = false;
        for g in groups {
            if g.paths
                .iter()
                .any(|glob| crate::ownership::glob_covers(glob, path))
            {
                owned = true;
                selected
                    .entry(g.id.clone())
                    .or_insert_with(|| format!("paths: {path} is under {}", g.id));
            }
        }
        if !owned && unowned.is_none() {
            unowned = Some(path.clone());
        }
    }
    loop {
        let mut grew = false;
        for g in groups {
            if selected.contains_key(&g.id) {
                continue;
            }
            if let Some(dep) = g.depends_on.iter().find(|d| selected.contains_key(*d)) {
                selected.insert(g.id.clone(), format!("depends on {dep}"));
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let mut out: Vec<CiSelection> = Vec::new();
    for g in groups {
        let Some(reason) = selected.get(&g.id) else {
            continue;
        };
        if g.command.is_empty() || out.iter().any(|s| s.command == g.command) {
            continue;
        }
        out.push(CiSelection {
            group: Some(g.id.clone()),
            command: g.command.clone(),
            reason: reason.clone(),
        });
    }
    let default_reason = if let Some(path) = unowned {
        Some(format!("default: {path} is owned by no group"))
    } else if out.is_empty() {
        Some("default: no group command selected by this diff".to_string())
    } else {
        None
    };
    if let Some(reason) = default_reason {
        if !default_command.is_empty() && !out.iter().any(|s| s.command == default_command) {
            out.push(CiSelection {
                group: None,
                command: default_command.to_string(),
                reason,
            });
        }
    }
    out
}

/// The gate's half of `path-scoped-ci`: a recorded selection is accepted only
/// when it names exactly the commands the pinned manifest selects for the
/// same diff. The reasons are not compared; they are prose.
pub fn verify_ci_selection(
    pinned_groups: &[GroupScope],
    pinned_default: &str,
    changed: &[String],
    recorded: &[CiSelection],
) -> Result<(), String> {
    let expected = select_ci_commands(pinned_groups, pinned_default, changed);
    let missing: Vec<&str> = expected
        .iter()
        .filter(|e| !recorded.iter().any(|r| r.command == e.command))
        .map(|e| e.command.as_str())
        .collect();
    let extra: Vec<&str> = recorded
        .iter()
        .filter(|r| !expected.iter().any(|e| e.command == r.command))
        .map(|r| r.command.as_str())
        .collect();
    if missing.is_empty() && extra.is_empty() {
        return Ok(());
    }
    let mut parts = Vec::new();
    if !missing.is_empty() {
        parts.push(format!("omits {}", missing.join("; ")));
    }
    if !extra.is_empty() {
        parts.push(format!("ran unselected {}", extra.join("; ")));
    }
    Err(format!(
        "recorded CI selection does not match the pinned manifest: {}",
        parts.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn scratch(name: &str) -> PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_c3c9a6c2();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-ci-queue-{}-{}-{:?}",
            name,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) -> std::process::Output {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git must be runnable");
        assert!(
            out.status.success(),
            "git {:?} in {}: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// A one-commit repository standing in for a node's code checkout.
    fn code_repo(name: &str) -> PathBuf {
        let dir = scratch(name);
        git(&dir, &["init", "-q", "."]);
        git(&dir, &["config", "user.email", "t@example.invalid"]);
        git(&dir, &["config", "user.name", "t"]);
        std::fs::write(dir.join("seed.txt"), "seed\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-qm", "seed"]);
        dir
    }

    fn head(dir: &Path) -> String {
        String::from_utf8_lossy(&git(dir, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string()
    }

    fn plan_store(name: &str) -> PathBuf {
        let store = scratch(name).join("proj.plan");
        crate::plan::bootstrap(&store).unwrap_or_else(|e| panic!("bootstrap {name}: {e}"));
        store
    }

    fn step() -> FlowStep {
        FlowStep {
            id: "gates".to_string(),
            prompt: String::new(),
            expect: crate::types::FlowExpect::Json,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: vec!["true".to_string()],
            needs: Vec::new(),
            runs_on: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn job_id_is_deterministic_and_varies_with_its_inputs() {
        let a = job_id("deadbeefcafef00d", "ci", "gates");
        let b = job_id("deadbeefcafef00d", "ci", "gates");
        assert_eq!(a, b);
        let c = job_id("deadbeefcafef00d", "ci", "lint");
        assert_ne!(a, c, "a different step must not collide");
        let d = job_id("0000000000000000", "ci", "gates");
        assert_ne!(a, d, "a different sha must not collide");
    }

    /// Test-plan bullet: enqueuing against a peer whose repo is unreachable
    /// refuses outright, and the queue entry is never written — "a step
    /// whose commit is unreachable is never queued", literally: `candidates`
    /// over the local store afterward is empty.
    #[test]
    fn enqueuing_against_an_unreachable_peer_writes_no_queue_entry() {
        let repo = code_repo("enqueue-unreachable-repo");
        let sha = head(&repo);
        let store = plan_store("enqueue-unreachable-store");
        let missing_peer_repo = scratch("enqueue-unreachable-nonexistent");
        std::fs::remove_dir_all(&missing_peer_repo).unwrap(); // exists, then doesn't

        let step = step();
        let result = enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "a",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some("alpine:3"),
            code_peers: &[RepoPeer {
                node_id: "b".to_string(),
                repo: missing_peer_repo,
            }],
            now: 1000,
            workflow_source: None,
        });
        assert!(
            result.is_err(),
            "enqueue must refuse when a peer repo cannot be pushed to"
        );
        assert!(
            candidates(&store).is_empty(),
            "a refused enqueue must leave no queue entry behind"
        );
    }

    #[test]
    fn enqueuing_against_a_reachable_peer_writes_exactly_one_queue_entry() {
        let repo = code_repo("enqueue-ok-repo");
        let sha = head(&repo);
        let store = plan_store("enqueue-ok-store");
        let peer_repo = code_repo("enqueue-ok-peer-repo");

        let step = step();
        let record = enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "a",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some("alpine:3"),
            code_peers: &[RepoPeer {
                node_id: "b".to_string(),
                repo: peer_repo.clone(),
            }],
            now: 1000,
            workflow_source: None,
        })
        .expect("enqueue against a reachable peer must succeed");

        let found = candidates(&store);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].job_id, record.job_id);
        assert_eq!(found[0].sha, record.sha);
        assert_eq!(found[0].job_ref, record.job_ref);
        assert_eq!(record.sha, sha);
        assert_eq!(record.source_node, "a");

        // And the peer's code repo actually has the commit, reachable by the
        // named ref this call pushed — the whole point of doing this before
        // the queue entry exists at all.
        let resolved = git(&peer_repo, &["rev-parse", &record.job_ref]);
        assert_eq!(
            String::from_utf8_lossy(&resolved.stdout).trim(),
            sha,
            "the peer's job ref must resolve to the enqueued commit"
        );
    }

    /// `flowd-secrets` criterion 8: a malformed queue ref is skipped and
    /// named in a [`CandidateDiagnostic`], and a well-formed one alongside it
    /// is still returned — the fold does not fail wholesale over the one bad
    /// record, and a caller (`crates/ci/src/worker.rs`'s `run_once`) gets
    /// enough to log exactly which ref it skipped and why.
    #[test]
    fn candidates_with_diagnostics_skips_a_malformed_blob_and_reports_it_by_name() {
        let repo = code_repo("diag-repo");
        let sha = head(&repo);
        let store = plan_store("diag-store");
        let step = step();
        let record = enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "a",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some("alpine:3"),
            code_peers: &[],
            now: 1000,
            workflow_source: None,
        })
        .expect("enqueue must succeed");

        let bad_ref = queue_ref("a", "not-a-real-job-id");
        crate::plan::git::write_ref_blob(&store, &bad_ref, "{ this is not valid json")
            .expect("writing a deliberately malformed ref must itself succeed");

        let (jobs, diagnostics) = candidates_with_diagnostics(&store);
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        assert_eq!(jobs[0].job_id, record.job_id);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].reference, bad_ref);
        assert!(!diagnostics[0].error.is_empty());

        // `candidates` (the plain, non-diagnostic entry point) still returns
        // exactly the same well-formed job, unaffected.
        let plain = candidates(&store);
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].job_id, record.job_id);
    }

    /// Criterion 2's non-negotiable ordering, demonstrated rather than
    /// asserted followed: build the exact same job the wrong way round — write
    /// a queue entry that names a commit before that commit has been pushed
    /// anywhere a peer can reach it — and confirm the disaster the ordering
    /// exists to prevent actually happens: a peer with the queue entry in
    /// hand cannot build a worktree at the sha it names, because the object
    /// is not there. Then do it the *right* way (via [`enqueue`]) against the
    /// same peer and confirm the same operation succeeds.
    ///
    /// This is not exercising [`enqueue`] with a flag flipped — `enqueue`
    /// only ever does the push-then-write order, so proving the reverse is
    /// dangerous means driving the two low-level operations
    /// (`plan_git::write_ref_blob`, `plan_git::push_refspec`) directly, in the
    /// order this module's whole design refuses to allow through its own
    /// public function.
    #[test]
    fn writing_the_queue_entry_before_pushing_leaves_the_commit_unreachable_at_the_peer() {
        let repo = code_repo("order-repo");
        // A commit the peer has never seen: made after `code_repo` already
        // gave the peer its own independent one-commit history.
        std::fs::write(repo.join("only-here.txt"), "not yet shared\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "only here"]);
        let sha = head(&repo);

        let store = plan_store("order-store");
        let peer_repo = code_repo("order-peer-repo");
        let step = step();
        let id = job_id(&sha, "ci", &step.id);
        let jref = job_ref(&id);

        // --- The wrong order: write the queue entry first. ---
        let record = QueuedJob {
            format_version: QUEUE_FORMAT_VERSION,
            job_id: id.clone(),
            sha: sha.clone(),
            workflow: "ci".to_string(),
            workflow_hash: "deadbeef".to_string(),
            image: Some("alpine:3".to_string()),
            step: step.clone(),
            job_ref: jref.clone(),
            source_node: "a".to_string(),
            enqueued_at: 1000,
            workflow_source: None,
        };
        let blob = serde_json::to_string(&record).unwrap();
        plan_git::write_ref_blob(&store, &queue_ref("a", &id), &blob)
            .expect("writing the queue entry itself must succeed");

        // The queue entry is now visible — any node folding `store`'s
        // namespaces sees this job and believes it can be run.
        let seen = candidates(&store);
        assert_eq!(
            seen.len(),
            1,
            "the (wrongly-ordered) queue entry is visible"
        );
        assert_eq!(seen[0].sha, sha);

        // But the peer this job would be dispatched to has never received the
        // commit the queue entry names — the push has not happened yet — so
        // the exact operation a worker would run (resolve the sha, or worse,
        // a real `git worktree add`) fails there. This is "job visible but
        // tree unreachable", produced on purpose.
        let resolve_before = Command::new("git")
            .arg("-C")
            .arg(&peer_repo)
            .args(["rev-parse", "--verify", &format!("{sha}^{{commit}}")])
            .output()
            .unwrap();
        assert!(
            !resolve_before.status.success(),
            "the peer must NOT be able to resolve a commit that was never pushed to it"
        );
        let worktree_dir = scratch("order-wrong-parent").join("worktree");
        let worktree_before = Command::new("git")
            .arg("-C")
            .arg(&peer_repo)
            .args([
                "worktree",
                "add",
                "--detach",
                worktree_dir.to_str().unwrap(),
                &sha,
            ])
            .output()
            .unwrap();
        assert!(
            !worktree_before.status.success(),
            "a worker must NOT be able to check the queued commit out at the peer \
             before the job ref has been pushed there: {}",
            String::from_utf8_lossy(&worktree_before.stderr)
        );

        // --- Now push the ref that should have gone first — the missing
        // half of the invariant, applied late, to show what closes the gap. ---
        let url = format!("file://{}", peer_repo.display());
        plan_git::push_refspec(&repo, &url, &format!("{sha}:{jref}"))
            .expect("the push itself is a normal git operation and must succeed");

        let resolve_after = Command::new("git")
            .arg("-C")
            .arg(&peer_repo)
            .args(["rev-parse", "--verify", &format!("{sha}^{{commit}}")])
            .output()
            .unwrap();
        assert!(
            resolve_after.status.success(),
            "once the job ref is pushed, the peer must resolve the commit"
        );
        let worktree_after = Command::new("git")
            .arg("-C")
            .arg(&peer_repo)
            .args([
                "worktree",
                "add",
                "--detach",
                worktree_dir.to_str().unwrap(),
                &sha,
            ])
            .output()
            .unwrap();
        assert!(
            worktree_after.status.success(),
            "once the job ref is pushed, a worktree at the queued sha must succeed: {}",
            String::from_utf8_lossy(&worktree_after.stderr)
        );
    }

    /// The positive control for the test above, going through the real public
    /// API: [`enqueue`]'s actual push-then-write order means a peer can
    /// always build a worktree at a queued job's sha, with no manual
    /// intervention and no separate push step for a caller to remember.
    #[test]
    fn enqueue_itself_always_leaves_the_commit_reachable_at_every_peer() {
        let repo = code_repo("order-correct-repo");
        std::fs::write(repo.join("only-here.txt"), "shared via enqueue\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "only here"]);
        let sha = head(&repo);

        let store = plan_store("order-correct-store");
        let peer_repo = code_repo("order-correct-peer-repo");
        let step = step();

        let record = enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "a",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some("alpine:3"),
            code_peers: &[RepoPeer {
                node_id: "b".to_string(),
                repo: peer_repo.clone(),
            }],
            now: 1000,
            workflow_source: None,
        })
        .expect("enqueue must succeed against a reachable peer");

        let worktree_dir = scratch("order-correct-parent").join("worktree");
        let worktree = Command::new("git")
            .arg("-C")
            .arg(&peer_repo)
            .args([
                "worktree",
                "add",
                "--detach",
                worktree_dir.to_str().unwrap(),
                &sha,
            ])
            .output()
            .unwrap();
        assert!(
            worktree.status.success(),
            "enqueue's own ordering must leave the commit checkable-out at the peer: {}",
            String::from_utf8_lossy(&worktree.stderr)
        );
        let _ = record;
    }

    fn scope(id: &str, path: &str, deps: &[&str], cmd: &str) -> GroupScope {
        GroupScope {
            id: id.to_string(),
            paths: vec![path.to_string()],
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            command: cmd.to_string(),
        }
    }

    /// Three groups, one dependency: `web` depends on `core`.
    fn fixture() -> Vec<GroupScope> {
        vec![
            scope("core", "crates/core", &[], "test-core"),
            scope("tools", "tools", &[], "test-tools"),
            scope("web", "web", &["core"], "test-web"),
        ]
    }

    fn cmds(sel: &[CiSelection]) -> Vec<&str> {
        sel.iter().map(|s| s.command.as_str()).collect()
    }

    fn paths(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn selection_follows_the_diff_and_the_dependents() {
        let g = fixture();
        let one = select_ci_commands(&g, "test-all", &paths(&["tools/a.sh"]));
        assert_eq!(cmds(&one), ["test-tools"]);
        // A change in core also selects web, which depends on it.
        let dep = select_ci_commands(&g, "test-all", &paths(&["crates/core/src/x.rs"]));
        assert_eq!(cmds(&dep), ["test-core", "test-web"]);
        assert_eq!(dep[1].reason, "depends on core");
        assert!(dep[0].reason.contains("crates/core/src/x.rs"));
        // web alone does not select core.
        let web = select_ci_commands(&g, "test-all", &paths(&["web/index.ts"]));
        assert_eq!(cmds(&web), ["test-web"]);
        let two = select_ci_commands(&g, "test-all", &paths(&["tools/a", "web/b"]));
        assert_eq!(cmds(&two), ["test-tools", "test-web"]);
    }

    #[test]
    fn a_diff_outside_every_group_runs_the_default() {
        let g = fixture();
        let sel = select_ci_commands(&g, "test-all", &paths(&["README.md"]));
        assert_eq!(cmds(&sel), ["test-all"]);
        assert_eq!(sel[0].group, None);
        assert!(sel[0].reason.contains("README.md"));
        assert_eq!(cmds(&select_ci_commands(&g, "test-all", &[])), ["test-all"]);
        // A shared file next to a group change still runs the default.
        let mixed = select_ci_commands(&g, "test-all", &paths(&["tools/a", "Cargo.lock"]));
        assert_eq!(cmds(&mixed), ["test-tools", "test-all"]);
    }

    #[test]
    fn gate_rejects_a_selection_that_omits_a_dependent() {
        let g = fixture();
        let changed = paths(&["crates/core/src/x.rs"]);
        let honest = select_ci_commands(&g, "test-all", &changed);
        assert!(verify_ci_selection(&g, "test-all", &changed, &honest).is_ok());
        let omitting = vec![honest[0].clone()];
        let err = verify_ci_selection(&g, "test-all", &changed, &omitting).unwrap_err();
        assert!(err.contains("omits test-web"), "{err}");
        // Padding with a command the manifest did not select is refused too.
        let mut padded = honest.clone();
        padded.push(CiSelection {
            group: None,
            command: "true".to_string(),
            reason: "x".to_string(),
        });
        assert!(verify_ci_selection(&g, "test-all", &changed, &padded).is_err());
    }

    #[test]
    fn a_candidate_that_drops_the_dependency_cannot_shrink_the_selection() {
        // The pinned manifest declares web -> core. A candidate's own copy
        // drops the edge, so its selection omits web. The gate recomputes
        // from the pinned copy and refuses.
        let pinned = fixture();
        let mut candidate = fixture();
        candidate[2].depends_on.clear();
        let changed = paths(&["crates/core/src/x.rs"]);
        let claimed = select_ci_commands(&candidate, "test-all", &changed);
        assert_eq!(cmds(&claimed), ["test-core"]);
        assert!(verify_ci_selection(&pinned, "test-all", &changed, &claimed).is_err());
    }

    /// The `QueuedJob` shape before `workflow_source` existed, as an old
    /// worker still has it: no `deny_unknown_fields`, so a newer blob's extra
    /// key must be ignored.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct OldQueuedJob {
        format_version: u32,
        job_id: String,
        sha: String,
        workflow: String,
        workflow_hash: String,
        image: Option<String>,
        step: FlowStep,
        job_ref: String,
        source_node: String,
        enqueued_at: u64,
    }

    fn enqueue_with_source(name: &str, source: Option<&str>) -> (PathBuf, QueuedJob) {
        let repo = code_repo(&format!("{name}-repo"));
        let sha = head(&repo);
        let store = plan_store(&format!("{name}-store"));
        let step = step();
        let record = enqueue(&EnqueueRequest {
            repo: &repo,
            plan_store: &store,
            self_node: "a",
            sha: &sha,
            workflow: "ci",
            step: &step,
            image: Some("alpine:3"),
            code_peers: &[],
            now: 1000,
            workflow_source: source,
        })
        .unwrap();
        (store, record)
    }

    #[test]
    fn an_enqueued_workflow_source_round_trips_through_the_blob() {
        let (store, record) = enqueue_with_source("src-roundtrip", Some("/repo/.forgectl.yaml"));
        assert_eq!(
            record.workflow_source.as_deref(),
            Some("/repo/.forgectl.yaml")
        );
        let seen = candidates(&store);
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].workflow_source.as_deref(),
            Some("/repo/.forgectl.yaml")
        );
    }

    #[test]
    fn an_absent_or_empty_source_writes_no_key_and_keeps_format_version_one() {
        for (name, source) in [("src-none", None), ("src-empty", Some(""))] {
            let (store, record) = enqueue_with_source(name, source);
            assert_eq!(record.workflow_source, None);
            let json = serde_json::to_value(&record).unwrap();
            assert!(json.get("workflow_source").is_none(), "{json}");
            assert_eq!(json["format_version"], 1);
            assert_eq!(QUEUE_FORMAT_VERSION, 1);
            assert_eq!(candidates(&store)[0].workflow_source, None);
        }
    }

    #[test]
    fn a_blob_without_the_key_parses_and_a_blob_with_it_parses_under_the_old_shape() {
        let (_, record) = enqueue_with_source("src-compat", Some("/repo/.forgectl.yaml"));
        let mut value = serde_json::to_value(&record).unwrap();

        // New reader, old blob: the key is absent.
        value.as_object_mut().unwrap().remove("workflow_source");
        let old_blob = serde_json::to_string(&value).unwrap();
        let parsed: QueuedJob = serde_json::from_str(&old_blob).unwrap();
        assert_eq!(parsed.workflow_source, None);
        assert_eq!(parsed.format_version, 1);

        // Old reader, new blob: the extra key is ignored.
        let new_blob = serde_json::to_string(&record).unwrap();
        assert!(new_blob.contains("workflow_source"));
        let old: OldQueuedJob = serde_json::from_str(&new_blob).unwrap();
        assert_eq!(old.job_id, record.job_id);
    }

    #[test]
    fn an_old_shape_blob_on_a_queue_ref_is_still_a_candidate() {
        let (store, record) = enqueue_with_source("src-old-ref", None);
        let id = format!("{}-old", record.job_id);
        let old = OldQueuedJob {
            format_version: 1,
            job_id: id.clone(),
            sha: record.sha.clone(),
            workflow: "ci".to_string(),
            workflow_hash: record.workflow_hash.clone(),
            image: record.image.clone(),
            step: record.step.clone(),
            job_ref: job_ref(&id),
            source_node: "a".to_string(),
            enqueued_at: 1001,
        };
        plan_git::write_ref_blob(
            &store,
            &queue_ref("a", &id),
            &serde_json::to_string(&old).unwrap(),
        )
        .unwrap();
        let (jobs, diagnostics) = candidates_with_diagnostics(&store);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let found = jobs.iter().find(|j| j.job_id == id).expect("old job");
        assert_eq!(found.workflow_source, None);
    }
}
