//! `forgectl build-output`: register a feature's build output dir, release it
//! when the feature is merged or abandoned and nothing has it open, list the
//! ledger (`build-output-refcount-release`, RM-5). A dir of a worktree no
//! feature owns is freed once the worktree is gone
//! (`build-output-owned-by-worktree`). The rules and tests are
//! `forge_core::build_output`. Nothing here frees by age.

use crate::{CommandOutcome, Database};
use clap::Subcommand;
use forge_core::build_logs::{self, LOG_CAP_BYTES};
use forge_core::build_output::{self, FeatureState, Outcome, OwnerRecord, Probe, Select};
use std::path::{Path, PathBuf};

#[derive(Subcommand, Debug)]
pub enum BuildOutputCommands {
    /// Record who owns a build output dir. Run it when the dir is created.
    ///
    /// `register <FEATURE> <DIR>` for one feature's dir. `register --batch
    /// <NAME> --feature <ID>... <DIR>` for a batch's dir: it is freed once
    /// every member feature is merged or abandoned. `register --worktree
    /// <PATH> <DIR>` for the dir a worktree builds in: the feature of its
    /// branch owns the dir, or the worktree itself when no feature has the
    /// branch. It is then freed once the worktree is gone. A dir that has a
    /// record already keeps it.
    Register {
        /// `<FEATURE> <DIR>`, or `<DIR>` alone with `--batch` or `--worktree`. FEATURE is the
        /// feature the dir was built for. DIR is the absolute path of the dir
        /// (a cargo target dir, for instance).
        #[arg(value_names = ["FEATURE", "DIR"], num_args = 1..=2, required = true)]
        args: Vec<String>,
        /// The batch the dir was built for, such as `integration-<name>`. It
        /// must not be a plan feature id. Name each member with `--feature`.
        #[arg(long)]
        batch: Option<String>,
        /// A member feature of the batch. Repeat it for each member. Each
        /// must be in the plan.
        #[arg(long = "feature", value_name = "ID")]
        members: Vec<String>,
        /// The checkout of this repo that builds in DIR. It is the owner.
        #[arg(long, value_name = "PATH", conflicts_with_all = ["batch", "members", "owner"])]
        worktree: Option<PathBuf>,
        /// A worktree path, or `ci-user:<name>`.
        #[arg(long, required_unless_present = "worktree")]
        owner: Option<String>,
        /// The ledger file. Default: `<worktrees root>/<repo>/build-outputs.jsonl`.
        #[arg(long)]
        ledger: Option<PathBuf>,
    },
    /// Free the registered dirs of merged or abandoned features, and of
    /// worktrees that are gone, that no process has open or mounted. A dir
    /// with no record is reported as unowned and kept.
    Release {
        /// Only this feature's dirs. Default: every feature's.
        feature: Option<String>,
        /// Also report these dirs as unowned when the ledger has no record.
        #[arg(long = "check")]
        check: Vec<PathBuf>,
        /// Also report each child of this dir that has no record as unowned.
        #[arg(long)]
        scan: Option<PathBuf>,
        /// Say what would be freed. Change nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        ledger: Option<PathBuf>,
    },
    /// Show every record in the ledger.
    List {
        #[arg(long)]
        ledger: Option<PathBuf>,
    },
}

/// The one build root AGENTS.md names: `$HOME/tmp/monorepo-ci-user`. Every
/// registered dir must canonicalise strictly under it. `None` when `HOME` is
/// unset: callers refuse or skip, never fall back to another root.
pub(crate) fn build_root() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join("tmp").join("monorepo-ci-user"))
}

fn build_root_or_refuse() -> Result<PathBuf, CommandOutcome> {
    build_root().ok_or_else(|| {
        eprintln!("HOME is not set, so there is no build root ($HOME/tmp/monorepo-ci-user)");
        CommandOutcome::refused()
    })
}

/// The canonical git common dir of the repo at `checkout`, or of the one this
/// process runs in.
fn common_dir(checkout: Option<&str>) -> Option<PathBuf> {
    let r = forge_git::run_in(
        "git",
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        checkout,
    );
    r.exit_ok
        .then(|| Path::new(r.stdout.trim()).canonicalize().ok())
        .flatten()
}

