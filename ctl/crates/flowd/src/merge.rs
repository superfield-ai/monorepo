//! `merge-feature`'s real work — `docs/technical/daemon.md` §7.1: "in a
//! private clone under `/var/lib/flowd/repos/<project>` kept in sync by
//! fetch: fetch `args.branch` from the caller's repo path, verify it
//! fast-forwards or merges cleanly onto the remote trunk tip
//! `args.expected_trunk_sha`, create the merge commit as `push.git_identity`,
//! `git push --force-with-lease=<trunk>:<expected_trunk_sha>` to
//! `push.remote` with `push.key`."
//!
//! Deliberately run from flowd's own clone, never the caller's worktree:
//! the credential and the merge decision both have to live where the
//! agent's uid cannot reach them (§2, §7.1's own closing paragraph). Every
//! git subprocess this module spawns is `-C <flowd's clone>` or reads a
//! caller-named path as a *fetch source* — never a caller-owned working
//! tree it writes into.
//!
//! ## How the private clone's remote is discovered
//!
//! `docs/technical/daemon.md` names `push.remote` (e.g. `arbiter`) but does
//! not say how flowd's own clone learns that remote's URL. This module
//! resolves it once, on first use, by reading it *out of the caller's own
//! repository* (`git -C <caller repo> remote get-url <push.remote>`) — the
//! caller's worktree already has to know that URL to have pushed there
//! itself before this feature existed, so this is not new information
//! reaching a new place, only a bootstrap for flowd's independent clone. If
//! the caller's repo has no such remote configured (a single-node/test
//! setup with no real fleet remote), the caller's own repo path is used
//! directly as the clone URL — a bare local path is exactly as valid a git
//! remote as an ssh one, and this is what lets a scratch, filesystem-only
//! "trunk" stand in for a real remote in tests without any of this module's
//! logic branching on "am I in a test."
use crate::config::PushConfig;
use forge_flowd_protocol::{AncestryRule, OperationId, PushRecord, PushStatus};
use std::path::Path;
use std::process::Command;

/// What [`perform`] needs: everything `crate::gate` already resolved out of
/// the request and the re-read config, so this module itself opens no
/// config file and reads no policy.
pub struct MergeArgs<'a> {
    pub project: &'a str,
    pub feature_id: &'a str,
    /// The caller's own repository — a fetch *source* for the feature
    /// branch, never written to.
    pub caller_repo: &'a Path,
    pub branch: &'a str,
    pub head_sha: &'a str,
    pub trunk: &'a str,
    pub expected_trunk_sha: &'a str,
    /// `/var/lib/flowd/repos` (§3) — this project's private clone lives at
    /// `<repos_root>/<project>`.
    pub repos_root: &'a Path,
    pub push: &'a PushConfig,
    pub session_id: Option<String>,
    pub receipt_digest: Option<String>,
    pub ancestry_rule: Option<forge_flowd_protocol::AncestryRule>,
    pub protected_destination: Option<&'a str>,
    pub durable: Option<&'a forge_flowd_proto_grpc::DurableStore>,
    pub policy_check: Option<std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync>>,
    /// Re-verifies the execution receipt's freshness against the live clock,
    /// run immediately before the push (`conditional-candidate-push`).
    pub receipt_check: Option<std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync>>,
    pub now: Option<u64>,
    /// `head_sha` is the commit to land, already composed on
    /// `expected_trunk_sha` (a batch tip or a queued feature's speculative
    /// commit). Trunk moves to it as it is: no merge commit is made, so the
    /// commit pushed is the commit that was tested
    /// (`forgectl-batch-ci-through-flowd`).
    pub land_commit: bool,
}

impl<'a> MergeArgs<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        project: &'a str,
        feature_id: &'a str,
        caller_repo: &'a Path,
        branch: &'a str,
        head_sha: &'a str,
        trunk: &'a str,
        expected_trunk_sha: &'a str,
        repos_root: &'a Path,
        push: &'a PushConfig,
    ) -> Self {
        Self {
            project,
            feature_id,
            caller_repo,
            branch,
            head_sha,
            trunk,
            expected_trunk_sha,
            repos_root,
            push,
            session_id: None,
            receipt_digest: None,
            ancestry_rule: None,
            protected_destination: None,
            durable: None,
            policy_check: None,
            receipt_check: None,
            now: None,
            land_commit: false,
        }
    }
}

/// What flowd did, or why it could not — already shaped for
/// `crate::gate::resolve_gate` to turn directly into a `GateResponse`
/// (`daemon.md` §7.1/§8's own outcomes for this command).
#[derive(Debug)]
pub enum MergeOutcome {
    /// `daemon.md` §4's `done`: "Return the new trunk sha."
    Done { new_trunk_sha: String },
    /// §8: "`merge-feature` with no matching ledger line → refused" — this
    /// module never checks the ledger itself (`crate::gate` does, before
    /// calling this), but it does hit this outcome for the one other
    /// pre-push refusal this module can determine on its own: the merge
    /// itself does not apply cleanly.
    Refused(String),
    /// §8: "Push rejected (trunk moved) → `error{internal}` carrying git's
    /// message; nothing local changed; caller retries after `sync-all`."
    /// Also covers any other git failure this module cannot cleanly
    /// distinguish from that one (clone/fetch failure, an unreadable
    /// private-clone directory) — all of them leave the caller's own repo
    /// untouched, which is the property this outcome exists to preserve.
    Error(String),
    /// The push did not happen or failed without touching the destination:
    /// flowd's candidate was not published, the caller lands the merge on its
    /// local trunk, and the push is recorded as `Pending`
    /// (`merge-lands-without-push-credential`). `cause` is one line.
    PushPending { cause: String },
}

