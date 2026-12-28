//! The stores of compiled crates on this host, one per tenant, driven through ctl's `forge-rustc-cache` program
//! (forge plan §4.7).
//!
//! Every call here runs outside every job. The contract is the program's command line
//! (`ctl/docs/technical/rustc-cache.md`), because Platform links no ctl crate.
//!
//! ```text
//! <root>/<tenant>/store             the trunk-only store. Only the program writes entries into it. With
//!                                   `build_store.jobs` it is a link to the volume every job mounts read-only.
//! <root>/<tenant>/jobs/<build id>   one build's own store, which its job writes
//! <root>/<tenant>/builds/<id>.json  Platform's record of one build
//! <root>/<tenant>/trunk-job.json    the job that builds trunk now (`trunk_build.rs`)
//! <root>/<tenant>/meter.json        the storage meter's state (`src/billing.rs`)
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Program, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::build_cache::{live_commits, BuildStore, JobUse, StoragePrice, StoreStats};
use super::code::{CodeReader, MAX_ROWS};
use super::members::Command;
use super::queue::MergeQueue;
use super::tickets::{PlanStore, TicketState};
use super::trunk_build::TrunkJobs;
use super::{ForgeError, ProjectRef, RepoRef, ReposRoot};

/// The longest one call of the program may take. A warm-up copies whole crates.
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The most of the program's output that is kept.
const MAX_REPORT_BYTES: u64 = 1024 * 1024;
/// The most live commits one freeing pass names. Over it the pass refuses, because a cut list is a partial one.
const MAX_LIVE: usize = 1000;
/// The refusal of a build whose own store is not there once its job ended.
pub const JOB_STORE_REPLACED: &str = "forge_job_store_replaced";
/// The refusal of the program itself. It changed nothing.
pub const PROGRAM_REFUSED: &str = "forge_build_store_refused";
/// The size limit the program applies to a store that names none.
const PROGRAM_BUDGET: u64 = 32 << 30;

// Plan: platform-forge-build-store (forge plan §4.7 items 1, 2, 6, 7 and 9)
// Intent: Platform opens, closes, warms, sizes and frees a tenant's store, and a wrong answer costs a compile and
//         never serves a wrong artifact.
// Approach: the store belongs to one repository and its trunk, because the program binds it so. Platform writes its
//           own record of a build before it opens the build, so "this commit was never built" is a fact and not a
//           guess. The state is files beside the store and not tables: the schema may not change while the forge is
//           off, and a lost cache takes its records with it. Each tenant's store has one lock, and one worker process
//           owns the directory. A sweep waits for the lock. An agent's call never does: it is told to try again.
// Status: implemented. `tests/forge_tenants.rs` tests that `stats` and `set_budget` are about the caller's own store.
//         The rest is untested. Off until `build_store` is in the forge's configuration. The sweep
//         (`src/forge_store.rs`) binds and frees. `stats` and `set_budget` have routes. `trunk_build` opens, closes
//         and warms, only with `build_store.jobs`. A ticket's own builds are opened by nobody: flowd runs them, and it
//         reports none to Platform, so `free` calls their commits never built.
/// Where the stores are and the program that keeps them.
#[derive(Debug, Clone, PartialEq)]
pub struct StoreSettings {
    /// The absolute path of `forge-rustc-cache`.
    pub program: PathBuf,
    /// The absolute directory that holds every tenant's store.
    pub root: PathBuf,
    /// The largest budget an agent may set, and the budget of a store that has none.
    pub max_budget_bytes: u64,
    /// The time between two sweeps.
    pub sweep_every: Duration,
    /// The jobs that build trunk and so fill the store. `None` starts none, and the store stays as it is.
    pub jobs: Option<TrunkJobs>,
    /// PROTOTYPE ONLY: flowd runs the builds, with the store bound read-only by its step runtime. `None` is off.
    pub flowd_builds: Option<FlowdBuilds>,
}

/// `build_store.flowd_builds`: the builds that flowd's prototype step runtime runs with the store bound in
/// (`ctl/crates/flowd/src/build_store_mounts.rs`). flowd's `step_runtime.build_store.root` is this store's root as
/// flowd's host sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowdBuilds {
    /// How long after its last step an attempt's own store is counted and removed.
    pub settle_after: Duration,
    /// The projects with a plan service of their own whose trunk fills their tenant's store. The operator names them.
    pub projects: Vec<Uuid>,
}

/// The most builds the log of flowd's builds keeps.
const MAX_JOB_LOG: usize = 200;

/// What flowd writes beside an attempt's own store (`build_store_mounts::JobFile`).
#[derive(Debug, Deserialize)]
struct FlowdJobFile {
    execution_id: String,
    commit: String,
    #[serde(default)]
    warm: Option<String>,
    step_running: bool,
    last_step_ended_at: Option<u64>,
}

