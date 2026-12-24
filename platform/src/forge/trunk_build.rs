//! The job that builds trunk's commit and so fills a tenant's store of compiled crates (forge plan §4.7 items 1 to 5).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command as Program, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use melt_runtime::forge_jobs::{
    ForgeJobRole, ForgeVolumes, MountDirs, PlannedForgeJob, StepReadRecords, StepReads,
    VolumeBudget,
};
use melt_runtime::native_job::{
    GrantError, JobExit, JobGrantClient, JobHost, JobObservation, JobPhase, JobSpec, NativeJobs,
    SourceMount,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::build_cache::{
    cache_volumes, start, warm_job_id, CacheBudgets, JobCache, BUILD_PATH, STORE_PATH,
};
use super::build_store::{BuildEnd, NewBuild, StoreSource, TenantStore};
use super::ci_memory::{Check, CheckKind};
use super::{ForgeError, RepoRef};

/// Where the job sees the checkout, read-only.
pub const SOURCE_PATH: &str = "/work/source";
/// The build's own store and cargo's folders, in the build volume.
const JOB_STORE: &str = "rustc-store";
const TARGET: &str = "target";
const CARGO_HOME: &str = "cargo-home";
/// The variables Platform sets in the job. The operator's own environment names none of them.
const OURS: [&str; 7] = [
    "RUSTC_WRAPPER",
    "FORGE_RUSTC_CACHE_DIR",
    "FORGE_RUSTC_CACHE_READ_ONLY_DIR",
    "FORGE_RUSTC_CACHE_COMMIT",
    "CARGO_TARGET_DIR",
    "CARGO_HOME",
    "CARGO_INCREMENTAL",
];
/// The name of this installation to the runtime. Job ids are random, so no two jobs share a request.
const SESSION: &str = "platform-forge-trunk-build";
/// How long past its deadline a job may live before Platform stops it itself.
const GRACE_SECS: u64 = 30;
/// How long a token outlives that, to read the end of the job.
const TOKEN_SLACK_SECS: u64 = 120;
/// The length of a UUID with its hyphens. FastEnv's `grant-job` takes no job name but its recorded prefix and one.
const UUID_LEN: usize = 36;
/// The longest deadline. The operator's socket issues no token for over an hour.
pub const MAX_DEADLINE_SECS: u64 = 3600 - GRACE_SECS - TOKEN_SLACK_SECS;

// Plan: platform-forge-build-store and melt-runtime-forge-jobs (forge plan §4.7 items 1 to 5, §4.9 step 9)
// Intent: a customer's later builds borrow what trunk compiled, and no job ever writes the store they borrow from.
// Approach: a clean checkout of trunk's commit goes into a volume of its own. One FastEnv job builds it, through Melt,
//           with the tenant's store mounted read-only and a store of its own in its build volume. Once the job has
//           ended, ctl's program copies the entries over, outside every job. The state of the one job is a file, so a
//           restart of the worker finds it and settles it. A commit has one job, whatever came of it. A build whose job
//           Platform never saw start is closed as that, and the commit gets another build later.
// Status: implemented, compile only, untested. Off until the forge's configuration has `build_store.jobs`. The caller is
//         `src/forge_store.rs`. The job is advisory: it makes no check green. It is served by a profile no recorded run
//         has proven, and the image must hold the wrapper and the toolchain.
/// How a trunk build runs. The operator decides all of it.
#[derive(Debug, Clone, PartialEq)]
pub struct TrunkJobs {
    /// FastEnv's service socket, and its operator socket, which issues tokens and registers volumes.
    pub socket: PathBuf,
    pub operator_socket: PathBuf,
    /// Platform's name in the operator's controller record.
    pub principal: String,
    pub deployment: String,
    /// The start of every job name, exactly as that record's `job_prefix` has it.
    pub job_prefix: String,
    /// The start of every volume name, one of that record's `volume_prefixes`.
    pub volume_prefix: String,
    pub image_repository: String,
    pub image_digest: String,
    pub profile: String,
    /// The build. It starts in the image's own directory, so it changes to [`SOURCE_PATH`].
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub egress: Vec<String>,
    /// The path of `forge-rustc-cache` in the image.
    pub wrapper: String,
    pub memory_bytes: u64,
    pub cpus: f64,
    pub pids: u64,
    pub disk_bytes: u64,
    pub deadline_secs: u64,
    pub store: VolumeBudget,
    pub build: VolumeBudget,
    pub source: VolumeBudget,
    /// Record which files of the checkout each build reads. `None` records nothing.
    pub step_reads: Option<StepReadSettings>,
}

// Plan: fastenv-step-read-record and platform-forge-ci-memory (forge plan §4.6)
// Intent: CI memory learns from a real run which files a check that is no Rust test reads.
// Approach: the build of trunk is the one job Platform submits through Melt, so its record starts there: after the job is
//           planned and before it is submitted. It ends when the job's exit was seen, and it is kept under the job's
//           incarnation, with the commit it is about beside it. `ci_memory::forecast` reads it for a ticket's change.
// Status: implemented, compile only, untested. Off until `build_store.jobs.step_reads`. Today every record it keeps is
//         incomplete: a build reads the tenant's store and starts with its own store folder in the build volume, and
//         FastEnv can pin only an empty mount. An incomplete record names its gaps, and then the check counts as
//         reached. A restart of the worker loses the record of the build under way. A CI run of flowd's has no record.
/// Where the records of trunk's builds are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepReadSettings {
    /// An absolute folder of Platform's own. Each tenant has a folder in it.
    pub dir: PathBuf,
    /// A person's word that the build needs no clock, no random number and no other ambient input. Without it no record
    /// is complete.
    pub declared_deterministic: bool,
}

