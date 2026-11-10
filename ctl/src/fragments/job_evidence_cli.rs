// `job-evidence-writer-and-policy-cli`: the two wirings around job evidence.
// Included from `src/lib.rs`, like the other fragments.

/// `forgectl node executor-trust set-job-evidence`: replace the policy's job
/// evidence rules (all three fields) through `set_job_evidence_policy`.
fn set_job_evidence_rules(
    store: &std::path::Path,
    allow_cache_reuse: bool,
    cache_max_age_secs: u64,
    allow_skipped: Vec<String>,
    signer: &forge_core::node::Signer,
) -> CommandOutcome {
    let rules = forge_core::job_evidence_gate::JobEvidencePolicy {
        allow_cache_reuse,
        cache_max_age_secs,
        allow_skipped,
    };
    match forge_core::job_evidence_gate::set_job_evidence_policy(store, rules, signer) {
        Ok(p) => {
            println!("Executor trust policy is at generation {}.", p.generation);
            CommandOutcome::ok()
        }
        Err(why) => {
            eprintln!("Error: {why}");
            CommandOutcome::failed()
        }
    }
}

/// The job evidence rules, printed by `executor-trust show` only when they
/// differ from the default, so a policy without rules shows exactly as before.
fn print_job_evidence_rules(policy: &forge_core::executor_trust::TrustPolicy) {
    let rules = &policy.job_evidence;
    if rules.is_default() {
        return;
    }
    println!(
        "  job evidence: allow_cache_reuse {} cache_max_age_secs {} allow_skipped [{}]",
        rules.allow_cache_reuse,
        rules.cache_max_age_secs,
        rules.allow_skipped.join(", ")
    );
}

/// After a job workflow finished through `ci-exec`: write the evidence result
/// the merge gate reads. Touches the plan store only when it names one and this
/// node holds a receipt key; the writer itself answers `Ok(false)` unless a
/// readable policy exists. Prints nothing unless a write was attempted and
/// failed, and never changes the outcome of the run.
fn record_job_evidence(
    config: &forge_core::config::Config,
    request: &forge_ci::fan_out_host::JobWorkflowRequest<'_>,
    result: &Result<forge_ci::exec::CiExecResult, String>,
) {
    let Ok(forge_ci::exec::CiExecResult::Ran(report)) = result else {
        return;
    };
    let Some(store) = config.store_path.as_ref() else {
        return;
    };
    let Some(key) = forge_ci::receipt_producer::node_key("ci-exec") else {
        return;
    };
    let result_key = forge_core::plan::results::ResultKey {
        sha: request.sha.to_string(),
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: config.ci_cost_workflow_hash(),
        image: config.effective_ci_image().to_string(),
    };
    let finished_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Err(why) = forge_ci::job_evidence_writer::write_job_evidence_result(
        store,
        Some(&key),
        &result_key,
        request,
        report.conclusion.clone(),
        finished_at,
    ) {
        eprintln!("ci-exec: job evidence was not recorded: {why}");
    }
}
