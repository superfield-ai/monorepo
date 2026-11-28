//! What one agent round earned, decided before the harness pays for a sync
//! and a CI run (`workctl-round-outcomes-honest`).
//!
//! On 23 October 2026 a round ended DONE naming the commit the round before it
//! had made, with no new commit, and workctl still ran sync and a 17-minute CI
//! run on a head CI had already failed. A BLOCKED round on a branch with no
//! diff did the same. A round now earns a sync only by moving the branch head.
//!
//! The reply can only withhold a sync, never stand in for one: a DONE that
//! moved the head is still synced, and the forge still decides what is true.

use crate::trunk_merge::TrunkConflicts;
use forge_core::{Database, Feature};
use std::path::Path;
use std::process::Command;

/// The verdict word a reply opens one of its lines with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Done,
    Blocked { reason: String },
}

/// What a finished round earned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundOutcome {
    /// The agent said BLOCKED. Nothing to observe, whatever it committed.
    Blocked { reason: String },
    /// The branch head did not move during the round.
    NoNewCommit { head: String, done: bool },
    /// The round added commits. Sync and CI are earned.
    NewCommit { from: String, to: String },
    /// The head could not be read before or after the round, so the harness
    /// cannot tell. It syncs, as it always did, and says why.
    Unobserved { why: String },
}

impl RoundOutcome {
    pub fn earns_sync(&self) -> bool {
        matches!(
            self,
            RoundOutcome::NewCommit { .. } | RoundOutcome::Unobserved { .. }
        )
    }

