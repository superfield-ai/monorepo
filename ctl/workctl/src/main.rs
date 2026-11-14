// `workctl-flowd-tests-never-touch-real-home`: unit tests run under a
// scratch HOME and XDG dirs; see `forge_core::test_home`.
#[cfg(test)]
forge_core::scratch_home_ctor!();

// `workctl-round-outcomes-honest`: what a round earned, what CI said, and
// every reply in full.
mod ci_digest;
mod measures;
mod queue;
mod read_only_flow;
mod reply_store;
mod round_outcome;
include!("harness.rs");
include!("harness_flow.rs");
include!("feature_flow.rs");
include!("prompt_context.rs");
include!("sandbox.rs");
include!("native_agent_turn.rs");
include!("read_only_sandbox.rs");
include!("forge_binary.rs");
include!("governance.rs");
include!("continuous.rs");
include!("continuous_merge.rs");
include!("continuous_workers.rs");
include!("continuous_parking.rs");
include!("continuous_abandon.rs");
include!("continuous_stack.rs");
include!("claim_holder.rs");
include!("continuous_events.rs");
include!("work_stop.rs");
include!("context_adapter.rs");
include!("unattended.rs");
fn main() {
    // `ctl-native-agent-turn-run`: the native agent turn wrapper is a process of its own, it reads no plan store.
    {
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some(NATIVE_TURN_SUBCOMMAND) {
            std::process::exit(native_turn_main(args.collect()));
        }
    }
    // Stderr, for the same reason forgectl does it: callers parse stdout.
    forge_core::print_version_banner("workctl", env!("CARGO_PKG_VERSION"));
    refuse_retired_no_sandbox_flag(std::env::args().skip(1));
    let cli = Cli::parse();
    let config = resolve_config(cli.db);
    let db_path = forge_core::config::plan_store_path(&config);
    // `eval` never opens the plan store: it reads a manifest and a results file,
    // and `capture` reads two sidecar files beside the store path, read-only.
    if let Commands::Eval { command } = &cli.command {
        std::process::exit(eval_cmd::execute_eval(&db_path, command).exit_code());
    }
    // `status` is the one command that must not die with the plan store: an
    // unreadable store is a labelled cell in its report, not an exit. It is
    // read-only, so there is nothing an empty database could overwrite.
    if let Commands::Status { json } = cli.command {
        let flowd_socket = config.flowd_socket.value.clone();
        let plan = Database::load_with_config(&db_path, config);
        let outcome = status::run(
            &db_path,
            &flowd_socket,
            plan.as_ref().map_err(|e| e.clone()),
            json,
        );
        std::process::exit(outcome.exit_code());
    }
    // A missing store already loads as an empty database, so any error here
    // means the store exists and cannot be read. Continuing would hand back an
    // empty database that the next mutating command would save straight over
    // the top of the user's real one.
    let mut db = match Database::load_with_config(&db_path, config) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Error: {}", e);
            eprintln!(
                "Refusing to continue: proceeding would overwrite {} with an empty database.",
                db_path.display()
            );
            std::process::exit(1);
        }
    };

    let outcome = execute_command(&mut db, &db_path, cli.command);
    if outcome.is_dirty() {
        // The same arm, and the same fix, as `forgectl`'s own dispatch: the
        // command has reported what it did, and this is the only place that
        // can say whether any of it outlived the process. Printing and falling
        // off the end left the mutation in the memory of a process one
        // statement from exiting, and told every caller that checks status —
        // the plugin's commands, the supervisor, the shell scripts around
        // both binaries — that it had landed. `forge-core` owns the two codes
        // so `workctl` and `forgectl` cannot come to mean different things by
        // them.
        if let Err(e) = db.save(&db_path) {
            eprintln!("Failed to save: {}", e);
            std::process::exit(db.last_save_outcome().failure_exit_code());
        }
    }
    // After the save, never instead of it: work that landed is worth keeping
    // even when the command as a whole did not do what it was asked. Only once
    // it is on disk does the process admit the failure — and until now it
    // never did, so a `flow auto` that broke, a `loop` that gave up on every
    // feature and a supervisor that exhausted its restarts all exited 0.
    if !outcome.succeeded() {
        std::process::exit(outcome.exit_code());
    }
}

// --- Tests ---

#[cfg(test)]
mod tests {
    // `tests-never-mutate-process-env`: the variables the redaction tests read
    // back, set before any test thread starts rather than by the tests.
    forge_core::pre_main_env!(
        "WORKCTL_TEST_SECRET" => "sk-not-a-real-secret-1234",
        "WORKCTL_TEST_SHORT" => "ab",
    );

    include!("tests/flow.rs");
    include!("tests/json_verdict.rs");
    include!("tests/agent_loop.rs");
    include!("tests/agent_sandbox.rs");
    include!("tests/native_vendor_conformance.rs");
    include!("tests/read_only_run.rs");
    include!("tests/credential_manager.rs");
    include!("tests/vendor_logins.rs");
    include!("tests/agent_egress.rs");
    include!("tests/import_and_config.rs");
    include!("tests/outcomes.rs");
    include!("tests/forge_binary.rs");
    include!("tests/continuous.rs");
    include!("tests/continuous_breaker.rs");
    include!("tests/continuous_parallel.rs");
    include!("tests/queue.rs");
    include!("tests/resumable_workers.rs");
    include!("tests/claim_execution_map.rs");
    include!("tests/status.rs");
    include!("tests/context_adapter.rs");
    include!("tests/trunk_merge.rs");
    include!("tests/stacking.rs");
    include!("tests/unattended.rs");
    include!("tests/step_bindings.rs");
    include!("tests/one_driver.rs");
}
