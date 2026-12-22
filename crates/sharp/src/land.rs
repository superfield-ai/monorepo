//! `land <branch> [--target <ref>] [--no-push] [--fission] [--dry-run]`:
//! gate, compare-and-swap and push a clean projection, or land the landable
//! prefix (`docs/git-backed-design.md` §7, §8, §12).
//!
//! The plain path, as §8 lists it:
//! 1. the projection must be clean; on a dilemma the terms are printed and
//!    the verb exits 2;
//! 2. the gate (§7): the projection tree is extracted into a scratch
//!    directory the library creates, the detected or configured gate command
//!    runs there with a timeout, the pre-merge hooks of `hooks.rs` run in the
//!    same directory, and the directory is deleted whichever way it went.
//!    The incremental rule skips the gate on a retry when the trunk delta
//!    since the last gated trunk is disjoint from the branch's footprint;
//! 3. a two-parent merge commit of the projection tree, parents target tip
//!    then branch tip;
//! 4. compare-and-swap of the target against the tip the projection was
//!    computed from; a lost swap recomputes the projection and retries, a
//!    bounded number of times;
//! 5. the operation log (§8.1) and the dependent projections (§6);
//! 6. the push, unless `--no-push` or no remote: a rejected push is a lost
//!    compare-and-swap one hop away, so the remote tip is fetched, the local
//!    target fast-forwarded onto it, and the landing retried.
//!
//! `--fission` (§12) walks the changesets of `target..branch` oldest first,
//! merges each onto the current trunk, lands the clean ones whose footprint
//! avoids the conflict set one by one through the same gate and swap, and
//! re-parents the rest as new changesets carrying `Supersedes:` on
//! `<branch>-deferred`.
//!
//! The gate command and the hooks are the only subprocesses the product
//! starts (§2.4, §7).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Value};
use std::path::PathBuf;

use crate::cargo_check::{CheckRequest, CheckRunner, HostCheck, SandboxedCheck};
use crate::changeset::{self, Footprint, FOOTPRINT_NOTES};
use crate::error::SharpError;
use crate::gitlib::{self, ObjectId, Repo};
use crate::hooks;
use crate::ops::{self, RefMove};
use crate::projection_git::{self, ConflictNote, Projection, Term, CONFLICT_NOTES};
use crate::task;

const ABOUT: &str =
    "Gate, compare-and-swap and push a clean projection, or land the landable prefix (§7, §8, §12).";

/// How many times a landing retries a lost compare-and-swap, locally or at
/// the remote, before exiting 3.
pub const MAX_ATTEMPTS: usize = 8;

/// The gate's default wall-clock budget in seconds.
pub const DEFAULT_GATE_TIMEOUT_SECS: u64 = 600;

/// How many bytes of gate output the landing record keeps per stream.
const OUTPUT_TAIL: usize = 16 * 1024;

/// The explicit opt-out of the gate sandbox, shared by `land` and `projection`.
pub const TRUSTED_TREE: &str = "trusted-tree";

/// The `--trusted-tree` flag: run the gate command on the host.
pub fn trusted_tree_arg() -> Arg {
    Arg::new(TRUSTED_TREE)
        .long(TRUSTED_TREE)
        .action(ArgAction::SetTrue)
        .help("Run the gate command on the host, not in the sandbox. Only for a tree whose code you trust")
}

/// The runner the flags ask for: the host for `--trusted-tree`, else the sandbox
/// named by `SHARP_CHECK_SANDBOX`, which refuses when none is set.
pub fn runner_of(matches: &ArgMatches) -> Box<dyn CheckRunner> {
    if matches.get_flag(TRUSTED_TREE) {
        Box::new(HostCheck)
    } else {
        Box::new(SandboxedCheck::from_env())
    }
}

pub fn command() -> Command {
    Command::new("land")
        .about(ABOUT)
        .arg(Arg::new("branch").required(true).help("Branch name or ref to land"))
        .arg(
            Arg::new("target")
                .long("target")
                .value_name("REF")
                .help("Target branch; default: main, else master"),
        )
        .arg(
            Arg::new("no-push")
                .long("no-push")
                .action(ArgAction::SetTrue)
                .help("Do not push the target after landing"),
        )
        .arg(
            Arg::new("fission")
                .long("fission")
                .action(ArgAction::SetTrue)
                .help("Land the landable changesets one by one; defer the rest on <branch>-deferred (§12)"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Project and gate, move no ref"),
        )
        .arg(trusted_tree_arg())
}

pub fn run(matches: &ArgMatches, repo: &Repo) -> Result<Value, SharpError> {
    let branch = matches.get_one::<String>("branch").expect("required");
    let target = projection_git::target_or_default(repo, matches.get_one::<String>("target"))?;
    let runner = runner_of(matches);
    let opts = Options {
        no_push: matches.get_flag("no-push"),
        dry_run: matches.get_flag("dry-run"),
    };
    if matches.get_flag("fission") {
        if opts.dry_run {
            return Err(SharpError::Usage(
                "--fission and --dry-run do not combine".into(),
            ));
        }
        return print_stopped(fission_report(
            repo,
            branch,
            &target,
            &opts,
            runner.as_ref(),
        ));
    }
    print_stopped(land_report(repo, branch, &target, &opts, runner.as_ref()))
}

/// A landing that stopped: the error, and the report the verb prints beside it when there is one (§10).
#[derive(Debug)]
pub struct Stopped {
    /// What was found before the stop: the terms, the gate's output or what a fission deferred.
    pub report: Option<Value>,
    pub error: SharpError,
}

impl<E: Into<SharpError>> From<E> for Stopped {
    fn from(e: E) -> Self {
        Stopped {
            report: None,
            error: e.into(),
        }
    }
}

fn stopped(report: Value, error: SharpError) -> Stopped {
    Stopped {
        report: Some(report),
        error,
    }
}

/// The command line's half of [`Stopped`]: the report on stdout, the error to the caller. The library functions
/// print nothing, because a server that links Sharp owns its own stdout.
fn print_stopped(result: Result<Value, Stopped>) -> Result<Value, SharpError> {
    result.map_err(|s| {
        if let Some(report) = &s.report {
            println!("{report}");
        }
        s.error
    })
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub no_push: bool,
    pub dry_run: bool,
}

// ── Policy (`.sharp/policy.toml`, §4) ───────────────────────────────────────

/// What `.sharp/policy.toml` may set for a landing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    /// `[gate] command = "..."`: overrides detection. Split on whitespace.
    pub gate_command: Option<Vec<String>>,
    /// `[gate] timeout_seconds = N`.
    pub gate_timeout_secs: Option<u64>,
    /// `[push] remote = "name"`.
    pub push_remote: Option<String>,
}

/// A tiny TOML subset: `[table]` headers and `key = "string"` or
/// `key = integer` lines. Anything else is ignored.
pub fn parse_policy_toml(text: &str) -> Policy {
    let mut p = Policy::default();
    let mut table = String::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            table = line
                .trim_matches(|c| c == '[' || c == ']')
                .trim()
                .to_string();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        let string = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')));
        match (table.as_str(), key) {
            ("gate", "command") => {
                let s = string.unwrap_or(value);
                let parts: Vec<String> = s.split_whitespace().map(str::to_string).collect();
                if !parts.is_empty() {
                    p.gate_command = Some(parts);
                }
            }
            ("gate", "timeout_seconds") => {
                p.gate_timeout_secs = string.unwrap_or(value).parse().ok();
            }
            ("push", "remote") => {
                p.push_remote = string.map(str::to_string);
            }
            _ => {}
        }
    }
    p
}

/// The policy held in the tree of the trunk commit `trunk`, if `.sharp/policy.toml` is there.
///
/// The candidate tree is never an argument: a changeset controls its own tree, so a policy read from it
/// (the gate command, the timeout, the push remote) would be the changeset's own (SUITE-9).
pub fn load_trunk_policy(repo: &Repo, trunk: ObjectId) -> Result<Policy, SharpError> {
    let tree = gitlib::read_commit(repo, trunk)?.tree;
    match gitlib::tree_lookup(repo, tree, ".sharp/policy.toml")? {
        Some(e) if e.mode != "040000" => Ok(parse_policy_toml(&String::from_utf8_lossy(
            &gitlib::read_blob(repo, e.id)?,
        ))),
        _ => Ok(Policy::default()),
    }
}

