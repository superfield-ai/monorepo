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
//! The backup itself runs in the worker process. Its outcome stays where Melt puts it: `backups.jsonl` next to the
//! labeled snapshots, and the task row (`completed`, or `dead` with the error). A bad setting stops the server at
//! startup. A failed tick is reported and retried, and never stops the server.

use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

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
    identity: Identity,
    trust: Trust,
}

impl Config {
    /// Read and check every setting whole, so a bad one stops the server at startup. Unset schedule: off.
    pub fn from_env() -> Result<Option<Config>, String> {
        let Some(schedule) = std::env::var_os(SCHEDULE_ENV) else {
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
            identity,
            trust,
        }))
    }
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
