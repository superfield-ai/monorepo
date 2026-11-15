//! The task executor: an admitted `task` request becomes one bounded job on the native provider, and its observed
//! outcome comes back as a report (`platform/docs/architecture.md`, "Task requests on the native provider";
//! feature `platform-task-request-executor`).
//!
//! It implements `executor::Executor`, so the dispatcher (`dispatch.rs`) owns every policy question: when to
//! submit, retry, cancel, and what a report means for the request. This module holds the task semantics only.
//!
//! - **Which task runs.** A request names an `operation`. The operator's task catalog (`PLATFORM_TASK_CATALOG`)
//!   maps that name to the pinned image digest, the profile, the command, the credential mode, the declared
//!   egress endpoints and the resource and deadline bounds. A caller supplies none of them, so no caller picks an
//!   image, widens a bound or names a secret. A name the catalog lacks is a definite refusal.
//! - **Where customer code runs.** In the provider's job, never in this process. This module only talks to
//!   `melt_runtime::native_job::JobHost`. The API process never reaches it: the dispatcher runs in the worker.
//! - **The pinned source.** The retained snapshot is verified whole before anything starts. The job receives the
//!   commit and the manifest digest in its environment. A catalog entry with `source_mount` also gets the
//!   snapshot's files, staged under `PLATFORM_TASK_VOLUME_ROOT` as a read-only volume that only this tenant,
//!   project and source name. A provider whose launcher mounts no volume refuses the job by name: that refusal is
//!   the report, not a fallback.
//! - **Output files.** A catalog entry with `output_mount` gets a fresh writable volume. After the provider shows
//!   the job ended, the files in it are collected as artifacts behind a fence (regular files only, bounded, no
//!   symlink, nothing read while an incarnation may still write), then the volume is removed.
//! - **Credentials.** A mode other than `none` runs only if the provider activated the job with a consumed receipt
//!   (`native_job`). The inventory lists the grant while the job is alive.
//! - **What is observed.** The exit (code or signal), the deadline, and the provider's log. A job that is still
//!   alive past its deadline plus a short grace is stopped by its exact incarnation and fails
//!   `deadline_exceeded`. Nothing is invented: an exit the provider did not observe is `exit_unobserved`.
//! - **Cleanup.** A report's `inventory` lists the incarnation as a child until the provider shows it ended, and
//!   it lists no credential grant because a job runs under mode `none` only (a mode that needs activation is
//!   refused as unsupported by `native_job`). Platform ends a canceled request only on a clean inventory.
//! - **The job grant.** Against the real server each job runs under its own token, which names that job only
//!   (`OperatorGrants`). Before the first request of a job Platform asks the operator socket for a `grant-job`
//!   token for the exact name it minted (`op-<uuid>`), never a pattern and never a shared token. A refusal fails
//!   the request by name (`task_grant_refused`) and nothing starts. When the task ends, is cancelled or passes
//!   its deadline the grant is revoked (`revoke-job`). The token is also kept at
//!   `<data>/tasks/grants/<operation id>.token` (mode 0600) before the job starts. A restart reuses it,
//!   because the server refuses a second grant for a name it has issued (`job-already-granted`). A restart
//!   that finds no file asks again. A name whose token was lost is refused by name and never re-issued.
//! - **Recovery.** The operation record is written before the provider is called and again after each step. The
//!   provider request IDs derive from the persisted session and the operation ID, so a restart or a lost reply
//!   resends the same requests and the provider starts nothing twice. A record that has no incarnation yet
//!   re-asks the provider on the next lookup.
//!
//! What was not observed: a real container, the real fastenv server and a real task image. See the architecture
//! document for the recorded limits.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use melt_runtime::native_job::{
    GrantError, JobError, JobExit, JobGrantClient, JobHost, JobObservation, JobPhase, JobSpec,
    NativeJobs, SourceMount,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::executor::{
    Artifact, Configured, Executor, Inventory, Lookup, Operation, Report, Submit,
};

/// The seconds after the deadline that the job may live before this module stops it itself. The provider
/// enforces the deadline first. This is the backstop that leaves no child behind a provider that did not.
pub const DEADLINE_GRACE_SECS: u64 = 10;
/// The grace the provider gives a stopping job before it kills it.
const STOP_GRACE_SECS: u64 = 5;
const MAX_DEADLINE_SECS: u64 = 3600;
/// The bounds fastenv admission requires of every workload (`workload_request` in
/// crates/fastenv/src/quota/admission.rs): memory, cpus, pids and disk, each above zero. A catalog entry that
/// omits cpus, pids or disk_bytes gets these. Each is overridable per task. `memory_bytes` has no default.
pub const DEFAULT_TASK_CPUS: f64 = 1.0;
pub const DEFAULT_TASK_PIDS: u64 = 256;
/// 1 GiB of writable disk.
pub const DEFAULT_TASK_DISK_BYTES: u64 = 1 << 30;
/// Seconds a job's token outlives its deadline and grace, to read the end of the job.
const GRANT_SLACK_SECS: u64 = 60;

// ---- The catalog ----

/// One task the operator offers.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDef {
    pub image_repository: String,
    pub image_digest: String,
    pub profile: String,
    pub command: Vec<String>,
    #[serde(default = "none_mode")]
    pub credentials_mode: String,
    #[serde(default)]
    pub egress: Vec<String>,
    pub memory_bytes: u64,
    /// CPUs, above zero. Default `DEFAULT_TASK_CPUS`.
    #[serde(default = "default_cpus")]
    pub cpus: f64,
    /// Process limit, above zero. Default `DEFAULT_TASK_PIDS`.
    #[serde(default = "default_pids")]
    pub pids: u64,
    /// Writable disk bytes, above zero. Default `DEFAULT_TASK_DISK_BYTES`.
    #[serde(default = "default_disk_bytes")]
    pub disk_bytes: u64,
    pub deadline_secs: u64,
    /// Mount the retained snapshot read-only at this path.
    #[serde(default)]
    pub source_mount: Option<String>,
    /// Mount a fresh writable volume at this path and collect the files the task leaves in it.
    #[serde(default)]
    pub output_mount: Option<String>,
}

