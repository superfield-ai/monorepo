//! Step execution on a runtime provider (`fastenv::backend::Backend`, the contract `melt-runtime` calls).
//!
//! One step is `create`, `prepare`, `activate`, then a bounded wait for the exact incarnation to exit. Every
//! refusal comes from the provider and the shared `Capabilities::admit` check, so a capability the provider has not
//! proven (image tree and volume mounts in the native job, files, ports, `ccsd-proxy`) is an unsupported step, never
//! a weaker run. Nothing here selects a provider: the caller hands one in, and the legacy launcher is not a fallback.
//! An `unknown` operation is never retried. Evidence in `tests/runtime_adapter.rs` is advisory (an in-process fake).
use crate::runner::{CancelToken, StepExecutor, StepOutcome, StepRequest};
use fastenv::backend::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

pub struct RuntimeStepExecutor<'a> {
    backend: &'a dyn Backend,
    session: SessionId,
    /// Deployment name in the graph to its pinned spec (digest-named image). A name with no entry is refused.
    catalog: BTreeMap<String, ServiceSpec>,
    pub poll_interval: Duration,
    pub max_polls: u32,
    live: Mutex<BTreeMap<String, Vec<(Scope, IncarnationId)>>>,
}

fn uuid(parts: &[&str]) -> String {
    let h = Sha256::digest(parts.join("\u{1f}").as_bytes());
    let x: String = h.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &x[0..8],
        &x[8..12],
        &x[12..16],
        &x[16..20],
        &x[20..32]
    )
}

fn fatal(m: impl Into<String>) -> StepOutcome {
    StepOutcome::Fatal(m.into())
}

impl<'a> RuntimeStepExecutor<'a> {
    pub fn new(
        backend: &'a dyn Backend,
        session: SessionId,
        catalog: BTreeMap<String, ServiceSpec>,
    ) -> Self {
        Self {
            backend,
            session,
            catalog,
            poll_interval: Duration::from_millis(20),
            max_polls: 500,
            live: Default::default(),
        }
    }

    fn envelope(
        &self,
        scope: &Scope,
        key: &[&str],
        inc: Option<IncarnationId>,
        body: Mutation,
    ) -> Result<Envelope, String> {
        Ok(Envelope {
            protocol: PROTOCOL_VERSION,
            session: self.session.clone(),
            request: RequestId::parse(&uuid(key)).map_err(|e| e.to_string())?,
            scope: scope.clone(),
            expected_generation: None,
            incarnation: inc,
            body,
        })
    }

    /// Submit and wait for a terminal operation. Refusals, failures and unknown outcomes end the step.
    fn submit(
        &self,
        env: &Envelope,
        cancel: &CancelToken,
    ) -> Result<serde_json::Value, StepOutcome> {
        let caps = self
            .backend
            .capabilities()
            .map_err(|e| fatal(format!("capabilities: {e}")))?;
        caps.admit(env).map_err(|r| {
            fatal(format!(
                "unsupported by provider ({}): {}",
                r.field, r.reason
            ))
        })?;
        let mut op = match self.backend.submit(env) {
            Ok(op) => op,
            Err(BackendError::NotSent(m)) => {
                return Err(StepOutcome::Retryable(format!("not sent: {m}")))
            }
            Err(e) => return Err(fatal(format!("provider: {e}"))),
        };
        for _ in 0..self.max_polls {
            match op.state {
                OperationState::Succeeded { result } => return Ok(result),
                OperationState::Failed { reason } => {
                    return Err(fatal(format!("operation failed: {reason}")))
                }
                OperationState::Unknown { reason } => {
                    return Err(fatal(format!("unknown outcome, not retried: {reason}")))
                }
                OperationState::Pending => {}
            }
            if cancel.is_cancelled() {
                return Err(StepOutcome::Cancelled);
            }
            std::thread::sleep(self.poll_interval);
            op = self
                .backend
                .operation(&self.session, &env.request)
                .map_err(|e| fatal(format!("operation lookup: {e}")))?;
        }
        Err(fatal("operation stayed pending past its bound"))
    }

    fn view(&self, scope: &Scope) -> Result<Option<ServiceView>, String> {
        let s = self.backend.snapshot(scope).map_err(|e| e.to_string())?;
        Ok(s.services.into_iter().find(|v| &v.scope == scope))
    }

