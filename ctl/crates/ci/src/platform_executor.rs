//! The flowd adapter behind Platform's HTTP executor contract
//! (`platform-ci-protected-flowd-dispatch`; `platform/src/executor.rs` is the contract, `platform/src/ci_runs.rs`
//! the verifier of what this adapter returns).
//!
//! Platform's dispatcher speaks three calls about one operation ID. This adapter answers them from a flowd v2
//! execution attempt:
//!
//! - `POST /operations` takes a CI [`Operation`]. It admits it once: the first time answers `202`, a repeat of the
//!   same ID answers `409` and starts nothing. A kind other than `ci`, a missing project, a commit that is not a
//!   40-hex object ID, a missing `workflow_digest`, or a sandbox other than `docker` is a `422` and starts nothing.
//! - `GET /operations/<id>` answers the operation's report, or `404` when this adapter never accepted that ID.
//! - `POST /operations/<id>/cancel` asks flowd to cancel that exact attempt. A repeat is harmless.
//!
//! **What flowd decides, and what this adapter never does.** The adapter holds no policy and signs nothing. It
//! begins an attempt on the project Platform named (`project_id`), at the commit Platform pinned. It refuses to
//! run a step when the manifest digest flowd resolved is not the `workflow_digest` Platform pinned (the authority
//! refuses a caller-sent `spec.workflow_digest` until it registers a resolved digest, so the check is here). flowd resolves the steps, runs them under its own uid, and signs the receipt only for a whole
//! successful attempt. The adapter returns that receipt untouched, exactly as `GetExecution` reported it.
//! Whether the receipt makes a request green is Platform's check, never this adapter's: a same-uid developer
//! flowd signs a developer-profile receipt, this adapter relays it, and Platform ends the request
//! `ci_receipt_refused: receipt_developer_profile`.
//!
//! **Retries.** The attempt's idempotency key is the operation ID, and each step's is `<operation id>:step:<step>`.
//! A restart resumes every unfinished operation from the state directory with the same keys, so flowd hands back
//! the same attempt and never starts a second one for the same ID.
//!
//! **What the report carries.** `logs` is the adapter's account of the attempt (the steps and their exit codes).
//! flowd keeps the step output under its own uid, out of the caller's reach. The artifacts are `attempt.json`
//! (flowd's `GetExecution` state) and, for a green attempt, `flowd-receipt.json`. `tool_version`,
//! `policy_version`, `commit_sha` and `manifest_digest` echo the operation's pins. The workflow binding is in the
//! receipt, not in that echo. `inventory` is empty only once flowd reports the attempt terminal, because flowd
//! ends an attempt only after it removed the attempt's containers and revoked its grants.
//!
//! **Where it listens.** Platform's executor sends no credential, so the listener must be loopback
//! ([`require_loopback`]).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use forge_flowd_client::{BeginExecutionOptions, ClientError, FlowdClient};
use forge_flowd_protocol::{ExecutionSpec, OperationId, ProtocolError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The largest request body the adapter reads.
const MAX_BODY: usize = 1024 * 1024;
/// How long the adapter waits before asking flowd for its busy slot again.
const BUSY_RETRY: Duration = Duration::from_secs(2);
/// How long a cancel waits for flowd to report the attempt ended.
const CANCEL_SETTLE: Duration = Duration::from_secs(120);
/// How long the adapter waits before it asks flowd again to end the attempts its finished operations left.
const LEFT_RETRY: Duration = Duration::from_secs(30);

/// Refuse a listener that is not loopback: Platform's executor client sends no credential.
pub fn require_loopback(addr: &SocketAddr) -> Result<(), String> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(format!(
            "{addr} is not a loopback address: Platform's executor sends no credential, so the adapter must listen on loopback"
        ))
    }
}

/// What Platform pinned for one operation. These fields are the whole of the request the adapter keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub operation_id: String,
    pub project_id: String,
    pub commit_sha: String,
    pub workflow_digest: String,
    /// The registered workflow version to run (`params.workflow_version`). Empty runs the pinned gate flow.
    #[serde(default)]
    pub workflow_version: String,
    /// The caller takes a `flowd.reuse-receipt.v1` in place of a run (`params.accept_reuse_receipt`). Off unless
    /// the operation says so, because a verifier that does not know the schema refuses the receipt.
    /// flowd refuses to issue one today, so the operation runs.
    #[serde(default)]
    pub accept_reuse_receipt: bool,
    /// The trunk commit Sharp's trace measures the change from (`params.selection.base_oid`). Empty asks flowd for
    /// no selection. Platform pins it at admission, from its own record of the project's trunk (forge prototype
    /// plan, owner decision 24).
    #[serde(default)]
    pub selection_base_oid: String,
    /// The words for a forced full run (`params.selection.force_full`). Empty selects.
    #[serde(default)]
    pub selection_force_full: String,
    pub tool_version: String,
    pub policy_version: String,
    pub manifest_digest: String,
}