/// A build of trunk that waits for flowd, as flowd reads it (`build_store_mounts::WarmSlot`).
#[derive(Debug, Serialize)]
struct WarmSlot<'a> {
    workflow_version: &'a str,
    job_store: String,
}

/// The repository a tenant's store is filled from.
#[derive(Debug, Clone, Copy)]
pub struct StoreSource<'a> {
    pub repos: &'a ReposRoot,
    pub repo: &'a RepoRef,
    /// The full name of its trunk, as `code::Trunk::ref_name` gives it.
    pub trunk_ref: &'a str,
}

/// One build of one commit, before its job starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBuild {
    /// Letters, digits, `-` and `_`. Used once: a retry of a job is a new build.
    pub id: String,
    /// The full id of the commit the checkout holds.
    pub commit: String,
    /// The ticket the build is for. `None` for a build of trunk itself.
    pub ticket: Option<String>,
    /// The agent whose work the build is. The usage row of stored bytes names it.
    pub agent: Uuid,
    /// Where the build's own store is made, when that is in a volume the job mounts. `None` puts it under the root.
    pub job_store: Option<PathBuf>,
}

/// What a job of an opened build is given: `FORGE_RUSTC_CACHE_DIR` is `job_store`, `FORGE_RUSTC_CACHE_READ_ONLY_DIR`
/// is `shared_store`, read-only, and `FORGE_RUSTC_CACHE_COMMIT` is `commit`. A job that is given other values leaves
/// its build unsettled, and a build that is unsettled stops the freeing of what its commit uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedBuild {
    pub commit: String,
    pub job_store: PathBuf,
    pub shared_store: PathBuf,
}

/// Platform's record of one build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildRecord {
    commit: String,
    ticket: Option<String>,
    #[serde(with = "uuid_text")]
    agent: Uuid,
    /// `None` while the job may still run.
    end: Option<BuildEnd>,
    /// What the job's own store counted. The job reports it, so it is for display.
    hits: u64,
    misses: u64,
    /// The hits that came from the tenant's store. The rest came from the build's own store.
    #[serde(default)]
    borrowed: u64,
    /// The bytes its warm-up added to the tenant's store, and when. `None` until it warmed the store.
    warmed: Option<Warmed>,
    /// The build's own store, when it is not under the root.
    #[serde(default)]
    job_store: Option<PathBuf>,
}

/// A `Uuid` as text, because the crate's own serde support is not turned on here.
mod uuid_text {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    use uuid::Uuid;

    pub fn serialize<S: Serializer>(id: &Uuid, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(id)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Uuid, D::Error> {
        Uuid::parse_str(&String::deserialize(d)?).map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Warmed {
    added_bytes: u64,
    at_unix_secs: u64,
}

/// What a freeing pass did. `unknown` entries have a use nobody recorded, and only the budget removes those.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Freed {
    pub freed: u64,
    pub freed_bytes: u64,
    pub live: u64,
    pub unknown: u64,
}

#[derive(Deserialize)]
struct WarmReport {
    added_bytes: u64,
}

/// The trunk commit and every live commit, trunk among them. Only [`live_set`] makes one, and it makes a whole one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSet {
    trunk: String,
    all: BTreeSet<String>,
}

/// The live commits of a project whose repository fills the store: trunk, the head of every open ticket's branch,
/// every queued commit, and every candidate that has not landed. One source that cannot be read refuses the set.
pub fn live_set(
    code: &impl CodeReader,
    plan: &(impl PlanStore + MergeQueue),
    project: &ProjectRef,
    repo: &RepoRef,
) -> Result<LiveSet, ForgeError> {
    let over = || {
        ForgeError::failed(
            "forge_live_set_too_large",
            format!("a freeing pass names at most {MAX_LIVE} commits"),
        )
    };
    let mut open = plan.open_tickets(project)?;
    open.retain(|t| t.state != TicketState::Merged);
    let line = plan.line(project)?;
    let tickets: BTreeSet<&str> = open
        .iter()
        .map(|t| t.id.as_str())
        .chain(line.iter().map(|e| e.ticket.as_str()))
        .collect();
    if tickets.len() > MAX_LIVE {
        return Err(over());
    }
    let mut candidates = Vec::new();
    for ticket in tickets {
        if let Some(c) = plan.candidate(project, ticket)?.filter(|c| !c.landed) {
            candidates.push(c.trunk_oid);
            candidates.push(c.candidate_oid);
        }
    }
    // The repository is read after the plan, so a push made meanwhile is seen. A ticket whose branch is not in the
    // whole list of branches was never pushed and has no commit. Any other failure to read a head refuses.
    let mut branches = BTreeSet::new();
    let mut after: Option<String> = None;
    loop {
        let page = code.branches(repo, after.as_deref(), MAX_ROWS)?;
        branches.extend(page.rows.into_iter().map(|b| b.name));
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    let heads = open
        .iter()
        .filter(|t| branches.contains(&t.branch))
        .map(|t| code.head_oid(repo, &t.branch))
        .collect::<Result<Vec<String>, _>>()?;
    let trunk = code.trunk(repo)?;
    let all = live_commits(&trunk, &heads, &line, &candidates);
    if all.len() > MAX_LIVE {
        return Err(over());
    }
    Ok(LiveSet {
        trunk: trunk.oid,
        all,
    })
}

/// The lock of the store in `dir`: one change of it at a time. Two tenants' stores share nothing, and a change may wait
/// minutes for the program. A lock lives as long as the process, and there is one for each tenant.
fn lock_of(dir: &Path) -> &'static Mutex<()> {
    static LOCKS: Mutex<BTreeMap<PathBuf, &'static Mutex<()>>> = Mutex::new(BTreeMap::new());
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    locks
        .entry(dir.to_path_buf())
        .or_insert_with(|| Box::leak(Box::default()))
}

fn io(what: &Path) -> impl Fn(std::io::Error) -> ForgeError + '_ {
    move |e| ForgeError::failed("forge_build_store_io", format!("{}: {e}", what.display()))
}