/// The default ledger: `<worktrees root>/<repo>/build-outputs.jsonl`.
pub(crate) fn default_ledger() -> Option<PathBuf> {
    let root = forge_core::build_cleanup::default_worktrees_root()?;
    let scope = forge_core::build_cleanup::Scope::for_repo(&root, &common_dir(None)?)?;
    Some(scope.repo_dir.join(build_output::LEDGER_FILE))
}

fn state_of(db: &Database, id: &str) -> FeatureState {
    use forge_core::FeatureStatus::{Merged, Wontfix};
    match db.features.get(id) {
        None => FeatureState::Unknown,
        Some(f) if matches!(f.status, Merged | Wontfix) => FeatureState::Finished,
        Some(_) => FeatureState::Active,
    }
}

/// How many paths a partial release names.
const LEFT_SHOWN: usize = 20;

fn describe(l: &build_output::Line) -> String {
    match &l.outcome {
        Outcome::Freed => format!("freed {} bytes", l.bytes),
        Outcome::KeptActive => "kept: feature is not merged or abandoned".into(),
        Outcome::KeptUnknownFeature => "kept: feature is not in the plan".into(),
        Outcome::KeptWorktree(w) => {
            format!(
                "kept: its worktree {} exists or git still lists it",
                w.display()
            )
        }
        Outcome::KeptInUse => "kept: a process has a file open under it, or has it mounted".into(),
        Outcome::Partial(left) => {
            let mut text = format!(
                "freed {} bytes, kept its record: {} path(s) could not be removed",
                l.bytes,
                left.len()
            );
            for (path, why) in left.iter().take(LEFT_SHOWN) {
                text.push_str(&format!("; {} ({why})", path.display()));
            }
            if left.len() > LEFT_SHOWN {
                text.push_str(&format!("; and {} more", left.len() - LEFT_SHOWN));
            }
            text
        }
        Outcome::Unowned => "unowned: no ledger record, left alone".into(),
        Outcome::AlreadyGone => "gone: dir already absent, record dropped".into(),
        Outcome::Refused(why) => format!("refused: {why}"),
    }
}

/// The keeper both release paths pass: it moves a dir's logs to `logs_root`
/// and prints what it did.
fn keeper(logs_root: &Path) -> impl Fn(&OwnerRecord, &Path) -> Result<u64, String> + '_ {
    move |record, dir| {
        let kept = build_logs::keep(dir, logs_root, &record.feature, LOG_CAP_BYTES)?;
        println!(
            "  build logs of {}: moved {} files ({} bytes) to {}",
            dir.display(),
            kept.files,
            kept.bytes,
            kept.dir.display()
        );
        for file in &kept.too_large {
            println!(
                "  build logs: {} is larger than the {LOG_CAP_BYTES} byte cap and is not kept",
                file.display()
            );
        }
        if !kept.dropped.is_empty() {
            println!(
                "  build logs: dropped the {} oldest files to stay under the {LOG_CAP_BYTES} \
                 byte cap",
                kept.dropped.len()
            );
        }
        Ok(kept.bytes)
    }
}

fn adopted_logs_root(db: &Database) -> PathBuf {
    forge_ci::log::node_root(db.config())
        .join("logs")
        .join("adopted")
}

/// What follows a completed landing: release the dirs of each landed feature
/// (and of the batch), then every worktree-owned dir whose worktree is gone.
/// Used by the single and the batch landing, and by the last tick on a
/// recorded pending merge. Each dir considered prints one line with a reason.
/// Nothing here fails the landing. A missing ledger is not an error: nothing
/// was registered.
///
/// Each dir's logs move to the feature's log directory first
/// (`forge_core::build_logs`). That directory is printed, and a dated note on
/// the handoff records it. A rerun after a refused save finds the logs there
/// and still records them.
pub(crate) fn release_landed<'a>(
    db: &mut Database,
    ids: impl IntoIterator<Item = &'a String>,
    now: u64,
) {
    let logs_root = adopted_logs_root(db);
    for id in ids {
        release_after_landing(db, Select::Named(id), &logs_root);
        record_logs(db, id, &logs_root, now);
    }
    release_after_landing(db, Select::WorktreeOwned, &logs_root);
}