/// How an operation ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Final {
    /// `succeeded`, `failed`, or `canceled`.
    status: String,
    summary: Option<String>,
    error: Option<String>,
    /// flowd's receipt exactly as reported, for a green attempt.
    receipt: Option<Value>,
    /// flowd's `GetExecution` state, for the `attempt.json` artifact.
    attempt: Option<Value>,
    /// Whether flowd reported the attempt terminal, which is when nothing of it is alive.
    flowd_terminal: bool,
}

// Plan: flowd-fastenv-sandbox-parity (docs/prototypes/forge-prototype-plan.md §12; checklist "Next, in order" item 4).
// Intent: the agent that filed a run reads what ran its steps, what each used, which bound ended one, and the end of
//         what each printed.
// Approach: flowd's attempt record holds it (`StepRunFacts`), and `GetExecution` hands it to the session that may
//           read the attempt. With `--per-project-sessions` that is a child session bound to the run's own project,
//           so no other project's adapter call reaches it. The adapter copies the end of each step's output into
//           `logs`, which Platform scrubs and shows to the run's own organization (`requests.logs`), and puts the
//           runtime and the numbers in `run`. A step that a bound ended fails the operation under the bound's
//           stable name.
// Status: prototype. Ran on the forge demo, no test.
/// The most bytes of step output one report's `logs` take.
const MAX_OUTPUT_IN_LOGS: usize = 256 * 1024;