fn default_cpus() -> f64 {
    DEFAULT_TASK_CPUS
}

fn default_pids() -> u64 {
    DEFAULT_TASK_PIDS
}

fn default_disk_bytes() -> u64 {
    DEFAULT_TASK_DISK_BYTES
}

fn none_mode() -> String {
    "none".into()
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub operations: BTreeMap<String, TaskDef>,
}

fn is_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Catalog {
    pub fn parse(text: &str) -> Result<Catalog, String> {
        let c: Catalog = serde_json::from_str(text).map_err(|e| format!("task catalog: {e}"))?;
        for (name, d) in &c.operations {
            let at = |why: &str| format!("task catalog operation {name:?}: {why}");
            if !is_label(name) {
                return Err(at("the name must be 1 to 64 of [A-Za-z0-9_-]"));
            }
            if !d
                .image_digest
                .strip_prefix("sha256:")
                .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(at("image_digest must be sha256: and 64 hex characters"));
            }
            if d.image_repository.is_empty() || d.command.is_empty() {
                return Err(at("image_repository and command are required"));
            }
            if !(1..=MAX_DEADLINE_SECS).contains(&d.deadline_secs) {
                return Err(at("deadline_secs must be from 1 to 3600"));
            }
            if d.memory_bytes == 0 {
                return Err(at("memory_bytes must be set"));
            }
            if !(d.cpus.is_finite() && d.cpus > 0.0) {
                return Err(at("cpus must be above zero"));
            }
            if d.pids == 0 {
                return Err(at("pids must be above zero"));
            }
            if d.disk_bytes == 0 {
                return Err(at("disk_bytes must be above zero"));
            }
            if !matches!(d.credentials_mode.as_str(), "none" | "file" | "ccsd-proxy") {
                return Err(at("credentials_mode must be none, file or ccsd-proxy"));
            }
            if d.egress.iter().any(|e| !is_label(e)) {
                return Err(at("egress names an endpoint with an invalid name"));
            }
            if d.source_mount.as_ref().is_some_and(|p| !p.starts_with('/')) {
                return Err(at("source_mount must be an absolute path"));
            }
            if d.output_mount.as_ref().is_some_and(|p| !p.starts_with('/')) {
                return Err(at("output_mount must be an absolute path"));
            }
            if d.output_mount.is_some() && d.output_mount == d.source_mount {
                return Err(at("source_mount and output_mount must differ"));
            }
        }
        Ok(c)
    }
}

// ---- The record ----

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    operation_id: String,
    request_id: String,
    tenant_id: String,
    project_id: String,
    operation: String,
    commit_sha: String,
    manifest_digest: String,
    tool_version: String,
    policy_version: String,
    image_digest: String,
    profile: String,
    credentials_mode: String,
    egress: Vec<String>,
    deadline_secs: u64,
    created_unix: u64,
    /// The provider's allocated incarnation, once known.
    incarnation: Option<String>,
    started_unix: Option<u64>,
    cancel_requested: bool,
    /// This module stopped the job because it passed its deadline.
    deadline_stopped: bool,
    /// The volumes staged for this operation (provider names), removed when the operation ends.
    #[serde(default)]
    source_volume: Option<String>,
    #[serde(default)]
    output_volume: Option<String>,
    /// The terminal report. Once set, the record never changes.
    finished: Option<Report>,
}

impl Record {
    fn deadline_unix(&self) -> u64 {
        self.started_unix.unwrap_or(self.created_unix) + self.deadline_secs
    }
}

/// How a job reaches the provider: one token for every job (the fixture provider, which authorises nothing), or
/// one grant per job (the real server).
enum Hosts {
    Shared(Arc<dyn JobHost>),
    Granted(Arc<dyn JobGrants>),
}

/// One grant per job. `host` asks for the grant naming exactly `job` if none is held and returns the host that
/// uses only that token. `revoke` ends the grant. Neither ever falls back to another token.
pub trait JobGrants: Send + Sync {
    fn host(&self, job: &str, ttl_secs: u64) -> Result<Arc<dyn JobHost>, JobError>;
    fn revoke(&self, job: &str) -> Result<(), String>;
}

/// The operator-socket grants of the real server (`grant-job`, `revoke-job`).
pub struct OperatorGrants {
    client: JobGrantClient,
    socket: PathBuf,
    deployment: String,
    session: String,
    dir: PathBuf,
    hosts: Mutex<HashMap<String, Arc<NativeJobs>>>,
    #[cfg(debug_assertions)]
    defeats: Vec<melt_runtime::native_job::JobDefeat>,
}

impl OperatorGrants {
    /// `socket` is the version 1 socket jobs run on, `operator` the operator socket that grants, `principal` the
    /// enrolled controller the grants are for, and `dir` where a job's token file is kept (mode 0600).
    pub fn new(
        socket: &Path,
        operator: &Path,
        principal: &str,
        deployment: &str,
        session: &str,
        dir: &Path,
    ) -> OperatorGrants {
        OperatorGrants {
            client: JobGrantClient::new(operator, principal),
            socket: socket.to_path_buf(),
            deployment: deployment.to_owned(),
            session: session.to_owned(),
            dir: dir.to_path_buf(),
            hosts: Mutex::new(HashMap::new()),
            #[cfg(debug_assertions)]
            defeats: Vec::new(),
        }
    }

    #[cfg(debug_assertions)]
    fn with_defeats(mut self, d: Vec<melt_runtime::native_job::JobDefeat>) -> OperatorGrants {
        self.defeats = d;
        self
    }

    fn token_file(&self, job: &str) -> PathBuf {
        self.dir.join(format!("{job}.token"))
    }
}

