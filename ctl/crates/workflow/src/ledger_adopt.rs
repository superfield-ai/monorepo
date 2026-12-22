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

/// The suffix a scoped run appends to each group command's ledger line
/// (`forgectl-late-ci-record-keeps-counts`), so a later reader tells the
/// lines of one run's commands apart.
const COMMAND_MARK: &str = " ci-command=";

/// `source` with the mark of `command` appended, for a scoped run only.
pub(crate) fn with_command_mark(source: &str, command: &str, scoped: bool) -> String {
    if scoped {
        format!("{source}{COMMAND_MARK}{}", command_key(command))
    } else {
        source.to_string()
    }
}

fn command_key(command: &str) -> String {
    forge_core::config::fnv1a_hex(command.as_bytes())
}

/// The command key a ledger line's `workflow_source` names, if any.
fn line_command(source: Option<&str>) -> Option<&str> {
    let source = source?;
    let at = source.rfind(COMMAND_MARK)?;
    source[at + COMMAND_MARK.len()..].split_whitespace().next()
}

/// Whether a ledger line covers one part of a run: a light profile, or one command of a scoped run.
pub(crate) fn line_is_partial(source: Option<&str>) -> bool {
    line_profile(source).is_some() || line_command(source).is_some()
}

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
    // A scoped run is several steps, each its own ledger line: one passing
    // line does not say the others ran. Every group command must have one.
    let trunk = db.effective_default_branch().to_string();
    let branch_name = f.branch_name.clone();
    let group_commands = crate::scope::pinned_group_commands(db, &trunk);
    let scoped: Option<Vec<forge_core::ci_queue::CiSelection>> = if group_commands.is_empty() {
        None
    } else {
        let dir = forge_git::git_worktree_for_branch(&branch_name).or_else(|| {
            db.config()
                .project_root
                .as_ref()
                .and_then(|p| p.to_str().map(String::from))
        });
        let changed = match crate::scope::changed_paths(dir.as_deref(), &trunk, &sha) {
            Ok(changed) => changed,
            Err(why) => return Adoption::not(feature_id, why),
        };
        let default = db.effective_ci_command().to_string();
        let chosen = crate::scope::expected_selection(db, &group_commands, &default, &changed);
        if chosen.is_empty() {
            return Adoption::not(
                feature_id,
                "this project scopes CI by group, and no command is selected",
            );
        }
        Some(chosen)
    };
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
    let answer_all = answer.all_matched;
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
    if let Some(chosen) = &scoped {
        return adopt_scoped(db, feature_id, &sha, &workflow_hash, chosen, &answer_all);
    }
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
    let totals = Totals::read(db, feature_id, [&line]);
    let provenance = format!(
        "adopted from flowd ledger: run_id={} ts={} step={} sha={} workflow_hash={} exit=0 \
         profile={}{}",
        line.run_id,
        line.ts,
        line.step_id,
        sha,
        workflow_hash,
        label,
        totals.describe()
    );
    record_adoption(
        db,
        feature_id,
        &Adopted {
            sha: &sha,
            workflow_hash: &workflow_hash,
            ts: &line.ts,
            label: &label,
            selection: &[],
            totals: &totals,
            provenance: &provenance,
        },
    );
    totals.remove_reports();
    Adoption {
        adopted: true,
        message: Some(format!("{feature_id}: ledger: {provenance}")),
    }
}

/// The test evidence of the runs an adoption stands for, read from the reports
/// flowd delivered for them (`forgectl-late-ci-record-keeps-counts`). A run
/// whose report is gone, or was never written, adds nothing: that is the
/// unknown reading `check-merge-ready` already gives a count of `0`.
struct Totals {
    base: Option<std::path::PathBuf>,
    run_ids: Vec<String>,
    collected: u32,
    executed: u32,
    skipped: Vec<forge_core::CiSkip>,
    per_check: Vec<forge_core::CheckOutcome>,
    package_selection: Option<forge_core::package_selection::PackageSelection>,
    reports: usize,
}

