//! A plan service for every project, started by Platform on first use (forge prototype plan, owner decision 15).
//!
//! Owner, 23 December 2026: the agent "says: forge_plan_service_not_configured, waiting on an operator who names the
//! project's plan service". A project that an agent creates by the public API must get its tickets and its queue with no
//! operator action and no redeploy.
//!
//! **Off by default.** Without `project_plans` in the forge's file nothing here runs, and a project the file does not
//! name is refused as before.
//!
//! **What it does.** A project the file does not name gets, on the first forge call about it:
//! - a folder of its own under `project_plans.root`, named by the project's id, mode 0700;
//! - a checkout of the project's repository, cloned from the bare repository on this host, with that repository as the
//!   remote `superfield`. No credential is involved: the worker owns both;
//! - a plan store beside it, made by `forgectl`;
//! - a secret of its own in a file, which every call must show;
//! - a loopback port of its own, taken from `project_plans.ports`;
//! - one `forgectl-hosted-plan` process on that port, which this worker starts and starts again when it is gone.
//!
//! **Separation.** One project has one process, one port, one secret and one folder. The process is started with
//! `--project <id>` and refuses a call that names another one. The record holds the tenant, and a caller of another
//! tenant never reaches this code: the worker finds the project in the caller's own tenant first.
//!
//! **A redeploy.** The folder is under the data volume, so the record, the checkout and the plan survive. The process
//! does not. It is started again on the next call, on the same port, with the same secret.
//!
//! **flowd.** Without `project_plans.flowd` it connects no flowd, so such a project registers no workflow and lands
//! nothing, and the refusals say so. With it (forge prototype plan, owner decision 21) every plan service this worker
//! starts is connected to the deployment's flowd, by a rule and with no operator step:
//! - the worker writes one admission file per project, `<admissions_dir>/<project>.json`, naming the project's
//!   repository. flowd's operator named that directory in a `hosted_projects` rule of flowd's own policy, with the
//!   template every such project gets. Platform writes no policy: the image, the limits and the destination are the
//!   operator's;
//! - the plan service is started with the credential of a parent session. It makes itself a child session that flowd
//!   binds to this one project, and uses only that. flowd refuses that session every other project;
//! - the project's agent chooses the workflow whose green lands a candidate (`queue.set_landing_workflow`). The choice
//!   is one file in the project's folder, which the plan service reads at each use.
//!
//! **Trunk.** Until a project has chosen a landing workflow nothing lands in it, so its trunk moves by an agent's push,
//! and the push rule that keeps trunk for the queue is not applied to it (`ForgeConfig::guards_trunk`). Once it has
//! chosen one, only a landing moves its trunk, as in a project the file names. ctl never fetches trunk, so this worker
//! fast-forwards the checkout's `main` to the repository's, at most once in `TRUNK_SYNC_EVERY` per project. A `main`
//! that was pushed by force is not followed: the plan keeps the trunk it has.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::plan_client::HostedPlanClient;
use super::{ForgeError, ProjectRef, RepoRef, ReposRoot};

/// The branch a project's tickets land on. The registration guide names it.
pub const TRUNK: &str = "main";
/// How long a new process may take to listen. A loaded host is slow, and a short wait would report a start that is
/// only late.
const START_WAIT: Duration = Duration::from_secs(180);
/// How long one `git` or `forgectl` step of the setup may take.
const STEP_WAIT: Duration = Duration::from_secs(300);
/// The most ports the file may name.
const MAX_PORTS: u16 = 2000;
/// The shortest time between two looks at a project's trunk.
const TRUNK_SYNC_EVERY: Duration = Duration::from_secs(20);

/// `project_plans` of the forge's file, checked.
#[derive(Debug)]
pub struct PlanPrograms {
    /// `forgectl-hosted-plan`.
    pub program: PathBuf,
    /// `forgectl`, which makes a new plan store.
    pub forgectl: PathBuf,
    /// An absolute directory that exists, under the data volume.
    pub root: PathBuf,
    pub first_port: u16,
    pub ports: u16,
    /// How long one call to a plan service may take.
    pub timeout: Duration,
    /// The deployment's flowd, for every plan service this worker starts. `None` connects none.
    pub flowd: Option<PlanFlowd>,
    /// Sharp as the composer of every plan service this worker starts. `None` leaves plain Git.
    pub sharp: Option<PlanSharp>,
}