/// The step a trunk build's record is about. The job has this one step.
const STEP: &str = "trunk-build";

/// The newest kept record of a tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LastReads {
    commit: String,
    incarnation: String,
}

/// The newest record of a tenant's trunk builds, as CI memory asks about it.
pub struct LastBuild {
    /// The commit the build ran on.
    pub commit: String,
    pub check: Check,
    pub records: StepReadRecords,
}

/// The records of the builds under way, by build. They live with the worker's thread.
#[derive(Default)]
pub struct RunningReads(BTreeMap<String, StepReads>);

impl StepReadSettings {
    fn folder(&self, tenant: Uuid) -> PathBuf {
        self.dir.join(tenant.to_string())
    }

    fn pointer(&self, tenant: Uuid) -> PathBuf {
        self.folder(tenant).join("last-trunk-build")
    }

    /// The newest record of `tenant`. `None` when no build of trunk left one that can be read.
    pub fn last(&self, tenant: Uuid) -> Option<LastBuild> {
        let text = std::fs::read(self.pointer(tenant)).ok()?;
        let last: LastReads = serde_json::from_slice(&text).ok()?;
        Some(LastBuild {
            commit: last.commit,
            check: Check {
                step_id: STEP.to_string(),
                kind: CheckKind::Command,
                last_incarnation: Some(last.incarnation),
            },
            records: StepReadRecords::new(self.folder(tenant)),
        })
    }

    /// Start the record of a planned build. A build runs without one just as well.
    fn begin(&self, dirs: &MountDirs, planned: &PlannedForgeJob) -> Option<StepReads> {
        StepReads::begin_planned(dirs, STEP, planned, self.declared_deterministic)
            .map_err(|e| {
                eprintln!(
                    "forge: no read record of this trunk build: {}: {}",
                    e.code, e.message
                )
            })
            .ok()
    }

