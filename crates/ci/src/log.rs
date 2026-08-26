//! Where a CI run's log is written, what may be taken back out of the log
//! root, and how to search the whole of it.
//!
//! Every run this node executes lands in a date partition under one root:
//!
//! ```text
//! <state-dir>/<repo>/logs/ci/<YYYY>/<MM>/<DD>/<run-id>.jsonl
//! ```
//!
//! One root, plain uncompressed JSONL, one event per line. That is not a
//! stylistic preference — `grep -r` over the root is how an agent answers "has
//! this flake happened before", and it is the interface every other decision
//! here defers to. It is why compression is off by default and applies only
//! beyond the configured grep horizon; it is why output is split into one
//! record per printed line rather than escaped whole into a single field,
//! since a "line" holding an entire 16MB run is a line nobody can grep for;
//! and it is why [`grep`] matches the raw record text as well as the decoded
//! line, so that it never finds *less* than `grep -r` over the same bytes.
//!
//! A log is born into its final directory and never moves. The partition
//! follows from the run's *start*, resolved once in [`RunLog::open`] and kept
//! only as a finished path — so a run that begins at 23:59 and ends after
//! midnight has no second date it could be filed under. That is the case that
//! bites in practice, and it is closed structurally rather than by a rule
//! somebody has to remember.
//!
//! Rotation is therefore retention applied to whole day directories, which is
//! the cheapest operation there is and the only one that never has to read a
//! file to decide. See [`prune`].

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use forge_core::config::Config;
use forge_core::plan::schema;
use forge_core::Database;

/// A UTC day, the way a partition names one: year, month, day-of-month.
pub type Day = (i64, u32, u32);

const SECONDS_PER_DAY: u64 = 86_400;

/// How many names [`RunLog::open`] will try before it gives up.
///
/// A run id carries a whole second, so two runs of one feature can only
/// collide inside the same second — reachable through the auto loop, but not
/// a hundred times over. Bounded rather than looping so a directory that
/// somehow refuses every name fails instead of spinning.
const MAX_RUN_ID_ATTEMPTS: u32 = 100;

/// `YYYY-MM-DD`, which is how a partition's date is written wherever a person
/// reads one.
pub fn day_label(day: Day) -> String {
    format!("{:04}-{:02}-{:02}", day.0, day.1, day.2)
}

/// The first second after a day ends — the point every age comparison is made
/// against, so that a partition is only ever judged once it can hold no more
/// runs. Today's partition is therefore never old enough for anything.
fn day_end(day: Day) -> u64 {
    schema::day_start(day.0, day.1, day.2).saturating_add(SECONDS_PER_DAY)
}

/// Whether a partition that closed at `end` is more than `days` days behind
/// `now`.
fn beyond(end: u64, days: u32, now: u64) -> bool {
    end.saturating_add(days as u64 * SECONDS_PER_DAY) <= now
}

/// A single path component that cannot escape the directory it is joined onto.
///
/// Feature ids and repository directory names are checked elsewhere — see
/// `plan::schema::validate_entity_id`, whose acceptable set this mirrors — but
/// this is the code that turns one into a filesystem path, and a log writer
/// that can be talked into writing outside its own partition is worse than one
/// that files a run under a slightly ugly name.
fn path_safe(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    // A name that is empty, or nothing but dots, names a directory above this
    // one rather than a file inside it.
    if out.is_empty() || out.chars().all(|c| c == '.') {
        return fallback.to_string();
    }
    out
}

/// The `<repo>` segment of the log root: the repository this node's runs
/// belong to, named by the plan store that ledgers them.
///
/// The *store* and not the checkout, and that distinction is the whole of this
/// function. `config.project_root` is `git rev-parse --show-toplevel`, which
/// deliberately answers the linked worktree a command was run from — see
/// `config::project_root`, whose own test pins that behaviour. Anchoring on it
/// gives one repository as many log roots as it has worktrees, and
/// `forgectl ensure-worktree` makes that the normal case here rather than an edge:
/// `grep -r` over "one root" would then miss every run recorded from a
/// worktree, retention would only ever walk the root it happened to be invoked
/// from, and a removed worktree would strand a log root nothing will ever
/// prune. `config.store_path` is shared by every worktree of a repository,
/// because `plan::resolve_plan_path` reaches it through git's common directory
/// for exactly this reason.
///
/// It also ties the two halves of a prune to one another. The days retention
/// may not touch are computed from *this database's* features, and the root it
/// walks is now named by the same store those features came out of — so
/// `forgectl --db /tmp/junk.plan ci prune` walks `<state>/junk/logs/ci`, which is
/// empty, instead of deleting the real root with an empty protection set.
///
/// Readable on purpose, and deliberately not a hash of the path. This is the
/// one directory an operator navigates by hand — the whole feature exists so
/// they can run `grep -r` in it — and a hash would make it unnavigable to save
/// a collision that costs nothing. Two same-named stores under different
/// parents on one node do share a directory; nothing breaks, because a run id
/// names the feature it belongs to and each run has its own file, but the
/// listing is then the union of both.
fn repo_segment(config: &Config) -> String {
    let from_store = config
        .store_path
        .as_deref()
        .or(config.plan_path.value.as_deref())
        .and_then(store_stem);
    let name = match from_store {
        Some(name) => name,
        // No layer named a store and none was derived, which happens only for
        // a `Config` built by hand — `resolve_from_process` always fills one
        // in. The checkout's own name is the best answer left.
        None => config
            .project_root
            .as_deref()
            .and_then(|root| root.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("repo")
            .to_string(),
    };
    path_safe(&name, "repo")
}

/// The repository a store path names: `<x>.plan` came from `<x>`, the same
/// inversion `config::project_root_near` makes.
fn store_stem(store: &Path) -> Option<String> {
    let name = store.file_name()?.to_str()?;
    Some(name.strip_suffix(".plan").unwrap_or(name).to_string())
}

/// The root every CI log on this node lives under, for the repository this
/// configuration describes.
///
/// A relative `state_dir` is the built-in default, and taken literally it
/// would make the log root — and so what retention deletes — depend on the
/// directory a command happened to be run from. Anchoring it to the project
/// root is the one reading that is stable across the several worktrees a
/// single repository is worked in. `resolve_from_process` normally fills in an
/// absolute XDG path and this never fires; the pure `config::resolve` does
/// not, which is exactly where a cwd-dependent delete would have come from.
pub fn log_root(config: &Config) -> PathBuf {
    node_root(config).join("logs").join("ci")
}

/// Everything this node keeps for one repository: the log root above, and the
/// scratch `forgectl ci-exec` needs — its slot files and its throwaway worktrees.
///
/// Split out of [`log_root`] so those three sit under one directory per
/// repository rather than three unrelated ones, and so the anchoring rule is
/// written once. `forge_ci::exec::CiExec` takes all three of them as fields, so
/// this is the default a *local* caller fills in and not something the executor
/// discovers — which is what lets a caller over ssh put them elsewhere.
pub fn node_root(config: &Config) -> PathBuf {
    let state = &config.state_dir.value;
    let base = if state.is_absolute() {
        state.clone()
    } else {
        match config.project_root.as_deref() {
            Some(root) => root.join(state),
            None => state.clone(),
        }
    };
    base.join(repo_segment(config))
}

/// `<YYYYMMDD>T<HHMMSS>Z`, the sortable stamp a run id opens with.
fn run_stamp(at: u64) -> String {
    let (year, month, day) = schema::utc_year_month_day(at);
    let since_midnight = at % SECONDS_PER_DAY;
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        year,
        month,
        day,
        since_midnight / 3_600,
        (since_midnight % 3_600) / 60,
        since_midnight % 60,
    )
}

/// The partition a run id names, read out of the id itself.
///
/// This is what makes the link retention needs cost one `Option<String>` on a
/// feature rather than a second timestamp field: the day follows from the id
/// by arithmetic, without opening a file or scanning a directory. An id that
/// does not carry the stamp this writer produces is refused rather than
/// guessed at — a prune that guessed would delete the day some other run was
/// in.
pub fn run_day(run_id: &str) -> Result<Day, String> {
    let bytes = run_id.as_bytes();
    let shaped = bytes.len() >= 16
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'T'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'Z';
    if !shaped {
        return Err(format!(
            "'{}' is not a run id: it does not open with a <YYYYMMDD>T<HHMMSS>Z stamp",
            run_id
        ));
    }
    // Infallible: every byte read here was just checked to be an ASCII digit.
    let digits = |range: std::ops::Range<usize>| -> u32 {
        run_id[range]
            .parse()
            .expect("ascii digits parse as a number")
    };
    let year = digits(0..4) as i64;
    let month = digits(4..6);
    let day = digits(6..8);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(format!(
            "'{}' is not a run id: {:04}-{:02}-{:02} is not a date",
            run_id, year, month, day
        ));
    }
    Ok((year, month, day))
}