/// Write `path` whole or not at all.
fn write_whole(path: &Path, bytes: &[u8]) -> Result<(), ForgeError> {
    let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let written = std::fs::File::create_new(&temp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written.map_err(io(path))
}

/// `None` when the file does not exist. A file that does not read is an error.
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, ForgeError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            ForgeError::failed(
                "forge_build_record_unreadable",
                format!("{}: {e}", path.display()),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io(path)(e)),
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), ForgeError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| ForgeError::failed("forge_build_store_io", e))?;
    write_whole(path, &bytes)
}

fn remove_tree(dir: &Path) -> Result<(), ForgeError> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io(dir)(e)),
        _ => Ok(()),
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether the program refused, and so changed nothing, or its outcome is unknown.
enum ProgramError {
    Refused(String),
    Unknown(String),
}

impl From<ProgramError> for ForgeError {
    fn from(e: ProgramError) -> ForgeError {
        match e {
            ProgramError::Refused(why) => ForgeError::failed(PROGRAM_REFUSED, why),
            ProgramError::Unknown(why) => ForgeError::failed("forge_build_store_program", why),
        }
    }
}

impl StoreSettings {
    /// The store of one tenant. The caller has authenticated the tenant.
    pub fn tenant(&self, tenant: Uuid) -> TenantStore<'_> {
        TenantStore {
            settings: self,
            dir: self.root.join(tenant.to_string()),
        }
    }

    /// Run the program and return what it printed. It gets no environment of Platform's but `PATH`, for `git`.
    fn run(&self, args: &[&str], paths: &[(&str, &Path)]) -> Result<String, ProgramError> {
        let unknown = |e: String| ProgramError::Unknown(format!("{}: {e}", args[0]));
        let mut program = Program::new(&self.program);
        program
            .env_clear()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(path) = std::env::var_os("PATH") {
            program.env("PATH", path);
        }
        for (name, path) in paths {
            // `stats` takes its store from the environment, and every other command from a flag.
            if name.starts_with("--") {
                program.arg(name).arg(path);
            } else {
                program.env(name, path);
            }
        }
        let mut child = program.spawn().map_err(|e| unknown(e.to_string()))?;
        fn drain(from: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
            std::thread::spawn(move || {
                let mut kept = Vec::new();
                if let Some(mut from) = from {
                    let _ = from.by_ref().take(MAX_REPORT_BYTES).read_to_end(&mut kept);
                    let _ = std::io::copy(&mut from, &mut std::io::sink());
                }
                String::from_utf8_lossy(&kept).trim().to_string()
            })
        }
        let (out, err) = (drain(child.stdout.take()), drain(child.stderr.take()));
        let deadline = Instant::now() + PROGRAM_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                ended => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(unknown(match ended {
                        Err(e) => e.to_string(),
                        _ => format!("no answer in {} s", PROGRAM_TIMEOUT.as_secs()),
                    }));
                }
            }
        };
        let (out, err) = (out.join(), err.join());
        match status.code() {
            Some(0) => out.map_err(|_| unknown("its output was lost".to_string())),
            Some(2 | 3) => Err(ProgramError::Refused(err.unwrap_or_default())),
            _ => Err(unknown(format!("{status}: {}", err.unwrap_or_default()))),
        }
    }

    /// Run a command that prints one JSON line.
    fn ask<T: DeserializeOwned>(
        &self,
        args: &[&str],
        paths: &[(&str, &Path)],
    ) -> Result<T, ProgramError> {
        let line = self.run(args, paths)?;
        serde_json::from_str(&line)
            .map_err(|e| ProgramError::Unknown(format!("{}: unreadable answer: {e}", args[0])))
    }

    fn stats_of(&self, store: &Path) -> Result<StoreStats, ForgeError> {
        StoreStats::parse(&self.run(&["stats"], &[("FORGE_RUSTC_CACHE_DIR", store)])?)
    }
}