// ── The gate (§7) ───────────────────────────────────────────────────────────

/// The gate command a tree asks for: `(argv, what it was detected from)`.
pub fn detect_gate(
    repo: &Repo,
    tree: ObjectId,
    policy: &Policy,
) -> Result<Option<(Vec<String>, String)>, SharpError> {
    if let Some(cmd) = &policy.gate_command {
        return Ok(Some((cmd.clone(), ".sharp/policy.toml".into())));
    }
    let has = |p: &str| -> Result<bool, SharpError> {
        Ok(gitlib::tree_lookup(repo, tree, p)?.is_some_and(|e| e.mode != "040000"))
    };
    if has("Cargo.toml")? {
        return Ok(Some((
            vec!["cargo".into(), "check".into()],
            "Cargo.toml".into(),
        )));
    }
    if has("tsconfig.json")? {
        return Ok(Some((
            vec!["tsc".into(), "--noEmit".into()],
            "tsconfig.json".into(),
        )));
    }
    if has("go.mod")? {
        return Ok(Some((
            vec!["go".into(), "vet".into(), "./...".into()],
            "go.mod".into(),
        )));
    }
    Ok(None)
}

/// A merged tree that asks for another gate than trunk's tree does, or for none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateChange {
    /// The root file that made the difference.
    pub path: String,
    pub trunk: Vec<String>,
    pub candidate: Option<Vec<String>>,
}

impl std::fmt::Display for GateChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let candidate = match &self.candidate {
            Some(c) => format!("`{}`", c.join(" ")),
            None => "no gate".into(),
        };
        write!(
            f,
            "the branch changes its own gate through {}: trunk's tree asks for `{}`, and the merged tree asks for \
             {candidate}. Name the gate in trunk's `.sharp/policy.toml` first",
            self.path,
            self.trunk.join(" ")
        )
    }
}

/// Whether merging `tree` over `trunk` changes the detected gate (§7: a branch cannot change its own gate).
/// `None` when trunk detects no gate, and when trunk's policy names one, because that one holds for every tree.
pub fn gate_change(
    repo: &Repo,
    tree: ObjectId,
    trunk: ObjectId,
) -> Result<Option<GateChange>, SharpError> {
    let policy = load_trunk_policy(repo, trunk)?;
    let trunk_tree = gitlib::read_commit(repo, trunk)?.tree;
    let Some((on_trunk, marker)) = detect_gate(repo, trunk_tree, &policy)? else {
        return Ok(None);
    };
    let (candidate, path) = match detect_gate(repo, tree, &policy)? {
        Some((command, _)) if command == on_trunk => return Ok(None),
        // A file that wins over trunk's, or trunk's file is gone and another one counts now.
        Some((command, from)) => {
            let gone = gitlib::tree_lookup(repo, tree, &marker)?.is_none();
            (Some(command), if gone { marker } else { from })
        }
        None => (None, marker),
    };
    Ok(Some(GateChange {
        path,
        trunk: on_trunk,
        candidate,
    }))
}

/// What the gate did for one tree. Serialized into the landing record.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GateReport {
    pub tree: ObjectId,
    /// `passed`, `failed`, `timed out`, `vetoed`, `skipped`, `none`, `gate changed`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_reason: Option<String>,
    pub hooks_run: usize,
    pub duration_ms: u128,
    /// The trunk commit this gate run stands for (§7 "incremental re-gate").
    pub gated_at: ObjectId,
}

impl GateReport {
    pub fn passed(&self) -> bool {
        matches!(self.status.as_str(), "passed" | "skipped" | "none")
    }
}

fn tail(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    if s.len() <= OUTPUT_TAIL {
        return s.into_owned();
    }
    let start = s.len() - OUTPUT_TAIL;
    let start = s
        .char_indices()
        .map(|(i, _)| i)
        .find(|i| *i >= start)
        .unwrap_or(start);
    format!("...{}", &s[start..])
}

/// Extract `tree` into a scratch directory, run the gate command and the
/// pre-merge hooks there, delete the directory, report. Never moves a ref.
///
/// The gate command runs candidate code, so it runs through the default
/// [`SandboxedCheck`] and refuses with [`SharpError::SandboxUnavailable`] when none is
/// configured. [`gate_with`] names the runner.
pub fn gate(repo: &Repo, tree: ObjectId, trunk: ObjectId) -> Result<GateReport, SharpError> {
    gate_with(repo, tree, trunk, &SandboxedCheck::from_env())
}

/// [`gate`] through `runner`. [`HostCheck`] is the trusted-tree opt-out. A `tree` that changes trunk's gate
/// ([`gate_change`]) does not pass, and nothing runs for it.
pub fn gate_with(
    repo: &Repo,
    tree: ObjectId,
    trunk: ObjectId,
    runner: &dyn CheckRunner,
) -> Result<GateReport, SharpError> {
    if let Some(change) = gate_change(repo, tree, trunk)? {
        return Ok(gate_changed(tree, trunk, &change));
    }
    gate_alone(repo, tree, trunk, runner)
}

/// The gate `tree` asks for, whatever trunk's tree asks for. Only for a tree that is not about to land: the honesty
/// rule asks whether a branch passes alone, and the branch may be older than trunk's gate.
pub(crate) fn gate_alone(
    repo: &Repo,
    tree: ObjectId,
    trunk: ObjectId,
    runner: &dyn CheckRunner,
) -> Result<GateReport, SharpError> {
    let started = Instant::now();
    // The policy comes from `trunk`, the target tip, never from `tree`, the candidate a changeset controls (SUITE-9).
    let policy = load_trunk_policy(repo, trunk)?;
    let detected = detect_gate(repo, tree, &policy)?;
    let timeout_secs = policy
        .gate_timeout_secs
        .unwrap_or(DEFAULT_GATE_TIMEOUT_SECS);

    let scratch = tempfile::Builder::new().prefix("sharp-gate-").tempdir()?;
    let dir = scratch.path().to_path_buf();
    // Trunk's pre-merge hooks, extracted apart from the candidate (SUITE-9).
    let hooks_scratch = tempfile::Builder::new().prefix("sharp-hooks-").tempdir()?;
    let trunk_tree = gitlib::read_commit(repo, trunk)?.tree;
    if let Some(e) = gitlib::tree_lookup(repo, trunk_tree, ".sharp/hooks/pre-merge")? {
        if e.mode == "040000" {
            gitlib::checkout_tree(
                repo,
                e.id,
                &hooks_scratch.path().join(".sharp/hooks/pre-merge"),
            )?;
        }
    }
    let result = gate_in(
        repo,
        tree,
        trunk,
        &dir,
        hooks_scratch.path(),
        detected,
        timeout_secs,
        runner,
    );
    // The directory goes whichever way the gate went (§7), even when the gate
    // left a read-only directory behind that a plain removal cannot enter.
    let removed = scratch.close().or_else(|_| {
        make_writable(&dir);
        std::fs::remove_dir_all(&dir)
    });
    let mut report = result?;
    removed?;
    report.duration_ms = started.elapsed().as_millis();
    Ok(report)
}

