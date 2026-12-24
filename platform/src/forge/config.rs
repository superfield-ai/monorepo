//! The one runtime setting that turns the forge on.
//!
//! `PLATFORM_FORGE_CONFIG` names a JSON file. With the variable unset the forge is off: the executable registers no
//! forge route, lists no forge operation in its catalog and answers every forge path as it answers any unknown one.
//! The API and its worker both read the file once at start. A file that cannot be read or is wrong in any part stops
//! them, so a mistake never leaves a half-configured forge. A change needs a restart.
//!
//! ```json
//! {
//!   "plan_timeout_secs": 30,
//!   "symbol_selection": false,
//!   "build_store": {
//!     "program": "/opt/superfield/bin/forge-rustc-cache",
//!     "root": "/srv/platform-build-store",
//!     "max_budget_bytes": 34359738368,
//!     "sweep_secs": 3600,
//!     "jobs": {
//!       "socket": "/srv/fastenv/service.sock",
//!       "operator_socket": "/srv/fastenv/operator.sock",
//!       "principal": "platform",
//!       "deployment": "platform-forge",
//!       "job_prefix": "trunk-",
//!       "volume_prefix": "forge-",
//!       "image_repository": "registry.example/rust-ci",
//!       "image_digest": "sha256:<64 hex>",
//!       "command": ["sh", "-c", "cd /work/source && cargo build --locked --workspace"],
//!       "egress": ["crates-io"],
//!       "wrapper": "/usr/local/bin/forge-rustc-cache",
//!       "memory_bytes": 8589934592,
//!       "cpus": 4.0,
//!       "pids": 4096,
//!       "disk_bytes": 1073741824,
//!       "deadline_secs": 1800,
//!       "store_volume": { "bytes": 42949672960, "inodes": 4000000 },
//!       "build_volume": { "bytes": 21474836480, "inodes": 1000000 },
//!       "source_volume": { "bytes": 2147483648, "inodes": 200000 }
//!     }
//!   },
//!   "project_plans": {
//!     "program": "/usr/bin/forgectl-hosted-plan",
//!     "forgectl": "/usr/bin/forgectl",
//!     "root": "/data/forge-plans",
//!     "ports": { "first": 27100, "count": 32 }
//!   },
//!   "pages": { "root": "/data/forge-pages" },
//!   "projects": [
//!     {
//!       "project": "3f0c2b1e-8a43-4f6e-9f57-0c6b7f1f2a10",
//!       "repository": "app",
//!       "plan": "http://127.0.0.1:7071",
//!       "plan_credential_file": "/srv/platform-secrets/app-plan",
//!       "landing_workflow": "sha256:<the version whose green lands a candidate>",
//!       "one_run": true,
//!       "runs_queue": true,
//!       "parks_failed_runs": true,
//!       "readers": ["<the pairing address of a paired browser>"],
//!       "prototype_only_accept_unprotected_flowd_receipt": false,
//!       "fills_build_store": true
//!     }
//!   ]
//! }
//! ```
//!
//! `plan_credential_file` names a file with the secret that `forgectl-hosted-plan --credential-file` wants. Without it
//! Platform shows none, and the program has to be started without one too.
//!
//! `runs_queue` lets the worker compose the ticket at the head of the line and file its CI run, which the ticket's tenant
//! pays for. Without it nothing happens to a line but what an agent asks.
//!
//! `one_run` tells the plan service which flowd attempt made a candidate green, so that the service can check that very
//! attempt and the candidate need not run a second time for it. The service has to be started with `--landing-workflow`
//! and has to know the field. Without it the service asks flowd's run ledger, as before.
//!
//! `parks_failed_runs` needs `runs_queue`. A ticket at the head whose run failed then leaves the line, when flowd itself
//! tells the plan service that a check failed. Without it such a ticket keeps the head until its agent acts.
//!
//! `reuse_decided_in` says where the owner's decision is written that a reused result may stand for a run in this project.
//! Platform then takes flowd's reuse receipt (`flowd.reuse-receipt.v1`) for a member's run of the pinned gate. flowd
//! needs its own approval record before it signs one. Without the field every such run runs. The queue's run and a
//! landing never take one. No such decision exists today (`docs/engineering-strategy.md`, "Enforce stays off").
//!
//! `prototype_only_accept_unprotected_flowd_receipt` is for the prototype only (forge prototype plan, owner decisions 12
//! and 14) and is no product setting. With it the project takes a receipt whose flowd is not protected. The key must
//! still be trusted, and the signature, the age, the project, the commit, the workflow and the policy are still
//! checked. A green or a landing made that way is recorded and shown as unprotected. Without the field it is refused.
//!
//! `project_plans` is optional (forge prototype plan, owner decision 15). With it a project that `projects` does not
//! name gets a plan service of its own on its first forge call: this worker makes its checkout and its plan store under
//! `root`, and starts one `forgectl-hosted-plan` for it on a port of `ports` (`project_plans.rs`). Such a project has
//! its tickets and its queue. It has no flowd, so it registers no workflow, runs no queue of its own and lands nothing.
//! Without the field a project the file does not name is refused, as before.
//!
//! `project_plans.sharp` is optional (forge prototype plan section 4.5, checklist "Next, in order" item 1):
//! `{ "program": "/usr/bin/sharp", "gate_by_queue_run": true }`. With it every plan service this worker starts composes
//! its candidates with Sharp (`forgectl-hosted-plan --sharp`). Without it plain Git composes. Sharp's compile gate runs a
//! ticket's code, so it runs only in the sandbox launcher that `check_sandbox` names, and Sharp refuses a tree that has a
//! gate without one. `gate_by_queue_run` says instead that flowd's run of the candidate is the gate: Sharp runs none,
//! and it needs `project_plans.flowd`. The two exclude each other.
//!
//! `pages` is optional (forge prototype plan, owner decision 22). With it an agent sets a project's look and one board
//! through the `pages` operations, the fixed pages carry the look and a BOARD tab, and `/projects/<id>/board` exists
//! (`views.rs`). `root` is an absolute directory that exists, inside the data volume, outside `repos`, `snapshots` and
//! `artifacts`. Each project gets `<root>/<tenant id>/<project id>/`. Without the field the eight `pages` operations
//! answer `forge_pages_off`, the catalog lists none of them, the board path is an unknown path, and every fixed page
//! is the page it was before.
//!
//! `build_store` is optional. Without it no store is made, read, freed or metered. A project with `fills_build_store`
//! is the one whose repository's trunk fills its tenant's store, and a tenant has at most one.
//!
//! `build_store.jobs` is optional too. With it Platform builds each new commit of trunk once, in one FastEnv job, and
//! copies what it compiled into the store (`trunk_build.rs`). Without it no job starts. The runtime serves one
//! organization per host, and the image must hold the folders `/work/source`, `/work/target` and `/cache/rustc-store`
//! unless the runtime's operator set `ci.make_mount_points`. Only one project may then have `fills_build_store`.
//! `job_prefix` is exactly the `job_prefix` of the principal's controller record in FastEnv, at most 28 characters: a job
//! name is that prefix and a UUID. `volume_prefix` starts with one of that record's `volume_prefixes`.
//! `profile` is `native-worker` and `env` is empty when the file does not say.
//!
//! `build_store.flowd_builds` is optional and for the prototype only:
//! `{ "settle_after_secs": 30, "projects": ["<project id>"] }`. `projects` names projects with a plan service of their
//! own (`project_plans`) whose trunk fills their tenant's store. A project of the file uses `fills_build_store`. With it flowd's
//! prototype step runtime runs every build, with the store bound read-only and a store of the attempt's own
//! (`ctl/crates/flowd/src/build_store_mounts.rs`), and the worker files one run of the landing workflow for each new
//! commit of trunk, whose own store alone is copied into the tenant's store. `jobs` and `flowd_builds` exclude each other.
//!
//! `build_store.jobs.step_reads` is optional: `{ "dir": "/abs/folder", "declared_deterministic": false }`. With it the
//! worker records which files of the checkout each build of trunk reads, and `ci.memory` forecasts from the newest
//! record. The forecast lets nothing skip. `declared_deterministic` is a person's word that the build needs no clock and
//! no random number.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use melt_runtime::forge_jobs::VolumeBudget;
use serde::Deserialize;
use uuid::Uuid;