impl Totals {
    fn read<'a>(
        db: &Database,
        feature_id: &str,
        lines: impl IntoIterator<Item = &'a forge_core::bound::wire::LedgerVerdictLine>,
    ) -> Self {
        // The directory the run's reports were named in: its worktree, or this
        // process's own directory when the branch had none.
        let base = db
            .features
            .get(feature_id)
            .and_then(|f| forge_git::git_worktree_for_branch(&f.branch_name))
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_dir().ok());
        let mut totals = Totals {
            base,
            run_ids: Vec::new(),
            collected: 0,
            executed: 0,
            skipped: Vec::new(),
            per_check: Vec::new(),
            package_selection: None,
            reports: 0,
        };
        for line in lines {
            totals.run_ids.push(line.run_id.clone());
            let Some(base) = &totals.base else { continue };
            let Some(evidence) = forge_ci::read_delivered_report(base, &line.run_id) else {
                continue;
            };
            totals.reports += 1;
            totals.collected += evidence.collected;
            totals.executed += evidence.executed;
            totals.skipped.extend(evidence.skipped);
            totals.per_check.extend(evidence.per_check);
            if evidence.selection.is_some() {
                totals.package_selection = evidence.selection;
            }
        }
        totals
    }

    /// What the provenance says of the counts, empty when no report was found.
    fn describe(&self) -> String {
        if self.reports == 0 {
            return String::new();
        }
        format!(
            " tests_collected={} tests_executed={} tests_skipped={}",
            self.collected,
            self.executed,
            self.skipped.len()
        )
    }

    /// The reports are recorded now, so they are not kept.
    fn remove_reports(&self) {
        if let Some(base) = &self.base {
            for id in &self.run_ids {
                forge_ci::remove_delivered_report(base, id);
            }
        }
    }
}

/// What an adoption writes.
struct Adopted<'a> {
    sha: &'a str,
    workflow_hash: &'a str,
    ts: &'a str,
    label: &'a str,
    selection: &'a [forge_core::ci_queue::CiSelection],
    totals: &'a Totals,
    provenance: &'a str,
}

/// Record a green run flowd's ledger vouches for: the config-keyed step
/// result, then the feature's own CI fields.
fn record_adoption(db: &mut Database, feature_id: &str, adopted: &Adopted<'_>) {
    let totals = adopted.totals;
    // The config-keyed result too, so a project on `required_checks` sees
    // the same evidence. No receipt: this node did not watch the run.
    if let Some(store) = db.config().store_path.clone() {
        let record = forge_core::plan::results::StepResultFile {
            format_version: forge_core::plan::results::RESULT_FORMAT_VERSION,
            sha: adopted.sha.to_string(),
            workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
            workflow_hash: adopted.workflow_hash.to_string(),
            image: db.effective_ci_image().to_string(),
            step: "ci".to_string(),
            conclusion: forge_core::StepConclusion::Success,
            tests_collected: totals.collected,
            tests_executed: totals.executed,
            tests_skipped: totals.skipped.len() as u32,
            recorded_at: adopted.ts.parse().unwrap_or(0),
            receipt: None,
            selection: adopted.selection.to_vec(),
            profile: Some(adopted.label.to_string()),
            job_evidence: None,
            sandbox: None,
            prefetch: None,
            package_selection: totals.package_selection.clone(),
            // This node did not watch the run, so it knows no trace of it
            // either: the same reason there is no receipt above.
            trace_id: None,
            speculative_tree: None,
            speculative_entries: Vec::new(),
            per_check: totals.per_check.clone(),
            infrastructure_class: None,
            attempts: Vec::new(),
        };
        let _ = forge_core::plan::results::write_step_result(&store, &record);
    }
    let f = db
        .features
        .get_mut(feature_id)
        .expect("looked up by the caller");
    f.ci_checks_green = true;
    f.ci_interrupted = false;
    f.ci_infrastructure_class = None;
    f.ci_tests_collected = totals.collected;
    f.ci_tests_executed = totals.executed;
    f.ci_tests_skipped = totals.skipped.len() as u32;
    f.ci_head_sha = Some(adopted.sha.to_string());
    // An adopted line is judged against the branch's own diff above, so it
    // covers the code at this head by itself.
    f.ci_code_sha = None;
    // The ledger's run id is flowd's, not a client log partition: leave the
    // log link empty rather than point it at a log that does not exist.
    f.ci_run_id = None;
    f.ci_output = Some(adopted.provenance.to_string());
    forge_core::recompute_status(f, crate::now_secs());
}

