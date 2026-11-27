//! `ci-run-outlives-submitter`: adopt a verdict flowd already recorded.
//!
//! flowd appends a run-ledger line for every step it finishes, whether or not
//! the client that submitted the step is still alive to read the answer. The
//! plan's own CI record is written by `run_ci` only after the step returns, so
//! a submitter that died left flowd's line as the only evidence. This module
//! asks flowd for that line over its socket (never reading the 0600 ledger
//! file) and adopts a passing one for the branch head and the current workflow
//! hash. It never invents a verdict: no line, a failing line, or a hash
//! mismatch leaves the record unchanged and says why.

use forge_core::Database;
use std::path::Path;

/// What one adoption attempt did. `message` is `None` only when nothing was
/// worth saying: the record is already green at the branch head, or this
/// node names no flowd at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adoption {
    pub adopted: bool,
    pub message: Option<String>,
}

impl Adoption {
    fn quiet() -> Self {
        Adoption {
            adopted: false,
            message: None,
        }
    }
    fn not(feature_id: &str, why: impl std::fmt::Display) -> Self {
        Adoption {
            adopted: false,
            message: Some(format!("{feature_id}: ledger: not adopted: {why}")),
        }
    }
}

/// The project name every ledger line is filed under: the plan store's
/// directory name without its `.plan`/`.plan.git` suffix. `run_ci` hands the
/// same value to flowd, so a lookup by it finds that run's line.
pub fn ledger_project(db: &Database) -> String {
    db.config()
        .store_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(|s| {
            s.trim_end_matches(".plan")
                .trim_end_matches(".plan.git")
                .to_string()
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// The suffix `run_ci` appends to a ledger line's `workflow_source` when a
/// light CI profile ran in place of the full command.
const PROFILE_MARK: &str = " ci-profile=";

/// The profile label of an adopted line that carries no mark.
const UNKNOWN_PROFILE: &str = "unknown";

/// `source` with the profile mark appended when `profile` is set.
pub(crate) fn with_profile_mark(source: String, profile: Option<&str>) -> String {
    match profile {
        Some(name) => format!("{source}{PROFILE_MARK}{name}"),
        None => source,
    }
}

/// The light CI profile a ledger line's `workflow_source` names, if any.
pub(crate) fn line_profile(source: Option<&str>) -> Option<String> {
    let source = source?;
    let at = source.rfind(PROFILE_MARK)?;
    let name = source[at + PROFILE_MARK.len()..].trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Adopt from the flowd this node's configuration names. A node that names
/// no flowd socket has no ledger to ask and says nothing. A node on the v2
/// endpoint is told by name that this request speaks the v1 socket only:
/// it is never routed through the gRPC gate path.
pub fn adopt_ledger_verdict(db: &mut Database, feature_id: &str) -> Adoption {
    let config = db.config();
    if !config.flowd_socket.is_set() && !config.flowd_endpoint.is_set() {
        return Adoption::quiet();
    }
    if !config.is_flowd_v1() {
        return Adoption::not(
            feature_id,
            "ledger adoption asks flowd's v1 socket (flowd.socket); this node names \
             flowd.endpoint, which has no ledger_verdict request",
        );
    }
    let socket = config.flowd_socket.value.clone();
    adopt_ledger_verdict_from(db, feature_id, &socket)
}

/// [`adopt_ledger_verdict`] against an explicit socket.
pub fn adopt_ledger_verdict_from(db: &mut Database, feature_id: &str, socket: &Path) -> Adoption {
    let Some(f) = db.features.get(feature_id) else {
        return Adoption::not(feature_id, "feature not found");
    };
    let Some(sha) = f.branch_sha.clone() else {
        return Adoption::not(feature_id, "no branch head recorded (run sync-branch)");
    };
    if f.ci_checks_green && f.ci_head_sha.as_deref() == Some(sha.as_str()) {
        return Adoption::quiet();
    }
    // A scoped run is several steps, each its own ledger line; one passing
    // line does not say the others ran. Only an unscoped run is one line.
    let trunk = db.effective_default_branch().to_string();
    if !crate::scope::pinned_group_commands(db, &trunk).is_empty() {
        return Adoption::not(
            feature_id,
            "this project scopes CI by group, and one ledger line cannot stand for a scoped run",
        );
    }
    let project = ledger_project(db);
    let workflow_hash = db.config().ci_cost_workflow_hash();
    let short = &sha[..sha.len().min(8)];
    // A flowd that idle-exited since the run was recorded is started again.
    let spawned = forge_ci::lazy_spawn::ensure_flowd_reachable(socket);
    let answer = match forge_core::bound::ledger_verdict(
        socket,
        &project,
        &sha,
        &workflow_hash,
        "forgectl ledger adoption",
    ) {
        Ok(Some(answer)) => answer,
        Ok(None) => {
            return Adoption::not(
                feature_id,
                format!(
                    "flowd too old for ledger adoption: the daemon at {} does not know the \
                     ledger_verdict request; restart it onto a build that does",
                    socket.display()
                ),
            )
        }
        Err(e) => {
            let why = forge_ci::lazy_spawn::with_spawn_note(
                format!("could not ask flowd: {e}"),
                &spawned,
                socket,
            );
            return Adoption::not(feature_id, why);
        }
    };
    let Some(line) = answer.matched else {
        return match answer.newest_for_sha {
            Some(other) => Adoption::not(
                feature_id,
                format!(
                    "workflow hash mismatch: flowd's newest line for {short} (run {}) is under \
                     hash {}, the current hash is {workflow_hash}",
                    other.run_id, other.workflow_hash
                ),
            ),
            None => Adoption::not(
                feature_id,
                format!("flowd's ledger has no line for project '{project}' at {short}"),
            ),
        };
    };
    // `forgectl-ci-cancel-command`: a cancelled run is not a failed one.
    if let Some(by) = line
        .stopped_by
        .as_deref()
        .filter(|s| s.starts_with("cancelled"))
    {
        return Adoption::not(
            feature_id,
            format!(
                "flowd's newest line for {short} is a cancelled run (run {}, {by})",
                line.run_id
            ),
        );
    }
    if line.exit_code != Some(0) {
        let code = line
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "none".to_string());
        let stopped = line
            .stopped_by
            .as_deref()
            .map(|s| format!(", stopped by {s}"))
            .unwrap_or_default();
        return Adoption::not(
            feature_id,
            format!(
                "flowd's newest line for {short} did not pass (run {}, exit {code}{stopped})",
                line.run_id
            ),
        );
    }

    // A light-profile line counts only for a diff that profile covers. No
    // such line should exist otherwise, since `run_ci` picks the profile from
    // this same diff; this makes that assumption explicit.
    let profile = line_profile(line.workflow_source.as_deref());
    if let Some(name) = &profile {
        let Some(pinned) = crate::scope::pinned_profiles(db, &trunk)
            .into_iter()
            .find(|p| &p.name == name)
        else {
            return Adoption::not(
                feature_id,
                format!(
                    "flowd's line for {short} (run {}) ran ci profile '{name}', which trunk does                      not pin",
                    line.run_id
                ),
            );
        };
        let worktree = forge_git::git_worktree_for_branch(&db.features[feature_id].branch_name);
        let changed = match crate::scope::changed_paths(worktree.as_deref(), &trunk, &sha) {
            Ok(changed) => changed,
            Err(why) => return Adoption::not(feature_id, why),
        };
        let outside: Vec<&String> = changed
            .iter()
            .filter(|path| {
                !pinned
                    .when_only
                    .iter()
                    .any(|glob| forge_core::ownership::glob_covers(glob, path))
            })
            .collect();
        if changed.is_empty() || !outside.is_empty() {
            return Adoption::not(
                feature_id,
                format!(
                    "profile-outside-diff: flowd's line for {short} (run {}) ran ci profile                      '{name}', but the diff against {trunk} touches paths outside its when_only:                      {}",
                    line.run_id,
                    if outside.is_empty() {
                        "(no changed paths)".to_string()
                    } else {
                        outside
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                ),
            );
        }
    }

    // An unmarked line says nothing about which command ran: it may predate
    // the mark. The label never claims more than the ledger recorded.
    let label = profile.as_deref().unwrap_or(UNKNOWN_PROFILE).to_string();
    let provenance = format!(
        "adopted from flowd ledger: run_id={} ts={} step={} sha={} workflow_hash={} exit=0 \
         profile={}",
        line.run_id, line.ts, line.step_id, sha, workflow_hash, label
    );
    // The config-keyed result too, so a project on `required_checks` sees
    // the same evidence. No receipt: this node did not watch the run.
    if let Some(store) = db.config().store_path.clone() {
        let record = forge_core::plan::results::StepResultFile {
            format_version: forge_core::plan::results::RESULT_FORMAT_VERSION,
            sha: sha.clone(),
            workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
            workflow_hash: workflow_hash.clone(),
            image: db.effective_ci_image().to_string(),
            step: "ci".to_string(),
            conclusion: forge_core::StepConclusion::Success,
            tests_collected: 0,
            tests_executed: 0,
            tests_skipped: 0,
            recorded_at: line.ts.parse().unwrap_or(0),
            receipt: None,
            selection: Vec::new(),
            profile: Some(label.clone()),
            job_evidence: None,
            sandbox: None,
            prefetch: None,
            package_selection: None,
            // This node did not watch the run, so it knows no trace of it
            // either — the same reason there is no receipt above.
            trace_id: None,
            speculative_tree: None,
            speculative_entries: Vec::new(),
            per_check: Vec::new(),
            infrastructure_class: None,
            attempts: Vec::new(),
        };
        let _ = forge_core::plan::results::write_step_result(&store, &record);
    }
    let f = db.features.get_mut(feature_id).expect("looked up above");
    f.ci_checks_green = true;
    f.ci_interrupted = false;
    f.ci_infrastructure_class = None;
    f.ci_tests_collected = 0;
    f.ci_tests_executed = 0;
    f.ci_tests_skipped = 0;
    f.ci_head_sha = Some(sha);
    // An adopted line is judged against the branch's own diff above, so it
    // covers the code at this head by itself.
    f.ci_code_sha = None;
    // The ledger's run id is flowd's, not a client log partition: leave the
    // log link empty rather than point it at a log that does not exist.
    f.ci_run_id = None;
    f.ci_output = Some(provenance.clone());
    forge_core::recompute_status(f, crate::now_secs());
    Adoption {
        adopted: true,
        message: Some(format!("{feature_id}: ledger: {provenance}")),
    }
}
