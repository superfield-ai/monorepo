use crate::*;
use std::collections::HashSet;

fn export_envelope(
    db: &Database,
    now: u64,
    active_feature_ids: &HashSet<String>,
    active_group_ids: &HashSet<String>,
) -> Result<serde_json::Value, String> {
    let mut value = serde_json::to_value(db).map_err(|e| e.to_string())?;
    let db_object = value
        .as_object_mut()
        .ok_or_else(|| "the database did not serialize as an object".to_string())?;
    let features = db_object
        .get_mut("features")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| "the exported database has no feature map".to_string())?;

    for (id, feature) in &db.features {
        let exported = features
            .get_mut(id)
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| format!("feature '{id}' did not serialize as an object"))?;
        let state = claim_state(feature, now);
        exported.insert(
            "claim_state".to_string(),
            serde_json::json!(claim_state_label(&state)),
        );
        exported.insert(
            "claim_reclaimable".to_string(),
            serde_json::json!(state.is_reclaimable()),
        );
        exported.insert(
            "lease_remaining".to_string(),
            serde_json::json!(state.secs_remaining()),
        );
        exported.insert(
            "lease_elapsed".to_string(),
            serde_json::json!(state.secs_held()),
        );
        exported.insert(
            "lease_expired_ago".to_string(),
            serde_json::json!(state.secs_since_expiry()),
        );
        exported.insert(
            "active".to_string(),
            serde_json::json!(active_feature_ids.contains(id)),
        );
    }

    let groups = db_object
        .get_mut("groups")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| "the exported database has no group map".to_string())?;
    for id in db.groups.keys() {
        let exported = groups
            .get_mut(id)
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| format!("group '{id}' did not serialize as an object"))?;
        exported.insert(
            "active".to_string(),
            serde_json::json!(active_group_ids.contains(id)),
        );
    }

    Ok(serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "taken_at": now,
        "lease_length": ClaimState::lease_secs(),
        "db": value,
    }))
}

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
            let active_feature_ids = db
                .features
                .keys()
                .filter(|id| !db.feature_archived(id))
                .cloned()
                .collect();
            let active_group_ids = db
                .groups
                .keys()
                .filter(|id| !db.group_archived(id))
                .cloned()
                .collect();
            if let Err(why) = db.thaw_all() {
                eprintln!("Failed to export: {}", why);
                return CommandOutcome::failed();
            }
            let envelope = match export_envelope(db, now, &active_feature_ids, &active_group_ids) {
                Ok(envelope) => envelope,
                Err(why) => {
                    eprintln!("Failed to export: {}", why);
                    return CommandOutcome::failed();
                }
            };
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

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(id: &str) -> Feature {
        Feature {
            id: id.to_string(),
            problem: format!("problem {id}"),
            branch_name: format!("feature/{id}"),
            status: FeatureStatus::Specced,
            archived_at: None,
            acceptance_criteria: vec!["criterion".to_string()],
            test_plan: vec!["test".to_string()],
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 5,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        }
    }

    #[test]
    fn export_carries_forgectls_claim_verdict_and_clock() {
        let now = 1_000_000;
        let lease = ClaimState::lease_secs();
        let mut held = feature("held");
        held.claimed_by = Some("agent-held".to_string());
        held.claimed_at = Some(now - 100);
        let mut expired = feature("expired");
        expired.claimed_by = Some("agent-expired".to_string());
        expired.claimed_at = Some(now - lease - 60);
        let mut released = feature("released");
        released.status = FeatureStatus::Merged;
        released.claimed_by = Some("agent-done".to_string());
        released.claimed_at = Some(now - 10);

        let mut db = Database::new();
        db.add_feature(held);
        db.add_feature(expired);
        db.add_feature(released);
        db.add_feature(feature("unclaimed"));
        let active = HashSet::from([
            "held".to_string(),
            "expired".to_string(),
            "unclaimed".to_string(),
        ]);
        let envelope = export_envelope(&db, now, &active, &HashSet::new()).unwrap();
        let features = envelope["db"]["features"].as_object().unwrap();

        assert_eq!(envelope["schema_version"], 13);
        assert_eq!(envelope["taken_at"], now);
        assert_eq!(envelope["lease_length"], lease);
        assert_eq!(features["held"]["claim_state"], "held");
        assert_eq!(features["held"]["claim_reclaimable"], false);
        assert_eq!(features["held"]["lease_elapsed"], 100);
        assert_eq!(features["held"]["lease_remaining"], lease - 100);
        assert_eq!(features["expired"]["claim_state"], "expired");
        assert_eq!(features["expired"]["lease_expired_ago"], 60);
        assert_eq!(features["released"]["claim_state"], "released");
        assert_eq!(features["unclaimed"]["claim_state"], "unclaimed");
        assert_eq!(features["released"]["active"], false);
        assert_eq!(features["held"]["active"], true);
    }

    #[test]
    fn enriched_export_imports_without_losing_the_raw_claim() {
        let now = 1_000_000;
        let mut claimed = feature("claimed");
        claimed.claimed_by = Some("agent-1".to_string());
        claimed.claimed_at = Some(now - 300);
        let mut db = Database::new();
        db.add_feature(claimed);
        let active = HashSet::from(["claimed".to_string()]);
        let envelope = export_envelope(&db, now, &active, &HashSet::new()).unwrap();
        let raw = serde_json::to_string(&envelope).unwrap();
        let root = std::env::temp_dir().join(format!(
            "forgectl-export-claim-round-trip-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = root.join("plan");

        let (features, groups, version) = import_database(&store, &raw, false).unwrap();
        assert_eq!((features, groups, version), (1, 0, SCHEMA_VERSION));
        let loaded = Database::load(&store).unwrap();
        assert_eq!(
            loaded.features["claimed"].claimed_by.as_deref(),
            Some("agent-1")
        );
        assert_eq!(loaded.features["claimed"].claimed_at, Some(now - 300));

        let _ = std::fs::remove_dir_all(root);
    }
}