/// Give every directory under `dir` (and `dir` itself) owner read, write and
/// search permission, so `remove_dir_all` can unlink what a gate left behind.
/// Symlinks are not followed. `semantic_merge` uses it on its own scratch.
pub(crate) fn make_writable(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            make_writable(&entry.path());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn gate_in(
    repo: &Repo,
    tree: ObjectId,
    trunk: ObjectId,
    dir: &Path,
    hooks_root: &Path,
    detected: Option<(Vec<String>, String)>,
    timeout_secs: u64,
    runner: &dyn CheckRunner,
) -> Result<GateReport, SharpError> {
    gitlib::checkout_tree(repo, tree, dir)?;
    let mut report = GateReport {
        tree,
        status: "none".into(),
        skipped: None,
        command: None,
        detected_from: None,
        exit: None,
        stdout: None,
        stderr: None,
        hook: None,
        hook_reason: None,
        hooks_run: 0,
        duration_ms: 0,
        gated_at: trunk,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // The gate runs with the scratch directory as its working directory, so
    // the cache path must be absolute: a repository discovered from the
    // current directory has a relative git dir.
    let gate_target = std::path::absolute(repo.sharp_dir().join("gate-target"))?;
    rt.block_on(async {
        if let Some((argv, from)) = detected {
            report.command = Some(argv.clone());
            report.detected_from = Some(from);
            // The command is the candidate's own code (its build scripts, its tests), so it runs
            // through the runner: sandboxed by default, on the host only for a trusted tree.
            // A cargo gate keeps its build cache under the runtime state directory, so the
            // second landing does not rebuild the world.
            let target_dir = std::env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| gate_target.clone());
            let req = CheckRequest {
                workspace_root: dir.to_path_buf(),
                target_dir: Some(target_dir),
                command: Some(argv.clone()),
                env: vec![("SHARP_GATE".into(), "1".into())],
                // The outer timeout below reports; this one backs it up inside the runner.
                timeout: Some(Duration::from_secs(timeout_secs.saturating_add(5))),
            };
            match tokio::time::timeout(Duration::from_secs(timeout_secs), runner.run(&req)).await {
                Ok(Ok(out)) => {
                    report.exit = out.code;
                    report.stdout = Some(tail(out.stdout.as_bytes()));
                    report.stderr = Some(tail(out.stderr.as_bytes()));
                    report.status = if out.success {
                        "passed".into()
                    } else {
                        "failed".into()
                    };
                }
                // No sandbox: refuse the landing. The gate never runs on the host instead.
                Ok(Err(e @ SharpError::SandboxUnavailable(_))) => return Err(e),
                Ok(Err(e)) => {
                    report.status = "failed".into();
                    report.exit = Some(-1);
                    report.stderr = Some(format!("could not run {}: {e}", argv[0]));
                }
                Err(_) => {
                    // The drop killed the gate's process group.
                    report.status = "timed out".into();
                    report.exit = Some(137);
                    report.stderr = Some(format!("gate exceeded {timeout_secs}s"));
                }
            }
            if report.status != "passed" {
                return Ok(());
            }
        }
        // The veto hooks are trunk's, never the candidate's, so a changeset cannot delete or replace its own veto
        // (SUITE-9). They run with the candidate directory as the working directory and the hooks.rs contract (§7).
        let found = hooks::discover_hooks(hooks_root, hooks::HookEvent::PreMerge).await?;
        report.hooks_run = found.len();
        if found.is_empty() {
            return Ok(());
        }
        let context = json!({
            "event": "pre-merge",
            "tree": tree,
            "trunk": trunk,
            "candidate_root": dir,
        })
        .to_string();
        let opts = hooks::HookExecOptions {
            cwd: dir.to_path_buf(),
            context: Some(context),
            timeout_ms: timeout_secs.saturating_mul(1000),
        };
        let run = hooks::run_hooks(&found, &opts).await?;
        if !run.ok {
            let failed = run.results.last().expect("a failed run has a result");
            report.status = "vetoed".into();
            report.hook = Some(failed.hook_path.display().to_string());
            report.hook_reason = Some(if failed.timed_out {
                "timed out".into()
            } else {
                format!("exited {}: {}", failed.exit_code, failed.stderr.trim())
            });
        }
        Ok(())
    })?;
    Ok(report)
}

fn skipped(tree: ObjectId, trunk: ObjectId, why: &str) -> GateReport {
    GateReport {
        skipped: Some(why.to_string()),
        ..not_run(tree, trunk, "skipped")
    }
}

fn gate_changed(tree: ObjectId, trunk: ObjectId, change: &GateChange) -> GateReport {
    GateReport {
        command: change.candidate.clone(),
        stderr: Some(change.to_string()),
        ..not_run(tree, trunk, "gate changed")
    }
}

fn not_run(tree: ObjectId, trunk: ObjectId, status: &str) -> GateReport {
    GateReport {
        tree,
        status: status.into(),
        skipped: None,
        command: None,
        detected_from: None,
        exit: None,
        stdout: None,
        stderr: None,
        hook: None,
        hook_reason: None,
        hooks_run: 0,
        duration_ms: 0,
        gated_at: trunk,
    }
}

/// The refusal a failed gate turns into (exit 2).
fn gate_refusal(report: &GateReport) -> SharpError {
    match report.status.as_str() {
        "vetoed" => SharpError::HookVeto {
            hook: report.hook.clone().unwrap_or_default(),
            reason: report.hook_reason.clone().unwrap_or_default(),
        },
        "gate changed" => SharpError::Refused(format!(
            "gate changed: {}",
            report.stderr.as_deref().unwrap_or("")
        )),
        _ => SharpError::MergeRefused {
            diagnostics: format!(
                "gate {} ({}): {}",
                report.status,
                report
                    .command
                    .as_ref()
                    .map(|c| c.join(" "))
                    .unwrap_or_default(),
                report.stderr.as_deref().unwrap_or("").trim()
            ),
        },
    }
}

// ── Footprints and the incremental rule (§7) ────────────────────────────────

/// Every path the changesets of `target..branch` wrote or read.
pub fn branch_footprint(
    repo: &Repo,
    branch_tip: ObjectId,
    target_tip: ObjectId,
) -> Result<BTreeSet<String>, SharpError> {
    let mut paths = BTreeSet::new();
    for c in gitlib::rev_walk(repo, &[branch_tip], &[target_tip])? {
        paths.extend(footprint_paths(&changeset::footprint_of(repo, c)?));
    }
    Ok(paths)
}

fn footprint_paths(fp: &Footprint) -> BTreeSet<String> {
    fp.writes.iter().chain(fp.reads.iter()).cloned().collect()
}

/// The paths that changed between two trunk commits.
fn trunk_delta(repo: &Repo, old: ObjectId, new: ObjectId) -> Result<Vec<String>, SharpError> {
    let a = gitlib::read_commit(repo, old)?.tree;
    let b = gitlib::read_commit(repo, new)?.tree;
    changeset::changed_paths(repo, a, b)
}

/// Decide whether a tree gated against `gated_at` needs the gate again now
/// that trunk is `trunk`: no when the trunk delta is disjoint from the
/// footprint. Returns the reason to skip, or the overlap that forces a run.
fn regate_decision(
    repo: &Repo,
    gated_at: Option<ObjectId>,
    trunk: ObjectId,
    footprint: &BTreeSet<String>,
) -> Result<Result<String, Vec<String>>, SharpError> {
    match gated_at {
        None => Ok(Err(Vec::new())),
        Some(g) if g == trunk => Ok(Ok(format!("already gated against trunk {g}"))),
        Some(g) => {
            let delta = trunk_delta(repo, g, trunk)?;
            let overlap: Vec<String> = delta
                .into_iter()
                .filter(|p| footprint.contains(p))
                .collect();
            if overlap.is_empty() {
                Ok(Ok(format!(
                    "incremental: trunk moved {g} -> {trunk} on paths disjoint from the footprint"
                )))
            } else {
                Ok(Err(overlap))
            }
        }
    }
}

/// How far back in the operation log `remembered_gate` looks for a projection
/// commit of the branch.
const GATE_LOOKBACK_OPS: usize = 256;

/// The trunk commit the gate last ran against for `branch_tip` (§7): from the
/// note of the live projection, else from the newest projection commit the
/// operation log names for `projection_ref`. The ref itself goes when trunk
/// moves (§6), but the note stays on the commit, so a dry run or a landing
/// another process overtook still spares the gate on a disjoint trunk delta.
/// The tree the gate ran on comes with it, for [`same_but_for_trunk`].
fn remembered_gate(
    repo: &Repo,
    projection_ref: &str,
    branch_tip: ObjectId,
) -> Result<Option<Gated>, SharpError> {
    let gate_of = |commit: ObjectId| -> Result<Option<Gated>, SharpError> {
        let at = projection_git::load_note(repo, commit)?
            .filter(|n| n.branch_tip == branch_tip)
            .and_then(|n| n.gated_at);
        Ok(match at {
            Some(trunk) => Some(Gated {
                trunk,
                tree: gitlib::read_commit(repo, commit)?.tree,
            }),
            None => None,
        })
    };
    if let Some(commit) = gitlib::ref_target(repo, projection_ref)? {
        if let Some(g) = gate_of(commit)? {
            return Ok(Some(g));
        }
    }
    for logged in ops::history(repo, Some(GATE_LOOKBACK_OPS))? {
        for m in logged.op.moves.iter().filter(|m| m.name == projection_ref) {
            let Some(after) = m.after else { continue };
            if let Some(g) = gate_of(after)? {
                return Ok(Some(g));
            }
        }
    }
    Ok(None)
}

/// A gate that passed: the trunk commit it stands for and the tree it ran on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Gated {
    trunk: ObjectId,
    tree: ObjectId,
}