/// One run's log file, open for the length of the run.
///
/// The path is computed once, in [`open`](Self::open), and is the only date
/// this type keeps. That is the whole of criterion 7: with nothing but a
/// finished path in hand there is no code path that could derive a second
/// partition for an event that arrives after midnight, so every event of a run
/// lands in the file the run started in.
#[derive(Debug, Clone)]
pub struct RunLog {
    path: PathBuf,
    run_id: String,
    started_at: u64,
}

impl RunLog {
    /// Create the partition for `started_at` and claim a file in it.
    ///
    /// The file is claimed with `create_new`, so uniqueness comes from the
    /// filesystem rather than from trusting the clock: two runs of one feature
    /// inside the same second take `-2`, `-3`, and neither overwrites the
    /// other. Nothing is written yet — an empty file is the honest record of a
    /// run that was killed before it said anything.
    pub fn open(root: &Path, feature_id: &str, started_at: u64) -> Result<RunLog, String> {
        let (year, month, day) = schema::utc_year_month_day(started_at);
        let dir = root
            .join(format!("{:04}", year))
            .join(format!("{:02}", month))
            .join(format!("{:02}", day));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;

        let stamp = run_stamp(started_at);
        let slug = path_safe(feature_id, "run");
        for attempt in 1..=MAX_RUN_ID_ATTEMPTS {
            let run_id = if attempt == 1 {
                format!("{}-{}", stamp, slug)
            } else {
                format!("{}-{}-{}", stamp, slug, attempt)
            };
            let path = dir.join(format!("{}.jsonl", run_id));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => {
                    return Ok(RunLog {
                        path,
                        run_id,
                        started_at,
                    })
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("cannot create {}: {}", path.display(), e)),
            }
        }
        Err(format!(
            "cannot name a run for {} in {}: {} ids in that second are taken",
            feature_id,
            dir.display(),
            MAX_RUN_ID_ATTEMPTS
        ))
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn started_at(&self) -> u64 {
        self.started_at
    }

    /// Append one event.
    ///
    /// `fields` is expected to be a JSON object and is merged into the record
    /// beside `ts`, `run` and `kind`; anything else is filed under `value`
    /// rather than dropped, because a log that silently discards what a caller
    /// handed it is worse than one with an oddly shaped record in it.
    pub fn event(&self, kind: &str, at: u64, fields: serde_json::Value) -> Result<(), String> {
        self.append(&[self.record(kind, at, fields)])
    }

    /// Append one event per line of `text`.
    ///
    /// Per line, and not one record holding the whole blob, because the blob
    /// form makes `grep -r` match a "line" that is an entire run — which
    /// defeats the only interface this layout exists to keep. Empty output
    /// writes nothing at all.
    pub fn output(&self, kind: &str, at: u64, text: &str) -> Result<(), String> {
        let records: Vec<String> = text
            .lines()
            .map(|line| self.record(kind, at, serde_json::json!({ "line": line })))
            .collect();
        if records.is_empty() {
            return Ok(());
        }
        self.append(&records)
    }

    fn record(&self, kind: &str, at: u64, fields: serde_json::Value) -> String {
        let mut object = serde_json::Map::new();
        object.insert("ts".to_string(), serde_json::json!(at));
        object.insert("run".to_string(), serde_json::json!(self.run_id));
        object.insert("kind".to_string(), serde_json::json!(kind));
        match fields {
            serde_json::Value::Object(mut extra) => object.append(&mut extra),
            other => {
                object.insert("value".to_string(), other);
            }
        }
        // Never pretty-printed: a record spread over several lines is a record
        // that is not one JSONL line, and every reader here is line-oriented.
        serde_json::Value::Object(object).to_string()
    }

    /// One open and one write for the whole batch — a chatty run is tens of
    /// thousands of lines, and reopening the file per line would make the log
    /// cost more than the CI command it is recording.
    ///
    /// `create(true)` even though [`open`](Self::open) already made the file,
    /// because something else may have taken it away underneath a run that is
    /// still going: a prune that compresses this partition replaces the
    /// `.jsonl` with a `.jsonl.gz` and unlinks the original, and every append
    /// after that would otherwise fail with `NotFound` and lose the rest of the
    /// run. Recreating splits one run across a `.gz` and a plain file, which is
    /// ugly but costs nothing — [`grep`] reads both, and `prune` refuses to
    /// compress the remainder over the archive that already exists. Losing the
    /// second half of a run is not recoverable, and the run is usually the one
    /// somebody is watching.
    fn append(&self, records: &[String]) -> Result<(), String> {
        let mut buffer = String::new();
        for record in records {
            buffer.push_str(record);
            buffer.push('\n');
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("cannot append to {}: {}", self.path.display(), e))?;
        file.write_all(buffer.as_bytes())
            .map_err(|e| format!("cannot append to {}: {}", self.path.display(), e))
    }
}

/// One day directory under the log root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    pub day: Day,
    pub dir: PathBuf,
}

/// One run's file inside a partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFile {
    pub run_id: String,
    pub path: PathBuf,
    pub compressed: bool,
}

/// The years a `{:04}` formatter can round-trip, which is every year this
/// writer can produce and therefore every year a partition may claim.
///
/// The bound is not decoration. `schema::day_start` shifts by eras of 400
/// years, so a hand-made `logs/ci/<huge>/01/01` would overflow the era
/// multiplication — a panic in a debug build, and in release a wrap to a
/// timestamp near zero, which reads as "older than every horizon" to the one
/// caller whose job is deciding what to delete. A negative year parses as an
/// `i64` and clamps to the same place. Both are refused here, where the month
/// is already refused for being 13.
const PARTITION_YEARS: std::ops::RangeInclusive<i64> = 1970..=9999;

/// Every `<YYYY>/<MM>/<DD>` partition under `root`, oldest first.
///
/// A component that is not a number, or names a year outside
/// [`PARTITION_YEARS`], a month outside `1..=12` or a day outside `1..=31`, is
/// not a directory this writer produced, so it is skipped rather than guessed
/// at — the same answer `plan::archive_months` gives for the month-resolution
/// layout, and for the same reason: this list is what a delete iterates over.
pub fn partitions(root: &Path) -> Result<Vec<Partition>, String> {
    let mut out = Vec::new();
    for year_name in subdirectories(root)? {
        let Ok(year) = year_name.parse::<i64>() else {
            continue;
        };
        if !PARTITION_YEARS.contains(&year) {
            continue;
        }
        let year_dir = root.join(&year_name);
        for month_name in subdirectories(&year_dir)? {
            let Ok(month) = month_name.parse::<u32>() else {
                continue;
            };
            if !(1..=12).contains(&month) {
                continue;
            }
            let month_dir = year_dir.join(&month_name);
            for day_name in subdirectories(&month_dir)? {
                let Ok(day) = day_name.parse::<u32>() else {
                    continue;
                };
                if !(1..=31).contains(&day) {
                    continue;
                }
                out.push(Partition {
                    day: (year, month, day),
                    dir: month_dir.join(&day_name),
                });
            }
        }
    }
    out.sort_by_key(|partition| partition.day);
    Ok(out)
}

/// The logs in one partition, sorted by run id, and the names of anything else
/// found there.
///
/// The second list is what keeps a delete honest. A run id sorts by time, so
/// sorting by name puts the runs of a day in the order they happened.
///
/// A partition that is no longer there reads as empty, not as an error. A
/// prune walks a snapshot of directory names, and a second prune — another
/// `forgectl ci prune`, or the pass a `run_ci` in some other process applies for
/// itself; nothing serialises them — can take a day between the two steps.
/// Aborting there would leave every older partition in the walk unpruned and
/// tell the operator the root was corrupt, so "already gone" is answered the
/// way `subdirectories` already answers it.
///
/// A symlink is never a log, whatever it points at, for the reason
/// [`subdirectories`] gives: `gzip` would follow it out of the root and
/// `remove_dir_all` would not. It is named as foreign instead, which keeps the
/// whole day.
fn partition_contents(dir: &Path) -> Result<(Vec<LogFile>, Vec<String>), String> {
    let mut logs = Vec::new();
    let mut foreign = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((logs, foreign)),
        Err(e) => return Err(format!("cannot read {}: {}", dir.display(), e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {}", dir.display(), e))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            foreign.push(entry.file_name().to_string_lossy().into_owned());
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            foreign.push(name.to_string());
            continue;
        };
        if !kind.is_file() {
            foreign.push(name.to_string());
            continue;
        }
        if let Some(run_id) = name.strip_suffix(".jsonl.gz") {
            logs.push(LogFile {
                run_id: run_id.to_string(),
                path: entry.path(),
                compressed: true,
            });
        } else if let Some(run_id) = name.strip_suffix(".jsonl") {
            logs.push(LogFile {
                run_id: run_id.to_string(),
                path: entry.path(),
                compressed: false,
            });
        } else {
            foreign.push(name.to_string());
        }
    }
    logs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    foreign.sort();
    Ok((logs, foreign))
}

