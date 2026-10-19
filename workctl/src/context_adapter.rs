// The opt-in context a flow step is pinned to before it runs and captured
// after (`ctx-workctl-adapter`, `docs/contextctl/architecture.md` §11.1).
//
// Off unless `flow auto --context-store <dir>` names a namespace store. The
// flow engine calls `pin_before_step` before the agent runs and
// `capture_after_step` once the reply is known. workctl keeps the sequencing,
// the agent invocation and the workspace; contextctl keeps only the receipt
// and the captured observations inside that store.

/// Where the context namespace lives. Naming it is the opt-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextSettings {
    pub store_dir: String,
    /// Session log files captured after every prompt step, in the order given.
    /// Empty by default. A declared file that is missing is recorded as
    /// unreadable, never skipped.
    pub session_logs: Vec<std::path::PathBuf>,
}

impl ContextSettings {
    fn config(&self, root: &std::path::Path) -> Result<contextctl::coding::CodingConfig, String> {
        let root = root
            .to_str()
            .ok_or_else(|| format!("the workspace path {} is not valid UTF-8", root.display()))?;
        let mut cfg = contextctl::coding::CodingConfig::new(root, &self.store_dir);
        // A workctl step runs no test command of its own, so the profile needs
        // the workspace present and not retained result evidence.
        cfg.recovery_profile = contextctl::continuation::Profile::WorkspacePresent;
        Ok(cfg)
    }
}

/// Open the namespace store, waiting briefly when another handle still holds
/// its writer lock. A handle opened by a concurrent thread's child process can
/// keep the lock's descriptor open for a moment after its owner has dropped
/// it. Waiting is bounded, and a writer that really holds the lock still fails.
fn open_namespace(
    cfg: &contextctl::coding::CodingConfig,
) -> Result<contextctl::store::NamespaceStore, String> {
    const ATTEMPTS: u32 = 200;
    let mut attempt = 0;
    loop {
        match contextctl::coding::session::open_store(cfg) {
            Err(e) if e.contains("held by another writer") && attempt + 1 < ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

/// Resolve and pin the workspace and the advice before the step runs. A pin
/// that cannot be taken is an error, so the step never runs on context it was
/// not shown.
pub fn pin_before_step(
    settings: &ContextSettings,
    root: &std::path::Path,
    step_id: &str,
) -> Result<contextctl::workctl::Pinned, String> {
    let cfg = settings.config(root)?;
    let store = open_namespace(&cfg)?;
    contextctl::workctl::pin_step(&store, &cfg, step_id, crate::now_secs())
}

/// Compose the continuation of this session for the next step. Called before
/// the agent runs, so a refused continuation refuses the step rather than
/// hiding context. It does not advance the checkpoint: a step that fails
/// before its capture was never delivered, so its retry (on the same or
/// another vendor) is handed the same events. [`capture_after_step`] advances
/// the checkpoint through `boundary` once the step's capture is durable.
///
/// Returns `None` when nothing has been captured yet.
pub fn continue_before_step(
    settings: &ContextSettings,
    root: &std::path::Path,
) -> Result<Option<contextctl::workctl::Continuation>, String> {
    let cfg = settings.config(root)?;
    let store = open_namespace(&cfg)?;
    let stream = contextctl::coding::session::open_stream(&store, &cfg)?;
    contextctl::workctl::continuation(
        &store,
        &stream,
        &cfg,
        root,
        contextctl::workctl::CONTINUATION_BUDGET,
    )
}

/// What one step produced for its capture: the vendor that answered, the
/// receipt it was pinned to, the continuation it was handed, and its reply and
/// outcome. Grouped so the capture call stays readable.
#[derive(Debug, Clone, Copy)]
pub struct StepCapture<'a> {
    pub vendor: &'a str,
    pub step_id: &'a str,
    pub pinned: &'a contextctl::workctl::Pinned,
    pub handed: Option<&'a contextctl::workctl::Continuation>,
    pub reply: &'a str,
    pub outcome: &'a str,
}

/// Capture what the step was given, what it said, the declared session logs
/// and the outcome of its vendor call, all under the vendor that answered. The
/// receipt is checked against the retained bytes first, so only an exact
/// delivery is recorded. The order is delivery, reply, logs, then outcome.
///
/// `handed` is the continuation the step was given before it ran. Once the
/// capture is durable the checkpoint advances through its boundary, so the
/// next step is handed only what this step did not already receive.
///
/// Returns the coverage limits the capture carries, one line each. An empty
/// list means the logs were whole and the stream holds no gap or truncation.
pub fn capture_after_step(
    settings: &ContextSettings,
    root: &std::path::Path,
    step: &StepCapture<'_>,
) -> Result<Vec<String>, String> {
    let StepCapture { vendor, step_id, pinned, handed, reply, outcome } = *step;
    let cfg = settings.config(root)?;
    let store = open_namespace(&cfg)?;
    contextctl::workctl::verify_receipt(&store, pinned)?;
    let mut stream = contextctl::coding::session::open_stream(&store, &cfg)?;
    contextctl::workctl::capture_observation(
        &mut stream,
        vendor,
        step_id,
        &format!("delivered receipt {}", pinned.receipt),
    )?;
    contextctl::workctl::capture_observation(&mut stream, vendor, step_id, reply)?;
    let mut limits = Vec::new();
    for log in &settings.session_logs {
        let captured = contextctl::workctl::capture_session_log(&mut stream, vendor, step_id, log)?;
        limits.extend(captured.limits);
    }
    contextctl::workctl::capture_tool_outcome(&mut stream, vendor, step_id, "vendor-call", outcome)?;
    limits.extend(contextctl::workctl::capture_limits(&stream).limits);
    if let Some(handed) = handed.filter(|h| h.boundary > 0) {
        contextctl::coding::session::checkpoint_through(&store, &stream, &cfg, handed.boundary)?;
    }
    Ok(limits)
}