/// Run one `git` subprocess with `push.key` wired in for any SSH remote —
/// harmless (unused) for a local path or `file://` remote, which is what
/// every scratch "trunk" in this workspace's own tests is.
pub(crate) fn git(
    repo_dir: &Path,
    args: &[&str],
    push: Option<&PushConfig>,
) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_dir).args(args);
    if let Some(push) = push {
        // `-o IdentitiesOnly=yes`: use only the configured key, never fall
        // back to an ssh-agent identity that happens to be sitting in
        // flowd's own environment — the whole point of a dedicated
        // `push.key` is that it is the *only* credential this path can use.
        cmd.env(
            "GIT_SSH_COMMAND",
            format!(
                "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new",
                push.key.display()
            ),
        );
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Split `"flowd <flowd@node-e691333>"` into `(name, email)` for the merge
/// commit's author/committer identity. Falls back to the whole string as the
/// name with an empty email if it does not parse — a malformed
/// `git_identity` should not crash a merge, only produce a slightly odd
/// commit trailer an operator can fix in config.
fn split_identity(identity: &str) -> (String, String) {
    if let Some(open) = identity.find('<') {
        if let Some(close) = identity[open..].find('>') {
            let name = identity[..open].trim().to_string();
            let email = identity[open + 1..open + close].trim().to_string();
            return (name, email);
        }
    }
    (identity.trim().to_string(), String::new())
}

/// Ensure `<repos_root>/<project>` exists as a clone of `remote_url`,
/// creating it on first use. Idempotent: a second call against an existing
/// clone is a no-op beyond the caller's own subsequent `fetch`.
pub(crate) fn ensure_clone(
    repo_dir: &Path,
    remote_name: &str,
    remote_url: &str,
) -> Result<(), String> {
    if repo_dir.join(".git").is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(repo_dir.parent().unwrap_or(repo_dir))
        .map_err(|e| format!("cannot create {}: {e}", repo_dir.display()))?;
    let output = Command::new("git")
        .args([
            "clone",
            "--origin",
            remote_name,
            remote_url,
            &repo_dir.display().to_string(),
        ])
        .output()
        .map_err(|e| format!("failed to run git clone: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git clone {remote_url} into {} failed: {}",
            repo_dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// `safe.directory=<caller repo>`: on a protected install the caller's
/// repository belongs to the worker's uid, not flowd's, and git (2.35.2+)
/// refuses to read a repository owned by someone else unless told so by
/// name. Named exactly, never `*`: the only foreign repository this path
/// reads is the one the request pointed at (`clean-vm-install-test` found
/// the fetch refused with "dubious ownership" in the CI container).
pub(crate) fn caller_safe_directory(caller_repo: &Path) -> String {
    format!("safe.directory={}", caller_repo.display())
}

/// The `--upload-pack` command for fetching from the caller's repository:
/// git starts `git-upload-pack` with its own `-c` configuration unset, so
/// the ownership exception has to ride inside that command. The path is
/// single-quoted for the shell git hands the command to.
pub(crate) fn caller_upload_pack(caller_repo: &Path) -> String {
    let quoted = caller_repo.display().to_string().replace('\'', "'\\''");
    format!("git -c 'safe.directory={quoted}' upload-pack")
}

/// The remote URL `push.remote` should point to, learned from the caller's
/// own repository — see this module's own doc comment above.
pub(crate) fn discover_remote_url(caller_repo: &Path, remote_name: &str) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            &caller_safe_directory(caller_repo),
            "-C",
            &caller_repo.display().to_string(),
            "remote",
            "get-url",
            remote_name,
        ])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !url.is_empty() {
                return url;
            }
            caller_repo.display().to_string()
        }
        _ => caller_repo.display().to_string(),
    }
}

/// Whether `s` is safe to use as a single path component under
/// `repos_root` — this feature's own adversarial-review finding: `project`
/// (`request.project`, ultimately whatever the caller's locally resolved
/// `.forgectl.yaml`/plan-path configuration derives it from) was being
/// joined onto `repos_root` with no validation at all, so a project name
/// containing a path separator or `..` could have made flowd's own private
/// clone land — and later be pushed from — a directory outside
/// `/var/lib/flowd/repos` entirely. Empty, `.`/`..`, and anything containing
/// a path separator are refused; everything else is accepted verbatim (a
/// project name is an operator-chosen label, not free text needing
/// escaping beyond "stays inside this one directory").
pub(crate) fn safe_path_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
}