impl JobGrants for OperatorGrants {
    fn host(&self, job: &str, ttl_secs: u64) -> Result<Arc<dyn JobHost>, JobError> {
        if !safe_id(job) {
            return Err(JobError::Failed("invalid_operation_id".into()));
        }
        let mut hosts = self.hosts.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(h) = hosts.get(job) {
            return Ok(h.clone());
        }
        let file = self.token_file(job);
        // A token kept for this job is reused: the server never issues a second one for a name.
        if !file.exists() {
            fs::create_dir_all(&self.dir)
                .map_err(|e| JobError::Unavailable(format!("task_store: {e}")))?;
            self.client
                .grant(job, ttl_secs, &file)
                .map_err(|e| match e {
                    GrantError::Refused(why) => {
                        JobError::Failed(format!("task_grant_refused: {why}"))
                    }
                    GrantError::Unavailable(why) => {
                        JobError::Unavailable(format!("operator socket: {why}"))
                    }
                })?;
        }
        let jobs = NativeJobs::connect(&self.socket, &file, &self.deployment, &self.session)
            .map_err(JobError::Unavailable)?;
        #[cfg(debug_assertions)]
        for d in &self.defeats {
            jobs.set_defeat(*d);
        }
        let jobs = Arc::new(jobs);
        hosts.insert(job.to_owned(), jobs.clone());
        Ok(jobs)
    }

    fn revoke(&self, job: &str) -> Result<(), String> {
        if !safe_id(job) {
            return Ok(());
        }
        let mut hosts = self.hosts.lock().unwrap_or_else(|p| p.into_inner());
        hosts.remove(job);
        let file = self.token_file(job);
        // Only a job that was granted has a file. Revoke it at the operator before the file goes, so a failed
        // revoke is tried again by the next caller.
        if file.exists() {
            self.client
                .revoke(job)
                .map_err(|e| format!("task_grant_revoke: {e}"))?;
            let _ = fs::remove_file(&file);
        }
        Ok(())
    }
}

pub struct TaskExecutor {
    hosts: Hosts,
    root: PathBuf,
    catalog: Catalog,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// Seconds past the deadline before this executor stops the job itself.
    grace: u64,
    /// One record changes at a time.
    lock: Mutex<()>,
    /// Where the native server keeps its operator volumes (`<root>/<volume>`). Set when a catalog entry mounts one.
    volume_root: Option<PathBuf>,
}

/// The most files, bytes per file and total bytes one task's output may publish.
const MAX_OUTPUT_FILES: usize = 32;
const MAX_OUTPUT_FILE_BYTES: u64 = 4 << 20;
const MAX_OUTPUT_BYTES: u64 = 8 << 20;
const MAX_OUTPUT_DEPTH: usize = 4;

fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl TaskExecutor {
    pub fn new(host: Arc<dyn JobHost>, root: PathBuf, catalog: Catalog) -> TaskExecutor {
        Self::with_hosts(Hosts::Shared(host), root, catalog)
    }

    /// An executor whose every job runs under its own grant. It holds no shared token to fall back to.
    pub fn granted(grants: Arc<dyn JobGrants>, root: PathBuf, catalog: Catalog) -> TaskExecutor {
        Self::with_hosts(Hosts::Granted(grants), root, catalog)
    }

    fn with_hosts(hosts: Hosts, root: PathBuf, catalog: Catalog) -> TaskExecutor {
        TaskExecutor {
            hosts,
            root,
            catalog,
            clock: Arc::new(crate::ci_runs::now_secs),
            grace: DEADLINE_GRACE_SECS,
            lock: Mutex::new(()),
            volume_root: None,
        }
    }

    /// The host that carries this job's requests. Under grants this asks for the grant first, so no request of the
    /// job is ever sent before its grant exists. The token lives as long as the job may: its deadline, the grace and a
    /// minute to read the end.
    fn host_of(&self, r: &Record) -> Result<Arc<dyn JobHost>, JobError> {
        match &self.hosts {
            Hosts::Shared(h) => Ok(h.clone()),
            Hosts::Granted(g) => g.host(
                &r.operation_id,
                r.deadline_secs + self.grace + GRANT_SLACK_SECS,
            ),
        }
    }

    /// End the job's grant. The job is over, so a token that cannot be revoked now still expires at its lifetime.
    fn end_grant(&self, r: &Record) {
        if let Hosts::Granted(g) = &self.hosts {
            if let Err(e) = g.revoke(&r.operation_id) {
                eprintln!("platform task: {e}");
            }
        }
    }

    /// The directory the native server keeps its volumes in. Without it a catalog entry with a mount is refused.
    pub fn with_volume_root(mut self, root: PathBuf) -> TaskExecutor {
        self.volume_root = Some(root);
        self
    }

    /// The seconds past the deadline before the backstop stop (default [`DEADLINE_GRACE_SECS`]).
    pub fn with_grace(mut self, secs: u64) -> TaskExecutor {
        self.grace = secs;
        self
    }

    #[cfg(test)]
    fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> TaskExecutor {
        self.clock = clock;
        self
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    fn path(&self, id: &str) -> Result<PathBuf, String> {
        if !safe_id(id) {
            return Err("invalid_operation_id".into());
        }
        Ok(self.root.join("tasks").join(format!("{id}.json")))
    }

    fn load(&self, id: &str) -> Result<Option<Record>, String> {
        match fs::read(self.path(id)?) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(|e| format!("task_record_unreadable: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("task_record_unreadable: {e}")),
        }
    }

    /// Write whole or not at all: a temporary file, synced, then renamed.
    fn save(&self, r: &Record) -> Result<(), String> {
        use std::io::Write as _;
        let path = self.path(&r.operation_id)?;
        let dir = path.parent().ok_or("no store")?;
        fs::create_dir_all(dir).map_err(|e| format!("task_store: {e}"))?;
        let tmp = dir.join(format!(".{}.tmp", r.operation_id));
        let mut f = fs::File::create(&tmp).map_err(|e| format!("task_store: {e}"))?;
        f.write_all(&serde_json::to_vec(r).map_err(|e| e.to_string())?)
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("task_store: {e}"))?;
        fs::rename(&tmp, &path).map_err(|e| format!("task_store: {e}"))
    }

    fn remove(&self, id: &str) {
        if let Ok(p) = self.path(id) {
            let _ = fs::remove_file(p);
        }
    }

    /// True when this executor holds the operation. The router asks before it routes a cancel.
    pub fn holds(&self, operation_id: &str) -> bool {
        matches!(self.load(operation_id), Ok(Some(_)))
    }

    fn job_spec(&self, r: &Record, def: &TaskDef) -> JobSpec {
        let mut env = BTreeMap::new();
        env.insert("PLATFORM_TASK_OPERATION".into(), r.operation.clone());
        env.insert("PLATFORM_COMMIT_SHA".into(), r.commit_sha.clone());
        env.insert("PLATFORM_MANIFEST_DIGEST".into(), r.manifest_digest.clone());
        JobSpec {
            id: r.operation_id.clone(),
            image_repository: def.image_repository.clone(),
            image_digest: def.image_digest.clone(),
            command: def.command.clone(),
            env,
            // DEFEAT HOOK (test build only, `defeat.rs`): start the job under a weaker profile than the catalog names.
            profile: if crate::defeat::on(crate::defeat::Hook::WeakenTaskProfile) {
                "native-service".to_string()
            } else {
                def.profile.clone()
            },
            credentials_mode: def.credentials_mode.clone(),
            egress: def.egress.clone(),
            memory_bytes: def.memory_bytes,
            // Every bound fastenv admission requires is sent, so the server never refuses `unbounded-limit`.
            cpus: Some(def.cpus),
            pids: Some(def.pids),
            disk_bytes: Some(def.disk_bytes),
            wall_clock_secs: def.deadline_secs,
            source_mount: match (&def.source_mount, &r.source_volume) {
                (Some(p), Some(v)) => Some(SourceMount {
                    volume: v.clone(),
                    path: p.clone(),
                }),
                _ => None,
            },
            output_mount: match (&def.output_mount, &r.output_volume) {
                (Some(p), Some(v)) => Some(SourceMount {
                    volume: v.clone(),
                    path: p.clone(),
                }),
                _ => None,
            },
            // A task reaches no database through a CCSD broker.
            broker_mount: None,
        }
    }

    /// The definition the record was admitted under. The catalog may change afterwards. The record keeps what
    /// matters (digest, profile, mode, egress, deadline), and a re-ask rebuilds the spec from the catalog entry
    /// only when it still has the same digest.
    fn def_for(&self, r: &Record) -> Result<&TaskDef, String> {
        match self.catalog.operations.get(&r.operation) {
            Some(d) if d.image_digest == r.image_digest && d.profile == r.profile => Ok(d),
            _ => Err("task_definition_changed".into()),
        }
    }

    // ---- finishing ----

    fn artifacts(
        &self,
        r: &Record,
        status: &str,
        reason: Option<&str>,
        exit: Option<JobExit>,
        logs: &str,
        output: &Output,
    ) -> Vec<Artifact> {
        let result = json!({
            "operation": r.operation,
            "status": status,
            "reason": reason,
            "exit": match exit {
                Some(JobExit::Code(c)) => json!({"code": c}),
                Some(JobExit::Signal(s)) => json!({"signal": s}),
                Some(JobExit::Unobserved) => json!({"unobserved": true}),
                None => Value::Null,
            },
            "deadline_secs": r.deadline_secs,
            "deadline_stopped_by_executor": r.deadline_stopped,
            "image_digest": r.image_digest,
            "profile": r.profile,
            "credentials_mode": r.credentials_mode,
            "egress": r.egress,
            "commit_sha": r.commit_sha,
            "manifest_digest": r.manifest_digest,
            "incarnation": r.incarnation,
            "credential_receipt_consumed": r.credentials_mode != "none" && r.incarnation.is_some(),
            "output_files": output.describe(),
        });
        let result = serde_json::to_vec_pretty(&result).unwrap_or_default();
        let mut all = vec![
            artifact("task-result.json", result, "application/json"),
            artifact("task.log", logs.as_bytes().to_vec(), "text/plain"),
        ];
        all.extend(
            output
                .files
                .iter()
                .map(|(name, bytes)| artifact(name, bytes.clone(), "application/octet-stream")),
        );
        all
    }

    /// Record the terminal report. `alive` is whether any process of the job may still run.
    fn finish(
        &self,
        r: &mut Record,
        status: &str,
        error: Option<String>,
        exit: Option<JobExit>,
        logs: String,
        children: Option<Vec<Value>>,
    ) -> Result<Report, String> {
        // Output files are read only once the provider shows the incarnation ended, and only for a task that ran.
        let mut output = Output::default();
        let (status, error) = match (status, exit, &r.output_volume) {
            ("succeeded" | "failed", Some(JobExit::Code(_)), Some(vol)) => {
                match self.collect_output(vol) {
                    Ok(o) => {
                        output = o;
                        (status, error)
                    }
                    Err(e) => {
                        output.refused = Some(e.clone());
                        ("failed", Some(format!("task_output_refused: {e}")))
                    }
                }
            }
            _ => (status, error),
        };
        let summary = match (&error, status) {
            (None, "succeeded") => Some(format!("task {} exited 0", r.operation)),
            (Some(e), _) => Some(e.clone()),
            _ => None,
        };
        let report = Report {
            operation_id: r.operation_id.clone(),
            status: status.into(),
            tool_version: Some(r.tool_version.clone()),
            policy_version: Some(r.policy_version.clone()),
            commit_sha: Some(r.commit_sha.clone()),
            manifest_digest: Some(r.manifest_digest.clone()),
            summary,
            error: error.clone(),
            logs: logs.clone(),
            artifacts: self.artifacts(r, status, error.as_deref(), exit, &logs, &output),
            inventory: children.map(|c| Inventory {
                children: Some(c),
                credential_grants: Some(Vec::new()),
            }),
            receipt: None,
        };
        self.end_grant(r);
        r.finished = Some(report.clone());
        self.save(r)?;
        self.release_volumes(r);
        Ok(report)
    }

    /// Remove the volumes staged for this operation. The job has ended, so nothing holds them.
    fn release_volumes(&self, r: &Record) {
        if let Some(root) = &self.volume_root {
            for v in [&r.source_volume, &r.output_volume].into_iter().flatten() {
                if !v.contains('/') && !v.starts_with('.') {
                    let _ = fs::remove_dir_all(root.join(v));
                }
            }
        }
    }

    /// Read the output volume. The fence: only regular files (a symlink, device or socket is refused), bounded in
    /// count, depth and size, each named safely. A file is read without following a link.
    fn collect_output(&self, volume: &str) -> Result<Output, String> {
        let Some(root) = &self.volume_root else {
            return Err("no volume root".into());
        };
        let base = root.join(volume);
        let follow = crate::defeat::on(crate::defeat::Hook::FollowOutputSymlinks);
        let mut out = Output::default();
        let mut total = 0u64;
        let mut stack = vec![(base.clone(), 0usize)];
        let mut found: Vec<(String, PathBuf, u64)> = Vec::new();
        while let Some((dir, depth)) = stack.pop() {
            let entries = fs::read_dir(&dir).map_err(|e| format!("cannot read the volume: {e}"))?;
            for entry in entries {
                let entry = entry.map_err(|e| format!("cannot read the volume: {e}"))?;
                let path = entry.path();
                let rel = path
                    .strip_prefix(&base)
                    .map_err(|_| "path outside the volume".to_string())?
                    .to_string_lossy()
                    .to_string();
                // DEFEAT HOOK (test build only, `defeat.rs`): follow links as `metadata` does.
                let meta = if follow {
                    fs::metadata(&path)
                } else {
                    fs::symlink_metadata(&path)
                }
                .map_err(|e| format!("{rel}: {e}"))?;
                if meta.is_dir() {
                    if depth + 1 > MAX_OUTPUT_DEPTH {
                        return Err(format!("{rel}: too deep"));
                    }
                    stack.push((path, depth + 1));
                } else if meta.is_file() {
                    if meta.len() > MAX_OUTPUT_FILE_BYTES {
                        return Err(format!("{rel}: over {MAX_OUTPUT_FILE_BYTES} bytes"));
                    }
                    total += meta.len();
                    if total > MAX_OUTPUT_BYTES || found.len() >= MAX_OUTPUT_FILES {
                        return Err("too much output".into());
                    }
                    found.push((rel, path, meta.len()));
                } else {
                    return Err(format!("{rel}: not a regular file"));
                }
            }
        }
        found.sort();
        for (rel, path, _) in found {
            let name = format!("output.{}", rel.replace('/', "__"));
            if !crate::requests::valid_artifact_name(&name) {
                return Err(format!("{rel}: not a publishable file name"));
            }
            let bytes = fs::read(&path).map_err(|e| format!("{rel}: {e}"))?;
            out.files.push((name, bytes));
        }
        Ok(out)
    }

    /// Stage the pinned source as a read-only volume and make the empty output volume, before the provider hears
    /// of the job. Content-addressed by tenant, project and manifest, so no volume is another tenant's.
    fn stage(
        &self,
        r: &mut Record,
        def: &TaskDef,
        files_dir: &Path,
        files: &[crate::requests::SnapshotFile],
    ) -> Result<(), String> {
        if def.source_mount.is_none() && def.output_mount.is_none() {
            return Ok(());
        }
        let Some(root) = &self.volume_root else {
            return Err("PLATFORM_TASK_VOLUME_ROOT is not set".into());
        };
        if def.source_mount.is_some() {
            let tag = hex::encode(Sha256::digest(
                format!("{}:{}:{}", r.tenant_id, r.project_id, r.manifest_digest).as_bytes(),
            ));
            let name = format!("src-{}", &tag[..24]);
            let dest = root.join(&name);
            if !dest.is_dir() {
                let tmp = root.join(format!(".{name}.{}", r.operation_id));
                let _ = fs::remove_dir_all(&tmp);
                for f in files {
                    if f.path.starts_with('/')
                        || f.path.split('/').any(|c| c == ".." || c.is_empty())
                    {
                        let _ = fs::remove_dir_all(&tmp);
                        return Err(format!("unsafe snapshot path {:?}", f.path));
                    }
                    let to = tmp.join(&f.path);
                    if let Some(parent) = to.parent() {
                        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    // One copy of the bytes: the staged file is a hard link to the retained snapshot's file, so it
                    // shares the inode and the executable bit. Another filesystem cannot link, so only then copy.
                    let from = files_dir.join(&f.path);
                    if fs::hard_link(&from, &to).is_err() {
                        fs::copy(&from, &to).map_err(|e| e.to_string())?;
                    }
                }
                fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
                fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
            }
            r.source_volume = Some(name);
        }
        if def.output_mount.is_some() {
            let name = format!("out-{}", r.operation_id);
            let dest = root.join(&name);
            let _ = fs::remove_dir_all(&dest);
            fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
            r.output_volume = Some(name);
        }
        Ok(())
    }

    fn running(
        &self,
        r: &Record,
        status: &str,
        children: Option<Vec<Value>>,
        error: Option<String>,
    ) -> Report {
        Report {
            operation_id: r.operation_id.clone(),
            status: status.into(),
            tool_version: Some(r.tool_version.clone()),
            policy_version: Some(r.policy_version.clone()),
            commit_sha: Some(r.commit_sha.clone()),
            manifest_digest: Some(r.manifest_digest.clone()),
            error,
            inventory: children.map(|c| Inventory {
                children: Some(c),
                // A credentialed job holds its grant while it is alive. A receipt is spent once at activation.
                credential_grants: Some(if r.credentials_mode != "none" {
                    vec![json!({"mode": r.credentials_mode, "incarnation": r.incarnation})]
                } else {
                    Vec::new()
                }),
            }),
            ..Report::default()
        }
    }

    // ---- the steps ----

    /// Ask the provider to start the job (idempotent) and record the incarnation.
    fn start(&self, r: &mut Record) -> Result<(), JobError> {
        let spec = match self.def_for(r) {
            Ok(d) => self.job_spec(r, d),
            Err(e) => return Err(JobError::Failed(e)),
        };
        let started = self.host_of(r)?.start(&spec)?;
        if r.incarnation.is_none() {
            r.incarnation = Some(started.incarnation);
            r.started_unix = Some(self.now());
            self.save(r).map_err(JobError::Failed)?;
        }
        Ok(())
    }

    fn stop_exact(&self, r: &Record) -> Result<(), JobError> {
        match &r.incarnation {
            Some(inc) => self.host_of(r)?.stop(&r.operation_id, inc, STOP_GRACE_SECS),
            None => Ok(()),
        }
    }

    fn reconcile(&self, r: &mut Record) -> Result<Report, String> {
        if let Some(done) = &r.finished {
            return Ok(done.clone());
        }
        // A start that was never confirmed is asked again with the same request IDs.
        if r.incarnation.is_none() {
            match self.start(r) {
                Ok(()) => {}
                Err(JobError::Unknown(_) | JobError::Unavailable(_)) => {
                    return Ok(self.running(r, "queued", None, None));
                }
                Err(e) => {
                    let status = if r.cancel_requested {
                        "canceled"
                    } else {
                        "failed"
                    };
                    return self.finish(
                        r,
                        status,
                        Some(format!("task_not_started: {e}")),
                        None,
                        String::new(),
                        Some(Vec::new()),
                    );
                }
            }
        }
        let obs = self
            .host_of(r)
            .and_then(|h| h.observe(&r.operation_id))
            .map_err(|e| format!("provider_observation: {e}"))?;
        self.apply(r, obs)
    }

    fn child(&self, r: &Record) -> Vec<Value> {
        vec![json!({"kind": "job", "incarnation": r.incarnation})]
    }

    fn apply(&self, r: &mut Record, obs: JobObservation) -> Result<Report, String> {
        if obs.alive() {
            let past = self.now() > r.deadline_unix() + self.grace;
            if r.cancel_requested || past {
                if past && !r.cancel_requested {
                    r.deadline_stopped = true;
                    self.save(r)?;
                }
                // The stop names the exact incarnation. The next lookup shows whether it ended.
                self.stop_exact(r)
                    .map_err(|e| format!("provider_stop: {e}"))?;
                let after = self
                    .host_of(r)
                    .and_then(|h| h.observe(&r.operation_id))
                    .map_err(|e| format!("provider_observation: {e}"))?;
                if after.alive() {
                    let status = if r.cancel_requested {
                        "canceling"
                    } else {
                        "running"
                    };
                    return Ok(self.running(r, status, Some(self.child(r)), None));
                }
                return self.apply(r, after);
            }
            return Ok(self.running(r, "running", Some(self.child(r)), None));
        }
        let logs = match &r.incarnation {
            Some(inc) => self
                .host_of(r)
                .and_then(|h| h.logs(inc))
                .unwrap_or_default(),
            None => String::new(),
        };
        let none = Some(Vec::new());
        match obs.phase {
            JobPhase::Exited => {
                let exit = obs.exit.unwrap_or(JobExit::Unobserved);
                if r.cancel_requested {
                    return self.finish(
                        r,
                        "canceled",
                        Some("canceled".into()),
                        Some(exit),
                        logs,
                        none,
                    );
                }
                match exit {
                    JobExit::Code(0) => self.finish(r, "succeeded", None, Some(exit), logs, none),
                    JobExit::Code(c) => self.finish(
                        r,
                        "failed",
                        Some(format!("task_exit_nonzero: {c}")),
                        Some(exit),
                        logs,
                        none,
                    ),
                    JobExit::Signal(s) => {
                        // A signal after the deadline is the deadline: the provider's timer or this module's.
                        let past =
                            r.deadline_stopped || self.now() >= r.deadline_unix().saturating_sub(1);
                        let why = if past {
                            "task_deadline_exceeded".to_string()
                        } else {
                            format!("task_killed_by_signal: {s}")
                        };
                        self.finish(r, "failed", Some(why), Some(exit), logs, none)
                    }
                    JobExit::Unobserved => self.finish(
                        r,
                        "failed",
                        Some("task_exit_unobserved".into()),
                        Some(exit),
                        logs,
                        none,
                    ),
                }
            }
            JobPhase::Failed | JobPhase::Removed => {
                let status = if r.cancel_requested {
                    "canceled"
                } else {
                    "failed"
                };
                self.finish(
                    r,
                    status,
                    Some(format!(
                        "task_provider_{}",
                        if obs.phase == JobPhase::Failed {
                            "failed"
                        } else {
                            "removed"
                        }
                    )),
                    obs.exit,
                    logs,
                    none,
                )
            }
            // The provider holds nothing under this name although it accepted the start. Platform reads an
            // absent inventory as "not clean", so a cancel stays open instead of ending on a guess.
            JobPhase::Absent => self.finish(
                r,
                "failed",
                Some("task_lost_by_provider".into()),
                None,
                logs,
                None,
            ),
            _ => unreachable!("alive phases returned above"),
        }
    }
}

/// The files collected from the output volume.
#[derive(Default)]
struct Output {
    files: Vec<(String, Vec<u8>)>,
    refused: Option<String>,
}

impl Output {
    fn describe(&self) -> Value {
        if let Some(why) = &self.refused {
            return json!({"refused": why});
        }
        if self.files.is_empty() {
            return json!("unsupported");
        }
        json!({"collected": self.files.iter().map(|(n, b)| json!({
            "name": n, "bytes": b.len(), "sha256": hex::encode(Sha256::digest(b)),
        })).collect::<Vec<_>>()})
    }
}

fn artifact(name: &str, bytes: Vec<u8>, mime: &str) -> Artifact {
    Artifact {
        name: name.into(),
        sha256: hex::encode(Sha256::digest(&bytes)),
        content_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        mime_type: Some(mime.into()),
    }
}

fn refuse(status: u16, detail: &str) -> Submit {
    Submit::Refused {
        status,
        detail: detail.into(),
    }
}

impl Executor for TaskExecutor {
    fn name(&self) -> &'static str {
        "task"
    }

    fn submit(&self, op: &Operation) -> Submit {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if op.kind != "task" {
            return refuse(422, "task_executor_runs_task_requests_only");
        }
        if !safe_id(&op.operation_id) {
            return refuse(422, "invalid_operation_id");
        }
        match self.load(&op.operation_id) {
            Ok(Some(_)) => return Submit::Accepted,
            Ok(None) => {}
            Err(e) => return Submit::Unknown { detail: e },
        }
        if op.tool_version != crate::requests::Kind::Task.tool_version()
            || op.policy_version != crate::requests::Kind::Task.policy_version()
        {
            return refuse(422, "task_version_not_supported");
        }
        let Some(project) = op.project_id.clone() else {
            return refuse(422, "task_needs_a_project");
        };
        let Some(name) = op.params.get("operation").and_then(Value::as_str) else {
            return refuse(422, "task_operation_missing");
        };
        if op.params.as_object().is_some_and(|o| o.len() != 1) {
            return refuse(422, "task_params_unknown");
        }
        let Some(def) = self.catalog.operations.get(name) else {
            return refuse(422, "unknown_task_operation");
        };
        // The pinned source is verified whole before anything starts.
        let (manifest, files_dir) = match crate::blueprint::verify_snapshot(&self.root, op) {
            Ok(v) => v,
            Err(e) => return refuse(422, &format!("retained_source_mismatch: {e}")),
        };
        let mut rec = Record {
            operation_id: op.operation_id.clone(),
            request_id: op.request_id.clone(),
            tenant_id: op.tenant_id.clone(),
            project_id: project,
            operation: name.to_string(),
            commit_sha: op.commit_sha.clone(),
            manifest_digest: op.manifest_digest.clone(),
            tool_version: op.tool_version.clone(),
            policy_version: op.policy_version.clone(),
            image_digest: def.image_digest.clone(),
            profile: def.profile.clone(),
            credentials_mode: def.credentials_mode.clone(),
            egress: def.egress.clone(),
            deadline_secs: def.deadline_secs,
            created_unix: self.now(),
            incarnation: None,
            started_unix: None,
            cancel_requested: false,
            deadline_stopped: false,
            source_volume: None,
            output_volume: None,
            finished: None,
        };
        if let Err(e) = self.stage(&mut rec, def, &files_dir, &manifest.files) {
            self.release_volumes(&rec);
            return refuse(
                422,
                &format!("task_unsupported_by_provider: volumes: {e} (missing job-root-and-volume-mounts)"),
            );
        }
        // The intent is durable before the provider hears of it.
        if let Err(e) = self.save(&rec) {
            return Submit::Unknown { detail: e };
        }
        match self.start(&mut rec) {
            Ok(()) => Submit::Accepted,
            // Nothing was sent, or the provider refused before any effect: nothing is held.
            Err(JobError::Unsupported {
                field,
                reason,
                missing,
            }) => {
                self.remove(&op.operation_id);
                self.end_grant(&rec);
                self.release_volumes(&rec);
                refuse(
                    422,
                    &format!(
                        "task_unsupported_by_provider: {field}: {reason}{}",
                        missing
                            .map(|m| format!(" (missing {m})"))
                            .unwrap_or_default()
                    ),
                )
            }
            Err(JobError::Unavailable(m)) => {
                self.remove(&op.operation_id);
                self.release_volumes(&rec);
                Submit::Unknown {
                    detail: format!("provider_unavailable: {m}"),
                }
            }
            // The effect may have happened. The record stays, and the next lookup asks with the same IDs.
            Err(JobError::Unknown(m)) => Submit::Unknown { detail: m },
            Err(JobError::Failed(m)) => {
                let _ = self.finish(
                    &mut rec,
                    "failed",
                    Some(format!("task_not_started: {m}")),
                    None,
                    String::new(),
                    Some(Vec::new()),
                );
                Submit::Accepted
            }
        }
    }

    fn query(&self, operation_id: &str) -> Result<Lookup, String> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let Some(mut rec) = self.load(operation_id)? else {
            return Ok(Lookup::Absent);
        };
        self.reconcile(&mut rec).map(|r| Lookup::Found(Box::new(r)))
    }

    fn cancel(&self, operation_id: &str) -> Result<(), String> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let Some(mut rec) = self.load(operation_id)? else {
            return Ok(());
        };
        if rec.finished.is_some() {
            return Ok(());
        }
        rec.cancel_requested = true;
        self.save(&rec)?;
        // Stop the exact incarnation now. Platform learns the result from a later lookup only.
        self.stop_exact(&rec)
            .map_err(|e| format!("provider_stop: {e}"))
    }
}