    /// One line for the progress log, and the no-progress reason.
    pub fn describe(&self) -> String {
        match self {
            RoundOutcome::Blocked { reason } => {
                format!(
                    "no progress: the agent replied BLOCKED: {}; sync and CI skipped",
                    reason
                )
            }
            RoundOutcome::NoNewCommit { head, done } => format!(
                "no progress: {} no commit beyond {}; sync and CI skipped",
                if *done {
                    "the agent replied DONE with"
                } else {
                    "the round added"
                },
                short(head)
            ),
            RoundOutcome::NewCommit { from, to } => {
                format!("new commit {} (was {}); syncing", short(to), short(from))
            }
            RoundOutcome::Unobserved { why } => {
                format!("branch head not observed ({}); syncing", why)
            }
        }
    }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// Whether `feature` is coded and owed a sync and a CI run before any agent
/// round (`workctl-resume-coded-feature-without-green-ci-runs-ci`). Coded: a
/// branch head exists and the forge has seen commits on it. Owed: CI is not
/// green and has never run on this head, or its run was lost
/// (`ci_interrupted`). A head CI already failed on is not owed one: that
/// verdict goes to the agent as a failing-test digest, and rerunning it is the
/// 23 October waste. A run in flight is not owed another.
pub fn ci_owed(feature: &Feature) -> bool {
    if feature.draft
        || !feature.status.awaits_work()
        || feature.ci_checks_green
        || feature.ci_run_active()
    {
        return false;
    }
    let Some(head) = feature.branch_sha.as_deref() else {
        return false;
    };
    feature.ci_interrupted || feature.ci_head_sha.as_deref() != Some(head)
}

/// Strip the markdown a model wraps a verdict in: `**BLOCKED**`, `# DONE`,
/// `` `DONE` ``, `- BLOCKED:`.
fn bare(line: &str) -> &str {
    line.trim()
        .trim_start_matches(['*', '#', '>', '`', '-', '_', ' '])
}

fn starts_with_word(text: &str, word: &str) -> Option<String> {
    let rest = text.strip_prefix(word)?;
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
    {
        return None;
    }
    Some(
        rest.trim_start_matches(['*', '`', '_', ':', ' ', '-', '—', '.'])
            .trim()
            .to_string(),
    )
}

/// The first line of `reply` that opens with DONE or BLOCKED. A BLOCKED line
/// with nothing after it takes the next non-empty line as its reason.
pub fn reply_verdict(reply: &str) -> Option<Verdict> {
    let mut lines = reply.lines();
    while let Some(line) = lines.next() {
        let text = bare(line);
        if starts_with_word(text, "DONE").is_some() {
            return Some(Verdict::Done);
        }
        if let Some(rest) = starts_with_word(text, "BLOCKED") {
            let reason = if rest.is_empty() {
                lines
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("")
                    .to_string()
            } else {
                rest
            };
            let reason = if reason.chars().count() > 300 {
                format!("{}…", reason.chars().take(300).collect::<String>())
            } else if reason.is_empty() {
                "(no reason given)".to_string()
            } else {
                reason
            };
            return Some(Verdict::Blocked { reason });
        }
    }
    None
}

/// Classify a round from its last reply and the branch head before and after.
pub fn classify(reply: &str, before: Option<&str>, after: Option<&str>) -> RoundOutcome {
    let verdict = reply_verdict(reply);
    if let Some(Verdict::Blocked { reason }) = verdict {
        return RoundOutcome::Blocked { reason };
    }
    match (before, after) {
        (Some(from), Some(to)) if from == to => RoundOutcome::NoNewCommit {
            head: to.to_string(),
            done: verdict == Some(Verdict::Done),
        },
        (Some(from), Some(to)) => RoundOutcome::NewCommit {
            from: from.to_string(),
            to: to.to_string(),
        },
        (None, _) => RoundOutcome::Unobserved {
            why: "the branch head could not be read before the round".to_string(),
        },
        (_, None) => RoundOutcome::Unobserved {
            why: "the head could not be read after the round".to_string(),
        },
    }
}

/// The head of the feature's branch, read in the checkout the agent works in:
/// its worktree, else this process's directory. The branch, not `HEAD`,
/// because the branch is what `sync-all` observes. `None` when there is no
/// such branch there, and the round is then [`RoundOutcome::Unobserved`].
pub fn branch_head(dir: Option<&Path>, branch: &str) -> Option<String> {
    if branch.is_empty() {
        return None;
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(dir.unwrap_or(Path::new(".")))
        .args([
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/heads/{branch}^{{commit}}"),
        ])
        .output()
        .ok()?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !sha.is_empty()).then_some(sha)
}

/// Classify the round execution `exec_id` just finished, reading its last
/// reply from the plan and the head from the checkout now.
pub fn judge(
    db: &Database,
    exec_id: &str,
    dir: Option<&Path>,
    branch: &str,
    before: Option<&str>,
) -> RoundOutcome {
    let reply = db
        .flow_executions
        .get(exec_id)
        .and_then(|e| e.state.executed.last())
        .map(|step| step.response.as_str())
        .unwrap_or("");
    classify(reply, before, branch_head(dir, branch).as_deref())
}

/// What the round before this one left that the agent must know: the failing
/// tests of a red CI run, and the paths a trunk merge conflicted on. `None`
/// when there is nothing to say. Rendered whatever the flow's prompt
/// contains, because a flow that names no `{{feature.*}}` verdict placeholder
/// would otherwise hide both.
pub fn carry_forward(db: &Database, db_path: &Path, feature: &Feature) -> Option<String> {
    let mut parts = Vec::new();
    if let Some((digest, source)) = crate::ci_digest::for_feature(db, feature) {
        let sha = feature
            .ci_head_sha
            .as_deref()
            .map(short)
            .unwrap_or("an unrecorded head");
        parts.push(format!(
            "- CI failed on {} (read from {}).\n{}",
            sha,
            source,
            digest.render().trim_end()
        ));
    }
    if let Ok(paths) = TrunkConflicts::at(db_path).get(&feature.id) {
        if !paths.is_empty() {
            parts.push(format!(
                "- Merging {} into the branch conflicts in: {}. Sync and CI stopped there. Merge {} into the branch, resolve these paths, and commit.",
                db.effective_default_branch(),
                paths.join(", "),
                db.effective_default_branch()
            ));
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "## What the last round left\n\n{}\n",
        parts.join("\n")
    ))
}

/// `prompt` with [`carry_forward`] appended, on the first step of an execution
/// only: later steps of the same round already have it.
pub fn with_carry_forward(
    db: &Database,
    db_path: &Path,
    exec_id: &str,
    feature: &Feature,
    prompt: String,
) -> String {
    let first = db
        .flow_executions
        .get(exec_id)
        .map(|e| e.state.executed.is_empty())
        .unwrap_or(true);
    match carry_forward(db, db_path, feature).filter(|_| first) {
        Some(section) => format!("{}\n\n{}", prompt.trim_end(), section),
        None => prompt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocked_reply_is_no_progress_whatever_the_head_did() {
        let outcome = classify(
            "I looked.\n\n**BLOCKED**: needs an owner decision on X\n",
            Some("a"),
            Some("b"),
        );
        assert_eq!(
            outcome,
            RoundOutcome::Blocked {
                reason: "needs an owner decision on X".to_string()
            }
        );
        assert!(!outcome.earns_sync());
        assert!(outcome
            .describe()
            .contains("BLOCKED: needs an owner decision on X"));
    }

    #[test]
    fn a_blocked_line_alone_takes_its_reason_from_the_next_line() {
        let outcome = classify(
            "BLOCKED\n\nthe work needs a ctl change\n",
            Some("a"),
            Some("a"),
        );
        assert_eq!(
            outcome,
            RoundOutcome::Blocked {
                reason: "the work needs a ctl change".to_string()
            }
        );
    }

    #[test]
    fn done_with_no_new_commit_is_no_progress() {
        let outcome = classify("DONE abc123, files: a.rs", Some("abc123"), Some("abc123"));
        assert_eq!(
            outcome,
            RoundOutcome::NoNewCommit {
                head: "abc123".to_string(),
                done: true
            }
        );
        assert!(!outcome.earns_sync());
        assert!(outcome
            .describe()
            .contains("DONE with no commit beyond abc123"));
    }

    #[test]
    fn done_with_a_new_commit_earns_a_sync() {
        let outcome = classify("DONE def456", Some("abc123"), Some("def456"));
        assert_eq!(
            outcome,
            RoundOutcome::NewCommit {
                from: "abc123".to_string(),
                to: "def456".to_string()
            }
        );
        assert!(outcome.earns_sync());
    }

    #[test]
    fn an_unreadable_head_syncs_as_before() {
        assert!(classify("DONE", None, Some("abc")).earns_sync());
        assert!(classify("DONE", Some("abc"), None).earns_sync());
    }

    #[test]
    fn a_word_that_only_starts_with_the_verdict_is_not_one() {
        assert_eq!(reply_verdict("DONEness is relative\nBLOCKEDS"), None);
        assert_eq!(
            reply_verdict("Summary\n- DONE — commit abc"),
            Some(Verdict::Done)
        );
    }
}
