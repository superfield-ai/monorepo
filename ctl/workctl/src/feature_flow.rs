/// The feature-bound path used by `workctl work`/`loop`: binds `{{feature.*}}`
/// placeholders into every prompt (see `interpolate_feature`) on top of the
/// ordinary `@skill:` resolution. The execution advances on the one driver, so
/// the budget, the spend record and the spin check apply here as they do to
/// `flow auto` (`workctl-loops-on-the-flow-driver`). A halted execution is a
/// failed round.
fn run_flow_auto_with_feature(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    opts: &AutoOptions,
    feature: &Feature,
) -> CommandOutcome {
    let vendor_id = opts.vendor_id;
    let cfg = RunConfig {
        vendor_id: vendor_id.to_string(),
        sandbox: opts.sandbox.clone(),
        timeout: opts.timeout,
        verbose: opts.verbose,
        max_steps: opts.max_steps,
        cwd: opts.cwd.clone(),
        target: None,
        context: opts.context.clone(),
        allow_unconfined: opts.allow_unconfined,
    };

    // The flow's own `vendor:` field decides the vendor for this execution's
    // steps, as it does everywhere else; the sandboxes cover that vendor.
    let flow_id = db.flow_executions.get(exec_id).map(|e| e.flow_id.clone()).unwrap_or_default();
    let spec = vendor_policy::effective_spec(db, &flow_id, vendor_id);
    if let Err(e) = vendor_policy::resolve_policy(db, &spec) {
        println!("{}", e);
        return CommandOutcome::refused();
    }
    let job = drive::Job {
        db_path,
        cfg: &cfg,
        exec_id,
        root_exec_id: exec_id,
        depth: 0,
        feature: Some(feature),
        style: drive::Style::Feature,
        save: true,
        unanswered: opts.unanswered_verdict,
    };
    match drive::drive(db, &job) {
        drive::Driven::Over(ended) => {
            if let forge_flow::Ended::StepLimit { max } = ended {
                println!("\nStopped at the --max-steps limit of {}. Resume with:", max);
                println!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
            }
        }
        drive::Driven::Failed(failure) => return feature_failure(db, db_path, exec_id, vendor_id, failure),
    }
    print_completion(db, exec_id);
    if db.flow_executions.get(exec_id).is_some_and(|e| e.halted.is_some()) {
        return CommandOutcome::failed().and_changed();
    }
    if let Some(outcome) = visit_limit_outcome(db, exec_id) {
        eprintln!("[{}] ended with '{}': a step reached its max_visits limit", exec_id, outcome);
        return CommandOutcome::failed().and_changed();
    }
    CommandOutcome::changed()
}

/// What `workctl work` reports for a run the driver could not finish.
fn feature_failure(db: &mut Database, db_path: &Path, exec_id: &str, vendor_id: &str, failure: drive::Failure) -> CommandOutcome {
    let step_name = db.flow_executions.get(exec_id).map(|e| e.state.current_step.clone()).unwrap_or_default();
    match failure {
        drive::Failure::NotSaved { raw, code, .. } => {
            eprintln!("Failed to save: {}", raw);
            CommandOutcome::with_code(code)
        }
        drive::Failure::Error(e) => {
            eprintln!("Error: {}", e);
            CommandOutcome::failed().and_changed()
        }
        drive::Failure::Tool(e) | drive::Failure::Import(e) => {
            eprintln!("Error: {}", e);
            CommandOutcome::failed().and_changed()
        }
        drive::Failure::Exhausted { message, .. } => {
            eprintln!("{}", message);
            eprintln!("Execution {} left at step {}; resume with:", exec_id, step_name);
            eprintln!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
            CommandOutcome::failed().and_changed()
        }
        drive::Failure::Engineering { message, .. } => {
            eprintln!("Vendor error: {}", message);
            eprintln!(
                "Execution {} left at step {}; fix the vendor and resume with:",
                exec_id, step_name
            );
            eprintln!("  workctl flow auto {} --vendor {}", exec_id, vendor_id);
            CommandOutcome::failed().and_changed()
        }
        drive::Failure::NoAdvance { error, .. } => {
            println!("Could not advance: {}", error);
            println!("The vendor's reply may not match what the step expects (e.g. non-JSON");
            println!("for an `expect: json` step). Inspect it with --verbose.");
            // The spend this step cost is recorded whether or not it advanced,
            // so the save still matters. If it did not land, the store's own
            // code outranks the advance failure, because retrying is the fix
            // for one and not the other.
            if let Err(e) = db.save(db_path) {
                eprintln!("Failed to save: {}", e);
                return CommandOutcome::with_code(db.last_save_outcome().failure_exit_code());
            }
            CommandOutcome::failed()
        }
    }
}

/// Say so when a step's `max_visits:` ended the flow. True when it did.
fn note_visit_limit(db: &Database, exec_id: &str, feature_id: &str) -> bool {
    let Some(outcome) = visit_limit_outcome(db, exec_id) else { return false };
    eprintln!("[batch] {}: ended with '{}': a step reached its max_visits limit", feature_id, outcome);
    true
}
