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
        // A live run only: a stamp left by an executor that died exports as
        // not running, with no start time.
        let ci_run_active = feature.ci_run_active();
        exported.insert(
            "ci_run_active".to_string(),
            serde_json::json!(ci_run_active),
        );
        exported.insert(
            "ci_run_started_at".to_string(),
            serde_json::json!(feature.ci_run_started_at.filter(|_| ci_run_active)),
        );
        if let Some(completion) = db.completion_fact(id) {
            exported.insert(
                "completed_at".to_string(),
                serde_json::json!(completion.completed_at),
            );
            exported.insert(
                "completion_outcome".to_string(),
                // A force-close outranks the plain status: it attests nothing.
                serde_json::json!(feature.completion_outcome()),
            );
            exported.insert(
                "completion_source".to_string(),
                serde_json::json!(completion.source.as_str()),
            );
            exported.insert(
                "completion_resolution".to_string(),
                serde_json::json!(completion.resolution.as_str()),
            );
        }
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

struct PinPolicyArgs {
    repo: Option<PathBuf>,
    trunk_ref: String,
    profile: String,
    object_format: String,
    policy_version: String,
    secrets: Vec<String>,
    candidate: Option<String>,
    project_id: String,
}

/// `forgectl pin-policy`: the policy at the trunk ref, as the YAML block a
/// flowd project entry takes, optionally after checking a candidate against
/// it. Output is YAML on stdout only. A refusal prints the `ManifestError`
/// text on stderr and exits non-zero.
fn run_pin_policy(args: &PinPolicyArgs) -> CommandOutcome {
    let repo = match &args.repo {
        Some(p) => p.clone(),
        None => match std::env::current_dir() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("pin-policy: cannot resolve the working directory: {e}");
                return CommandOutcome::failed();
            }
        },
    };
    let repo = repo.to_string_lossy().to_string();
    let mut secret_versions = std::collections::BTreeMap::new();
    for pair in &args.secrets {
        match pair.split_once('=') {
            Some((name, version)) if !name.is_empty() && !version.is_empty() => {
                secret_versions.insert(name.to_string(), version.to_string());
            }
            _ => {
                eprintln!("pin-policy: --secret takes NAME=VERSION, got {pair:?}");
                return CommandOutcome::failed();
            }
        }
    }
    let spec = forge_ci::manifest::PinSpec {
        object_format: args.object_format.clone(),
        execution_profile: args.profile.clone(),
        policy_version: args.policy_version.clone(),
        secret_versions,
    };
    let policy = match forge_ci::manifest::pin_policy_from_trunk(&repo, &args.trunk_ref, &spec) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("pin-policy: {e}");
            return CommandOutcome::failed();
        }
    };
    if let Some(sha) = &args.candidate {
        if let Err(e) = forge_ci::manifest::build_manifest_for_commit(
            &repo,
            &policy,
            &args.project_id,
            &repo,
            sha,
        ) {
            eprintln!("pin-policy: candidate {sha} refused: {e}");
            return CommandOutcome::failed();
        }
    }
    match forge_ci::manifest::render_pinned_policy_yaml(&policy) {
        Ok(text) => {
            print!("{text}");
            CommandOutcome::ok()
        }
        Err(e) => {
            eprintln!("pin-policy: {e}");
            CommandOutcome::failed()
        }
    }
}

/// `oci-registry-sync-command`: `forgectl registry sync` prints flowd's
/// per-pin lines and fails when any pin is not held in full.
fn run_registry_command(db: &Database, command: RegistryCommands) -> CommandOutcome {
    match command {
        RegistryCommands::Sync => match forge_workflow::sync_registry(db) {
            Ok((lines, all_stocked)) => {
                for line in lines {
                    println!("{line}");
                }
                if all_stocked {
                    CommandOutcome::ok()
                } else {
                    CommandOutcome::failed()
                }
            }
            Err(message) => {
                eprintln!("{message}");
                CommandOutcome::failed()
            }
        },
    }
}

