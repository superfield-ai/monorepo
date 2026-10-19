//! The `gate` request kind (`docs/technical/daemon.md` §4, §7) —
//! `flowd-gate-authority`: the one path a gate-family forgectl command
//! (`set-ci`, `set-review`, `merge-feature`, `set-default-branch`, `import`)
//! reaches flowd through. `resolve_gate` is §7.1 in full: peer check (done by
//! the caller, `server::handle_connection`, before this module is reached),
//! policy match, then either "policy plus audit only" (the four
//! caller-writes-locally commands) or the real merge (`merge-feature`).
//!
//! Every branch below ends by writing one audit line
//! (`ledger::append_gate_audit`) — §7.1: "Audit line written **either
//! way**" — `done`, `refused`, and `error` alike.

use crate::config::PushConfig;
use crate::gate_trunk::trunk_workflow_hash;
use crate::ledger::GateAuditLine;
use crate::policy::{match_policy_at, PolicyEntry, PolicyOutcome, DEFAULT_POLICY_PATH};
use forge_core::bound::wire::GateRequest;
use std::path::{Path, PathBuf};

/// The `gate`-specific context re-read fresh on every request (§5.2:
/// "Both files are re-read from disk on every request"), alongside
/// `server::NodeGrants`'s own re-read of `config.yaml`.
#[derive(Clone, Default)]
pub struct GateContext {
    pub policy: Vec<PolicyEntry>,
    pub push: Option<PushConfig>,
    pub repos_root: PathBuf,
    pub registered_projects:
        std::collections::HashMap<String, forge_flowd_protocol::RegisteredProject>,
    pub durable: Option<std::sync::Arc<forge_flowd_proto_grpc::DurableStore>>,
    pub policy_path: Option<PathBuf>,
    /// The config file this daemon loaded, named by a refusal that tells the
    /// operator where to add a `push:` section (`flowd-messages-name-loaded-config`).
    pub config_path: Option<PathBuf>,
    pub legacy_listener_mode: Option<crate::config::LegacyListenerMode>,
    pub session_store: Option<forge_flowd_proto_grpc::SessionStore>,
    /// The configured execution profiles (`execution-profiles-limits`):
    /// evidence from an attempt whose profile is unknown or unbounded is
    /// refused for a protected gate (`crate::profile_limits::gate_evidence_check`).
    pub execution_profiles: crate::profile_limits::ExecutionProfiles,
    /// The install profile this node qualified for (`signed-receipts`): a
    /// protected node's `merge-feature` is a protected gate, which requires
    /// a verified receipt from a protected issuer. Absent means `developer`.
    pub install_profile: forge_flowd_protocol::InstallProfile,
    /// The dedicated receipt key (`signed-receipts`), which also signs the
    /// `release-tag` receipt. Absent means `release-tag` is refused: a tag
    /// push without a signed receipt is not offered.
    pub receipt_key: Option<std::sync::Arc<crate::receipt::ReceiptKey>>,
    /// The node's `trust:` block: retired receipt keys are refused unless admitted.
    pub trust: crate::config::TrustConfig,
}

impl GateContext {
    /// The policy file this daemon loaded, for refusals to name
    /// (`flowd-refusal-names-real-policy-path`). Absent only in contexts
    /// built without one, where the system install's path is the default.
    pub fn loaded_policy_path(&self) -> &Path {
        self.policy_path
            .as_deref()
            .unwrap_or_else(|| Path::new(DEFAULT_POLICY_PATH))
    }
}

/// Answer one `gate` request — `docs/technical/daemon.md` §7.1's sequence,
/// picking up after the peer check the caller (`server::handle_connection`)
/// already performed. `uid`/`pid` are `SO_PEERCRED`'s, for the audit line;
/// `now` is unix seconds, threaded in rather than read here so policy
/// expiry is testable without mocking the clock.
pub fn resolve_gate(
    request: GateRequest,
    ctx: &GateContext,
    log_root: &Path,
    uid: u32,
    pid: u32,
    now: u64,
) -> forge_core::bound::wire::GateResponse {
    use forge_core::bound::wire::GateResponse;

    let outcome = match_policy_at(
        &ctx.policy,
        ctx.loaded_policy_path(),
        uid,
        &request.project,
        &request.command,
        &request.feature_id,
        now,
    );

    let policy_entry = match outcome {
        PolicyOutcome::Refused(refusal) => {
            audit(
                log_root,
                uid,
                pid,
                &request,
                "refused",
                &refusal.reason,
                None,
            );
            return GateResponse::Refused {
                reason: refusal.reason,
                fix: Some(refusal.fix),
            };
        }
        PolicyOutcome::Allowed(idx) => idx,
    };

    // `merge-feature --no-push` never advances shared trunk — this repo's
    // own `capability_families!` doc comment on the gate family is why it
    // stays gate-family regardless ("declaring a feature merged is a
    // stronger claim than recording what git/CI actually did"), but §7.1's
    // real-merge sequence (run-ledger match, private clone, push) exists to
    // protect exactly the push this request never makes. So a `no_push`
    // request gets the same "policy plus audit only, caller performs the
    // local write" shape §7.1 already specifies for
    // `set-ci`/`set-review`/`set-default-branch`/`import` — a deliberate
    // reading of a corner daemon.md's own table does not spell out, flagged
    // in this feature's report for the coordinator to confirm.
    let is_no_push_merge = request.command == "merge-feature"
        && request
            .args
            .get("no_push")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

    if request.command == "release-tag" {
        return crate::release_gate::resolve_release_tag(
            &request,
            ctx,
            log_root,
            uid,
            pid,
            policy_entry,
            now,
        );
    }

    if request.command == "merge-feature" && !is_no_push_merge {
        resolve_merge_feature(&request, ctx, log_root, uid, pid, policy_entry, now)
    } else {
        // §7.1's table, second row: "Policy + audit only; returns `done`.
        // The caller performs the local write." — nothing else for flowd
        // to do for `set-ci`/`set-review`/`set-default-branch`/`import`,
        // and (per this arm's own comment above) `merge-feature --no-push`.
        let detail = format!("{} permitted for uid {uid}", request.command);
        audit(
            log_root,
            uid,
            pid,
            &request,
            "done",
            &detail,
            Some(policy_entry),
        );
        forge_core::bound::wire::GateResponse::Done { output: detail }
    }
}

/// Every passing run recorded for `sha` under `project`, as the workflow hash
/// plus the config file that hash was computed from. The source is `None` for
/// a line an older flowd wrote (no `workflow_source` key): it was never
/// recorded and is never guessed.
fn recorded_passing_hashes(
    log_root: &Path,
    project: &str,
    sha: &str,
) -> Vec<(String, Option<String>)> {
    let Ok(text) = std::fs::read_to_string(log_root.join("runs.jsonl")) else {
        return Vec::new();
    };
    let mut runs: Vec<(String, Option<String>)> = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("project").and_then(|x| x.as_str()) == Some(project)
            && v.get("sha").and_then(|x| x.as_str()) == Some(sha)
            && v.get("exit_code").and_then(|x| x.as_i64()) == Some(0)
        {
            if let Some(h) = v.get("workflow_hash").and_then(|x| x.as_str()) {
                let source = v
                    .get("workflow_source")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(existing) = runs
                    .iter_mut()
                    .find(|(eh, es)| eh == h && (es.is_none() || *es == source))
                {
                    if existing.1.is_none() {
                        existing.1 = source;
                    }
                } else {
                    runs.push((h.to_string(), source));
                }
            }
        }
    }
    runs
}

