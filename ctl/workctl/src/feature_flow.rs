/// The feature-bound path used by `workctl work`/`loop`: binds `{{feature.*}}`
/// placeholders into every prompt (see `interpolate_feature`) on top of the
/// ordinary `@skill:` resolution. Governance flags (budget/spin-check/apply-to)
/// aren't exposed here — those are `flow start`/`flow auto`-only for now.
fn run_flow_auto_with_feature(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    opts: &AutoOptions,
    feature: &Feature,
) -> CommandOutcome {
    let vendor_id = opts.vendor_id;
    let max_steps = opts.max_steps;
    let verbose = opts.verbose;
    let cfg = RunConfig {
        vendor_id: vendor_id.to_string(),
        sandbox: opts.sandbox.clone(),
        timeout: opts.timeout,
        verbose,
        max_steps,
        cwd: opts.cwd.clone(),
        target: None,
        context: opts.context.clone(),
        allow_unconfined: opts.allow_unconfined,
    };

    // The flow's own `vendor:` field decides the vendor for this execution's
    // steps, as it does everywhere else; the sandboxes cover that vendor.
    let flow_id = db.flow_executions.get(exec_id).map(|e| e.flow_id.clone()).unwrap_or_default();
    let spec = vendor_policy::effective_spec(db, &flow_id, vendor_id);
    let invoke_opts = forge_agent::InvokeOptions {
        timeout: Duration::from_secs(opts.timeout),
        cwd: opts.cwd.clone(),
        sandbox: None,
    };
    let redact_names = db.sandbox.env.clone();
    let resolved = match vendor_policy::resolve_policy(db, &spec) {
        Ok(r) => r.with_sandboxes(opts.sandbox.clone()),
        Err(e) => {
            println!("{}", e);
            return CommandOutcome::refused();
        }
    };
    let mut steps = 0;

    loop {
        if db
            .flow_executions
            .get(exec_id)
            .map(|e| e.state.done)
            .unwrap_or(true)
        {
            break;
        }
        if steps >= max_steps {
            println!(
                "\nStopped at the --max-steps limit of {}. Resume with:",
                max_steps
            );
            println!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
            break;
        }
        steps += 1;

        let step_name = db
            .flow_executions
            .get(exec_id)
            .map(|e| e.state.current_step.clone())
            .unwrap_or_default();

        // A `run:` or `wait:` step is not a model call: `tool_step` executes
        // it once and the flow advances on its outcome object.
        if let Some(tool) = current_tool_step(db, exec_id) {
            if let Err(outcome) = advance_tool_step(db, db_path, exec_id, &tool, opts.cwd.as_deref(), feature, verbose, opts.allow_unconfined) {
                return outcome;
            }
            continue;
        }

        // Every exit from this loop that is not "the flow finished" carries a
        // failure. This is the path `workctl work` takes, and the non-feature
        // path through `flow_engine` has always reported these same four
        // events as `RunError::Other` — so until now the two implementations
        // of one loop disagreed about whether a vendor that would not even
        // start was a successful run, and the one the harness drives was the
        // one saying yes. `and_changed` because the execution's own record
        // still has to reach the disk: work already done must not be thrown
        // away by the report that the rest of it did not happen.
        let prompt = match db.flow_current_prompt(exec_id) {
            Ok(p) => match flow_engine::resolve_flow_references(db, db_path, &p, exec_id, &cfg) {
                Ok(resolved) => resolved,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    return CommandOutcome::failed().and_changed();
                }
            },
            Err(e) => {
                eprintln!("Error: {}", e);
                return CommandOutcome::failed().and_changed();
            }
        };
        // Bind the forge's decision into the prompt before the agent sees it.
        // The context is rebuilt per step, so a repair step sees the blockers
        // and CI output as they stand now, not as they were when the run began.
        let ctx = PromptContext::new(db, db_path, feature);
        let prompt = match interpolate_feature(&prompt, Some(&ctx)).and_then(|p| bind_step_outputs(db, exec_id, &p)) {
            Ok(p) => round_outcome::with_carry_forward(db, db_path, exec_id, feature, p),
            Err(e) => {
                eprintln!("Error: {}", e);
                return CommandOutcome::failed().and_changed();
            }
        };

        println!("\n=== step {}: {} ===", steps, step_name);
        if verbose {
            println!("--- prompt ---\n{}\n", prompt);
        }

        // The policy walk: ordered vendors, classified failures, the shared
        // breaker, and the invocation record persisted before each call.
        // Vendor errors, timeouts and the sandbox import are all inside it.
        let visit = db
            .flow_executions
            .get(exec_id)
            .map(|e| e.state.executed.len() as u32 + 1)
            .unwrap_or(steps);
        let step = db
            .flow_executions
            .get(exec_id)
            .and_then(|e| db.flow_get(&e.flow_id))
            .and_then(|f| f.steps.iter().find(|s| s.id == step_name));
        let required = step.map(vendor_policy::required_capabilities).unwrap_or_default();
        let expect_json = step.is_some_and(|s| matches!(s.expect, forge_core::FlowExpect::Json));
        let request = forge_agent::policy::FailoverRequest {
            exec_id: exec_id.to_string(),
            step_id: step_name.clone(),
            step_number: visit,
            prompt,
            required_capabilities: required,
        };
        let call = vendor_policy::invoke_step(db_path, &resolved, &invoke_opts, &request);
        let call = vendor_policy::json_verdict_reask(&resolved, &invoke_opts, expect_json, call);
        let (reply, duration, cost_usd, tokens) = match call {
            vendor_policy::StepCall::Reply { reply, duration, recovered, vendor_id: by, cost_usd, tokens, .. } => {
                if recovered {
                    println!("reply recovered from the invocation record ({}), not re-asked", by);
                }
                (reply, duration, cost_usd, tokens)
            }
            vendor_policy::StepCall::Exhausted { message, .. } => {
                eprintln!("{}", message);
                eprintln!("Execution {} left at step {}; resume with:", exec_id, step_name);
                eprintln!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
                return CommandOutcome::failed().and_changed();
            }
            vendor_policy::StepCall::Engineering { message } => {
                eprintln!("Vendor error: {}", message);
                eprintln!(
                    "Execution {} left at step {}; fix the vendor and resume with:",
                    exec_id, step_name
                );
                eprintln!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
                return CommandOutcome::failed().and_changed();
            }
        };

        // Redact before printing or persisting: the execution log keeps replies
        // verbatim, so an echoed credential would be stored in plaintext.
        let reply = redact_secrets(&reply, &redact_names);
        let stored = reply_store::store_current(db, db_path, reply_store::ReplyOwner::Feature(&feature.id), exec_id, &reply, Some((cost_usd, tokens, duration)));
        if verbose {
            println!("--- reply ({:.1}s){} ---\n{}", duration.as_secs_f64(), stored, reply);
        } else {
            println!("reply ({:.1}s): {}{}", duration.as_secs_f64(), first_line(&reply, 100), stored);
        }

        match db.flow_advance(exec_id, &reply) {
            Ok(Some(next)) => println!("-> {}", next),
            Ok(None) => println!("-> done"),
            Err(e) => {
                println!("Could not advance: {}", e);
                println!("The vendor's reply may not match what the step expects (e.g. non-JSON");
                println!("for an `expect: json` step). Inspect it with --verbose.");
                if expect_json && forge_flow::json_reply::holds_no_json_object(&reply) {
                    if let Some(flag) = opts.unanswered_verdict {
                        flag.set(true);
                    }
                }
                // The spend this step cost is recorded whether or not it
                // advanced, so the save still matters — and if it did not
                // land, the store's own code outranks the advance failure,
                // because retrying is the fix for one and not the other.
                if let Err(e) = db.save(db_path) {
                    eprintln!("Failed to save: {}", e);
                    return CommandOutcome::with_code(db.last_save_outcome().failure_exit_code());
                }
                return CommandOutcome::failed();
            }
        }

        // Persist after each step so an interrupted run stays resumable — and
        // stop when it is not, rather than paying for another step whose
        // record will not survive either.
        if let Err(e) = db.save(db_path) {
            eprintln!("Failed to save: {}", e);
            return CommandOutcome::with_code(db.last_save_outcome().failure_exit_code());
        }
    }

    print_completion(db, exec_id);
    if let Some(outcome) = visit_limit_outcome(db, exec_id) {
        eprintln!("[{}] ended with '{}': a step reached its max_visits limit", exec_id, outcome);
        return CommandOutcome::failed().and_changed();
    }
    CommandOutcome::changed()
}

