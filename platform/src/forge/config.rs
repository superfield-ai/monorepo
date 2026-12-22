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
//!     "sweep_secs": 3600
//!   },
//!   "projects": [
//!     {
//!       "project": "3f0c2b1e-8a43-4f6e-9f57-0c6b7f1f2a10",
//!       "repository": "app",
//!       "plan": "http://127.0.0.1:7071",
//!       "landing_workflow": "sha256:<the version whose green lands a candidate>",
//!       "runs_queue": true,
//!       "readers": ["<the pairing address of a paired browser>"],
//!       "fills_build_store": true
//!     }
//!   ]
//! }
//! ```
//!
//! `runs_queue` lets the worker compose the ticket at the head of the line and file its CI run, which the ticket's tenant
//! pays for. Without it nothing happens to a line but what an agent asks.
//!
//! `build_store` is optional. Without it no store is made, read, freed or metered. A project with `fills_build_store`
//! is the one whose repository's trunk fills its tenant's store, and a tenant has at most one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use uuid::Uuid;

use super::build_store::StoreSettings;
use super::members::{BrowserRole, ReaderGrant};
use super::plan_client::HostedPlanClient;
use super::workflows::WorkflowDigest;
use super::{Component, ForgeError, ProjectRef, Unsupported};

/// The setting. It names a file and holds no secret.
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
// Approach: one file, checked whole. ctl's adapter serves one project per program and takes no credential, so each
//           project names its own loopback address and Platform only reaches it. Reader grants are listed here and
//           not in a table, because the forge may not change the schema while it is off. A later feature that needs
//           a setting adds a field with a default to `File` or `FileProject`.
// Status: implemented, compile only, untested. A grant is live only while the browser is still paired, which
//         `src/forge_worker.rs` checks on each request.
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
        Ok(StoreSettings {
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
    /// The registered workflow whose green lands a candidate. An agent may register any workflow, so the operator
    /// names the one trunk needs. Without it nothing lands.
    #[serde(default)]
    landing_workflow: Option<String>,
    /// Whether the worker composes and tests the head of the project's line (`src/forge_queue.rs`).
    #[serde(default)]
    runs_queue: bool,
    /// The pairing addresses of the browsers that may read the project.
    #[serde(default)]
    readers: Vec<String>,
    /// Whether the trunk of this project's repository fills the tenant's build store.
    #[serde(default)]
    fills_build_store: bool,
}

/// What the file says about one project.
#[derive(Debug)]
struct ProjectConfig {
    repository: String,
    plan: Option<HostedPlanClient>,
    landing_workflow: Option<WorkflowDigest>,
    runs_queue: bool,
    readers: Vec<String>,
    fills_build_store: bool,
}

/// The forge's configuration. Holding one means the forge is on. It says nothing about a tenant: a project's tenant
/// comes from the database.
#[derive(Debug)]
pub struct ForgeConfig {
    symbol_selection: bool,
    projects: BTreeMap<Uuid, ProjectConfig>,
    build_store: Option<StoreSettings>,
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
            let plan = match &entry.plan {
                None => None,
                Some(base) => {
                    // One program serves one project, so a shared address is a mistake in one of them.
                    if let Some(other) = services.insert(base.clone(), id) {
                        return Err(format!("projects {other} and {id} name one plan service"));
                    }
                    Some(
                        HostedPlanClient::new(base, Duration::from_secs(secs))
                            .map_err(|e| format!("project {id}: {e}"))?,
                    )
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
                readers: entry.readers,
                fills_build_store: entry.fills_build_store,
            };
            if projects.insert(id, config).is_some() {
                return Err(format!("project {id} appears twice"));
            }
        }
        Ok(ForgeConfig {
            symbol_selection: file.symbol_selection,
            projects,
            build_store,
        })
    }

    /// The build stores of this host. Without the setting every store call refuses.
    pub fn build_store(&self) -> Result<&StoreSettings, ForgeError> {
        self.build_store
            .as_ref()
            .ok_or_else(super::build_cache::unbuilt)
    }

    /// The projects whose line the worker composes and tests.
    pub fn queue_projects(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.projects
            .iter()
            .filter(|(_, p)| p.runs_queue)
            .map(|(id, _)| *id)
    }

    /// The projects whose trunk fills their tenant's build store.
    pub fn build_store_projects(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.projects
            .iter()
            .filter(|(_, p)| p.fills_build_store)
            .map(|(id, _)| *id)
    }

    /// The plan service of a project. The caller has already found the project in its own tenant.
    pub fn plan(&self, project: &ProjectRef) -> Result<&HostedPlanClient, ForgeError> {
        self.projects
            .get(&project.project)
            .and_then(|p| p.plan.as_ref())
            .ok_or_else(|| {
                Unsupported::new(
                    "forge_plan_service_not_configured",
                    Component::Platform,
                    "an operator who names the project's plan service",
                )
                .into()
            })
    }

    /// The name of the repository a project's tickets are about.
    pub fn repository(&self, project: &ProjectRef) -> Result<&str, ForgeError> {
        self.projects
            .get(&project.project)
            .map(|p| p.repository.as_str())
            .ok_or_else(|| {
                Unsupported::new(
                    "forge_project_not_configured",
                    Component::Platform,
                    "an operator who names the project's repository",
                )
                .into()
            })
    }

    /// Whether the file names `name` as the repository of the project `project`, a UUID in text. The caller read both
    /// from the database, for one tenant.
    pub fn governs(&self, project: &str, name: &str) -> bool {
        Uuid::parse_str(project)
            .ok()
            .and_then(|id| self.projects.get(&id))
            .is_some_and(|p| p.repository == name)
    }

    /// The workflow whose green lands a candidate of this project.
    pub fn landing_workflow(&self, project: &ProjectRef) -> Result<&WorkflowDigest, ForgeError> {
        self.projects
            .get(&project.project)
            .and_then(|p| p.landing_workflow.as_ref())
            .ok_or_else(|| {
                Unsupported::new(
                    "forge_landing_workflow_not_configured",
                    Component::Platform,
                    "an operator who names the workflow that trunk needs",
                )
                .into()
            })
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