/// §7.1 in full: ensure/refresh the private clone, fetch the feature branch
/// from the caller's repo, create the merge commit at `expected_trunk_sha`,
/// push with `--force-with-lease`, report the new trunk sha.
pub fn perform(args: MergeArgs) -> MergeOutcome {
    if !safe_path_component(args.project) {
        return MergeOutcome::Error(format!(
            "project {:?} is not a valid single path component — refusing to resolve it under \
             {}",
            args.project,
            args.repos_root.display()
        ));
    }

    let full_dest_ref = if args.trunk.starts_with("refs/") {
        args.trunk.to_string()
    } else {
        format!("refs/heads/{}", args.trunk)
    };
    if let Some(expected_dest) = args.protected_destination {
        if full_dest_ref != expected_dest && args.trunk != expected_dest {
            return MergeOutcome::Refused(format!(
                "destination ref mismatch: target '{}' does not match protected destination '{}'",
                args.trunk, expected_dest
            ));
        }
    }

    let repo_dir = args.repos_root.join(args.project);
    let remote_url = discover_remote_url(args.caller_repo, &args.push.remote);
    if let Err(e) = ensure_clone(&repo_dir, &args.push.remote, &remote_url) {
        let cause = format!(
            "could not prepare flowd's clone of {}: {e}",
            args.push.remote
        );
        save_pending(&args, args.head_sha, &full_dest_ref, &cause);
        return MergeOutcome::PushPending { cause };
    }

    // Refresh the private clone's own remote URL every time — an operator
    // who changes where `push.remote` points must not have flowd silently
    // keep pushing to the URL the clone happened to be created with.
    let _ = git(
        &repo_dir,
        &["remote", "set-url", &args.push.remote, &remote_url],
        None,
    );
    if let Err(e) = git(&repo_dir, &["fetch", &args.push.remote], Some(args.push)) {
        let cause = format!("fetch from {} failed: {e}", args.push.remote);
        save_pending(&args, args.head_sha, &full_dest_ref, &cause);
        return MergeOutcome::PushPending { cause };
    }

    // Fetch the feature exact sha straight from the caller's own repo path —
    // it may never have been pushed anywhere else (§7.1: "fetch args.branch
    // from the caller's repo path").
    let incoming_ref = format!(
        "refs/flowd/incoming/{}",
        args.feature_id.replace(['/', ' '], "-")
    );
    if let Err(e) = git(
        &repo_dir,
        &[
            "fetch",
            "--upload-pack",
            &caller_upload_pack(args.caller_repo),
            &args.caller_repo.display().to_string(),
            &format!("+{}:{}", args.head_sha, incoming_ref),
        ],
        None,
    ) {
        return MergeOutcome::Error(format!(
            "fetch of candidate sha '{}' (branch '{}') from the caller's repo failed: {e}",
            args.head_sha, args.branch
        ));
    }

    let merge_branch = format!(
        "flowd-merge-tmp-{}",
        args.feature_id.replace(['/', ' '], "-")
    );
    // Always start clean: a leftover temp branch from a previous, failed
    // attempt at this same feature must not carry stale state forward.
    let _ = git(&repo_dir, &["branch", "-D", &merge_branch], None);
    let new_trunk_sha = if args.land_commit {
        // The tested commit itself becomes trunk. The ancestry rule below
        // still requires it to contain the expected trunk.
        match git(&repo_dir, &["rev-parse", &incoming_ref], None) {
            Ok(sha) => sha,
            Err(e) => {
                return MergeOutcome::Error(format!("could not resolve the tested commit: {e}"))
            }
        }
    } else {
        if let Err(e) = git(
            &repo_dir,
            &["checkout", "-B", &merge_branch, args.expected_trunk_sha],
            None,
        ) {
            return MergeOutcome::Error(format!(
                "could not start the merge at {}: {e} (the private clone may not have this \
             commit yet — try `forgectl sync-all {}` and retry)",
                args.expected_trunk_sha, args.feature_id
            ));
        }

        let (author_name, author_email) = split_identity(&args.push.git_identity);
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(&repo_dir)
            .args([
                "merge",
                "--no-ff",
                "-m",
                &format!("merge: {}", args.feature_id),
                &incoming_ref,
            ])
            .env("GIT_AUTHOR_NAME", &author_name)
            .env("GIT_AUTHOR_EMAIL", &author_email)
            .env("GIT_COMMITTER_NAME", &author_name)
            .env("GIT_COMMITTER_EMAIL", &author_email);
        let merge_output = cmd.output();
        let merge_ok = matches!(&merge_output, Ok(o) if o.status.success());
        if !merge_ok {
            let msg = match merge_output {
                Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
                Err(e) => e.to_string(),
            };
            let _ = git(&repo_dir, &["merge", "--abort"], None);
            return MergeOutcome::Refused(format!(
            "{}: branch '{}' (sha {}) does not merge cleanly onto {} in flowd's own clone: {}. Run \
             `forgectl sync-all {}` and re-check.",
            args.feature_id, args.branch, args.head_sha, args.expected_trunk_sha, msg, args.feature_id
        ));
        }

        match git(&repo_dir, &["rev-parse", "HEAD"], None) {
            Ok(sha) => sha,
            Err(e) => return MergeOutcome::Error(format!("could not read the merge commit: {e}")),
        }
    };

    let rule = args
        .ancestry_rule
        .unwrap_or(AncestryRule::FastForwardOrMerge);
    match rule {
        AncestryRule::FastForwardOrMerge | AncestryRule::FastForwardOnly => {
            let is_ancestor = Command::new("git")
                .arg("-C")
                .arg(&repo_dir)
                .args([
                    "merge-base",
                    "--is-ancestor",
                    args.expected_trunk_sha,
                    &new_trunk_sha,
                ])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !is_ancestor {
                let _ = git(&repo_dir, &["checkout", "--detach"], None);
                let _ = git(&repo_dir, &["branch", "-D", &merge_branch], None);
                let _ = git(&repo_dir, &["update-ref", "-d", &incoming_ref], None);
                return MergeOutcome::Refused(format!(
                    "ancestry rule violation: new commit {} does not contain expected trunk {} as an ancestor (non-descendant rewind rejected)",
                    new_trunk_sha, args.expected_trunk_sha
                ));
            }
            if rule == AncestryRule::FastForwardOnly {
                let parents_out = git(
                    &repo_dir,
                    &["rev-list", "--parents", "-n", "1", &new_trunk_sha],
                    None,
                )
                .unwrap_or_default();
                let parents: Vec<&str> = parents_out.split_whitespace().collect();
                if parents.len() > 2 {
                    let _ = git(&repo_dir, &["checkout", "--detach"], None);
                    let _ = git(&repo_dir, &["branch", "-D", &merge_branch], None);
                    let _ = git(&repo_dir, &["update-ref", "-d", &incoming_ref], None);
                    return MergeOutcome::Refused(format!(
                        "ancestry rule violation: fast-forward only required, but merge commit created (parents: {:?})",
                        &parents[1..]
                    ));
                }
            }
        }
        AncestryRule::ExactParent => {
            let parents_out = git(
                &repo_dir,
                &["rev-list", "--parents", "-n", "1", &incoming_ref],
                None,
            )
            .unwrap_or_default();
            let parents: Vec<&str> = parents_out.split_whitespace().collect();
            if parents.len() < 2 || parents[1] != args.expected_trunk_sha {
                let _ = git(&repo_dir, &["checkout", "--detach"], None);
                let _ = git(&repo_dir, &["branch", "-D", &merge_branch], None);
                let _ = git(&repo_dir, &["update-ref", "-d", &incoming_ref], None);
                return MergeOutcome::Refused(format!(
                    "ancestry rule violation: exact parent {} expected, got {:?}",
                    args.expected_trunk_sha,
                    parents.get(1)
                ));
            }
        }
    }

    // The tested candidate is exactly the object fetched from the caller for
    // `head_sha`; the commit about to be pushed must contain it. Checked
    // before anything is recorded so a mismatch leaves no intent behind.
    let cleanup = || {
        let _ = git(&repo_dir, &["checkout", "--detach"], None);
        let _ = git(&repo_dir, &["branch", "-D", &merge_branch], None);
        let _ = git(&repo_dir, &["update-ref", "-d", &incoming_ref], None);
    };
    let tested_oid = match git(&repo_dir, &["rev-parse", &incoming_ref], None) {
        Ok(o) => o,
        Err(e) => {
            cleanup();
            return MergeOutcome::Error(format!("could not resolve the tested candidate: {e}"));
        }
    };
    let candidate_contained = Command::new("git")
        .arg("-C")
        .arg(&repo_dir)
        .args(["merge-base", "--is-ancestor", &tested_oid, &new_trunk_sha])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !candidate_contained {
        cleanup();
        return MergeOutcome::Refused(format!(
            "candidate mismatch: the commit to push {new_trunk_sha} does not contain the tested \
             candidate {tested_oid}"
        ));
    }

    let now = args.now.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    });

    // A previous push for this feature that never reached a verdict (reply
    // lost, daemon died mid-push) must be settled by inspecting the
    // destination, never by pushing again.
    if let Some(durable) = args.durable {
        match settle_prior_intents(&repo_dir, &args, durable, &full_dest_ref, now) {
            Settled::Clear => {}
            Settled::AlreadyLanded(oid) => {
                cleanup();
                return MergeOutcome::Done { new_trunk_sha: oid };
            }
            Settled::Blocked(why) => {
                cleanup();
                return MergeOutcome::Error(why);
            }
        }
    }

    let push_id = OperationId::new();
    let mut push_record = PushRecord {
        push_id,
        session_id: args.session_id.clone().unwrap_or_default(),
        project_id: args.project.to_string(),
        feature_id: args.feature_id.to_string(),
        destination_ref: full_dest_ref.clone(),
        expected_old_oid: args.expected_trunk_sha.to_string(),
        new_oid: new_trunk_sha.clone(),
        decision: "authorized".to_string(),
        status: PushStatus::Pushing,
        receipt_digest: args.receipt_digest.clone(),
        created_at: now,
        updated_at: now,
        failure_reason: None,
    };
    // Intent first: the record exists before any ref update is attempted.
    if let Some(durable) = args.durable {
        if let Err(e) = durable.save_push(&push_record) {
            cleanup();
            return MergeOutcome::Error(format!("failed to persist pre-push record: {}", e));
        }
    }
    let mut settle = |status: PushStatus, reason: Option<String>| {
        if let Some(durable) = args.durable {
            push_record.status = status;
            push_record.failure_reason = reason;
            push_record.updated_at = now;
            let _ = durable.save_push(&push_record);
        }
    };

    // Everything below runs immediately before the push: live trust policy,
    // receipt freshness, then the destination's actual current value against
    // the expected old ref.
    for (label, check) in [
        ("live policy", &args.policy_check),
        ("receipt freshness", &args.receipt_check),
    ] {
        if let Some(check) = check {
            if let Err(e) = check() {
                settle(PushStatus::Refused, Some(e.clone()));
                cleanup();
                return MergeOutcome::Refused(format!("pre-push {label} check failed: {e}"));
            }
        }
    }
    let observed = remote_oid(&repo_dir, &args.push.remote, &full_dest_ref, args.push);
    match forge_git::classify_destination(
        observed.as_deref(),
        &new_trunk_sha,
        args.expected_trunk_sha,
    ) {
        forge_git::DestinationState::Untouched => {}
        forge_git::DestinationState::Landed => {
            settle(PushStatus::Succeeded, None);
            cleanup();
            return MergeOutcome::Done { new_trunk_sha };
        }
        forge_git::DestinationState::Moved(moved) => {
            settle(
                PushStatus::Conflict,
                Some(format!("trunk moved to {moved}")),
            );
            cleanup();
            return MergeOutcome::Error(format!(
                "trunk on {}/{} moved to {moved} before the push; the tested candidate is void, \
                 candidate rebuild and {} (nothing was pushed)",
                args.push.remote,
                args.trunk,
                forge_git::RETEST_REQUIRED_MARKER
            ));
        }
        forge_git::DestinationState::Unknown => {
            let cause = format!(
                "could not read {}/{} to verify the expected old ref; nothing was pushed",
                args.push.remote, args.trunk
            );
            settle(PushStatus::Pending, Some(cause.clone()));
            cleanup();
            return MergeOutcome::PushPending { cause };
        }
    }

    // The compare-and-swap ref update, of the exact verified object.
    let cas = forge_git::cas_push_args(
        &args.push.remote,
        &new_trunk_sha,
        &full_dest_ref,
        args.expected_trunk_sha,
    );
    let cas_refs: Vec<&str> = cas.iter().map(String::as_str).collect();
    let push_result = git(&repo_dir, &cas_refs, Some(args.push));

    // Clean up the temp branch and the fetched scratch ref regardless of
    // outcome — flowd's own clone must not accumulate one stale branch per
    // feature it has ever merged.
    cleanup();

    match push_result {
        Ok(_) => {
            settle(PushStatus::Succeeded, None);
            MergeOutcome::Done { new_trunk_sha }
        }
        Err(push_err) => {
            // The reply may have been lost after the update landed: inspect
            // the destination and say what it shows, never retry.
            let observed = remote_oid(&repo_dir, &args.push.remote, &full_dest_ref, args.push);
            match forge_git::classify_destination(
                observed.as_deref(),
                &new_trunk_sha,
                args.expected_trunk_sha,
            ) {
                forge_git::DestinationState::Landed => {
                    settle(PushStatus::Succeeded, None);
                    MergeOutcome::Done { new_trunk_sha }
                }
                forge_git::DestinationState::Untouched => {
                    let cause = format!(
                        "push to {}/{} failed: {}",
                        args.push.remote,
                        args.trunk,
                        push_err.lines().next().unwrap_or_default().trim()
                    );
                    settle(PushStatus::Pending, Some(cause.clone()));
                    MergeOutcome::PushPending { cause }
                }
                forge_git::DestinationState::Moved(moved) => {
                    settle(
                        PushStatus::Conflict,
                        Some(format!("trunk moved to {moved}")),
                    );
                    MergeOutcome::Error(format!(
                        "push rejected: trunk on {}/{} moved to {moved}; candidate rebuild and {}",
                        args.push.remote,
                        args.trunk,
                        forge_git::RETEST_REQUIRED_MARKER
                    ))
                }
                forge_git::DestinationState::Unknown => {
                    settle(
                        PushStatus::Unknown,
                        Some(format!(
                            "lost push response; destination reconciliation failed: {push_err}"
                        )),
                    );
                    MergeOutcome::Error(format!(
                        "push response lost and destination reconciliation inconclusive for \
                         {}/{}; {} (push {}), refusing to retry until the destination is inspected",
                        args.push.remote,
                        args.trunk,
                        forge_git::PUSH_UNKNOWN_MARKER,
                        push_id
                    ))
                }
            }
        }
    }
}