    fn stop(&self, execution: &str, scope: &Scope, inc: &IncarnationId) -> bool {
        let key = [execution, scope.service_id.as_str(), "stop", inc.as_str()];
        if let Ok(env) = self.envelope(
            scope,
            &key,
            Some(inc.clone()),
            Mutation::Stop { grace_secs: 5 },
        ) {
            let _ = self.submit(&env, &CancelToken::default());
        }
        matches!(self.view(scope), Ok(Some(v)) if matches!(v.lifecycle, Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed))
            || matches!(self.view(scope), Ok(None))
    }
}

impl StepExecutor for RuntimeStepExecutor<'_> {
    fn run(&self, req: &StepRequest) -> StepOutcome {
        let Some(base) = self.catalog.get(req.deployment) else {
            return fatal(format!(
                "deployment `{}` has no pinned spec",
                req.deployment
            ));
        };
        let (Ok(dep), Ok(svc)) = (
            DeploymentId::parse(req.execution),
            ServiceId::parse(req.node),
        ) else {
            return fatal(
                "execution and node ids must be provider labels ([A-Za-z0-9_-], at most 64)",
            );
        };
        let scope = Scope {
            deployment_id: dep,
            service_id: svc,
        };
        let mut spec = base.clone();
        spec.env
            .insert("FLOW_EFFECT_KEY".into(), req.effect_key.into());
        spec.env
            .insert("FLOW_ATTEMPT".into(), req.attempt.to_string());
        let att = req.attempt.to_string();
        let k = |op: &'static str| [req.execution, req.node, att.as_str(), op];
        let run = || -> Result<StepOutcome, StepOutcome> {
            let create = self
                .envelope(&scope, &k("create"), None, Mutation::Create { spec })
                .map_err(fatal)?;
            self.submit(&create, req.cancel)?;
            let prepare = self
                .envelope(&scope, &k("prepare"), None, Mutation::Prepare)
                .map_err(fatal)?;
            let prepared = self.submit(&prepare, req.cancel)?;
            let inc = prepared
                .get("incarnation")
                .and_then(|v| v.as_str())
                .and_then(|s| IncarnationId::parse(s).ok())
                .ok_or_else(|| fatal("prepare reported no incarnation"))?;
            self.live
                .lock()
                .unwrap()
                .entry(req.execution.into())
                .or_default()
                .push((scope.clone(), inc.clone()));
            let act = self
                .envelope(
                    &scope,
                    &k("activate"),
                    Some(inc.clone()),
                    Mutation::Activate,
                )
                .map_err(fatal)?;
            self.submit(&act, req.cancel)?;
            for _ in 0..self.max_polls {
                if req.cancel.is_cancelled() {
                    return Ok(StepOutcome::Cancelled);
                }
                match self.view(&scope).map_err(fatal)? {
                    Some(v) if v.incarnation.as_ref() == Some(&inc) => {
                        match (v.lifecycle, v.exit) {
                            (Lifecycle::Exited, Some(ExitView::Code(0))) => {
                                self.live
                                    .lock()
                                    .unwrap()
                                    .entry(req.execution.into())
                                    .or_default()
                                    .retain(|(_, i)| i != &inc);
                                return Ok(StepOutcome::Acknowledged);
                            }
                            (Lifecycle::Exited | Lifecycle::Failed, exit) => {
                                self.live
                                    .lock()
                                    .unwrap()
                                    .entry(req.execution.into())
                                    .or_default()
                                    .retain(|(_, i)| i != &inc);
                                return Ok(StepOutcome::Retryable(format!("exit {exit:?}")));
                            }
                            _ => {}
                        }
                    }
                    Some(_) => return Err(fatal("the incarnation changed under the step")),
                    None => return Err(fatal("the service vanished")),
                }
                std::thread::sleep(self.poll_interval);
            }
            Err(fatal("step did not exit within its bound"))
        };
        run().unwrap_or_else(|o| o)
    }

    fn cancel(&self, execution: &str) {
        let items: Vec<_> = self
            .live
            .lock()
            .unwrap()
            .get(execution)
            .cloned()
            .unwrap_or_default();
        for (scope, inc) in items {
            if self.stop(execution, &scope, &inc) {
                self.live
                    .lock()
                    .unwrap()
                    .entry(execution.into())
                    .or_default()
                    .retain(|(_, i)| i != &inc);
            }
        }
    }

    fn active_children(&self, execution: &str) -> usize {
        self.live.lock().unwrap().get(execution).map_or(0, Vec::len)
    }
}
