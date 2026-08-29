use crate::*;

pub(super) fn supports(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Ci { .. }
            | Commands::Node { .. }
            | Commands::PeerStatus
            | Commands::CiEnqueue { .. }
            | Commands::CiWorker { .. }
            | Commands::CiExec { .. }
            | Commands::Export
            | Commands::Import { .. }
            | Commands::Shell
    )
}

pub(super) fn execute(
    db: &mut Database,
    command: Commands,
    _agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    match command {
        Commands::Ci { command } => run_ci_command(db, command, now),

        Commands::Node { command } => run_node_command(db.config(), command, now),

        Commands::PeerStatus => run_peer_status(db.config()),

        Commands::CiEnqueue {
            sha,
            step,
            workflow,
            image,
            repo,
            peer_repos,
            json,
        } => run_ci_enqueue(
            db.config(),
            &CiEnqueueArgs {
                sha,
                step,
                workflow,
                image,
                repo,
                peer_repos,
                json,
            },
            now,
        ),

        Commands::CiWorker {
            peers,
            slots,
            repo,
            ack_timeout_secs,
            lease_secs,
            log_root,
            work_root,
            slot_dir,
            json,
        } => run_ci_worker(
            db.config(),
            &CiWorkerArgs {
                peers,
                slots,
                repo,
                ack_timeout_secs,
                lease_secs,
                log_root,
                work_root,
                slot_dir,
                json,
            },
            now,
        ),

        // Reachable only from `forgectl shell`, where a store is already open —
        // `run()` answers this command before the store is loaded, which is
        // where every other caller lands. It still reads nothing off `db` but
        // the node config, and the `--db` refusal above cannot fire here
        // because a shell session's store was named before the prompt existed.
        Commands::CiExec {
            sha,
            step,
            image,
            repo,
            slots,
            log_root,
            work_root,
            slot_dir,
            json,
        } => run_ci_exec(
            db.config(),
            &CiExecArgs {
                sha,
                step,
                image,
                repo,
                slots,
                log_root,
                work_root,
                slot_dir,
                json,
            },
            false,
            now,
        ),

        Commands::Export => {
            // Everything, history included. An export that quietly dropped
            // what shipped would make `export | import` a way to lose the
            // archive rather than a way to move it between machines — and it
            // is the completion dates it carries that let a restore into a
            // fresh store file each record under the month it really shipped
            // in instead of collapsing all of them onto one fallback.
            if let Err(why) = db.thaw_all() {
                eprintln!("Failed to export: {}", why);
                return CommandOutcome::failed();
            }
            let envelope = serde_json::json!({ "schema_version": SCHEMA_VERSION, "db": &*db });
            match serde_json::to_string_pretty(&envelope) {
                Ok(json) => println!("{}", json),
                Err(e) => {
                    // `forgectl export > backup.json` has already created the file
                    // by the time this runs, so the only thing separating a
                    // truncated export from a good one is this status.
                    eprintln!("Failed to export: {}", e);
                    return CommandOutcome::failed();
                }
            }
            CommandOutcome::ok()
        }

        Commands::Import { path, force } => {
            // Nothing off the command line reaches this: `run()` answers
            // `import` before the store is loaded, precisely because a store
            // this binary cannot read is the case `import` exists to recover.
            // What reaches it is the word typed at an `forgectl shell` prompt,
            // where the arm used to be
            // `unreachable!("import is handled by run()")` — a panic that
            // ended the session and everything in it that was not on disk yet.
            let store = resolve_db_path(db.config());
            let Some(path) = path else {
                // With no file named, `import` reads the export from stdin —
                // and in a session stdin is where the *next command* comes
                // from, so this would swallow the rest of the script and then
                // reject it as malformed JSON. The command line is where that
                // shape works, and it is still there.
                println!(
                    "Error: import with no file reads the export from stdin, and here stdin \
                     is the command stream."
                );
                println!(
                    "Name the file — `import <path>` — or leave the shell and run \
                     `forgectl import < backup.json`."
                );
                return CommandOutcome::refused();
            };
            match import_from(&store, Some(path.as_path()), force) {
                Ok(msg) => {
                    println!("{}", msg);
                    // The session is still holding the plan the import just
                    // replaced, and the store baseline it was loaded against.
                    // Leaving it there would let the next mutating command
                    // save the pre-import plan straight back over the restored
                    // one — the exact loss `import` is run to undo.
                    match Database::load_with_config(&store, db.config().clone()) {
                        Ok(fresh) => {
                            *db = fresh;
                            CommandOutcome::ok()
                        }
                        Err(e) => {
                            println!("Imported, but re-reading {} failed: {}", store.display(), e);
                            println!(
                                "Leave this session without changing anything: it still holds \
                                 the plan from before the import, and saving it would overwrite \
                                 what was just restored."
                            );
                            CommandOutcome::failed()
                        }
                    }
                }
                // Failure, not refusal — a code nothing reads today. `run()`
                // answers `import` before dispatch, so the shell is this
                // arm's only caller, and `run_shell` looks at `is_dirty()`
                // and never at the code: a session that typed a refused
                // `import` exits on what it did or did not manage to save.
                // The value is picked to match what `run_import` exits with
                // for the same error (1), so the number is already right for
                // whatever second caller reaches this arm.
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::failed()
                }
            }
        }

        Commands::Shell => {
            // `run()` never reaches this: it starts the session itself, ahead
            // of dispatch, because `run_shell` needs the store path and the
            // granted set that only `run()` is holding. What does reach it is
            // the word `shell` typed at a shell prompt, and a session nested
            // inside a session would read the outer one's stdin and owe an
            // exit code the outer one has nowhere to report.
            println!("Already in a shell session.");
            CommandOutcome::refused()
        }
        _ => unreachable!("system command dispatcher called for another domain"),
    }
}