/// Adopt a scoped run: green only when every selected group command has a
/// passing ledger line of its own, and the counts are the sum of theirs.
fn adopt_scoped(
    db: &mut Database,
    feature_id: &str,
    sha: &str,
    workflow_hash: &str,
    chosen: &[forge_core::ci_queue::CiSelection],
    all: &[forge_core::bound::wire::LedgerVerdictLine],
) -> Adoption {
    let short = &sha[..sha.len().min(8)];
    if all.is_empty() {
        return Adoption::not(
            feature_id,
            "flowd too old for ledger adoption of a scoped run: its answer lists no line but the \
             newest; restart it onto a build that lists every line",
        );
    }
    let mut lines: Vec<&forge_core::bound::wire::LedgerVerdictLine> = Vec::new();
    for selection in chosen {
        let key = command_key(&selection.command);
        let newest = all
            .iter()
            .rev()
            .find(|l| line_command(l.workflow_source.as_deref()) == Some(key.as_str()));
        let Some(line) = newest else {
            return Adoption::not(
                feature_id,
                format!(
                    "flowd's ledger has no line for `{}` at {short}: a scoped run is green only \
                     when every selected command passed",
                    selection.command
                ),
            );
        };
        if let Some(by) = line
            .stopped_by
            .as_deref()
            .filter(|s| s.starts_with("cancelled"))
        {
            return Adoption::not(
                feature_id,
                format!(
                    "flowd's newest line for `{}` at {short} is a cancelled run (run {}, {by})",
                    selection.command, line.run_id
                ),
            );
        }
        if line.exit_code != Some(0) {
            let code = line
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "none".to_string());
            return Adoption::not(
                feature_id,
                format!(
                    "flowd's newest line for `{}` at {short} did not pass (run {}, exit {code})",
                    selection.command, line.run_id
                ),
            );
        }
        if !lines.iter().any(|l| l.run_id == line.run_id) {
            lines.push(line);
        }
    }
    let totals = Totals::read(db, feature_id, lines.iter().copied());
    let last = lines.last().expect("a selection is never empty");
    let ids: Vec<&str> = lines.iter().map(|l| l.run_id.as_str()).collect();
    let provenance = format!(
        "adopted from flowd ledger: run_id={} ts={} step={} sha={} workflow_hash={} exit=0 \
         profile=scoped groups={}{}",
        ids.join(","),
        last.ts,
        last.step_id,
        sha,
        workflow_hash,
        chosen.len(),
        totals.describe()
    );
    record_adoption(
        db,
        feature_id,
        &Adopted {
            sha,
            workflow_hash,
            ts: &last.ts,
            label: "scoped",
            selection: chosen,
            totals: &totals,
            provenance: &provenance,
        },
    );
    totals.remove_reports();
    Adoption {
        adopted: true,
        message: Some(format!("{feature_id}: ledger: {provenance}")),
    }
}

#[cfg(test)]
mod mark_tests {
    use super::*;

    /// `forgectl-late-ci-record-keeps-counts`: the mark a scoped run writes is
    /// the key the reader looks the command up by, and an unscoped run writes
    /// none.
    #[test]
    fn a_scoped_line_names_its_command_and_an_unscoped_line_does_not() {
        let marked = with_command_mark("the project file", "cargo test -p a", true);
        assert_eq!(
            line_command(Some(&marked)),
            Some(command_key("cargo test -p a").as_str())
        );
        assert_ne!(
            line_command(Some(&marked)),
            Some(command_key("cargo test -p b").as_str())
        );
        let plain = with_command_mark("the project file", "cargo test -p a", false);
        assert_eq!(plain, "the project file");
        assert_eq!(line_command(Some(&plain)), None);
        assert_eq!(line_profile(Some(&marked)), None);
    }
}