/// Whether `tree` is the gated tree but for paths trunk changed since. A later answer to a term changes the merge
/// of the same two tips, and no gate ran on that one.
fn same_but_for_trunk(
    repo: &Repo,
    gated: Gated,
    tree: ObjectId,
    trunk: ObjectId,
) -> Result<bool, SharpError> {
    let delta: BTreeSet<String> = trunk_delta(repo, gated.trunk, trunk)?.into_iter().collect();
    Ok(changeset::changed_paths(repo, gated.tree, tree)?
        .iter()
        .all(|p| delta.contains(p)))
}

// ── The plain path (§8) ─────────────────────────────────────────────────────

fn open_episode(repo: &Repo) -> Result<Option<String>, SharpError> {
    Ok(task::load_current(repo)?.map(|t| t.episode))
}

/// The remote a landing pushes to: the trunk policy's, else `origin` when it is
/// configured. `None` means no push. `trunk` is the commit the landing started from, so the
/// changeset being landed cannot set the remote (SUITE-9).
fn push_remote(repo: &Repo, trunk: ObjectId) -> Result<Option<(String, String)>, SharpError> {
    let policy = load_trunk_policy(repo, trunk)?;
    let name = policy.push_remote.unwrap_or_else(|| "origin".into());
    Ok(gitlib::remote_url(repo, &name, true)?.map(|url| (name, url)))
}

/// The dilemma output: the projection's own object, tagged with the verb,
/// which the verb prints on stdout before the exit-2 error goes to stderr (§8 step 1).
fn dilemma(p: Projection) -> Stopped {
    let mut out = p.to_json();
    out["verb"] = json!("land");
    stopped(
        out,
        SharpError::Dilemma(format!(
            "{} unresolved term(s): the projection of {} over {} must be clean to land",
            p.note.terms.len(),
            p.note.branch,
            p.note.target
        )),
    )
}

/// Land `branch` into `target` (§8).
pub fn land(repo: &Repo, branch: &str, target: &str, opts: &Options) -> Result<Value, SharpError> {
    land_with(repo, branch, target, opts, &SandboxedCheck::from_env())
}

/// [`land`] with the gate command run through `runner`.
pub fn land_with(
    repo: &Repo,
    branch: &str,
    target: &str,
    opts: &Options,
    runner: &dyn CheckRunner,
) -> Result<Value, SharpError> {
    land_report(repo, branch, target, opts, runner).map_err(|s| s.error)
}

/// [`land_with`], keeping the report of a landing that stopped.
pub fn land_report(
    repo: &Repo,
    branch: &str,
    target: &str,
    opts: &Options,
    runner: &dyn CheckRunner,
) -> Result<Value, Stopped> {
    let branch_ref = projection_git::full_ref(branch);
    let target_ref = projection_git::full_ref(target);
    if branch_ref == target_ref {
        return Err(SharpError::Usage(format!("{branch_ref} cannot land into itself")).into());
    }
    let episode = open_episode(repo)?;

    // A gate that already ran for this branch tip carries over (§7).
    let mut gated: Option<Gated> = match gitlib::ref_target(repo, &branch_ref)? {
        Some(tip) => remembered_gate(
            repo,
            &projection_git::projection_ref(&target_ref, &branch_ref),
            tip,
        )?,
        None => None,
    };

    let mut attempts = Vec::new();
    let mut last_cas: Option<SharpError> = None;
    for attempt in 1..=MAX_ATTEMPTS {
        let p = projection_git::ensure_with(repo, branch, target, runner)?;
        if !p.is_clean() {
            return Err(dilemma(p));
        }
        let target_tip = p.note.target_tip;
        let branch_tip = p.note.branch_tip;
        if gitlib::merge_base(repo, branch_tip, target_tip)? == Some(branch_tip) {
            return Err(SharpError::Refused(format!(
                "{} is already reachable from {}: nothing to land",
                p.note.branch, p.note.target
            ))
            .into());
        }
        let footprint = branch_footprint(repo, branch_tip, target_tip)?;

        // 2. the gate, or the incremental skip
        let gated_at = match gated {
            Some(g) if same_but_for_trunk(repo, g, p.tree, target_tip)? => Some(g.trunk),
            _ => None,
        };
        // A skipped gate must still be trunk's gate, so this is asked before the skip.
        let change = gate_change(repo, p.tree, target_tip)?;
        let report = match regate_decision(repo, gated_at, target_tip, &footprint)? {
            Ok(why) if change.is_none() => skipped(p.tree, gated_at.unwrap_or(target_tip), &why),
            decision => {
                let overlap = decision.err().unwrap_or_default();
                let r = gate_with(repo, p.tree, target_tip, runner)?;
                if !r.passed() {
                    let out = json!({
                        "verb": "land",
                        "status": "refused",
                        "branch": p.note.branch,
                        "target": p.note.target,
                        "projection": p.commit,
                        "tree": p.tree,
                        "regate_overlap": overlap,
                        "gate": r,
                        "attempts": attempts,
                    });
                    return Err(stopped(out, gate_refusal(&r)));
                }
                r
            }
        };
        gated = Some(Gated {
            trunk: report.gated_at,
            tree: p.tree,
        });
        projection_git::set_gated_at(repo, p.commit, report.gated_at)?;

        if opts.dry_run {
            return Ok(json!({
                "verb": "land",
                "status": "dry-run",
                "branch": p.note.branch,
                "target": p.note.target,
                "projection": p.commit,
                "tree": p.tree,
                "would_parent": [target_tip, branch_tip],
                "footprint": footprint,
                "gate": report,
                "attempts": attempts,
            }));
        }

        // 3. the merge commit
        let message = format!(
            "land {} into {}\n\nProjection: {}\nGated-At: {}\n",
            p.note.branch, p.note.target, p.commit, report.gated_at
        );
        let commit = gitlib::write_commit(repo, p.tree, &[target_tip, branch_tip], &message)?;

        // 4. compare-and-swap
        match gitlib::update_ref_cas(
            repo,
            &target_ref,
            commit,
            Some(target_tip),
            &format!("land {}", p.note.branch),
        ) {
            Ok(()) => {}
            Err(e @ SharpError::RefCasFailed { .. }) => {
                attempts.push(json!({
                    "attempt": attempt,
                    "lost": "local",
                    "expected": target_tip,
                    "gate": report.status,
                }));
                last_cas = Some(e);
                continue;
            }
            Err(e) => return Err(e.into()),
        }

        // 5. the log and the dependent projections
        let moves = vec![RefMove {
            name: target_ref.clone(),
            before: Some(target_tip),
            after: Some(commit),
        }];
        ops::record(repo, "land", &moves, episode.as_deref())?;
        let invalidated = projection_git::invalidate(repo, &target_ref)?;

        // 6. the push
        let mut push_json = json!({ "skipped": "--no-push" });
        if !opts.no_push {
            match push_remote(repo, target_tip)? {
                None => push_json = json!({ "skipped": "no push remote configured" }),
                Some((name, url)) => match gitlib::push(repo, &url, &target_ref, commit) {
                    Ok(out) => {
                        push_json = json!({
                            "remote": name, "url": out.url, "before": out.before,
                            "after": out.after, "mode": out.mode, "objects": out.objects,
                        });
                        track_remote(repo, &name, &target_ref, commit)?;
                    }
                    Err(SharpError::Refused(why)) | Err(SharpError::Git(why)) => {
                        // The same compare-and-swap one hop away (§8 step 6):
                        // bring the remote tip here, fast-forward onto it, retry.
                        let remote_tip = recover_from_rejected_push(
                            repo,
                            &name,
                            &target_ref,
                            commit,
                            episode.as_deref(),
                            &why,
                        )?;
                        attempts.push(json!({
                            "attempt": attempt,
                            "lost": "remote",
                            "remote": name,
                            "reason": why,
                            "abandoned": commit,
                            "trunk_now": remote_tip,
                            "gate": report.status,
                        }));
                        last_cas = Some(SharpError::RefCasFailed {
                            ref_name: format!("{name}/{}", projection_git::short_ref(&target_ref)),
                            expected: target_tip.to_hex(),
                            observed: remote_tip.to_hex(),
                        });
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                },
            }
        }

        return Ok(json!({
            "verb": "land",
            "status": "landed",
            "branch": p.note.branch,
            "target": p.note.target,
            "ref": target_ref,
            "commit": commit,
            "tree": p.tree,
            "parents": [target_tip, branch_tip],
            "projection": p.commit,
            "footprint": footprint,
            "gate": report,
            "attempts": attempts,
            "moves": moves,
            "invalidated": invalidated,
            "push": push_json,
            "episode": episode,
        }));
    }
    Err(last_cas
        .unwrap_or_else(|| SharpError::Git("land: retries exhausted".into()))
        .into())
}

/// After a push, the tracking ref follows the remote.
fn track_remote(
    repo: &Repo,
    remote: &str,
    target_ref: &str,
    tip: ObjectId,
) -> Result<(), SharpError> {
    let Some(branch) = target_ref.strip_prefix("refs/heads/") else {
        return Ok(());
    };
    let local = format!("refs/remotes/{remote}/{branch}");
    let before = gitlib::ref_target(repo, &local)?;
    if before == Some(tip) {
        return Ok(());
    }
    gitlib::update_ref_cas(repo, &local, tip, before, "land push")?;
    Ok(())
}

/// A rejected push: fetch the remote, require its tip to descend from the
/// trunk we landed on, and fast-forward the local target from our abandoned
/// merge commit onto that tip. The abandoned commit stays addressable; the
/// move is logged (§8.1). Returns the new local trunk.
fn recover_from_rejected_push(
    repo: &Repo,
    remote: &str,
    target_ref: &str,
    ours: ObjectId,
    episode: Option<&str>,
    why: &str,
) -> Result<ObjectId, SharpError> {
    let Some(branch) = target_ref.strip_prefix("refs/heads/") else {
        return Err(SharpError::Refused(format!(
            "push of {target_ref} rejected: {why}"
        )));
    };
    gitlib::fetch(repo, remote)?;
    let tracking = format!("refs/remotes/{remote}/{branch}");
    let remote_tip = gitlib::ref_target(repo, &tracking)?.ok_or_else(|| {
        SharpError::Refused(format!(
            "push rejected ({why}) and {tracking} is absent after fetch"
        ))
    })?;
    let our_base = gitlib::read_commit(repo, ours)?.parents[0];
    if gitlib::merge_base(repo, remote_tip, our_base)? != Some(our_base) {
        return Err(SharpError::Refused(format!(
            "push rejected ({why}) and the remote {branch} at {remote_tip} does not descend from {our_base}"
        )));
    }
    gitlib::update_ref_cas(
        repo,
        target_ref,
        remote_tip,
        Some(ours),
        "land: follow remote after rejected push",
    )?;
    ops::record(
        repo,
        "land",
        &[RefMove {
            name: target_ref.to_string(),
            before: Some(ours),
            after: Some(remote_tip),
        }],
        episode,
    )?;
    projection_git::invalidate(repo, target_ref)?;
    Ok(remote_tip)
}

// ── Fission (§12) ───────────────────────────────────────────────────────────

/// One landed changeset of a fission.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Landed {
    pub changeset: ObjectId,
    pub change: Option<String>,
    pub merge: ObjectId,
    pub tree: ObjectId,
    pub gate: String,
}