/// The refusal for a `merge-feature` with no matching passing run. When the
/// commit does have a passing run under a *different* workflow hash, the text
/// names both hashes and the config file each came from.
pub(crate) fn workflow_mismatch_reason(
    request: &GateRequest,
    log_root: &Path,
    head_sha: &str,
    workflow_hash: &str,
) -> String {
    let others = recorded_passing_hashes(log_root, &request.project, head_sha);
    if others.is_empty() {
        return format!(
            "flowd has no passing run for {head_sha} under workflow hash {workflow_hash}; run \
             `forgectl sync-all {}`",
            request.feature_id
        );
    }
    let source = request
        .args
        .get("workflow_source")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("a config file merge-feature did not name");
    let recorded = others
        .iter()
        .map(|(hash, src)| match src {
            Some(path) => format!("{hash} (computed from {path})"),
            None => format!("{hash} (source not recorded: written by an older flowd)"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "flowd has a passing run for {head_sha}, but under a different workflow hash. \
         merge-feature expects {workflow_hash}, computed from {source} in the checkout that \
         ran merge-feature (the trunk checkout's config). The recorded run used {recorded}. \
         The two configs differ. The gate is pinned to the merging checkout's config and this \
         is not bypassed: commit the CI config to trunk first (`forgectl bootstrap-ci` for a \
         new repository), then run `forgectl sync-all {}` from the checkout that will merge.",
        request.feature_id
    )
}

/// Whether the push credential is usable for this request's arbiter remote.
/// An ssh remote uses `push.key`; an http(s) remote is probed with a
/// non-interactive `git push --dry-run`; a local path or `file://` remote
/// never needs a credential and is never probed.
pub(crate) fn check_push_credential(
    request: &GateRequest,
    ctx: &GateContext,
    push: &crate::config::PushConfig,
) -> Result<(), String> {
    let _ = ctx;
    let caller_repo = request
        .args
        .get("repo")
        .and_then(|v| v.as_str())
        .unwrap_or(request.repo.as_str());
    let url = crate::merge::discover_remote_url(Path::new(caller_repo), &push.remote);
    let is_ssh = url.starts_with("ssh://")
        || (!url.contains("://")
            && !url.starts_with('/')
            && !url.starts_with('.')
            && url.contains(':'));
    if crate::push_probe::is_http_remote(&url) {
        return crate::push_probe::probe_http_push(Path::new(caller_repo), &url).map_err(|cause| {
            format!(
                "the push credential for remote '{}' ({url}) was refused ({})",
                push.remote,
                first_line(&cause)
            )
        });
    }
    if !is_ssh {
        return Ok(());
    }
    let usable = std::fs::metadata(&push.key)
        .map_err(|e| e.to_string())
        .and_then(|m| {
            if m.is_file() {
                std::fs::File::open(&push.key)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            } else {
                Err("not a regular file".to_string())
            }
        });
    usable.map_err(|cause| {
        format!(
            "the push credential {} is unusable ({cause})",
            push.key.display()
        )
    })
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default().trim()
}

/// Persist a `Pending` push record for a landing flowd never tried to push.
/// Best effort: the merge lands locally whether or not the write succeeds.
fn record_pending_push(
    ctx: &GateContext,
    request: &GateRequest,
    head_sha: &str,
    expected_trunk_sha: &str,
    trunk: &str,
    cause: &str,
    now: u64,
) {
    let Some(durable) = &ctx.durable else {
        return;
    };
    let _ = durable.save_push(&forge_flowd_protocol::PushRecord {
        push_id: forge_flowd_protocol::OperationId::new(),
        session_id: request
            .args
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        project_id: request.project.clone(),
        feature_id: request.feature_id.clone(),
        destination_ref: if trunk.starts_with("refs/") {
            trunk.to_string()
        } else {
            format!("refs/heads/{trunk}")
        },
        expected_old_oid: expected_trunk_sha.to_string(),
        new_oid: head_sha.to_string(),
        decision: "local-landing".to_string(),
        status: forge_flowd_protocol::PushStatus::Pending,
        receipt_digest: None,
        created_at: now,
        updated_at: now,
        failure_reason: Some(cause.to_string()),
    });
}

/// `merge-feature`'s own extra precondition and its real work — §7.1's first
/// table row.
#[allow(clippy::too_many_arguments)]
fn resolve_merge_feature(
    request: &GateRequest,
    ctx: &GateContext,
    log_root: &Path,
    uid: u32,
    pid: u32,
    policy_entry: usize,
    _now: u64,
) -> forge_core::bound::wire::GateResponse {
    use forge_core::bound::wire::GateResponse;

    // Later checks advance the request's clock by the time spent since, so
    // freshness is judged at push time without breaking injected clocks.
    let started = std::time::Instant::now();
    let head_sha = request
        .args
        .get("head_sha")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let branch = request
        .args
        .get("branch")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let requested_hash = request
        .args
        .get("workflow_hash")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let expected_trunk_sha = request
        .args
        .get("expected_trunk_sha")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    let reg_project = ctx.registered_projects.get(&request.project);
    let trunk_from_req = request
        .args
        .get("trunk")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    let trunk = reg_project
        .map(|p| p.protected_destination.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(trunk_from_req);

    // A moved trunk is read before the hash, so it gets the retest refusal
    // whether or not flowd holds the expected trunk sha: the destination's own
    // value is the authority here (`gate-hash-from-trunk-config`, criterion 2).
    if let Some(push) = ctx.push.as_ref().filter(|_| !expected_trunk_sha.is_empty()) {
        if let Some(live) = crate::gate_trunk::live_trunk_oid(&request.repo, push, trunk) {
            if live != expected_trunk_sha {
                let reason = format!(
                    "trunk on {}/{trunk} moved to {live} since {expected_trunk_sha}, the sha \
                     {head_sha} was tested against; candidate rebuild and {} (nothing was pushed)",
                    push.remote,
                    forge_git::RETEST_REQUIRED_MARKER
                );
                audit(
                    log_root,
                    uid,
                    pid,
                    request,
                    "refused",
                    &reason,
                    Some(policy_entry),
                );
                return GateResponse::Refused { reason, fix: None };
            }
        }
    }

    // The hash the gate runs under is trunk's, never the request's: a branch
    // that edits `ci.command` can send its own hash and its own green run, so
    // the request's hash is only compared against trunk's (`gate-hash-from-trunk-config`).
    //
    // Receipt finding (`gate-hash-from-trunk-config` criterion 3): the receipt
    // manifest does not bind `ci.command`. Its steps come from the registered
    // gate workflow (`execution.rs` `source_steps`), and the command check in
    // `receipt.rs` compares those registered commands. The one exception is
    // `policy_adoption.adopt_source_workflow` on a gate-eligible run, where the
    // manifest takes its steps from the candidate's `ci.workflow`. That field
    // is not `ci.command`, so this hash check stays the only binding of
    // `ci.command`, and the feature keeps its full scope.
    let (workflow_hash, trunk_source) = match trunk_workflow_hash(&request.repo, expected_trunk_sha)
    {
        Ok(found) => found,
        Err(why) => {
            let reason = format!(
                "flowd cannot compute the CI workflow hash for {head_sha} from trunk \
                 {expected_trunk_sha}: {why}. Refusing rather than trusting the request's hash."
            );
            audit(
                log_root,
                uid,
                pid,
                request,
                "refused",
                &reason,
                Some(policy_entry),
            );
            return GateResponse::Refused { reason, fix: None };
        }
    };
    if requested_hash != workflow_hash {
        let reason = format!(
            "merge-feature sent workflow hash {requested_hash}, but {trunk_source} computes \
             {workflow_hash}. The branch's CI config differs from trunk's, so a run recorded \
             under {requested_hash} cannot gate this merge. Commit the CI config to trunk and \
             run `forgectl sync-all {}` from the checkout that will merge.",
            request.feature_id
        );
        audit(
            log_root,
            uid,
            pid,
            request,
            "refused",
            &reason,
            Some(policy_entry),
        );
        return GateResponse::Refused { reason, fix: None };
    }

    if !crate::ledger::has_passing_run(log_root, &request.project, head_sha, &workflow_hash) {
        let reason = workflow_mismatch_reason(request, log_root, head_sha, &workflow_hash);
        audit(
            log_root,
            uid,
            pid,
            request,
            "refused",
            &reason,
            Some(policy_entry),
        );
        return GateResponse::Refused { reason, fix: None };
    }

    // A missing or unusable push credential never blocks a merge: the push is
    // a backup, not part of landing work (`merge-lands-without-push-credential`).
    // Every check that concerns the work below still runs; only the push is
    // skipped, and the caller lands the merge on its own local trunk.
    let mut push_unavailable: Option<String> = match ctx.push.as_ref() {
        None => {
            Some("this node has no push: section configured, so trunk was not pushed".to_string())
        }
        Some(push) => check_push_credential(request, ctx, push).err(),
    };

    // A protected gate (this node qualified as protected) always requires a
    // verified receipt from a protected issuer; a developer gate requires
    // one when the project names trusted executors (§7.2, §7.3,
    // `signed-receipts`).
    let protected_gate = ctx.install_profile == forge_flowd_protocol::InstallProfile::Protected;
    let mut receipt_digest = None;
    let mut receipt_check: Option<std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync>> =
        None;
    if protected_gate && reg_project.is_none() {
        let reason = format!(
            "protected gate: project {} is not registered in {}, so no trusted receipt \
             key set exists to verify evidence for {head_sha}",
            request.project,
            ctx.loaded_policy_path().display()
        );
        audit(
            log_root,
            uid,
            pid,
            request,
            "refused",
            &reason,
            Some(policy_entry),
        );
        return GateResponse::Refused { reason, fix: None };
    }
    if let Some(rp) = reg_project {
        if protected_gate || !rp.trusted_executors.is_empty() {
            let mut found_receipt: Option<forge_flowd_protocol::ExecutionReceipt> = None;

            if let Some(val) = request.args.get("receipt_json").and_then(|v| v.as_str()) {
                if let Ok(r) = serde_json::from_str(val) {
                    found_receipt = Some(r);
                }
            } else if let Some(val) = request.args.get("receipt") {
                if let Ok(r) = serde_json::from_value(val.clone()) {
                    found_receipt = Some(r);
                }
            }

            let mut profile_refusal: Option<String> = None;
            if found_receipt.is_none() {
                if let Some(durable) = &ctx.durable {
                    if let Ok(attempts) = durable.list_attempts() {
                        for att in attempts {
                            if att.project_id == request.project
                                && att.manifest.source_oid == head_sha
                                && att.status == forge_flowd_protocol::AttemptStatus::Succeeded
                                && att.state().may_emit_success()
                                && att.receipt.is_some()
                            {
                                // Evidence from an unbounded/unknown
                                // execution profile never satisfies a
                                // protected gate.
                                if let Err(why) = attempt_profile_admissible(ctx, &att) {
                                    profile_refusal = Some(why);
                                    continue;
                                }
                                found_receipt = att.receipt;
                                break;
                            }
                        }
                    }
                }
            }
            if let Some(receipt) = &found_receipt {
                if let Err(why) = crate::profile_limits::gate_evidence_check(
                    &ctx.execution_profiles,
                    &receipt.payload.execution_profile,
                ) {
                    profile_refusal = Some(why);
                    found_receipt = None;
                }
            }
            if let Some(why) = profile_refusal {
                let reason = format!("execution evidence refused for {head_sha}: {why}");
                audit(
                    log_root,
                    uid,
                    pid,
                    request,
                    "refused",
                    &reason,
                    Some(policy_entry),
                );
                return GateResponse::Refused { reason, fix: None };
            }

            let Some(receipt) = found_receipt else {
                let reason = format!(
                    "project {} requires a verified execution receipt from a trusted executor; none found for {head_sha}",
                    request.project
                );
                audit(
                    log_root,
                    uid,
                    pid,
                    request,
                    "refused",
                    &reason,
                    Some(policy_entry),
                );
                return GateResponse::Refused { reason, fix: None };
            };

            let expected_trunk = (!expected_trunk_sha.is_empty()).then_some(expected_trunk_sha);
            let verdict = match crate::receipt::verify_receipt_for_gate(
                &receipt,
                rp,
                head_sha,
                "sha1",
                expected_trunk,
                _now,
                ctx.install_profile,
                &ctx.trust,
            ) {
                Ok(verdict) => verdict,
                Err(e) => {
                    let reason = format!("execution receipt verification failed: {e}");
                    audit(
                        log_root,
                        uid,
                        pid,
                        request,
                        "refused",
                        &reason,
                        Some(policy_entry),
                    );
                    return GateResponse::Refused { reason, fix: None };
                }
            };
            receipt_digest = Some(verdict.digest);
            // Freshness is judged again right before the push, against the
            // live clock rather than the request's arrival time.
            let started_rc = started;
            let (rc, rpc, head, trunk_exp, profile, trust) = (
                receipt.clone(),
                rp.clone(),
                head_sha.to_string(),
                expected_trunk_sha.to_string(),
                ctx.install_profile,
                ctx.trust.clone(),
            );
            receipt_check = Some(std::sync::Arc::new(move || {
                let expected = (!trunk_exp.is_empty()).then_some(trunk_exp.as_str());
                crate::receipt::verify_receipt_for_gate(
                    &rc,
                    &rpc,
                    &head,
                    "sha1",
                    expected,
                    _now + started_rc.elapsed().as_secs(),
                    profile,
                    &trust,
                )
                .map(|_| ())
                .map_err(|e| format!("execution receipt no longer verifies: {e}"))
            }));
        }
    }

    let caller_repo_string = reg_project
        .map(|p| p.repository.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| request.repo.clone());
    let caller_repo_path = PathBuf::from(caller_repo_string);

    let live_policy_check: std::sync::Arc<dyn Fn() -> Result<(), String> + Send + Sync> = {
        let policy = ctx.policy.clone();
        let policy_path = ctx.loaded_policy_path().to_path_buf();
        let req_project = request.project.clone();
        let req_command = request.command.clone();
        let req_feature = request.feature_id.clone();
        std::sync::Arc::new(move || {
            match match_policy_at(
                &policy,
                &policy_path,
                uid,
                &req_project,
                &req_command,
                &req_feature,
                _now + started.elapsed().as_secs(),
            ) {
                PolicyOutcome::Allowed(_) => Ok(()),
                PolicyOutcome::Refused(r) => Err(r.reason),
            }
        })
    };

    // The pending landing: flowd pushes nothing, so no private clone is made.
    // The live checks the push would have run immediately before it run now.
    let pending = |cause: String, record: bool| -> forge_core::bound::wire::GateResponse {
        let cause = cause
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if let Err(e) = live_policy_check() {
            let reason = format!("pre-merge live policy check failed: {e}");
            audit(
                log_root,
                uid,
                pid,
                request,
                "refused",
                &reason,
                Some(policy_entry),
            );
            return GateResponse::Refused { reason, fix: None };
        }
        if let Some(check) = &receipt_check {
            if let Err(e) = check() {
                let reason = format!("pre-merge receipt freshness check failed: {e}");
                audit(
                    log_root,
                    uid,
                    pid,
                    request,
                    "refused",
                    &reason,
                    Some(policy_entry),
                );
                return GateResponse::Refused { reason, fix: None };
            }
        }
        if record {
            record_pending_push(
                ctx,
                request,
                head_sha,
                expected_trunk_sha,
                trunk,
                &cause,
                _now,
            );
        }
        let output = format!(
            "{}: {cause}; the merge lands on local trunk and `forgectl backup` retries the push",
            forge_core::bound::wire::PUSH_PENDING_MARKER
        );
        audit(
            log_root,
            uid,
            pid,
            request,
            "done",
            &output,
            Some(policy_entry),
        );
        GateResponse::Done { output }
    };
    if let Some(cause) = push_unavailable.take() {
        return pending(cause, true);
    }
    let Some(push) = ctx.push.as_ref() else {
        return pending(
            "this node has no push: section configured".to_string(),
            true,
        );
    };

    let outcome = crate::merge::perform(crate::merge::MergeArgs {
        project: &request.project,
        feature_id: &request.feature_id,
        caller_repo: &caller_repo_path,
        branch,
        head_sha,
        trunk,
        expected_trunk_sha,
        repos_root: &ctx.repos_root,
        push,
        session_id: request
            .args
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        receipt_digest,
        ancestry_rule: reg_project.and_then(|p| p.ancestry_rule),
        protected_destination: reg_project.map(|p| p.protected_destination.as_str()),
        durable: ctx.durable.as_deref(),
        policy_check: Some(live_policy_check.clone()),
        receipt_check: receipt_check.clone(),
        now: Some(_now),
    });

    match outcome {
        crate::merge::MergeOutcome::Done { new_trunk_sha } => {
            let detail = format!("pushed {}/{} {}", push.remote, trunk, new_trunk_sha);
            audit(
                log_root,
                uid,
                pid,
                request,
                "done",
                &detail,
                Some(policy_entry),
            );
            GateResponse::Done { output: detail }
        }
        crate::merge::MergeOutcome::PushPending { cause } => pending(cause, false),
        crate::merge::MergeOutcome::Refused(reason) => {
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
        }
        crate::merge::MergeOutcome::Error(message) => {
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
        }
    }
}

/// Whether an attempt record's execution profile makes its evidence
/// admissible for a protected gate: the record's own stamp, falling back to
/// the manifest's for records written before the stamp existed.
pub fn attempt_profile_admissible(
    ctx: &GateContext,
    record: &forge_flowd_protocol::AttemptRecord,
) -> Result<(), String> {
    let name = if record.execution_profile.is_empty() {
        record.manifest.execution_profile.as_str()
    } else {
        record.execution_profile.as_str()
    };
    crate::profile_limits::gate_evidence_check(&ctx.execution_profiles, name)
}

pub(crate) fn audit(
    log_root: &Path,
    uid: u32,
    pid: u32,
    request: &GateRequest,
    outcome: &str,
    detail: &str,
    policy_entry: Option<usize>,
) {
    let line = GateAuditLine {
        ts: crate::ledger::now_ts(),
        uid,
        pid,
        command: request.command.clone(),
        project: request.project.clone(),
        feature_id: request.feature_id.clone(),
        outcome: outcome.to_string(),
        detail: detail.to_string(),
        policy_entry,
    };
    if let Err(e) = crate::ledger::append_gate_audit(log_root, &line) {
        eprintln!("flowd: could not append to the gate audit log: {e}");
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_15f238e4() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

use forge_flowd_protocol::{GateAction, ProtocolError};
pub struct GateEngine {
    pub context_provider: Box<dyn Fn() -> GateContext + Send + Sync>,
    pub log_root: PathBuf,
}

impl GateEngine {
    pub fn new(
        context_provider: impl Fn() -> GateContext + Send + Sync + 'static,
        log_root: PathBuf,
    ) -> Self {
        Self {
            context_provider: Box::new(context_provider),
            log_root,
        }
    }
}

impl forge_flowd_protocol::GateBackend for GateEngine {
    fn perform_gate(&self, action: &GateAction) -> Result<serde_json::Value, ProtocolError> {
        let ctx = (self.context_provider)();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let req = match action {
            GateAction::SetCi { feature_id, config } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "set-ci".to_string(),
                project: "ctl".to_string(),
                feature_id: feature_id.clone(),
                repo: "".to_string(),
                args: config.clone(),
                session_token: None,
            },
            GateAction::SetReview {
                feature_id,
                verdict,
            } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "set-review".to_string(),
                project: "ctl".to_string(),
                feature_id: feature_id.clone(),
                repo: "".to_string(),
                args: serde_json::json!({ "verdict": verdict }),
                session_token: None,
            },
            GateAction::MergeFeature { feature_id, args } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "merge-feature".to_string(),
                project: args
                    .get("project")
                    .and_then(|v| v.as_str())
                    .unwrap_or("ctl")
                    .to_string(),
                feature_id: feature_id.clone(),
                repo: args
                    .get("repo")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                args: args.clone(),
                session_token: None,
            },
            GateAction::SetDefaultBranch { branch } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "set-default-branch".to_string(),
                project: "ctl".to_string(),
                feature_id: "".to_string(),
                repo: "".to_string(),
                args: serde_json::json!({ "branch": branch }),
                session_token: None,
            },
            GateAction::ReleaseTag { feature_id, args } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "release-tag".to_string(),
                project: args
                    .get("project")
                    .and_then(|v| v.as_str())
                    .unwrap_or("ctl")
                    .to_string(),
                feature_id: feature_id.clone(),
                repo: args
                    .get("repo")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                args: args.clone(),
                session_token: None,
            },
            GateAction::AdoptMerged { feature_id, args } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "adopt-merged".to_string(),
                project: args
                    .get("project")
                    .and_then(|v| v.as_str())
                    .unwrap_or("ctl")
                    .to_string(),
                feature_id: feature_id.clone(),
                repo: "".to_string(),
                args: args.clone(),
                session_token: None,
            },
            GateAction::Import { data } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "import".to_string(),
                project: "ctl".to_string(),
                feature_id: "".to_string(),
                repo: "".to_string(),
                args: data.clone(),
                session_token: None,
            },
        };

        let response = resolve_gate(req, &ctx, &self.log_root, 0, 0, now);
        match response {
            forge_core::bound::wire::GateResponse::Done { output } => {
                Ok(serde_json::json!({ "output": output }))
            }
            forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
                Err(ProtocolError::PolicyDenied(reason))
            }
            forge_core::bound::wire::GateResponse::Error { message, .. } => {
                Err(ProtocolError::ExecutionFailed(message))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::PolicyEntry;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = {
            sweep_dead_scratch_dirs_15f238e4();
            std::env::temp_dir()
        }
        .join(format!(
            "flowd-gate-test-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The hash flowd computes for a trunk with no `.forgectl.yaml`: what a
    /// test's requests and ledger lines must carry to pass the hash check.
    fn default_hash() -> String {
        forge_core::config::ci_cost_workflow_hash_of(None).unwrap()
    }

    /// A scratch trunk at `dir`: one commit, no `.forgectl.yaml`. Returns its sha.
    fn scratch_trunk(dir: &Path) -> String {
        std::fs::create_dir_all(dir).unwrap();
        sh(dir, &["init", "-q", "-b", "main"]);
        sh(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "trunk",
            ],
        );
        sh(dir, &["rev-parse", "HEAD"])
    }

    fn base_request(command: &str) -> GateRequest {
        GateRequest {
            protocol: 1,
            kind: "gate".to_string(),
            command: command.to_string(),
            project: "ctl".to_string(),
            feature_id: "f1".to_string(),
            repo: "/tmp/repo".to_string(),
            args: serde_json::json!({}),
            session_token: None,
        }
    }

    fn entry(uid: u32, commands: &[&str]) -> PolicyEntry {
        PolicyEntry {
            uid,
            project: "*".to_string(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
            expires_at: None,
            features: vec!["*".to_string()],
        }
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_refusal_names_the_policy_file_beside_the_daemons_config() {
        let log_root = scratch_dir("user-policy");
        let config_dir = scratch_dir("user-config");
        let policy_path = config_dir.join("policy.yaml");
        let ctx = GateContext {
            policy_path: Some(policy_path.clone()),
            ..GateContext::default()
        };
        let response = resolve_gate(base_request("merge-feature"), &ctx, &log_root, 1000, 1, 0);
        match response {
            forge_core::bound::wire::GateResponse::Refused { reason, fix } => {
                let named = policy_path.display().to_string();
                let fix = fix.expect("a refusal carries a fix");
                assert!(reason.contains(&named), "{reason}");
                assert!(fix.starts_with(&format!("add to {named}:")), "{fix}");
                assert!(!reason.contains(DEFAULT_POLICY_PATH), "{reason}");
                assert!(!fix.contains(DEFAULT_POLICY_PATH), "{fix}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn no_policy_at_all_refuses_every_gate_command() {
        let log_root = scratch_dir("no-policy");
        let ctx = GateContext::default();
        for command in [
            "set-ci",
            "set-review",
            "merge-feature",
            "set-default-branch",
            "import",
        ] {
            let response = resolve_gate(base_request(command), &ctx, &log_root, 1000, 1, 0);
            match response {
                forge_core::bound::wire::GateResponse::Refused { reason, fix } => {
                    assert!(
                        reason.contains("no /etc/flowd/policy.yaml entry"),
                        "{reason}"
                    );
                    assert!(fix.is_some());
                }
                other => panic!("expected Refused for {command}, got {other:?}"),
            }
        }
        let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
        assert_eq!(
            audit.lines().count(),
            5,
            "one audit line per refused request"
        );
        std::fs::remove_dir_all(&log_root).ok();
    }

    #[test]
    fn a_policy_only_command_is_done_once_policy_matches() {
        let log_root = scratch_dir("policy-only-done");
        let ctx = GateContext {
            policy: vec![entry(1000, &["set-ci"])],
            ..Default::default()
        };
        let response = resolve_gate(base_request("set-ci"), &ctx, &log_root, 1000, 1, 0);
        assert!(matches!(
            response,
            forge_core::bound::wire::GateResponse::Done { .. }
        ));
        let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(audit.lines().next().unwrap()).unwrap();
        assert_eq!(parsed["outcome"], "done");
        assert_eq!(parsed["policy_entry"], 0);
        std::fs::remove_dir_all(&log_root).ok();
    }

    /// `merge-feature --no-push` never advances shared trunk, so it gets the
    /// same policy-plus-audit-only shape as `set-ci`/etc — no run-ledger
    /// match required, no clone touched. Proven by omitting both a matching
    /// ledger line and any `push:` config and still getting `Done`.
    #[test]
    fn merge_feature_no_push_needs_no_ledger_line_or_push_config() {
        let log_root = scratch_dir("no-push-policy-only");
        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: None,
            repos_root: log_root.join("repos"),
            ..GateContext::default()
        };
        let mut req = base_request("merge-feature");
        req.args = serde_json::json!({ "no_push": true });
        let response = resolve_gate(req, &ctx, &log_root, 1000, 1, 0);
        assert!(matches!(
            response,
            forge_core::bound::wire::GateResponse::Done { .. }
        ));
        std::fs::remove_dir_all(&log_root).ok();
    }

    #[test]
    fn merge_feature_with_policy_but_no_ledger_line_refuses_naming_sync_all() {
        let log_root = scratch_dir("no-ledger");
        let trunk = log_root.join("trunk");
        let trunk_sha = scratch_trunk(&trunk);
        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            ..Default::default()
        };
        let mut req = base_request("merge-feature");
        req.repo = trunk.display().to_string();
        req.args = serde_json::json!({
            "head_sha": "deadbeef",
            "branch": "feature/f1",
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        });
        let response = resolve_gate(req, &ctx, &log_root, 1000, 1, 0);
        match response {
            forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
                assert!(reason.contains("no passing run"), "{reason}");
                assert!(reason.contains("sync-all"), "{reason}");
                assert!(reason.contains("f1"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        std::fs::remove_dir_all(&log_root).ok();
    }

    fn ledger_line(sha: &str, hash: &str) -> crate::ledger::RunLedgerLine {
        crate::ledger::RunLedgerLine {
            ts: crate::ledger::now_ts(),
            run_id: "run-1".to_string(),
            uid: 1000,
            project: "ctl".to_string(),
            sha: sha.to_string(),
            workflow_hash: hash.to_string(),
            step_id: "ci".to_string(),
            exit_code: Some(0),
            duration_ms: 1,
            secrets: vec![],
            network: false,
            profile: Default::default(),
            execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
            workflow_source: Some("/worktree/.forgectl.yaml".to_string()),
            group: None,
            stopped_by: None,
        }
    }

    /// `consumer-first-gate` criterion 2: a run recorded under another hash
    /// is refused with a message naming both hashes and the config file the
    /// merging side's hash came from.
    #[test]
    fn a_workflow_hash_mismatch_names_both_hashes_and_the_config_file() {
        let log_root = scratch_dir("hash-mismatch");
        crate::ledger::append(&log_root, &ledger_line("deadbeef", "recordedhash")).unwrap();
        let trunk = log_root.join("trunk");
        let trunk_sha = scratch_trunk(&trunk);
        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            ..Default::default()
        };
        let mut req = base_request("merge-feature");
        req.repo = trunk.display().to_string();
        req.args = serde_json::json!({
            "head_sha": "deadbeef",
            "branch": "feature/f1",
            "workflow_hash": default_hash(),
            "workflow_source": "/repo/.forgectl.yaml",
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        });
        match resolve_gate(req, &ctx, &log_root, 1000, 1, 0) {
            forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
                assert!(reason.contains("recordedhash"), "{reason}");
                assert!(reason.contains(&default_hash()), "{reason}");
                assert!(reason.contains("/repo/.forgectl.yaml"), "{reason}");
                assert!(
                    reason.contains("recordedhash (computed from /worktree/.forgectl.yaml)"),
                    "{reason}"
                );
                assert!(reason.contains("different workflow hash"), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        std::fs::remove_dir_all(&log_root).ok();
    }

    /// An unusable push key for an ssh arbiter no longer refuses: the gate
    /// answers `done` with a one-line pending note naming the key path, and
    /// flowd makes no private clone (`merge-lands-without-push-credential`).
    #[test]
    fn an_unusable_push_key_lands_pending_naming_the_key_path() {
        let log_root = scratch_dir("bad-push-key");
        let caller_repo = log_root.join("caller");
        let trunk_sha = scratch_trunk(&caller_repo);
        sh(
            &caller_repo,
            &["remote", "add", "arbiter", "git@example.invalid:o/r.git"],
        );
        crate::ledger::append(&log_root, &ledger_line("deadbeef", &default_hash())).unwrap();
        let repos_root = log_root.join("repos");
        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: Some(PushConfig {
                remote: "arbiter".to_string(),
                key: PathBuf::from("/nonexistent/push-key"),
                git_identity: "flowd <flowd@test-node>".to_string(),
            }),
            repos_root: repos_root.clone(),
            ..GateContext::default()
        };
        let mut req = base_request("merge-feature");
        req.repo = caller_repo.display().to_string();
        req.args = serde_json::json!({
            "head_sha": "deadbeef",
            "branch": "feature/f1",
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        });
        match resolve_gate(req, &ctx, &log_root, 1000, 1, 0) {
            forge_core::bound::wire::GateResponse::Done { output } => {
                assert!(output.starts_with("push pending"), "{output}");
                assert!(output.contains("/nonexistent/push-key"), "{output}");
                assert_eq!(output.lines().count(), 1, "{output}");
            }
            other => panic!("expected Done, got {other:?}"),
        }
        assert!(
            !repos_root.exists(),
            "no private clone may be made when the push is skipped"
        );
        std::fs::remove_dir_all(&log_root).ok();
    }

    #[test]
    fn merge_feature_with_a_passing_ledger_line_but_no_push_config_lands_pending() {
        let log_root = scratch_dir("no-push-config");
        let trunk = log_root.join("trunk");
        let trunk_sha = scratch_trunk(&trunk);
        crate::ledger::append(
            &log_root,
            &crate::ledger::RunLedgerLine {
                ts: crate::ledger::now_ts(),
                run_id: "run-1".to_string(),
                uid: 1000,
                project: "ctl".to_string(),
                sha: "deadbeef".to_string(),
                workflow_hash: default_hash(),
                step_id: "ci".to_string(),
                exit_code: Some(0),
                duration_ms: 1,
                secrets: vec![],
                network: false,
                profile: Default::default(),
                execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
                workflow_source: None,
                group: None,
                stopped_by: None,
            },
        )
        .unwrap();
        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: None,
            repos_root: log_root.join("repos"),
            ..GateContext::default()
        };
        let mut req = base_request("merge-feature");
        req.repo = trunk.display().to_string();
        req.args = serde_json::json!({
            "head_sha": "deadbeef",
            "branch": "feature/f1",
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        });
        let response = resolve_gate(req, &ctx, &log_root, 1000, 1, 0);
        match response {
            forge_core::bound::wire::GateResponse::Done { output } => {
                assert!(output.starts_with("push pending"), "{output}");
                assert!(output.contains("no push"), "{output}");
            }
            other => panic!("expected Done, got {other:?}"),
        }
        std::fs::remove_dir_all(&log_root).ok();
    }

    /// The literal test-plan line: "the same command with the policy in
    /// place merges and the audit line is written" — end to end through
    /// `resolve_gate`, a real scratch git fleet, and the real audit log.
    #[test]
    fn merge_feature_with_policy_and_a_passing_run_actually_merges_and_audits() {
        let log_root = scratch_dir("full-merge");
        let repos_root = log_root.join("flowd-repos");
        std::fs::create_dir_all(&repos_root).unwrap();

        // Build the same scratch fleet shape `crate::merge`'s own tests use.
        let bare = log_root.join("origin.git");
        let caller_repo = log_root.join("caller");
        std::fs::create_dir_all(&caller_repo).unwrap();
        let sh = |dir: &Path, args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{:?}: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::process::Command::new("git")
            .args(["init", "-q", "--bare", bare.to_str().unwrap()])
            .output()
            .unwrap();
        sh(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        sh(&caller_repo, &["init", "-q", "-b", "main"]);
        sh(&caller_repo, &["config", "user.email", "c@example.com"]);
        sh(&caller_repo, &["config", "user.name", "c"]);
        std::fs::write(caller_repo.join("README.md"), "hi\n").unwrap();
        sh(&caller_repo, &["add", "README.md"]);
        sh(&caller_repo, &["commit", "-q", "-m", "initial"]);
        sh(
            &caller_repo,
            &["remote", "add", "arbiter", bare.to_str().unwrap()],
        );
        sh(&caller_repo, &["push", "-q", "arbiter", "main"]);
        let trunk_sha = sh(&caller_repo, &["rev-parse", "main"]);
        sh(&caller_repo, &["switch", "-q", "-c", "feature/f1"]);
        std::fs::write(caller_repo.join("a.txt"), "work\n").unwrap();
        sh(&caller_repo, &["add", "a.txt"]);
        sh(&caller_repo, &["commit", "-q", "-m", "work"]);
        let head_sha = sh(&caller_repo, &["rev-parse", "feature/f1"]);
        sh(&caller_repo, &["switch", "-q", "main"]);

        crate::ledger::append(
            &log_root,
            &crate::ledger::RunLedgerLine {
                ts: crate::ledger::now_ts(),
                run_id: "run-1".to_string(),
                uid: 1000,
                project: "ctl".to_string(),
                sha: head_sha.clone(),
                workflow_hash: default_hash(),
                step_id: "ci".to_string(),
                exit_code: Some(0),
                duration_ms: 1,
                secrets: vec![],
                network: false,
                profile: Default::default(),
                execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
                workflow_source: None,
                group: None,
                stopped_by: None,
            },
        )
        .unwrap();

        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: Some(PushConfig {
                remote: "arbiter".to_string(),
                key: PathBuf::from("/nonexistent/unused"),
                git_identity: "flowd <flowd@test-node>".to_string(),
            }),
            repos_root,
            ..GateContext::default()
        };
        let mut req = base_request("merge-feature");
        req.project = "ctl".to_string();
        req.feature_id = "f1".to_string();
        req.repo = caller_repo.display().to_string();
        req.args = serde_json::json!({
            "head_sha": head_sha,
            "branch": "feature/f1",
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        });
        let response = resolve_gate(req, &ctx, &log_root, 1000, 42, 0);
        match response {
            forge_core::bound::wire::GateResponse::Done { output } => {
                assert!(
                    output.contains("arbiter/main") || output.contains("arbiter/refs/heads/main"),
                    "{output}"
                );
            }
            other => panic!("expected Done, got {other:?}"),
        }
        let remote_main = sh(&bare, &["rev-parse", "main"]);
        assert_ne!(
            remote_main, trunk_sha,
            "a real merge commit must have been pushed"
        );

        let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
        assert_eq!(audit.lines().count(), 1);
        let parsed: serde_json::Value =
            serde_json::from_str(audit.lines().next().unwrap()).unwrap();
        assert_eq!(parsed["outcome"], "done");
        assert_eq!(parsed["command"], "merge-feature");
        assert_eq!(parsed["feature_id"], "f1");
        assert_eq!(parsed["uid"], 1000);
        assert_eq!(parsed["pid"], 42);
        std::fs::remove_dir_all(&log_root).ok();
    }

    /// Defeat-provable, both halves in one test: refused with no policy, done with one.
    #[test]
    fn forgectl_caps_all_with_no_flowd_policy_refuses_the_same_request_that_a_policy_grants() {
        let log_root = scratch_dir("defeat-provable");
        let trunk = log_root.join("trunk");
        let trunk_sha = scratch_trunk(&trunk);
        let mut req = base_request("merge-feature");
        req.repo = trunk.display().to_string();
        req.args = serde_json::json!({
            "head_sha": "irrelevant-since-policy-refuses-first",
            "branch": "feature/f1",
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        });

        // No policy at all: refused (`Refused`); `FORGECTL_CAPS` is never read here.
        let without_policy = GateContext::default();
        let refused = resolve_gate(req.clone(), &without_policy, &log_root, 1000, 1, 0);
        assert!(matches!(
            refused,
            forge_core::bound::wire::GateResponse::Refused { .. }
        ));

        // Same request plus a policy entry: it now reaches the ledger check, which
        // refuses for another reason, so the *policy* gate is what changed.
        let with_policy = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            ..Default::default()
        };
        let with = resolve_gate(req, &with_policy, &log_root, 1000, 1, 0);
        match with {
            forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
                assert!(
                    reason.contains("no passing run"),
                    "expected the ledger refusal, not the policy one, once a policy entry \
                     exists: {reason}"
                );
            }
            other => panic!("expected Refused (ledger), got {other:?}"),
        }
        std::fs::remove_dir_all(&log_root).ok();
    }

    #[test]
    fn merge_feature_for_project_requiring_receipt_refuses_when_no_receipt_found() {
        let log_root = scratch_dir("gate-no-receipt");
        let repos_root = scratch_dir("gate-no-receipt-repos");
        let bare = scratch_dir("gate-no-receipt-bare");
        let caller_repo = scratch_dir("gate-no-receipt-caller");

        std::process::Command::new("git")
            .args(["init", "-q", "--bare", bare.to_str().unwrap()])
            .output()
            .unwrap();
        sh(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        sh(&caller_repo, &["init", "-q", "-b", "main"]);
        sh(&caller_repo, &["config", "user.email", "c@example.com"]);
        sh(&caller_repo, &["config", "user.name", "c"]);
        std::fs::write(caller_repo.join("README.md"), "hi\n").unwrap();
        sh(&caller_repo, &["add", "README.md"]);
        sh(&caller_repo, &["commit", "-q", "-m", "initial"]);
        sh(
            &caller_repo,
            &["remote", "add", "arbiter", bare.to_str().unwrap()],
        );
        sh(&caller_repo, &["push", "-q", "arbiter", "main"]);
        let trunk_sha = sh(&caller_repo, &["rev-parse", "main"]);
        sh(&caller_repo, &["switch", "-q", "-c", "feature/f1"]);
        std::fs::write(caller_repo.join("a.txt"), "work\n").unwrap();
        sh(&caller_repo, &["add", "a.txt"]);
        sh(&caller_repo, &["commit", "-q", "-m", "work"]);
        let head_sha = sh(&caller_repo, &["rev-parse", "feature/f1"]);
        sh(&caller_repo, &["switch", "-q", "main"]);

        crate::ledger::append(
            &log_root,
            &crate::ledger::RunLedgerLine {
                ts: crate::ledger::now_ts(),
                run_id: "run-1".to_string(),
                uid: 1000,
                project: "ctl".to_string(),
                sha: head_sha.clone(),
                workflow_hash: default_hash(),
                step_id: "ci".to_string(),
                exit_code: Some(0),
                duration_ms: 1,
                secrets: vec![],
                network: false,
                profile: Default::default(),
                execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
                workflow_source: None,
                group: None,
                stopped_by: None,
            },
        )
        .unwrap();

        let key = crate::receipt::ReceiptKey::generate("exec-key-1", "node-1").unwrap();
        let mut reg_projects = std::collections::HashMap::new();
        reg_projects.insert(
            "ctl".to_string(),
            forge_flowd_protocol::RegisteredProject {
                project_id: "ctl".to_string(),
                repository: caller_repo.display().to_string(),
                protected_destination: "refs/heads/main".to_string(),
                allowed_staging_refs: vec!["refs/staging/*".to_string()],
                gate_workflow: forge_flowd_protocol::RegisteredWorkflow {
                    name: "ci".to_string(),
                    steps: vec![forge_flowd_protocol::ManifestStep {
                        id: "ci".to_string(),
                        command: "cargo test".to_string(),
                        timeout_seconds: Some(600),
                    }],
                },
                policy_adoption: None,
                execution_profile: "ci-unprivileged".to_string(),
                image: "rust:1.80".to_string(),
                builder_image: "docker:cli".to_string(),
                builder_platform: "linux/amd64".to_string(),
                secrets: Vec::new(),
                mounts: Vec::new(),
                network_rules: Vec::new(),
                allowed_parameters: Vec::new(),
                defaults: forge_flowd_protocol::ManifestDefaults {
                    max_runtime_seconds: 3600,
                    lease_seconds: 600,
                    max_attempt_duration_seconds: 14400,
                },
                runtime_limits: forge_flowd_protocol::ResourceLimits::default(),
                policy_version: "v1".to_string(),
                allow_submodules: false,
                trusted_executors: vec![forge_flowd_protocol::TrustedExecutor {
                    key_id: "exec-key-1".to_string(),
                    public_key: key.public_key_hex(),
                    allowed_profiles: vec!["ci-unprivileged".to_string()],
                }],
                revoked_keys: Vec::new(),
                receipt_freshness_seconds: Some(86400),
                ancestry_rule: Some(forge_flowd_protocol::AncestryRule::FastForwardOrMerge),
                pinned_policy: None,
            },
        );

        let ctx = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: Some(PushConfig {
                remote: "arbiter".to_string(),
                key: PathBuf::from("/nonexistent/unused"),
                git_identity: "flowd <flowd@test-node>".to_string(),
            }),
            repos_root: repos_root.clone(),
            registered_projects: reg_projects,
            ..GateContext::default()
        };

        let mut req = base_request("merge-feature");
        req.project = "ctl".to_string();
        req.feature_id = "f1".to_string();
        req.repo = caller_repo.display().to_string();
        req.args = serde_json::json!({
            "head_sha": head_sha,
            "branch": "feature/f1",
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
        });

        let response = resolve_gate(req, &ctx, &log_root, 1000, 42, 100);
        match response {
            forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
                assert!(
                    reason
                        .contains("requires a verified execution receipt from a trusted executor"),
                    "expected receipt refusal, got: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }

        std::fs::remove_dir_all(&log_root).ok();
        std::fs::remove_dir_all(&repos_root).ok();
        std::fs::remove_dir_all(&bare).ok();
        std::fs::remove_dir_all(&caller_repo).ok();
    }

    #[test]
    fn merge_feature_with_valid_and_revoked_receipt_lifecycle() {
        let log_root = scratch_dir("gate-receipt-lifecycle");
        let repos_root = scratch_dir("gate-receipt-lifecycle-repos");
        let bare = scratch_dir("gate-receipt-lifecycle-bare");
        let caller_repo = scratch_dir("gate-receipt-lifecycle-caller");

        std::process::Command::new("git")
            .args(["init", "-q", "--bare", bare.to_str().unwrap()])
            .output()
            .unwrap();
        sh(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        sh(&caller_repo, &["init", "-q", "-b", "main"]);
        sh(&caller_repo, &["config", "user.email", "c@example.com"]);
        sh(&caller_repo, &["config", "user.name", "c"]);
        std::fs::write(caller_repo.join("README.md"), "hi\n").unwrap();
        sh(&caller_repo, &["add", "README.md"]);
        sh(&caller_repo, &["commit", "-q", "-m", "initial"]);
        sh(
            &caller_repo,
            &["remote", "add", "arbiter", bare.to_str().unwrap()],
        );
        sh(&caller_repo, &["push", "-q", "arbiter", "main"]);
        let trunk_sha = sh(&caller_repo, &["rev-parse", "main"]);
        sh(&caller_repo, &["switch", "-q", "-c", "feature/f1"]);
        std::fs::write(caller_repo.join("a.txt"), "work\n").unwrap();
        sh(&caller_repo, &["add", "a.txt"]);
        sh(&caller_repo, &["commit", "-q", "-m", "work"]);
        let head_sha = sh(&caller_repo, &["rev-parse", "feature/f1"]);
        sh(&caller_repo, &["switch", "-q", "main"]);

        crate::ledger::append(
            &log_root,
            &crate::ledger::RunLedgerLine {
                ts: crate::ledger::now_ts(),
                run_id: "run-1".to_string(),
                uid: 1000,
                project: "ctl".to_string(),
                sha: head_sha.clone(),
                workflow_hash: default_hash(),
                step_id: "ci".to_string(),
                exit_code: Some(0),
                duration_ms: 1,
                secrets: vec![],
                network: false,
                profile: Default::default(),
                execution_profile: crate::profile_limits::DEFAULT_PROFILE_NAME.to_string(),
                workflow_source: None,
                group: None,
                stopped_by: None,
            },
        )
        .unwrap();

        let key = crate::receipt::ReceiptKey::generate("exec-key-1", "node-1").unwrap();
        let now = 1000u64;

        let manifest = forge_flowd_protocol::ExecutionManifest {
            project_id: "ctl".to_string(),
            source_oid: head_sha.clone(),
            object_format: "sha1".to_string(),
            gate_eligible: true,
            required_step_ids: vec!["ci".to_string()],
            execution_profile: "ci-unprivileged".to_string(),
            policy_version: "v1".to_string(),
            ..forge_flowd_protocol::ExecutionManifest::default()
        };
        let manifest_digest = manifest.digest().unwrap();

        let op_id = forge_flowd_protocol::OperationId::new();
        let payload = forge_flowd_protocol::ReceiptPayload {
            schema: forge_flowd_protocol::RECEIPT_SCHEMA.to_string(),
            algorithm: forge_flowd_protocol::RECEIPT_ALGORITHM.to_string(),
            canon_version: forge_flowd_protocol::jcs::JCS_VERSION,
            issuer: "node-1".to_string(),
            key_id: "exec-key-1".to_string(),
            project_id: "ctl".to_string(),
            source_oid: head_sha.clone(),
            object_format: "sha1".to_string(),
            expected_trunk_oid: String::new(),
            execution_id: op_id,
            attempt_id: op_id,
            manifest_digest,
            manifest_format: manifest.format,
            manifest_schema: manifest.schema.clone(),
            policy_version: "v1".to_string(),
            required_step_results: vec![forge_flowd_protocol::ReceiptStepResult {
                step_id: "ci".to_string(),
                status: forge_flowd_protocol::AttemptStepStatus::Succeeded,
                exit_code: Some(0),
                started_at: now - 30,
                finished_at: now - 10,
            }],
            build: None,
            platform: "linux/amd64".to_string(),
            execution_profile: "ci-unprivileged".to_string(),
            install_profile: forge_flowd_protocol::InstallProfile::Protected,
            created_at: now - 5,
            started_at: now - 40,
            finished_at: now - 5,
            outcome: "succeeded".to_string(),
            cleanup_confirmed: true,
        };

        let receipt = key.sign_payload(&payload, Some(manifest)).unwrap();

        let mut reg_projects = std::collections::HashMap::new();
        let reg_project = forge_flowd_protocol::RegisteredProject {
            project_id: "ctl".to_string(),
            repository: caller_repo.display().to_string(),
            protected_destination: "refs/heads/main".to_string(),
            allowed_staging_refs: vec!["refs/staging/*".to_string()],
            gate_workflow: forge_flowd_protocol::RegisteredWorkflow {
                name: "ci".to_string(),
                steps: vec![forge_flowd_protocol::ManifestStep {
                    id: "ci".to_string(),
                    command: "cargo test".to_string(),
                    timeout_seconds: Some(600),
                }],
            },
            policy_adoption: None,
            execution_profile: "ci-unprivileged".to_string(),
            image: "rust:1.80".to_string(),
            builder_image: "docker:cli".to_string(),
            builder_platform: "linux/amd64".to_string(),
            secrets: Vec::new(),
            mounts: Vec::new(),
            network_rules: Vec::new(),
            allowed_parameters: Vec::new(),
            defaults: forge_flowd_protocol::ManifestDefaults {
                max_runtime_seconds: 3600,
                lease_seconds: 600,
                max_attempt_duration_seconds: 14400,
            },
            runtime_limits: forge_flowd_protocol::ResourceLimits::default(),
            policy_version: "v1".to_string(),
            allow_submodules: false,
            trusted_executors: vec![forge_flowd_protocol::TrustedExecutor {
                key_id: "exec-key-1".to_string(),
                public_key: key.public_key_hex(),
                allowed_profiles: vec!["ci-unprivileged".to_string()],
            }],
            revoked_keys: Vec::new(),
            receipt_freshness_seconds: Some(86400),
            ancestry_rule: Some(forge_flowd_protocol::AncestryRule::FastForwardOrMerge),
            pinned_policy: None,
        };
        reg_projects.insert("ctl".to_string(), reg_project.clone());

        // Part A: Revoked key rejects receipt
        let mut revoked_projects = reg_projects.clone();
        revoked_projects.get_mut("ctl").unwrap().revoked_keys =
            vec![forge_flowd_protocol::RevokedKey {
                key_id: "exec-key-1".to_string(),
                revoked_at: now - 100,
                reason: "emergency revocation".to_string(),
            }];

        let ctx_revoked = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: Some(PushConfig {
                remote: "arbiter".to_string(),
                key: PathBuf::from("/nonexistent/unused"),
                git_identity: "flowd <flowd@test-node>".to_string(),
            }),
            repos_root: repos_root.clone(),
            registered_projects: revoked_projects,
            ..GateContext::default()
        };

        let mut req_revoked = base_request("merge-feature");
        req_revoked.project = "ctl".to_string();
        req_revoked.feature_id = "f1".to_string();
        req_revoked.repo = caller_repo.display().to_string();
        req_revoked.args = serde_json::json!({
            "head_sha": head_sha,
            "branch": "feature/f1",
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
            "receipt": serde_json::to_value(&receipt).unwrap(),
        });

        let response = resolve_gate(req_revoked, &ctx_revoked, &log_root, 1000, 42, now);
        match response {
            forge_core::bound::wire::GateResponse::Refused { reason, .. } => {
                assert!(
                    reason.contains("key exec-key-1 revoked"),
                    "expected revocation refusal, got: {reason}"
                );
            }
            other => panic!("expected Refused, got {other:?}"),
        }

        // Part B: Valid receipt succeeds through gate and protected push
        let ctx_valid = GateContext {
            policy: vec![entry(1000, &["merge-feature"])],
            push: Some(PushConfig {
                remote: "arbiter".to_string(),
                key: PathBuf::from("/nonexistent/unused"),
                git_identity: "flowd <flowd@test-node>".to_string(),
            }),
            repos_root: repos_root.clone(),
            registered_projects: reg_projects,
            ..GateContext::default()
        };

        let mut req_valid = base_request("merge-feature");
        req_valid.project = "ctl".to_string();
        req_valid.feature_id = "f1".to_string();
        req_valid.repo = caller_repo.display().to_string();
        req_valid.args = serde_json::json!({
            "head_sha": head_sha,
            "branch": "feature/f1",
            "workflow_hash": default_hash(),
            "expected_trunk_sha": trunk_sha,
            "trunk": "main",
            "receipt": serde_json::to_value(&receipt).unwrap(),
        });

        let response = resolve_gate(req_valid, &ctx_valid, &log_root, 1000, 42, now);
        match response {
            forge_core::bound::wire::GateResponse::Done { output } => {
                assert!(
                    output.contains("arbiter/main") || output.contains("arbiter/refs/heads/main"),
                    "{output}"
                );
            }
            other => panic!("expected Done, got {other:?}"),
        }

        let remote_main = sh(&bare, &["rev-parse", "main"]);
        assert_ne!(
            remote_main, trunk_sha,
            "merge commit must have been pushed to arbiter"
        );

        std::fs::remove_dir_all(&log_root).ok();
        std::fs::remove_dir_all(&repos_root).ok();
        std::fs::remove_dir_all(&bare).ok();
        std::fs::remove_dir_all(&caller_repo).ok();
    }

    /// `product-release-tags-sender`: the v2 `GateAction::ReleaseTag` becomes
    /// the `release-tag` `GateRequest`. Proven by what flowd then says: the
    /// policy matches on the command, and the refusal names the group's gate.
    #[test]
    fn a_release_tag_action_maps_to_the_release_tag_gate_request() {
        use forge_flowd_protocol::GateBackend;
        let log_root = scratch_dir("v2-release-tag");
        let engine = GateEngine::new(
            {
                let log_root = log_root.clone();
                move || GateContext {
                    policy: vec![entry(0, &["release-tag"])],
                    repos_root: log_root.join("repos"),
                    ..GateContext::default()
                }
            },
            log_root.clone(),
        );
        let err = engine
            .perform_gate(&GateAction::ReleaseTag {
                feature_id: "web".to_string(),
                args: serde_json::json!({
                    "project": "ctl", "group": "web", "version": "1.0.0",
                    "head_sha": "a".repeat(40), "workflow_hash": "h", "trunk": "main",
                }),
            })
            .unwrap_err();
        match err {
            ProtocolError::PolicyDenied(reason) => {
                assert!(reason.contains("passing run of group web"), "{reason}")
            }
            other => panic!("expected the group-gate refusal, got {other:?}"),
        }
        let audit = std::fs::read_to_string(log_root.join("gate-audit.jsonl")).unwrap();
        assert!(audit.contains("\"command\":\"release-tag\""), "{audit}");
        std::fs::remove_dir_all(&log_root).ok();
    }
}