fn release_after_landing(db: &Database, select: Select, logs_root: &Path) {
    let Some(ledger) = default_ledger() else {
        return;
    };
    let Some(root) = build_root() else {
        eprintln!("  build output release skipped: HOME is not set, so there is no build root");
        return;
    };
    match release_dirs(db, &ledger, &root, select, &[], logs_root, false) {
        Ok(lines) => {
            for l in lines {
                println!("  build output {}: {}", l.dir.display(), describe(&l));
            }
        }
        Err(e) => eprintln!("  build output release skipped: {e}"),
    }
}

/// `forge_core::build_output::release` with this repo's plan, git dir and
/// processes.
fn release_dirs(
    db: &Database,
    ledger: &Path,
    root: &Path,
    select: Select,
    check: &[PathBuf],
    logs_root: &Path,
    dry_run: bool,
) -> Result<Vec<build_output::Line>, String> {
    let common = common_dir(None);
    let probe = Probe {
        state: &|id| state_of(db, id),
        // With no git dir to ask, a worktree counts as live.
        worktree_gone: &|worktree, dir| {
            common
                .as_deref()
                .is_some_and(|c| build_output::worktree_gone(worktree, dir, c))
        },
        in_use: &build_output::dir_in_use,
        keep_first: &keeper(logs_root),
        remove: &build_output::remove_path,
    };
    build_output::release(ledger, root, select, check, &probe, dry_run)
}

/// Note the feature's log directory on its handoff, once.
fn record_logs(db: &mut Database, feature: &str, logs_root: &Path, now: u64) -> bool {
    let Ok(dir) = build_logs::feature_dir(logs_root, feature) else {
        return false;
    };
    // A real directory only: a symlink here would name a path that holds nothing.
    if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    let path = dir.display().to_string();
    let Some(f) = db.get_feature_mut(feature) else {
        return false;
    };
    let (year, month, day) = forge_core::plan::schema::utc_year_month_day(now);
    let note = format!(
        "[{year:04}-{month:02}-{day:02} build-output] Build logs of this node are kept in {path}"
    );
    let new = !f.agent_handoff.lines().any(|l| l.ends_with(&path));
    if new {
        if !f.agent_handoff.is_empty() {
            f.agent_handoff.push_str("\n\n");
        }
        f.agent_handoff.push_str(&note);
    }
    println!("  build logs of {feature} are in {path}, noted on its handoff");
    new
}

/// The record's feature, its batch members and its dir, from the `register`
/// arguments. One feature: `<FEATURE> <DIR>`, in the plan. A batch:
/// `--batch <NAME> --feature <ID>... <DIR>`, each member in the plan, and the
/// name no plan feature's id. A register that names no plan feature is refused.
fn register_target(
    db: &Database,
    args: Vec<String>,
    batch: Option<String>,
    members: Vec<String>,
) -> Result<(String, Vec<String>, PathBuf), String> {
    let mut args = args.into_iter();
    let Some(name) = batch else {
        if !members.is_empty() {
            return Err("--feature names a batch member: pass --batch <name> with it".into());
        }
        let (Some(feature), Some(dir)) = (args.next(), args.next()) else {
            return Err(
                "register needs <FEATURE> <DIR>, or --batch <NAME> --feature <ID>... <DIR>".into(),
            );
        };
        if !db.features.contains_key(&feature) {
            return Err(format!("feature {feature} is not in the plan"));
        }
        return Ok((feature, Vec::new(), PathBuf::from(dir)));
    };
    let (Some(dir), None) = (args.next(), args.next()) else {
        return Err(
            "with --batch, register takes the dir alone: --batch <NAME> --feature <ID>... <DIR>"
                .into(),
        );
    };
    if let Err(why) = build_logs::feature_dir(Path::new("/"), &name) {
        return Err(format!("batch name {why}"));
    }
    if db.features.contains_key(&name) {
        return Err(format!(
            "batch name {name} is a plan feature id: a forgectl without batches would free the dir by that feature alone"
        ));
    }
    if members.is_empty() {
        return Err(format!(
            "batch {name} names no member feature: pass --feature <id> for each"
        ));
    }
    let mut seen = Vec::new();
    for id in members {
        if !db.features.contains_key(&id) {
            return Err(format!("feature {id} is not in the plan"));
        }
        if !seen.contains(&id) {
            seen.push(id);
        }
    }
    Ok((name, seen, PathBuf::from(dir)))
}