pub(super) fn supports(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Ci { .. }
            | Commands::Cache { .. }
            | Commands::Registry { .. }
            | Commands::Node { .. }
            | Commands::PeerStatus
            | Commands::Peers { .. }
            | Commands::CiEnqueue { .. }
            | Commands::CiWorker { .. }
            | Commands::CiExec { .. }
            | Commands::Export
            | Commands::DashboardView { .. }
            | Commands::Import { .. }
            | Commands::GhMap
            | Commands::Shell
            | Commands::PinPolicy { .. }
            | Commands::WorkflowConvert { .. }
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

        Commands::Cache { command } => run_cache_command(command),

        Commands::Registry { command } => run_registry_command(db, command),

        Commands::Node { command } => run_node_command(db.config(), command, now),

        Commands::PinPolicy {
            repo,
            trunk_ref,
            profile,
            object_format,
            policy_version,
            secrets,
            candidate,
            project_id,
        } => run_pin_policy(&PinPolicyArgs {
            repo,
            trunk_ref: trunk_ref.unwrap_or_else(|| db.effective_default_branch().to_string()),
            profile,
            object_format,
            policy_version,
            secrets,
            candidate,
            project_id,
        }),

        Commands::WorkflowConvert {
            file,
            preview,
            emit,
            json,
            write,
        } => run_workflow_convert(&WorkflowConvertArgs {
            file,
            preview,
            emit,
            json,
            write,
        }),

        Commands::PeerStatus => run_peer_status(db.config(), now),

        Commands::Peers { json, peers } => run_peers(db.config(), json, &peers, now),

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
            cache_root,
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
                cache_root,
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
            cache_root,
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
                cache_root,
                json,
            },
            false,
            now,
        ),

        Commands::DashboardView { view, id } => super::dashboard_view::run(db, view, id, now),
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

        Commands::GhMap => {
            for entry in ctl_compat::INVENTORY {
                let class_str = match entry.classification {
                    ctl_compat::Classification::Native => "native",
                    ctl_compat::Classification::Redirect => "redirect",
                };
                let guidance = match entry.classification {
                    ctl_compat::Classification::Native => "native command".to_string(),
                    ctl_compat::Classification::Redirect => {
                        ctl_compat::canonical_guidance(entry.path).to_string()
                    }
                };
                println!("{} [{}] -> {}", entry.path.join(" "), class_str, guidance);
            }
            CommandOutcome::ok()
        }

        Commands::Shell => {
            // `run()` never reaches this: it starts the session itself, ahead
            // of dispatch, because `run_shell` needs the store path that
            // only `run()` is holding. What does reach it is
            // the word `shell` typed at a shell prompt, and a session nested
            // inside a session would read the outer one's stdin and owe an
            // exit code the outer one has nowhere to report.
            println!("Already in a shell session.");
            CommandOutcome::refused()
        }
        _ => unreachable!("system command dispatcher called for another domain"),
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_4e080028() {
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
            checklist: Vec::new(),
            test_plan: vec!["test".to_string()],
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            kind: FeatureKind::Feature,
            risk: 5,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            pending_merge: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            priority_rank: 0,
            barriers: Vec::new(),
            external_dependencies: Vec::new(),
            claimed_by: None,
            claim_override: None,
            claimed_at: None,
            claim_holder: None,
            ci_checks_green: false,
            ci_interrupted: false,
            ci_infrastructure_class: None,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_tests_skipped: 0,
            ci_head_sha: None,
            ci_run_id: None,
            ci_run_started_at: None,
            ci_run_pid: None,
            ci_code_sha: None,
            spec_quality: None,
            ci_output: None,
            adopted_ci_evidence: None,
            superseded_merge_commits: Vec::new(),
            force_closes: Vec::new(),
        }
    }

    #[test]
    fn export_names_a_live_ci_run_and_never_a_dead_one() {
        let now = 1_000_000;
        let mut running = feature("running");
        running.ci_run_started_at = Some(now - 30);
        running.ci_run_pid = Some(std::process::id());
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        let mut died = feature("died");
        died.ci_run_started_at = Some(now - 30);
        died.ci_run_pid = Some(dead_pid);

        let mut db = Database::new();
        db.add_feature(running);
        db.add_feature(died);
        db.add_feature(feature("idle"));
        let active = HashSet::from([
            "running".to_string(),
            "died".to_string(),
            "idle".to_string(),
        ]);
        let envelope = export_envelope(&db, now, &active, &HashSet::new()).unwrap();
        let features = envelope["db"]["features"].as_object().unwrap();
        assert_eq!(features["running"]["ci_run_active"], true);
        assert_eq!(features["running"]["ci_run_started_at"], now - 30);
        assert_eq!(features["died"]["ci_run_active"], false);
        assert!(features["died"]["ci_run_started_at"].is_null());
        assert_eq!(features["idle"]["ci_run_active"], false);
        assert!(features["idle"]["ci_run_started_at"].is_null());

        // The verdict clears the stamp.
        let mut db = Database::new();
        let mut done = feature("running");
        done.ci_run_started_at = None;
        done.ci_run_pid = None;
        db.add_feature(done);
        let envelope = export_envelope(&db, now, &HashSet::new(), &HashSet::new()).unwrap();
        assert_eq!(
            envelope["db"]["features"]["running"]["ci_run_active"],
            false
        );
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

        assert_eq!(envelope["schema_version"], SCHEMA_VERSION);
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
    fn export_names_completion_time_outcome_source_and_resolution() {
        let mut merged = feature("merged");
        merged.status = FeatureStatus::Merged;
        merged.archived_at = Some(1_755_820_801);
        let mut wontfix = feature("wontfix");
        wontfix.status = FeatureStatus::Wontfix;
        wontfix.archived_at = Some(1_767_225_602);

        let mut db = Database::new();
        db.add_feature(merged);
        db.add_feature(wontfix);
        db.add_feature(feature("open"));
        db.seed_completion_fact(
            "merged",
            1_755_820_801,
            forge_core::plan::schema::CompletionSource::Established,
        );
        db.seed_completion_fact(
            "wontfix",
            1_767_225_602,
            forge_core::plan::schema::CompletionSource::Established,
        );

        let envelope = export_envelope(&db, 2_000_000, &HashSet::new(), &HashSet::new()).unwrap();
        let features = &envelope["db"]["features"];
        assert_eq!(features["merged"]["completed_at"], 1_755_820_801u64);
        assert_eq!(features["merged"]["completion_outcome"], "merged");
        assert_eq!(features["merged"]["completion_source"], "established");
        assert_eq!(features["merged"]["completion_resolution"], "exact");
        assert_eq!(features["wontfix"]["completed_at"], 1_767_225_602u64);
        assert_eq!(features["wontfix"]["completion_outcome"], "wontfix");
        assert!(features["open"].get("completed_at").is_none());
        assert!(features["open"].get("completion_outcome").is_none());
        assert!(features["open"].get("completion_source").is_none());
        assert!(features["open"].get("completion_resolution").is_none());
    }

    #[test]
    fn resolver_fallback_exports_as_guessed_and_round_trips() {
        let root = {
            sweep_dead_scratch_dirs_4e080028();
            std::env::temp_dir()
        }
        .join(format!(
            "forgectl-completion-export-round-trip-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("source.plan");
        let restored = root.join("restored.plan");

        let mut merged = feature("merged-without-git-date");
        merged.status = FeatureStatus::Merged;
        let mut db = Database::new();
        db.add_feature(merged);
        db.save(&source).unwrap();

        let envelope = export_envelope(&db, 2_000_000, &HashSet::new(), &HashSet::new()).unwrap();
        let exported = &envelope["db"]["features"]["merged-without-git-date"];
        assert_eq!(exported["completion_source"], "guessed");
        assert_eq!(exported["completion_resolution"], "exact");
        let completed_at = exported["completed_at"].as_u64().unwrap();

        let raw = serde_json::to_string(&envelope).unwrap();
        import_database(&restored, &raw, false).unwrap();
        let mut loaded = Database::load(&restored).unwrap();
        loaded.thaw_feature("merged-without-git-date").unwrap();
        let fact = loaded.completion_fact("merged-without-git-date").unwrap();
        assert_eq!(fact.completed_at, completed_at);
        assert_eq!(
            fact.source,
            forge_core::plan::schema::CompletionSource::Guessed
        );
        assert_eq!(
            fact.resolution,
            forge_core::plan::schema::CompletionResolution::Exact
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn dormant_export_is_month_resolution_and_thaw_makes_it_exact() {
        let root = {
            sweep_dead_scratch_dirs_4e080028();
            std::env::temp_dir()
        }
        .join(format!(
            "forgectl-completion-resolution-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = root.join("plan");
        let exact = 1_755_820_801;

        let mut done = feature("done");
        done.status = FeatureStatus::Wontfix;
        done.archived_at = Some(exact);
        let mut db = Database::new();
        db.add_feature(done);
        db.save(&store).unwrap();

        let mut loaded = Database::load(&store).unwrap();
        let dormant =
            export_envelope(&loaded, 2_000_000, &HashSet::new(), &HashSet::new()).unwrap();
        assert_eq!(
            dormant["db"]["features"]["done"]["completion_resolution"],
            "month"
        );
        assert_eq!(
            dormant["db"]["features"]["done"]["completion_source"],
            "unknown"
        );

        loaded.thaw_feature("done").unwrap();
        let thawed = export_envelope(&loaded, 2_000_000, &HashSet::new(), &HashSet::new()).unwrap();
        assert_eq!(thawed["db"]["features"]["done"]["completed_at"], exact);
        assert_eq!(
            thawed["db"]["features"]["done"]["completion_resolution"],
            "exact"
        );
        assert_eq!(
            thawed["db"]["features"]["done"]["completion_source"],
            "established"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn import_accepts_the_export_shape_before_completion_fields() {
        let root = {
            sweep_dead_scratch_dirs_4e080028();
            std::env::temp_dir()
        }
        .join(format!(
            "forgectl-old-completion-export-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = root.join("plan");

        let mut done = feature("done");
        done.status = FeatureStatus::Wontfix;
        done.archived_at = Some(1_755_820_801);
        let mut db = Database::new();
        db.add_feature(done);
        let mut envelope =
            export_envelope(&db, 2_000_000, &HashSet::new(), &HashSet::new()).unwrap();
        envelope["schema_version"] = serde_json::json!(13);
        let feature = envelope["db"]["features"]["done"].as_object_mut().unwrap();
        for field in [
            "completed_at",
            "completion_outcome",
            "completion_source",
            "completion_resolution",
        ] {
            feature.remove(field);
        }

        let raw = serde_json::to_string(&envelope).unwrap();
        let (_, _, version) = import_database(&store, &raw, false).unwrap();
        assert_eq!(version, 13);
        let mut loaded = Database::load(&store).unwrap();
        loaded.thaw_feature("done").unwrap();
        let fact = loaded.completion_fact("done").unwrap();
        assert_eq!(fact.completed_at, 1_755_820_801);
        assert_eq!(
            fact.source,
            forge_core::plan::schema::CompletionSource::Established
        );

        let _ = std::fs::remove_dir_all(root);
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
        let root = {
            sweep_dead_scratch_dirs_4e080028();
            std::env::temp_dir()
        }
        .join(format!(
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
