//! The Platform API server's hosting of Melt's schedule sweep for the database backup
//! (`platform/docs/operator-runbook.md`, "Backup", step 4; `melt/docs/design/deploy.md`, "Scheduled backup").
//!
//! When `PLATFORM_DB_BACKUP_SCHEDULE` is set, the API server does four things at startup:
//!
//! 1. It writes the `cron_schedules` row for job type `melt.db_backup` (`melt_queue::schedules::DB_BACKUP_JOB_TYPE`),
//!    once. A row that already names the same agent type, job type, schedule and operator is kept as it is.
//! 2. It binds melt-queue's worker API server (`WorkerApiServer`) on `PLATFORM_DB_BACKUP_API_ADDR` over mutual TLS,
//!    and enrolls the one backup worker's certificate fingerprint. `melt deploy backup-worker` connects to it.
//! 3. It runs the schedule sweep (`melt_queue::schedules::run_sweep_loop_with_clock`, the loop that
//!    `WorkerApiServer::bind_with_schedule_sweep` hosts) on the wall clock. Platform runs the loop itself, beside
//!    `WorkerApiServer::bind`, so that each window the sweep fires is audited. `bind_with_schedule_sweep` has no
//!    hook for that.
//! 4. It writes one audit row for every task the sweep fires (`resource_type` `db_backup_schedule`, action
//!    `db_backup.scheduled`, the window and the task id in the detail).
//!
//! With `PLATFORM_DB_SNAPSHOTS_DIR` and `PLATFORM_BACKUP_OFFHOST` set, a fifth thing runs beside the sweep: every
//! sweep interval it copies each complete `kind: backup` snapshot in that directory to the destination
//! ([`copy_snapshots`]).
//!
//! The backup itself runs in the worker process. Its outcome stays where Melt puts it: `backups.jsonl` next to the
//! labeled snapshots, and the task row (`completed`, or `dead` with the error). A bad setting stops the server at
//! startup. A failed tick is reported and retried, and never stops the server.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use crate::offhost_copy::{self, Destination};
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::AuditLog;
use melt_queue::api::{WorkerApiHandler, WorkerApiServer, WorkerBinding};
use melt_queue::schedules::{self, NewSchedule, DB_BACKUP_JOB_TYPE};
use melt_queue::Queue;
use melt_quic::{Identity, Trust};
use serde_json::json;

pub const SCHEDULE_ENV: &str = "PLATFORM_DB_BACKUP_SCHEDULE";
pub const ADDR_ENV: &str = "PLATFORM_DB_BACKUP_API_ADDR";
pub const CERT_ENV: &str = "PLATFORM_DB_BACKUP_API_CERT";
pub const KEY_ENV: &str = "PLATFORM_DB_BACKUP_API_KEY";
pub const CA_ENV: &str = "PLATFORM_DB_BACKUP_API_CA";
pub const WORKER_FINGERPRINT_ENV: &str = "PLATFORM_DB_BACKUP_WORKER_FINGERPRINT";
pub const OPERATOR_ENV: &str = "PLATFORM_DB_BACKUP_OPERATOR";
pub const AGENT_ENV: &str = "PLATFORM_DB_BACKUP_AGENT_TYPE";
pub const TENANT_ENV: &str = "PLATFORM_DB_BACKUP_TENANT";
pub const WORKER_ID_ENV: &str = "PLATFORM_DB_BACKUP_WORKER_ID";
pub const INCARNATION_ENV: &str = "PLATFORM_DB_BACKUP_INCARNATION";
pub const SWEEP_ENV: &str = "PLATFORM_DB_BACKUP_SWEEP_SECS";
/// The directory `melt deploy backup` writes its labeled snapshots to (`<label>/snapshot.json`, `backups.jsonl`).
pub const SNAPSHOTS_ENV: &str = "PLATFORM_DB_SNAPSHOTS_DIR";
/// The audit action of a database snapshot that was copied off-host and verified.
pub const ACTION_COPIED: &str = "backup.offhost.copied";
/// The `resource_type` of the audit rows of a snapshot copy. The `resource_id` is the snapshot's label.
pub const COPY_RESOURCE_TYPE: &str = "db_backup_snapshot";
const COPY_ACTOR: &str = "system:db-backup-offhost";

