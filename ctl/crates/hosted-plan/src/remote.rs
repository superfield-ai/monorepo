//! The one Git remote the hosted queue works from: agents push there, and candidates are published there.

// Plan: ctl-serial-queue-for-hosted-plan and ctl-hosted-plan-adapter (forge plan §4.5, §4.9 steps 1 and 6)
// Intent: an agent pushes a branch to the hosted service's remote and nowhere else. The queue then composes that very
//         commit, and the hosted service can test and land the candidate.
// Approach: the operator names a remote of the checkout, with a credential of its own. Before a call that reads a
//           pushed commit, one fetch brings every branch into `refs/remotes/<remote>/`, and the branches of the tickets
//           the call is about follow it. After a composition the candidate's branch is pushed. Trunk is never fetched
//           over and never pushed: a landing moves it here and there, and a composition is refused while the two differ.
// Status: implemented, compile only, untested. Off without `forgectl-hosted-plan --remote`. The checkout then has to be
//         kept in step by hand, as before.
use std::path::Path;

use forge_core::batches::batch_branch;
use forge_core::hosted_plan::{HostedPlanCall, HostedPlanError};
use forge_core::Database;
use forge_workflow::hosted_queue::candidate_name;

/// A named remote of the checkout this process stands in.
pub struct Remote {
    name: String,
}

type Outcome<T> = Result<T, HostedPlanError>;

fn git(args: &[&str]) -> Result<String, String> {
    // A missing credential is an error, never a question on a terminal.
    let env = [("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())];
    let r = forge_git::run_in_env("git", args, None, &env);
    if r.exit_ok {
        Ok(r.stdout.trim().to_string())
    } else {
        Err(format!("git {}: {}", args[0], r.stderr.trim()))
    }
}

/// Nothing changed, and the same call may succeed later.
fn unread(detail: String) -> HostedPlanError {
    HostedPlanError::Refused {
        code: "remote_unreadable",
        detail,
        retryable: true,
    }
}

impl Remote {
    /// The remote `name` of the checkout `repo`. One that is not there is refused.
    pub fn new(repo: &Path, name: &str) -> Result<Remote, String> {
        let plain = !name.is_empty()
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if !plain {
            return Err(format!("--remote {name:?} is not a remote's plain name"));
        }
        let known = forge_git::run_in("git", &["remote", "get-url", name], repo.to_str());
        if !known.exit_ok {
            return Err(format!("--remote {name}: the checkout has no such remote"));
        }
        Ok(Remote {
            name: name.to_string(),
        })
    }

    fn tracked(&self, branch: &str) -> Option<String> {
        let name = format!("refs/remotes/{}/{branch}^{{commit}}", self.name);
        git(&["rev-parse", "--verify", "--quiet", &name]).ok()
    }

    /// Bring in what agents pushed, for a call that reads a pushed commit. Every other call asks nothing.
    pub(crate) fn before(&self, db: &Database, call: &HostedPlanCall) -> Outcome<()> {
        let branches: Vec<String> = match call {
            HostedPlanCall::QueueEnter { ticket, .. }
            | HostedPlanCall::CloseTicket { ticket, .. } => {
                let feature = db.features.get(ticket);
                feature.map(|f| f.branch_name.clone()).into_iter().collect()
            }
            HostedPlanCall::ComposeCandidate { .. } => {
                db.merge_queue.iter().map(|e| e.branch.clone()).collect()
            }
            // The answer's blob arrives with whatever branch holds it.
            HostedPlanCall::AnswerQuestion { .. } => Vec::new(),
            _ => return Ok(()),
        };
        let heads = format!("+refs/heads/*:refs/remotes/{}/*", self.name);
        git(&[
            "fetch",
            "--quiet",
            "--no-tags",
            "--prune",
            &self.name,
            &heads,
        ])
        .map_err(unread)?;
        let trunk = db.effective_default_branch();
        for branch in branches.iter().filter(|b| *b != trunk) {
            // A branch deleted on the remote keeps the commit its ticket entered with.
            let Some(there) = self.tracked(branch) else {
                continue;
            };
            let here = format!("refs/heads/{branch}^{{commit}}");
            if git(&["rev-parse", "--verify", "--quiet", &here])
                .ok()
                .as_ref()
                == Some(&there)
            {
                continue;
            }
            // `git branch` refuses a branch that is checked out, so nobody's working tree is left behind.
            git(&["branch", "--no-track", "--force", "--", branch, &there]).map_err(unread)?;
        }
        if matches!(call, HostedPlanCall::ComposeCandidate { .. }) {
            self.require_one_trunk(trunk)?;
        }
        Ok(())
    }

    /// A candidate made on another trunk could never land on the remote.
    fn require_one_trunk(&self, trunk: &str) -> Outcome<()> {
        let here = git(&[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{trunk}^{{commit}}"),
        ])
        .map_err(unread)?;
        match self.tracked(trunk) {
            Some(there) if there == here => Ok(()),
            there => Err(HostedPlanError::Refused {
                code: "trunks_differ",
                detail: format!(
                    "{trunk} is {here} in the plan's checkout and {} on {}; a landing may be under way",
                    there.as_deref().unwrap_or("absent"),
                    self.name
                ),
                retryable: true,
            }),
        }
    }

    /// Publish the candidate a composition left, so that the hosted service can test it. It runs after the save. When it
    /// fails, the same call finds the same candidate and pushes it again.
    pub(crate) fn after(&self, db: &Database, call: &HostedPlanCall) -> Outcome<()> {
        let HostedPlanCall::ComposeCandidate { ticket } = call else {
            return Ok(());
        };
        let name = candidate_name(ticket);
        let Some(record) = db.batch(&name) else {
            return Ok(());
        };
        // A candidate composed again is no descendant of the one before it, and only the queue writes this branch.
        let to = format!("+{}:refs/heads/{}", record.tip_commit, batch_branch(&name));
        git(&["push", "--quiet", &self.name, &to])
            .map(|_| ())
            .map_err(|why| {
                HostedPlanError::Failed(format!(
                    "the candidate is composed and not published: {why}"
                ))
            })
    }
}