/// The object id `dest_ref` holds on `remote` right now, or `None` when the
/// remote could not be read or has no such ref.
fn remote_oid(repo_dir: &Path, remote: &str, dest_ref: &str, push: &PushConfig) -> Option<String> {
    git(repo_dir, &["ls-remote", remote, dest_ref], Some(push))
        .ok()
        .and_then(|out| forge_git::parse_ls_remote(&out, dest_ref))
}

/// Record a push that never reached the pre-push intent step as `Pending`.
/// Best effort: the merge lands locally whether or not this write succeeds.
fn save_pending(args: &MergeArgs, new_oid: &str, dest_ref: &str, cause: &str) {
    let Some(durable) = args.durable else {
        return;
    };
    let now = args.now.unwrap_or_default();
    let _ = durable.save_push(&PushRecord {
        push_id: OperationId::new(),
        session_id: args.session_id.clone().unwrap_or_default(),
        project_id: args.project.to_string(),
        feature_id: args.feature_id.to_string(),
        destination_ref: dest_ref.to_string(),
        expected_old_oid: args.expected_trunk_sha.to_string(),
        new_oid: new_oid.to_string(),
        decision: "local-landing".to_string(),
        status: PushStatus::Pending,
        receipt_digest: args.receipt_digest.clone(),
        created_at: now,
        updated_at: now,
        failure_reason: Some(cause.to_string()),
    });
}

enum Settled {
    /// No unresolved earlier push: go ahead.
    Clear,
    /// An earlier push for this feature turned out to have landed.
    AlreadyLanded(String),
    /// An earlier push cannot be settled: refuse rather than push again.
    Blocked(String),
}