/// The `resource_type` of every row the sweep writes. The `resource_id` is the fired task's id.
pub const RESOURCE_TYPE: &str = "db_backup_schedule";
pub const ACTION: &str = "db_backup.scheduled";
const ACTOR: &str = "system:db-backup-schedule";

/// Every setting names its variable in a refusal.
fn required(name: &str) -> Result<String, String> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| format!("{name} is required when {SCHEDULE_ENV} is set"))
}

fn optional(name: &str, default: &str) -> Result<String, String> {
    match std::env::var(name) {
        Err(_) => Ok(default.to_string()),
        Ok(v) if !v.trim().is_empty() => Ok(v),
        Ok(_) => Err(format!("{name} must not be empty")),
    }
}

fn read_pem(name: &str) -> Result<Vec<u8>, String> {
    let path = required(name)?;
    std::fs::read(&path).map_err(|e| format!("{name}: read {path}: {e}"))
}

/// What the operator configured. `None` from [`Config::from_env`] means the sweep is off.
pub struct Config {
    pub schedule: String,
    pub addr: SocketAddr,
    pub operator: String,
    pub binding: WorkerBinding,
    pub worker_fingerprint: String,
    pub sweep: Duration,
    /// The off-host copy of the snapshots the schedule takes. `None`: `PLATFORM_DB_SNAPSHOTS_DIR` is unset.
    pub snapshots: Option<SnapshotCopy>,
    identity: Identity,
    trust: Trust,
}

impl Config {
    /// Read and check every setting whole, so a bad one stops the server at startup. Unset schedule: off.
    pub fn from_env() -> Result<Option<Config>, String> {
        let snapshots = SnapshotCopy::from_env()?;
        let Some(schedule) = std::env::var_os(SCHEDULE_ENV) else {
            if snapshots.is_some() {
                return Err(format!(
                    "{SNAPSHOTS_ENV} is set but {SCHEDULE_ENV} is not: the copy runs beside the schedule"
                ));
            }
            return Ok(None);
        };
        let schedule = schedule.to_string_lossy().trim().to_string();
        schedules::parse_spec(&schedule).map_err(|e| format!("{SCHEDULE_ENV}: {e}"))?;
        if crate::registry::options_from_env().is_none() {
            return Err(format!(
                "{SCHEDULE_ENV} needs the application database: set MELT_DB_*, because the schedule is a row in it"
            ));
        }
        let addr = required(ADDR_ENV)?
            .parse::<SocketAddr>()
            .map_err(|e| format!("{ADDR_ENV} must be an address such as 127.0.0.1:7443: {e}"))?;
        let operator = required(OPERATOR_ENV)?;
        let fingerprint = required(WORKER_FINGERPRINT_ENV)?.to_ascii_lowercase();
        if fingerprint.len() != 64 || !fingerprint.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!(
                "{WORKER_FINGERPRINT_ENV} must be the SHA-256 of the worker's leaf certificate, 64 hex digits"
            ));
        }
        let sweep = match std::env::var(SWEEP_ENV) {
            Err(_) => Duration::from_secs(30),
            Ok(v) => match v.parse::<u64>() {
                Ok(n) if (1..=3600).contains(&n) => Duration::from_secs(n),
                _ => return Err(format!("{SWEEP_ENV} must be a whole number from 1 to 3600")),
            },
        };
        let identity = Identity::from_pem(&read_pem(CERT_ENV)?, &read_pem(KEY_ENV)?)
            .map_err(|e| format!("{CERT_ENV} or {KEY_ENV}: {e}"))?;
        let trust = Trust::from_ca_pem(&read_pem(CA_ENV)?).map_err(|e| format!("{CA_ENV}: {e}"))?;
        let binding = WorkerBinding {
            tenant: optional(TENANT_ENV, "platform")?,
            agent_type: optional(AGENT_ENV, "melt_ops")?,
            worker_id: optional(WORKER_ID_ENV, "backup-1")?,
            incarnation: optional(INCARNATION_ENV, "inc-1")?,
        };
        Ok(Some(Config {
            schedule,
            addr,
            operator,
            binding,
            worker_fingerprint: fingerprint,
            sweep,
            snapshots,
            identity,
            trust,
        }))
    }
}

