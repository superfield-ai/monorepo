//! `forgectl build-output`: register a feature's build output dir, release it
//! when the feature is merged or abandoned and nothing has it open, list the
//! ledger (`build-output-refcount-release`, RM-5). The rules and tests are
//! `forge_core::build_output`. Nothing here frees by age.

use crate::{CommandOutcome, Database};
use clap::Subcommand;
use forge_core::build_logs::{self, LOG_CAP_BYTES};
use forge_core::build_output::{self, FeatureState, Outcome, OwnerRecord};
use std::path::{Path, PathBuf};

#[derive(Subcommand, Debug)]
pub enum BuildOutputCommands {
    /// Record who owns a build output dir. Run it when the dir is created.
    Register {
        /// The feature the dir was built for.
        feature: String,
        /// The absolute path of the dir (a cargo target dir, for instance).
        dir: PathBuf,
        /// A worktree path, or `ci-user:<name>`.
        #[arg(long)]
        owner: String,
        /// The ledger file. Default: `<worktrees root>/<repo>/build-outputs.jsonl`.
        #[arg(long)]
        ledger: Option<PathBuf>,
    },
    /// Free the registered dirs of merged or abandoned features that no
    /// process has open. A dir with no record is reported as unowned and kept.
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

/// The default ledger: `<worktrees root>/<repo>/build-outputs.jsonl`.
pub(crate) fn default_ledger() -> Option<PathBuf> {
    let root = forge_core::build_cleanup::default_worktrees_root()?;
    let r = forge_git::run(
        "git",
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    if !r.exit_ok {
        return None;
    }
    let scope = forge_core::build_cleanup::Scope::for_repo(&root, Path::new(r.stdout.trim()))?;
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

fn describe(l: &build_output::Line) -> String {
    match &l.outcome {
        Outcome::Freed => format!("freed {} bytes", l.bytes),
        Outcome::KeptActive => "kept: feature is not merged or abandoned".into(),
        Outcome::KeptUnknownFeature => "kept: feature is not in the plan".into(),
        Outcome::KeptInUse => "kept: a process has a file open under it".into(),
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

/// Release one feature's dirs and print the result. Used by `adopt-merged`.
/// A missing ledger is not an error: nothing was registered.
///
/// Each dir's logs move to the feature's log directory first
/// (`forge_core::build_logs`). That directory is printed, and a dated note on
/// the handoff records it. A rerun after a refused save finds the logs there
/// and still records them.
pub(crate) fn release_feature(db: &mut Database, feature: &str, now: u64) {
    let logs_root = adopted_logs_root(db);
    release_dirs(db, feature, &logs_root);
    record_logs(db, feature, &logs_root, now);
}

fn release_dirs(db: &Database, feature: &str, logs_root: &Path) {
    let Some(ledger) = default_ledger() else {
        return;
    };
    let Some(root) = build_root() else {
        eprintln!("  build output release skipped: HOME is not set, so there is no build root");
        return;
    };
    match build_output::release_keeping(
        &ledger,
        &root,
        Some(feature),
        &[],
        &|id| state_of(db, id),
        &build_output::dir_in_use,
        false,
        &keeper(logs_root),
    ) {
        Ok(lines) => {
            for l in lines {
                println!("  build output {}: {}", l.dir.display(), describe(&l));
            }
        }
        Err(e) => eprintln!("  build output release skipped: {e}"),
    }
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
        "[{year:04}-{month:02}-{day:02} adopt-merged] Build logs of this node are kept in {path}"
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

fn ledger_or_refuse(given: Option<PathBuf>) -> Result<PathBuf, CommandOutcome> {
    given.or_else(default_ledger).ok_or_else(|| {
        eprintln!("cannot find the ledger: run inside a repo or pass --ledger");
        CommandOutcome::refused()
    })
}

pub(crate) fn execute(db: &mut Database, command: BuildOutputCommands, now: u64) -> CommandOutcome {
    match command {
        BuildOutputCommands::Register {
            feature,
            dir,
            owner,
            ledger,
        } => {
            let ledger = match ledger_or_refuse(ledger) {
                Ok(l) => l,
                Err(o) => return o,
            };
            if !db.features.contains_key(&feature) {
                eprintln!("feature {feature} is not in the plan");
                return CommandOutcome::refused();
            }
            let root = match build_root_or_refuse() {
                Ok(r) => r,
                Err(o) => return o,
            };
            match build_output::register(
                &ledger,
                &root,
                OwnerRecord {
                    feature: feature.clone(),
                    dir: dir.clone(),
                    owner,
                    created: now,
                },
            ) {
                Ok(()) => {
                    println!(
                        "Registered {} for {feature} in {}.",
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
            let released = build_output::release_keeping(
                &ledger,
                &root,
                feature.as_deref(),
                &check,
                &|id| state_of(db, id),
                &build_output::dir_in_use,
                dry_run,
                &keeper(&logs_root),
            );
            let mut noted = false;
            if !dry_run {
                if let Ok(lines) = &released {
                    let freed: std::collections::BTreeSet<&str> = lines
                        .iter()
                        .filter(|l| l.outcome == Outcome::Freed)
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
                        println!(
                            "{}\t{}\t{}\t{}",
                            r.feature,
                            r.dir.display(),
                            r.owner,
                            r.created
                        );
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