/// The sorted names of `dir`'s real subdirectories, or nothing at all when
/// `dir` does not exist — a node that has never run CI has no log root, and
/// that is not an error for a prune or a search.
///
/// A symlink is not a subdirectory here even when it points at one. This
/// writer never makes one, so a link is somebody else's, and following it
/// takes the walk somewhere the log root does not own: `remove_dir_all`
/// unlinks the link and leaves the target, so a prune would report a day
/// removed while every log it named still existed, and `gzip` resolves the
/// link and rewrites files on the other side of it — the one operation here
/// that mutates contents, escaping the root the rest of this module is careful
/// to stay inside.
fn subdirectories(dir: &Path) -> Result<Vec<String>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {}", dir.display(), e)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {}", dir.display(), e))?;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        // A name that is not valid UTF-8 cannot be part of a
        // `<YYYY>/<MM>/<DD>` path this writer produced, so it belongs to
        // somebody else and is left alone rather than refused.
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// The partitions retention may not touch, and which features hold them.
///
/// "Still referenced by an unarchived feature's gate verdict" is
/// `Database::feature_archived` — the same test the archive listing and the
/// save both use — rather than `archived_at.is_some()`, so retention and
/// `archive-status` can never disagree about which records are still part of
/// the active set.
///
/// A run id a live feature carries but this build cannot place is an error for
/// the whole pass, not a partition quietly left unprotected. The alternative
/// failure mode is deleting the log that verdict came out of.
pub fn protected_days(db: &Database) -> Result<BTreeMap<Day, Vec<String>>, String> {
    let mut held: BTreeMap<Day, Vec<String>> = BTreeMap::new();
    for (id, feature) in &db.features {
        if db.feature_archived(id) {
            continue;
        }
        let Some(run_id) = feature.ci_run_id.as_deref() else {
            continue;
        };
        let day = run_day(run_id).map_err(|why| {
            format!(
                "feature {} points at a CI run this build cannot place: {}",
                id, why
            )
        })?;
        held.entry(day).or_default().push(id.clone());
    }
    for holders in held.values_mut() {
        holders.sort();
    }
    Ok(held)
}

/// What one pass of [`prune`] did, or would have done.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub root: PathBuf,
    pub dry_run: bool,
    /// Partitions looked at, whatever was decided about them.
    pub scanned: usize,
    pub removed: Vec<Day>,
    pub compressed: Vec<(Day, String)>,
    /// Days past the retention window that a live feature still points at,
    /// with the features holding them.
    pub protected: Vec<(Day, Vec<String>)>,
    /// Days holding something this writer did not produce, with the names.
    pub foreign: Vec<(Day, Vec<String>)>,
}

/// A pass that stopped part-way, and everything it had already done when it
/// did.
///
/// The report travels with the error on purpose. This code deletes whole
/// directories, and the partitions are walked oldest first, so by the time
/// anything can fail — a `gzip` that is not installed, a directory another
/// pass took — several days may already be gone. An `Err(String)` on its own
/// throws that audit trail away and leaves the operator with `Error: <why>`
/// and no idea what left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneFailure {
    /// Boxed only to keep the `Err` variant small enough that returning it by
    /// value is not a pessimisation; read it straight through.
    pub report: Box<PruneReport>,
    pub why: String,
}

impl PruneFailure {
    /// What was done, then why it stopped — in that order, because the first
    /// half is the part that cannot be undone.
    pub fn lines(&self) -> Vec<String> {
        let mut out = self.report.lines();
        out.push(format!("  stopped: {}", self.why));
        out
    }
}

impl std::fmt::Display for PruneFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.why)
    }
}

impl PruneReport {
    /// Whether the pass changed anything on disk. A pass that only kept things
    /// has nothing to say to a caller that was doing something else.
    pub fn changed_nothing(&self) -> bool {
        self.removed.is_empty() && self.compressed.is_empty()
    }

    /// One line, for a caller that ran retention as a side effect of something
    /// else.
    pub fn summary(&self) -> String {
        format!(
            "{}{} partition(s) removed, {} file(s) compressed",
            if self.dry_run { "would have: " } else { "" },
            self.removed.len(),
            self.compressed.len()
        )
    }

    /// The whole report, a line at a time, for `forgectl ci prune`.
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!(
            "{} — {} partition(s)",
            self.root.display(),
            self.scanned
        )];
        for day in &self.removed {
            out.push(format!(
                "  {} {}",
                if self.dry_run {
                    "would remove"
                } else {
                    "removed"
                },
                day_label(*day)
            ));
        }
        for (day, run_id) in &self.compressed {
            out.push(format!(
                "  {} {} {}",
                if self.dry_run {
                    "would compress"
                } else {
                    "compressed"
                },
                day_label(*day),
                run_id
            ));
        }
        for (day, holders) in &self.protected {
            out.push(format!(
                "  kept {} — still referenced by {}",
                day_label(*day),
                holders.join(", ")
            ));
        }
        for (day, names) in &self.foreign {
            out.push(format!(
                "  kept {} — holds files this writer did not produce: {}",
                day_label(*day),
                names.join(", ")
            ));
        }
        if self.removed.is_empty() && self.compressed.is_empty() {
            out.push("  nothing to do".to_string());
        }
        out
    }

    fn failed(self, why: String) -> PruneFailure {
        PruneFailure {
            report: Box::new(self),
            why,
        }
    }
}

/// How long past a day's close its files are left alone, whatever the horizon
/// says.
///
/// Deletion gets this margin by accident: `retention_days: 0` means keep
/// forever, so the smallest live window is one day and a partition is only a
/// candidate a full day after it closed. Compression had no such floor —
/// `grep_horizon_days` may legitimately be `0` — and a run that started at
/// 23:59 and was still going at 00:00:01 could have its open log replaced by a
/// `.gz` underneath it. One day is the same margin, stated rather than
/// inherited, and it is what makes "a day still in reach of a running build is
/// never touched" true of both branches.
const SETTLING_DAYS: u32 = 1;

