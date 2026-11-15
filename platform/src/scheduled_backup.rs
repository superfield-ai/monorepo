//! The scheduled backup of the data volume (`platform/docs/operator-runbook.md`, "Backup", step 3).
//!
//! The Platform API server runs one sweep on an interval. Each tick takes one signed backup
//! ([`crate::backup::backup`]) into `<PLATFORM_BACKUP_DIR>/backup-<epoch ms>`, keeps the newest
//! `PLATFORM_BACKUP_KEEP`, and records the run, taken or failed, in two places: one line in
//! `<PLATFORM_BACKUP_DIR>/backups.jsonl`, and one row in melt-data's audit log when the server has a database.
//! The sweep is off unless `PLATFORM_BACKUP_INTERVAL_SECS` is set. A backup is built in a `.tmp-` directory and
//! renamed only when it has a manifest, so a half-written backup is never listed and never counts for retention.
//! A failed run changes nothing that was already kept and never stops the server (`docs/engineering-strategy.md`,
//! "A failed backup never interrupts work").
//!
//! Each backup restores with the documented `superfield-platform restore <dir>`. This sweep covers the data volume
//! only. The database backup (`melt.db_backup`) is scheduled by `crate::db_backup_sweep`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::AuditLog;
use p256::ecdsa::SigningKey;
use serde_json::json;

pub const INTERVAL_ENV: &str = "PLATFORM_BACKUP_INTERVAL_SECS";
pub const DIR_ENV: &str = "PLATFORM_BACKUP_DIR";
pub const KEEP_ENV: &str = "PLATFORM_BACKUP_KEEP";
/// The `resource_type` of every row the sweep writes. The `resource_id` is the backup's label.
pub const RESOURCE_TYPE: &str = "platform_backup";
pub const ACTION: &str = "backup.scheduled";
/// The action of a run that failed. Both are `allowed` rows: the system did the act, and the detail says how it ended.
pub const ACTION_FAILED: &str = "backup.scheduled.failed";
/// The action of a run whose backup was taken but whose off-host copy failed (`PLATFORM_BACKUP_OFFHOST`).
pub const ACTION_OFFHOST_FAILED: &str = "backup.offhost.failed";
const ACTOR: &str = "system:scheduled-backup";
const PREFIX: &str = "backup-";
const TMP: &str = ".tmp-";
pub const LOG: &str = "backups.jsonl";

/// What the operator configured. `None` from [`Config::from_env`] means the sweep is off.
pub struct Config {
    pub interval: Duration,
    pub dir: PathBuf,
    pub keep: usize,
    key: SigningKey,
    /// Where each new backup is copied and verified (`crate::offhost_copy`). `None`: no off-host copy.
    pub offhost: Option<Box<dyn crate::offhost_copy::Destination>>,
}