// Plan: forge prototype plan section 4.5 and 4.9 step 6, checklist "Next, in order" item 1 (owner decision 23)
// Intent: every plan service this worker starts composes its candidates with Sharp, by a rule and with no operator
//         step for a project.
// Approach: the operator names the `sharp` program once. The plan service runs it (`forgectl-hosted-plan --sharp`), so
//           ctl links no Sharp crate. Sharp's gate runs a ticket's code, so it needs a sandbox launcher, and Sharp
//           refuses without one. `gate_by_queue_run` says that flowd's run of the candidate is the gate, and Sharp is
//           then asked to run none. It needs `flowd`, because nothing else makes that run. Without it and without
//           `check_sandbox`, a tree that has a gate is refused by Sharp, and the queue's reply says so.
// Status: implemented, compile only, untested. Off unless the file has `project_plans.sharp`. Ran once on the
//         development host's demo.
/// `project_plans.sharp` of the forge's file, checked.
#[derive(Debug, Clone)]
pub struct PlanSharp {
    /// The `sharp` program.
    pub program: PathBuf,
    /// flowd's run of a candidate is its gate, and Sharp runs none.
    pub gate_by_queue_run: bool,
    /// The sandbox launcher Sharp's own gate runs in (`SHARP_CHECK_SANDBOX`).
    pub check_sandbox: Option<PathBuf>,
}

impl PlanSharp {
    fn check(&self, has_flowd: bool) -> Result<(), String> {
        if !self.program.is_absolute() || !self.program.is_file() {
            return Err(
                "project_plans.sharp.program must be the absolute path of a file".to_string(),
            );
        }
        if self.gate_by_queue_run && !has_flowd {
            return Err(
                "project_plans.sharp.gate_by_queue_run needs project_plans.flowd: flowd's run of a candidate is the gate"
                    .to_string(),
            );
        }
        if self.gate_by_queue_run && self.check_sandbox.is_some() {
            return Err(
                "project_plans.sharp takes one of gate_by_queue_run and check_sandbox".to_string(),
            );
        }
        match &self.check_sandbox {
            Some(path) if !path.is_absolute() || !path.is_file() => Err(
                "project_plans.sharp.check_sandbox must be the absolute path of a file".to_string(),
            ),
            _ => Ok(()),
        }
    }

    /// One line for the guide: how a candidate is composed and what gates it here.
    pub fn note(&self) -> &'static str {
        match (self.gate_by_queue_run, self.check_sandbox.is_some()) {
            (true, _) => "Sharp composes each candidate (sharp compose-candidate). It runs no compile gate of its own here: the queue's run of the landing workflow on the candidate is the gate.",
            (false, true) => "Sharp composes each candidate (sharp compose-candidate) and runs its compile gate in a sandbox.",
            (false, false) => "Sharp composes each candidate (sharp compose-candidate). This server names no sandbox for Sharp's compile gate, so a tree with Cargo.toml, tsconfig.json, go.mod or a gate command in .sharp/policy.toml is refused as composition_failed with sandbox_unavailable.",
        }
    }
}

