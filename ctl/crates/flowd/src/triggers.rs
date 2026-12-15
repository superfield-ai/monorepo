//! flowd's trigger scheduler (`ci-scheduled-and-tag-triggered-runs`): it
//! starts a project's `schedule:` profiles on the clock and its `on_tag:`
//! profiles when a matching release tag is queued (`queue_tag`, which has no
//! caller since `release-tag` left: `forgectl-groups-are-not-releases`). The operator
//! ruled on 2026-10-19 that flowd owns CI scheduling, so the clock lives
//! here, not in workctl and not in an OS timer.
//!
//! - A project is watched once a client names its repository with a
//!   `triggered_runs` request (`forgectl show-plan` sends one whenever the
//!   project declares a triggered profile). The watch list is
//!   `<log_root>/trigger-projects.json` and survives a restart.
//! - Each tick reads `.forgectl.yaml` at the project's trunk head. A
//!   scheduled profile seen for the first time starts counting from that
//!   minute; nothing is back-filled. A due minute that passed more than
//!   [`GRACE_MINUTES`] ago (flowd was not running) is recorded as `missed`
//!   and is not run late. A profile whose schedule is removed stops.
//! - A fired run goes through the same confined `run_step` path a feature
//!   run uses ([`crate::server`]): the same run ledger line, the same
//!   secret delivery from flowd's `secret_grants` only, the same scrubbing.
//!   Its scrubbed output is kept at `<log_root>/triggered-logs/<run_id>.log`
//!   and its verdict in `<log_root>/triggered-runs.jsonl`, which the
//!   `triggered_runs` request answers from.

use crate::ledger::now_ts;
use forge_core::bound::wire::TriggeredRunLine;
use forge_core::ci_profile::CiProfile;
use forge_core::ci_trigger::{tag_matches, Schedule};
use forge_core::config::ProjectConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A due minute older than this when the scheduler sees it is `missed`.
pub const GRACE_MINUTES: u64 = 2;
/// How often the scheduler thread wakes. Well inside a minute, so an
/// `every 1m` profile is never late enough to count as missed.
pub const TICK: std::time::Duration = std::time::Duration::from_secs(15);
/// At most this many minutes of downtime are walked to count missed runs.
const MAX_WALK_MINUTES: u64 = 7 * 24 * 60;

const PROJECTS_FILE: &str = "trigger-projects.json";
const STATE_FILE: &str = "trigger-state.json";
const RUNS_FILE: &str = "triggered-runs.jsonl";
const LOGS_DIR: &str = "triggered-logs";

/// How many scheduled profiles the last tick watched, per log root. A
/// daemon with any keeps itself alive past its idle timeout, so the clock
/// keeps running.
static WATCHED_SCHEDULES: std::sync::Mutex<BTreeMap<PathBuf, usize>> =
    std::sync::Mutex::new(BTreeMap::new());