use super::build_store::StoreSettings;
use super::members::{BrowserRole, ReaderGrant};
use super::plan_client::HostedPlanClient;
use super::project_plans::{PlanPrograms, ProjectPlans};
use super::trunk_build::{StepReadSettings, TrunkJobs};
use super::views::PagesStore;
use super::workflows::WorkflowDigest;
use super::ReposRoot;
use super::{Component, ForgeError, ProjectRef, Unsupported};
use std::sync::Arc;

/// The setting. It names a file, and that file holds no secret. It may name files that do.
pub const CONFIG_ENV: &str = "PLATFORM_FORGE_CONFIG";
/// The settings the API hands its worker for the forge.
pub const WORKER_ENV: &[&str] = &[CONFIG_ENV];

/// How long one call to a plan service may take when the file does not say.
const DEFAULT_PLAN_TIMEOUT_SECS: u64 = 30;
/// The longest a file may ask for.
const MAX_PLAN_TIMEOUT_SECS: u64 = 300;
/// The time between two sweeps of the build stores when the file does not say. It is also the longest a file may ask
/// for, because the storage meter samples once an hour and bills no hour it missed.
const DEFAULT_SWEEP_SECS: u64 = 3600;
/// The largest file.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
/// The length of a pairing address (`pairing.rs`, `ADDRESS_LEN`).
const ADDRESS_LEN: usize = 43;