// Plan: forge prototype plan, owner decision 21 (23 December 2026): a project Platform starts is connected to the
//       deployment's flowd by a rule.
// Intent: workflow registration, the queue's run and a landing work for a project an agent made, with no operator step,
//         and no project reaches another's workflows or attempts.
// Approach: see the module text. flowd enforces the separation: the session is bound to the project.
// Status: implemented. `tests/forge_tenants.rs` registers, runs and lands through it with a test flowd. That flowd refuses
//         one project's session another project is untested here.
/// `project_plans.flowd` of the forge's file, checked.
#[derive(Debug, Clone)]
pub struct PlanFlowd {
    /// The flowd v2 listener, `https://host:port`.
    pub endpoint: String,
    pub installation: String,
    /// The certificate flowd is trusted by.
    pub trust_file: PathBuf,
    /// The bearer token of the parent session the plan services delegate from.
    pub parent_credential_file: PathBuf,
    pub tls_domain: Option<String>,
    /// Where this worker writes one admission file per project. flowd's `hosted_projects` rule names the same folder.
    pub admissions_dir: PathBuf,
    /// The receipt keys a landing attempt may be signed with, as `PLATFORM_CI_RECEIPT_KEYS` writes them.
    pub landing_receipt_keys: String,
    /// PROTOTYPE ONLY (owner decisions 12 and 14): the receipt of a flowd that is not protected lands a candidate.
    pub prototype_unprotected_receipt: bool,
    /// What a step runs in on this deployment, in the operator's words. The guide prints it. Platform cannot know it.
    pub runner_note: Option<String>,
    /// flowd's Unix socket, as the plan service sees it. A landing asks flowd's gate there for `merge-feature`. The
    /// plan service gets it as `FLOWD_SOCKET`. Without it the landing finds no gate and is refused.
    pub gate_socket: Option<PathBuf>,
}

impl PlanFlowd {
    fn check(&self) -> Result<(), String> {
        if !self.endpoint.starts_with("https://") || self.installation.trim().is_empty() {
            return Err(
                "project_plans.flowd needs an https endpoint and an installation".to_string(),
            );
        }
        for (name, path) in [
            ("trust_file", &self.trust_file),
            ("parent_credential_file", &self.parent_credential_file),
        ] {
            if !path.is_absolute() || !path.is_file() {
                return Err(format!(
                    "project_plans.flowd.{name} must be the absolute path of a file"
                ));
            }
        }
        if !self.admissions_dir.is_absolute() || !self.admissions_dir.is_dir() {
            return Err(
                "project_plans.flowd.admissions_dir must be an absolute directory that exists"
                    .to_string(),
            );
        }
        if self.landing_receipt_keys.trim().is_empty() {
            return Err("project_plans.flowd.landing_receipt_keys names no key".to_string());
        }
        Ok(())
    }

    /// The id of the first receipt key, which the prototype flag of the plan service names.
    fn first_key_id(&self) -> &str {
        let first = self.landing_receipt_keys.split(',').next().unwrap_or("");
        first.split(':').next().unwrap_or("").trim()
    }
}

/// The file in a project's folder that holds the workflow its agent chose for landing.
const LANDING_FILE: &str = "landing-workflow";
/// PROTOTYPE ONLY: the file whose presence turns check selection on for a project (owner decision 24).
const SELECTION_FILE: &str = "prototype-check-selection";

impl PlanPrograms {
    pub fn check(&self) -> Result<(), String> {
        for (name, path) in [("program", &self.program), ("forgectl", &self.forgectl)] {
            if !path.is_absolute() || !path.is_file() {
                return Err(format!(
                    "project_plans.{name} must be the absolute path of a file"
                ));
            }
        }
        if !self.root.is_absolute() || !self.root.is_dir() {
            return Err("project_plans.root must be an absolute directory that exists".to_string());
        }
        if self.first_port < 1024
            || self.ports == 0
            || self.ports > MAX_PORTS
            || self.first_port.checked_add(self.ports).is_none()
        {
            return Err(format!(
                "project_plans.ports must name a first port of 1024 or more and a count of 1 to {MAX_PORTS}"
            ));
        }
        if let Some(flowd) = &self.flowd {
            flowd.check()?;
        }
        if let Some(sharp) = &self.sharp {
            sharp.check(self.flowd.is_some())?;
        }
        Ok(())
    }
}

/// What the folder of one project records. It holds no secret.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    /// The two ids as text: the `uuid` crate is built without serde here.
    project: String,
    tenant: String,
    repository: String,
    port: u16,
}

/// One project's running service.
struct Live {
    record: Record,
    client: Arc<HostedPlanClient>,
    /// `None` for a process another worker of this host started and this one found listening.
    child: Option<Child>,
    /// When the checkout's trunk was last brought in step.
    trunk_synced: Option<Instant>,
}