impl Config {
    /// Read and check every setting whole, so a bad one stops the server at startup. Unset interval: off.
    pub fn from_env() -> Result<Option<Config>, String> {
        let Some(raw) = std::env::var_os(INTERVAL_ENV) else {
            return Ok(None);
        };
        let interval = match raw.to_string_lossy().parse::<u64>() {
            Ok(n) if (1..=31_536_000).contains(&n) => Duration::from_secs(n),
            _ => {
                return Err(format!(
                    "{INTERVAL_ENV} must be a whole number of seconds from 1 to 31536000"
                ))
            }
        };
        let dir = std::env::var_os(DIR_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| format!("{DIR_ENV} is required when {INTERVAL_ENV} is set"))?;
        let keep = match std::env::var(KEEP_ENV) {
            Err(_) => 7,
            Ok(v) => match v.parse::<usize>() {
                Ok(n) if (1..=1000).contains(&n) => n,
                _ => return Err(format!("{KEEP_ENV} must be a whole number from 1 to 1000")),
            },
        };
        let key_path = std::env::var_os(crate::backup::KEY_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                format!(
                    "{} is required when {INTERVAL_ENV} is set",
                    crate::backup::KEY_ENV
                )
            })?;
        let key = crate::release::read_signing_key(&key_path)?;
        fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let offhost = match std::env::var(crate::offhost_copy::DEST_ENV) {
            Err(_) => None,
            Ok(spec) => Some(
                crate::offhost_copy::open(&spec)
                    .map_err(|e| format!("{}: {e}", crate::offhost_copy::DEST_ENV))?,
            ),
        };
        Ok(Some(Config {
            interval,
            dir,
            keep,
            key,
            offhost,
        }))
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// One run of the sweep. Returns the label of the backup taken.
pub fn run_once(root: &Path, cfg: &Config, audit: Option<&AuditLog>) -> Result<String, String> {
    let at = now_ms();
    let label = format!("{PREFIX}{at:013}");
    let mut result = take(root, cfg, &label);
    // The reconcile: after the take, every complete local backup that has no complete copy is copied, newest
    // first, at most MAX_COPIES_PER_RUN per run. A copy that failed in an earlier run is therefore retried. A failed
    // copy leaves the backup kept, is recorded in the line and the audit row, and makes the run return an error
    // that names every uncopied label, so the server logs it as a failed run.
    let mut offhost = None;
    let mut retried = Vec::new();
    let mut copy_failed = false;
    if let Some(dest) = cfg.offhost.as_deref() {
        let rec = reconcile(&cfg.dir, dest);
        let mut uncopied = Vec::new();
        for (l, copied) in &rec.attempts {
            let entry = match copied {
                Ok(_) => json!({ "label": l, "outcome": "verified" }),
                Err(e) => {
                    uncopied.push(l.clone());
                    json!({ "label": l, "outcome": "failed", "error": e })
                }
            };
            if *l == label && result.is_ok() {
                offhost = Some(entry);
            } else {
                retried.push(entry);
            }
        }
        uncopied.extend(rec.pending.iter().cloned());
        if rec.attempts.iter().any(|(_, c)| c.is_err()) {
            let first = rec
                .attempts
                .iter()
                .find_map(|(_, c)| c.as_ref().err())
                .cloned()
                .unwrap_or_default();
            let err = format!(
                "backups not copied off-host: {}: {first}",
                uncopied.join(", ")
            );
            // A failed take with a failed copy stays a failed take.
            if result.is_ok() {
                copy_failed = true;
                result = Err(err);
            } else {
                eprintln!("scheduled backup: {err}");
            }
        }
    }
    let (outcome, detail) = match &result {
        Ok((summary, removed)) => (
            "taken",
            json!({ "outcome": "taken", "label": label, "at_ms": at as u64, "summary": summary, "removed": removed, "offhost": offhost, "offhost_retried": retried }),
        ),
        Err(e) if copy_failed => (
            "offhost_failed",
            json!({ "outcome": "taken", "label": label, "at_ms": at as u64, "offhost": offhost, "offhost_retried": retried, "error": e }),
        ),
        Err(e) => (
            "failed",
            json!({ "outcome": "failed", "label": label, "at_ms": at as u64, "offhost_retried": retried, "error": e }),
        ),
    };
    if let Err(e) = append_line(&cfg.dir, &detail) {
        eprintln!("scheduled backup: {e}");
    }
    if let Some(log) = audit {
        let entry = AuditEntry {
            action: match outcome {
                "taken" => ACTION,
                "offhost_failed" => ACTION_OFFHOST_FAILED,
                _ => ACTION_FAILED,
            }
            .to_string(),
            actor_kind: ActorKind::System,
            actor_id: ACTOR.to_string(),
            resource_type: RESOURCE_TYPE.to_string(),
            resource_id: label.clone(),
            result: AuditResult::Allowed,
            justification: None,
            on_behalf_of: None,
        };
        if let Err(e) = log.record_with_detail(&entry, Some(&detail)) {
            eprintln!("scheduled backup: the {outcome} run {label} was not audited: {e}");
        }
    }
    result.map(|_| label)
}

/// The most backups one run copies off-host, newest first. A destination that stays down costs this many tries per run.
pub const MAX_COPIES_PER_RUN: usize = 5;

struct Reconciled {
    /// Each label tried, newest first, with the outcome of its copy.
    attempts: Vec<(String, Result<String, String>)>,
    /// Uncopied labels past the bound, not tried in this run.
    pending: Vec<String>,
}

/// Copy every complete local backup that has no complete copy at the destination. A label with a complete copy is
/// skipped and never overwritten. A backup that vanished (removed by retention) before its turn is not an error.
fn reconcile(dir: &Path, dest: &dyn crate::offhost_copy::Destination) -> Reconciled {
    let mut todo: Vec<String> = complete_labels(dir)
        .into_iter()
        .filter(|l| !crate::offhost_copy::has_complete_copy(dest, l))
        .collect();
    let pending = todo.split_off(todo.len().min(MAX_COPIES_PER_RUN));
    let mut attempts = Vec::new();
    for l in todo {
        if !dir.join(&l).join(crate::backup::MANIFEST).is_file() {
            continue;
        }
        let copied = crate::offhost_copy::copy(&dir.join(&l), dest);
        attempts.push((l, copied));
    }
    Reconciled { attempts, pending }
}

fn append_line(dir: &Path, line: &serde_json::Value) -> Result<(), String> {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(LOG))
        .map_err(|e| format!("open {LOG}: {e}"))?;
    writeln!(f, "{line}").map_err(|e| format!("write {LOG}: {e}"))
}