fn watched_schedules() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, usize>> {
    WATCHED_SCHEDULES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether a scheduled profile is watched, so the idle exit must wait.
pub fn keeps_alive() -> bool {
    watched_schedules().values().any(|n| *n > 0)
}

/// How many scheduled profiles the last tick over `log_root` watched.
pub fn watched_schedule_count(log_root: &Path) -> usize {
    watched_schedules().get(log_root).copied().unwrap_or(0)
}

/// Serializes every read-modify-write of the state and watch files: a tag
/// queued by a connection thread must not be lost to a tick saving the state
/// it loaded before the tag arrived.
static FILES: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn files_lock() -> std::sync::MutexGuard<'static, ()> {
    FILES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A repository the scheduler reads profiles from, and the uid its runs
/// belong to (the client that named it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedProject {
    pub project: String,
    pub repo: String,
    pub trunk: String,
    pub uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SlotState {
    spec: String,
    last_due: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingTag {
    project: String,
    repo: String,
    uid: u32,
    tag: String,
    commit: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TriggerState {
    /// `<project>/<profile>` → the last due minute handled.
    #[serde(default)]
    schedules: BTreeMap<String, SlotState>,
    /// Tags flowd pushed that the next tick has not handled yet.
    #[serde(default)]
    pending_tags: Vec<PendingTag>,
}

/// One run the scheduler decided to start.
#[derive(Debug, Clone)]
pub struct Job {
    pub project: String,
    pub repo: String,
    pub uid: u32,
    pub sha: String,
    pub profile: CiProfile,
    /// The project file at `sha`, for the image, docker args and caches.
    pub config: ProjectConfig,
    pub trigger: String,
    pub due_minute: Option<u64>,
    pub run_id: String,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    Refused,
    Error,
}

impl Outcome {
    fn label(&self) -> &'static str {
        match self {
            Outcome::Passed => "passed",
            Outcome::Failed => "failed",
            Outcome::Refused => "refused",
            Outcome::Error => "error",
        }
    }
}

/// What a runner hands back: the verdict and the already-scrubbed output.
#[derive(Debug, Clone)]
pub struct RunResult {
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub output: String,
    pub detail: String,
}

/// Runs one job. Production is [`ConfinedRunner`]; tests substitute one.
pub trait Runner: Send + Sync {
    fn run(&self, job: &Job) -> RunResult;
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Write `value` beside `path` and rename it over, so a crash never leaves a
/// half-written state file.
fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    let json = serde_json::to_vec_pretty(value).map_err(|e| format!("cannot encode: {e}"))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("cannot open {}: {e}", tmp.display()))?;
    file.write_all(&json)
        .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

fn load_state(log_root: &Path) -> TriggerState {
    read_json(&log_root.join(STATE_FILE))
}

fn save_state(log_root: &Path, state: &TriggerState) {
    if let Err(e) = write_json(&log_root.join(STATE_FILE), state) {
        eprintln!("flowd: trigger state not saved: {e}");
    }
}

/// Every watched project.
pub fn watched_projects(log_root: &Path) -> Vec<WatchedProject> {
    read_json(&log_root.join(PROJECTS_FILE))
}

/// Watch `project` at `repo`, replacing an earlier entry for the same
/// project. Refuses a repository path that is not absolute or not a git
/// checkout, by name.
pub fn watch(log_root: &Path, entry: WatchedProject) -> Result<(), String> {
    if entry.project.trim().is_empty() {
        return Err("a triggered_runs request must name a project".to_string());
    }
    let repo = Path::new(&entry.repo);
    if !repo.is_absolute() || !repo.join(".git").exists() {
        return Err(format!(
            "triggered_runs: {} is not an absolute path to a git repository",
            entry.repo
        ));
    }
    let _files = files_lock();
    let mut all = watched_projects(log_root);
    if all.contains(&entry) {
        return Ok(());
    }
    all.retain(|p| p.project != entry.project);
    all.push(entry);
    write_json(&log_root.join(PROJECTS_FILE), &all)
}

/// Queue the `on_tag` profiles of `project` for `tag` at `commit`; the next
/// tick runs them. `release-tag` was the one caller, and it is gone
/// (`forgectl-groups-are-not-releases`): flowd pushes no tag now, so no
/// `on_tag` profile is queued until a new tag source calls this.
pub fn queue_tag(log_root: &Path, project: &str, repo: &str, uid: u32, tag: &str, commit: &str) {
    let _files = files_lock();
    let mut state = load_state(log_root);
    let pending = PendingTag {
        project: project.to_string(),
        repo: repo.to_string(),
        uid,
        tag: tag.to_string(),
        commit: commit.to_string(),
    };
    if !state.pending_tags.contains(&pending) {
        state.pending_tags.push(pending);
        save_state(log_root, &state);
    }
}

/// The tags queued for the next tick, as `(project, tag, commit)`.
pub fn pending_tags(log_root: &Path) -> Vec<(String, String, String)> {
    load_state(log_root)
        .pending_tags
        .into_iter()
        .map(|p| (p.project, p.tag, p.commit))
        .collect()
}

/// Every recorded line for `project`, oldest first.
pub fn runs_for(log_root: &Path, project: &str) -> Vec<TriggeredRunLine> {
    let Ok(text) = std::fs::read_to_string(log_root.join(RUNS_FILE)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<TriggeredRunLine>(line).ok())
        .filter(|line| line.project == project)
        .collect()
}

fn append_line(log_root: &Path, line: &TriggeredRunLine) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = log_root.join(RUNS_FILE);
    let written = std::fs::create_dir_all(log_root)
        .map_err(|e| e.to_string())
        .and_then(|_| serde_json::to_string(line).map_err(|e| e.to_string()))
        .and_then(|json| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)
                .and_then(|mut f| writeln!(f, "{json}"))
                .map_err(|e| e.to_string())
        });
    if let Err(e) = written {
        eprintln!(
            "flowd: could not record a triggered run in {}: {e}",
            path.display()
        );
    }
}