/// Apply the configured retention and compression policy to `root`.
///
/// Retention is enforced here, by forgectl, rather than left to a cron job
/// running `find -delete`: this is the code that knows which day still holds
/// the run somebody's gate verdict came out of, and a `find` does not.
///
/// The decision for each partition is made from its directory name alone —
/// `day_start` turns that name back into a timestamp — so no file is opened to
/// decide whether the day it is in should go. Today's partition is never a
/// candidate for anything, because every age is measured from the moment a day
/// closed.
///
/// `retention_days: 0` means keep forever and is the default. A partition
/// beyond the retention window that a live feature still points at is kept and
/// reported — and then offered to the compression branch like any other day,
/// because compression is reversible and deletion is not, and a day held open
/// by a live verdict is the one that will sit on disk longest.
pub fn prune(
    root: &Path,
    db: &Database,
    now: u64,
    dry_run: bool,
) -> Result<PruneReport, PruneFailure> {
    let mut report = PruneReport {
        root: root.to_path_buf(),
        dry_run,
        ..PruneReport::default()
    };
    // A relative root is a delete that depends on the directory the command
    // was run from. `log_root` already anchors the relative default to the
    // project root, so reaching here means there is no project either, and
    // there is no honest path to prune.
    if !root.is_absolute() {
        return Err(report.failed(format!(
            "refusing to prune a relative log root ({}): set state_dir to an absolute path",
            root.display()
        )));
    }
    // The protection this pass applies comes out of `db.features`, so a
    // database with no plan behind it protects nothing — and "nothing is
    // protected" is indistinguishable, from in here, from "no feature points
    // at any of these days". `repo_segment` already makes the root a name of
    // the store, so the two can no longer describe different repositories;
    // this is the remaining case, where the store this root is named after
    // holds no plan at all. Deleting on the strength of a ledger that is not
    // there is exactly the failure retention exists to avoid.
    let store = db.config().store_path.clone();
    match store.as_deref() {
        Some(store) if forge_core::plan::is_managed(store) => {}
        Some(store) => {
            return Err(report.failed(format!(
                "refusing to prune {}: no plan at {}, so no gate verdict can be seen and \
                 every partition would look unreferenced",
                root.display(),
                store.display()
            )))
        }
        None => {
            return Err(report.failed(format!(
                "refusing to prune {}: this database names no plan store, so no gate \
                 verdict can be seen and every partition would look unreferenced",
                root.display()
            )))
        }
    }
    let config = db.config();
    let retention_days = config.log_retention_days.value;
    let horizon_days = config.log_grep_horizon_days.value;
    let compress = config.log_compress_beyond_horizon.value;
    // Before the walk, so a run id nobody can place stops the pass while
    // everything is still on disk.
    let protected = protected_days(db).map_err(|why| report.clone().failed(why))?;

    let walked = match partitions(root) {
        Ok(walked) => walked,
        Err(why) => return Err(report.failed(why)),
    };
    for partition in walked {
        report.scanned += 1;
        let (files, foreign) = match partition_contents(&partition.dir) {
            Ok(contents) => contents,
            Err(why) => return Err(report.failed(why)),
        };
        if !foreign.is_empty() {
            // Somebody else's file is in here. `remove_dir_all` would take it
            // with the logs, so the whole day is left alone and named.
            report.foreign.push((partition.day, foreign));
            continue;
        }
        let end = day_end(partition.day);
        let held = protected.get(&partition.day);

        if retention_days > 0 && beyond(end, retention_days, now) {
            match held {
                Some(holders) => report.protected.push((partition.day, holders.clone())),
                None => {
                    if !dry_run {
                        if let Err(e) = remove_partition(&partition.dir) {
                            return Err(report.failed(e));
                        }
                    }
                    report.removed.push(partition.day);
                    continue;
                }
            }
        }

        // A protected day falls through to here; a deleted one never does.
        if compress && beyond(end, horizon_days.max(SETTLING_DAYS), now) {
            for file in files.iter().filter(|file| !file.compressed) {
                // A `.gz` already beside a plain log of the same run is the
                // half-compressed run `RunLog::append` recreates: `gzip -f`
                // would overwrite the archive with the remainder and lose the
                // first half. Named rather than merged, because merging two
                // halves of a log is not this function's business.
                let archive = with_gz_suffix(&file.path);
                if archive.exists() {
                    report
                        .foreign
                        .push((partition.day, vec![format!("{}.jsonl.gz", file.run_id)]));
                    continue;
                }
                if !dry_run {
                    if let Err(e) = compress_file(&file.path) {
                        return Err(report.failed(e));
                    }
                }
                report.compressed.push((partition.day, file.run_id.clone()));
            }
        }
    }
    // The `<YYYY>` and `<MM>` directories an emptied partition leaves behind
    // are kept. Removing them would race `RunLog::open`, which creates the
    // whole chain and then claims a file in it: a directory deleted between
    // those two steps costs a running build its log, and an empty directory
    // costs an inode.
    Ok(report)
}

/// `<path>.gz`, as `gzip` would name it.
fn with_gz_suffix(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".gz");
    PathBuf::from(name)
}

/// Remove one day directory, treating "already gone" as done.
///
/// Two passes can race — two `forgectl ci prune`, or one of those against the pass
/// a `run_ci` in another process applies for itself — and the loser must not
/// abort the rest of its walk over a directory the winner already took.
fn remove_partition(dir: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {}", dir.display(), e)),
    }
}

/// One line of one run that matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub day: Day,
    pub run_id: String,
    pub kind: String,
    pub line: String,
    pub file: PathBuf,
}

/// What one [`grep`] pass found, and what it could not look inside.
///
/// Two lists rather than a `Result`, because the honest answer to "has this
/// flake happened before" when one archive is unreadable is "here is what I
/// found, and here is the file I could not open" — not silence. Returning
/// `Err` for the first bad file threw away every hit in every other partition,
/// and compressed partitions are the oldest, so the bad file is reached
/// *before* everything a plain-text `grep -r` would still have found. That
/// made this tool strictly worse than the `grep -r` it exists to be a superset
/// of.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrepReport {
    pub matches: Vec<Match>,
    /// Logs that could not be read, with why. Never silently skipped: "an
    /// answer never depends on a file's age" means an unsearchable file has to
    /// be said out loud.
    pub unreadable: Vec<String>,
}

/// Search every partition under `root` for `pattern`, oldest run first.
///
/// Plain and compressed partitions are walked in one pass and reported
/// identically, so an answer never depends on how old a file is — which is the
/// whole reason compression is allowed to exist at all.
///
/// The pattern is matched against the raw record *and* against the decoded
/// `line`, and the decoded `line` is what gets reported. Matching the raw
/// record is what keeps this and `grep -r` in agreement — a search for a
/// branch name or a run id finds the `run_start` record that carries it —
/// but the record is `serde_json` output, so a printed line containing a
/// quote, a backslash or a tab is stored escaped and the raw test alone would
/// answer "no matches" for `expected "foo"`, which is a very ordinary thing to
/// search a test log for. Matching either makes this a strict superset of
/// `grep -r` over the same bytes for one extra comparison; a record still
/// yields at most one match.
///
/// A substring, not a regular expression — the value here is the run id, the
/// date and the compressed partitions, not out-matching grep, and an operator
/// who wants a regular expression has `grep -rE` over the same root.
pub fn grep(root: &Path, pattern: &str) -> Result<GrepReport, String> {
    let mut report = GrepReport::default();
    for partition in partitions(root)? {
        let (files, _) = partition_contents(&partition.dir)?;
        for file in files {
            let text = match read_log(&file) {
                Ok(text) => text,
                Err(why) => {
                    report.unreadable.push(why);
                    continue;
                }
            };
            for raw in text.lines() {
                let record: Option<serde_json::Value> = serde_json::from_str(raw).ok();
                let field = |name: &str| {
                    record
                        .as_ref()
                        .and_then(|value| value.get(name))
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                };
                let line = field("line");
                let hit = raw.contains(pattern)
                    || line.as_deref().is_some_and(|line| line.contains(pattern));
                if !hit {
                    continue;
                }
                report.matches.push(Match {
                    day: partition.day,
                    run_id: file.run_id.clone(),
                    kind: field("kind").unwrap_or_else(|| "-".to_string()),
                    line: line.unwrap_or_else(|| raw.to_string()),
                    file: file.path.clone(),
                });
            }
        }
    }
    Ok(report)
}