// Plan: every platform-forge-* feature with a route; platform-forge-tickets for the plan service;
//       platform-forge-project-reader-role for the grants
// Intent: an operator turns the forge on for one host, says which plan service holds each project's plan, and names
//         the browsers that may read a project. Without the file nothing changes.
// Approach: one file, checked whole. ctl's adapter serves one project per program, so each project names its own loopback
//           address, and the file with that program's secret when it wants one. Reader grants are listed here and
//           not in a table, because the forge may not change the schema while it is off. A later feature that needs
//           a setting adds a field with a default to `File` or `FileProject`.
// Status: implemented, compile only, untested. A grant is live only while the browser is still paired, which
//         `src/forge_worker.rs` checks on each request. The list is optional: a paired browser of the project's
//         tenant reads the project without it (`members::ReaderGrant::for_team_member`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    plan_timeout_secs: Option<u64>,
    /// Whether an agent's read of a change's checks runs Sharp's symbol selection. It compiles the change in Sharp's
    /// sandbox for up to five minutes. Off unless the file says so.
    #[serde(default)]
    symbol_selection: bool,
    #[serde(default)]
    projects: Vec<FileProject>,
    #[serde(default)]
    build_store: Option<FileBuildStore>,
    /// A plan service for every project the file does not name. Off without it.
    #[serde(default)]
    project_plans: Option<FileProjectPlans>,
    /// Agent-styled pages and the board (owner decision 22). Off without it.
    #[serde(default)]
    pages: Option<FilePages>,
}

/// `pages`: where page documents and board entries are kept.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePages {
    root: String,
}

/// `project_plans`: the programs, the folder and the ports of the plan services this worker starts.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileProjectPlans {
    program: PathBuf,
    forgectl: PathBuf,
    root: PathBuf,
    ports: FilePorts,
    /// The deployment's flowd, for every plan service this worker starts (owner decision 21). Absent connects none.
    #[serde(default)]
    flowd: Option<FilePlanFlowd>,
    /// Sharp composes the candidates of every plan service this worker starts. Absent leaves plain Git.
    #[serde(default)]
    sharp: Option<FilePlanSharp>,
}

/// `project_plans.sharp`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePlanSharp {
    program: PathBuf,
    #[serde(default)]
    gate_by_queue_run: bool,
    #[serde(default)]
    check_sandbox: Option<PathBuf>,
}

/// `project_plans.flowd`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePlanFlowd {
    endpoint: String,
    installation: String,
    trust_file: PathBuf,
    parent_credential_file: PathBuf,
    #[serde(default)]
    tls_domain: Option<String>,
    admissions_dir: PathBuf,
    landing_receipt_keys: String,
    /// PROTOTYPE ONLY, as the field of the same name of a project.
    #[serde(default)]
    prototype_only_accept_unprotected_flowd_receipt: bool,
    /// What a step runs in here, for the guide: the image, the shell, the network. The operator's words.
    #[serde(default)]
    runner_note: Option<String>,
    /// flowd's Unix socket as a plan service sees it, for the gate of a landing.
    #[serde(default)]
    gate_socket: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePorts {
    first: u16,
    count: u16,
}

/// The stores of compiled crates on this host (`build_store.rs`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileBuildStore {
    /// The absolute path of ctl's `forge-rustc-cache`.
    program: PathBuf,
    /// An absolute directory that exists. No job may reach it.
    root: PathBuf,
    /// The most bytes one tenant's store may be set to hold.
    max_budget_bytes: u64,
    #[serde(default)]
    sweep_secs: Option<u64>,
    #[serde(default)]
    jobs: Option<FileTrunkJobs>,
    /// PROTOTYPE ONLY: `{ "settle_after_secs": 30 }`. flowd's prototype step runtime runs the builds.
    #[serde(default)]
    flowd_builds: Option<FileFlowdBuilds>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileFlowdBuilds {
    settle_after_secs: u64,
    /// Projects that are not in `projects` above and have a plan service of their own (`project_plans`).
    #[serde(default)]
    projects: Vec<String>,
}

/// The jobs that build trunk (`trunk_build.rs`).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileTrunkJobs {
    socket: PathBuf,
    operator_socket: PathBuf,
    principal: String,
    deployment: String,
    job_prefix: String,
    volume_prefix: String,
    image_repository: String,
    image_digest: String,
    #[serde(default = "native_worker")]
    profile: String,
    command: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Endpoints the runtime's operator declared. Empty means no network.
    #[serde(default)]
    egress: Vec<String>,
    wrapper: String,
    memory_bytes: u64,
    cpus: f64,
    pids: u64,
    disk_bytes: u64,
    deadline_secs: u64,
    store_volume: FileVolume,
    build_volume: FileVolume,
    source_volume: FileVolume,
    #[serde(default)]
    step_reads: Option<FileStepReads>,
}

/// A record of the files each trunk build reads.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileStepReads {
    dir: PathBuf,
    #[serde(default)]
    declared_deterministic: bool,
}