    /// Keep the record of the build of `commit`, and drop the one before it.
    fn keep(
        &self,
        tenant: Uuid,
        commit: &str,
        incarnation: &str,
        reads: StepReads,
        seen: &JobObservation,
    ) -> Result<(), String> {
        let before = self.last(tenant).and_then(|l| l.check.last_incarnation);
        let records = StepReadRecords::new(self.folder(tenant));
        let said =
            |e: melt_runtime::forge_jobs::ForgeJobRefusal| format!("{}: {}", e.code, e.message);
        records
            .save(incarnation, &reads.finish(seen))
            .map_err(said)?;
        let last = LastReads {
            commit: commit.to_string(),
            incarnation: incarnation.to_string(),
        };
        let (path, part) = (
            self.pointer(tenant),
            self.folder(tenant).join("last-trunk-build.part"),
        );
        serde_json::to_vec(&last)
            .map_err(std::io::Error::from)
            .and_then(|text| std::fs::write(&part, text))
            .and_then(|()| std::fs::rename(&part, &path))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        match before.filter(|b| b != incarnation) {
            Some(before) => records.forget(&before, STEP).map_err(said),
            None => Ok(()),
        }
    }
}

/// The one trunk build of a tenant that is under way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrunkBuild {
    pub id: String,
    pub commit: String,
    /// The agent whose work trunk's commit is, as text.
    pub agent: String,
    /// The hold on the tenant's balance.
    pub reservation: Option<String>,
    /// Set once the runtime took the job.
    started: Option<Started>,
    /// When the job's token ends. Set before one is asked for.
    token_ends: Option<u64>,
    /// How the build ended. `None` while the job may still run.
    pub end: Option<BuildEnd>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Started {
    incarnation: String,
    deadline: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn volume_refused(e: GrantError) -> ForgeError {
    ForgeError::failed("forge_cache_volume_refused", e)
}

fn runtime(e: impl std::fmt::Display) -> ForgeError {
    ForgeError::failed("forge_job_runtime_unavailable", e)
}

impl TrunkBuild {
    pub fn agent(&self) -> Result<Uuid, ForgeError> {
        Uuid::parse_str(&self.agent)
            .map_err(|e| ForgeError::failed("forge_build_record_unreadable", e))
    }
}

impl TrunkJobs {
    /// What is wrong with the settings, before anything uses them.
    pub fn check(&self) -> Result<(), String> {
        let label = |s: &str, max: usize| {
            (1..=max).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        };
        if !self.socket.is_absolute() || !self.operator_socket.is_absolute() {
            return Err("socket and operator_socket must be absolute paths".to_string());
        }
        if !label(&self.principal, 64) || !label(&self.deployment, 64) {
            return Err("principal and deployment must be 1 to 64 of [A-Za-z0-9_-]".to_string());
        }
        // A job name is the prefix and a UUID of 36 characters, and it has at most 64.
        if !label(&self.job_prefix, 64 - UUID_LEN) {
            return Err(format!(
                "job_prefix must be 1 to {} of [A-Za-z0-9_-]",
                64 - UUID_LEN
            ));
        }
        if !label(&self.volume_prefix, 32) {
            return Err("volume_prefix must be 1 to 32 of [A-Za-z0-9_-]".to_string());
        }
        let digest = self.image_digest.strip_prefix("sha256:");
        if self.image_repository.is_empty()
            || !digest.is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(
                "the image needs a repository and a digest of sha256: and 64 hex characters"
                    .to_string(),
            );
        }
        if self.command.is_empty() || !self.wrapper.starts_with('/') {
            return Err(
                "command must not be empty, and wrapper must be an absolute path".to_string(),
            );
        }
        if let Some(ours) = OURS.iter().find(|name| self.env.contains_key(**name)) {
            return Err(format!("env must not set {ours}: Platform sets it"));
        }
        if self.memory_bytes == 0
            || !(self.cpus.is_finite() && self.cpus > 0.0)
            || self.pids == 0
            || self.disk_bytes == 0
        {
            return Err("memory_bytes, cpus, pids and disk_bytes must be over 0".to_string());
        }
        if self
            .step_reads
            .as_ref()
            .is_some_and(|r| !r.dir.is_absolute())
        {
            return Err("step_reads.dir must be an absolute path".to_string());
        }
        if !(1..=MAX_DEADLINE_SECS).contains(&self.deadline_secs) {
            return Err(format!("deadline_secs must be 1 to {MAX_DEADLINE_SECS}"));
        }
        if [self.store, self.build, self.source]
            .iter()
            .any(|b| b.bytes == 0 || b.inodes == 0)
        {
            return Err("every volume needs bytes and inodes over 0".to_string());
        }
        Ok(())
    }

    /// How long a build may hold the tenant's balance, from before its start until after its warm-up.
    pub fn lease_secs(&self) -> u64 {
        self.deadline_secs + GRACE_SECS + TOKEN_SLACK_SECS + 3600
    }

    fn client(&self) -> JobGrantClient {
        JobGrantClient::new(&self.operator_socket, &self.principal)
    }

    fn source(&self, id: &str) -> SourceMount {
        SourceMount {
            volume: format!("{}source-{id}", self.volume_prefix),
            path: SOURCE_PATH.to_string(),
        }
    }

    /// Make the tenant's store the volume that every job mounts read-only. Nothing else is asked of the runtime.
    pub fn place_store(&self, store: &TenantStore<'_>, tenant: Uuid) -> Result<(), ForgeError> {
        if store.is_placed() {
            return Ok(());
        }
        let volumes = cache_volumes(&self.volume_prefix, tenant, "none");
        let made = ForgeVolumes::new(&self.client(), &self.deployment)
            .register_store(&volumes.store, &warm_job_id(tenant), self.store)
            .map_err(volume_refused)?;
        store.place(&made.data_dir)
    }

    /// The record of a new build, before anything of it exists. The caller stores it first.
    pub fn new_build(&self, commit: &str, agent: Uuid) -> TrunkBuild {
        TrunkBuild {
            id: format!("{}{}", self.job_prefix, Uuid::new_v4()),
            commit: commit.to_string(),
            agent: agent.to_string(),
            reservation: None,
            started: None,
            token_ends: None,
            end: None,
        }
    }

    /// Check trunk's commit out into a volume of the build's own. After a failure the caller settles the build.
    pub fn prepare(
        &self,
        source: &StoreSource<'_>,
        build: &TrunkBuild,
    ) -> Result<PathBuf, ForgeError> {
        let volume = ForgeVolumes::new(&self.client(), &self.deployment)
            .register_source(&self.source(&build.id), &build.id, self.source)
            .map_err(volume_refused)?;
        checkout(
            &source.repos.dir(source.repo)?,
            source.trunk_ref,
            &build.commit,
            &volume.data_dir,
        )?;
        Ok(volume.data_dir)
    }

    /// Open the build and start its job. After a failure the caller settles the build: the job may have started.
    pub fn launch(
        &self,
        store: &TenantStore<'_>,
        source: &StoreSource<'_>,
        checkout: &Path,
        build: &mut TrunkBuild,
        running: &mut RunningReads,
    ) -> Result<(), ForgeError> {
        let RepoRef { tenant, .. } = source.repo;
        let client = self.client();
        let cache = JobCache::register(
            &ForgeVolumes::new(&client, &self.deployment),
            &self.volume_prefix,
            *tenant,
            ForgeJobRole::TrunkBuild,
            &build.id,
            CacheBudgets {
                store: self.store,
                build: self.build,
            },
        )?;
        store.open_build(
            source,
            &NewBuild {
                id: build.id.clone(),
                commit: build.commit.clone(),
                ticket: None,
                agent: build.agent()?,
                job_store: Some(cache.build_dir.join(JOB_STORE)),
            },
            checkout,
        )?;
        let source_mount = self.source(&build.id);
        let names = cache_volumes(&self.volume_prefix, *tenant, &build.id);
        let mounted = [
            names.store.volume,
            names.build.volume,
            source_mount.volume.clone(),
        ];
        let lives = self.deadline_secs + GRACE_SECS + TOKEN_SLACK_SECS;
        build.token_ends = Some(now() + lives);
        store.write_job(build)?;
        client
            .grant_with_volumes(&build.id, lives, &mounted, &store.job_token())
            .map_err(|e| ForgeError::failed("forge_job_token_refused", e))?;
        let jobs = self.connect(store)?;
        let planned = cache
            .plan(&jobs, self.spec(build, source_mount))
            .map_err(|refusals| {
                let all: Vec<String> = refusals.iter().map(ToString::to_string).collect();
                ForgeError::failed("forge_job_refused", all.join("; "))
            })?;
        let dirs = MountDirs {
            source: checkout.to_path_buf(),
            store: cache.store_dir.clone(),
            build: cache.build_dir.clone(),
            output: None,
        };
        // It watches before the job can read. A build that is not submitted drops it.
        let reads = self
            .step_reads
            .as_ref()
            .and_then(|r| r.begin(&dirs, &planned));
        let began = start(&jobs, &planned)?;
        if let Some(reads) = reads {
            running.0.insert(build.id.clone(), reads);
        }
        build.started = Some(Started {
            incarnation: began.incarnation,
            deadline: now() + self.deadline_secs,
        });
        store.write_job(build)
    }

    fn connect(&self, store: &TenantStore<'_>) -> Result<NativeJobs, ForgeError> {
        NativeJobs::connect(&self.socket, &store.job_token(), &self.deployment, SESSION)
            .map_err(runtime)
    }

    fn spec(&self, build: &TrunkBuild, source: SourceMount) -> JobSpec {
        let ours = [
            self.wrapper.clone(),
            format!("{BUILD_PATH}/{JOB_STORE}"),
            STORE_PATH.to_string(),
            build.commit.clone(),
            format!("{BUILD_PATH}/{TARGET}"),
            format!("{BUILD_PATH}/{CARGO_HOME}"),
            // An incremental compile stores nothing.
            "0".to_string(),
        ];
        let mut env = self.env.clone();
        env.extend(OURS.iter().map(ToString::to_string).zip(ours));
        JobSpec {
            id: build.id.clone(),
            image_repository: self.image_repository.clone(),
            image_digest: self.image_digest.clone(),
            command: self.command.clone(),
            env,
            profile: self.profile.clone(),
            credentials_mode: "none".to_string(),
            egress: self.egress.clone(),
            memory_bytes: self.memory_bytes,
            cpus: Some(self.cpus),
            pids: Some(self.pids),
            disk_bytes: Some(self.disk_bytes),
            wall_clock_secs: self.deadline_secs,
            source_mount: Some(source),
            output_mount: None,
            broker_mount: None,
            image_user: None,
        }
    }

    /// How the build ended, once nothing of its job is alive. `None` while something may be. A job Platform never saw
    /// start, or that lives past its deadline, is stopped, and its build did not pass.
    pub fn ended(
        &self,
        store: &TenantStore<'_>,
        tenant: Uuid,
        build: &TrunkBuild,
        running: &mut RunningReads,
    ) -> Result<Option<BuildEnd>, ForgeError> {
        // What a build that did not pass was. Platform saw its job start, or it did not.
        let not_passed = match build.started {
            Some(_) => BuildEnd::Failed,
            None => BuildEnd::NeverStarted,
        };
        // No token was written, so no job was ever asked for. Past the token's end the runtime's own deadline has
        // ended the job, and the volumes are not deleted while anything still holds them.
        if !store.job_token().exists() || build.token_ends.is_none_or(|end| now() >= end) {
            // Nobody saw the job's exit, so its record is no record.
            running.0.remove(&build.id);
            return Ok(Some(not_passed));
        }
        let jobs = self.connect(store)?;
        let seen = jobs.observe(&build.id).map_err(runtime)?;
        if !seen.alive() {
            if let (Some(settings), Some(reads), Some(started)) = (
                &self.step_reads,
                running.0.remove(&build.id),
                &build.started,
            ) {
                if seen.incarnation.as_deref() == Some(started.incarnation.as_str()) {
                    // A record that is not kept is a missing record. It never decides how the build ended.
                    if let Err(why) =
                        settings.keep(tenant, &build.commit, &started.incarnation, reads, &seen)
                    {
                        eprintln!(
                            "forge: the read record of build {} is not kept: {why}",
                            build.id
                        );
                    }
                }
            }
            let passed = build.started.is_some()
                && seen.phase == JobPhase::Exited
                && seen.exit == Some(JobExit::Code(0));
            return Ok(Some(if passed { BuildEnd::Passed } else { not_passed }));
        }
        let overdue = build
            .started
            .as_ref()
            .is_none_or(|s| now() > s.deadline + GRACE_SECS);
        if let (true, Some(incarnation)) = (overdue, &seen.incarnation) {
            jobs.stop(&build.id, incarnation, 5).map_err(runtime)?;
        }
        Ok(None)
    }

    /// Remove what is left of an ended job: its container's record, its volumes and its token. A repeat is harmless.
    pub fn clean(
        &self,
        store: &TenantStore<'_>,
        tenant: Uuid,
        build: &TrunkBuild,
    ) -> Result<(), ForgeError> {
        let token = store.job_token();
        if let (true, Some(started)) = (token.exists(), &build.started) {
            // The runtime may have removed it already, and a volume it still holds is refused below.
            if let Ok(jobs) = self.connect(store) {
                let _ = jobs.remove_ended(&build.id, &started.incarnation);
            }
        }
        let client = self.client();
        let volumes = ForgeVolumes::new(&client, &self.deployment);
        let build_folder = cache_volumes(&self.volume_prefix, tenant, &build.id).build;
        for released in [
            volumes.release_build(&build_folder),
            volumes.release_source(&self.source(&build.id)),
        ] {
            match released {
                Err(GrantError::Refused(why)) if why.contains("unknown-volume") => {}
                other => other.map_err(|e| ForgeError::failed("forge_build_volume_kept", e))?,
            }
        }
        if token.exists() {
            client.revoke(&build.id).map_err(runtime)?;
            std::fs::remove_file(&token).map_err(runtime)?;
        }
        Ok(())
    }
}

