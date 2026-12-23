//! Sessions that may read a project's attempts and begin none.
//!
//! ```yaml
//! attempt_readers:
//!   - project_id: acme
//!     sessions: [forge-plan]
//! ```
//!
//! flowd shows an attempt to the session that began it. An entry here lets a named session read the attempts of one
//! project as well, with `GetExecution`, and ask with `ResolveWorkflow` which manifest a version has at a commit. Both only
//! read. It gives no right to begin, to submit a step, to cancel or to sign, and the session still needs the action
//! `operation.read` from its own enrollment. It does not need `run.submit`. A child session gets a random id, so a
//! delegated session never matches.

// Plan: ctl-serial-queue-for-hosted-plan (forge plan §4.5, §4.9 step 7; `forge_core::attempt_proof`)
// Intent: ctl admits a candidate on the attempt it reads from flowd itself, and holds no right to run anything there.
// Approach: the operator's `policy.yaml` names the session, as `workflow_registration` does. The answer is the one the
//           owner of the attempt gets, so the receipt in it is still verified by whoever reads it.
// Status: implemented, compile only, untested. Off without an entry: only the owner reads an attempt, as before.
use crate::execution::AttemptEngine;
use serde::Deserialize;

/// One `attempt_readers:` entry of `policy.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptReaders {
    pub project_id: String,
    /// The enrolled session ids that may read.
    pub sessions: Vec<String>,
}

/// Refuse an entry that names no registered project or no session.
pub fn validate(
    readers: &[AttemptReaders],
    projects: &[crate::config::RegisteredProjectYaml],
) -> Result<(), String> {
    for (i, entry) in readers.iter().enumerate() {
        let id = &entry.project_id;
        let refuse = |why: &str| Err(format!("attempt_readers for project {id}: {why}"));
        if !projects.iter().any(|p| &p.project_id == id) {
            return refuse("no `projects:` entry registers this project");
        }
        if readers[..i].iter().any(|r| &r.project_id == id) {
            return refuse("the project has two entries");
        }
        if entry.sessions.is_empty() || entry.sessions.iter().any(|s| s.trim().is_empty()) {
            return refuse("`sessions` must name each enrolled session that may read");
        }
    }
    Ok(())
}

impl AttemptEngine {
    pub(crate) fn reads_attempts_of(&self, project_id: &str, session_id: &str) -> bool {
        // Plan: forge prototype plan, owner decision 21 (23 December 2026): hosted projects (`crate::hosted_projects`).
        // Intent: a hosted project has no entry here. Its readers are the sessions flowd bound to it.
        // Approach: ask the hosted rule first. It answers no for every project of `projects:`.
        // Status: implemented, compile only, untested.
        self.hosted_session_allowed(project_id, session_id)
            || self
                .attempt_readers
                .iter()
                .any(|r| r.project_id == project_id && r.sessions.iter().any(|s| s == session_id))
    }
}