/// Build in a `.tmp-` directory, rename on success, then apply the retention. A failure removes the partial
/// directory and skips the retention, so the backups already kept stay.
fn take(root: &Path, cfg: &Config, label: &str) -> Result<(String, Vec<String>), String> {
    let tmp = cfg.dir.join(format!("{TMP}{label}"));
    let _ = fs::remove_dir_all(&tmp);
    let manifest = match crate::backup::backup(root, &tmp, &cfg.key) {
        Ok(m) => m,
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }
    };
    fs::rename(&tmp, cfg.dir.join(label)).map_err(|e| {
        let _ = fs::remove_dir_all(&tmp);
        format!("place {label}: {e}")
    })?;
    Ok((manifest.summary(), prune(&cfg.dir, cfg.keep)))
}

/// The complete backups in `dir`, newest first.
fn complete_labels(dir: &Path) -> Vec<String> {
    let mut kept: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            n.strip_prefix(PREFIX)
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                && dir.join(n).join(crate::backup::MANIFEST).is_file()
        })
        .collect();
    kept.sort();
    kept.reverse();
    kept
}

/// Remove every complete backup past the newest `keep`. A directory with no manifest, and anything that is not
/// named `backup-<digits>`, is never counted or removed.
fn prune(dir: &Path, keep: usize) -> Vec<String> {
    let kept = complete_labels(dir);
    let mut removed = Vec::new();
    for old in kept.into_iter().skip(keep) {
        if fs::remove_dir_all(dir.join(&old)).is_ok() {
            removed.push(old);
        }
    }
    removed
}