/// The snapshot directory and the destination its backups are copied to.
pub struct SnapshotCopy {
    pub dir: PathBuf,
    pub dest: Box<dyn Destination>,
}

impl SnapshotCopy {
    /// `Ok(None)` when `PLATFORM_DB_SNAPSHOTS_DIR` is unset. A directory that does not exist, or a missing or bad
    /// `PLATFORM_BACKUP_OFFHOST`, is an error that names the variable.
    pub fn from_env() -> Result<Option<SnapshotCopy>, String> {
        let Some(raw) = std::env::var_os(SNAPSHOTS_ENV) else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Err(format!("{SNAPSHOTS_ENV} must not be empty"));
        }
        let dir = PathBuf::from(raw);
        if !dir.is_dir() {
            return Err(format!(
                "{SNAPSHOTS_ENV}: {} is not an existing directory",
                dir.display()
            ));
        }
        let spec = std::env::var(offhost_copy::DEST_ENV).map_err(|_| {
            format!(
                "{SNAPSHOTS_ENV} needs a destination: set {} (dir:<path>)",
                offhost_copy::DEST_ENV
            )
        })?;
        let dest =
            offhost_copy::open(&spec).map_err(|e| format!("{}: {e}", offhost_copy::DEST_ENV))?;
        Ok(Some(SnapshotCopy { dir, dest }))
    }
}