/// One tenant's store on this host.
#[derive(Debug, Clone)]
pub struct TenantStore<'a> {
    settings: &'a StoreSettings,
    dir: PathBuf,
}

/// How a build ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuildEnd {
    Passed,
    Failed,
    /// Platform saw no job of it start, so the commit does not count as built and may have another build.
    NeverStarted,
}

/// A checked budget of a store nothing else is changing. The store stays held until this is written or dropped.
pub struct BudgetChange<'a> {
    store: TenantStore<'a>,
    bytes: u64,
    _held: MutexGuard<'static, ()>,
}

impl BudgetChange<'_> {
    pub fn write(self) -> Result<(), ForgeError> {
        self.store.write_budget(self.bytes)
    }
}

impl TenantStore<'_> {
    // The state is on disk and written whole, so a panic elsewhere left nothing half done.
    fn lock(&self) -> MutexGuard<'static, ()> {
        lock_of(&self.dir)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The lock, for a caller that may not wait for the program.
    fn try_lock(&self) -> Result<MutexGuard<'static, ()>, ForgeError> {
        match lock_of(&self.dir).try_lock() {
            Ok(held) => Ok(held),
            Err(TryLockError::Poisoned(p)) => Ok(p.into_inner()),
            Err(TryLockError::WouldBlock) => Err(ForgeError::failed(
                "forge_build_store_busy",
                "a build or a sweep is changing the store; send the call again later",
            )),
        }
    }

    fn store(&self) -> PathBuf {
        self.dir.join("store")
    }

    /// The path of the meter's state.
    pub fn meter_file(&self) -> PathBuf {
        self.dir.join("meter.json")
    }

    /// A build id is one plain path component, by the program's own rule.
    fn checked_id(id: &str) -> Result<(), ForgeError> {
        let plain = (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if plain {
            Ok(())
        } else {
            Err(ForgeError::failed(
                "forge_invalid_build_id",
                format!("{id:?}"),
            ))
        }
    }

    fn record_path(&self, id: &str) -> Result<PathBuf, ForgeError> {
        Self::checked_id(id)?;
        Ok(self.dir.join("builds").join(format!("{id}.json")))
    }

    /// The build's own store, as its record places it.
    fn job_store(&self, id: &str, placed: Option<&Path>) -> Result<PathBuf, ForgeError> {
        Self::checked_id(id)?;
        Ok(match placed {
            Some(path) => path.to_path_buf(),
            None => self.dir.join("jobs").join(id),
        })
    }

    /// The build's own store once its job ended. A job can replace a directory inside its volume with a link, and the
    /// program would then read another tenant's store.
    fn ended_job_store(&self, id: &str, record: &BuildRecord) -> Result<PathBuf, ForgeError> {
        let path = self.job_store(id, record.job_store.as_deref())?;
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            Ok(path)
        } else {
            Err(ForgeError::failed(
                JOB_STORE_REPLACED,
                format!("build {id} left no store of its own"),
            ))
        }
    }

    /// Whether trunk's own build of `commit` ever had a job. One job builds it, whatever came of that. A build that is
    /// open counts.
    pub fn has_trunk_build(&self, commit: &str) -> Result<bool, ForgeError> {
        Ok(self.records()?.values().any(|r| {
            r.ticket.is_none() && r.commit == commit && r.end != Some(BuildEnd::NeverStarted)
        }))
    }

    /// Whether the build `id` was opened.
    pub fn has_build(&self, id: &str) -> Result<bool, ForgeError> {
        Ok(read_json::<BuildRecord>(&self.record_path(id)?)?.is_some())
    }

    /// Whether the store is the volume the jobs mount.
    pub fn is_placed(&self) -> bool {
        self.store().is_symlink() && self.store().is_dir()
    }

    /// Make `volume`, a registered volume's directory, the tenant's store. A store that is a directory of its own is
    /// never moved into one: its entries would be served to jobs nobody said they were for.
    pub fn place(&self, volume: &Path) -> Result<(), ForgeError> {
        let _held = self.lock();
        std::fs::create_dir_all(&self.dir).map_err(io(&self.dir))?;
        let store = self.store();
        match std::fs::read_link(&store) {
            Ok(at) if at == volume => Ok(()),
            Ok(at) => Err(ForgeError::failed(
                "forge_store_in_another_volume",
                format!("{} is {}", store.display(), at.display()),
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::os::unix::fs::symlink(volume, &store).map_err(io(&store))
            }
            Err(_) => Err(ForgeError::failed(
                "forge_store_not_a_volume",
                format!(
                    "{} was made before build_store.jobs was set; remove it to start an empty one",
                    store.display()
                ),
            )),
        }
    }

    fn job_file(&self) -> PathBuf {
        self.dir.join("trunk-job.json")
    }

    /// The path of the running trunk job's token.
    pub fn job_token(&self) -> PathBuf {
        self.dir.join("trunk-job.token")
    }

    /// The state of the job that builds trunk. `None` when there is none.
    pub fn read_job<T: DeserializeOwned>(&self) -> Result<Option<T>, ForgeError> {
        read_json(&self.job_file())
    }

    pub fn write_job(&self, state: &impl Serialize) -> Result<(), ForgeError> {
        write_json(&self.job_file(), state)
    }

    pub fn clear_job(&self) -> Result<(), ForgeError> {
        let path = self.job_file();
        std::fs::remove_file(&path).map_err(io(&path))
    }

    fn record(&self, id: &str) -> Result<BuildRecord, ForgeError> {
        read_json(&self.record_path(id)?)?
            .ok_or_else(|| ForgeError::failed("forge_unknown_build", id))
    }

    /// Every record. One that does not read is an error, because a missing record would call a commit never built.
    fn records(&self) -> Result<BTreeMap<String, BuildRecord>, ForgeError> {
        let dir = self.dir.join("builds");
        let mut out = BTreeMap::new();
        for entry in std::fs::read_dir(&dir).map_err(io(&dir))? {
            let path = entry.map_err(io(&dir))?.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if let Some(record) = read_json(&path)? {
                out.insert(id.to_string(), record);
            }
        }
        Ok(out)
    }

    /// Whether the store is there. The program reports an absent store as an empty one, so every read asks first.
    fn require_store(&self) -> Result<(), ForgeError> {
        if self.store().is_dir() {
            Ok(())
        } else {
            Err(ForgeError::failed(
                "forge_build_store_not_opened",
                "this host holds no store for the tenant yet",
            ))
        }
    }

    /// Bind the store to `source`, making it on first use. The program refuses a store bound to anything else, so a
    /// tenant has one repository that fills its store.
    pub fn bind(&self, source: &StoreSource<'_>) -> Result<(), ForgeError> {
        let _held = self.lock();
        self.bound(source)
    }

    fn bound(&self, source: &StoreSource<'_>) -> Result<(), ForgeError> {
        let repository = source.repos.dir(source.repo)?;
        let store = self.store();
        if self.settings.jobs.is_some() && !self.is_placed() {
            // Made here, it would be a directory no job can mount.
            self.require_store()?;
        }
        for dir in [&store, &self.dir.join("jobs"), &self.dir.join("builds")] {
            std::fs::create_dir_all(dir).map_err(io(dir))?;
        }
        let bound = self.settings.ask::<Value>(
            &["make-trunk-only", "--trunk", source.trunk_ref],
            &[("--store", &store), ("--repository", &repository)],
        );
        if let Err(e) = bound {
            // Removed only when it is empty, so a store that was never bound is not shown as one that holds nothing.
            let _ = std::fs::remove_dir(&store);
            return Err(e.into());
        }
        // The program's own default may be over what the operator allows.
        if !store.join("budget").exists() {
            self.write_budget(self.settings.max_budget_bytes.min(PROGRAM_BUDGET))?;
        }
        Ok(())
    }

    fn write_budget(&self, bytes: u64) -> Result<(), ForgeError> {
        write_whole(
            &self.store().join("budget"),
            format!("{bytes}\n").as_bytes(),
        )
    }

    /// Open a build before its job starts. `checkout` is a clean checkout of `build.commit`.
    pub fn open_build(
        &self,
        source: &StoreSource<'_>,
        build: &NewBuild,
        checkout: &Path,
    ) -> Result<OpenedBuild, ForgeError> {
        let _held = self.lock();
        let (path, job_store) = (
            self.record_path(&build.id)?,
            self.job_store(&build.id, build.job_store.as_deref())?,
        );
        self.bound(source)?;
        if path.exists() {
            return Err(ForgeError::failed("forge_build_opened_before", &build.id));
        }
        let mut record = BuildRecord {
            commit: build.commit.clone(),
            ticket: build.ticket.clone(),
            agent: build.agent,
            end: None,
            hits: 0,
            misses: 0,
            borrowed: 0,
            warmed: None,
            job_store: build.job_store.clone(),
        };
        write_json(&path, &record)?;
        #[derive(Deserialize)]
        struct Opened {
            commit: String,
        }
        let opened: Opened = match self.settings.ask(
            &["open-build", "--id", &build.id],
            &[
                ("--store", &self.store()),
                ("--checkout", checkout),
                ("--job-store", &job_store),
            ],
        ) {
            Ok(opened) => opened,
            Err(e) => {
                // A refusal opened nothing, so no build ran. After any other failure the record stays.
                if matches!(e, ProgramError::Refused(_)) {
                    std::fs::remove_file(&path).map_err(io(&path))?;
                }
                return Err(e.into());
            }
        };
        if opened.commit != build.commit {
            // The program recorded the commit the checkout holds, so Platform's record must name it too.
            let detail = format!("the checkout holds {}, not {}", opened.commit, build.commit);
            record.commit = opened.commit;
            write_json(&path, &record)?;
            return Err(ForgeError::failed("forge_build_of_another_commit", detail));
        }
        Ok(OpenedBuild {
            commit: opened.commit,
            job_store,
            shared_store: self.store(),
        })
    }

    /// Close a build once nothing of its job is alive. Every opened build is closed, a failed one too. A repeat with
    /// the same outcome is allowed.
    pub fn close_build(&self, id: &str, end: BuildEnd) -> Result<(), ForgeError> {
        let _held = self.lock();
        self.require_store()?;
        let mut record = self.record(id)?;
        if record.end == Some(end) {
            return Ok(());
        }
        let job_store = self.ended_job_store(id, &record)?;
        let passed = end == BuildEnd::Passed;
        // The program knows two outcomes, and a build with no job used nothing.
        let outcome = if passed { "passed" } else { "failed" };
        self.settings.ask::<Value>(
            &["close-build", "--id", id, "--outcome", outcome],
            &[("--store", &self.store())],
        )?;
        // The tenant's store logs no use, so a job's hits and misses are in the job's own store.
        let counted = self.settings.stats_of(&job_store)?;
        (record.hits, record.misses) = (counted.hits, counted.misses);
        record.borrowed = counted.read_only_hits;
        record.end = Some(end);
        write_json(&self.record_path(id)?, &record)?;
        if !passed {
            // Only a passed build may warm the store.
            remove_tree(&job_store)?;
        }
        Ok(())
    }

    /// Copy a landed build's crates into the tenant's store and return the bytes that added. The program refuses any
    /// build that did not pass and any commit trunk does not name now. Stored bytes are metered, so this needs the
    /// price: nothing runs unbilled (`platform/docs/billing.md`).
    pub fn warm(&self, id: &str, _price: &StoragePrice) -> Result<u64, ForgeError> {
        let _held = self.lock();
        self.require_store()?;
        let mut record = self.record(id)?;
        if let Some(warmed) = record.warmed {
            return Ok(warmed.added_bytes);
        }
        let job_store = self.ended_job_store(id, &record)?;
        let report: WarmReport = self
            .settings
            .ask(&["warm", "--id", id], &[("--store", &self.store())])?;
        record.warmed = Some(Warmed {
            added_bytes: report.added_bytes,
            at_unix_secs: unix_secs(),
        });
        write_json(&self.record_path(id)?, &record)?;
        remove_tree(&job_store)?;
        Ok(report.added_bytes)
    }

    /// Free what no live commit uses. `live` runs under the lock, so no build opens between the reading of the live
    /// set and the pass. An error from it frees nothing.
    pub fn free(
        &self,
        live: impl FnOnce() -> Result<LiveSet, ForgeError>,
    ) -> Result<Freed, ForgeError> {
        let _held = self.lock();
        self.require_store()?;
        let live = live()?;
        let records = self.records()?;
        let built: BTreeSet<&str> = records.values().map(|r| r.commit.as_str()).collect();
        let mut args = vec!["free", "--trunk", &live.trunk];
        for commit in live.all.iter().filter(|c| **c != live.trunk) {
            // The program treats a ticket's and a candidate's commit alike.
            args.push(if built.contains(commit.as_str()) {
                "--ticket"
            } else {
                "--never-built"
            });
            args.push(commit);
        }
        let freed = self.settings.ask(&args, &[("--store", &self.store())])?;
        // A closed build of a commit that is no longer live can never warm the store.
        for (id, record) in &records {
            if record.end.is_some() && !live.all.contains(&record.commit) {
                // One in a volume goes with the volume.
                if record.job_store.is_none() {
                    remove_tree(&self.job_store(id, None)?)?;
                }
            }
        }
        Ok(freed)
    }

    /// What the store holds. `hits` and `misses` are the sums its closed builds reported.
    pub fn stats(&self) -> Result<StoreStats, ForgeError> {
        self.require_store()?;
        let mut stats = self.settings.stats_of(&self.store())?;
        let records = self.records()?;
        stats.hits = records
            .values()
            .map(|r| r.hits)
            .fold(0, u64::saturating_add);
        stats.misses = records
            .values()
            .map(|r| r.misses)
            .fold(0, u64::saturating_add);
        let mut by_ticket = BTreeMap::<String, u64>::new();
        for r in records.values() {
            if let (Some(ticket), Some(warmed)) = (&r.ticket, r.warmed) {
                let sum = by_ticket.entry(ticket.clone()).or_default();
                *sum = sum.saturating_add(warmed.added_bytes);
            }
        }
        // The builds flowd ran: what each ticket's landing added, and what its jobs borrowed.
        stats.jobs = self.flowd_jobs()?;
        for job in &stats.jobs {
            if let (Some(ticket), Some(added)) = (&job.ticket, job.added_bytes) {
                let sum = by_ticket.entry(ticket.clone()).or_default();
                *sum = sum.saturating_add(added);
            }
            if job.kind == "job" {
                stats.hits = stats
                    .hits
                    .saturating_add(job.borrowed)
                    .saturating_add(job.own_hits);
                stats.misses = stats.misses.saturating_add(job.compiled);
            }
        }
        stats.budget_bytes = std::fs::read_to_string(self.store().join("budget"))
            .ok()
            .and_then(|text| text.trim().parse().ok());
        // No ticket's build reached this store, and an empty map would say that tickets added nothing.
        let names_a_ticket = records.values().any(|r| r.ticket.is_some())
            || stats.jobs.iter().any(|j| j.ticket.is_some());
        stats.bytes_added_by_ticket = names_a_ticket.then_some(by_ticket);
        Ok(stats)
    }

    // Plan: forge build checklist, "Next, in order", item 3 (forge plan §4.7 items 4, 5 and 9)
    // Intent: every build flowd ran with the store is counted and its own store removed, and one build of trunk
    //         may fill the store through the program's own `warm`.
    // Approach: flowd's step runtime owns `flowd-jobs/` and reads `warm/`. Platform reads the first and writes the
    //           second, outside every job. The log is one bounded file beside the store.
    // Status: prototype only, compile only, untested. It ran on the forge demo on 23 December 2026.
    fn job_log(&self) -> PathBuf {
        self.dir.join("flowd-jobs.json")
    }

    /// The newest builds flowd ran, newest first.
    pub fn flowd_jobs(&self) -> Result<Vec<JobUse>, ForgeError> {
        Ok(read_json(&self.job_log())?.unwrap_or_default())
    }

    fn log_job(&self, job: JobUse) -> Result<(), ForgeError> {
        let mut jobs = self.flowd_jobs()?;
        jobs.insert(0, job);
        jobs.truncate(MAX_JOB_LOG);
        write_json(&self.job_log(), &jobs)
    }

    /// Count and remove the own store of every attempt whose last step ended `after` ago. `ticket_of` names the open
    /// ticket of a commit. An attempt that filled a warm slot left its store to [`Self::warm`], so only its folder goes.
    pub fn settle_flowd_jobs(
        &self,
        after: Duration,
        ticket_of: &dyn Fn(&str) -> Option<String>,
    ) -> Result<usize, ForgeError> {
        let _held = self.lock();
        let dir = self.dir.join("flowd-jobs");
        let Ok(found) = std::fs::read_dir(&dir) else {
            return Ok(0);
        };
        let mut settled = 0;
        for entry in found.flatten().take(MAX_ROWS) {
            let folder = entry.path();
            let Some(job) = read_json::<FlowdJobFile>(&folder.join("job.json"))? else {
                continue;
            };
            let ended = job.last_step_ended_at.unwrap_or(u64::MAX);
            if job.step_running || unix_secs().saturating_sub(after.as_secs()) < ended {
                continue;
            }
            let own = folder.join("store");
            // A folder the job made a link is not followed: the program would read another store.
            if job.warm.is_none() && std::fs::symlink_metadata(&own).is_ok_and(|m| m.is_dir()) {
                let counted = self.settings.stats_of(&own)?;
                let borrowed = counted.read_only_hits;
                self.log_job(JobUse {
                    id: job.execution_id,
                    ticket: ticket_of(&job.commit),
                    commit: job.commit,
                    kind: "job".to_string(),
                    borrowed,
                    own_hits: counted.hits.saturating_sub(borrowed),
                    compiled: counted.misses,
                    own_bytes: counted.bytes,
                    added_bytes: None,
                    at_unix_secs: ended,
                })?;
            }
            remove_tree(&folder)?;
            settled += 1;
        }
        Ok(settled)
    }

    /// A clean checkout of `commit` beside the store, for [`Self::open_build`]. The caller removes it.
    pub fn scratch_checkout(
        &self,
        source: &StoreSource<'_>,
        id: &str,
        commit: &str,
    ) -> Result<PathBuf, ForgeError> {
        Self::checked_id(id)?;
        Self::checked_id(commit)?;
        let repository = source.repos.dir(source.repo)?;
        let dir = self.dir.join("checkouts");
        std::fs::create_dir_all(&dir).map_err(io(&dir))?;
        let checkout = dir.join(id);
        remove_tree(&checkout)?;
        let git = |args: &[&std::ffi::OsStr]| -> Result<(), ForgeError> {
            let out = Program::new("git")
                .args(args)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| ForgeError::failed("forge_build_store_io", format!("git: {e}")))?;
            if out.status.success() {
                Ok(())
            } else {
                Err(ForgeError::failed(
                    "forge_build_checkout_failed",
                    String::from_utf8_lossy(&out.stderr)
                        .chars()
                        .take(400)
                        .collect::<String>(),
                ))
            }
        };
        let os = std::ffi::OsStr::new;
        git(&[
            os("clone"),
            os("--quiet"),
            os("--shared"),
            os("--no-checkout"),
            repository.as_os_str(),
            checkout.as_os_str(),
        ])?;
        git(&[
            os("-C"),
            checkout.as_os_str(),
            os("checkout"),
            os("--quiet"),
            os("--detach"),
            os(commit),
        ])?;
        Ok(checkout)
    }

    /// Offer the opened build `id` of trunk's `commit` to flowd: the first attempt of that commit and that workflow
    /// version writes the build's own store.
    pub fn offer_warm_slot(
        &self,
        commit: &str,
        workflow_version: &str,
        id: &str,
    ) -> Result<(), ForgeError> {
        Self::checked_id(id)?;
        Self::checked_id(commit)?;
        let dir = self.dir.join("warm");
        std::fs::create_dir_all(&dir).map_err(io(&dir))?;
        let _ = std::fs::remove_file(dir.join(format!("{commit}.claimed")));
        write_json(
            &dir.join(format!("{commit}.json")),
            &WarmSlot {
                workflow_version,
                job_store: format!("jobs/{id}"),
            },
        )
    }

    /// Take the offer back. The execution that took it, when one did.
    pub fn close_warm_slot(&self, commit: &str) -> Result<Option<String>, ForgeError> {
        Self::checked_id(commit)?;
        let dir = self.dir.join("warm");
        let claim = dir.join(format!("{commit}.claimed"));
        let taken = std::fs::read_to_string(&claim).ok();
        for file in [dir.join(format!("{commit}.json")), claim] {
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(&file)(e)),
                _ => {}
            }
        }
        Ok(taken)
    }

    /// Log a settled build of trunk, with what its warm-up added and the ticket whose landing made the commit.
    pub fn log_trunk_build(
        &self,
        id: &str,
        ticket: Option<String>,
        added_bytes: Option<u64>,
    ) -> Result<(), ForgeError> {
        let _held = self.lock();
        let record = self.record(id)?;
        self.log_job(JobUse {
            id: id.to_string(),
            commit: record.commit,
            kind: "trunk".to_string(),
            ticket,
            borrowed: record.borrowed,
            own_hits: record.hits.saturating_sub(record.borrowed),
            compiled: record.misses,
            own_bytes: 0,
            added_bytes,
            at_unix_secs: unix_secs(),
        })
    }

    /// The agent whose build last warmed the store. `None` when no build did.
    pub fn last_warmed_by(&self) -> Result<Option<Uuid>, ForgeError> {
        Ok(self
            .records()?
            .into_values()
            .filter_map(|r| Some((r.warmed?.at_unix_secs, r.agent)))
            .max()
            .map(|(_, agent)| agent))
    }

    /// Read the meter's state. `None` before the first sample.
    pub fn read_meter<T: DeserializeOwned>(&self) -> Result<Option<T>, ForgeError> {
        read_json(&self.meter_file())
    }

    /// Replace the meter's state.
    pub fn write_meter(&self, state: &impl Serialize) -> Result<(), ForgeError> {
        write_json(&self.meter_file(), state)
    }
}

impl StoreSettings {
    /// Hold the tenant's store for a new budget, and check that it can be set. The caller records the change, then
    /// writes it. A store that is being changed refuses with `forge_build_store_busy` and is not waited for.
    ///
    /// The program applies a budget when it next warms the store, so a smaller one frees nothing before that.
    pub fn begin_budget(&self, by: &Command, bytes: u64) -> Result<BudgetChange<'_>, ForgeError> {
        if bytes == 0 || bytes > self.max_budget_bytes {
            return Err(ForgeError::failed(
                "forge_build_store_budget_invalid",
                format!("bytes must be 1 to {}", self.max_budget_bytes),
            ));
        }
        let store = self.tenant(by.tenant());
        let held = store.try_lock()?;
        store.require_store()?;
        Ok(BudgetChange {
            store,
            bytes,
            _held: held,
        })
    }
}

impl BuildStore for StoreSettings {
    fn stats(&self, tenant: Uuid) -> Result<StoreStats, ForgeError> {
        self.tenant(tenant).stats()
    }

    fn set_budget(&self, by: &Command, bytes: u64) -> Result<(), ForgeError> {
        self.begin_budget(by, bytes)?.write()
    }
}