/// Run the sweep for as long as the server lives. The first run is one interval after start.
pub fn spawn(root: PathBuf, cfg: Config, audit: Option<Arc<AuditLog>>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(cfg.interval);
        if let Err(e) = run_once(&root, &cfg, audit.as_deref()) {
            eprintln!("scheduled backup failed: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::offhost_copy::fixture::Remote;

    fn cfg(dir: PathBuf, offhost: Option<Box<dyn crate::offhost_copy::Destination>>) -> Config {
        Config {
            interval: Duration::from_secs(1),
            dir,
            keep: 7,
            key: melt_auth::token::generate_signing_key().unwrap(),
            offhost,
        }
    }

    fn root_and_dir(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "platform-sweep-offhost-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let root = base.join("data");
        fs::create_dir_all(root.join("repos")).unwrap();
        let dir = base.join("backups");
        fs::create_dir_all(&dir).unwrap();
        (base, root, dir)
    }

    fn last_line(dir: &Path) -> serde_json::Value {
        let text = fs::read_to_string(dir.join(LOG)).unwrap();
        serde_json::from_str(text.lines().last().unwrap()).unwrap()
    }

    #[test]
    fn a_swept_backup_is_copied_off_host_and_verified() {
        let (base, root, dir) = root_and_dir("ok");
        let off = base.join("offsite");
        let c = cfg(
            dir.clone(),
            Some(Box::new(
                crate::offhost_copy::DirDestination::new(off.clone()).unwrap(),
            )),
        );
        let label = run_once(&root, &c, None).unwrap();
        assert_eq!(last_line(&dir)["offhost"]["outcome"], "verified");
        assert!(off.join(&label).join(crate::offhost_copy::RECORD).is_file());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn defeat_a_failed_off_host_copy_is_an_error_a_record_and_keeps_the_backup() {
        let (base, root, dir) = root_and_dir("fail");
        let c = cfg(
            dir.clone(),
            Some(Box::new(Remote {
                refuse: true,
                ..Remote::default()
            })),
        );
        let e = run_once(&root, &c, None).unwrap_err();
        assert!(e.contains("not copied off-host"), "{e}");
        let line = last_line(&dir);
        assert_eq!(line["offhost"]["outcome"], "failed");
        assert!(line["error"]
            .as_str()
            .unwrap()
            .contains("remote unreachable"));
        let label = line["label"].as_str().unwrap();
        assert!(dir.join(label).join(crate::backup::MANIFEST).is_file());
        fs::remove_dir_all(base).unwrap();
    }

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A fixture remote that can be taken down and brought back between runs, and counts the puts it was asked for.
    #[derive(Default)]
    struct Flaky {
        inner: Remote,
        down: AtomicBool,
        puts: AtomicUsize,
    }

    struct Shared(Arc<Flaky>);

    impl crate::offhost_copy::Destination for Shared {
        fn put(&self, key: &str, from: &Path) -> Result<(), String> {
            self.0.puts.fetch_add(1, Ordering::SeqCst);
            if self.0.down.load(Ordering::SeqCst) {
                return Err("remote unreachable".into());
            }
            self.0.inner.put(key, from)
        }
        fn get(&self, key: &str, to: &Path) -> Result<(), String> {
            self.0.inner.get(key, to)
        }
        fn delete(&self, key: &str) -> Result<(), String> {
            self.0.inner.delete(key)
        }
    }

    fn flaky(down: bool) -> Arc<Flaky> {
        let f = Arc::new(Flaky::default());
        f.down.store(down, Ordering::SeqCst);
        f
    }

    fn has(f: &Flaky, label: &str) -> bool {
        f.inner
            .objects
            .lock()
            .unwrap()
            .contains_key(&format!("{label}/{}", crate::offhost_copy::RECORD))
    }

    /// A complete local backup made by hand, so a test can hold many without running many backups.
    fn fake_backup(dir: &Path, n: u64) -> String {
        let label = format!("{PREFIX}{n:013}");
        fs::create_dir_all(dir.join(&label)).unwrap();
        fs::write(
            dir.join(&label).join(crate::backup::MANIFEST),
            format!("m{n}"),
        )
        .unwrap();
        fs::write(dir.join(&label).join("data.bin"), format!("d{n}")).unwrap();
        label
    }

    #[test]
    fn a_backup_whose_copy_failed_is_copied_and_verified_by_a_later_run() {
        let (base, root, dir) = root_and_dir("retry");
        let f = flaky(true);
        let c = cfg(dir.clone(), Some(Box::new(Shared(f.clone()))));
        let first = run_once(&root, &c, None).unwrap_err();
        assert!(first.contains("not copied off-host"), "{first}");
        let old = last_line(&dir)["label"].as_str().unwrap().to_string();
        assert!(!has(&f, &old));
        f.down.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(2));
        let new = run_once(&root, &c, None).unwrap();
        let line = last_line(&dir);
        assert_eq!(line["offhost"]["outcome"], "verified");
        let retried = line["offhost_retried"].as_array().unwrap();
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0]["label"], old.as_str());
        assert_eq!(retried[0]["outcome"], "verified");
        assert!(has(&f, &old) && has(&f, &new));
        // The older one verifies by fetch, not only by its record.
        let into = base.join("fetched");
        crate::offhost_copy::fetch(&Shared(f.clone()), &old, &into).unwrap();
        assert!(into.join(crate::backup::MANIFEST).is_file());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_label_with_a_complete_copy_is_skipped_and_never_overwritten() {
        let (base, root, dir) = root_and_dir("skip");
        let f = flaky(false);
        let old = fake_backup(&dir, 1);
        let c = cfg(dir.clone(), Some(Box::new(Shared(f.clone()))));
        run_once(&root, &c, None).unwrap();
        assert!(has(&f, &old));
        let puts = f.puts.load(Ordering::SeqCst);
        // Change the local file: an overwrite would show as different bytes at the destination.
        fs::write(dir.join(&old).join("data.bin"), "changed").unwrap();
        std::thread::sleep(Duration::from_millis(2));
        run_once(&root, &c, None).unwrap();
        let line = last_line(&dir);
        assert_eq!(line["offhost_retried"].as_array().unwrap().len(), 0);
        assert_eq!(
            f.inner.objects.lock().unwrap()[&format!("{old}/data.bin")],
            b"d1"
        );
        // Only the new backup's files were put: its two files and its record.
        assert!(f.puts.load(Ordering::SeqCst) > puts);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_dir_destination_skips_a_record_and_redoes_a_partial_copy() {
        let (base, root, dir) = root_and_dir("dirs");
        let off = base.join("offsite");
        let done = fake_backup(&dir, 1);
        let partial = fake_backup(&dir, 2);
        let d = crate::offhost_copy::DirDestination::new(off.clone()).unwrap();
        crate::offhost_copy::copy(&dir.join(&done), &d).unwrap();
        let record_before = fs::read(off.join(&done).join(crate::offhost_copy::RECORD)).unwrap();
        // A crash left one file and no record.
        fs::create_dir_all(off.join(&partial)).unwrap();
        fs::write(off.join(&partial).join("data.bin"), "torn").unwrap();
        let c = cfg(dir.clone(), Some(Box::new(d)));
        run_once(&root, &c, None).unwrap();
        let line = last_line(&dir);
        let labels: Vec<_> = line["offhost_retried"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["label"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(labels, vec![partial.clone()]);
        assert_eq!(
            fs::read(off.join(&done).join(crate::offhost_copy::RECORD)).unwrap(),
            record_before
        );
        assert_eq!(
            fs::read(off.join(&partial).join("data.bin")).unwrap(),
            b"d2"
        );
        assert!(off
            .join(&partial)
            .join(crate::offhost_copy::RECORD)
            .is_file());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_backup_removed_by_retention_before_it_was_copied_is_not_an_error() {
        let (base, root, dir) = root_and_dir("pruned");
        let f = flaky(true);
        let mut c = cfg(dir.clone(), Some(Box::new(Shared(f.clone()))));
        c.keep = 1;
        run_once(&root, &c, None).unwrap_err();
        let first = last_line(&dir)["label"].as_str().unwrap().to_string();
        std::thread::sleep(Duration::from_millis(2));
        run_once(&root, &c, None).unwrap_err();
        assert!(!dir.join(&first).exists(), "retention kept the first");
        f.down.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(2));
        let newest = run_once(&root, &c, None).unwrap();
        assert!(has(&f, &newest));
        assert!(!has(&f, &first));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_destination_that_stays_down_fails_each_run_naming_every_label_and_is_bounded() {
        let (base, root, dir) = root_and_dir("down");
        let f = flaky(true);
        let mut c = cfg(dir.clone(), Some(Box::new(Shared(f.clone()))));
        c.keep = 20;
        let mut labels: Vec<String> = (1..=7).map(|n| fake_backup(&dir, n)).collect();
        let e = run_once(&root, &c, None).unwrap_err();
        let taken = last_line(&dir)["label"].as_str().unwrap().to_string();
        labels.push(taken);
        for l in &labels {
            assert!(e.contains(l.as_str()), "{l} not named in {e}");
            assert!(dir.join(l).join(crate::backup::MANIFEST).is_file());
        }
        // Each try fails on its first put, so the puts counted are the tries: bounded.
        assert_eq!(f.puts.load(Ordering::SeqCst), MAX_COPIES_PER_RUN);
        assert_eq!(last_line(&dir)["offhost"]["outcome"], "failed");
        // A second run fails the same way and keeps everything.
        std::thread::sleep(Duration::from_millis(2));
        let e2 = run_once(&root, &c, None).unwrap_err();
        assert!(e2.contains(&labels[0]), "{e2}");
        fs::remove_dir_all(base).unwrap();
    }
}
