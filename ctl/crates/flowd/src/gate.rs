//! The `gate` request kind (`docs/technical/daemon.md` §4, §7) —
//! `flowd-gate-authority`: the one path a gate-family forgectl command
//! (`set-ci`, `merge-feature`, `set-default-branch`, `import`)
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
    /// built without one, which name the file without assuming a layout.
    pub fn loaded_policy_path(&self) -> &Path {
        self.policy_path
            .as_deref()
            .unwrap_or_else(|| Path::new(DEFAULT_POLICY_PATH))
    }
}

/// The gate commands this daemon answers. Any other name is refused as an
/// unknown command before policy is read, so a removed command such as
/// `adopt-merged` (`forgectl-adopt-merged-removed`) can never come back as a
/// policy-plus-audit `done`.
pub const GATE_COMMANDS: &[&str] = &[
    "merge-feature",
    "release-tag",
    "force-close",
    "set-ci",
    "set-default-branch",
    "import",
];

/// The refusal reason for a gate command this daemon does not know.
pub fn unknown_command_reason(command: &str) -> String {
    format!(
        "unknown-command: flowd {} has no gate command '{command}'",
        env!("CARGO_PKG_VERSION")
    )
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

    if !GATE_COMMANDS.contains(&request.command.as_str()) {
        let reason = unknown_command_reason(&request.command);
        audit(log_root, uid, pid, &request, "refused", &reason, None);
        return GateResponse::Refused {
            reason,
            fix: Some(format!(
                "send one of: {}. adopt-merged was removed: land with merge-feature, \
                 or close plan debris with force-close (owner only)",
                GATE_COMMANDS.join(", ")
            )),
        };
    }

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

    // `forgectl-merge-feature-lands-batch-local`: a batch lands only when the
    // policy allows every member, and its audit line names the batch and each.
    let batch = batch_of(&request);
    if let Some((name, members)) = &batch {
        for member in members {
            let outcome = match_policy_at(
                &ctx.policy,
                ctx.loaded_policy_path(),
                uid,
                &request.project,
                &request.command,
                member,
                now,
            );
            if let PolicyOutcome::Refused(refusal) = outcome {
                let detail = format!("batch {name}: member {member}: {}", refusal.reason);
                audit(log_root, uid, pid, &request, "refused", &detail, None);
                return GateResponse::Refused {
                    reason: refusal.reason,
                    fix: Some(refusal.fix),
                };
            }
        }
    }

    // `merge-feature --no-push` never advances shared trunk — this repo's
    // own `capability_families!` doc comment on the gate family is why it
    // stays gate-family regardless ("declaring a feature merged is a
    // stronger claim than recording what git/CI actually did"), but §7.1's
    // real-merge sequence (run-ledger match, private clone, push) exists to
    // protect exactly the push this request never makes. So a `no_push`
    // request gets the same "policy plus audit only, caller performs the
    // local write" shape §7.1 already specifies for
    // `set-ci`/`set-default-branch`/`import` — a deliberate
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
        // `merge-feature --no-push` is the one arm left whose whole answer is `done`: the caller writes the plan, so a
        // stub socket answering `done` is indistinguishable (CTL-N-5). set-ci, set-default-branch and import
        // no longer reach flowd (`forgectl-gate-authority-not-caller-chosen`). adopt-merged is removed and
        // refused above as an unknown command (`forgectl-adopt-merged-removed`).
        // §7.1's table, second row: "Policy + audit only; returns `done`.
        // The caller performs the local write." — nothing else for flowd
        // to do for `set-ci`/`set-default-branch`/`import`,
        // and (per this arm's own comment above) `merge-feature --no-push`.
        let detail = match &batch {
            Some((name, members)) => format!(
                "{} permitted for uid {uid}: batch {name}, members {}",
                request.command,
                members.join(", ")
            ),
            None => done_detail(&request, uid),
        };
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

/// The `detail` of a policy-plus-audit `done` line. A `force-close` closes a
/// feature with no gated merge, so its line names the kind, the caller and the
/// reason beside the id the line already carries
/// (`forgectl-force-close-unattested`).
fn done_detail(request: &GateRequest, uid: u32) -> String {
    let plain = format!("{} permitted for uid {uid}", request.command);
    if request.command != "force-close" {
        return plain;
    }
    let field = |key: &str| {
        request
            .args
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    format!(
        "{plain}: kind={} caller={} reason={}",
        field("kind"),
        field("caller"),
        field("reason")
    )
}

/// The batch name and member ids a `merge-feature --batch` request carries.
fn batch_of(request: &GateRequest) -> Option<(String, Vec<String>)> {
    if request.command != "merge-feature" {
        return None;
    }
    let name = request.args.get("batch")?.as_str()?.to_string();
    let members = request
        .args
        .get("members")?
        .as_array()?
        .iter()
        .filter_map(|m| m.as_str().map(str::to_string))
        .collect();
    Some((name, members))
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
    // `forgectl-batch-ci-through-flowd`: a batch or a queued feature sends the
    // tested commit itself, composed on the expected trunk. Trunk moves to
    // that commit, not to a merge of it, so the commit pushed is the commit
    // the ledger run tested.
    let land_commit = request
        .args
        .get("land_commit")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let batch_note = batch_of(request)
        .map(|(name, members)| format!(" (batch {name}, members {})", members.join(", ")))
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
        if let Some(reason) = crate::gate_trunk::moved_trunk_reason(
            &request.repo,
            push,
            trunk,
            expected_trunk_sha,
            head_sha,
        ) {
            audit(
                log_root,
                uid,
                pid,
                request,
                "refused",
                &reason,
                Some(policy_entry),
            );
            // An error, not a refusal: the caller's exit code is the failure
            // the push path reports for the same retest-required condition.
            return GateResponse::Error {
                error_kind: "internal".to_string(),
                message: reason,
            };
        }
    }

    // The hash the gate runs under is trunk's, never the request's: a branch
    // that edits `ci.command` can send its own hash and its own green run, so
    // the request's hash is only compared against trunk's (`gate-hash-from-trunk-config`).
    //
    // Receipt finding (`gate-hash-from-trunk-config` criterion 3): the receipt
    // manifest does not bind `ci.command`. Its steps come from the gate flow
    // file the registered project pins by path and digest (`flow_pin.rs`),
    // read from trunk, so this hash check stays the only binding of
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
        let reason = crate::gate_trunk::hash_mismatch_reason(
            requested_hash,
            &workflow_hash,
            &trunk_source,
            &request.feature_id,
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
            &format!("{output}{batch_note}"),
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
        land_commit,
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
                &format!("{detail}{batch_note}"),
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
        session_id: request.admitted_session_id.clone(),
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

use forge_flowd_protocol::{GateAction, GateSession, ProtocolError};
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
    /// Match policy and audit as the admitted session: its uid, its project
    /// binding and its id. The daemon's own uid and the caller's `args.project`
    /// never stand in for them. A session bound to a project is refused an
    /// action that names another one, and the refusal is audited with the
    /// session's uid. An unbound session names its project in the action
    /// (`ctl` when it names none, as before).
    fn perform_gate(
        &self,
        session: &GateSession,
        action: &GateAction,
    ) -> Result<serde_json::Value, ProtocolError> {
        let ctx = (self.context_provider)();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let project = action
            .named_project()
            .or(session.project.as_deref())
            .unwrap_or("ctl")
            .to_string();
        let args_repo = |args: &serde_json::Value| {
            args.get("repo")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };

        let req = match action {
            GateAction::SetCi { feature_id, config } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "set-ci".to_string(),
                project,
                feature_id: feature_id.clone(),
                repo: "".to_string(),
                args: config.clone(),
                admitted_session_id: Some(session.session_id.clone()),
                session_token: None,
            },
            GateAction::MergeFeature { feature_id, args } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "merge-feature".to_string(),
                project,
                feature_id: feature_id.clone(),
                repo: args_repo(args),
                args: args.clone(),
                admitted_session_id: Some(session.session_id.clone()),
                session_token: None,
            },
            GateAction::SetDefaultBranch { branch } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "set-default-branch".to_string(),
                project,
                feature_id: "".to_string(),
                repo: "".to_string(),
                args: serde_json::json!({ "branch": branch }),
                admitted_session_id: Some(session.session_id.clone()),
                session_token: None,
            },
            GateAction::ReleaseTag { feature_id, args } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "release-tag".to_string(),
                project,
                feature_id: feature_id.clone(),
                repo: args_repo(args),
                args: args.clone(),
                admitted_session_id: Some(session.session_id.clone()),
                session_token: None,
            },
            GateAction::ForceClose { feature_id, args } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "force-close".to_string(),
                project,
                feature_id: feature_id.clone(),
                repo: "".to_string(),
                args: args.clone(),
                admitted_session_id: Some(session.session_id.clone()),
                session_token: None,
            },
            GateAction::Import { data } => GateRequest {
                protocol: 1,
                kind: "gate".to_string(),
                command: "import".to_string(),
                project,
                feature_id: "".to_string(),
                repo: "".to_string(),
                args: data.clone(),
                admitted_session_id: Some(session.session_id.clone()),
                session_token: None,
            },
        };

        if let Some(bound) = session.project.as_deref() {
            if req.project != bound {
                let reason = format!(
                    "refused: session is bound to project '{bound}' and cannot gate project '{}'",
                    req.project
                );
                audit(
                    &self.log_root,
                    session.uid,
                    0,
                    &req,
                    "refused",
                    &reason,
                    None,
                );
                return Err(ProtocolError::PolicyDenied(reason));
            }
        }

        // The v2 carrier has no peer process, so the audit pid is 0. Policy
        // matches on the session's uid.
        let response = resolve_gate(req, &ctx, &self.log_root, session.uid, 0, now);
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
mod tests;
