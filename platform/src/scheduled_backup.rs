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
//! only. The database backup (`melt deploy backup`, `melt.db_backup`) is hosted by `melt deploy backup-worker`
//! and `WorkerApiServer::bind_with_schedule_sweep`, which Platform does not bind.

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
        Ok(Some(Config {
            interval,
            dir,
            keep,
            key,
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
    let result = take(root, cfg, &label);
    let (outcome, detail) = match &result {
        Ok((summary, removed)) => (
            "taken",
            json!({ "outcome": "taken", "label": label, "at_ms": at as u64, "summary": summary, "removed": removed }),
        ),
        Err(e) => (
            "failed",
            json!({ "outcome": "failed", "label": label, "at_ms": at as u64, "error": e }),
        ),
    };
    if let Err(e) = append_line(&cfg.dir, &detail) {
        eprintln!("scheduled backup: {e}");
    }
    if let Some(log) = audit {
        let entry = AuditEntry {
            action: if outcome == "taken" {
                ACTION
            } else {
                ACTION_FAILED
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

/// Remove every complete backup past the newest `keep`. A directory with no manifest, and anything that is not
/// named `backup-<digits>`, is never counted or removed.
fn prune(dir: &Path, keep: usize) -> Vec<String> {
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