// ---- Routing and wiring ----

/// The dispatcher's executor: task operations go to the task executor, and everything else goes where it went
/// before. With no task executor configured nothing changes.
struct RoutedTasks {
    task: Arc<TaskExecutor>,
    other: Option<Arc<dyn Executor>>,
}

impl Executor for RoutedTasks {
    fn name(&self) -> &'static str {
        if self.other.is_some() {
            "task+other"
        } else {
            "task"
        }
    }

    fn submit(&self, op: &Operation) -> Submit {
        if op.kind == "task" {
            return self.task.submit(op);
        }
        match &self.other {
            Some(o) => o.submit(op),
            None => refuse(503, "executor_unavailable"),
        }
    }

    fn query(&self, operation_id: &str) -> Result<Lookup, String> {
        if self.task.holds(operation_id) {
            return self.task.query(operation_id);
        }
        match &self.other {
            Some(o) => o.query(operation_id),
            None => Ok(Lookup::Absent),
        }
    }

    fn cancel(&self, operation_id: &str) -> Result<(), String> {
        if self.task.holds(operation_id) {
            return self.task.cancel(operation_id);
        }
        match &self.other {
            Some(o) => o.cancel(operation_id),
            None => Ok(()),
        }
    }
}

/// The task executor from the environment, or `None` when `PLATFORM_TASK_CATALOG` is unset. A catalog without
/// a socket and a way to authorise jobs, or any bad setting, is an error: the worker refuses to start rather than
/// leave task requests to a fallback.
///
/// Two ways to authorise jobs, and never both. `PLATFORM_TASK_FASTENV_OPERATOR_SOCKET` with
/// `PLATFORM_TASK_FASTENV_PRINCIPAL` is the real server: each job runs under its own grant. A real server's
/// operator never issues a token that names every job, so no shared token exists to fall back to.
/// `PLATFORM_TASK_FASTENV_TOKEN_FILE` is one token for every job, for a provider that authorises nothing (the
/// fixture).
pub fn from_env(root: &Path) -> Result<Option<Arc<TaskExecutor>>, String> {
    let Ok(catalog) = std::env::var("PLATFORM_TASK_CATALOG") else {
        return Ok(None);
    };
    let text = fs::read_to_string(&catalog)
        .map_err(|e| format!("cannot read PLATFORM_TASK_CATALOG {catalog}: {e}"))?;
    let catalog = Catalog::parse(&text)?;
    let need = |name: &str| {
        std::env::var(name).map_err(|_| format!("{name} is required with PLATFORM_TASK_CATALOG"))
    };
    let socket = need("PLATFORM_TASK_FASTENV_SOCKET")?;
    let operator = std::env::var("PLATFORM_TASK_FASTENV_OPERATOR_SOCKET").ok();
    let token = std::env::var("PLATFORM_TASK_FASTENV_TOKEN_FILE").ok();
    let deployment = std::env::var("PLATFORM_TASK_FASTENV_DEPLOYMENT")
        .unwrap_or_else(|_| "platform-tasks".into());
    let session = session(root)?;
    let grace = match std::env::var("PLATFORM_TASK_DEADLINE_GRACE_SECS") {
        Err(_) => DEADLINE_GRACE_SECS,
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=300).contains(&n) => n,
            _ => {
                return Err(
                    "PLATFORM_TASK_DEADLINE_GRACE_SECS must be a whole number from 1 to 300".into(),
                )
            }
        },
    };
    #[cfg(debug_assertions)]
    let defeats = {
        use melt_runtime::native_job::JobDefeat;
        // DEFEAT HOOKS (test build only, `defeat.rs`).
        let mut d = Vec::new();
        if crate::defeat::on(crate::defeat::Hook::SkipCredentialReceiptCheck) {
            d.push(JobDefeat::SkipReceiptCheck);
        }
        if crate::defeat::on(crate::defeat::Hook::SkipReconnect) {
            d.push(JobDefeat::NoReconnect);
        }
        d
    };
    let mut exec = match (operator, token) {
        (Some(_), Some(_)) => {
            return Err("PLATFORM_TASK_FASTENV_OPERATOR_SOCKET and PLATFORM_TASK_FASTENV_TOKEN_FILE are both set: \
                 jobs run under their own grants or under one shared token, never both"
                .into())
        }
        (None, None) => {
            return Err("PLATFORM_TASK_FASTENV_OPERATOR_SOCKET is required with PLATFORM_TASK_CATALOG \
                 (PLATFORM_TASK_FASTENV_TOKEN_FILE is for a provider that authorises nothing)"
                .into())
        }
        (Some(operator), None) => {
            let principal = need("PLATFORM_TASK_FASTENV_PRINCIPAL")?;
            let grants = OperatorGrants::new(
                Path::new(&socket),
                Path::new(&operator),
                &principal,
                &deployment,
                &session,
                &root.join("tasks").join("grants"),
            );
            #[cfg(debug_assertions)]
            let grants = grants.with_defeats(defeats);
            TaskExecutor::granted(Arc::new(grants), root.to_path_buf(), catalog)
        }
        (None, Some(token)) => {
            let host =
                NativeJobs::connect(Path::new(&socket), Path::new(&token), &deployment, &session)?;
            #[cfg(debug_assertions)]
            for d in defeats {
                host.set_defeat(d);
            }
            TaskExecutor::new(Arc::new(host), root.to_path_buf(), catalog)
        }
    }
    .with_grace(grace);
    if let Ok(v) = std::env::var("PLATFORM_TASK_VOLUME_ROOT") {
        let v = PathBuf::from(v);
        if !v.is_absolute() || !v.is_dir() {
            return Err("PLATFORM_TASK_VOLUME_ROOT must be an existing absolute directory".into());
        }
        exec = exec.with_volume_root(v);
    }
    Ok(Some(Arc::new(exec)))
}

