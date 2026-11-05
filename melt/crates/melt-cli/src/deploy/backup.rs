//! The scheduled database backup (docs/design/deploy.md, "Scheduled backup"). Feature melt-scheduled-db-backup-task.
//!
//! A `cron_schedules` row (`melt-queue`, `docs/design/scheduler.md` "Recurring schedules") whose job type is
//! [`BACKUP_JOB_TYPE`] fires one backup task per window. The worker that claims it runs [`BackupHandler`], which
//! takes a labeled snapshot with the code of the snapshot before a migration (`snapshot::take_kind`), restores the
//! dump into a scratch database and drops it again, and only then writes the record. The retention then removes the
//! `backup` snapshots older than the newest `keep_backups`. It never removes a snapshot of any other kind, so the
//! snapshot before a migration stays until an operator removes it.
//!
//! A failed backup is recorded in `<snapshots>/backups.jsonl` and fails its task as terminal, so the task goes
//! `dead` and the `task_queue_dead_total` alert counts it (TQ-C-003). It holds nothing another task or a deploy
//! waits for: the next window fires on its own, and the retention does not run, so the backups already kept stay.
//!
//! `melt deploy backup <spec.yaml>` runs one backup now, with the same code.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use melt_worker::{Handler, Outcome, Task};
use serde_json::{json, Value};

use super::snapshot::{self, Kind, NativeTools, Tools, KIND_BACKUP};
use super::{observe, open_runtime, Report, Spec};

/// The job type of the backup task. `melt-queue` names the same value as `schedules::DB_BACKUP_JOB_TYPE`, and a
/// test keeps the two equal.
// No worker process in this binary hosts the handler yet (deploy.md, "Scheduled backup"), so outside the tests the
// handler and its job type are unused.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const BACKUP_JOB_TYPE: &str = "melt.db_backup";
/// The log of every backup run, next to the labeled snapshots.
pub(crate) const BACKUP_LOG: &str = "backups.jsonl";

/// One backup that was taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Backup {
    pub label: String,
    /// The backups the retention removed, oldest first.
    pub removed: Vec<String>,
}

/// Defeat-run switches. `None` in every real caller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Defeat {
    /// Keep a dump that was never restored.
    pub skip_verify: bool,
    /// Let the retention count every labeled snapshot as a backup.
    pub ignore_kind: bool,
}

/// Take one backup, then apply the retention. The outcome is appended to `backups.jsonl` either way.
pub(crate) fn run(tools: &Tools, spec: &Spec) -> Result<Backup, String> {
    run_with(tools, spec, Defeat::default())
}

pub(crate) fn run_with(tools: &Tools, spec: &Spec, defeat: Defeat) -> Result<Backup, String> {
    let snap = spec
        .snapshot
        .as_ref()
        .ok_or("this spec has no snapshot section, so it names no database to back up")?;
    let result = snapshot::take_kind(
        tools,
        spec,
        Kind::Backup {
            verify: !defeat.skip_verify,
        },
    )
    .and_then(|label| {
        let removed = prune(spec, snap.keep_backups, defeat.ignore_kind)
            .map_err(|e| format!("backup {label} was taken, and the retention failed: {e}"))?;
        Ok(Backup { label, removed })
    });
    record(spec, &result);
    result
}

/// Remove the `backup` snapshots older than the newest `keep`, and return their labels, oldest first. A snapshot
/// whose record names another kind, or no kind (a record written before backups existed), is never counted or
/// removed. `ignore_kind` is the defeat run's switch.
pub(crate) fn prune(spec: &Spec, keep: u64, ignore_kind: bool) -> Result<Vec<String>, String> {
    let base = spec.snapshots_dir();
    let entries = match fs::read_dir(&base) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", base.display())),
    };
    let mut backups: Vec<(u64, String)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", base.display()))?;
        let label = entry.file_name().to_string_lossy().into_owned();
        if !snapshot::valid_label(&label) || !entry.path().is_dir() {
            continue;
        }
        // A directory without a record is a snapshot being taken, or not a snapshot: it is not touched.
        let Ok(text) = fs::read_to_string(entry.path().join("snapshot.json")) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if !ignore_kind && record["kind"] != json!(KIND_BACKUP) {
            continue;
        }
        backups.push((record["started_ms"].as_u64().unwrap_or(0), label));
    }
    // Newest first: by start time, then by label, which carries the time and a `-n` for a taken label.
    backups.sort_by(|a, b| b.cmp(a));
    let keep = usize::try_from(keep).unwrap_or(usize::MAX);
    let mut removed = Vec::new();
    for (_, label) in backups.into_iter().skip(keep).rev() {
        let dir = base.join(&label);
        fs::remove_dir_all(&dir).map_err(|e| format!("cannot remove {}: {e}", dir.display()))?;
        removed.push(label);
    }
    Ok(removed)
}

