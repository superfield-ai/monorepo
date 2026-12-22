//! Plan section 4.6: can this change alter this check's result? Every unknown reruns the check.

use sharp::forge as sharp_forge;

use super::{Component, Unsupported};

// Plan: docs/prototypes/forge-prototype-plan.md §4.6 steps 1 to 3, "Gap: the receipt rules", "Fail closed" and
//       "Checks that are not Rust tests"; §5 Sharp rows 5 and 6, ctl row 7, FastEnv row 3; working defaults 3
//       and 4; §6 (canon: one receipt, one green request)
// Intent: for each check of a workflow, decide whether its last result still holds for a new commit.
// Approach: three questions in order. Is the change a change by meaning (`sharp::forge::equal_by_meaning`)?
//           Does it reach the check (`sharp::forge::select_from_commit`, or the recorded reads of a command
//           step through `melt_runtime::forge_jobs::complete_step_reads`)? Is there a protected proof of the
//           earlier result, bound to the run it reuses (flowd's `forge_host::ReusedCheckClaim`)? One "no" or
//           one unknown reruns the check.
// Status: proposed scaffold; not yet implemented. `decide` asks every seam and always answers `Rerun`,
//         because `AcceptedReuse` has no value: no receipt form proves a reused check, and Platform's CI
//         rule 4 forbids one receipt turning two requests green. Nothing calls `decide` from a run.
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

/// One file the new commit changes against the commit the last result is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub old: String,
    pub new: String,
}

/// The commits a decision is about, in one bare repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRange {
    pub repo: std::path::PathBuf,
    pub base_oid: String,
    pub head_oid: String,
    pub files: Vec<ChangedFile>,
}

/// An accepted reuse of an earlier result. It has no value in this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptedReuse {}

/// The answer for one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReuseDecision {
    /// Run the check. Every reason is listed, so a reader sees how far the question got.
    Rerun(Vec<Unsupported>),
    Reuse(AcceptedReuse),
}

/// Changes canon says can never be placed, so the check reruns (`docs/engineering-strategy.md`, section 4,
/// "Symbol-level merge runs"). The list is the strategy's. A selector, not this table, would detect them.
pub const ALWAYS_RERUN: [&str; 15] = [
    "a macro",
    "build.rs",
    "a cfg attribute",
    "include_str! or include_bytes!",
    "a generic or trait signature",
    "public API",
    "a type definition",
    "a change outside every item",
    "an added, removed or renamed file",
    "a non-Rust file",
    "a proc-macro crate",
    "a walk past 5000 items",
    "any analyzer error",
    "a run past 300 seconds",
    "a check that reads a clock, a network service or an unrecorded tool",
];

fn language_of(path: &str) -> sharp_forge::SourceLanguage {
    if path.ends_with(".rs") {
        sharp_forge::SourceLanguage::Rust
    } else if path.ends_with(".ts") || path.ends_with(".tsx") {
        sharp_forge::SourceLanguage::TypeScript
    } else {
        sharp_forge::SourceLanguage::Other
    }
}

/// Decide one check. Always `Rerun` today.
pub fn decide(check: &Check, change: &ChangeRange) -> ReuseDecision {
    let mut reasons = Vec::new();

    // Step 1: is it a change at all?
    for file in &change.files {
        if let Err(e) = sharp_forge::equal_by_meaning(language_of(&file.path), &file.old, &file.new)
        {
            reasons.push(
                Unsupported::new(
                    "forge_memory_equivalence_unavailable",
                    Component::Sharp,
                    "§5 Sharp: equivalence by meaning as a call CI can make",
                )
                .because(format!("{}: {e}", file.path)),
            );
            break;
        }
    }
    if let Err(e) = sharp_forge::require_comment_equivalence() {
        reasons.push(
            Unsupported::new(
                "forge_memory_comment_equivalence_uncoded",
                Component::Sharp,
                "§5 Sharp: comments equal (taxonomy A7)",
            )
            .because(e),
        );
    }

    // Step 2: what does it reach?
    match check.kind {
        CheckKind::RustTests => {
            let request = sharp_forge::SelectionFromCommit {
                repo: change.repo.clone(),
                base_oid: change.base_oid.clone(),
                head_oid: change.head_oid.clone(),
            };
            if let Err(e) = sharp_forge::select_from_commit(&request) {
                reasons.push(
                    Unsupported::new(
                        "forge_memory_selection_unavailable",
                        Component::Sharp,
                        "§5 Sharp: symbol selection from a commit, with no working tree",
                    )
                    .because(e),
                );
            }
        }
        CheckKind::Command => {
            let reads = match &check.last_incarnation {
                Some(incarnation) => {
                    melt_runtime::forge_jobs::complete_step_reads(incarnation, &check.step_id)
                        .map(|_| ())
                        .map_err(|r| format!("{}: {}", r.code, r.message))
                }
                None => Err("the check has no earlier run".to_string()),
            };
            if let Err(why) = reads {
                reasons.push(
                    Unsupported::new(
                        "forge_memory_step_reads_unknown",
                        Component::FastEnv,
                        "§5 FastEnv: a record of the files a step reads",
                    )
                    .because(why),
                );
            }
        }
    }

    // Step 3: remember. No proof form exists, so nothing is ever reused.
    reasons.push(Unsupported::new(
        "forge_memory_no_reuse_proof",
        Component::Ctl,
        "§5 ctl: a receipt form that proves a reused check, bound to the run it reuses",
    ));
    ReuseDecision::Rerun(reasons)
}
