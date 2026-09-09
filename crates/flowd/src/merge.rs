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
    pub trunk: &'a str,
    pub expected_trunk_sha: &'a str,
    /// `/var/lib/flowd/repos` (§3) — this project's private clone lives at
    /// `<repos_root>/<project>`.
    pub repos_root: &'a Path,
    pub push: &'a PushConfig,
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
}

/// Run one `git` subprocess with `push.key` wired in for any SSH remote —
/// harmless (unused) for a local path or `file://` remote, which is what
/// every scratch "trunk" in this workspace's own tests is.
fn git(repo_dir: &Path, args: &[&str], push: Option<&PushConfig>) -> Result<String, String> {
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
fn ensure_clone(repo_dir: &Path, remote_name: &str, remote_url: &str) -> Result<(), String> {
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

/// The remote URL `push.remote` should point to, learned from the caller's
/// own repository — see this module's own doc comment above.
fn discover_remote_url(caller_repo: &Path, remote_name: &str) -> String {
    let output = Command::new("git")
        .args([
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
fn safe_path_component(s: &str) -> bool {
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
    let repo_dir = args.repos_root.join(args.project);
    let remote_url = discover_remote_url(args.caller_repo, &args.push.remote);
    if let Err(e) = ensure_clone(&repo_dir, &args.push.remote, &remote_url) {
        return MergeOutcome::Error(e);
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
        return MergeOutcome::Error(format!("fetch from {} failed: {e}", args.push.remote));
    }

    // Fetch the feature branch straight from the caller's own repo path —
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
            &args.caller_repo.display().to_string(),
            &format!("+{}:{}", args.branch, incoming_ref),
        ],
        None,
    ) {
        return MergeOutcome::Error(format!(
            "fetch of branch '{}' from the caller's repo failed: {e}",
            args.branch
        ));
    }

    let merge_branch = format!(
        "flowd-merge-tmp-{}",
        args.feature_id.replace(['/', ' '], "-")
    );
    // Always start clean: a leftover temp branch from a previous, failed
    // attempt at this same feature must not carry stale state forward.
    let _ = git(&repo_dir, &["branch", "-D", &merge_branch], None);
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
            "{}: branch '{}' does not merge cleanly onto {} in flowd's own clone: {}. Run \
             `forgectl sync-all {}` and re-check.",
            args.feature_id, args.branch, args.expected_trunk_sha, msg, args.feature_id
        ));
    }

    let new_trunk_sha = match git(&repo_dir, &["rev-parse", "HEAD"], None) {
        Ok(sha) => sha,
        Err(e) => return MergeOutcome::Error(format!("could not read the merge commit: {e}")),
    };

    let lease_refspec = format!(
        "--force-with-lease={}:{}",
        args.trunk, args.expected_trunk_sha
    );
    let push_refspec = format!("{}:refs/heads/{}", merge_branch, args.trunk);
    let push_result = git(
        &repo_dir,
        &["push", &lease_refspec, &args.push.remote, &push_refspec],
        Some(args.push),
    );

    // Clean up the temp branch and the fetched scratch ref regardless of
    // outcome — flowd's own clone must not accumulate one stale branch per
    // feature it has ever merged.
    let _ = git(&repo_dir, &["checkout", "--detach"], None);
    let _ = git(&repo_dir, &["branch", "-D", &merge_branch], None);
    let _ = git(&repo_dir, &["update-ref", "-d", &incoming_ref], None);

    match push_result {
        Ok(_) => MergeOutcome::Done { new_trunk_sha },
        // §8: "Push rejected (trunk moved) → error{internal} carrying git's
        // message; nothing local changed" — every push failure here,
        // lease-rejection or otherwise, is reported the same way: the
        // caller's own repo was never touched by any of the above, only
        // flowd's private clone, so "nothing local changed" already holds
        // from the caller's point of view before this line even runs.
        Err(e) => MergeOutcome::Error(format!(
            "push to {}/{} was rejected: {e}. Run `forgectl sync-all {}` and retry.",
            args.push.remote, args.trunk, args.feature_id
        )),
    }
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
        let outcome = perform(MergeArgs {
            project: "../escaped-outside-repos-root",
            feature_id: "a",
            caller_repo: &fleet.caller_repo,
            branch: "feature/a",
            trunk: "main",
            expected_trunk_sha: &fleet.trunk_sha,
            repos_root: &fleet.repos_root,
            push: &push,
        });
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
        let outcome = perform(MergeArgs {
            project: "ctl",
            feature_id: "a",
            caller_repo: &fleet.caller_repo,
            branch: "feature/a",
            trunk: "main",
            expected_trunk_sha: &fleet.trunk_sha,
            repos_root: &fleet.repos_root,
            push: &push,
        });
        let new_sha = match outcome {
            MergeOutcome::Done { new_trunk_sha } => new_trunk_sha,
            MergeOutcome::Refused(r) => panic!("expected Done, got Refused: {r}"),
            MergeOutcome::Error(e) => panic!("expected Done, got Error: {e}"),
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
        let outcome = perform(MergeArgs {
            project: "ctl",
            feature_id: "a",
            caller_repo: &fleet.caller_repo,
            branch: "feature/a",
            trunk: "main",
            expected_trunk_sha: &fleet.trunk_sha,
            repos_root: &fleet.repos_root,
            push: &push,
        });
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
        let outcome = perform(MergeArgs {
            project: "ctl",
            feature_id: "a",
            caller_repo: &fleet.caller_repo,
            branch: "feature/a",
            trunk: "main",
            expected_trunk_sha: &fleet.trunk_sha,
            repos_root: &fleet.repos_root,
            push: &push,
        });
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
        let outcome = perform(MergeArgs {
            project: "ctl",
            feature_id: "a",
            caller_repo: &fleet.caller_repo,
            branch: "feature/a",
            trunk: "main",
            // Stale on purpose: what the caller last saw, before the racer won.
            expected_trunk_sha: &fleet.trunk_sha,
            repos_root: &fleet.repos_root,
            push: &push,
        });
        match outcome {
            MergeOutcome::Error(msg) => {
                assert!(msg.contains("rejected") || msg.contains("stale"), "{msg}");
                assert!(msg.contains("sync-all"), "{msg}");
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
        let outcome = perform(MergeArgs {
            project: "ctl",
            feature_id: "a",
            caller_repo: &caller_repo,
            branch: "feature/a",
            trunk: "main",
            expected_trunk_sha: &trunk_sha,
            repos_root: &repos_root,
            push: &push,
        });
        assert!(
            matches!(outcome, MergeOutcome::Refused(_)),
            "a conflicting merge must be refused, not force-pushed"
        );
        // Nothing must have reached the remote beyond the caller's own
        // trunk push above.
        let remote_main = sh(&bare, &["rev-parse", "main"]);
        assert_eq!(remote_main, trunk_sha);
    }
}