/// The session ID that request IDs derive from. It is made once and kept, so a restart resends the same
/// request IDs and the provider starts nothing twice.
fn session(root: &Path) -> Result<String, String> {
    let path = root.join("tasks").join("session");
    if let Ok(s) = fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if crate::registry::uuid_shape(&s).is_some() {
            return Ok(s);
        }
        return Err("the task session file is not a UUID".into());
    }
    let id = uuid::Uuid::new_v4().to_string();
    fs::create_dir_all(root.join("tasks")).map_err(|e| format!("task_store: {e}"))?;
    fs::write(&path, &id).map_err(|e| format!("task_store: {e}"))?;
    Ok(id)
}

/// The executor the dispatcher uses with tasks routed to `task`. The lease timeout the dispatcher checks is
/// the longer of the two.
pub fn executor(task: Option<Arc<TaskExecutor>>, other: Option<Configured>) -> Option<Configured> {
    let Some(task) = task else {
        return other;
    };
    let timeout = other
        .as_ref()
        .map(|(_, t)| *t)
        .unwrap_or(Duration::from_secs(10))
        .max(Duration::from_secs(10));
    Some((
        Arc::new(RoutedTasks {
            task,
            other: other.map(|(e, _)| e),
        }),
        timeout,
    ))
}

#[cfg(test)]
mod tests;