fn native_worker() -> String {
    "native-worker".to_string()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileVolume {
    bytes: u64,
    inodes: u64,
}

impl From<FileVolume> for VolumeBudget {
    fn from(v: FileVolume) -> Self {
        VolumeBudget {
            bytes: v.bytes,
            inodes: v.inodes,
        }
    }
}

impl FileTrunkJobs {
    fn checked(self, max_store_bytes: u64) -> Result<TrunkJobs, String> {
        let jobs = TrunkJobs {
            socket: self.socket,
            operator_socket: self.operator_socket,
            principal: self.principal,
            deployment: self.deployment,
            job_prefix: self.job_prefix,
            volume_prefix: self.volume_prefix,
            image_repository: self.image_repository,
            image_digest: self.image_digest,
            profile: self.profile,
            command: self.command,
            env: self.env,
            egress: self.egress,
            wrapper: self.wrapper,
            memory_bytes: self.memory_bytes,
            cpus: self.cpus,
            pids: self.pids,
            disk_bytes: self.disk_bytes,
            deadline_secs: self.deadline_secs,
            store: self.store_volume.into(),
            build: self.build_volume.into(),
            source: self.source_volume.into(),
            step_reads: self.step_reads.map(|r| StepReadSettings {
                dir: r.dir,
                declared_deterministic: r.declared_deterministic,
            }),
        };
        jobs.check()
            .map_err(|why| format!("build_store.jobs: {why}"))?;
        // The program frees down to the budget only after it copied a build in.
        if jobs.store.bytes <= max_store_bytes {
            return Err(
                "build_store.jobs.store_volume must hold more than build_store.max_budget_bytes"
                    .to_string(),
            );
        }
        Ok(jobs)
    }
}

impl FileBuildStore {
    fn checked(self) -> Result<StoreSettings, String> {
        if !self.program.is_absolute() || !self.program.is_file() {
            return Err("build_store.program must be the absolute path of a file".to_string());
        }
        if !self.root.is_absolute() || !self.root.is_dir() {
            return Err("build_store.root must be an absolute directory that exists".to_string());
        }
        if self.max_budget_bytes == 0 {
            return Err("build_store.max_budget_bytes must be over 0".to_string());
        }
        let sweep = self.sweep_secs.unwrap_or(DEFAULT_SWEEP_SECS);
        if !(60..=DEFAULT_SWEEP_SECS).contains(&sweep) {
            return Err(format!(
                "build_store.sweep_secs must be 60 to {DEFAULT_SWEEP_SECS}"
            ));
        }
        let jobs = self
            .jobs
            .map(|jobs| jobs.checked(self.max_budget_bytes))
            .transpose()?;
        if jobs.is_some() && self.flowd_builds.is_some() {
            return Err("build_store takes one of jobs and flowd_builds".to_string());
        }
        let flowd_builds = match self.flowd_builds {
            Some(f) if !(5..=3600).contains(&f.settle_after_secs) => {
                return Err(
                    "build_store.flowd_builds.settle_after_secs must be 5 to 3600".to_string(),
                );
            }
            Some(f) => Some(super::build_store::FlowdBuilds {
                settle_after: Duration::from_secs(f.settle_after_secs),
                projects: f
                    .projects
                    .iter()
                    .map(|id| {
                        Uuid::parse_str(id).map_err(|_| {
                            format!("build_store.flowd_builds.projects: {id:?} is no project id")
                        })
                    })
                    .collect::<Result<_, _>>()?,
            }),
            None => None,
        };
        Ok(StoreSettings {
            flowd_builds,
            jobs,
            program: self.program,
            root: self.root,
            max_budget_bytes: self.max_budget_bytes,
            sweep_every: Duration::from_secs(sweep),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileProject {
    /// The project's id.
    project: String,
    /// The repository whose branches the project's tickets name.
    repository: String,
    /// The loopback address of the project's `forgectl-hosted-plan`.
    #[serde(default)]
    plan: Option<String>,
    /// An absolute path. The file holds the secret that program wants.
    #[serde(default)]
    plan_credential_file: Option<PathBuf>,
    /// The registered workflow whose green lands a candidate. An agent may register any workflow, so the operator
    /// names the one trunk needs. Without it nothing lands.
    #[serde(default)]
    landing_workflow: Option<String>,
    /// Whether the worker composes and tests the head of the project's line (`src/forge_queue.rs`).
    #[serde(default)]
    runs_queue: bool,
    /// Whether a call about a run names flowd's attempt, so that one run serves both checks.
    #[serde(default)]
    one_run: bool,
    /// Whether a failed run takes its ticket out of the line.
    #[serde(default)]
    parks_failed_runs: bool,
    /// Where the owner's decision is written that a reused result may stand for a run. Off without it.
    #[serde(default)]
    reuse_decided_in: Option<String>,
    /// The pairing addresses of the browsers that may read the project.
    #[serde(default)]
    readers: Vec<String>,
    // PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14). Not a product setting: PRD P5 and
    // "CI runs and flowd receipts" rule 3 stand for the product. Off unless the file says true.
    /// Whether this project takes a receipt that a flowd which is not protected signed (the `developer` profile).
    /// Every other receipt check stays. Such a green and such a landing are recorded and shown as unprotected.
    #[serde(default)]
    prototype_only_accept_unprotected_flowd_receipt: bool,
    /// Whether the trunk of this project's repository fills the tenant's build store.
    #[serde(default)]
    fills_build_store: bool,
}

/// What the file says about one project.
#[derive(Debug)]
struct ProjectConfig {
    repository: String,
    plan: Option<Arc<HostedPlanClient>>,
    landing_workflow: Option<WorkflowDigest>,
    runs_queue: bool,
    parks_failed_runs: bool,
    takes_reuse: bool,
    readers: Vec<String>,
    fills_build_store: bool,
    /// PROTOTYPE ONLY: see `FileProject::prototype_only_accept_unprotected_flowd_receipt`.
    prototype_unprotected_receipt: bool,
}

/// The forge's configuration. Holding one means the forge is on. It says nothing about a tenant: a project's tenant
/// comes from the database.
#[derive(Debug)]
pub struct ForgeConfig {
    symbol_selection: bool,
    projects: BTreeMap<Uuid, ProjectConfig>,
    build_store: Option<StoreSettings>,
    /// The plan services of the projects the file does not name (owner decision 15). `None` is off.
    project_plans: Option<ProjectPlans>,
    /// The page documents and board entries (owner decision 22). `None` is off.
    pages: Option<PagesStore>,
}

impl ForgeConfig {
    /// The configuration, or `None` when the setting is absent.
    pub fn from_env() -> Result<Option<ForgeConfig>, String> {
        let Some(path) = std::env::var_os(CONFIG_ENV) else {
            return Ok(None);
        };
        let named = |why: String| format!("{CONFIG_ENV}: {why}");
        if path.is_empty() {
            return Err(named("it is set and names no file".to_string()));
        }
        let path = Path::new(&path);
        let size = std::fs::metadata(path)
            .map_err(|e| named(format!("{}: {e}", path.display())))?
            .len();
        if size > MAX_CONFIG_BYTES {
            return Err(named(format!("the file is over {MAX_CONFIG_BYTES} bytes")));
        }
        let text =
            std::fs::read_to_string(path).map_err(|e| named(format!("{}: {e}", path.display())))?;
        ForgeConfig::parse(&text).map(Some).map_err(named)
    }

    /// Check a file whole.
    pub fn parse(text: &str) -> Result<ForgeConfig, String> {
        let file: File = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let secs = file.plan_timeout_secs.unwrap_or(DEFAULT_PLAN_TIMEOUT_SECS);
        if !(1..=MAX_PLAN_TIMEOUT_SECS).contains(&secs) {
            return Err(format!(
                "plan_timeout_secs must be 1 to {MAX_PLAN_TIMEOUT_SECS}"
            ));
        }
        let build_store = file.build_store.map(FileBuildStore::checked).transpose()?;
        let mut projects = BTreeMap::new();
        let mut services = BTreeMap::new();
        for entry in file.projects {
            let id = Uuid::parse_str(&entry.project)
                .map_err(|_| format!("{:?} is not a project id", entry.project))?;
            if entry.repository.is_empty() {
                return Err(format!("project {id} names no repository"));
            }
            if let Some(file) = &entry.plan_credential_file {
                if entry.plan.is_none() || !file.is_absolute() {
                    return Err(format!(
                        "project {id}: plan_credential_file needs a plan and an absolute path"
                    ));
                }
            }
            let plan = match &entry.plan {
                None => None,
                Some(base) => {
                    // One program serves one project, so a shared address is a mistake in one of them.
                    if let Some(other) = services.insert(base.clone(), id) {
                        return Err(format!("projects {other} and {id} name one plan service"));
                    }
                    Some(Arc::new(
                        HostedPlanClient::new(
                            base,
                            Duration::from_secs(secs),
                            entry.plan_credential_file.clone(),
                        )
                        .map_err(|e| format!("project {id}: {e}"))?
                        .naming_attempts(entry.one_run),
                    ))
                }
            };
            let address = |a: &String| {
                a.len() == ADDRESS_LEN
                    && a.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            };
            if !entry.readers.iter().all(address) {
                return Err(format!(
                    "project {id} lists a reader that is not a pairing address"
                ));
            }
            let landing_workflow = match &entry.landing_workflow {
                None => None,
                Some(text) => Some(WorkflowDigest::parse(text).ok_or_else(|| {
                    format!("project {id}: landing_workflow is not a workflow version")
                })?),
            };
            if entry.runs_queue && (plan.is_none() || landing_workflow.is_none()) {
                return Err(format!(
                    "project {id} runs its queue, so it needs a plan and a landing_workflow"
                ));
            }
            if entry.one_run && (plan.is_none() || landing_workflow.is_none()) {
                return Err(format!(
                    "project {id} has one_run, so it needs a plan and a landing_workflow"
                ));
            }
            if entry.parks_failed_runs && !entry.runs_queue {
                return Err(format!(
                    "project {id} parks failed runs, so it needs runs_queue"
                ));
            }
            if entry
                .reuse_decided_in
                .as_ref()
                .is_some_and(|at| at.trim().is_empty())
            {
                return Err(format!(
                    "project {id}: reuse_decided_in must say where the owner's decision is written"
                ));
            }
            if entry.fills_build_store && (build_store.is_none() || plan.is_none()) {
                // The plan service names the open tickets, and without them nothing may be freed.
                return Err(format!(
                    "project {id} fills the build store, so it needs build_store and a plan"
                ));
            }
            let config = ProjectConfig {
                repository: entry.repository,
                plan,
                landing_workflow,
                runs_queue: entry.runs_queue,
                parks_failed_runs: entry.parks_failed_runs,
                takes_reuse: entry.reuse_decided_in.is_some(),
                readers: entry.readers,
                fills_build_store: entry.fills_build_store,
                prototype_unprotected_receipt: entry
                    .prototype_only_accept_unprotected_flowd_receipt,
            };
            if projects.insert(id, config).is_some() {
                return Err(format!("project {id} appears twice"));
            }
        }
        let filled = projects.values().filter(|p| p.fills_build_store).count();
        if filled > 1 && build_store.as_ref().is_some_and(|s| s.jobs.is_some()) {
            return Err(
                "build_store.jobs serves one organization, so one project may fill the build store"
                    .to_string(),
            );
        }
        let project_plans = match file.project_plans {
            None => None,
            Some(p) => {
                let settings = PlanPrograms {
                    program: p.program,
                    forgectl: p.forgectl,
                    root: p.root,
                    first_port: p.ports.first,
                    ports: p.ports.count,
                    timeout: Duration::from_secs(secs),
                    flowd: p.flowd.map(|f| super::project_plans::PlanFlowd {
                        endpoint: f.endpoint,
                        installation: f.installation,
                        trust_file: f.trust_file,
                        parent_credential_file: f.parent_credential_file,
                        tls_domain: f.tls_domain,
                        admissions_dir: f.admissions_dir,
                        landing_receipt_keys: f.landing_receipt_keys,
                        prototype_unprotected_receipt: f
                            .prototype_only_accept_unprotected_flowd_receipt,
                        runner_note: f.runner_note,
                        gate_socket: f.gate_socket,
                    }),
                    sharp: p.sharp.map(|s| super::project_plans::PlanSharp {
                        program: s.program,
                        gate_by_queue_run: s.gate_by_queue_run,
                        check_sandbox: s.check_sandbox,
                    }),
                };
                settings.check()?;
                Some(ProjectPlans::new(settings))
            }
        };
        let pages = file
            .pages
            .map(|p| PagesStore::checked(&p.root))
            .transpose()?;
        Ok(ForgeConfig {
            symbol_selection: file.symbol_selection,
            projects,
            build_store,
            project_plans,
            pages,
        })
    }

    /// The store of page documents and board entries, when the file has a `pages` block (owner decision 22).
    pub fn pages(&self) -> Option<&PagesStore> {
        self.pages.as_ref()
    }

    /// The build stores of this host. Without the setting every store call refuses.
    pub fn build_store(&self) -> Result<&StoreSettings, ForgeError> {
        self.build_store
            .as_ref()
            .ok_or_else(super::build_cache::unbuilt)
    }

    /// The projects whose line the worker composes and tests: the ones the file marks, and every project with a plan
    /// service of its own whose agent chose a landing workflow (owner decision 21). The second part is read from disk at
    /// each call, so a project joins with no restart.
    pub fn queue_projects(&self) -> Vec<Uuid> {
        let mut out: Vec<Uuid> = self
            .projects
            .iter()
            .filter(|(_, p)| p.runs_queue)
            .map(|(id, _)| *id)
            .collect();
        if let Some(plans) = &self.project_plans {
            out.extend(
                plans
                    .landing_projects()
                    .into_iter()
                    .filter(|id| !self.projects.contains_key(id)),
            );
        }
        out
    }

    /// Whether any project's line may ever be run by the worker.
    pub fn may_run_queues(&self) -> bool {
        self.projects.values().any(|p| p.runs_queue)
            || self.project_plans.as_ref().is_some_and(|p| p.has_flowd())
    }

    /// How a candidate of such a project is composed, when Sharp does it. `None` is plain Git.
    pub fn project_composer_note(&self) -> Option<&'static str> {
        self.project_plans.as_ref()?.composer_note()
    }

    /// What the operator says a step of such a project runs in.
    pub fn project_runner_note(&self) -> Option<&str> {
        self.project_plans.as_ref()?.runner_note()
    }

    /// Whether a project the file does not name takes an unprotected receipt by the rule. PROTOTYPE ONLY.
    pub fn project_plans_unprotected(&self) -> bool {
        self.project_plans
            .as_ref()
            .is_some_and(|p| p.unprotected_by_rule())
    }

    /// Whether the projects this worker starts are connected to a flowd.
    pub fn project_plans_have_flowd(&self) -> bool {
        self.project_plans.as_ref().is_some_and(|p| p.has_flowd())
    }

    /// Record the landing workflow a project's agent chose. Only for a project with a plan service of its own: the
    /// file's own projects name theirs in the file.
    pub fn set_landing_workflow(
        &self,
        project: &ProjectRef,
        version: &WorkflowDigest,
    ) -> Result<(), ForgeError> {
        match &self.project_plans {
            Some(plans) if !self.names(project) => {
                plans.set_landing_workflow(project.project, version.as_str())
            }
            _ => Err(ForgeError::Refused {
                status: 409,
                code: "forge_landing_workflow_is_the_operators".to_string(),
                detail: "this project's landing workflow is named in the server's own file"
                    .to_string(),
                retryable: false,
            }),
        }
    }

    /// PROTOTYPE ONLY (owner decision 24): whether the runs of the project `project`, a UUID in text, select their
    /// checks by Sharp's trace. Only a project with a plan service of its own can turn it on.
    pub fn prototype_selects_checks(&self, project: &str) -> bool {
        match (Uuid::parse_str(project), &self.project_plans) {
            (Ok(id), Some(plans)) if !self.projects.contains_key(&id) => {
                plans.prototype_selects_checks(id)
            }
            _ => false,
        }
    }

    /// PROTOTYPE ONLY (owner decision 24): turn check selection on or off for a project.
    pub fn set_prototype_check_selection(
        &self,
        project: &ProjectRef,
        on: bool,
    ) -> Result<(), ForgeError> {
        match &self.project_plans {
            Some(plans) if !self.names(project) => {
                plans.set_prototype_check_selection(project.project, on)
            }
            _ => Err(ForgeError::Refused {
                status: 409,
                code: "forge_check_selection_is_the_operators".to_string(),
                detail: "this project is named in the server's own file, and no call turns check selection on for it".to_string(),
                retryable: false,
            }),
        }
    }

    /// Whether a failed run takes its ticket out of this project's line.
    pub fn parks_failed_runs(&self, project: &ProjectRef) -> bool {
        self.projects
            .get(&project.project)
            .is_some_and(|p| p.parks_failed_runs)
    }

    /// Whether a member's run in `repository` of the project `project`, a UUID in text, may be answered with a result that
    /// flowd reuses. The caller read both from the database, for one tenant.
    pub fn takes_reuse(&self, project: &str, repository: &str) -> bool {
        Uuid::parse_str(project)
            .ok()
            .and_then(|id| self.projects.get(&id))
            .is_some_and(|p| p.takes_reuse && p.repository == repository)
    }

    /// The projects whose trunk fills their tenant's build store.
    pub fn build_store_projects(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.projects
            .iter()
            .filter(|(_, p)| p.fills_build_store)
            .map(|(id, _)| *id)
            .chain(
                self.build_store
                    .iter()
                    .filter_map(|s| s.flowd_builds.as_ref())
                    .flat_map(|f| f.projects.iter().copied()),
            )
    }

    /// Where the read records of this project's trunk builds are kept. `None` when it has no such builds, or none is
    /// recorded.
    pub fn trunk_build_reads(&self, project: &ProjectRef) -> Option<&StepReadSettings> {
        self.projects
            .get(&project.project)
            .filter(|p| p.fills_build_store)?;
        self.build_store
            .as_ref()?
            .jobs
            .as_ref()?
            .step_reads
            .as_ref()
    }

    /// Whether the file itself names this project.
    pub fn names(&self, project: &ProjectRef) -> bool {
        self.projects.contains_key(&project.project)
    }

    /// Whether a project the file does not name gets a plan service of its own (owner decision 15).
    pub fn starts_project_plans(&self) -> bool {
        self.project_plans.is_some()
    }

    /// Give a project the file does not name its own plan service, on the first call about it, and start the service
    /// when it is not running. `repositories` are the project's repositories now, from the database. It does nothing for
    /// a project the file names, and nothing when `project_plans` is off.
    pub fn provision(
        &self,
        project: &ProjectRef,
        repositories: &[String],
        repos: &ReposRoot,
    ) -> Result<(), ForgeError> {
        match &self.project_plans {
            Some(plans) if !self.names(project) => {
                plans.ensure(project, repositories, repos).map(|_| ())
            }
            _ => Ok(()),
        }
    }

    /// The plan service of a project. The caller has already found the project in its own tenant.
    pub fn plan(&self, project: &ProjectRef) -> Result<Arc<HostedPlanClient>, ForgeError> {
        if let Some(plan) = self
            .projects
            .get(&project.project)
            .and_then(|p| p.plan.as_ref())
        {
            return Ok(plan.clone());
        }
        match &self.project_plans {
            Some(plans) if !self.names(project) => plans.started(project),
            _ => Err(Unsupported::new(
                "forge_plan_service_not_configured",
                Component::Platform,
                "the forge's file, which names this project and no plan service for it",
            )
            .into()),
        }
    }

    /// The name of the repository a project's tickets are about.
    pub fn repository(&self, project: &ProjectRef) -> Result<String, ForgeError> {
        if let Some(p) = self.projects.get(&project.project) {
            return Ok(p.repository.clone());
        }
        match &self.project_plans {
            Some(plans) => plans
                .repository(project)
                .ok_or_else(|| ForgeError::Refused {
                    status: 409,
                    code: "forge_project_plan_not_started".to_string(),
                    detail: "the project's plan starts with the first read of its tickets"
                        .to_string(),
                    retryable: true,
                }),
            None => Err(Unsupported::new(
                "forge_project_not_configured",
                Component::Platform,
                "project_plans in the forge's file, which is off on this host",
            )
            .into()),
        }
    }

    /// Whether only the queue's landing moves the trunk of `name`, the repository of the project `project`. True for a
    /// project the file names. A project with a plan service of its own lands nothing, so its trunk stays an agent's
    /// to push (`project_plans.rs`).
    pub fn guards_trunk(&self, project: &str, name: &str) -> bool {
        let Ok(id) = Uuid::parse_str(project) else {
            return false;
        };
        match (self.projects.get(&id), &self.project_plans) {
            (Some(p), _) => p.repository == name,
            // A project that chose a landing workflow lands by its queue from then on (owner decision 21).
            (None, Some(plans)) => plans.landing_workflow(id).is_some() && plans.governs(id, name),
            (None, None) => false,
        }
    }

    /// Whether the file names `name` as the repository of the project `project`, a UUID in text. The caller read both
    /// from the database, for one tenant.
    pub fn governs(&self, project: &str, name: &str) -> bool {
        let Ok(id) = Uuid::parse_str(project) else {
            return false;
        };
        match (self.projects.get(&id), &self.project_plans) {
            (Some(p), _) => p.repository == name,
            (None, Some(plans)) => plans.governs(id, name),
            (None, None) => false,
        }
    }

    /// The workflow whose green lands a candidate of this project.
    pub fn landing_workflow(&self, project: &ProjectRef) -> Result<WorkflowDigest, ForgeError> {
        let chosen = match (self.projects.get(&project.project), &self.project_plans) {
            (Some(p), _) => p.landing_workflow.clone(),
            (None, Some(plans)) => plans
                .landing_workflow(project.project)
                .and_then(|text| WorkflowDigest::parse(&text)),
            (None, None) => None,
        };
        chosen.ok_or_else(|| {
                Unsupported::new(
                    "forge_landing_workflow_not_configured",
                    Component::Platform,
                    "a landing workflow for this project: register a workflow and choose it with queue.set_landing_workflow",
                )
                .into()
        })
    }

    /// PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14): whether the project `project`, a UUID in
    /// text, takes a receipt from a flowd that is not protected. False for any project the file does not mark.
    pub fn prototype_accepts_unprotected_receipt(&self, project: &str) -> bool {
        let Ok(id) = Uuid::parse_str(project) else {
            return false;
        };
        match (self.projects.get(&id), &self.project_plans) {
            (Some(p), _) => p.prototype_unprotected_receipt,
            (None, Some(plans)) => plans.prototype_unprotected_receipt(id),
            (None, None) => false,
        }
    }

    /// The projects marked with the prototype setting, as text. For the dispatcher, which links no forge type.
    pub fn prototype_unprotected_projects(&self) -> Vec<String> {
        self.projects
            .iter()
            .filter(|(_, p)| p.prototype_unprotected_receipt)
            .map(|(id, _)| id.to_string())
            .collect()
    }

    /// Whether an agent's read of a change's checks may run Sharp's symbol selection.
    pub fn symbol_selection(&self) -> bool {
        self.symbol_selection
    }

    /// The role a paired browser holds on a project. The caller has already checked that the browser is still paired.
    pub fn browser_role(&self, project: &ProjectRef, address: &str) -> BrowserRole {
        let listed = self
            .projects
            .get(&project.project)
            .is_some_and(|p| p.readers.iter().any(|r| r == address));
        if listed {
            BrowserRole::ProjectReader(ReaderGrant::new(project.project))
        } else {
            BrowserRole::Billing
        }
    }

    /// The projects that list a browser as a reader. It describes and grants nothing.
    pub fn projects_read_by(&self, address: &str) -> Vec<Uuid> {
        self.projects
            .iter()
            .filter(|(_, p)| p.readers.iter().any(|r| r == address))
            .map(|(id, _)| *id)
            .collect()
    }
}
