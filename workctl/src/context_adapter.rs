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

/// Resolve and pin the workspace and the advice before the step runs. A pin
/// that cannot be taken is an error, so the step never runs on context it was
/// not shown.
pub fn pin_before_step(
    settings: &ContextSettings,
    root: &std::path::Path,
    step_id: &str,
) -> Result<contextctl::workctl::Pinned, String> {
    let cfg = settings.config(root)?;
    let store = contextctl::coding::session::open_store(&cfg)?;
    contextctl::workctl::pin_step(&store, &cfg, step_id, crate::now_secs())
}

/// Capture what the step was given and what it said, under the vendor that
/// answered. The receipt is checked against the retained bytes first, so only
/// an exact delivery is recorded. The receipt is captured before the reply, so
/// the capture order reads as delivery then observation.
pub fn capture_after_step(
    settings: &ContextSettings,
    root: &std::path::Path,
    vendor: &str,
    step_id: &str,
    pinned: &contextctl::workctl::Pinned,
    reply: &str,
) -> Result<(), String> {
    let cfg = settings.config(root)?;
    let store = contextctl::coding::session::open_store(&cfg)?;
    contextctl::workctl::verify_receipt(&store, pinned)?;
    let mut stream = contextctl::coding::session::open_stream(&store, &cfg)?;
    contextctl::workctl::capture_observation(
        &mut stream,
        vendor,
        step_id,
        &format!("delivered receipt {}", pinned.receipt),
    )?;
    contextctl::workctl::capture_observation(&mut stream, vendor, step_id, reply)?;
    Ok(())
}