/// Start `command` so that the kernel ends it when this worker ends, however the worker ends.
///
/// Found on the demo, 23 December 2026: a plan service outlived its worker, so the worker's container never emptied and
/// the next deploy could not replace it. `PR_SET_PDEATHSIG` fires when the thread that spawned the child ends, and a
/// forge call runs on a pool thread that ends when it is idle. So one thread that never ends spawns every plan service.
fn spawn_tied_to_worker(command: Command) -> std::io::Result<Child> {
    type Ask = (Command, mpsc::Sender<std::io::Result<Child>>);
    static STARTER: OnceLock<Mutex<mpsc::Sender<Ask>>> = OnceLock::new();
    let starter = STARTER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Ask>();
        std::thread::Builder::new()
            .name("plan-starter".to_string())
            .spawn(move || {
                let worker = std::process::id();
                for (mut command, answer) in rx {
                    // SAFETY: the hook makes only async-signal-safe system calls, prctl and getppid, and allocates
                    // nothing.
                    unsafe {
                        command.pre_exec(move || {
                            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                            // The worker may have died before the signal was armed. Then the service must not run.
                            if libc::getppid() as u32 != worker {
                                return Err(std::io::Error::other("the worker is gone"));
                            }
                            Ok(())
                        });
                    }
                    let _ = answer.send(command.spawn());
                }
            })
            .expect("the plan starter thread starts");
        Mutex::new(tx)
    });
    let gone = || std::io::Error::other("the plan starter thread is gone");
    let (answer, got) = mpsc::channel();
    starter
        .lock()
        .map_err(|_| gone())?
        .send((command, answer))
        .map_err(|_| gone())?;
    got.recv().map_err(|_| gone())?
}

/// The plan services this worker started.
pub struct ProjectPlans {
    settings: PlanPrograms,
    live: Mutex<BTreeMap<Uuid, Live>>,
}

impl std::fmt::Debug for ProjectPlans {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectPlans")
            .field("settings", &self.settings)
            .finish()
    }
}

fn failed(code: &'static str, detail: impl std::fmt::Display) -> ForgeError {
    ForgeError::failed(code, detail)
}

/// The agent can end this refusal itself: `next.rs` says how.
fn needs(code: &'static str, detail: &str) -> ForgeError {
    ForgeError::Refused {
        status: 409,
        code: code.to_string(),
        detail: detail.to_string(),
        retryable: true,
    }
}

impl ProjectPlans {
    pub fn new(settings: PlanPrograms) -> ProjectPlans {
        ProjectPlans {
            settings,
            live: Mutex::new(BTreeMap::new()),
        }
    }

    fn dir(&self, project: Uuid) -> PathBuf {
        self.settings.root.join(project.to_string())
    }

    fn read_record(&self, project: Uuid) -> Option<Record> {
        let text = fs::read_to_string(self.dir(project).join("project.json")).ok()?;
        let record: Record = serde_json::from_str(&text).ok()?;
        (record.project == project.to_string()).then_some(record)
    }

    /// The repository this project's tickets are about, once it has a plan.
    pub fn repository(&self, project: &ProjectRef) -> Option<String> {
        if let Some(live) = self.live.lock().ok()?.get(&project.project) {
            return (live.record.tenant == project.tenant.to_string())
                .then(|| live.record.repository.clone());
        }
        self.read_record(project.project)
            .filter(|r| r.tenant == project.tenant.to_string())
            .map(|r| r.repository)
    }

    /// PROTOTYPE ONLY: whether the rule lets the receipt of a flowd that is not protected land a candidate.
    pub fn unprotected_by_rule(&self) -> bool {
        self.settings
            .flowd
            .as_ref()
            .is_some_and(|f| f.prototype_unprotected_receipt)
    }