/// One deferred changeset of a fission.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Deferred {
    pub old: ObjectId,
    pub new: ObjectId,
    pub change: Option<String>,
    /// `conflict`, `footprint` (touches a path an earlier deferral touched),
    /// or `gate`.
    pub reason: String,
    pub terms: Vec<Term>,
    pub footprint: Footprint,
}

fn trailer<'a>(c: &'a gitlib::Commit, key: &str) -> Option<&'a str> {
    c.trailers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// Land the landable changesets of `branch` one by one; defer the rest as
/// superseding changesets on `<branch>-deferred` (§12).
pub fn fission(
    repo: &Repo,
    branch: &str,
    target: &str,
    opts: &Options,
) -> Result<Value, SharpError> {
    fission_with(repo, branch, target, opts, &SandboxedCheck::from_env())
}

/// [`fission`] with the gate command run through `runner`.
pub fn fission_with(
    repo: &Repo,
    branch: &str,
    target: &str,
    opts: &Options,
    runner: &dyn CheckRunner,
) -> Result<Value, SharpError> {
    fission_report(repo, branch, target, opts, runner).map_err(|s| s.error)
}

/// [`fission_with`], keeping the report of a fission that stopped.
pub fn fission_report(
    repo: &Repo,
    branch: &str,
    target: &str,
    opts: &Options,
    runner: &dyn CheckRunner,
) -> Result<Value, Stopped> {
    let branch_ref = projection_git::full_ref(branch);
    let target_ref = projection_git::full_ref(target);
    if branch_ref == target_ref {
        return Err(SharpError::Usage(format!("{branch_ref} cannot land into itself")).into());
    }
    let deferred_ref = format!("{branch_ref}-deferred");
    if gitlib::ref_target(repo, &deferred_ref)?.is_some() {
        return Err(SharpError::Refused(format!(
            "{deferred_ref} exists; land or undo it before another fission of {branch}"
        ))
        .into());
    }
    let branch_tip = gitlib::ref_target(repo, &branch_ref)?
        .ok_or_else(|| SharpError::RefNotFound(branch_ref.clone()))?;
    let mut trunk = gitlib::ref_target(repo, &target_ref)?
        .ok_or_else(|| SharpError::RefNotFound(target_ref.clone()))?;
    let start_trunk = trunk;
    let episode = open_episode(repo)?;

    let mut changesets = gitlib::rev_walk(repo, &[branch_tip], &[trunk])?;
    changesets.reverse(); // oldest first
    if changesets.is_empty() {
        return Err(
            SharpError::Refused(format!("{branch} has no changeset that {target} lacks")).into(),
        );
    }

    let mut landed: Vec<Landed> = Vec::new();
    let mut pending: Vec<(ObjectId, String, Vec<Term>)> = Vec::new();
    let mut conflict_set: BTreeSet<String> = BTreeSet::new();
    let mut moves: Vec<RefMove> = Vec::new();

    for c in changesets {
        let commit = gitlib::read_commit(repo, c)?;
        let fp = changeset::footprint_of(repo, c)?;
        let paths = footprint_paths(&fp);
        let base_tree = match commit.parents.first() {
            Some(p) => Some(gitlib::read_commit(repo, *p)?.tree),
            None => None,
        };

        // A changeset that touches what an earlier deferral touched follows it.
        if paths.iter().any(|p| conflict_set.contains(p)) {
            conflict_set.extend(paths);
            pending.push((c, "footprint".into(), Vec::new()));
            continue;
        }

        // Merge onto the current trunk, retrying a lost swap on a fresh trunk.
        let mut outcome: Option<Landed> = None;
        let mut deferral: Option<(String, Vec<Term>)> = None;
        for _ in 0..MAX_ATTEMPTS {
            let trunk_tree = gitlib::read_commit(repo, trunk)?.tree;
            let (tree, terms) =
                projection_git::merge_with_ladder(repo, base_tree, commit.tree, trunk_tree)?;
            if !terms.is_empty() {
                deferral = Some(("conflict".into(), terms));
                break;
            }
            let report = gate_with(repo, tree, trunk, runner)?;
            if !report.passed() {
                deferral = Some(("gate".into(), Vec::new()));
                break;
            }
            let message = format!(
                "land {} into {} (fission)\n\nChangeset: {}\nGated-At: {}\n",
                projection_git::short_ref(&branch_ref),
                projection_git::short_ref(&target_ref),
                c,
                trunk
            );
            let merge = gitlib::write_commit(repo, tree, &[trunk, c], &message)?;
            match gitlib::update_ref_cas(
                repo,
                &target_ref,
                merge,
                Some(trunk),
                &format!("land --fission {c}"),
            ) {
                Ok(()) => {
                    moves.push(RefMove {
                        name: target_ref.clone(),
                        before: Some(trunk),
                        after: Some(merge),
                    });
                    ops::record(repo, "land", &moves[moves.len() - 1..], episode.as_deref())?;
                    projection_git::invalidate(repo, &target_ref)?;
                    trunk = merge;
                    outcome = Some(Landed {
                        changeset: c,
                        change: trailer(&commit, "Change").map(str::to_string),
                        merge,
                        tree,
                        gate: report.status,
                    });
                    break;
                }
                Err(SharpError::RefCasFailed { .. }) => {
                    trunk = gitlib::ref_target(repo, &target_ref)?
                        .ok_or_else(|| SharpError::RefNotFound(target_ref.clone()))?;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        match (outcome, deferral) {
            (Some(l), _) => landed.push(l),
            (None, Some((reason, terms))) => {
                conflict_set.extend(paths);
                conflict_set.extend(terms.iter().map(|t| t.path.clone()));
                pending.push((c, reason, terms));
            }
            (None, None) => {
                return Err(SharpError::RefCasFailed {
                    ref_name: target_ref.clone(),
                    expected: trunk.to_hex(),
                    observed: gitlib::ref_target(repo, &target_ref)?
                        .map(|i| i.to_hex())
                        .unwrap_or_default(),
                }
                .into())
            }
        }
    }

    // Re-parent what did not land onto the new trunk, as a chain of new
    // changesets carrying Supersedes: (§12).
    let mut deferred: Vec<Deferred> = Vec::new();
    let mut chain_tip = trunk;
    // Paths the chain still holds open, with the term that opened them.
    let mut chain_open: BTreeMap<String, Term> = BTreeMap::new();
    for (old, reason, terms) in pending {
        let commit = gitlib::read_commit(repo, old)?;
        let base_tree = match commit.parents.first() {
            Some(p) => Some(gitlib::read_commit(repo, *p)?.tree),
            None => None,
        };
        let ours_tree = gitlib::read_commit(repo, chain_tip)?.tree;
        let (tree, open_terms) =
            projection_git::merge_with_ladder(repo, base_tree, ours_tree, commit.tree)?;
        let mut message = commit.message.trim_end().to_string();
        if commit.trailers.is_empty() {
            message.push_str("\n\n");
        } else {
            message.push('\n');
        }
        if trailer(&commit, "Change").is_none() {
            message.push_str(&format!("Change: {}\n", uuid::Uuid::new_v4().simple()));
        }
        message.push_str(&format!("Supersedes: {old}\n"));
        let new = gitlib::write_commit(repo, tree, &[chain_tip], &message)?;
        let mut writes = changeset::changed_paths(repo, ours_tree, tree)?;
        let mut terms = if open_terms.is_empty() {
            terms
        } else {
            open_terms
        };
        // A path this changeset wrote while the chain held it open merged
        // over a conflicted parent, so a clean result there is not a
        // resolution. It stays a term, with this changeset's own three sides,
        // until a resolution changeset rewrites the path (§6.1, §6.2 item 8).
        for p in &writes {
            if terms.iter().any(|t| &t.path == p) || !chain_open.contains_key(p) {
                continue;
            }
            let side = |t: Option<ObjectId>| -> Result<Option<gitlib::TreeEntry>, SharpError> {
                match t {
                    Some(t) => gitlib::tree_lookup(repo, t, p),
                    None => Ok(None),
                }
            };
            let (b, o, th) = (
                side(base_tree)?,
                side(Some(ours_tree))?,
                side(Some(commit.tree))?,
            );
            terms.push(Term {
                path: p.clone(),
                term: projection_git::term_id(
                    b.as_ref().map(|e| e.id),
                    o.as_ref().map(|e| e.id),
                    th.as_ref().map(|e| e.id),
                ),
                base: b.as_ref().map(|e| e.id),
                ours: o.as_ref().map(|e| e.id),
                theirs: th.as_ref().map(|e| e.id),
                base_mode: b.as_ref().map(|e| e.mode.clone()),
                ours_mode: o.as_ref().map(|e| e.mode.clone()),
                theirs_mode: th.as_ref().map(|e| e.mode.clone()),
                classification: "inherited".into(),
                merged: gitlib::tree_lookup(repo, tree, p)?.map(|e| e.id),
                detail: None,
            });
        }
        for t in &terms {
            chain_open.insert(t.path.clone(), t.clone());
        }
        // A term's path is in flight even when the library kept the parent's
        // blob there (a binary conflict keeps ours), so `admit` must see it.
        writes.extend(terms.iter().map(|t| t.path.clone()));
        writes.sort();
        writes.dedup();
        let old_fp = changeset::footprint_of(repo, old)?;
        let footprint = Footprint {
            writes,
            reads: old_fp.reads,
            resources: old_fp.resources,
        };
        gitlib::notes_set(repo, FOOTPRINT_NOTES, new, &serde_json::to_vec(&footprint)?)?;
        if !terms.is_empty() {
            // The deferred changeset is a conflicted commit (§6.1): its note
            // carries the terms so `dilemma`-style inspection can find them.
            let note = ConflictNote {
                status: "deferred".into(),
                gated_at: None,
                target: projection_git::short_ref(&target_ref),
                branch: projection_git::short_ref(&deferred_ref),
                target_tip: trunk,
                branch_tip: new,
                base: commit.parents.first().copied(),
                terms: terms.clone(),
            };
            gitlib::notes_set(repo, CONFLICT_NOTES, new, &serde_json::to_vec(&note)?)?;
        }
        deferred.push(Deferred {
            old,
            new,
            change: trailer(&commit, "Change").map(str::to_string),
            reason,
            terms,
            footprint,
        });
        chain_tip = new;
    }
    let mut deferred_json = Value::Null;
    if !deferred.is_empty() {
        gitlib::update_ref_cas(
            repo,
            &deferred_ref,
            chain_tip,
            None,
            "land --fission: deferred",
        )?;
        let m = RefMove {
            name: deferred_ref.clone(),
            before: None,
            after: Some(chain_tip),
        };
        ops::record(repo, "land", std::slice::from_ref(&m), episode.as_deref())?;
        moves.push(m);
        deferred_json = json!({ "ref": deferred_ref, "tip": chain_tip });
    }

    // One push at the end; a rejection here is a lost swap the caller retries.
    let mut push_json = json!({ "skipped": "--no-push" });
    if !opts.no_push && !landed.is_empty() {
        // The remote comes from the trunk the fission started from: `trunk` now holds the landed changesets' own policy.
        match push_remote(repo, start_trunk)? {
            None => push_json = json!({ "skipped": "no push remote configured" }),
            Some((name, url)) => match gitlib::push(repo, &url, &target_ref, trunk) {
                Ok(out) => {
                    push_json = json!({
                        "remote": name, "url": out.url, "before": out.before,
                        "after": out.after, "mode": out.mode, "objects": out.objects,
                    });
                    track_remote(repo, &name, &target_ref, trunk)?;
                }
                Err(SharpError::Refused(why)) | Err(SharpError::Git(why)) => {
                    let out = json!({
                        "verb": "land", "mode": "fission", "status": "push-rejected",
                        "landed": landed, "deferred": deferred, "deferred_branch": deferred_json,
                        "target": projection_git::short_ref(&target_ref), "tip": trunk, "reason": why,
                    });
                    let lost = SharpError::RefCasFailed {
                        ref_name: format!("{name}/{}", projection_git::short_ref(&target_ref)),
                        expected: trunk.to_hex(),
                        observed: "rejected".into(),
                    };
                    return Err(stopped(out, lost));
                }
                Err(e) => return Err(e.into()),
            },
        }
    }

    let nothing_landed = landed.is_empty();
    let out = json!({
        "verb": "land",
        "mode": "fission",
        "status": if nothing_landed { "nothing-landed" } else { "landed" },
        "branch": projection_git::short_ref(&branch_ref),
        "target": projection_git::short_ref(&target_ref),
        "tip": trunk,
        "landed": landed,
        "deferred": deferred,
        "deferred_branch": deferred_json,
        "moves": moves,
        "push": push_json,
        "episode": episode,
    });
    if nothing_landed {
        // Every changeset was deferred: a dilemma by the §10 contract. The verb prints the
        // object on stdout and the error on stderr, exit 2.
        let error = SharpError::Dilemma(format!(
            "nothing landed: every changeset of {} was deferred on {}",
            projection_git::short_ref(&branch_ref),
            deferred_ref
        ));
        return Err(stopped(out, error));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_subset() {
        let p = parse_policy_toml(
            "# c\n[gate]\ncommand = \"cargo check --all-targets\"\ntimeout_seconds = 30\n[push]\nremote = 'up'\n[other]\ncommand = \"x\"\n",
        );
        assert_eq!(
            p.gate_command,
            Some(vec!["cargo".into(), "check".into(), "--all-targets".into()])
        );
        assert_eq!(p.gate_timeout_secs, Some(30));
        assert_eq!(p.push_remote, Some("up".into()));
        assert_eq!(parse_policy_toml(""), Policy::default());
    }

    #[test]
    fn output_tail_is_bounded() {
        let big = vec![b'x'; OUTPUT_TAIL * 2];
        let t = tail(&big);
        assert!(t.starts_with("..."));
        assert_eq!(t.len(), OUTPUT_TAIL + 3);
        assert_eq!(tail(b"small"), "small");
    }

    fn tree_of(repo: &Repo, files: &[(&str, &str)]) -> ObjectId {
        let ups: Vec<(String, String, ObjectId)> = files
            .iter()
            .map(|(p, c)| {
                (
                    p.to_string(),
                    "100644".to_string(),
                    gitlib::write_blob(repo, c.as_bytes()).unwrap(),
                )
            })
            .collect();
        gitlib::edit_tree(repo, None, &ups, &[]).unwrap()
    }

    #[test]
    fn regate_skips_disjoint_delta_and_lands_without_gate_command() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gitlib::init_bare(&dir.path().join("r.git")).unwrap();
        let base = gitlib::write_commit(
            &repo,
            tree_of(&repo, &[("a", "1\n"), ("b", "1\n")]),
            &[],
            "base\n",
        )
        .unwrap();
        let main2 = gitlib::write_commit(
            &repo,
            tree_of(&repo, &[("a", "1\n"), ("b", "2\n")]),
            &[base],
            "main\n",
        )
        .unwrap();
        let feat = gitlib::write_commit(
            &repo,
            tree_of(&repo, &[("a", "2\n"), ("b", "1\n")]),
            &[base],
            "feat\n",
        )
        .unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/main", main2, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", feat, None, "t").unwrap();

        let fp: BTreeSet<String> = ["a".to_string()].into_iter().collect();
        assert!(regate_decision(&repo, None, main2, &fp).unwrap().is_err());
        assert!(regate_decision(&repo, Some(base), main2, &fp)
            .unwrap()
            .is_ok());
        let fp_b: BTreeSet<String> = ["b".to_string()].into_iter().collect();
        assert_eq!(
            regate_decision(&repo, Some(base), main2, &fp_b).unwrap(),
            Err(vec!["b".to_string()])
        );

        // No Cargo.toml, tsconfig.json or go.mod: the gate is "none" and the
        // landing is a two-parent merge moved by compare-and-swap.
        let out = land(
            &repo,
            "feat",
            "main",
            &Options {
                no_push: true,
                dry_run: false,
            },
        )
        .unwrap();
        assert_eq!(out["status"], "landed");
        assert_eq!(out["gate"]["status"], "none");
        let tip = gitlib::ref_target(&repo, "refs/heads/main")
            .unwrap()
            .unwrap();
        let c = gitlib::read_commit(&repo, tip).unwrap();
        assert_eq!(c.parents, vec![main2, feat]);
        assert_eq!(
            gitlib::read_blob(
                &repo,
                gitlib::tree_lookup(&repo, c.tree, "a").unwrap().unwrap().id
            )
            .unwrap(),
            b"2\n"
        );
        assert!(
            gitlib::ref_target(&repo, &projection_git::projection_ref("main", "feat"))
                .unwrap()
                .is_none()
        );
    }

    /// A pre-merge hook in the landed tree runs in the gate directory and
    /// vetoes the landing with its own reason. The target does not move.
    #[test]
    fn vetoing_hook_refuses_the_landing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gitlib::init_bare(&dir.path().join("r.git")).unwrap();
        let hook = gitlib::write_blob(
            &repo,
            b"#!/bin/sh\nif grep -q 2 a; then echo 'a must stay 1' 1>&2; exit 1; fi\n",
        )
        .unwrap();
        let with_hook = |files: &[(&str, &str)]| {
            let mut ups: Vec<(String, String, ObjectId)> = files
                .iter()
                .map(|(p, c)| {
                    (
                        p.to_string(),
                        "100644".to_string(),
                        gitlib::write_blob(&repo, c.as_bytes()).unwrap(),
                    )
                })
                .collect();
            ups.push((".sharp/hooks/pre-merge/veto".into(), "100755".into(), hook));
            gitlib::edit_tree(&repo, None, &ups, &[]).unwrap()
        };
        let base = gitlib::write_commit(&repo, with_hook(&[("a", "1\n")]), &[], "base\n").unwrap();
        let feat =
            gitlib::write_commit(&repo, with_hook(&[("a", "2\n")]), &[base], "feat\n").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/main", base, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", feat, None, "t").unwrap();

        let err = land(
            &repo,
            "feat",
            "main",
            &Options {
                no_push: true,
                dry_run: false,
            },
        )
        .unwrap_err();
        match &err {
            SharpError::HookVeto { hook, reason } => {
                assert!(hook.ends_with(".sharp/hooks/pre-merge/veto"), "{hook}");
                assert!(reason.contains("a must stay 1"), "{reason}");
            }
            other => panic!("expected HookVeto, got {other:?}"),
        }
        assert_eq!(err.exit_code(), 2);
        assert_eq!(
            gitlib::ref_target(&repo, "refs/heads/main").unwrap(),
            Some(base)
        );
    }

    /// A commit holding `files` (path, mode, content) with the given parents.
    fn commit_of(repo: &Repo, files: &[(&str, &str, &str)], parents: &[ObjectId]) -> ObjectId {
        let ups: Vec<(String, String, ObjectId)> = files
            .iter()
            .map(|(p, m, c)| {
                (
                    p.to_string(),
                    m.to_string(),
                    gitlib::write_blob(repo, c.as_bytes()).unwrap(),
                )
            })
            .collect();
        let tree = gitlib::edit_tree(repo, None, &ups, &[]).unwrap();
        gitlib::write_commit(repo, tree, parents, "c\n").unwrap()
    }

    fn land_opts(no_push: bool) -> Options {
        Options {
            no_push,
            dry_run: false,
        }
    }

    /// SUITE-9: trunk's policy runs a failing gate. The branch rewrites the policy to `true`, so a policy read from
    /// the candidate would land it. The gate is trunk's, so the landing is refused and main does not move.
    #[test]
    fn a_candidate_that_edits_the_policy_file_is_gated_by_trunks_policy() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gitlib::init_bare(&dir.path().join("r.git")).unwrap();
        let base = commit_of(
            &repo,
            &[
                ("a", "100644", "1\n"),
                (
                    ".sharp/policy.toml",
                    "100644",
                    "[gate]\ncommand = \"false\"\n",
                ),
            ],
            &[],
        );
        let feat = commit_of(
            &repo,
            &[
                ("a", "100644", "2\n"),
                (
                    ".sharp/policy.toml",
                    "100644",
                    "[gate]\ncommand = \"true\"\n",
                ),
            ],
            &[base],
        );
        gitlib::update_ref_cas(&repo, "refs/heads/main", base, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", feat, None, "t").unwrap();

        let err = land_with(&repo, "feat", "main", &land_opts(true), &HostCheck).unwrap_err();
        assert!(matches!(err, SharpError::MergeRefused { .. }), "{err:?}");
        assert_eq!(
            gitlib::ref_target(&repo, "refs/heads/main").unwrap(),
            Some(base)
        );
    }

    /// SUITE-9: trunk carries a veto hook. The branch deletes it, so hooks read from the candidate would land it.
    /// The hook is trunk's, so the landing is vetoed and main does not move.
    #[test]
    fn a_candidate_that_deletes_the_veto_hook_is_still_vetoed_by_trunks_hook() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gitlib::init_bare(&dir.path().join("r.git")).unwrap();
        let hook = "#!/bin/sh\necho 'trunk veto' 1>&2; exit 1\n";
        let base = commit_of(
            &repo,
            &[
                ("a", "100644", "1\n"),
                (".sharp/hooks/pre-merge/veto", "100755", hook),
            ],
            &[],
        );
        let feat = commit_of(&repo, &[("a", "100644", "2\n")], &[base]);
        gitlib::update_ref_cas(&repo, "refs/heads/main", base, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", feat, None, "t").unwrap();

        match land(&repo, "feat", "main", &land_opts(true)).unwrap_err() {
            SharpError::HookVeto { reason, .. } => {
                assert!(reason.contains("trunk veto"), "{reason}")
            }
            other => panic!("expected HookVeto, got {other:?}"),
        }
        assert_eq!(
            gitlib::ref_target(&repo, "refs/heads/main").unwrap(),
            Some(base)
        );
    }

    /// SUITE-9: a branch cannot add its own hook either. Trunk has none, so the branch's hook never runs.
    #[test]
    fn a_hook_the_candidate_adds_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gitlib::init_bare(&dir.path().join("r.git")).unwrap();
        let base = commit_of(&repo, &[("a", "100644", "1\n")], &[]);
        let feat = commit_of(
            &repo,
            &[
                ("a", "100644", "2\n"),
                (
                    ".sharp/hooks/pre-merge/veto",
                    "100755",
                    "#!/bin/sh\nexit 1\n",
                ),
            ],
            &[base],
        );
        gitlib::update_ref_cas(&repo, "refs/heads/main", base, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", feat, None, "t").unwrap();

        let out = land(&repo, "feat", "main", &land_opts(true)).unwrap();
        assert_eq!(out["status"], "landed");
        assert_eq!(out["gate"]["hooks_run"], 0);
    }

    /// SUITE-9: the push remote is trunk's. A candidate policy that names a configured remote does not choose it.
    #[test]
    fn the_push_remote_comes_from_trunk_not_the_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.git");
        let repo = gitlib::init_bare(&path).unwrap();
        let base = commit_of(&repo, &[("a", "100644", "1\n")], &[]);
        let feat = commit_of(
            &repo,
            &[
                ("a", "100644", "2\n"),
                (
                    ".sharp/policy.toml",
                    "100644",
                    "[push]\nremote = \"evil\"\n",
                ),
            ],
            &[base],
        );
        let cfg = path.join("config");
        let mut text = std::fs::read_to_string(&cfg).unwrap();
        text.push_str("[remote \"evil\"]\n\turl = /nowhere/evil.git\n");
        std::fs::write(&cfg, text).unwrap();
        let repo = gitlib::open(Some(&path)).unwrap();
        assert!(gitlib::remote_url(&repo, "evil", true).unwrap().is_some());
        gitlib::update_ref_cas(&repo, "refs/heads/main", base, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", feat, None, "t").unwrap();

        // Trunk has no policy and no origin, so there is nothing to push to, whatever `feat` says.
        let out = land(&repo, "feat", "main", &land_opts(false)).unwrap();
        assert_eq!(out["status"], "landed");
        assert_eq!(out["push"]["skipped"], "no push remote configured");
    }

    #[test]
    fn remembered_gate_survives_projection_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gitlib::init_bare(&dir.path().join("r.git")).unwrap();
        let base =
            gitlib::write_commit(&repo, tree_of(&repo, &[("a", "1\n")]), &[], "base\n").unwrap();
        let feat = gitlib::write_commit(&repo, tree_of(&repo, &[("a", "2\n")]), &[base], "feat\n")
            .unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/main", base, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", feat, None, "t").unwrap();
        let pref = projection_git::projection_ref("main", "feat");

        assert_eq!(
            remembered_gate(&repo, &pref, feat)
                .unwrap()
                .map(|g| g.trunk),
            None
        );
        let p = projection_git::compute(&repo, "feat", "main").unwrap();
        assert_eq!(
            remembered_gate(&repo, &pref, feat)
                .unwrap()
                .map(|g| g.trunk),
            None
        );
        projection_git::set_gated_at(&repo, p.commit, base).unwrap();
        assert_eq!(
            remembered_gate(&repo, &pref, feat)
                .unwrap()
                .map(|g| g.trunk),
            Some(base)
        );

        // Trunk moved and the projection ref went with it (§6); the note on
        // the projection commit is still found through the operation log.
        assert_eq!(
            projection_git::invalidate(&repo, "main").unwrap(),
            vec![pref.clone()]
        );
        assert_eq!(
            remembered_gate(&repo, &pref, feat)
                .unwrap()
                .map(|g| g.trunk),
            Some(base)
        );
        // A different branch tip does not inherit it.
        assert_eq!(remembered_gate(&repo, &pref, base).unwrap(), None);
    }
}