/// The labels of the complete `kind: backup` snapshots in `dir`, newest first (the label carries a UTC stamp, and
/// a `-n` suffix for a second one in a second).
///
/// A directory counts when it is a real directory (not a link), its name is a label `melt` could have written,
/// and `snapshot.json` (written last by `melt deploy backup`) parses with `"kind": "backup"`. A pre-migration
/// snapshot, a record with no kind, a directory with no record (a snapshot being taken, or not a snapshot), and
/// a name of the form `backup-<digits>` are never listed. The last rule is the label rule that keeps database
/// copies apart from data volume copies at the destination: volume backups are labeled `backup-<epoch ms>`
/// (`crate::scheduled_backup`), snapshots `<release>-backup-<UTC time>`, and both are stored under their own name.
pub fn backup_snapshot_labels(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with('.')
                && l.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && !l
                    .strip_prefix("backup-")
                    .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter(|l| {
            std::fs::read_to_string(dir.join(l).join("snapshot.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .is_some_and(|r| r["kind"] == "backup")
        })
        .collect();
    out.sort();
    out.reverse();
    out
}

/// What one pass over the snapshot directory did.
#[derive(Debug, Default)]
pub struct CopyPass {
    /// Each label tried, newest first, with the outcome of its copy.
    pub attempts: Vec<(String, Result<(), String>)>,
    /// Uncopied labels past the bound, left for the next pass.
    pub pending: Vec<String>,
}

/// Copy every complete backup snapshot in `dir` that has no complete copy at `dest`, newest first, at most
/// [`crate::scheduled_backup::MAX_COPIES_PER_RUN`] per pass. A label with a complete copy is skipped and never
/// overwritten. A snapshot that the backup retention removed before its turn is not an error. The local snapshot
/// is never touched, whatever the outcome.
pub fn copy_snapshots(dir: &Path, dest: &dyn Destination) -> CopyPass {
    let mut todo: Vec<String> = backup_snapshot_labels(dir)
        .into_iter()
        .filter(|l| !offhost_copy::has_complete_copy(dest, l))
        .collect();
    let pending = todo.split_off(todo.len().min(crate::scheduled_backup::MAX_COPIES_PER_RUN));
    let mut attempts = Vec::new();
    for l in todo {
        let copied = offhost_copy::copy(&dir.join(&l), dest).map(|_| ());
        if copied.is_err() && !dir.join(&l).join("snapshot.json").is_file() {
            continue;
        }
        attempts.push((l, copied));
    }
    CopyPass { attempts, pending }
}

/// Record one pass: a line in `<snapshots>/backups.jsonl` and an audit row per attempt. A verified copy is
/// `backup.offhost.copied`, a failed one `backup.offhost.failed` (the label is the `resource_id`, the error is in
/// the detail). `last_failed` holds the failures already recorded: a destination that stays down is recorded once
/// per distinct failure, not every interval, and the next pass still retries it.
pub fn record_pass(
    dir: &Path,
    pass: &CopyPass,
    audit: Option<&AuditLog>,
    last_failed: &mut Vec<(String, String)>,
) {
    let mut failed_now = Vec::new();
    for (label, outcome) in &pass.attempts {
        let (action, detail) = match outcome {
            Ok(()) => (
                ACTION_COPIED,
                json!({ "outcome": "offhost_verified", "label": label }),
            ),
            Err(e) => {
                failed_now.push((label.clone(), e.clone()));
                if last_failed.contains(&(label.clone(), e.clone())) {
                    continue;
                }
                (
                    crate::scheduled_backup::ACTION_OFFHOST_FAILED,
                    json!({ "outcome": "offhost_failed", "label": label, "error": e,
                            "uncopied": pass.pending }),
                )
            }
        };
        let mut line = detail.clone();
        line["at_ms"] = json!(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64));
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("backups.jsonl"))
        {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
        if let Some(log) = audit {
            let entry = AuditEntry {
                action: action.to_string(),
                actor_kind: ActorKind::System,
                actor_id: COPY_ACTOR.to_string(),
                resource_type: COPY_RESOURCE_TYPE.to_string(),
                resource_id: label.clone(),
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            };
            if let Err(e) = log.record_with_detail(&entry, Some(&detail)) {
                eprintln!("db backup copy: the {action} row for {label} was not audited: {e}");
            }
        }
    }
    *last_failed = failed_now;
}

/// Run the copy pass every `every`, for as long as the server lives.
fn spawn_copier(copy: SnapshotCopy, every: Duration, audit: Option<Arc<AuditLog>>) {
    std::thread::spawn(move || {
        let mut last_failed = Vec::new();
        loop {
            let pass = copy_snapshots(&copy.dir, copy.dest.as_ref());
            if let Some((l, Err(e))) = pass.attempts.iter().find(|(_, r)| r.is_err()) {
                eprintln!("db backup copy: snapshot {l} not copied off-host: {e}");
            }
            record_pass(&copy.dir, &pass, audit.as_deref(), &mut last_failed);
            std::thread::sleep(every);
        }
    });
}

/// Write the `melt.db_backup` schedule row unless the same one is already there. Returns its id.
pub fn ensure_schedule(
    queue: &Queue,
    pool: &melt_pg::Pool,
    cfg: &Config,
) -> Result<String, String> {
    let mut c = pool
        .get(Duration::from_secs(5))
        .map_err(|e| format!("db backup schedule: {e}"))?;
    let rows = c
        .query(
            "select id::text from cron_schedules where job_type = $1 and agent_type = $2 and cron_expr = $3
             and created_by = $4 and timezone = 'UTC' and enabled order by created_at limit 1",
            &[
                Some(DB_BACKUP_JOB_TYPE),
                Some(cfg.binding.agent_type.as_str()),
                Some(cfg.schedule.as_str()),
                Some(cfg.operator.as_str()),
            ],
        )
        .map_err(|e| format!("db backup schedule: {e}"))?;
    if let Some(id) = rows.rows.first().and_then(|r| r[0].clone()) {
        return Ok(id);
    }
    drop(c);
    let payload = json!({});
    queue
        .create_schedule(
            &NewSchedule {
                created_by: &cfg.operator,
                agent_type: &cfg.binding.agent_type,
                job_type: DB_BACKUP_JOB_TYPE,
                payload_template: &payload,
                cron_expr: &cfg.schedule,
                timezone: "UTC",
            },
            schedules::wall_clock(),
        )
        .map_err(|e| format!("db backup schedule: {e}"))
}

/// The audit row for one fired window.
pub fn audit_fired(log: &AuditLog, f: &schedules::Fired) {
    let task = f
        .task_id
        .clone()
        .unwrap_or_else(|| f.idempotency_key.clone());
    let entry = AuditEntry {
        action: ACTION.to_string(),
        actor_kind: ActorKind::System,
        actor_id: ACTOR.to_string(),
        resource_type: RESOURCE_TYPE.to_string(),
        resource_id: task.clone(),
        result: AuditResult::Allowed,
        justification: None,
        on_behalf_of: Some(f.created_by.clone()),
    };
    let detail = json!({
        "schedule_id": f.schedule_id,
        "task_id": f.task_id,
        "idempotency_key": f.idempotency_key,
        "due": f.due,
        "next": f.next,
        "job_type": DB_BACKUP_JOB_TYPE,
    });
    if let Err(e) = log.record_with_detail(&entry, Some(&detail)) {
        eprintln!(
            "db backup schedule: the window {} was not audited: {e}",
            f.due
        );
    }
}

/// Start the hosting. The returned server must be kept alive: dropping it closes the worker API.
pub fn spawn(cfg: Config, audit: Option<Arc<AuditLog>>) -> Result<WorkerApiServer, String> {
    let opts =
        || crate::registry::options_from_env().ok_or_else(|| "MELT_DB_* changed".to_string());
    let pool = melt_pg::Pool::new(opts()?, 2);
    let queue = Arc::new(Queue::new(melt_pg::Pool::new(opts()?, 4)));
    ensure_schedule(&queue, &pool, &cfg)?;
    let handler = WorkerApiHandler::new(Arc::clone(&queue));
    handler.enroll_worker(cfg.worker_fingerprint.clone(), cfg.binding.clone());
    let server = WorkerApiServer::bind(cfg.addr, &cfg.identity, &cfg.trust, handler)
        .map_err(|e| format!("{ADDR_ENV}: {e}"))?;
    eprintln!(
        "db backup schedule {:?} hosted; the backup worker connects to {}",
        cfg.schedule,
        server.local_addr()
    );
    let sweep = cfg.sweep;
    if let Some(copy) = cfg.snapshots {
        spawn_copier(copy, sweep, audit.clone());
    }
    std::thread::spawn(move || {
        let stop = AtomicBool::new(false);
        let _ = schedules::run_sweep_loop_with_clock(
            &queue,
            sweep,
            &stop,
            &schedules::wall_clock,
            |tick| match tick {
                Ok(t) => {
                    for f in t.fired.iter().filter(|f| f.task_id.is_some()) {
                        if let Some(log) = &audit {
                            audit_fired(log, f);
                        }
                    }
                }
                Err(e) => eprintln!("db backup schedule: sweep tick failed, retrying: {e}"),
            },
        );
    });
    Ok(server)
}

#[cfg(test)]
mod copy_tests {
    use super::*;
    use crate::offhost_copy::fixture::Remote;
    use std::fs;

    fn snap(dir: &Path, label: &str, kind: Option<&str>) {
        let d = dir.join(label);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("dump"), b"PGDMP-body").unwrap();
        if let Some(k) = kind {
            fs::write(d.join("snapshot.json"), format!("{{\"kind\":\"{k}\"}}")).unwrap();
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("db-copy-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_complete_kind_backup_snapshots_are_listed_and_copied_once() {
        let dir = tmp("list");
        snap(&dir, "r1-backup-20261115T000000Z", Some("backup"));
        snap(&dir, "r1-backup-20261115T010000Z", Some("backup"));
        snap(&dir, "r1-20261115T020000Z", Some("pre-migration"));
        snap(&dir, "r1-backup-20261115T030000Z", None);
        snap(&dir, "backup-0000000000001", Some("backup"));
        snap(&dir, ".hidden", Some("backup"));
        fs::write(dir.join("backups.jsonl"), b"{}\n").unwrap();
        assert_eq!(
            backup_snapshot_labels(&dir),
            ["r1-backup-20261115T010000Z", "r1-backup-20261115T000000Z"]
        );
        let remote = Remote::default();
        let pass = copy_snapshots(&dir, &remote);
        assert_eq!(pass.attempts.len(), 2);
        assert!(pass.attempts.iter().all(|(_, r)| r.is_ok()), "{pass:?}");
        let keys: Vec<String> = remote.objects.lock().unwrap().keys().cloned().collect();
        assert!(
            keys.iter().all(|k| k.starts_with("r1-backup-")),
            "a skipped directory was copied: {keys:?}"
        );
        // A second run copies nothing.
        let pass = copy_snapshots(&dir, &remote);
        assert!(
            pass.attempts.is_empty() && pass.pending.is_empty(),
            "{pass:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_db_copy_and_a_volume_copy_do_not_collide() {
        let dir = tmp("collide");
        snap(&dir, "r1-backup-20261115T000000Z", Some("backup"));
        let remote = Remote::default();
        // A volume backup copy already sits at the destination under its own label.
        remote
            .objects
            .lock()
            .unwrap()
            .insert("backup-0000000000001/offhost.json".into(), b"{}".to_vec());
        copy_snapshots(&dir, &remote);
        let objs = remote.objects.lock().unwrap();
        assert!(objs.contains_key("backup-0000000000001/offhost.json"));
        assert!(objs.contains_key("r1-backup-20261115T000000Z/offhost.json"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn defeat_an_unreachable_destination_keeps_the_snapshot_records_it_once_and_a_later_pass_copies(
    ) {
        let dir = tmp("down");
        snap(&dir, "r1-backup-20261115T000000Z", Some("backup"));
        let down = Remote {
            refuse: true,
            ..Remote::default()
        };
        let mut last = Vec::new();
        let pass = copy_snapshots(&dir, &down);
        assert!(pass.attempts[0].1.is_err());
        record_pass(&dir, &pass, None, &mut last);
        let pass = copy_snapshots(&dir, &down);
        record_pass(&dir, &pass, None, &mut last);
        let log = fs::read_to_string(dir.join("backups.jsonl")).unwrap();
        assert_eq!(
            log.lines().count(),
            1,
            "the same failure was recorded twice: {log}"
        );
        let line: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(line["outcome"], "offhost_failed");
        assert_eq!(line["label"], "r1-backup-20261115T000000Z");
        assert!(line["error"]
            .as_str()
            .unwrap()
            .contains("remote unreachable"));
        assert!(dir.join("r1-backup-20261115T000000Z/dump").is_file());
        // Reachable again: the next pass copies it.
        let up = Remote::default();
        let pass = copy_snapshots(&dir, &up);
        assert!(pass.attempts[0].1.is_ok());
        record_pass(&dir, &pass, None, &mut last);
        assert!(last.is_empty());
        assert!(up
            .objects
            .lock()
            .unwrap()
            .contains_key("r1-backup-20261115T000000Z/offhost.json"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_bound_per_pass_leaves_the_rest_pending() {
        let dir = tmp("bound");
        for i in 0..7 {
            snap(
                &dir,
                &format!("r1-backup-2026111{i}T000000Z"),
                Some("backup"),
            );
        }
        let pass = copy_snapshots(&dir, &Remote::default());
        assert_eq!(
            pass.attempts.len(),
            crate::scheduled_backup::MAX_COPIES_PER_RUN
        );
        assert_eq!(pass.pending.len(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
}