    /// What the operator says a step runs in.
    /// How the plan services this worker starts compose a candidate, for the guide. `None` is plain Git.
    pub fn composer_note(&self) -> Option<&'static str> {
        self.settings.sharp.as_ref().map(PlanSharp::note)
    }

    pub fn runner_note(&self) -> Option<&str> {
        self.settings.flowd.as_ref()?.runner_note.as_deref()
    }

    /// Whether the plan services are connected to a flowd.
    pub fn has_flowd(&self) -> bool {
        self.settings.flowd.is_some()
    }

    /// PROTOTYPE ONLY: whether a project with a folder here takes the receipt of a flowd that is not protected.
    pub fn prototype_unprotected_receipt(&self, project: Uuid) -> bool {
        self.settings
            .flowd
            .as_ref()
            .is_some_and(|f| f.prototype_unprotected_receipt)
            && self.read_record(project).is_some()
    }

    /// The workflow the project's agent chose for landing. `None` when it chose none, or no flowd is connected.
    pub fn landing_workflow(&self, project: Uuid) -> Option<String> {
        self.settings.flowd.as_ref()?;
        self.read_record(project)?;
        let text = fs::read_to_string(self.dir(project).join(LANDING_FILE)).ok()?;
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    }

    /// Record the workflow whose green lands a candidate of `project`. `version` is a checked workflow version. The
    /// file is replaced in one step, and the plan service reads it at its next use.
    pub fn set_landing_workflow(&self, project: Uuid, version: &str) -> Result<(), ForgeError> {
        if self.settings.flowd.is_none() {
            return Err(needs(
                "forge_plan_call_unsupported",
                "this server connects no flowd to the projects it starts, so no workflow lands anything",
            ));
        }
        if self.read_record(project).is_none() {
            return Err(needs(
                "forge_project_plan_not_started",
                "the project has no plan yet. Read its tickets once",
            ));
        }
        let said = |e: std::io::Error| failed("forge_project_plan_failed", e);
        let dir = self.dir(project);
        let new = dir.join(format!("{LANDING_FILE}.new"));
        fs::write(&new, format!("{version}\n")).map_err(said)?;
        fs::rename(&new, dir.join(LANDING_FILE)).map_err(said)
    }

    // Plan: forge prototype plan section 4.6 and owner decision 24 (docs/prototypes/forge-prototype-plan.md).
    // Intent: one setting of a project turns on runs that select their checks by Sharp's trace.
    // Approach: a file in the project's own folder, as the landing workflow is. Absent is off.
    // Status: PROTOTYPE ONLY, off by default. Canon turns symbol selection on only after the owner approves a shadow
    //         report (`docs/engineering-strategy.md`, "Symbol-level merge runs"). This setting has no such report
    //         behind it. That is a deduction from owner decision 24, for the owner to overrule. Compile only.
    /// PROTOTYPE ONLY: whether `project`'s runs select their checks by Sharp's trace.
    pub fn prototype_selects_checks(&self, project: Uuid) -> bool {
        self.settings.flowd.is_some()
            && self.read_record(project).is_some()
            && self.dir(project).join(SELECTION_FILE).is_file()
    }

    /// PROTOTYPE ONLY: turn check selection on or off for `project`.
    pub fn set_prototype_check_selection(&self, project: Uuid, on: bool) -> Result<(), ForgeError> {
        if self.settings.flowd.is_none() {
            return Err(needs(
                "forge_plan_call_unsupported",
                "this server connects no flowd to the projects it starts, so no run selects anything",
            ));
        }
        if self.read_record(project).is_none() {
            return Err(needs(
                "forge_project_plan_not_started",
                "the project has no plan yet. Read its tickets once",
            ));
        }
        let said = |e: std::io::Error| failed("forge_project_plan_failed", e);
        let file = self.dir(project).join(SELECTION_FILE);
        if on {
            fs::write(&file, "on\n").map_err(said)
        } else {
            match fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(said(e)),
                _ => Ok(()),
            }
        }
    }

    /// The projects with a folder here that chose a landing workflow: the ones whose line the worker runs.
    pub fn landing_projects(&self) -> Vec<Uuid> {
        if self.settings.flowd.is_none() {
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir(&self.settings.root) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| Uuid::parse_str(e.file_name().to_str()?).ok())
            .filter(|id| self.landing_workflow(*id).is_some())
            .collect()
    }

    /// Write the admission file flowd reads for `record`'s project: its id and its repository under the repositories
    /// root, `<tenant>/<name>.git`. The file is replaced in one step.
    fn admit(&self, flowd: &PlanFlowd, record: &Record) -> Result<(), ForgeError> {
        let said = |e: std::io::Error| {
            failed("forge_project_plan_failed", format!("flowd admission: {e}"))
        };
        let body = serde_json::json!({
            "project_id": record.project,
            "repository": format!("{}/{}.git", record.tenant, record.repository),
        });
        let path = flowd
            .admissions_dir
            .join(format!("{}.json", record.project));
        let new = flowd
            .admissions_dir
            .join(format!(".{}.json.new", record.project));
        fs::write(&new, format!("{body}\n")).map_err(said)?;
        fs::rename(&new, &path).map_err(said)
    }

    /// Whether `name` is the repository of the project `project`, whatever its tenant: the caller read both from the
    /// database, for one tenant.
    pub fn governs(&self, project: Uuid, name: &str) -> bool {
        if let Ok(live) = self.live.lock() {
            if let Some(live) = live.get(&project) {
                return live.record.repository == name;
            }
        }
        self.read_record(project)
            .is_some_and(|r| r.repository == name)
    }

    /// The plan service of `project`, made on the first call and started when it is not running. `repositories` are
    /// the names of the project's repositories now, from the database, in order.
    pub fn ensure(
        &self,
        project: &ProjectRef,
        repositories: &[String],
        repos: &ReposRoot,
    ) -> Result<Arc<HostedPlanClient>, ForgeError> {
        let mut live = self
            .live
            .lock()
            .map_err(|_| failed("forge_project_plan_failed", "the plan table is poisoned"))?;
        if let Some(entry) = live.get_mut(&project.project) {
            if entry.record.tenant != project.tenant.to_string() {
                return Err(failed("forge_unknown_project", "another tenant's project"));
            }
            let gone = match &mut entry.child {
                Some(child) => !matches!(child.try_wait(), Ok(None)),
                None => !listening(entry.record.port),
            };
            if !gone {
                if entry
                    .trunk_synced
                    .is_none_or(|at| at.elapsed() > TRUNK_SYNC_EVERY)
                {
                    entry.trunk_synced = Some(Instant::now());
                    self.sync_trunk(project.project);
                }
                return Ok(entry.client.clone());
            }
            live.remove(&project.project);
        }
        let record = match self.read_record(project.project) {
            Some(record) if record.tenant == project.tenant.to_string() => record,
            Some(_) => return Err(failed("forge_unknown_project", "another tenant's project")),
            None => self.create(project, repositories, repos, &live)?,
        };
        self.sync_trunk(project.project);
        let entry = self.start(project.project, record)?;
        let client = entry.client.clone();
        live.insert(project.project, entry);
        Ok(client)
    }

    /// The plan service of a project that already has its folder. No database is needed.
    pub fn started(&self, project: &ProjectRef) -> Result<Arc<HostedPlanClient>, ForgeError> {
        if self.read_record(project.project).is_none() {
            return Err(needs(
                "forge_project_plan_not_started",
                "the project's plan starts with the first read of its tickets",
            ));
        }
        self.ensure(project, &[], &ReposRoot(PathBuf::new()))
    }

    /// Make the folder, the checkout, the plan store, the secret and the record of a project.
    fn create(
        &self,
        project: &ProjectRef,
        repositories: &[String],
        repos: &ReposRoot,
        live: &BTreeMap<Uuid, Live>,
    ) -> Result<Record, ForgeError> {
        // The first by name. A project with two repositories keeps the one its plan began with.
        let Some(name) = repositories.first() else {
            return Err(needs(
                "forge_project_has_no_repository",
                "the project has no repository, and its tickets name branches of one",
            ));
        };
        let bare = repos.dir(&RepoRef {
            tenant: project.tenant,
            name: name.clone(),
        })?;
        let trunk = format!("refs/heads/{TRUNK}");
        let has_trunk = Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["rev-parse", "--verify", "--quiet", &trunk])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !has_trunk {
            return Err(needs(
                "forge_trunk_not_pushed",
                "the repository has no branch main yet, and tickets land on main",
            ));
        }
        let dir = self.dir(project.project);
        let said = |e: std::io::Error| failed("forge_project_plan_failed", e);
        // A folder with no record is a setup that was cut off. Nothing in it was ever served.
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(said)?;
        }
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(said)?;
        for sub in ["home", "tmp"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir.join(sub))
                .map_err(said)?;
        }
        fs::write(
            dir.join("home/.gitconfig"),
            "[user]\n\tname = superfield-queue\n\temail = queue@superfield.invalid\n",
        )
        .map_err(said)?;
        let checkout = dir.join("checkout");
        self.step(
            &dir,
            &dir,
            Command::new("git")
                .args([
                    "clone",
                    "--quiet",
                    "--origin",
                    "superfield",
                    "--branch",
                    TRUNK,
                ])
                .arg(&bare)
                .arg(&checkout),
        )?;
        // forgectl makes a plan store with its first write. The group is that write, and holds nothing.
        self.step(
            &dir,
            &checkout,
            Command::new(&self.settings.forgectl)
                .arg("--db")
                .arg(dir.join("store.plan"))
                .args([
                    "add-group",
                    "tickets",
                    "--name",
                    "Tickets",
                    "--goal",
                    "The tickets of this project",
                ]),
        )?;
        let secret = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("credential"))
            .map_err(said)?;
        file.write_all(secret.as_bytes()).map_err(said)?;
        let record = Record {
            project: project.project.to_string(),
            tenant: project.tenant.to_string(),
            repository: name.clone(),
            port: self.free_port(live)?,
        };
        // The record is written last and in one rename: a folder with a record is a whole one.
        let tmp = dir.join("project.json.new");
        fs::write(
            &tmp,
            serde_json::to_vec(&record).map_err(|e| failed("forge_project_plan_failed", e))?,
        )
        .map_err(said)?;
        fs::rename(&tmp, dir.join("project.json")).map_err(said)?;
        eprintln!(
            "forge: project {} of tenant {} has a plan of its own on port {}",
            record.project, record.tenant, record.port
        );
        Ok(record)
    }

    /// A port of the range that no record holds and nothing listens on.
    fn free_port(&self, live: &BTreeMap<Uuid, Live>) -> Result<u16, ForgeError> {
        let mut taken: Vec<u16> = live.values().map(|l| l.record.port).collect();
        if let Ok(entries) = fs::read_dir(&self.settings.root) {
            for entry in entries.flatten() {
                let text = fs::read_to_string(entry.path().join("project.json"));
                if let Some(record) = text
                    .ok()
                    .and_then(|t| serde_json::from_str::<Record>(&t).ok())
                {
                    taken.push(record.port);
                }
            }
        }
        (self.settings.first_port..self.settings.first_port + self.settings.ports)
            .find(|port| {
                !taken.contains(port)
                    && TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], *port))).is_ok()
            })
            .ok_or_else(|| {
                failed(
                    "forge_project_plan_ports_used_up",
                    "every port of project_plans.ports holds a project",
                )
            })
    }

    /// The environment of every program of one project: its own home, and nothing of the worker's.
    fn env(&self, dir: &Path, command: &mut Command) {
        let home = dir.join("home");
        command
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            )
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_RUNTIME_DIR", home.join("runtime"))
            .env("TMPDIR", dir.join("tmp"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null());
        // ctl reads the gate's socket from this name (`ctl/crates/core/src/config.rs`, ENV_FLOWD_SOCKET).
        if let Some(socket) = self
            .settings
            .flowd
            .as_ref()
            .and_then(|f| f.gate_socket.as_ref())
        {
            command.env("FLOWD_SOCKET", socket);
        }
    }

    /// Run one step of the setup to its end.
    fn step(&self, dir: &Path, cwd: &Path, command: &mut Command) -> Result<(), ForgeError> {
        self.env(dir, command);
        let mut child = command
            .current_dir(cwd)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failed("forge_project_plan_failed", e))?;
        let begun = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(_)) => {
                    let mut why = String::new();
                    if let Some(mut err) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut err, &mut why);
                    }
                    return Err(failed("forge_project_plan_failed", why.trim()));
                }
                Ok(None) if begun.elapsed() < STEP_WAIT => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(failed(
                        "forge_project_plan_failed",
                        "a setup step did not end",
                    ));
                }
            }
        }
    }

    /// Fast-forward the checkout's trunk to the repository's. A failure changes nothing and is logged once per try.
    fn sync_trunk(&self, project: Uuid) {
        let dir = self.dir(project);
        let pull = self.step(
            &dir,
            &dir.join("checkout"),
            Command::new("git").args([
                "pull",
                "--quiet",
                "--ff-only",
                "--no-tags",
                "superfield",
                TRUNK,
            ]),
        );
        if let Err(why) = pull {
            eprintln!("forge: project {project}: the plan's trunk was not brought in step: {why}");
        }
    }

    /// Start the process of a recorded project, or find the one that still listens.
    fn start(&self, project: Uuid, record: Record) -> Result<Live, ForgeError> {
        let dir = self.dir(project);
        let credential = dir.join("credential");
        let base = format!("http://127.0.0.1:{}", record.port);
        // With a flowd the plan service checks the very attempt that made a candidate green, so the client names it.
        let names_attempts = self.settings.flowd.is_some();
        let client = || {
            HostedPlanClient::new(&base, self.settings.timeout, Some(credential.clone()))
                .map(|c| Arc::new(c.naming_attempts(names_attempts)))
        };
        // A worker that started again finds the process of the one before it. Its secret is the same file.
        if listening(record.port) {
            return Ok(Live {
                client: client()?,
                record,
                child: None,
                trunk_synced: Some(Instant::now()),
            });
        }
        let said = |e: std::io::Error| failed("forge_project_plan_failed", e);
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(dir.join("plan.log"))
            .map_err(said)?;
        let mut command = Command::new(&self.settings.program);
        self.env(&dir, &mut command);
        command
            .arg("--listen")
            .arg(format!("127.0.0.1:{}", record.port))
            .arg("--project")
            .arg(&record.project)
            .arg("--repo")
            .arg(dir.join("checkout"))
            .arg("--db")
            .arg(dir.join("store.plan"))
            .arg("--credential-file")
            .arg(&credential)
            .args(["--share-records", "--remote", "superfield"])
            .current_dir(dir.join("checkout"));
        if let Some(flowd) = &self.settings.flowd {
            // flowd admits the project by this file, under its operator's rule. Written at every start, so a project
            // that existed before the rule gets it too.
            self.admit(flowd, &record)?;
            command
                .arg("--flowd")
                .arg(&flowd.endpoint)
                .arg("--flowd-installation")
                .arg(&flowd.installation)
                .arg("--flowd-trust")
                .arg(&flowd.trust_file)
                .arg("--flowd-parent-credential")
                .arg(&flowd.parent_credential_file)
                .arg("--landing-workflow-file")
                .arg(dir.join(LANDING_FILE))
                .arg("--landing-receipt-keys")
                .arg(&flowd.landing_receipt_keys);
            if let Some(domain) = &flowd.tls_domain {
                command.arg("--flowd-tls-domain").arg(domain);
            }
            if flowd.prototype_unprotected_receipt {
                command
                    .arg("--prototype-only-landing-unprotected-key")
                    .arg(flowd.first_key_id());
            }
        }
        if let Some(sharp) = &self.settings.sharp {
            command.arg("--sharp").arg(&sharp.program);
            if sharp.gate_by_queue_run {
                command.arg("--sharp-gate-by-queue-run");
            }
            if let Some(launcher) = &sharp.check_sandbox {
                command.env("SHARP_CHECK_SANDBOX", launcher);
            }
        }
        command.stdout(Stdio::null()).stderr(Stdio::from(log));
        let mut child = spawn_tied_to_worker(command).map_err(said)?;
        let begun = Instant::now();
        while !listening(record.port) {
            if !matches!(child.try_wait(), Ok(None)) {
                return Err(failed(
                    "forge_project_plan_failed",
                    format!(
                        "the plan service of project {} ended at its start",
                        record.project
                    ),
                ));
            }
            if begun.elapsed() > START_WAIT {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ForgeError::Refused {
                    status: 503,
                    code: "forge_project_plan_starting".to_string(),
                    detail: "the project's plan service is slow to start. Send the call again"
                        .to_string(),
                    retryable: true,
                });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(Live {
            client: client()?,
            record,
            child: Some(child),
            trunk_synced: Some(Instant::now()),
        })
    }
}

fn listening(port: u16) -> bool {
    TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(2),
    )
    .is_ok()
}