#[cfg(test)]
mod fission_tests {
    use super::*;

    fn tree_of(repo: &Repo, files: &[(&str, &str)]) -> ObjectId {
        let ups: Vec<(String, String, ObjectId)> = files
            .iter()
            .map(|(p, c)| {
                (
                    p.to_string(),
                    "100644".to_string(),
                    gitlib::write_blob(repo, c.as_bytes()).unwrap(),
                )
            })
            .collect();
        gitlib::edit_tree(repo, None, &ups, &[]).unwrap()
    }

    /// A changeset that follows a deferred conflict on the same path merges
    /// over a conflicted parent: it must stay a term on the deferred chain,
    /// its path must be in its footprint, and a fission that lands nothing
    /// is a dilemma (exit 2), with the target left where it was.
    #[test]
    fn followed_conflict_stays_open_and_nothing_landed_is_a_dilemma() {
        let dir = tempfile::tempdir().unwrap();
        let repo = gitlib::init_bare(&dir.path().join("r.git")).unwrap();
        let base =
            gitlib::write_commit(&repo, tree_of(&repo, &[("a", "1\n2\n3\n")]), &[], "base\n")
                .unwrap();
        let main = gitlib::write_commit(
            &repo,
            tree_of(&repo, &[("a", "1\nM\n3\n")]),
            &[base],
            "main\n",
        )
        .unwrap();
        let c1 = gitlib::write_commit(
            &repo,
            tree_of(&repo, &[("a", "1\nF\n3\n")]),
            &[base],
            "c1\n",
        )
        .unwrap();
        let c2 = gitlib::write_commit(
            &repo,
            tree_of(&repo, &[("a", "1\nF\n3\nmore\n")]),
            &[c1],
            "c2\n",
        )
        .unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/main", main, None, "t").unwrap();
        gitlib::update_ref_cas(&repo, "refs/heads/feat", c2, None, "t").unwrap();

        let err = fission(
            &repo,
            "feat",
            "main",
            &Options {
                no_push: true,
                dry_run: false,
            },
        )
        .unwrap_err();
        assert!(matches!(err, SharpError::Dilemma(_)), "{err}");
        assert_eq!(
            gitlib::ref_target(&repo, "refs/heads/main").unwrap(),
            Some(main)
        );

        let tip = gitlib::ref_target(&repo, "refs/heads/feat-deferred")
            .unwrap()
            .expect("deferred ref");
        let chain = gitlib::rev_walk(&repo, &[tip], &[main]).unwrap();
        assert_eq!(chain.len(), 2);
        for c in chain {
            let note = projection_git::load_note(&repo, c)
                .unwrap()
                .expect("conflict note on every deferred commit");
            assert_eq!(note.status, "deferred");
            assert_eq!(
                note.terms
                    .iter()
                    .map(|t| t.path.as_str())
                    .collect::<Vec<_>>(),
                vec!["a"]
            );
            assert!(changeset::footprint_of(&repo, c)
                .unwrap()
                .writes
                .contains(&"a".to_string()));
        }
        let p = projection_git::compute(&repo, "feat-deferred", "main").unwrap();
        assert!(!p.is_clean(), "the deferred chain must not project clean");
    }
}