/// Who owns the dir `worktree` builds in, as (feature, worktree field): the
/// plan feature of its branch, or the worktree itself. `worktree` is canonical.
/// It must be the top of a checkout of the repo this process runs in.
fn worktree_owner(db: &Database, worktree: &Path) -> Result<(String, Option<PathBuf>), String> {
    let at = worktree.to_str();
    let top = forge_git::run_in("git", &["rev-parse", "--show-toplevel"], at);
    let is_top = top.exit_ok
        && Path::new(top.stdout.trim()).canonicalize().ok().as_deref() == Some(worktree);
    let common = common_dir(at);
    if at.is_none() || !is_top || common.is_none() || common != common_dir(None) {
        return Err(format!(
            "{} is not a checkout of this repo",
            worktree.display()
        ));
    }
    // Empty on a detached head, which no feature has.
    let head = forge_git::run_in("git", &["symbolic-ref", "--quiet", "--short", "HEAD"], at);
    let branch = head.stdout.trim();
    let mut of_branch: Vec<&String> = db
        .features
        .iter()
        .filter(|(_, f)| !branch.is_empty() && f.branch_name == branch)
        .map(|(id, _)| id)
        .collect();
    // Two features on one branch: a live one owns the dir.
    of_branch.sort_by_key(|id| (state_of(db, id) == FeatureState::Finished, *id));
    if let Some(id) = of_branch.first() {
        return Ok((id.to_string(), None));
    }
    let name = worktree
        .file_name()
        .map(|n| format!("worktree-{}", n.to_string_lossy()))
        .ok_or_else(|| format!("{} has no name", worktree.display()))?;
    if db.features.contains_key(&name) {
        return Err(format!(
            "{name} is a plan feature id: a forgectl without worktree records would free the dir by that feature"
        ));
    }
    Ok((name, Some(worktree.to_path_buf())))
}

/// `register --worktree <PATH> <DIR>`.
fn register_worktree(
    db: &Database,
    worktree: &Path,
    dir: PathBuf,
    ledger: &Path,
    root: &Path,
    now: u64,
) -> Result<String, String> {
    let worktree = worktree
        .canonicalize()
        .map_err(|e| format!("{}: {e}", worktree.display()))?;
    let (feature, owned) = worktree_owner(db, &worktree)?;
    let whom = match &owned {
        Some(w) => format!("the worktree {}", w.display()),
        None => feature.clone(),
    };
    let record = OwnerRecord {
        feature,
        members: Vec::new(),
        worktree: owned,
        dir: dir.clone(),
        owner: worktree.display().to_string(),
        created: now,
    };
    Ok(
        match build_output::register_if_absent(ledger, root, record)? {
            Some(old) => format!(
                "{} already has a record, for {}. Nothing changed.",
                dir.display(),
                old.feature
            ),
            None => format!(
                "Registered {} for {whom} in {}.",
                dir.display(),
                ledger.display()
            ),
        },
    )
}

fn ledger_or_refuse(given: Option<PathBuf>) -> Result<PathBuf, CommandOutcome> {
    given.or_else(default_ledger).ok_or_else(|| {
        eprintln!("cannot find the ledger: run inside a repo or pass --ledger");
        CommandOutcome::refused()
    })
}