/// Read one log, decompressing it if that is what it is.
///
/// Decoded lossily, the same answer `forge_git::run_in` gives for a capture cut
/// mid-codepoint: a log is arbitrary program output, and a byte sequence no
/// pattern could match is not a reason to refuse the whole search.
fn read_log(file: &LogFile) -> Result<String, String> {
    if !file.compressed {
        let bytes = std::fs::read(&file.path)
            .map_err(|e| format!("cannot read {}: {}", file.path.display(), e))?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    // Out of process, the way this codebase already reaches git and the CI
    // command itself, rather than linking a decompressor into a workspace that
    // has deliberately stayed at five direct dependencies. It also keeps the
    // decompressor honestly the exception path rather than something the
    // normal read goes through.
    //
    // Spawned here rather than through `forge_git::run_in`, and that is not
    // tidiness. `run_in` caps a captured stream at 16MiB and keeps draining
    // past the cap while discarding, so a gzip of a larger log would exit 0
    // with its output silently cut in half — and a run's log is one record per
    // line of a stdout that is itself capped at 16MiB, plus stderr, plus the
    // JSON envelope, so tens of megabytes is ordinary. That cap exists to
    // bound what gets stored on a feature; applied here it would mean a search
    // stops finding a line purely because the partition aged past the grep
    // horizon, which is the one thing this whole layout promises cannot
    // happen.
    let output = std::process::Command::new("gzip")
        .arg("-dc")
        .arg(&file.path)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            format!(
                "cannot read {}: gzip -dc failed: {}",
                file.path.display(),
                e
            )
        })?;
    if !output.status.success() {
        // Never skipped. "An answer never depends on a file's age" means a
        // partition that cannot be read is reported, not passed over — silence
        // would report "no matches" for a flake that is in there.
        return Err(format!(
            "cannot read {}: gzip -dc failed: {}",
            file.path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Replace one log with its gzip, in place.
fn compress_file(path: &Path) -> Result<(), String> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("cannot compress {}: the path is not UTF-8", path.display()))?;
    // `-n` keeps the name and timestamp out of the header, so the compressed
    // bytes are a function of the log and of nothing else.
    let result = forge_git::run_in("gzip", &["-n", "-f", text], None);
    if !result.exit_ok {
        return Err(format!(
            "cannot compress {}: gzip failed: {}",
            path.display(),
            result.stderr.trim()
        ));
    }
    Ok(())
}

/// The days a log root currently holds, for a caller that wants to say so.
pub fn held_days(root: &Path) -> Result<BTreeSet<Day>, String> {
    Ok(partitions(root)?
        .into_iter()
        .map(|partition| partition.day)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::{Feature, FeatureKind, FeatureStatus, GateVerdict};

    /// 2026-08-23T14:15:30Z, the day most of these tests write into.
    const AUG_23: u64 = 1_787_494_530;

    /// A state directory this test created, and nothing else.
    ///
    /// Every test that deletes goes through here, so no test can name a
    /// directory it did not make. The process id is not decoration: two test
    /// binaries running at once otherwise delete each other's fixtures, which
    /// is the documented cause of the intermittent `plan::tests` failures.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("forge-ci-log-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A plan store `is_managed` accepts, so that a test database looks to
    /// `prune` like one that really was loaded from a ledger.
    ///
    /// It is a real (if minimal) store rather than a bare path because the
    /// rail it satisfies is a real one: a prune whose database has no plan
    /// behind it sees no gate verdicts and would find every partition
    /// unreferenced.
    fn managed_store(state: &Path) -> PathBuf {
        let store = state.join("ledger.plan");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("plan.yaml"), "features: {}\n").unwrap();
        store
    }

    /// A database whose configuration points its log root at `state`.
    fn db_at(state: &Path, retention: u32, horizon: u32, compress: bool) -> Database {
        let mut db = Database::new();
        db.set_config(forge_core::config::Config {
            state_dir: forge_core::config::Resolved {
                value: state.to_path_buf(),
                layer: forge_core::config::Layer::Global,
            },
            store_path: Some(managed_store(state)),
            log_retention_days: forge_core::config::Resolved {
                value: retention,
                layer: forge_core::config::Layer::Global,
            },
            log_grep_horizon_days: forge_core::config::Resolved {
                value: horizon,
                layer: forge_core::config::Layer::Global,
            },
            log_compress_beyond_horizon: forge_core::config::Resolved {
                value: compress,
                layer: forge_core::config::Layer::Global,
            },
            ..Default::default()
        });
        db
    }

    /// Spelled out field by field on purpose: adding a field to `Feature`
    /// should break this and make somebody decide what a logged run does with
    /// it.
    fn feature(id: &str) -> Feature {
        Feature {
            id: id.to_string(),
            problem: "p".to_string(),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Specced,
            archived_at: None,
            acceptance_criteria: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 1,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        }
    }

    /// Write one finished run into the partition for `at`, and return its id.
    fn write_run(root: &Path, feature_id: &str, at: u64, line: &str) -> String {
        let log = RunLog::open(root, feature_id, at).unwrap();
        log.event(
            "run_start",
            at,
            serde_json::json!({ "feature": feature_id }),
        )
        .unwrap();
        log.output("stdout", at + 1, line).unwrap();
        log.event("run_end", at + 2, serde_json::json!({ "green": true }))
            .unwrap();
        log.run_id().to_string()
    }

    #[test]
    fn a_run_writes_into_the_partition_for_its_start_date() {
        let state = scratch("start-date");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());

        let log = RunLog::open(&root, "ci-log-layout-retention", AUG_23).unwrap();
        assert_eq!(
            log.path(),
            root.join("2026")
                .join("08")
                .join("23")
                .join(format!("{}.jsonl", log.run_id()))
        );
        assert_eq!(
            log.run_id(),
            "20260823T141530Z-ci-log-layout-retention",
            "the id opens with the run's own start stamp"
        );

        // The path is a property of the run, not of the event: three events at
        // three different times all land in the file the run opened.
        let opened = log.path().to_path_buf();
        log.event(
            "run_start",
            AUG_23,
            serde_json::json!({ "command": "cargo test" }),
        )
        .unwrap();
        log.output("stdout", AUG_23 + 90, "running 42 tests")
            .unwrap();
        log.event(
            "run_end",
            AUG_23 + 120,
            serde_json::json!({ "green": true }),
        )
        .unwrap();
        assert_eq!(log.path(), opened);

        let text = std::fs::read_to_string(&opened).unwrap();
        assert_eq!(text.lines().count(), 3, "{}", text);
        for line in text.lines() {
            let record: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(record["run"], serde_json::json!(log.run_id()));
        }

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_run_that_spans_midnight_keeps_every_event_in_one_file() {
        let state = scratch("midnight");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());

        // 2026-08-23T23:59:30Z, finishing at 00:00:30 the next day.
        let started_at = 1_787_529_570;
        let log = RunLog::open(&root, "x", started_at).unwrap();
        log.event("run_start", started_at, serde_json::json!({}))
            .unwrap();
        log.output("stdout", started_at + 45, "still running")
            .unwrap();
        log.event(
            "run_end",
            started_at + 60,
            serde_json::json!({ "green": false }),
        )
        .unwrap();

        assert_eq!(
            partitions(&root).unwrap().len(),
            1,
            "a run that crossed midnight opened a second partition"
        );
        assert_eq!(partitions(&root).unwrap()[0].day, (2026, 8, 23));
        assert!(!root.join("2026").join("08").join("24").exists());
        assert_eq!(
            std::fs::read_to_string(log.path()).unwrap().lines().count(),
            3
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn retention_deletes_partitions_past_the_horizon_and_keeps_everything_inside_it() {
        let state = scratch("retention");
        let db = db_at(&state, 7, 7, false);
        let root = log_root(db.config());

        // "Now" is 2026-08-23T14:15:30Z, and a seven-day window keeps every
        // partition from the 16th on.
        for days_back in 0..12u64 {
            write_run(
                &root,
                "x",
                AUG_23 - days_back * SECONDS_PER_DAY,
                "hello from the past",
            );
        }
        assert_eq!(partitions(&root).unwrap().len(), 12);

        let report = prune(&root, &db, AUG_23, false).unwrap();
        let left: Vec<Day> = held_days(&root).unwrap().into_iter().collect();
        assert_eq!(
            left,
            vec![
                (2026, 8, 16),
                (2026, 8, 17),
                (2026, 8, 18),
                (2026, 8, 19),
                (2026, 8, 20),
                (2026, 8, 21),
                (2026, 8, 22),
                (2026, 8, 23),
            ],
            "report was {:?}",
            report
        );
        assert_eq!(
            report.removed,
            vec![(2026, 8, 12), (2026, 8, 13), (2026, 8, 14), (2026, 8, 15)]
        );
        assert!(report.protected.is_empty());

        // A second pass has nothing left to take, which is what makes the
        // window a boundary rather than a countdown.
        let again = prune(&root, &db, AUG_23, false).unwrap();
        assert!(again.changed_nothing(), "{:?}", again);

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn retention_never_removes_a_partition_a_live_gate_verdict_points_at() {
        let state = scratch("protected");
        let mut db = db_at(&state, 3, 3, false);
        let root = log_root(db.config());

        let old_run = write_run(&root, "held", AUG_23 - 9 * SECONDS_PER_DAY, "the failure");
        write_run(&root, "loose", AUG_23 - 8 * SECONDS_PER_DAY, "nobody cares");

        // The verdict that points at the old run: a feature still in the
        // active set, whose CI answer came out of that day.
        let mut held = feature("held");
        held.ci_checks_green = false;
        held.ci_run_id = Some(old_run.clone());
        db.add_feature(held);

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 15)]);
        assert_eq!(
            report.protected,
            vec![((2026, 8, 14), vec!["held".to_string()])]
        );
        assert!(
            root.join("2026").join("08").join("14").exists(),
            "the partition holding a live verdict's run was deleted"
        );

        // Archived, the same feature protects nothing: its record has left the
        // active set, and so has its claim on the log.
        let record = db.features.get_mut("held").unwrap();
        record.status = FeatureStatus::Merged;
        record.archived_at = Some(AUG_23);
        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 14)]);
        assert!(!root.join("2026").join("08").join("14").exists());

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_run_id_a_live_feature_carries_but_cannot_be_placed_stops_the_whole_pass() {
        let state = scratch("bad-run-id");
        let mut db = db_at(&state, 3, 3, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "old");

        let mut broken = feature("broken");
        broken.ci_run_id = Some("hand-edited".to_string());
        db.add_feature(broken);

        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(failure.why.contains("broken"), "{}", failure.why);
        assert!(
            failure.report.removed.is_empty(),
            "the pass stopped before the walk, so nothing should have gone: {:?}",
            failure.report
        );
        assert!(
            root.join("2026").join("08").join("14").exists(),
            "a pass that could not read a run id still deleted something"
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn ci_grep_finds_a_line_in_both_a_plain_and_a_compressed_partition() {
        let state = scratch("grep");
        let db = db_at(&state, 0, 3, true);
        let root = log_root(db.config());

        let old_run = write_run(
            &root,
            "flaky",
            AUG_23 - 9 * SECONDS_PER_DAY,
            "thread 'x' panicked at plan/mod.rs:412",
        );
        let new_run = write_run(
            &root,
            "flaky",
            AUG_23 - SECONDS_PER_DAY,
            "thread 'x' panicked at plan/mod.rs:412",
        );

        // Compression is what makes the two partitions differ; retention is
        // off, so nothing is deleted on the way.
        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(
            report.compressed,
            vec![((2026, 8, 14), old_run.clone())],
            "only the partition beyond the horizon should have been compressed"
        );
        assert!(root
            .join("2026")
            .join("08")
            .join("14")
            .join(format!("{}.jsonl.gz", old_run))
            .exists());
        assert!(root
            .join("2026")
            .join("08")
            .join("22")
            .join(format!("{}.jsonl", new_run))
            .exists());

        let found = grep(&root, "panicked at plan/mod.rs:412").unwrap();
        assert!(found.unreadable.is_empty(), "{:?}", found);
        let hits = found.matches;
        assert_eq!(hits.len(), 2, "{:?}", hits);
        assert_eq!(hits[0].day, (2026, 8, 14));
        assert_eq!(hits[0].run_id, old_run);
        assert_eq!(hits[0].kind, "stdout");
        assert_eq!(hits[0].line, "thread 'x' panicked at plan/mod.rs:412");
        assert_eq!(hits[1].day, (2026, 8, 22));
        assert_eq!(hits[1].run_id, new_run);
        assert_eq!(hits[1].line, "thread 'x' panicked at plan/mod.rs:412");

        let _ = std::fs::remove_dir_all(&state);
    }

    /// The criterion, run rather than asserted: `grep -r` over the root, with
    /// no tooling and no knowledge of the layout, finds the line in every
    /// partition the node has written.
    #[test]
    fn grep_r_over_the_log_root_finds_a_line_in_every_partition() {
        let state = scratch("grep-r");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());

        for days_back in 0..4u64 {
            write_run(
                &root,
                "flaky",
                AUG_23 - days_back * SECONDS_PER_DAY,
                "thread 'x' panicked at plan/mod.rs:412",
            );
        }

        let out = std::process::Command::new("grep")
            .args(["-r", "panicked at plan/mod.rs:412"])
            .arg(&root)
            .output()
            .expect("failed to run grep");
        assert!(out.status.success(), "grep found nothing under {:?}", root);
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            text.lines().count(),
            4,
            "grep -r should see one line per partition, got:\n{}",
            text
        );
        for day in [
            "/2026/08/20/",
            "/2026/08/21/",
            "/2026/08/22/",
            "/2026/08/23/",
        ] {
            assert!(text.contains(day), "no hit under {}:\n{}", day, text);
        }

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn compression_leaves_partitions_inside_the_grep_horizon_alone() {
        let state = scratch("horizon");
        let db = db_at(&state, 0, 30, true);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 29 * SECONDS_PER_DAY, "recent enough");

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert!(report.compressed.is_empty(), "{:?}", report);

        // Off by default, whatever the horizon says.
        let default_db = db_at(&state, 0, 0, false);
        let report = prune(&root, &default_db, AUG_23, false).unwrap();
        assert!(report.compressed.is_empty(), "{:?}", report);

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_dry_run_names_what_would_go_and_removes_nothing() {
        let state = scratch("dry-run");
        let db = db_at(&state, 2, 2, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "old");

        let report = prune(&root, &db, AUG_23, true).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 14)]);
        assert!(report.lines().iter().any(|l| l.contains("would remove")));
        assert!(
            root.join("2026").join("08").join("14").exists(),
            "a dry run deleted a partition"
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_partition_holding_a_file_this_writer_did_not_produce_is_kept_whole() {
        let state = scratch("foreign");
        let db = db_at(&state, 2, 2, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "old");
        let day = root.join("2026").join("08").join("14");
        std::fs::write(day.join("notes.txt"), "somebody's working file").unwrap();

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert!(report.removed.is_empty(), "{:?}", report);
        assert_eq!(
            report.foreign,
            vec![((2026, 8, 14), vec!["notes.txt".to_string()])]
        );
        assert!(day.join("notes.txt").exists());

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_relative_log_root_is_refused_rather_than_pruned() {
        let mut db = Database::new();
        db.set_config(forge_core::config::Config::default());
        let root = log_root(db.config());
        assert!(
            !root.is_absolute(),
            "the default state_dir stopped being relative; this rail needs rewriting"
        );
        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(failure.why.contains("relative log root"), "{}", failure.why);
    }

    #[test]
    fn a_relative_state_dir_is_anchored_to_the_project_root() {
        let mut db = Database::new();
        db.set_config(forge_core::config::Config {
            project_root: Some(PathBuf::from("/srv/checkouts/forgectl")),
            ..Default::default()
        });
        assert_eq!(
            log_root(db.config()),
            PathBuf::from("/srv/checkouts/forgectl/.forgectl.state/forgectl/logs/ci")
        );
    }

    #[test]
    fn two_runs_of_one_feature_in_the_same_second_get_their_own_files() {
        let state = scratch("collision");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());

        let first = RunLog::open(&root, "x", AUG_23).unwrap();
        let second = RunLog::open(&root, "x", AUG_23).unwrap();
        assert_ne!(first.run_id(), second.run_id());
        assert_ne!(first.path(), second.path());
        assert_eq!(run_day(second.run_id()).unwrap(), (2026, 8, 23));

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_run_id_names_the_partition_it_was_written_into() {
        assert_eq!(
            run_day("20260823T141530Z-ci-log-layout-retention").unwrap(),
            (2026, 8, 23)
        );
        assert_eq!(run_day("20240229T000000Z-x-2").unwrap(), (2024, 2, 29));
        for bad in [
            "",
            "x",
            "20260823-141530Z-x",
            "2026082 T141530Z-x",
            "20261323T141530Z-x",
            "20260800T141530Z-x",
        ] {
            assert!(run_day(bad).is_err(), "'{}' was accepted as a run id", bad);
        }
    }

    /// Whether this process can write through a mode that forbids it, which
    /// root can and which makes every permission-based test vacuous.
    fn permissions_are_enforced() -> bool {
        let probe = std::env::temp_dir().join(format!(
            "forge-ci-log-perm-probe-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&probe);
        std::fs::write(&probe, "x").unwrap();
        let mut mode = std::fs::metadata(&probe).unwrap().permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(&probe, mode).unwrap();
        let enforced = std::fs::OpenOptions::new()
            .append(true)
            .open(&probe)
            .is_err();
        let mut mode = std::fs::metadata(&probe).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        mode.set_readonly(false);
        let _ = std::fs::set_permissions(&probe, mode);
        let _ = std::fs::remove_file(&probe);
        enforced
    }

    /// The log root is the *repository's*, not the checkout's.
    ///
    /// `project_root` answers the linked worktree a command was run from, so
    /// anchoring on it gave one repository a log root per worktree: `grep -r`
    /// from trunk could not see a run recorded in `wt-foo`, retention only ever
    /// walked the root it was invoked from, and a removed worktree stranded one
    /// nothing would ever prune.
    #[test]
    fn every_worktree_of_one_repository_shares_one_log_root() {
        let state = PathBuf::from("/var/lib/forgectl");
        let store = PathBuf::from("/srv/checkouts/ctl.plan");
        let root_of = |checkout: &str| {
            let mut db = Database::new();
            db.set_config(forge_core::config::Config {
                state_dir: forge_core::config::Resolved {
                    value: state.clone(),
                    layer: forge_core::config::Layer::Global,
                },
                project_root: Some(PathBuf::from(checkout)),
                store_path: Some(store.clone()),
                ..Default::default()
            });
            log_root(db.config())
        };

        let trunk = root_of("/srv/checkouts/ctl");
        let worktree = root_of("/srv/checkouts/wt-ci-log-layout-retention");
        assert_eq!(trunk, worktree);
        assert_eq!(trunk, state.join("ctl").join("logs").join("ci"));
    }

    /// The other half of naming the root after the store: the root a prune
    /// walks and the features whose verdicts protect it now come from the same
    /// place, so a `--db` pointing somewhere else names a different root
    /// instead of deleting this one with an empty protection set.
    #[test]
    fn a_different_plan_store_names_a_different_log_root() {
        let state = PathBuf::from("/var/lib/forgectl");
        let root_of = |store: &str| {
            let mut db = Database::new();
            db.set_config(forge_core::config::Config {
                state_dir: forge_core::config::Resolved {
                    value: state.clone(),
                    layer: forge_core::config::Layer::Global,
                },
                project_root: Some(PathBuf::from("/srv/checkouts/ctl")),
                store_path: Some(PathBuf::from(store)),
                ..Default::default()
            });
            log_root(db.config())
        };
        assert_eq!(
            root_of("/srv/checkouts/ctl.plan"),
            state.join("ctl").join("logs").join("ci")
        );
        assert_eq!(
            root_of("/tmp/junk.plan"),
            state.join("junk").join("logs").join("ci")
        );
    }

    /// A database with no plan behind it sees no gate verdict, so every
    /// partition looks unreferenced. Deleting on the strength of a ledger that
    /// is not there is the failure retention exists to avoid.
    #[test]
    fn a_prune_refuses_when_the_database_has_no_plan_behind_it() {
        let state = scratch("no-plan");
        let mut db = db_at(&state, 3, 3, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "old");
        let day = root.join("2026").join("08").join("14");
        assert!(day.is_dir());

        // The store this root is named after, with its plan taken away.
        let mut config = db.config().clone();
        let store = config.store_path.clone().unwrap();
        std::fs::remove_file(store.join("plan.yaml")).unwrap();
        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(failure.why.contains("no plan at"), "{}", failure.why);
        assert!(
            day.is_dir(),
            "a prune with no ledger behind it deleted a day"
        );

        // And a database that names no store at all is the same refusal: it is
        // what `forgectl` would have if it had never resolved one.
        config.store_path = None;
        db.set_config(config);
        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(
            failure.why.contains("names no plan store"),
            "{}",
            failure.why
        );
        assert!(day.is_dir());

        let _ = std::fs::remove_dir_all(&state);
    }

    /// Criterion 5's promise is that an answer never depends on a file's age,
    /// and a 16MiB read cap on the decompressor broke exactly that: a run's
    /// log is one record per line of a stdout already capped at 16MiB, so a
    /// single verbose run clears the cap comfortably. Compressed, the tail of
    /// it simply stopped existing as far as a search was concerned.
    #[test]
    fn a_compressed_log_past_the_capture_cap_is_still_searched_whole() {
        let state = scratch("big-gz");
        let db = db_at(&state, 0, 3, true);
        let root = log_root(db.config());

        let at = AUG_23 - 9 * SECONDS_PER_DAY;
        let log = RunLog::open(&root, "verbose", at).unwrap();
        // Comfortably past `forge_git::MAX_CAPTURED_OUTPUT_BYTES`, which is
        // 16MiB, with the needle last so only a whole read can find it. Long
        // lines rather than many, because the size is the point and the
        // per-record JSON is not.
        let filler = "a line of ordinary test output that says nothing at all ".repeat(200);
        let mut bulk = String::with_capacity(18 * 1024 * 1024);
        while bulk.len() < 18 * 1024 * 1024 {
            bulk.push_str(&filler);
            bulk.push('\n');
        }
        log.output("stdout", at, &bulk).unwrap();
        log.output("stdout", at + 1, "thread 'x' panicked at the very end")
            .unwrap();
        let run_id = log.run_id().to_string();
        assert!(
            std::fs::metadata(log.path()).unwrap().len() > 16 * 1024 * 1024,
            "the fixture has to exceed the capture cap to mean anything"
        );

        let plain = grep(&root, "panicked at the very end").unwrap();
        assert_eq!(plain.matches.len(), 1, "{:?}", plain);

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.compressed, vec![((2026, 8, 14), run_id)]);

        let compressed = grep(&root, "panicked at the very end").unwrap();
        assert!(compressed.unreadable.is_empty(), "{:?}", compressed);
        assert_eq!(
            compressed.matches.len(),
            1,
            "the needle was lost once the partition was compressed: {:?}",
            compressed
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    /// Records are `serde_json`, so a printed line holding a quote is stored
    /// escaped. Matching only the raw record answered "no matches" for
    /// `expected \"foo\"`, which is what a Rust test failure actually prints.
    #[test]
    fn ci_grep_finds_a_pattern_the_record_stores_escaped() {
        let state = scratch("escaped");
        let db = db_at(&state, 0, 30, false);
        let root = log_root(db.config());
        write_run(
            &root,
            "quoting",
            AUG_23,
            "assertion failed: expected \"foo\", got \"bar\"",
        );

        let found = grep(&root, "expected \"foo\"").unwrap();
        assert_eq!(found.matches.len(), 1, "{:?}", found);
        assert_eq!(
            found.matches[0].line,
            "assertion failed: expected \"foo\", got \"bar\""
        );

        // The raw record still matches too, so nothing a plain `grep -r` finds
        // has been given up, and a record matched both ways is reported once.
        let escaped = grep(&root, "expected \\\"foo\\\"").unwrap();
        assert_eq!(escaped.matches.len(), 1, "{:?}", escaped);
        let both = grep(&root, "assertion failed").unwrap();
        assert_eq!(both.matches.len(), 1, "{:?}", both);

        let _ = std::fs::remove_dir_all(&state);
    }

    /// One unreadable archive used to end the whole walk, and compressed
    /// partitions are the oldest ones — so the bad file was reached before
    /// every hit a plain `grep -r` would still have found.
    #[test]
    fn one_unreadable_archive_does_not_hide_the_matches_around_it() {
        let state = scratch("bad-gz");
        let db = db_at(&state, 0, 3, true);
        let root = log_root(db.config());

        write_run(&root, "old", AUG_23 - 9 * SECONDS_PER_DAY, "panicked here");
        write_run(&root, "new", AUG_23 - SECONDS_PER_DAY, "panicked here");
        write_run(&root, "newer", AUG_23, "panicked here");
        prune(&root, &db, AUG_23, false).unwrap();

        // Truncate the one archive, the way a half-written file or a bad
        // volume would leave it.
        let day = root.join("2026").join("08").join("14");
        let archive = std::fs::read_dir(&day)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(archive.extension().unwrap(), "gz");
        std::fs::write(&archive, [0x1f, 0x8b, 0x08, 0x00]).unwrap();

        let found = grep(&root, "panicked here").unwrap();
        assert_eq!(
            found.matches.len(),
            2,
            "a bad archive swallowed the readable partitions: {:?}",
            found
        );
        assert_eq!(found.unreadable.len(), 1, "{:?}", found);
        assert!(
            found.unreadable[0].contains(&archive.display().to_string()),
            "{:?}",
            found.unreadable
        );

        let _ = std::fs::remove_dir_all(&state);
    }

    /// A pass that stops part-way has usually already deleted something, and
    /// the partitions are walked oldest first — so the record of what went is
    /// exactly the half that cannot be undone.
    #[test]
    fn a_pass_that_stops_part_way_still_reports_what_it_removed() {
        if !permissions_are_enforced() {
            return;
        }
        let state = scratch("stopped");
        let db = db_at(&state, 3, 3, false);
        let root = log_root(db.config());

        // Two months, so the second day can be made unremovable without
        // protecting the first.
        write_run(&root, "gone", AUG_23 - 24 * SECONDS_PER_DAY, "july");
        write_run(&root, "stuck", AUG_23 - 22 * SECONDS_PER_DAY, "august");
        let july = root.join("2026").join("07").join("30");
        let august = root.join("2026").join("08");
        assert!(july.is_dir() && august.join("01").is_dir());

        let mut mode = std::fs::metadata(&august).unwrap().permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(&august, mode).unwrap();

        let failure = prune(&root, &db, AUG_23, false).unwrap_err();
        let mut mode = std::fs::metadata(&august).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        mode.set_readonly(false);
        std::fs::set_permissions(&august, mode).unwrap();

        assert!(!july.exists(), "the first partition should have gone");
        assert_eq!(
            failure.report.removed,
            vec![(2026, 7, 30)],
            "the error threw away the record of what was already deleted"
        );
        assert!(failure
            .lines()
            .iter()
            .any(|l| l.contains("removed 2026-07-30")));
        assert!(failure.lines().iter().any(|l| l.contains("stopped:")));

        let _ = std::fs::remove_dir_all(&state);
    }

    /// A symlink is never something this writer produced, and following one
    /// takes the walk outside the root: `remove_dir_all` unlinks the link and
    /// leaves the target, so a prune would report a day removed while its logs
    /// all survived, and `gzip` resolves the link and rewrites files on the
    /// other side of it.
    #[test]
    fn a_symlinked_day_is_not_walked_as_a_partition() {
        let state = scratch("symlink");
        let db = db_at(&state, 3, 3, true);
        let root = log_root(db.config());
        write_run(&root, "real", AUG_23 - 9 * SECONDS_PER_DAY, "mine");

        // Somewhere else entirely, linked in as though it were a partition.
        let elsewhere = state.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("20260813T000000Z-theirs.jsonl"), "{}\n").unwrap();
        let linked = root.join("2026").join("08").join("13");
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();

        let walked: Vec<Day> = partitions(&root)
            .unwrap()
            .into_iter()
            .map(|p| p.day)
            .collect();
        assert_eq!(walked, vec![(2026, 8, 14)], "the symlink was walked");

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 14)]);
        assert!(
            elsewhere.join("20260813T000000Z-theirs.jsonl").is_file(),
            "the link's target was touched"
        );
        assert!(linked.exists(), "the link itself was removed");

        // A symlinked *file* inside a real partition is foreign, so the day is
        // kept whole rather than compressed or deleted through the link.
        let state2 = scratch("symlink-file");
        let db2 = db_at(&state2, 3, 3, true);
        let root2 = log_root(db2.config());
        write_run(&root2, "real", AUG_23 - 9 * SECONDS_PER_DAY, "mine");
        let day = root2.join("2026").join("08").join("14");
        let target = state2.join("outside.jsonl");
        std::fs::write(&target, "{}\n").unwrap();
        std::os::unix::fs::symlink(&target, day.join("20260814T000000Z-linked.jsonl")).unwrap();
        let report = prune(&root2, &db2, AUG_23, false).unwrap();
        assert!(report.removed.is_empty(), "{:?}", report);
        assert_eq!(
            report.foreign,
            vec![(
                (2026, 8, 14),
                vec!["20260814T000000Z-linked.jsonl".to_string()]
            )]
        );
        assert!(target.is_file());

        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&state2);
    }

    /// Two passes race — two `forgectl ci prune`, or one of them against the pass
    /// a `run_ci` in another process applies for itself — and the loser must
    /// treat "already gone" as done rather than aborting the rest of its walk
    /// over a directory the winner took.
    #[test]
    fn a_partition_another_pass_already_took_reads_as_gone_rather_than_broken() {
        let state = scratch("raced");
        let missing = state.join("2026").join("08").join("14");
        assert_eq!(
            partition_contents(&missing).unwrap(),
            (Vec::new(), Vec::new())
        );
        assert!(remove_partition(&missing).is_ok());

        let _ = std::fs::remove_dir_all(&state);
    }

    /// `day_start` shifts by 400-year eras, so an absurd year in a directory
    /// name overflowed the era multiplication: a panic in a debug build, and in
    /// release a wrap to a timestamp near zero, which reads as "older than
    /// every horizon" to the code deciding what to delete. A negative year
    /// clamps to the same place.
    #[test]
    fn a_year_no_partition_could_carry_is_not_a_partition() {
        let state = scratch("bad-year");
        let db = db_at(&state, 1, 1, false);
        let root = log_root(db.config());
        write_run(&root, "x", AUG_23 - 9 * SECONDS_PER_DAY, "mine");
        for year in ["9223372036854775807", "-5", "0001", "10000"] {
            std::fs::create_dir_all(root.join(year).join("01").join("01")).unwrap();
        }

        let walked: Vec<Day> = partitions(&root)
            .unwrap()
            .into_iter()
            .map(|p| p.day)
            .collect();
        assert_eq!(walked, vec![(2026, 8, 14)], "an unreal year was walked");

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(report.removed, vec![(2026, 8, 14)]);
        for year in ["9223372036854775807", "-5", "0001", "10000"] {
            assert!(
                root.join(year).join("01").join("01").is_dir(),
                "{} was treated as a partition",
                year
            );
        }

        let _ = std::fs::remove_dir_all(&state);
    }

    /// Compression is reversible and deletion is not, so a day a live verdict
    /// holds open — the day that will sit on disk longest, potentially for as
    /// long as the feature stays unarchived — is compressed like any other
    /// rather than left uncompressed forever.
    #[test]
    fn a_protected_day_is_compressed_even_though_it_is_never_deleted() {
        let state = scratch("protected-compress");
        let mut db = db_at(&state, 7, 3, true);
        let root = log_root(db.config());
        let held_run = write_run(&root, "held", AUG_23 - 9 * SECONDS_PER_DAY, "the failure");

        let mut held = feature("held");
        held.ci_run_id = Some(held_run.clone());
        db.add_feature(held);

        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert_eq!(
            report.protected,
            vec![((2026, 8, 14), vec!["held".to_string()])]
        );
        assert_eq!(report.compressed, vec![((2026, 8, 14), held_run.clone())]);
        let day = root.join("2026").join("08").join("14");
        assert!(day.join(format!("{}.jsonl.gz", held_run)).is_file());
        assert!(!day.join(format!("{}.jsonl", held_run)).exists());
        // And it is still searchable, which is the point of compressing rather
        // than deleting it.
        let found = grep(&root, "the failure").unwrap();
        assert_eq!(found.matches.len(), 1, "{:?}", found);

        let _ = std::fs::remove_dir_all(&state);
    }

    /// Deletion gets a full day of margin by accident, because `retention_days:
    /// 0` means keep forever and the smallest live window is one day.
    /// Compression had no such floor — `grep_horizon_days` may legitimately be
    /// `0` — so a run that started at 23:59 and was still going a minute later
    /// could have its open log replaced by a `.gz` underneath it.
    #[test]
    fn compression_never_touches_a_day_a_run_could_still_be_writing_into() {
        let state = scratch("in-flight");
        let db = db_at(&state, 0, 0, true);
        let root = log_root(db.config());

        // 2026-08-23T23:59:30Z, still running at 00:00:05 the next day.
        let started_at = 1_787_529_570;
        let log = RunLog::open(&root, "inflight", started_at).unwrap();
        log.event("run_start", started_at, serde_json::json!({}))
            .unwrap();

        let report = prune(&root, &db, started_at + 35, false).unwrap();
        assert!(
            report.compressed.is_empty(),
            "a run still writing had its log compressed out from under it: {:?}",
            report
        );
        assert!(log.path().is_file());

        // The rest of the run still lands, and the whole of it is searchable.
        log.output("stdout", started_at + 40, "the line that mattered")
            .unwrap();
        let found = grep(&root, "the line that mattered").unwrap();
        assert_eq!(found.matches.len(), 1, "{:?}", found);

        let _ = std::fs::remove_dir_all(&state);
    }

    /// The belt to that brace: if a log does go away underneath a run, the
    /// remaining events are written rather than lost, and the next pass
    /// declines to gzip the remainder over the archive holding its first half.
    #[test]
    fn a_run_whose_log_was_archived_underneath_it_keeps_writing_and_is_not_overwritten() {
        let state = scratch("half-archived");
        let db = db_at(&state, 0, 0, true);
        let root = log_root(db.config());

        let at = AUG_23 - 9 * SECONDS_PER_DAY;
        let log = RunLog::open(&root, "split", at).unwrap();
        log.output("stdout", at, "the first half").unwrap();
        compress_file(log.path()).unwrap();
        assert!(!log.path().exists());

        log.output("stdout", at + 1, "the second half").unwrap();
        assert!(log.path().is_file(), "the rest of the run was dropped");

        // Both halves answer a search, and a second pass leaves the archive
        // alone instead of gzipping the remainder over the top of it.
        let found = grep(&root, "half").unwrap();
        assert_eq!(found.matches.len(), 2, "{:?}", found);
        let report = prune(&root, &db, AUG_23, false).unwrap();
        assert!(report.compressed.is_empty(), "{:?}", report);
        assert_eq!(
            report.foreign,
            vec![((2026, 8, 14), vec![format!("{}.jsonl.gz", log.run_id())])]
        );
        let found = grep(&root, "half").unwrap();
        assert_eq!(found.matches.len(), 2, "{:?}", found);

        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_path_component_cannot_climb_out_of_its_partition() {
        // A separator becomes a dash, so what came in as a path comes out as
        // one flat name inside the partition.
        assert_eq!(path_safe("../../etc", "run"), "..-..-etc");
        assert_eq!(path_safe("/etc/passwd", "run"), "-etc-passwd");
        // Dots survive, because ids legitimately carry them — but a name that
        // is nothing but dots names a directory above this one.
        assert_eq!(path_safe("..", "run"), "run");
        assert_eq!(path_safe(".", "run"), "run");
        assert_eq!(path_safe("", "run"), "run");
        assert_eq!(path_safe("plan-archive.v2_1", "run"), "plan-archive.v2_1");
    }
}