/// A clean checkout of `commit`, which `trunk_ref` of the bare `repository` names now. It holds that commit's history
/// only, and no configuration of the host's.
fn checkout(
    repository: &Path,
    trunk_ref: &str,
    commit: &str,
    into: &Path,
) -> Result<(), ForgeError> {
    let git = |args: &[&dyn AsRef<std::ffi::OsStr>]| {
        let mut cmd = Program::new("git");
        cmd.env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .arg("-C")
            .arg(into)
            .args(["-c", "core.hooksPath=/dev/null"])
            .stdin(Stdio::null());
        if let Some(path) = std::env::var_os("PATH") {
            cmd.env("PATH", path);
        }
        for arg in args {
            cmd.arg(arg.as_ref());
        }
        let failed = |why: String| ForgeError::failed("forge_checkout_failed", why);
        let out = cmd.output().map_err(|e| failed(e.to_string()))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(failed(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ))
        }
    };
    git(&[&"init", &"--quiet"])?;
    git(&[
        &"fetch",
        &"--quiet",
        &"--no-tags",
        &"--depth=1",
        &repository,
        &trunk_ref,
    ])?;
    let fetched = git(&[&"rev-parse", &"--verify", &"FETCH_HEAD^{commit}"])?;
    if fetched != commit {
        return Err(ForgeError::failed(
            "forge_trunk_moved",
            format!("trunk is {fetched} now, not {commit}"),
        ));
    }
    git(&[&"checkout", &"--quiet", &"--detach", &commit])?;
    Ok(())
}