pub(crate) fn execute(db: &mut Database, command: BuildOutputCommands, now: u64) -> CommandOutcome {
    match command {
        BuildOutputCommands::Register {
            args,
            batch,
            members,
            worktree,
            owner,
            ledger,
        } => {
            if let Some(worktree) = worktree {
                let [dir] = args.as_slice() else {
                    eprintln!(
                        "with --worktree, register takes the dir alone: --worktree <PATH> <DIR>"
                    );
                    return CommandOutcome::refused();
                };
                let ledger = match ledger_or_refuse(ledger) {
                    Ok(l) => l,
                    Err(o) => return o,
                };
                let root = match build_root_or_refuse() {
                    Ok(r) => r,
                    Err(o) => return o,
                };
                return match register_worktree(db, &worktree, dir.into(), &ledger, &root, now) {
                    Ok(said) => {
                        println!("{said}");
                        CommandOutcome::ok()
                    }
                    Err(why) => {
                        eprintln!("{why}");
                        CommandOutcome::refused()
                    }
                };
            }
            let (feature, members, dir) = match register_target(db, args, batch, members) {
                Ok(t) => t,
                Err(why) => {
                    eprintln!("{why}");
                    return CommandOutcome::refused();
                }
            };
            let ledger = match ledger_or_refuse(ledger) {
                Ok(l) => l,
                Err(o) => return o,
            };
            let root = match build_root_or_refuse() {
                Ok(r) => r,
                Err(o) => return o,
            };
            let whom = if members.is_empty() {
                feature.clone()
            } else {
                format!("batch {feature} ({})", members.join(", "))
            };
            match build_output::register(
                &ledger,
                &root,
                OwnerRecord {
                    feature,
                    members,
                    worktree: None,
                    dir: dir.clone(),
                    owner: owner.unwrap_or_default(),
                    created: now,
                },
            ) {
                Ok(()) => {
                    println!(
                        "Registered {} for {whom} in {}.",
                        dir.display(),
                        ledger.display()
                    );
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("{e}");
                    CommandOutcome::refused()
                }
            }
        }
        BuildOutputCommands::Release {
            feature,
            mut check,
            scan,
            dry_run,
            ledger,
        } => {
            let ledger = match ledger_or_refuse(ledger) {
                Ok(l) => l,
                Err(o) => return o,
            };
            if let Some(root) = scan {
                if let Ok(rd) = std::fs::read_dir(&root) {
                    check.extend(rd.flatten().filter(|e| e.path().is_dir()).map(|e| e.path()));
                }
            }
            let root = match build_root_or_refuse() {
                Ok(r) => r,
                Err(o) => return o,
            };
            let logs_root = adopted_logs_root(db);
            let select = feature.as_deref().map_or(Select::All, Select::Named);
            let released = release_dirs(db, &ledger, &root, select, &check, &logs_root, dry_run);
            let mut noted = false;
            if !dry_run {
                if let Ok(lines) = &released {
                    let freed: std::collections::BTreeSet<&str> = lines
                        .iter()
                        .filter(|l| matches!(l.outcome, Outcome::Freed | Outcome::Partial(_)))
                        .filter_map(|l| l.feature.as_deref())
                        .collect();
                    for id in freed {
                        noted |= record_logs(db, id, &logs_root, now);
                    }
                }
            }
            match released {
                Ok(lines) => {
                    for l in &lines {
                        println!("{}: {}", l.dir.display(), describe(l));
                    }
                    if dry_run {
                        println!("Dry run. Nothing changed.");
                    }
                    if noted {
                        CommandOutcome::changed()
                    } else {
                        CommandOutcome::ok()
                    }
                }
                Err(e) => {
                    eprintln!("{e}");
                    CommandOutcome::refused()
                }
            }
        }
        BuildOutputCommands::List { ledger } => {
            let ledger = match ledger_or_refuse(ledger) {
                Ok(l) => l,
                Err(o) => return o,
            };
            match build_output::read_ledger(&ledger) {
                Ok(records) => {
                    for r in records {
                        let mut row = format!(
                            "{}\t{}\t{}\t{}",
                            r.feature,
                            r.dir.display(),
                            r.owner,
                            r.created
                        );
                        if !r.members.is_empty() {
                            row.push_str(&format!("\tbatch of {}", r.members.join(",")));
                        }
                        if let Some(w) = &r.worktree {
                            row.push_str(&format!("\tworktree {}", w.display()));
                        }
                        println!("{row}");
                    }
                    CommandOutcome::ok()
                }
                Err(e) => {
                    eprintln!("{e}");
                    CommandOutcome::refused()
                }
            }
        }
    }
}
