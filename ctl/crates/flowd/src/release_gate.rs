//! The `release-tag` gate command's resolution (`product-release-tags`,
//! `product-release-tags-sender`), split out of [`crate::gate`] to keep that
//! file under the navigation ceiling. The tag push itself is
//! [`crate::release::perform_tag`].

use crate::gate::{
    attempt_profile_admissible, audit, check_push_credential, workflow_mismatch_reason, GateContext,
};
use crate::policy::{match_policy_at, PolicyOutcome};
use forge_core::bound::wire::GateRequest;
use std::path::Path;

/// `release-tag` (`product-release-tags`): push `<group>/v<version>` for one
/// exact commit whose group gate flowd itself recorded green. The request
/// names the group (as `feature_id`, so a policy entry's `features` list
/// grants per group) and the version; `args` carries `group`, `version`,
/// `head_sha` and the group's `workflow_hash`.
pub(crate) fn resolve_release_tag(
    request: &GateRequest,
    ctx: &GateContext,
    log_root: &Path,
    uid: u32,
    pid: u32,
    policy_entry: usize,
    now: u64,
) -> forge_core::bound::wire::GateResponse {
    use forge_core::bound::wire::GateResponse;
    let started = std::time::Instant::now();
    let arg = |k: &str| {
        request
            .args
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
    };
    let (group, version, head_sha, workflow_hash) = (
        arg("group"),
        arg("version"),
        arg("head_sha"),
        arg("workflow_hash"),
    );
    let refuse = |reason: String| {
        audit(
            log_root,
            uid,
            pid,
            request,
            "refused",
            &reason,
            Some(policy_entry),
        );
        GateResponse::Refused { reason, fix: None }
    };
    let fail = |message: String| {
        audit(
            log_root,
            uid,
            pid,
            request,
            "error",
            &message,
            Some(policy_entry),
        );
        GateResponse::Error {
            error_kind: "internal".to_string(),
            message,
        }
    };

    if group.is_empty() || version.is_empty() {
        return refuse("a release request must name a group and a version".to_string());
    }
    if request.feature_id != group {
        return refuse(format!(
            "release request names group {group} but the policy-matched id is {:?}; they must be \
             the same",
            request.feature_id
        ));
    }
    // The ledger records the group each run was for: a green line for another
    // group (or an old line that names none) at the same sha and hash is not
    // this group's gate.
    if !crate::ledger::has_passing_run_for_group(
        log_root,
        &request.project,
        group,
        head_sha,
        workflow_hash,
    ) {
        return refuse(format!(
            "flowd has no passing run of group {group}'s gate for {head_sha} under workflow hash \
             {workflow_hash}; nothing was tagged. {}",
            workflow_mismatch_reason(request, log_root, head_sha, workflow_hash)
        ));
    }
    let Some(push) = ctx.push.as_ref() else {
        let config = ctx.config_path.as_ref().map_or_else(
            || "the config flowd loaded".to_string(),
            |p| p.display().to_string(),
        );
        return fail(format!(
            "this node has no push: configured in {config} — release-tag cannot push a tag anywhere"
        ));
    };
    let Some(key) = ctx.receipt_key.as_ref() else {
        return refuse(
            "this node has no receipt key, so a tag push could not be signed; nothing was tagged"
                .to_string(),
        );
    };
    if let Err(reason) = check_push_credential(request, ctx, push) {
        return refuse(format!("{reason}; nothing was tagged"));
    }
    if let Err(reason) = release_evidence_check(request, ctx, head_sha, now) {
        return refuse(reason);
    }

    let reg_project = ctx.registered_projects.get(&request.project);
    let caller_repo = reg_project
        .map(|p| p.repository.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| request.repo.clone());
    let outcome = crate::release::perform_tag(crate::release::TagArgs {
        project: &request.project,
        group,
        version,
        commit: head_sha,
        trunk: arg("trunk"),
        workflow_hash,
        caller_repo: Path::new(&caller_repo),
        repos_root: &ctx.repos_root,
        push,
        key,
        now,
        policy_check: {
            let policy = ctx.policy.clone();
            let policy_path = ctx.loaded_policy_path().to_path_buf();
            let (p, c, f) = (
                request.project.clone(),
                request.command.clone(),
                request.feature_id.clone(),
            );
            Some(std::sync::Arc::new(move || {
                match match_policy_at(
                    &policy,
                    &policy_path,
                    uid,
                    &p,
                    &c,
                    &f,
                    now + started.elapsed().as_secs(),
                ) {
                    PolicyOutcome::Allowed(_) => Ok(()),
                    PolicyOutcome::Refused(r) => Err(r.reason),
                }
            }))
        },
    });
    match outcome {
        crate::release::TagOutcome::Done { tag, receipt } => {
            let detail = format!(
                "tagged {}/{tag} at {head_sha} (pushed={}, receipt key {})",
                push.remote, receipt.payload.pushed, receipt.payload.key_id
            );
            // `ci-scheduled-and-tag-triggered-runs`: a tag flowd just pushed
            // starts the project's matching `on_tag` profiles on the next
            // scheduler tick. A tag that already existed starts nothing.
            if receipt.payload.pushed {
                crate::triggers::queue_tag(
                    log_root,
                    &request.project,
                    &caller_repo,
                    uid,
                    &tag,
                    head_sha,
                );
            }
            if let Err(e) = crate::release::append_tag_receipt(log_root, &receipt) {
                return fail(format!(
                    "{detail}, but the receipt could not be recorded: {e}"
                ));
            }
            audit(
                log_root,
                uid,
                pid,
                request,
                "done",
                &detail,
                Some(policy_entry),
            );
            GateResponse::Done {
                output: serde_json::json!({
                    "tag": tag,
                    "commit": head_sha,
                    "pushed": receipt.payload.pushed,
                    "receipt": receipt,
                })
                .to_string(),
            }
        }
        crate::release::TagOutcome::Refused(reason) => refuse(reason),
        crate::release::TagOutcome::Error(message) => fail(message),
    }
}