/// Append the outcome of one backup run to `backups.jsonl`. A log that cannot be written does not change the
/// outcome: the task's own result still records it.
fn record(spec: &Spec, result: &Result<Backup, String>) {
    let line = match result {
        Ok(b) => json!({
            "at_ms": now_ms(),
            "outcome": "taken",
            "label": b.label,
            "removed": b.removed,
        }),
        Err(e) => json!({
            "at_ms": now_ms(),
            "outcome": "failed",
            "error": e,
        }),
    };
    let base = spec.snapshots_dir();
    let _ = fs::create_dir_all(&base);
    if let Ok(mut f) = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(base.join(BACKUP_LOG))
    {
        let _ = f.write_all(format!("{line}\n").as_bytes());
        let _ = f.sync_all();
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The worker's handler for [`BACKUP_JOB_TYPE`] on the native provider: `tools` is the provider's tool runner. A
/// failed backup is a terminal failure, so the task goes `dead` and is alerted on, and the next window runs anew.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct BackupHandler<T> {
    spec: Spec,
    tools: T,
    defeat: Defeat,
}

impl<T: NativeTools + Send + Sync> BackupHandler<T> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(spec: Spec, tools: T) -> BackupHandler<T> {
        BackupHandler {
            spec,
            tools,
            defeat: Defeat::default(),
        }
    }
}

impl<T: NativeTools + Send + Sync> Handler for BackupHandler<T> {
    fn handle(&self, task: &Task) -> Outcome {
        if task.job_type != BACKUP_JOB_TYPE {
            return Outcome::Terminal(format!(
                "job type {} is not the backup task {BACKUP_JOB_TYPE}",
                task.job_type
            ));
        }
        match run_with(&Tools::Native(&self.tools), &self.spec, self.defeat) {
            Ok(b) => Outcome::Done(b.label.into_bytes()),
            Err(e) => Outcome::Terminal(e),
        }
    }
}

/// `melt deploy backup <spec.yaml>`: one backup now. Exit 0 when it was taken, 1 when it failed (recorded), and an
/// `Err` (exit 2) when it was refused before anything ran.
pub(super) fn cli(spec: &Spec) -> Result<Report, String> {
    if spec.snapshot.is_none() {
        return Err("this spec has no snapshot section, so it names no database to back up".into());
    }
    if spec.provider.is_some() {
        // The native tool runner lives in native_deploy.rs. The handler takes it, and the command line does not yet.
        return Err(
            "melt deploy backup runs on the legacy launcher. On the native provider the backup runs as the scheduled task".into(),
        );
    }
    let hold = open_runtime(spec, true)?;
    let rt = hold.rt();
    let db = &spec.snapshot.as_ref().expect("checked").service;
    if !observe(rt, db).is_some_and(|o| o.health == melt_runtime::Health::Healthy) {
        return Err(format!(
            "backup needs {db} running and healthy. Deploy the spec first"
        ));
    }
    Ok(report(run(&Tools::Legacy(rt), spec)))
}

fn report(result: Result<Backup, String>) -> Report {
    match result {
        Ok(b) => {
            let mut lines = vec![format!(
                "backup {}: taken, and restored into a scratch database that was dropped again",
                b.label
            )];
            lines.extend(
                b.removed
                    .iter()
                    .map(|l| format!("backup {l}: removed by the retention")),
            );
            Report { code: 0, lines }
        }
        Err(e) => Report {
            code: 1,
            lines: vec![format!("error: {e}")],
        },
    }
}

#[cfg(test)]
mod tests;
