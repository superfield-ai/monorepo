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
//! and it is why [`grep`] matches the raw record text, so that it and
//! `grep -r` never disagree about what a pattern hits.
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

/// The `<repo>` segment of the log root: the basename of the project root.
///
/// Readable on purpose, and deliberately not a hash of the path. This is the
/// one directory an operator navigates by hand — the whole feature exists so
/// they can run `grep -r` in it — and a hash would make it unnavigable to save
/// a collision that costs nothing. Two checkouts of same-named repositories on
/// one node do share a directory; nothing breaks, because a run id names the
/// feature it belongs to and each run has its own file, but the listing is
/// then the union of both.
fn repo_segment(config: &Config) -> String {
    let name = config
        .project_root
        .as_deref()
        .and_then(|root| root.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("repo");
    path_safe(name, "repo")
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
    let state = &config.state_dir.value;
    let base = if state.is_absolute() {
        state.clone()
    } else {
        match config.project_root.as_deref() {
            Some(root) => root.join(state),
            None => state.clone(),
        }
    };
    base.join(repo_segment(config)).join("logs").join("ci")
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
    fn append(&self, records: &[String]) -> Result<(), String> {
        let mut buffer = String::new();
        for record in records {
            buffer.push_str(record);
            buffer.push('\n');
        }
        let mut file = std::fs::OpenOptions::new()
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

/// Every `<YYYY>/<MM>/<DD>` partition under `root`, oldest first.
///
/// A component that is not a number, or names a month outside `1..=12` or a
/// day outside `1..=31`, is not a directory this writer produced, so it is
/// skipped rather than guessed at — the same answer `plan::archive_months`
/// gives for the month-resolution layout, and for the same reason: this list
/// is what a delete iterates over.
pub fn partitions(root: &Path) -> Result<Vec<Partition>, String> {
    let mut out = Vec::new();
    for year_name in subdirectories(root)? {
        let Ok(year) = year_name.parse::<i64>() else {
            continue;
        };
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
fn partition_contents(dir: &Path) -> Result<(Vec<LogFile>, Vec<String>), String> {
    let mut logs = Vec::new();
    let mut foreign = Vec::new();
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {}", dir.display(), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {}", dir.display(), e))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            foreign.push(entry.file_name().to_string_lossy().into_owned());
            continue;
        };
        if entry.path().is_dir() {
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

/// The sorted names of `dir`'s subdirectories, or nothing at all when `dir`
/// does not exist — a node that has never run CI has no log root, and that is
/// not an error for a prune or a search.
fn subdirectories(dir: &Path) -> Result<Vec<String>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {}", dir.display(), e)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read {}: {}", dir.display(), e))?;
        if !entry.path().is_dir() {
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

    /// The whole report, a line at a time, for `fctl ci prune`.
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
}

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
/// reported. A partition beyond the grep horizon is compressed instead, and
/// only when `compress_beyond_horizon` says so — a protected day is compressed
/// like any other, because compression is reversible and deletion is not.
pub fn prune(root: &Path, db: &Database, now: u64, dry_run: bool) -> Result<PruneReport, String> {
    // A relative root is a delete that depends on the directory the command
    // was run from. `log_root` already anchors the relative default to the
    // project root, so reaching here means there is no project either, and
    // there is no honest path to prune.
    if !root.is_absolute() {
        return Err(format!(
            "refusing to prune a relative log root ({}): set state_dir to an absolute path",
            root.display()
        ));
    }
    let config = db.config();
    let retention_days = config.log_retention_days.value;
    let horizon_days = config.log_grep_horizon_days.value;
    let compress = config.log_compress_beyond_horizon.value;
    let protected = protected_days(db)?;

    let mut report = PruneReport {
        root: root.to_path_buf(),
        dry_run,
        ..PruneReport::default()
    };
    for partition in partitions(root)? {
        report.scanned += 1;
        let (files, foreign) = partition_contents(&partition.dir)?;
        if !foreign.is_empty() {
            // Somebody else's file is in here. `remove_dir_all` would take it
            // with the logs, so the whole day is left alone and named.
            report.foreign.push((partition.day, foreign));
            continue;
        }
        let end = day_end(partition.day);

        if retention_days > 0 && beyond(end, retention_days, now) {
            if let Some(holders) = protected.get(&partition.day) {
                report.protected.push((partition.day, holders.clone()));
                continue;
            }
            if !dry_run {
                std::fs::remove_dir_all(&partition.dir)
                    .map_err(|e| format!("cannot remove {}: {}", partition.dir.display(), e))?;
            }
            report.removed.push(partition.day);
            continue;
        }

        if compress && beyond(end, horizon_days, now) {
            for file in files.iter().filter(|file| !file.compressed) {
                if !dry_run {
                    compress_file(&file.path)?;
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

/// One line of one run that matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub day: Day,
    pub run_id: String,
    pub kind: String,
    pub line: String,
    pub file: PathBuf,
}

/// Search every partition under `root` for `pattern`, oldest run first.
///
/// Plain and compressed partitions are walked in one pass and reported
/// identically, so an answer never depends on how old a file is — which is the
/// whole reason compression is allowed to exist at all.
///
/// The pattern is matched against the raw record, exactly as `grep -r` would
/// match it, and the decoded `line` is what gets reported. Matching the record
/// rather than the decoded line is deliberate: it means a search for a branch
/// name or a run id finds the `run_start` record that carries it, and it means
/// this command and `grep -r` never disagree about what a pattern hits. A
/// substring, not a regular expression — the value here is the run id, the
/// date and the compressed partitions, not out-matching grep, and an operator
/// who wants a regular expression has `grep -rE` over the same root.
pub fn grep(root: &Path, pattern: &str) -> Result<Vec<Match>, String> {
    let mut out = Vec::new();
    for partition in partitions(root)? {
        let (files, _) = partition_contents(&partition.dir)?;
        for file in files {
            let text = read_log(&file)?;
            for raw in text.lines() {
                if !raw.contains(pattern) {
                    continue;
                }
                let record: Option<serde_json::Value> = serde_json::from_str(raw).ok();
                let field = |name: &str| {
                    record
                        .as_ref()
                        .and_then(|value| value.get(name))
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                };
                out.push(Match {
                    day: partition.day,
                    run_id: file.run_id.clone(),
                    kind: field("kind").unwrap_or_else(|| "-".to_string()),
                    line: field("line").unwrap_or_else(|| raw.to_string()),
                    file: file.path.clone(),
                });
            }
        }
    }
    Ok(out)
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
    let path = file
        .path
        .to_str()
        .ok_or_else(|| format!("cannot read {}: the path is not UTF-8", file.path.display()))?;
    // Out of process, the way this codebase already reaches git and the CI
    // command itself, rather than linking a decompressor into a workspace that
    // has deliberately stayed at five direct dependencies. It also keeps the
    // decompressor honestly the exception path rather than something the
    // normal read goes through.
    let result = forge_git::run_in("gzip", &["-dc", path], None);
    if !result.exit_ok {
        // Never skipped. "An answer never depends on a file's age" means a
        // partition that cannot be read is an error, not an absence — silently
        // passing over it would report "no matches" for a flake that is in
        // there.
        return Err(format!(
            "cannot read {}: gzip -dc failed: {}",
            file.path.display(),
            result.stderr.trim()
        ));
    }
    Ok(result.stdout)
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

    /// A database whose configuration points its log root at `state`.
    fn db_at(state: &Path, retention: u32, horizon: u32, compress: bool) -> Database {
        let mut db = Database::new();
        db.set_config(forge_core::config::Config {
            state_dir: forge_core::config::Resolved {
                value: state.to_path_buf(),
                layer: forge_core::config::Layer::Global,
            },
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

        let why = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(why.contains("broken"), "{}", why);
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

        let hits = grep(&root, "panicked at plan/mod.rs:412").unwrap();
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
        let why = prune(&root, &db, AUG_23, false).unwrap_err();
        assert!(why.contains("relative log root"), "{}", why);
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