/// The step `exec_id` is at, when it is a `run:` or `wait:` step.
fn current_tool_step(db: &Database, exec_id: &str) -> Option<forge_core::FlowStep> {
    let exec = db.flow_executions.get(exec_id)?;
    let step = db.flow_get(&exec.flow_id)?.steps.iter().find(|s| s.id == exec.state.current_step)?;
    (!exec.state.done && step.kind() != forge_core::StepKind::Prompt).then(|| step.clone())
}

/// Execute a `run:` or `wait:` step, advance the execution on its outcome and
/// save. `Err` carries the outcome the calling loop ends with, after the
/// failure was printed.
#[allow(clippy::too_many_arguments)]
fn advance_tool_step(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    step: &forge_core::FlowStep,
    cwd: Option<&Path>,
    feature: &Feature,
    verbose: bool,
    allow_unconfined: bool,
) -> Result<(), CommandOutcome> {
    let visit = db.flow_executions.get(exec_id).map(|e| e.state.executed.len() as u32 + 1).unwrap_or(1);
    let ctx = tool_step::ToolCtx {
        exec_id,
        visit,
        cwd,
        feature: Some(feature),
        verbose,
        poll: tool_step::WAIT_POLL,
        stop: &|| forge_agent::current_runtime_cancel().is_some_and(|c| c.is_requested()),
        allow_unconfined,
    };
    let reply = tool_step::execute(db, db_path, step, &ctx).map_err(|e| {
        eprintln!("Error: {}", e);
        CommandOutcome::failed().and_changed()
    })?;
    match db.flow_advance(exec_id, &reply) {
        Ok(Some(next)) => println!("-> {}", next),
        Ok(None) => println!("-> done"),
        Err(e) => {
            eprintln!("Could not advance: {}", e);
            return Err(CommandOutcome::failed().and_changed());
        }
    }
    db.save(db_path).map_err(|e| {
        eprintln!("Failed to save: {}", e);
        CommandOutcome::with_code(db.last_save_outcome().failure_exit_code())
    })
}

/// Say so when a step's `max_visits:` ended the flow. True when it did.
fn note_visit_limit(db: &Database, exec_id: &str, feature_id: &str) -> bool {
    let Some(outcome) = visit_limit_outcome(db, exec_id) else { return false };
    eprintln!("[batch] {}: ended with '{}': a step reached its max_visits limit", feature_id, outcome);
    true
}