/// The `run` of a report and the text for `logs`, from flowd's `step_runs_json`, the first step a bound ended, and the
/// first step that reached a limit without being ended for it.
fn run_of(step_runs_json: &str) -> (Option<Value>, String, Option<String>, Option<String>) {
    let facts: Vec<forge_flowd_protocol::StepRunFacts> =
        serde_json::from_str(step_runs_json).unwrap_or_default();
    if facts.is_empty() {
        return (None, String::new(), None, None);
    }
    let mut output = String::new();
    let mut stop = None;
    let mut reached = None;
    let mut steps = Vec::new();
    for f in &facts {
        if stop.is_none() {
            if let Some((name, why)) = forge_sandbox::fastenv_exec::stop_of(&f.account_json) {
                stop = Some(format!("{name}: step {}: {why}", f.step_id));
            }
        }
        if reached.is_none() {
            if let Some((name, why)) = forge_sandbox::fastenv_exec::reached_of(&f.account_json) {
                reached = Some(format!("{name}: step {}: {why}", f.step_id));
            }
        }
        if !f.output_tail.is_empty() && output.len() < MAX_OUTPUT_IN_LOGS {
            let shown = f.output_tail.len() as u64;
            output.push_str(&format!(
                "-- output of step {} ({} of {} bytes{}) --\n{}{}",
                f.step_id,
                shown,
                f.output_bytes,
                if shown < f.output_bytes {
                    ", the end"
                } else {
                    ""
                },
                f.output_tail,
                if f.output_tail.ends_with('\n') {
                    ""
                } else {
                    "\n"
                },
            ));
        }
        let account: Value = serde_json::from_str(&f.account_json).unwrap_or(Value::Null);
        steps.push(json!({ "step": f.step_id, "runtime": f.runtime, "output_bytes": f.output_bytes, "account": account }));
    }
    // The runtime of the run is that of the first step something ran. A step that Sharp's trace left out names
    // `not_reached`, and a run of only such steps says that.
    let runtime = facts
        .iter()
        .map(|f| f.runtime.as_str())
        .find(|r| *r != "not_reached")
        .unwrap_or(facts[0].runtime.as_str())
        .to_string();
    (
        Some(json!({ "runtime": runtime, "steps": steps })),
        output,
        stop,
        reached,
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    pin: Pin,
    execution_id: Option<String>,
    logs: String,
    cancel_requested: bool,
    done: Option<Final>,
    /// Why the operation has no attempt yet, in flowd's words: another attempt holds the project's one slot.
    #[serde(default)]
    waiting: Option<String>,
    /// What really ran the steps ([`run_of`]), once flowd's record says.
    #[serde(default)]
    run: Option<Value>,
    /// flowd's `selection_json` as a value: what the run asked of Sharp's trace, and the trace. `None` when the run
    /// asked for none. Compile only: ran on the forge demo, no test.
    #[serde(default)]
    selection: Option<Value>,
}

type Shared = Arc<Mutex<Entry>>;

// Plan: forge prototype plan, owner decision 21 (23 December 2026): one flowd session per project.
// Intent: the adapter serves every project of a deployment. With one session it could act on any of them.
// Approach: with `--per-project-sessions` the configured session only delegates, and each project's calls go through
//           a client under a child bound to that project (`crate::project_sessions`). A call that flowd refuses
//           because the child is unknown, expired or revoked is made once more under a new child.
// Status: implemented, compile only, untested. Off without the flag: `One` is the adapter as it was.
enum Flowd {
    One(Arc<dyn FlowdClient>),
    PerProject(Box<crate::project_sessions::ProjectClients>),
}

/// The actions a project's child session holds: begin and step an attempt, read it, cancel it.
pub const CHILD_ACTIONS: [&str; 3] = ["operation.cancel", "operation.read", "run.submit"];

/// The adapter: its flowd client, or one per project, and the operations it holds.
pub struct Adapter {
    client: Flowd,
    state_dir: Option<PathBuf>,
    ops: Mutex<HashMap<String, Shared>>,
    busy_retry: Duration,
}

impl Adapter {
    /// An adapter over `client`. `state_dir` holds one JSON file per operation, so a restart resumes them.
    pub fn new(client: Arc<dyn FlowdClient>, state_dir: Option<PathBuf>) -> Arc<Adapter> {
        Arc::new(Adapter {
            client: Flowd::One(client),
            state_dir,
            ops: Mutex::new(HashMap::new()),
            busy_retry: BUSY_RETRY,
        })
    }

    /// An adapter that makes every call for a project under a child session bound to that project. `parent` names
    /// flowd and holds the token of a session that may delegate. That token is shown to flowd only to make a child.
    /// Owner decision 21 (23 December 2026). Compile only, untested.
    pub fn per_project(
        parent: forge_flowd_client::FlowdClientConfig,
        state_dir: Option<PathBuf>,
    ) -> Arc<Adapter> {
        let clients = crate::project_sessions::ProjectClients::new(parent, &CHILD_ACTIONS);
        Arc::new(Adapter {
            client: Flowd::PerProject(Box::new(clients)),
            state_dir,
            ops: Mutex::new(HashMap::new()),
            busy_retry: BUSY_RETRY,
        })
    }

    /// Make one flowd call for `project`. Without per-project sessions it is the call itself, on the one client.
    async fn flowd<T, Fut>(
        &self,
        project: &str,
        call: impl Fn(Arc<dyn FlowdClient>) -> Fut,
    ) -> Result<T, ClientError>
    where
        Fut: std::future::Future<Output = Result<T, ClientError>>,
    {
        let clients = match &self.client {
            Flowd::One(client) => return call(client.clone()).await,
            Flowd::PerProject(clients) => clients,
        };
        let client = clients.client(project, None).await?;
        match call(client.clone()).await {
            // A refused session ran nothing, so the same call under a new child is not a second effect.
            Err(lost) if crate::project_sessions::session_lost(&lost) => {
                let fresh = clients.client(project, Some(&client)).await?;
                call(fresh).await
            }
            answer => answer,
        }
    }

    /// Load every operation in the state directory and resume the unfinished ones.
    pub fn resume(self: &Arc<Self>) -> Result<usize, String> {
        let Some(dir) = &self.state_dir else {
            return Ok(0);
        };
        std::fs::create_dir_all(dir).map_err(|e| format!("state dir {}: {e}", dir.display()))?;
        let mut resumed = 0;
        for f in std::fs::read_dir(dir).map_err(|e| format!("state dir: {e}"))? {
            let path = f.map_err(|e| format!("state dir: {e}"))?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let entry: Entry = serde_json::from_slice(&bytes)
                .map_err(|e| format!("{}: not an operation record: {e}", path.display()))?;
            let unfinished = entry.done.is_none();
            let id = entry.pin.operation_id.clone();
            let shared = Arc::new(Mutex::new(entry));
            self.ops.lock().unwrap().insert(id, shared.clone());
            if unfinished {
                resumed += 1;
                self.spawn_driver(shared);
            }
        }
        Ok(resumed)
    }

    fn persist(&self, e: &Entry) {
        let Some(dir) = &self.state_dir else { return };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let tmp = dir.join(format!("{}.tmp", e.pin.operation_id));
        let path = dir.join(format!("{}.json", e.pin.operation_id));
        if let Ok(bytes) = serde_json::to_vec(e) {
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    fn update(&self, shared: &Shared, f: impl FnOnce(&mut Entry)) {
        let mut e = shared.lock().unwrap();
        f(&mut e);
        self.persist(&e);
    }

    fn get(&self, id: &str) -> Option<Shared> {
        self.ops.lock().unwrap().get(id).cloned()
    }

    fn spawn_driver(self: &Arc<Self>, shared: Shared) {
        let me = Arc::clone(self);
        tokio::spawn(async move { me.drive(shared).await });
    }

    // ---- The three calls ----

    /// Admit one operation. Answers the HTTP status and body.
    pub fn submit(self: &Arc<Self>, body: &[u8]) -> (u16, Value) {
        let doc: Value = match serde_json::from_slice(body) {
            Ok(d) => d,
            Err(_) => return (400, json!({ "error": "body_not_json" })),
        };
        let pin = match pin_of(&doc) {
            Ok(p) => p,
            Err(why) => return (422, json!({ "error": why })),
        };
        let id = pin.operation_id.clone();
        let shared = {
            let mut ops = self.ops.lock().unwrap();
            if ops.contains_key(&id) {
                return (409, json!({ "operation_id": id }));
            }
            let entry = Entry {
                pin,
                execution_id: None,
                logs: String::new(),
                cancel_requested: false,
                done: None,
                waiting: None,
                run: None,
                selection: None,
            };
            // The record is on disk before the answer: a restart after a `202` still holds the operation.
            self.persist(&entry);
            let shared = Arc::new(Mutex::new(entry));
            ops.insert(id.clone(), shared.clone());
            shared
        };
        self.spawn_driver(shared);
        (202, json!({ "operation_id": id }))
    }

    /// The report for `id`, or `None` when this adapter never accepted it.
    pub fn report(&self, id: &str) -> Option<Value> {
        let shared = self.get(id)?;
        let e = shared.lock().unwrap();
        Some(report_of(&e))
    }

    /// Ask flowd to cancel `id`. `false` when the adapter never accepted it.
    pub async fn cancel(self: &Arc<Self>, id: &str) -> bool {
        let Some(shared) = self.get(id) else {
            return false;
        };
        // `Err` is a finished operation: the attempt flowd may still hold for it, if any.
        let asked: Result<(Option<String>, String), (Option<String>, String)> = {
            let mut e = shared.lock().unwrap();
            let project = e.pin.project_id.clone();
            match &e.done {
                Some(done) => {
                    let left = (!done.flowd_terminal)
                        .then(|| e.execution_id.clone())
                        .flatten();
                    Err((left, project))
                }
                None => {
                    e.cancel_requested = true;
                    self.persist(&e);
                    Ok((e.execution_id.clone(), project))
                }
            }
        };
        let (exec, project) = match asked {
            Ok(live) => live,
            Err((left, project)) => {
                // The operation has its result, and the cancel does not change it. flowd may still hold its attempt
                // as `unknown`, with the project's slot. The cancel asks flowd to end that attempt.
                if let Some(exec) = left.and_then(|x| x.parse::<OperationId>().ok()) {
                    self.end_left_attempt(&shared, &project, exec).await;
                }
                return true;
            }
        };
        if let Some(exec) = exec.and_then(|x| x.parse::<OperationId>().ok()) {
            // Stops a step already running. The driver settles the operation from flowd's own state.
            let _ = self.cancel_attempt(&project, exec).await;
        }
        true
    }

    // ---- The driver ----

    async fn drive(self: Arc<Self>, shared: Shared) {
        let pin = shared.lock().unwrap().pin.clone();
        let op = pin.operation_id.clone();
        let spec = ExecutionSpec {
            project_id: pin.project_id.clone(),
            source_oid: pin.commit_sha.clone(),
            workflow_version: pin.workflow_version.clone(),
            selection_base_oid: pin.selection_base_oid.clone(),
            selection_force_full: pin.selection_force_full.clone(),
            // The expected digest is checked here against the manifest flowd resolved, not sent: the
            // authority refuses any `spec.workflow_digest` until it registers a resolved digest for the project.
            ..ExecutionSpec::default()
        };

        if pin.accept_reuse_receipt && self.reused(&shared, &pin).await {
            return;
        }

        // Begin. The key is the operation ID, so a repeat after a restart returns the same attempt.
        let mut asked_left: Option<tokio::time::Instant> = None;
        let (execution_id, manifest_digest, steps) = loop {
            if shared.lock().unwrap().cancel_requested {
                self.finish(&shared, "canceled", None, None, None, None, true);
                return;
            }
            let begun = self.flowd(&pin.project_id, |c| {
                let (spec, op) = (spec.clone(), op.clone());
                async move {
                    c.begin_execution(spec, op, BeginExecutionOptions::default())
                        .await
                }
            });
            match begun.await {
                Ok((exec, _prep, digest, steps)) => break (exec, digest, steps),
                Err(ClientError::Protocol(ProtocolError::ResourceExhausted(why))) => {
                    // flowd runs one attempt per project at a time. The operation stays queued, and its report
                    // says what it waits for.
                    let why = format!("waiting for flowd's slot of the project: {why}");
                    if shared.lock().unwrap().waiting.as_deref() != Some(&why) {
                        self.update(&shared, |e| e.waiting = Some(why));
                    }
                    // The slot may be held by an attempt that a finished operation of this adapter left, with an
                    // outcome flowd calls unknown. Nothing collects that attempt any more, so this operation
                    // supersedes it: flowd is asked to end it, and ends it only once its runtime is confirmed gone.
                    if asked_left.is_none_or(|at| at.elapsed() >= LEFT_RETRY) {
                        asked_left = Some(tokio::time::Instant::now());
                        self.end_left_attempts(&pin.project_id).await;
                    }
                    tokio::time::sleep(self.busy_retry).await;
                }
                Err(e) => {
                    self.finish(
                        &shared,
                        "failed",
                        Some(format!("flowd_begin_failed: {e}")),
                        None,
                        None,
                        None,
                        false,
                    );
                    return;
                }
            }
        };
        if manifest_digest != pin.workflow_digest {
            // The manifest flowd resolved is not the workflow Platform pinned. Nothing runs, and the attempt
            // is cancelled so it does not hold flowd's one slot for the project.
            let _ = self.cancel_attempt(&pin.project_id, execution_id).await;
            self.finish(
                &shared,
                "failed",
                Some(format!(
                    "workflow_digest_mismatch: pinned {}, flowd resolved {manifest_digest}",
                    pin.workflow_digest
                )),
                None,
                None,
                None,
                false,
            );
            return;
        }
        self.update(&shared, |e| {
            e.waiting = None;
            e.execution_id = Some(execution_id.to_string());
            e.logs.push_str(&format!(
                "flowd attempt {execution_id}: manifest {manifest_digest}, steps [{}]\n",
                steps.join(", ")
            ));
        });

        // A resumed operation skips the steps flowd already ran.
        let done_steps: Vec<String> = match self.attempt(&pin.project_id, execution_id).await {
            Ok(s) => s
                .steps
                .iter()
                .filter(|st| st.status == forge_flowd_protocol::OperationStatus::Succeeded)
                .map(|st| st.step_id.clone())
                .collect(),
            Err(_) => Vec::new(),
        };

        let mut failure: Option<String> = None;
        for step in &steps {
            if shared.lock().unwrap().cancel_requested {
                break;
            }
            if done_steps.contains(step) {
                continue;
            }
            let key = format!("{op}:step:{step}");
            let submitted = self.flowd(&pin.project_id, |c| {
                let (spec, key, step) = (spec.clone(), key.clone(), step.clone());
                async move { c.submit_step(spec, key, execution_id, step).await }
            });
            match submitted.await {
                Ok(done) => {
                    self.update(&shared, |e| {
                        e.logs
                            .push_str(&format!("== {step} == exit {:?}\n", done.exit_code))
                    });
                    if done.exit_code != Some(0) {
                        failure = Some(format!("step_failed: {step} exit {:?}", done.exit_code));
                        break;
                    }
                }
                Err(e) => {
                    self.update(&shared, |en| {
                        en.logs.push_str(&format!("== {step} == lost: {e}\n"))
                    });
                    if !shared.lock().unwrap().cancel_requested {
                        failure = Some(format!("step_lost: {step}: {e}"));
                        // The attempt may still hold flowd's slot, and a cancelled attempt is invalid for
                        // passing evidence.
                        let _ = self.cancel_attempt(&pin.project_id, execution_id).await;
                    }
                    break;
                }
            }
        }

        // Settle from flowd's own state, never from the loop above.
        let cancel = shared.lock().unwrap().cancel_requested;
        if cancel {
            let _ = self.cancel_attempt(&pin.project_id, execution_id).await;
        }
        let deadline = tokio::time::Instant::now() + CANCEL_SETTLE;
        loop {
            let state = self.attempt(&pin.project_id, execution_id).await;
            let terminal = matches!(&state, Ok(s) if is_terminal(&s.status));
            if terminal || !cancel || tokio::time::Instant::now() >= deadline {
                self.settle(&shared, state, cancel, failure);
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Ask flowd to end the attempt a finished operation left, and record it once flowd reports the attempt ended.
    /// The operation's result does not change.
    async fn end_left_attempt(&self, shared: &Shared, project: &str, execution: OperationId) {
        let _ = self.cancel_attempt(project, execution).await;
        if let Ok(state) = self.attempt(project, execution).await {
            if is_terminal(&state.status) {
                let attempt = serde_json::to_value(&state).ok();
                self.update(shared, |e| {
                    if let Some(done) = &mut e.done {
                        done.flowd_terminal = true;
                        done.attempt = attempt.or(done.attempt.take());
                    }
                    e.logs.push_str(&format!(
                        "flowd attempt {execution} ended as {} after the operation's result\n",
                        state.status
                    ));
                });
            }
        }
    }

    /// [`Adapter::end_left_attempt`] for every finished operation of `project` whose attempt flowd has not
    /// reported ended.
    async fn end_left_attempts(&self, project: &str) {
        let left: Vec<(Shared, OperationId)> = {
            let ops = self.ops.lock().unwrap();
            ops.values()
                .filter_map(|shared| {
                    let e = shared.lock().unwrap();
                    let done = e.done.as_ref()?;
                    if done.flowd_terminal || e.pin.project_id != project {
                        return None;
                    }
                    let exec = e.execution_id.as_ref()?.parse::<OperationId>().ok()?;
                    Some((shared.clone(), exec))
                })
                .collect()
        };
        for (shared, exec) in left {
            self.end_left_attempt(&shared, project, exec).await;
        }
    }

    async fn cancel_attempt(
        &self,
        project: &str,
        execution: OperationId,
    ) -> Result<(), ClientError> {
        self.flowd(project, |c| async move {
            c.cancel_execution(execution).await.map(|_| ())
        })
        .await
    }

    async fn attempt(
        &self,
        project: &str,
        execution: OperationId,
    ) -> Result<forge_flowd_protocol::ExecutionState, ClientError> {
        self.flowd(project, |c| async move { c.get_execution(execution).await })
            .await
    }

    /// Ask flowd to answer the operation with an earlier run's result. `true` when it did, and the operation is
    /// settled. Any other answer, and any error, leaves the operation to run.
    async fn reused(&self, shared: &Shared, pin: &Pin) -> bool {
        let key = format!("{}:reuse", pin.operation_id);
        let key = key.as_str();
        let asked = self
            .flowd(&pin.project_id, |c| async move {
                c.request_reuse(&pin.project_id, &pin.commit_sha, &pin.workflow_version, key)
                    .await
            })
            .await;
        // A cancel that came meanwhile is the run path's to answer.
        if shared.lock().unwrap().cancel_requested {
            return false;
        }
        let answer = match asked {
            Ok(answer) => answer,
            Err(e) => {
                self.update(shared, |en| {
                    en.logs.push_str(&format!("reuse not decided: {e}\n"))
                });
                return false;
            }
        };
        for why in &answer.rerun_because {
            self.update(shared, |e| e.logs.push_str(&format!("not reused: {why}\n")));
        }
        let Some(receipt) = answer
            .receipt
            .filter(|_| answer.manifest_digest == pin.workflow_digest)
        else {
            return false;
        };
        let run = receipt.payload.reused.execution_id;
        let summary = format!("flowd reused attempt {run}");
        self.update(shared, |e| e.logs.push_str(&format!("{summary}\n")));
        let receipt = serde_json::to_value(&receipt).ok();
        self.finish(
            shared,
            "succeeded",
            None,
            Some(summary),
            receipt,
            None,
            true,
        );
        true
    }

    fn settle(
        &self,
        shared: &Shared,
        state: Result<forge_flowd_protocol::ExecutionState, ClientError>,
        cancel: bool,
        failure: Option<String>,
    ) {
        let state = match state {
            Ok(s) => s,
            Err(e) => {
                let status = if cancel { "canceled" } else { "failed" };
                self.finish(
                    shared,
                    status,
                    Some(format!("flowd_get_execution_failed: {e}")),
                    None,
                    None,
                    None,
                    false,
                );
                return;
            }
        };
        // What ran the steps, and the end of what each printed. The bound that ended a step names the failure.
        // A limit a failed step reached without being ended for it is said after the step's own exit.
        let (run, output, stop, reached) = run_of(&state.step_runs_json);
        let failure = stop.or(match (failure, reached) {
            (Some(failure), Some(reached)) => Some(format!("{failure}; {reached}")),
            (failure, _) => failure,
        });
        // Sharp's trace, when the run asked for one. The trace is JSON text inside flowd's JSON text.
        let selection = serde_json::from_str::<Value>(&state.selection_json)
            .ok()
            .filter(Value::is_object)
            .map(|mut s| {
                let trace = s["trace_json"]
                    .as_str()
                    .and_then(|t| serde_json::from_str::<Value>(t).ok())
                    .unwrap_or(Value::Null);
                if let Some(o) = s.as_object_mut() {
                    o.remove("trace_json");
                }
                s["trace"] = trace;
                s
            });
        self.update(shared, |e| {
            e.logs.push_str(&output);
            e.run = run;
            e.selection = selection;
        });
        // The output is in `logs` once. The artifact keeps the numbers and not a second copy of the text.
        let mut attempt = serde_json::to_value(&state).ok();
        if let Some(a) = attempt.as_mut().and_then(Value::as_object_mut) {
            a.remove("step_runs_json");
            // The trace is in the report's `selection` once.
            a.remove("selection_json");
        }
        let terminal = is_terminal(&state.status);
        if state.status == "succeeded" && !state.receipt_json.is_empty() {
            match serde_json::from_str::<Value>(&state.receipt_json) {
                Ok(receipt) => {
                    self.finish(
                        shared,
                        "succeeded",
                        None,
                        Some(format!("flowd attempt {} succeeded", state.execution_id)),
                        Some(receipt),
                        attempt,
                        terminal,
                    );
                }
                Err(e) => self.finish(
                    shared,
                    "failed",
                    Some(format!("flowd_receipt_unreadable: {e}")),
                    None,
                    None,
                    attempt,
                    terminal,
                ),
            }
            return;
        }
        if state.status == "succeeded" {
            // flowd signed nothing: it holds no receipt key, or the attempt was not whole. Never green.
            self.finish(
                shared,
                "failed",
                Some("flowd_signed_no_receipt".into()),
                None,
                None,
                attempt,
                terminal,
            );
            return;
        }
        if cancel || matches!(state.status.as_str(), "cancelled" | "cancelling") {
            self.finish(shared, "canceled", None, None, None, attempt, terminal);
            return;
        }
        let why = failure
            .or_else(|| (!state.failure_reason.is_empty()).then(|| state.failure_reason.clone()))
            .unwrap_or_else(|| format!("attempt_status_{}", state.status));
        self.finish(shared, "failed", Some(why), None, None, attempt, terminal);
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        shared: &Shared,
        status: &str,
        error: Option<String>,
        summary: Option<String>,
        receipt: Option<Value>,
        attempt: Option<Value>,
        flowd_terminal: bool,
    ) {
        self.update(shared, |e| {
            e.done = Some(Final {
                status: status.to_string(),
                summary,
                error,
                receipt,
                attempt,
                flowd_terminal,
            });
        });
    }
}

/// flowd's attempt statuses after which nothing of the attempt is alive.
fn is_terminal(status: &str) -> bool {
    matches!(
        status,
        "succeeded" | "failed" | "cancelled" | "abandoned" | "expired"
    )
}

fn pin_of(doc: &Value) -> Result<Pin, &'static str> {
    let text = |k: &str| {
        doc[k]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let operation_id = text("operation_id").ok_or("missing_operation_id")?;
    if !operation_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || operation_id.len() > 64
    {
        return Err("invalid_operation_id");
    }
    if doc["kind"].as_str() != Some("ci") {
        return Err("unsupported_kind");
    }
    let project_id = text("project_id").ok_or("missing_project_id")?;
    let commit_sha = text("commit_sha").ok_or("missing_commit_sha")?;
    if commit_sha.len() != 40 || !commit_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid_commit_sha");
    }
    let params = &doc["params"];
    let workflow_digest = params["workflow_digest"]
        .as_str()
        .filter(|s| s.starts_with("sha256:"))
        .map(str::to_string)
        .ok_or("missing_workflow_digest")?;
    let workflow_version = match &params["workflow_version"] {
        Value::Null => String::new(),
        Value::String(v) if forge_flowd_protocol::GateFlowPin::digest_is_sha256(v) => v.clone(),
        _ => return Err("invalid_workflow_version"),
    };
    let accept_reuse_receipt = match &params["accept_reuse_receipt"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => return Err("invalid_accept_reuse_receipt"),
    };
    // `params.selection` is Platform's own: `{base_oid, force_full}`. Anything else in its place is refused.
    let (selection_base_oid, selection_force_full) = match &params["selection"] {
        Value::Null => (String::new(), String::new()),
        Value::Object(o) => {
            let base = o
                .get("base_oid")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if base.len() != 40 || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("invalid_selection");
            }
            let force = match o.get("force_full") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(why)) if why.len() <= 200 => why.clone(),
                _ => return Err("invalid_selection"),
            };
            (base.to_string(), force)
        }
        _ => return Err("invalid_selection"),
    };
    if params["sandbox"].as_str() != Some("docker") {
        return Err("unsupported_sandbox");
    }
    Ok(Pin {
        operation_id,
        project_id,
        commit_sha,
        workflow_digest,
        workflow_version,
        accept_reuse_receipt,
        selection_base_oid,
        selection_force_full,
        tool_version: text("tool_version").ok_or("missing_tool_version")?,
        policy_version: text("policy_version").ok_or("missing_policy_version")?,
        manifest_digest: text("manifest_digest").ok_or("missing_manifest_digest")?,
    })
}

fn artifact(name: &str, bytes: &[u8], mime: &str) -> Value {
    json!({
        "name": name,
        "content_base64": base64_standard(bytes),
        "sha256": hex_lower(&Sha256::digest(bytes)),
        "mime_type": mime,
    })
}

/// Standard base64 with padding, which is what Platform's artifact check decodes.
fn base64_standard(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn report_of(e: &Entry) -> Value {
    let pin = &e.pin;
    let mut r = json!({
        "operation_id": pin.operation_id,
        "tool_version": pin.tool_version,
        "policy_version": pin.policy_version,
        "commit_sha": pin.commit_sha,
        "manifest_digest": pin.manifest_digest,
        "logs": e.logs,
    });
    let Some(done) = &e.done else {
        r["status"] = if e.cancel_requested {
            "canceling".into()
        } else if e.execution_id.is_some() {
            "running".into()
        } else {
            "queued".into()
        };
        if let Some(why) = &e.waiting {
            r["summary"] = why.clone().into();
        }
        return r;
    };
    r["status"] = done.status.clone().into();
    r["summary"] = done.summary.clone().map(Value::from).unwrap_or(Value::Null);
    r["error"] = done.error.clone().map(Value::from).unwrap_or(Value::Null);
    let mut artifacts = Vec::new();
    if let Some(attempt) = &done.attempt {
        artifacts.push(artifact(
            "attempt.json",
            attempt.to_string().as_bytes(),
            "application/json",
        ));
    }
    if let Some(receipt) = &done.receipt {
        artifacts.push(artifact(
            "flowd-receipt.json",
            receipt.to_string().as_bytes(),
            "application/json",
        ));
        r["receipt"] = receipt.clone();
    }
    r["artifacts"] = artifacts.into();
    if let Some(run) = &e.run {
        r["run"] = run.clone();
    }
    if let Some(selection) = &e.selection {
        r["selection"] = selection.clone();
    }
    // Empty lists only when flowd reports the attempt ended. Otherwise the lists are left out, which Platform
    // never reads as "nothing survives".
    if done.flowd_terminal || (e.execution_id.is_none() && done.status == "canceled") {
        r["inventory"] = json!({ "children": [], "credential_grants": [] });
    }
    r
}

// ---- The HTTP listener ----

/// Serve the three calls on `listener` until the process ends.
pub async fn serve(adapter: Arc<Adapter>, listener: tokio::net::TcpListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let adapter = Arc::clone(&adapter);
        tokio::spawn(async move {
            let _ = handle(adapter, stream).await;
        });
    }
}

async fn handle(adapter: Arc<Adapter>, mut stream: tokio::net::TcpStream) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 64 * 1024 {
            return respond(&mut stream, 431, &json!({ "error": "headers_too_large" })).await;
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY {
        return respond(&mut stream, 413, &json!({ "error": "body_too_large" })).await;
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);

    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let (status, doc) = match (method, segments.as_slice()) {
        ("POST", ["operations"]) => adapter.submit(&body),
        ("GET", ["operations", id]) => match adapter.report(id) {
            Some(r) => (200, r),
            None => (404, json!({ "error": "unknown_operation" })),
        },
        ("POST", ["operations", id, "cancel"]) => {
            if adapter.cancel(id).await {
                (202, json!({ "operation_id": id }))
            } else {
                (404, json!({ "error": "unknown_operation" }))
            }
        }
        _ => (404, json!({ "error": "not_found" })),
    };
    respond(&mut stream, status, &doc).await
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

async fn respond(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    doc: &Value,
) -> std::io::Result<()> {
    let body = doc.to_string();
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}

/// Parse `--listen` into a loopback address.
pub fn parse_listen(text: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = text.parse().map_err(|e| format!("--listen {text}: {e}"))?;
    require_loopback(&addr)?;
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op() -> Value {
        json!({
            "operation_id": "op-1234", "dispatch_id": "d", "request_id": "r", "tenant_id": "t",
            "project_id": "proj", "kind": "ci", "repository": "repo",
            "commit_sha": "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            "snapshot_id": "s", "manifest_digest": "sha256:aa", "tool_version": "t/1",
            "policy_version": "ci-policy/1",
            "params": { "operation": "run", "workflow_digest": "sha256:bb", "sandbox": "docker" }
        })
    }

    #[test]
    fn a_well_formed_ci_operation_pins_every_binding() {
        let pin = pin_of(&op()).unwrap();
        assert_eq!(pin.project_id, "proj");
        assert_eq!(pin.workflow_digest, "sha256:bb");
    }

    #[test]
    fn an_operation_that_is_not_a_pinned_docker_ci_run_is_refused() {
        for (field, value, want) in [
            ("kind", json!("task"), "unsupported_kind"),
            ("commit_sha", json!("abc"), "invalid_commit_sha"),
            ("project_id", Value::Null, "missing_project_id"),
            ("operation_id", json!("../x"), "invalid_operation_id"),
        ] {
            let mut doc = op();
            doc[field] = value;
            assert_eq!(pin_of(&doc).unwrap_err(), want, "{field}");
        }
        let mut doc = op();
        doc["params"]["workflow_digest"] = Value::Null;
        assert_eq!(pin_of(&doc).unwrap_err(), "missing_workflow_digest");
        let mut doc = op();
        doc["params"]["sandbox"] = json!("none");
        assert_eq!(pin_of(&doc).unwrap_err(), "unsupported_sandbox");
    }

    #[test]
    fn base64_matches_the_standard_vectors() {
        assert_eq!(base64_standard(b""), "");
        assert_eq!(base64_standard(b"f"), "Zg==");
        assert_eq!(base64_standard(b"fo"), "Zm8=");
        assert_eq!(base64_standard(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn only_a_loopback_listener_is_accepted() {
        assert!(parse_listen("127.0.0.1:9").is_ok());
        assert!(parse_listen("[::1]:9").is_ok());
        assert!(parse_listen("0.0.0.0:9").is_err());
        assert!(parse_listen("10.0.0.5:9").is_err());
    }
}
