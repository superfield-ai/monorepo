//! Can this change alter this check's result? (forge plan §4.6)

use std::path::PathBuf;

use sharp::forge as sharp_forge;
use sharp_forge::{ChangedKind, Equivalence, SourceLanguage};

use super::{Component, ForgeError, Unsupported};

// Plan: platform-forge-ci-memory (forge plan §4.6; working defaults 3 and 4); it waits on flowd-reuse-receipt,
//       sharp-forge-select-from-commit and fastenv-step-read-record
// Intent: a check reruns only when protected flowd cannot prove a reuse.
// Approach: Platform never decides a reuse. Protected flowd decides, and signs a new receipt for the new request
//           that names the run it reuses. What Platform can do is forecast, for a reader and for an estimate:
//           which files differ by meaning (`sharp::forge::equal_by_meaning`, for compiled Rust tests only), and
//           which of them the check could see. The forecast is computed from the same commits, and it is never sent to flowd as a claim.
// Status: `forecast` is implemented in the isolated library, untested, not wired. `plan_check` always answers
//         `Rerun`: `ProtectedReuse` has no value, because no reuse receipt exists. Nothing calls either from a run.
/// What kind of check a workflow step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckKind {
    /// A `cargo test` selection. Symbol selection may place a change.
    RustTests,
    /// Any other command. Only a complete record of its reads can place a change.
    Command,
}

/// One check of a workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub step_id: String,
    pub kind: CheckKind,
    /// The incarnation of the job that last ran it, when one did.
    pub last_incarnation: Option<String>,
}

/// Two commits of one bare repository: the one an earlier result is for, and the new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRange {
    pub repo: PathBuf,
    pub base_oid: String,
    pub head_oid: String,
}

/// What the commits alone say about one check. It is a forecast. It lets nothing skip.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Forecast {
    /// Files that differ in bytes and are equal by meaning.
    pub equal_by_meaning: Vec<String>,
    /// Files that differ by meaning, or that this module cannot compare.
    pub changed: Vec<String>,
    /// Why the check could still see one of [`Forecast::changed`]. Empty with changed files means the check is
    /// known not to read any of them.
    pub may_reach: Vec<String>,
}

impl Forecast {
    /// Whether nothing found here could alter the check's result.
    pub fn looks_unaffected(&self) -> bool {
        self.changed.is_empty() || self.may_reach.is_empty()
    }
}

/// A reuse protected flowd signed for this request. It has no value in this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedReuse {}

/// What happens to one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckPlan {
    /// Run the check, because of `why`. The forecast is for a reader.
    Rerun {
        why: Unsupported,
        forecast: Result<Forecast, ForgeError>,
    },
    Reuse(ProtectedReuse),
}

/// Forecast one check over one range.
pub fn forecast(check: &Check, range: &ChangeRange) -> Result<Forecast, ForgeError> {
    let sources = sharp_forge::changed_sources(&range.repo, &range.base_oid, &range.head_oid)
        .map_err(|e| ForgeError::failed("forge_memory_range_unreadable", e))?;
    let mut out = Forecast::default();
    for source in &sources {
        let equal = match (&source.kind, &source.old, &source.new) {
            // Only a compiled test ignores spacing and comments. A formatter, a linter or a guard that reads
            // the source text does not, so any other command compares bytes.
            (ChangedKind::Modified, Some(old), Some(new)) if check.kind == CheckKind::RustTests => {
                matches!(
                    sharp_forge::equal_by_meaning(SourceLanguage::of(&source.path), old, new),
                    Ok(Equivalence::Equal)
                )
            }
            _ => false,
        };
        if equal {
            out.equal_by_meaning.push(source.path.clone());
        } else {
            out.changed.push(source.path.clone());
            // A rename is also a change of the path that is gone.
            if let ChangedKind::Renamed { from } = &source.kind {
                out.changed.push(from.clone());
            }
        }
    }
    if out.changed.is_empty() {
        return Ok(out);
    }
    match check.kind {
        CheckKind::RustTests => {
            // The walk is not available, so this never narrows: it only says why.
            let request = sharp_forge::SelectionFromCommit {
                repo: range.repo.clone(),
                base_oid: range.base_oid.clone(),
                head_oid: range.head_oid.clone(),
            };
            out.may_reach.push(
                match sharp_forge::select_from_commit(
                    &request,
                    "sharp",
                    &sharp::cargo_check::SandboxedCheck::from_env(),
                ) {
                    Ok(_) => "a selection was made, and nothing here reads it yet".to_string(),
                    Err(e) => e.to_string(),
                },
            );
        }
        CheckKind::Command => match &check.last_incarnation {
            None => out
                .may_reach
                .push("the check has no earlier run".to_string()),
            Some(incarnation) => {
                match melt_runtime::forge_jobs::complete_step_reads(incarnation, &check.step_id) {
                    Ok(reads) => {
                        for path in &out.changed {
                            if reads.contains(path) {
                                out.may_reach.push(format!("the step read {path}"));
                            }
                        }
                        // A record of opened files says nothing about a file that was not there to open.
                        for source in &sources {
                            if source.kind != ChangedKind::Modified {
                                out.may_reach
                                    .push(format!("added, removed or renamed: {}", source.path));
                            }
                        }
                    }
                    Err(r) => out.may_reach.push(format!("{}: {}", r.code, r.message)),
                }
            }
        },
    }
    Ok(out)
}

/// Plan one check. Always `Rerun`.
pub fn plan_check(check: &Check, range: &ChangeRange) -> CheckPlan {
    CheckPlan::Rerun {
        why: Unsupported::new(
            "forge_memory_no_reuse_receipt",
            Component::Ctl,
            "flowd-reuse-receipt",
        ),
        forecast: forecast(check, range),
    }
}