/// On a protected node, or for a project naming trusted executors, a tag needs
/// the same verified execution receipt a merge does.
fn release_evidence_check(
    request: &GateRequest,
    ctx: &GateContext,
    head_sha: &str,
    now: u64,
) -> Result<(), String> {
    let protected = ctx.install_profile == forge_flowd_protocol::InstallProfile::Protected;
    let Some(rp) = ctx.registered_projects.get(&request.project) else {
        return if protected {
            Err(format!(
                "protected gate: project {} is not registered in {}, so no trusted \
                 receipt key set exists to verify evidence for {head_sha}",
                request.project,
                ctx.loaded_policy_path().display()
            ))
        } else {
            Ok(())
        };
    };
    if !protected && rp.trusted_executors.is_empty() {
        return Ok(());
    }
    let mut found: Option<forge_flowd_protocol::ExecutionReceipt> = request
        .args
        .get("receipt_json")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str(s).ok())
        .or_else(|| {
            request
                .args
                .get("receipt")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
        });
    if found.is_none() {
        if let Some(Ok(attempts)) = ctx.durable.as_ref().map(|d| d.list_attempts()) {
            found = attempts
                .into_iter()
                .find(|a| {
                    a.project_id == request.project
                        && a.manifest.source_oid == head_sha
                        && a.status == forge_flowd_protocol::AttemptStatus::Succeeded
                        && a.state().may_emit_success()
                        && a.receipt.is_some()
                        && attempt_profile_admissible(ctx, a).is_ok()
                })
                .and_then(|a| a.receipt);
        }
    }
    let Some(receipt) = found else {
        return Err(format!(
            "project {} requires a verified execution receipt from a trusted executor; none \
             found for {head_sha}",
            request.project
        ));
    };
    crate::profile_limits::gate_evidence_check(
        &ctx.execution_profiles,
        &receipt.payload.execution_profile,
    )
    .map_err(|why| format!("execution evidence refused for {head_sha}: {why}"))?;
    crate::receipt::verify_receipt_for_gate(
        &receipt,
        rp,
        head_sha,
        "sha1",
        None,
        now,
        ctx.install_profile,
        &ctx.trust,
    )
    .map(|_| ())
    .map_err(|e| format!("execution receipt verification failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// `flowd-messages-name-loaded-config`: a protected node that does not
    /// know the project names the policy file this daemon loaded, not a
    /// hardcoded system path.
    #[test]
    fn an_unregistered_project_on_a_protected_node_names_the_loaded_policy() {
        let loaded = PathBuf::from("/home/u/.config/flowd/policy.yaml");
        let ctx = GateContext {
            install_profile: forge_flowd_protocol::InstallProfile::Protected,
            policy_path: Some(loaded.clone()),
            ..GateContext::default()
        };
        let request = GateRequest {
            protocol: 1,
            kind: "gate".to_string(),
            command: "merge-feature".to_string(),
            project: "ctl".to_string(),
            feature_id: "f1".to_string(),
            repo: "/home/u/repo".to_string(),
            args: serde_json::json!({}),
            session_token: None,
            admitted_session_id: None,
        };
        let reason = release_evidence_check(&request, &ctx, "abc123", 0).unwrap_err();
        assert!(reason.contains(&loaded.display().to_string()), "{reason}");
        assert!(!reason.contains("/etc/flowd"), "{reason}");
    }
}