/// The commit `trunk` names in `repo`.
fn trunk_head(repo: &str, trunk: &str) -> Result<String, String> {
    let out = git(
        repo,
        &["rev-parse", "--verify", &format!("{trunk}^{{commit}}")],
    )?;
    Ok(out.trim().to_string())
}

/// `.forgectl.yaml` at `commit` in `repo`. A commit with no project file has
/// no profiles.
fn config_at(repo: &str, commit: &str) -> Result<ProjectConfig, String> {
    match git(repo, &["show", &format!("{commit}:.forgectl.yaml")]) {
        Ok(text) => ProjectConfig::parse(&text),
        Err(_) => Ok(ProjectConfig::default()),
    }
}

fn git(repo: &str, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .arg("-c")
        .arg(format!("safe.directory={repo}"))
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {} in {repo} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_id(project: &str, profile: &str, label: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let raw = format!("trig-{project}-{profile}-{label}-{nanos}");
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn line(job_project: &str, profile: &str, trigger: &str, outcome: &str) -> TriggeredRunLine {
    TriggeredRunLine {
        ts: now_ts(),
        project: job_project.to_string(),
        profile: profile.to_string(),
        trigger: trigger.to_string(),
        due_minute: None,
        sha: String::new(),
        run_id: String::new(),
        outcome: outcome.to_string(),
        exit_code: None,
        log: String::new(),
        detail: String::new(),
    }
}

/// Every due minute of `schedule` after `last_due` up to and including
/// `now`, walking no more than [`MAX_WALK_MINUTES`].
fn due_slots(schedule: &Schedule, last_due: u64, now: u64) -> Vec<u64> {
    let mut slots = Vec::new();
    let mut at = last_due.max(now.saturating_sub(MAX_WALK_MINUTES));
    loop {
        at = schedule.next_due_after(at);
        if at > now {
            return slots;
        }
        slots.push(at);
    }
}

/// One pass of the scheduler at `now_minute`: decide what is due, record
/// what was missed, and return the jobs to run. State is saved before any
/// job is returned, so a crash mid-run never fires the same minute twice.
pub fn tick(log_root: &Path, now_minute: u64) -> Vec<Job> {
    let _files = files_lock();
    let mut state = load_state(log_root);
    let mut jobs = Vec::new();
    let mut watched = 0usize;
    for project in watched_projects(log_root) {
        let read = trunk_head(&project.repo, &project.trunk)
            .and_then(|sha| config_at(&project.repo, &sha).map(|cfg| (sha, cfg)));
        let (sha, config) = match read {
            Ok(read) => read,
            Err(e) => {
                eprintln!("flowd: triggers: {}: {e}", project.project);
                continue;
            }
        };
        let prefix = format!("{}/", project.project);
        let mut live = Vec::new();
        for profile in &config.ci.profiles {
            let Some(spec) = profile.schedule.as_deref() else {
                continue;
            };
            let Ok(schedule) = Schedule::parse(spec) else {
                continue;
            };
            watched += 1;
            let key = format!("{prefix}{}", profile.name);
            live.push(key.clone());
            let slot = match state.schedules.get(&key) {
                Some(slot) if slot.spec == spec => slot.clone(),
                // First sight, or a changed schedule: count from now.
                _ => {
                    state.schedules.insert(
                        key,
                        SlotState {
                            spec: spec.to_string(),
                            last_due: now_minute,
                        },
                    );
                    continue;
                }
            };
            let slots = due_slots(&schedule, slot.last_due, now_minute);
            let Some(&latest) = slots.last() else {
                continue;
            };
            let on_time = latest + GRACE_MINUTES >= now_minute;
            let missed: Vec<u64> = if on_time {
                slots[..slots.len() - 1].to_vec()
            } else {
                slots.clone()
            };
            let trigger = format!("schedule {spec}");
            if let (Some(first), Some(last)) = (missed.first(), missed.last()) {
                let mut missed_line = line(&project.project, &profile.name, &trigger, "missed");
                missed_line.due_minute = Some(*last);
                missed_line.sha = sha.clone();
                missed_line.detail = format!(
                    "{} scheduled run(s) did not start on time (due minutes {first}..={last}); \
                     flowd was not running or was busy. A missed run is not run late.",
                    missed.len()
                );
                append_line(log_root, &missed_line);
            }
            state.schedules.insert(
                key,
                SlotState {
                    spec: spec.to_string(),
                    last_due: latest,
                },
            );
            if on_time {
                jobs.push(Job {
                    project: project.project.clone(),
                    repo: project.repo.clone(),
                    uid: project.uid,
                    sha: sha.clone(),
                    profile: profile.clone(),
                    config: config.clone(),
                    trigger,
                    due_minute: Some(latest),
                    run_id: run_id(&project.project, &profile.name, &latest.to_string()),
                });
            }
        }
        // A schedule removed from the file stops: its state goes with it.
        state
            .schedules
            .retain(|key, _| !key.starts_with(&prefix) || live.contains(key));
    }
    for pending in std::mem::take(&mut state.pending_tags) {
        let trigger = format!("tag {}", pending.tag);
        let config = match config_at(&pending.repo, &pending.commit) {
            Ok(config) => config,
            Err(e) => {
                let mut failed = line(&pending.project, "", &trigger, "error");
                failed.sha = pending.commit.clone();
                failed.detail = format!("cannot read .forgectl.yaml at the tagged commit: {e}");
                append_line(log_root, &failed);
                continue;
            }
        };
        for profile in &config.ci.profiles {
            let Some(pattern) = profile.on_tag.as_deref() else {
                continue;
            };
            if !tag_matches(pattern, &pending.tag) {
                continue;
            }
            jobs.push(Job {
                project: pending.project.clone(),
                repo: pending.repo.clone(),
                uid: pending.uid,
                sha: pending.commit.clone(),
                profile: profile.clone(),
                config: config.clone(),
                trigger: trigger.clone(),
                due_minute: None,
                run_id: run_id(&pending.project, &profile.name, &pending.tag),
            });
        }
    }
    watched_schedules().insert(log_root.to_path_buf(), watched);
    save_state(log_root, &state);
    jobs
}

/// Run `job` with `runner` and record its verdict and scrubbed log.
pub fn execute(log_root: &Path, runner: &dyn Runner, job: &Job) -> TriggeredRunLine {
    let result = runner.run(job);
    let logs = log_root.join(LOGS_DIR);
    let log_path = logs.join(format!("{}.log", job.run_id));
    let log = match write_log(&logs, &log_path, &result.output) {
        Ok(()) => log_path.display().to_string(),
        Err(e) => {
            eprintln!("flowd: triggered run log not written: {e}");
            String::new()
        }
    };
    let mut recorded = line(
        &job.project,
        &job.profile.name,
        &job.trigger,
        result.outcome.label(),
    );
    recorded.due_minute = job.due_minute;
    recorded.sha = job.sha.clone();
    recorded.run_id = job.run_id.clone();
    recorded.exit_code = result.exit_code;
    recorded.log = log;
    recorded.detail = result.detail;
    append_line(log_root, &recorded);
    recorded
}

fn write_log(dir: &Path, path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The production runner: a fresh checkout of the job's commit under
/// `run_root`, run through the same confined `run_step` path as a feature
/// run, as the uid that named the project.
pub struct ConfinedRunner<G> {
    pub roots: crate::server::ServerRoots,
    pub grants: G,
}

/// The `run_step` request a triggered job becomes. Secrets are names only;
/// their values come from flowd's `secret_grants` and nothing from the
/// caller's environment is forwarded.
pub fn step_request(
    job: &Job,
    sandbox: forge_core::SandboxConfig,
    workdir: &Path,
    cache_root: &Path,
) -> forge_core::bound::wire::RunStepRequest {
    forge_core::bound::wire::RunStepRequest {
        protocol: forge_core::bound::wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: job.profile.name.clone(),
        capabilities: job.profile.capabilities.clone(),
        secrets: job.profile.secrets.clone(),
        sandbox: Some(sandbox),
        commands: vec![job.profile.command.clone()],
        workdir: workdir.display().to_string(),
        env: Vec::new(),
        cache: job.config.ci.cache.clone(),
        cache_root: Some(cache_root.display().to_string()),
        run_id: job.run_id.clone(),
        project: job.project.clone(),
        sha: job.sha.clone(),
        workflow_hash: format!("triggered:{}", job.profile.name),
        workflow_source: format!(".forgectl.yaml ci.profiles '{}'", job.profile.name),
        group: String::new(),
        dry_run: false,
        session_token: None,
        // Nothing handed this run a trace context: a triggered job is flowd's
        // own schedule firing, with no caller to join.
        traceparent: None,
    }
}

impl<G: Fn() -> crate::server::NodeGrants + Send + Sync> ConfinedRunner<G> {
    fn checkout(&self, job: &Job) -> Result<PathBuf, String> {
        let dir = self
            .roots
            .run_root
            .join("trigger-checkouts")
            .join(&job.run_id);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.parent().unwrap_or(&dir))
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let target = dir.display().to_string();
        git(
            &job.repo,
            &["clone", "--quiet", "--no-checkout", &job.repo, &target],
        )?;
        git(&target, &["checkout", "--quiet", "--detach", &job.sha])?;
        Ok(dir)
    }

    /// The job's sandbox, and the hold that keeps its image tag from being
    /// pruned until the job ends (`ctl-sandbox-build-prunes-live-run-tags`).
    fn sandbox(
        &self,
        job: &Job,
        dir: &Path,
    ) -> Result<
        (
            forge_core::SandboxConfig,
            Option<forge_sandbox::images::ImageHold>,
        ),
        String,
    > {
        let spec = [&job.config.ci.image, &job.config.sandbox.image]
            .into_iter()
            .find(|s| !s.is_empty())
            .ok_or_else(|| {
                "the project sets no ci.image or sandbox.image, and flowd only runs confined steps"
                    .to_string()
            })?;
        let forge_sandbox::ResolvedImage { image, hold } = forge_sandbox::resolve_image_held(
            spec,
            Some(&dir.display().to_string()),
            &job.config.ci.docker_args,
        )?;
        let mut docker_args = job.config.ci.docker_args.clone();
        docker_args.push("-e".to_string());
        docker_args.push(format!(
            "FORGE_GIT_COMMIT_OVERRIDE={}",
            &job.sha[..job.sha.len().min(12)]
        ));
        Ok((
            forge_core::SandboxConfig {
                image,
                docker_args,
                ..forge_core::SandboxConfig::default()
            },
            hold,
        ))
    }
}

impl<G: Fn() -> crate::server::NodeGrants + Send + Sync> Runner for ConfinedRunner<G> {
    fn run(&self, job: &Job) -> RunResult {
        use forge_core::bound::wire::RunStepResponse;
        let error = |detail: String| RunResult {
            outcome: Outcome::Error,
            exit_code: None,
            output: String::new(),
            detail,
        };
        let dir = match self.checkout(job) {
            Ok(dir) => dir,
            Err(e) => return error(e),
        };
        let result = match self.sandbox(job, &dir) {
            Err(e) => error(e),
            Ok((sandbox, _image_hold)) => {
                let request = step_request(job, sandbox, &dir, &self.roots.cache_root);
                let grants = (self.grants)();
                match crate::server::resolve_run_step_for(
                    request,
                    &grants,
                    &self.roots,
                    job.uid,
                    0,
                    None,
                ) {
                    RunStepResponse::Ran {
                        exit_code,
                        stdout,
                        stderr,
                        failed_command,
                        ..
                    } => RunResult {
                        outcome: if exit_code == Some(0) {
                            Outcome::Passed
                        } else {
                            Outcome::Failed
                        },
                        exit_code,
                        output: format!("{stdout}{stderr}"),
                        detail: failed_command
                            .map(|c| format!("failed command: {c}"))
                            .unwrap_or_default(),
                    },
                    RunStepResponse::Refused { reason, .. } => RunResult {
                        outcome: Outcome::Refused,
                        exit_code: None,
                        output: String::new(),
                        detail: reason,
                    },
                    RunStepResponse::Error { message, .. } => error(message),
                    other => error(format!("unexpected run_step answer: {other:?}")),
                }
            }
        };
        let _ = std::fs::remove_dir_all(&dir);
        result
    }
}

/// Start the scheduler thread. Each due job runs on its own thread, so a
/// long nightly run never makes another profile late.
pub fn spawn_scheduler(log_root: PathBuf, runner: std::sync::Arc<dyn Runner>) {
    std::thread::spawn(move || loop {
        let now_minute = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            / 60;
        for job in tick(&log_root, now_minute) {
            let (log_root, runner) = (log_root.clone(), std::sync::Arc::clone(&runner));
            std::thread::spawn(move || {
                execute(&log_root, runner.as_ref(), &job);
            });
        }
        std::thread::sleep(TICK);
    });
}

#[cfg(test)]
#[path = "triggers_tests.rs"]
mod tests;