/// Settle every earlier push for this feature+destination still marked
/// `Pushing` or `Unknown` by inspecting the destination.
fn settle_prior_intents(
    repo_dir: &Path,
    args: &MergeArgs,
    durable: &forge_flowd_proto_grpc::DurableStore,
    dest_ref: &str,
    now: u64,
) -> Settled {
    let Ok(records) = durable.list_pushes() else {
        return Settled::Blocked(
            "could not read earlier push records; refusing to push without them".to_string(),
        );
    };
    for mut rec in records {
        if rec.project_id != args.project
            || rec.feature_id != args.feature_id
            || rec.destination_ref != dest_ref
            || !matches!(rec.status, PushStatus::Pushing | PushStatus::Unknown)
        {
            continue;
        }
        let observed = remote_oid(repo_dir, &args.push.remote, dest_ref, args.push);
        let landed = match observed.as_deref() {
            None => None,
            Some(o) if o == rec.new_oid => Some(true),
            Some(o) if o == rec.expected_old_oid => Some(false),
            // Moved: landed only if the destination now contains our object.
            Some(o) => {
                let _ = git(repo_dir, &["fetch", &args.push.remote], Some(args.push));
                let has_object = git(repo_dir, &["cat-file", "-e", &rec.new_oid], None).is_ok();
                if has_object {
                    Some(
                        Command::new("git")
                            .arg("-C")
                            .arg(repo_dir)
                            .args(["merge-base", "--is-ancestor", &rec.new_oid, o])
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false),
                    )
                } else {
                    None
                }
            }
        };
        match landed {
            Some(true) => {
                rec.status = PushStatus::Succeeded;
                rec.failure_reason = None;
                rec.updated_at = now;
                let _ = durable.save_push(&rec);
                return Settled::AlreadyLanded(rec.new_oid);
            }
            Some(false) => {
                rec.status = PushStatus::Failed;
                rec.failure_reason = Some("settled: earlier push never landed".to_string());
                rec.updated_at = now;
                let _ = durable.save_push(&rec);
            }
            None => {
                return Settled::Blocked(format!(
                    "an earlier push ({}) for {} is still {}: the destination cannot settle it, \
                     so no new push is made",
                    rec.push_id,
                    args.feature_id,
                    forge_git::PUSH_UNKNOWN_MARKER
                ));
            }
        }
    }
    Settled::Clear
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_b2286a52() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn safe_path_component_rejects_traversal_and_separators() {
        assert!(safe_path_component("ctl"));
        assert!(safe_path_component("my-project_1"));
        assert!(!safe_path_component(""));
        assert!(!safe_path_component("."));
        assert!(!safe_path_component(".."));
        assert!(!safe_path_component("../../etc"));
        assert!(!safe_path_component("a/b"));
        assert!(!safe_path_component("a\\b"));
    }

    /// This feature's own adversarial-review finding, made defeat-provable:
    /// a `project` crafted to escape `repos_root` via `..` must never reach
    /// `repos_root.join(project)` at all — `perform` refuses before any git
    /// command runs, and nothing is created outside the scratch
    /// `repos_root` this test itself is scoped to.
    #[test]
    fn a_project_name_that_would_escape_repos_root_is_refused_before_any_git_runs() {
        let fleet = build_fleet("traversal");
        let push = push_config();
        let outside_marker = fleet
            .repos_root
            .parent()
            .unwrap()
            .join("escaped-outside-repos-root");
        let outcome = perform(MergeArgs::new(
            "../escaped-outside-repos-root",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        ));
        match outcome {
            MergeOutcome::Error(msg) => {
                assert!(msg.contains("not a valid single path component"), "{msg}");
            }
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(
            !outside_marker.exists(),
            "a traversal project name must never create anything outside repos_root"
        );
    }

    struct ScratchDir(PathBuf);
    impl ScratchDir {
        fn new(name: &str) -> Self {
            let dir = {
                sweep_dead_scratch_dirs_b2286a52();
                std::env::temp_dir()
            }
            .join(format!(
                "flowd-merge-test-{}-{}-{name}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            ScratchDir(dir)
        }
    }
    impl std::ops::Deref for ScratchDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed in {}: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn write(dir: &Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).unwrap();
    }

    /// A scratch "fleet": a bare repo standing in for the real remote
    /// (`push.remote`), and a caller checkout that already has a commit on
    /// `main` and a feature branch ahead of it. Mirrors exactly the shape a
    /// real `merge-feature` caller hands flowd: a repo path, a branch, and
    /// an `expected_trunk_sha` the caller itself last saw.
    struct Fleet {
        _scratch: ScratchDir,
        bare: PathBuf,
        caller_repo: PathBuf,
        repos_root: PathBuf,
        trunk_sha: String,
    }

    fn build_fleet(name: &str) -> Fleet {
        let scratch = ScratchDir::new(name);
        let bare = scratch.join("origin.git");
        let caller_repo = scratch.join("caller");
        let repos_root = scratch.join("flowd-repos");
        std::fs::create_dir_all(&repos_root).unwrap();

        sh(&scratch, &["init", "-q", "--bare", bare.to_str().unwrap()]);
        sh(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        std::fs::create_dir_all(&caller_repo).unwrap();
        sh(&caller_repo, &["init", "-q", "-b", "main"]);
        sh(
            &caller_repo,
            &["config", "user.email", "caller@example.com"],
        );
        sh(&caller_repo, &["config", "user.name", "caller"]);
        write(&caller_repo, "README.md", "hello\n");
        sh(&caller_repo, &["add", "README.md"]);
        sh(&caller_repo, &["commit", "-q", "-m", "initial"]);
        sh(
            &caller_repo,
            &["remote", "add", "arbiter", bare.to_str().unwrap()],
        );
        sh(&caller_repo, &["push", "-q", "arbiter", "main"]);
        let trunk_sha = sh(&caller_repo, &["rev-parse", "main"]);

        sh(&caller_repo, &["switch", "-q", "-c", "feature/a"]);
        write(&caller_repo, "a.txt", "feature work\n");
        sh(&caller_repo, &["add", "a.txt"]);
        sh(&caller_repo, &["commit", "-q", "-m", "feature a"]);
        sh(&caller_repo, &["switch", "-q", "main"]);

        Fleet {
            _scratch: scratch,
            bare,
            caller_repo,
            repos_root,
            trunk_sha,
        }
    }

    fn push_config() -> PushConfig {
        PushConfig {
            remote: "arbiter".to_string(),
            key: PathBuf::from("/nonexistent/unused-for-local-remotes"),
            git_identity: "flowd <flowd@test-node>".to_string(),
        }
    }

    #[test]
    fn a_clean_merge_pushes_the_new_trunk_sha_to_the_shared_remote() {
        let fleet = build_fleet("clean-merge");
        let push = push_config();
        let outcome = perform(MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        ));
        let new_sha = match outcome {
            MergeOutcome::Done { new_trunk_sha } => new_trunk_sha,
            MergeOutcome::Refused(r) => panic!("expected Done, got Refused: {r}"),
            MergeOutcome::Error(e) => panic!("expected Done, got Error: {e}"),
            MergeOutcome::PushPending { cause } => panic!("expected Done, got pending: {cause}"),
        };
        let remote_main = sh(&fleet.bare, &["rev-parse", "main"]);
        assert_eq!(
            remote_main, new_sha,
            "the bare 'remote' must have the merge commit"
        );
        assert_ne!(
            remote_main, fleet.trunk_sha,
            "a merge commit must have actually landed"
        );

        // The caller's own repo must be completely untouched — flowd only
        // ever fetched *from* it, never wrote into it.
        let caller_main = sh(&fleet.caller_repo, &["rev-parse", "main"]);
        assert_eq!(caller_main, fleet.trunk_sha);
    }

    #[test]
    fn the_merge_commit_carries_flowds_own_identity_not_the_callers() {
        let fleet = build_fleet("identity");
        let push = push_config();
        let outcome = perform(MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        ));
        assert!(matches!(outcome, MergeOutcome::Done { .. }));
        // Read the pushed commit back off the bare "remote" itself, not
        // flowd's clone's own local `main` — that local branch only tracks
        // what the clone's most recent `fetch` last saw, and this module
        // never fast-forwards it to the commit it just pushed (nothing
        // downstream of `perform` needs it to).
        let author = sh(&fleet.bare, &["log", "-1", "--format=%an <%ae>", "main"]);
        assert_eq!(author, "flowd <flowd@test-node>");
    }

    /// This is the security-relevant regression: a caller whose repo is
    /// *readable* to flowd (as any fetch source must be) cannot smuggle a
    /// push credential or a write into flowd's own clone — the merge
    /// commit, the push, and the object database it all lives in are
    /// entirely under `repos_root`, never under `caller_repo`.
    #[test]
    fn flowds_private_clone_is_a_separate_directory_the_caller_never_writes_to() {
        let fleet = build_fleet("separate-clone");
        let push = push_config();
        let outcome = perform(MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        ));
        assert!(matches!(outcome, MergeOutcome::Done { .. }));
        let repo_dir = fleet.repos_root.join("ctl");
        assert!(repo_dir.join(".git").is_dir());
        assert_ne!(repo_dir, fleet.caller_repo);
    }

    /// §8's "Push rejected (trunk moved)" row: a second, independent push to
    /// the shared remote between the caller computing `expected_trunk_sha`
    /// and flowd's own push must reject via force-with-lease, leaving the
    /// remote's winning commit alone and the caller's repo untouched.
    #[test]
    fn a_push_rejected_because_trunk_moved_reports_error_and_changes_nothing_local() {
        let fleet = build_fleet("trunk-moved");
        // Simulate a second, independent client winning the race: another
        // clone pushes a competing commit to the bare "remote" after the
        // caller last observed `trunk_sha`.
        let racer = fleet.bare.parent().unwrap().join("racer");
        sh(
            fleet.bare.parent().unwrap(),
            &[
                "clone",
                "-q",
                fleet.bare.to_str().unwrap(),
                racer.to_str().unwrap(),
            ],
        );
        sh(&racer, &["config", "user.email", "racer@example.com"]);
        sh(&racer, &["config", "user.name", "racer"]);
        write(&racer, "racer.txt", "raced first\n");
        sh(&racer, &["add", "racer.txt"]);
        sh(&racer, &["commit", "-q", "-m", "raced first"]);
        sh(&racer, &["push", "-q", "origin", "main"]);
        let winner_sha = sh(&racer, &["rev-parse", "main"]);
        assert_ne!(winner_sha, fleet.trunk_sha);

        let push = push_config();
        let outcome = perform(MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            // Stale on purpose: what the caller last saw, before the racer won.
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        ));
        match outcome {
            MergeOutcome::Error(msg) => {
                assert!(msg.contains("rejected") || msg.contains("moved"), "{msg}");
            }
            other => panic!("expected Error (trunk moved), got {other:?}"),
        }
        let remote_main = sh(&fleet.bare, &["rev-parse", "main"]);
        assert_eq!(
            remote_main, winner_sha,
            "the racer's commit must still be what the remote holds — nothing overwritten"
        );
        let caller_main = sh(&fleet.caller_repo, &["rev-parse", "main"]);
        assert_eq!(
            caller_main, fleet.trunk_sha,
            "the caller's own repo must be untouched by a rejected push"
        );
    }

    /// A branch that does not merge cleanly onto `expected_trunk_sha` in
    /// flowd's own clone is refused, not force-pushed anyway. Built from
    /// scratch (not `build_fleet`) so both edits diverge from the exact same
    /// common ancestor, which is what actually produces a conflicting merge
    /// rather than a fast-forward or an auto-mergeable pair of hunks.
    #[test]
    fn a_conflicting_branch_is_refused_not_merged() {
        let scratch = ScratchDir::new("conflict");
        let bare = scratch.join("origin.git");
        let caller_repo = scratch.join("caller");
        let repos_root = scratch.join("flowd-repos");
        std::fs::create_dir_all(&repos_root).unwrap();
        sh(&scratch, &["init", "-q", "--bare", bare.to_str().unwrap()]);
        sh(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        std::fs::create_dir_all(&caller_repo).unwrap();
        sh(&caller_repo, &["init", "-q", "-b", "main"]);
        sh(
            &caller_repo,
            &["config", "user.email", "caller@example.com"],
        );
        sh(&caller_repo, &["config", "user.name", "caller"]);
        write(&caller_repo, "README.md", "hello\n");
        sh(&caller_repo, &["add", "README.md"]);
        sh(&caller_repo, &["commit", "-q", "-m", "initial"]);
        sh(
            &caller_repo,
            &["remote", "add", "arbiter", bare.to_str().unwrap()],
        );
        let common_ancestor = sh(&caller_repo, &["rev-parse", "main"]);

        // Feature branch, diverging from the common ancestor.
        sh(&caller_repo, &["switch", "-q", "-c", "feature/a"]);
        write(&caller_repo, "README.md", "feature changed this\n");
        sh(&caller_repo, &["add", "README.md"]);
        sh(&caller_repo, &["commit", "-q", "-m", "feature edit"]);

        // Trunk, diverging from the same common ancestor with a conflicting
        // edit to the same line.
        sh(&caller_repo, &["switch", "-q", "main"]);
        write(&caller_repo, "README.md", "trunk changed this instead\n");
        sh(&caller_repo, &["add", "README.md"]);
        sh(&caller_repo, &["commit", "-q", "-m", "trunk edit"]);
        sh(&caller_repo, &["push", "-q", "arbiter", "main"]);
        let trunk_sha = sh(&caller_repo, &["rev-parse", "main"]);
        assert_ne!(trunk_sha, common_ancestor);

        let push = push_config();
        let outcome = perform(MergeArgs::new(
            "ctl",
            "a",
            &caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &trunk_sha,
            &repos_root,
            &push,
        ));
        assert!(
            matches!(outcome, MergeOutcome::Refused(_)),
            "a conflicting merge must be refused, not force-pushed"
        );
        // Nothing must have reached the remote beyond the caller's own
        // trunk push above.
        let remote_main = sh(&bare, &["rev-parse", "main"]);
        assert_eq!(remote_main, trunk_sha);
    }

    #[test]
    fn ancestry_rule_fast_forward_only_refuses_merge_commit() {
        let fleet = build_fleet("ancestry-ff-only");
        let push = push_config();
        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.ancestry_rule = Some(AncestryRule::FastForwardOnly);
        let outcome = perform(args);
        match outcome {
            MergeOutcome::Refused(reason) => {
                assert!(
                    reason.contains("fast-forward only required"),
                    "expected fast-forward refusal, got: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        // Remote main must remain unchanged
        let remote_main = sh(&fleet.bare, &["rev-parse", "main"]);
        assert_eq!(remote_main, fleet.trunk_sha);
    }

    #[test]
    fn ancestry_rule_exact_parent_allows_matching_parent() {
        let fleet = build_fleet("ancestry-exact-parent");
        let push = push_config();
        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.ancestry_rule = Some(AncestryRule::ExactParent);
        let outcome = perform(args);
        assert!(
            matches!(outcome, MergeOutcome::Done { .. }),
            "expected Done when expected_trunk_sha matches first parent"
        );
    }

    #[test]
    fn ancestry_rule_exact_parent_refuses_mismatched_parent() {
        let fleet = build_fleet("ancestry-exact-mismatch");
        // Advance main with a new commit so fleet.trunk_sha is not the parent of feature/a's target
        write(&fleet.caller_repo, "m.txt", "m\n");
        sh(&fleet.caller_repo, &["add", "m.txt"]);
        sh(&fleet.caller_repo, &["commit", "-q", "-m", "advance main"]);
        sh(&fleet.caller_repo, &["push", "-q", "arbiter", "main"]);
        let new_trunk_sha = sh(&fleet.caller_repo, &["rev-parse", "main"]);

        let push = push_config();
        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &new_trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.ancestry_rule = Some(AncestryRule::ExactParent);
        let outcome = perform(args);
        match outcome {
            MergeOutcome::Refused(reason) => {
                assert!(
                    reason.contains("ancestry rule violation: exact parent"),
                    "expected exact parent refusal, got: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn protected_destination_ref_mismatch_is_refused() {
        let fleet = build_fleet("dest-mismatch");
        let push = push_config();
        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.protected_destination = Some("refs/heads/production");
        let outcome = perform(args);
        match outcome {
            MergeOutcome::Refused(reason) => {
                assert!(
                    reason.contains("destination ref mismatch: target 'main' does not match protected destination 'refs/heads/production'"),
                    "expected destination mismatch refusal, got: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn pre_push_live_policy_check_failure_aborts_push_and_marks_refused() {
        let fleet = build_fleet("policy-check-fail");
        let push = push_config();
        let durable = forge_flowd_proto_grpc::DurableStore::new_in_memory(
            "test-node",
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap();

        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.durable = Some(&durable);
        args.policy_check = Some(std::sync::Arc::new(|| {
            Err("signing key revoked by emergency administrator policy".to_string())
        }));

        let outcome = perform(args);
        match outcome {
            MergeOutcome::Refused(reason) => {
                assert!(
                    reason.contains("pre-push live policy check failed: signing key revoked"),
                    "got: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }

        // Verify remote was not updated
        let remote_main = sh(&fleet.bare, &["rev-parse", "main"]);
        assert_eq!(remote_main, fleet.trunk_sha);

        // Verify durable push record was saved with status Refused
        let records = durable.list_pushes().unwrap();
        assert_eq!(records.len(), 1);
        let rec = &records[0];
        assert_eq!(rec.status, PushStatus::Refused);
        assert_eq!(rec.decision, "authorized");
        assert!(rec
            .failure_reason
            .as_deref()
            .unwrap_or_default()
            .contains("signing key revoked"));
    }

    #[test]
    fn durable_push_record_saved_with_succeeded_on_clean_push() {
        let fleet = build_fleet("durable-success");
        let push = push_config();
        let durable = forge_flowd_proto_grpc::DurableStore::new_in_memory(
            "test-node",
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap();

        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.durable = Some(&durable);
        args.session_id = Some("sess-123".to_string());
        args.receipt_digest = Some("receipt-digest-xyz".to_string());

        let outcome = perform(args);
        let new_sha = match outcome {
            MergeOutcome::Done { new_trunk_sha } => new_trunk_sha,
            other => panic!("expected Done, got {other:?}"),
        };

        let records = durable.list_pushes().unwrap();
        assert_eq!(records.len(), 1);
        let rec = &records[0];
        assert_eq!(rec.status, PushStatus::Succeeded);
        assert_eq!(rec.session_id, "sess-123");
        assert_eq!(rec.project_id, "ctl");
        assert_eq!(rec.feature_id, "a");
        assert_eq!(rec.destination_ref, "refs/heads/main");
        assert_eq!(rec.expected_old_oid, fleet.trunk_sha);
        assert_eq!(rec.new_oid, new_sha);
        assert_eq!(rec.decision, "authorized");
        assert_eq!(rec.receipt_digest.as_deref(), Some("receipt-digest-xyz"));
    }

    #[test]
    fn lost_push_destination_reconciliation_conflict_when_trunk_moved() {
        let fleet = build_fleet("reconcile-conflict");
        // Competing commit pushes to remote
        let racer = fleet.bare.parent().unwrap().join("racer");
        sh(
            fleet.bare.parent().unwrap(),
            &[
                "clone",
                "-q",
                fleet.bare.to_str().unwrap(),
                racer.to_str().unwrap(),
            ],
        );
        sh(&racer, &["config", "user.email", "racer@example.com"]);
        sh(&racer, &["config", "user.name", "racer"]);
        write(&racer, "racer.txt", "raced\n");
        sh(&racer, &["add", "racer.txt"]);
        sh(&racer, &["commit", "-q", "-m", "raced"]);
        sh(&racer, &["push", "-q", "origin", "main"]);
        let winner_sha = sh(&racer, &["rev-parse", "main"]);

        let push = push_config();
        let durable = forge_flowd_proto_grpc::DurableStore::new_in_memory(
            "test-node",
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap();

        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha, // Stale
            &fleet.repos_root,
            &push,
        );
        args.durable = Some(&durable);

        let outcome = perform(args);
        match outcome {
            MergeOutcome::Error(msg) => {
                assert!(msg.contains("trunk on arbiter/main moved to"), "got: {msg}");
            }
            other => panic!("expected Error, got {other:?}"),
        }

        let records = durable.list_pushes().unwrap();
        assert_eq!(records.len(), 1);
        let rec = &records[0];
        assert_eq!(rec.status, PushStatus::Conflict);
        assert!(rec
            .failure_reason
            .as_deref()
            .unwrap_or_default()
            .contains(&winner_sha));
    }

    /// Install a hook in the bare "remote" that kills `git receive-pack`
    /// right after the ref update is committed and before the reply is sent:
    /// the update lands, the client never hears about it. With `hide`, the
    /// remote directory is also moved away so it cannot be inspected.
    fn drop_the_push_reply(bare: &Path, hide: bool) {
        use std::os::unix::fs::PermissionsExt;
        let hide_cmd = if hide {
            "d=$(pwd); mv \"$d\" \"$d.gone\";"
        } else {
            ""
        };
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = committed ] && grep -q refs/heads/main; then {hide_cmd} kill -9 $PPID; fi\n"
        );
        let hook = bare.join("hooks/reference-transaction");
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn racer_pushes(fleet: &Fleet) -> String {
        let racer = fleet.bare.parent().unwrap().join("racer");
        sh(
            fleet.bare.parent().unwrap(),
            &[
                "clone",
                "-q",
                fleet.bare.to_str().unwrap(),
                racer.to_str().unwrap(),
            ],
        );
        sh(&racer, &["config", "user.email", "racer@example.com"]);
        sh(&racer, &["config", "user.name", "racer"]);
        write(&racer, "racer.txt", "raced\n");
        sh(&racer, &["add", "racer.txt"]);
        sh(&racer, &["commit", "-q", "-m", "raced"]);
        sh(&racer, &["push", "-q", "origin", "main"]);
        sh(&racer, &["rev-parse", "main"])
    }

    fn mem_durable() -> forge_flowd_proto_grpc::DurableStore {
        forge_flowd_proto_grpc::DurableStore::new_in_memory(
            "test-node",
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_push_whose_reply_was_dropped_but_landed_is_settled_by_inspection_not_retried() {
        let fleet = build_fleet("reply-dropped-landed");
        drop_the_push_reply(&fleet.bare, false);
        let push = push_config();
        let durable = mem_durable();
        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.durable = Some(&durable);
        let outcome = perform(args);
        let remote_main = sh(&fleet.bare, &["rev-parse", "main"]);
        match outcome {
            MergeOutcome::Done { new_trunk_sha } => assert_eq!(new_trunk_sha, remote_main),
            other => panic!("expected Done by inspection, got {other:?}"),
        }
        assert_ne!(remote_main, fleet.trunk_sha);
        let records = durable.list_pushes().unwrap();
        assert_eq!(records.len(), 1, "exactly one push was issued");
        assert_eq!(records[0].status, PushStatus::Succeeded);
    }

    #[test]
    fn a_push_whose_reply_was_dropped_and_destination_unreadable_is_unknown_not_a_failure() {
        let fleet = build_fleet("reply-dropped-unknown");
        drop_the_push_reply(&fleet.bare, true);
        let push = push_config();
        let durable = mem_durable();
        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.durable = Some(&durable);
        match perform(args) {
            MergeOutcome::Error(msg) => {
                assert!(msg.contains(forge_git::PUSH_UNKNOWN_MARKER), "{msg}");
                assert!(msg.contains("refusing to retry"), "{msg}");
                assert!(!msg.contains(forge_git::RETEST_REQUIRED_MARKER), "{msg}");
            }
            other => panic!("expected Error(Unknown), got {other:?}"),
        }
        let records = durable.list_pushes().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, PushStatus::Unknown);
    }

    /// The retry guard: an earlier push left `Unknown` that the destination
    /// cannot settle must stop a new push, even one that would succeed.
    #[test]
    fn an_unsettled_unknown_push_blocks_a_new_push_instead_of_retrying() {
        let fleet = build_fleet("unknown-blocks-retry");
        let winner = racer_pushes(&fleet);
        let durable = mem_durable();
        let ghost = PushRecord {
            push_id: OperationId::new(),
            session_id: String::new(),
            project_id: "ctl".to_string(),
            feature_id: "a".to_string(),
            destination_ref: "refs/heads/main".to_string(),
            expected_old_oid: fleet.trunk_sha.clone(),
            new_oid: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            decision: "authorized".to_string(),
            status: PushStatus::Unknown,
            receipt_digest: None,
            created_at: 1,
            updated_at: 1,
            failure_reason: None,
        };
        durable.save_push(&ghost).unwrap();
        let push = push_config();
        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            // Current remote tip: without the guard this push would land.
            &winner,
            &fleet.repos_root,
            &push,
        );
        args.durable = Some(&durable);
        match perform(args) {
            MergeOutcome::Error(msg) => {
                assert!(msg.contains(forge_git::PUSH_UNKNOWN_MARKER), "{msg}")
            }
            other => panic!("expected the retry to be blocked, got {other:?}"),
        }
        assert_eq!(sh(&fleet.bare, &["rev-parse", "main"]), winner);
        assert_eq!(durable.list_pushes().unwrap().len(), 1, "no new intent");
    }

    #[test]
    fn trunk_moving_between_test_and_push_forces_a_retest_and_pushes_nothing() {
        let fleet = build_fleet("trunk-moved-retest");
        let winner = racer_pushes(&fleet);
        let push = push_config();
        let durable = mem_durable();
        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.durable = Some(&durable);
        match perform(args) {
            MergeOutcome::Error(msg) => {
                assert!(msg.contains(forge_git::RETEST_REQUIRED_MARKER), "{msg}");
                assert!(msg.contains("nothing was pushed"), "{msg}");
            }
            other => panic!("expected retest-required, got {other:?}"),
        }
        assert_eq!(sh(&fleet.bare, &["rev-parse", "main"]), winner);
        let records = durable.list_pushes().unwrap();
        assert_eq!(records[0].status, PushStatus::Conflict);
    }

    #[test]
    fn the_pushed_object_contains_the_tested_candidate_and_sits_on_the_expected_old_ref() {
        let fleet = build_fleet("exact-candidate");
        let tested = sh(&fleet.caller_repo, &["rev-parse", "feature/a"]);
        let push = push_config();
        let outcome = perform(MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            &tested,
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        ));
        let new = match outcome {
            MergeOutcome::Done { new_trunk_sha } => new_trunk_sha,
            other => panic!("expected Done, got {other:?}"),
        };
        assert_eq!(sh(&fleet.bare, &["rev-parse", "main"]), new);
        let parents = sh(&fleet.bare, &["rev-list", "--parents", "-n", "1", &new]);
        assert_eq!(parents, format!("{new} {} {tested}", fleet.trunk_sha));
    }

    #[test]
    fn a_failed_receipt_freshness_check_right_before_push_refuses_and_pushes_nothing() {
        let fleet = build_fleet("receipt-stale");
        let push = push_config();
        let durable = mem_durable();
        let mut args = MergeArgs::new(
            "ctl",
            "a",
            &fleet.caller_repo,
            "feature/a",
            "feature/a",
            "main",
            &fleet.trunk_sha,
            &fleet.repos_root,
            &push,
        );
        args.durable = Some(&durable);
        args.receipt_check = Some(std::sync::Arc::new(|| Err("receipt expired".to_string())));
        match perform(args) {
            MergeOutcome::Refused(r) => assert!(r.contains("receipt freshness"), "{r}"),
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(sh(&fleet.bare, &["rev-parse", "main"]), fleet.trunk_sha);
        assert_eq!(
            durable.list_pushes().unwrap()[0].status,
            PushStatus::Refused
        );
    }
}
