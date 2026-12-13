use crate::*;

/// Features that are not ready but could start stacked on their one open
/// dependency (`workctl run`'s default `--stack-depth`), apart from the ready
/// ones. The gate evidence a dependency needs sits beside the plan store.
fn stackable_candidates(db: &Database, caller: &str, now: u64) -> Vec<String> {
    let store = forge_core::config::plan_store_path(db.config());
    forge_core::stackable_ordered(
        &db.features,
        &db.gated(),
        &db.select_history,
        Some(caller),
        now,
        forge_core::DEFAULT_STACK_DEPTH,
        &|id| forge_core::fast_gate_sha(&store, id),
    )
}

fn show_plan_feature_json(
    db: &Database,
    id: &str,
    feature: &Feature,
    ready: bool,
    stackable: bool,
    now: u64,
) -> serde_json::Value {
    let state = claim_state(feature, now);
    let mut exported = serde_json::json!({
        "id": id,
        "status": feature.status.to_string(),
        "risk": feature.risk,
        "priority_rank": feature.priority_rank,
        "problem": feature.problem,
        "depends_on": feature.dependencies,
        "barriers": feature.barriers,
        "ready": ready,
        "stackable": stackable,
        "claimed_by": feature.claimed_by,
        "claim_state": claim_state_label(&state),
        "claim_reclaimable": state.is_reclaimable(),
        "merge_blockers": db.check_merge_ready(id),
    });
    if let Some(completion) = db.completion_fact(id) {
        let object = exported.as_object_mut().expect("feature JSON is an object");
        object.insert(
            "completed_at".to_string(),
            serde_json::json!(completion.completed_at),
        );
        object.insert(
            "completion_outcome".to_string(),
            // A force-close outranks the plain status: it attests nothing.
            serde_json::json!(feature.completion_outcome()),
        );
        object.insert(
            "completion_source".to_string(),
            serde_json::json!(completion.source.as_str()),
        );
        object.insert(
            "completion_resolution".to_string(),
            serde_json::json!(completion.resolution.as_str()),
        );
    }
    exported
}

/// The deprecation note the old read subcommands print on stderr, so stdout
/// (and `--json`) stay machine-readable. Owner decision, 31 October 2026.
pub(crate) fn deprecated(old: &str, new: &str) {
    eprintln!(
        "note: `forgectl {old}` is deprecated (owner decision, 31 October 2026); use `forgectl {new}`."
    );
}

/// Every live group with its children and blockers, as `show-plan --json` and
/// `show --json` both print them.
fn groups_json(db: &Database) -> Vec<serde_json::Value> {
    let mut live: Vec<(&String, &Group)> = db
        .groups
        .iter()
        .filter(|(id, _)| !db.group_archived(id))
        .collect();
    live.sort_by(|a, b| a.0.cmp(b.0));
    live.into_iter()
        .map(|(id, g)| {
            serde_json::json!({
                "id": id,
                "name": g.name,
                "goal": g.goal,
                "paths": g.paths,
                "complete": db.group_complete(id),
                "blocked_by": db.group_blocked(id),
                "children": g.children.iter().map(|c| match c {
                    GroupChild::Feature(f) => serde_json::json!({"feature": f}),
                    GroupChild::Group(gg) => serde_json::json!({"group": gg}),
                }).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// `forgectl show`'s mark for a row: one character per [`ReadyState`].
fn state_mark(state: forge_core::ReadyState) -> &'static str {
    match state {
        forge_core::ReadyState::Done => "+",
        forge_core::ReadyState::Ready => ">",
        forge_core::ReadyState::Claimed => "=",
        forge_core::ReadyState::Spinning => "~",
        forge_core::ReadyState::Blocked => ".",
        forge_core::ReadyState::PendingCriteria => "?",
    }
}

fn show_row_line(row: &forge_core::FeatureRow) -> String {
    let mut line = format!(
        "{} {} [{}] risk={} \u{2014} {}",
        state_mark(row.state),
        row.id,
        row.status,
        row.risk,
        truncate_problem(&row.problem, 72)
    );
    if !row.waits_on.is_empty() {
        line.push_str(&format!("  waits on: {}", row.waits_on.join(", ")));
    }
    if let Some(by) = &row.claimed_by {
        line.push_str(&format!("  claimed by {by}"));
    }
    if let Some(why) = &row.conflict {
        line.push_str(&format!("  conflict: {why}"));
    }
    if !row.open_items.is_empty() {
        line.push_str(&format!("  open: {}", row.open_items.join(", ")));
    }
    if let Some(kind) = &row.unattested {
        line.push_str(&format!("  UNATTESTED ({kind})"));
    }
    line
}

/// How the archived features in `ids` closed: merged with no force-close,
/// wontfix with none, and force-closed of either kind. A force-closed feature
/// is never counted as merged (`forgectl-force-close-unattested`).
#[derive(Default)]
struct OutcomeCounts {
    merged: usize,
    wontfix: usize,
    force_merged: usize,
    force_wontfix: usize,
}

fn outcome_counts<'a>(db: &Database, ids: impl Iterator<Item = &'a String>) -> OutcomeCounts {
    let mut counts = OutcomeCounts::default();
    for id in ids {
        let Some(f) = db.features.get(id) else {
            continue;
        };
        match (f.active_force_close().map(|c| c.kind), f.status) {
            (Some(forge_core::ForceCloseKind::Merged), _) => counts.force_merged += 1,
            (Some(forge_core::ForceCloseKind::Wontfix), _) => counts.force_wontfix += 1,
            (None, FeatureStatus::Wontfix) => counts.wontfix += 1,
            (None, _) => counts.merged += 1,
        }
    }
    counts
}

/// Whether `gid` or any group under it holds a row `show` kept.
fn group_has_rows(
    db: &Database,
    gid: &str,
    rows: &HashMap<&str, &forge_core::FeatureRow>,
    seen: &mut HashSet<String>,
) -> bool {
    if !seen.insert(gid.to_string()) {
        return false;
    }
    let Some(g) = db.groups.get(gid) else {
        return false;
    };
    g.children.iter().any(|c| match c {
        GroupChild::Feature(f) => rows.contains_key(f.as_str()),
        GroupChild::Group(sub) => group_has_rows(db, sub, rows, seen),
    })
}

fn print_show_tree(
    db: &Database,
    gid: &str,
    depth: usize,
    rows: &HashMap<&str, &forge_core::FeatureRow>,
    printed: &mut HashSet<String>,
) {
    if (db.group_archived(gid)
        && !rows
            .values()
            .any(|r| r.state == forge_core::ReadyState::Done))
        || !group_has_rows(db, gid, rows, &mut HashSet::new())
    {
        return;
    }
    let Some(group) = db.groups.get(gid) else {
        return;
    };
    let indent = "  ".repeat(depth);
    let blocked = db.group_blocked(gid);
    let status = if db.group_complete(gid) {
        "DONE"
    } else if !blocked.is_empty() {
        "BLOCKED"
    } else {
        "OPEN"
    };
    println!(
        "{}{} [{}] {}",
        indent,
        group.name,
        status,
        truncate_problem(&group.goal, 110)
    );
    if !blocked.is_empty() {
        println!("{}  blocked by: {}", indent, blocked.join(", "));
    }
    for child in &group.children {
        match child {
            GroupChild::Feature(fid) => {
                if let Some(row) = rows.get(fid.as_str()) {
                    println!("{}  {}", indent, show_row_line(row));
                    printed.insert(fid.clone());
                }
            }
            GroupChild::Group(sub) => print_show_tree(db, sub, depth + 1, rows, printed),
        }
    }
}

fn parse_show_status(text: &str) -> Result<FeatureStatus, String> {
    text.parse::<FeatureStatus>().map_err(|_| {
        format!("Unknown --status '{text}' (expected proposed, specced, in-progress, coded, qa, wontfix or merged)")
    })
}

/// `forgectl show --full`, and byte for byte what the deprecated `show-plan`
/// prints: the whole report. The ready set, the NEXT line and the wave all
/// come from the same `forge_core::view` functions `show` and `next` call, so
/// this cannot disagree with them. Kept in the shape `show-plan` always had
/// because tests and older scripts parse its `READY NOW` and tree lines.
fn full_report(db: &mut Database, agent: Option<&str>, now: u64, json: bool) -> CommandOutcome {
    // Same normalization as `ShowReady` above, and for the same reason.
    let caller = caller_of(agent);
    let ready = db.ready_ids(Some(caller), now, false);
    let held: Vec<String> = db
        .ready_ids(Some(caller), now, true)
        .into_iter()
        .filter(|id| !ready.contains(id))
        .collect();
    let stackable = stackable_candidates(db, caller, now);
    let next = ready.first().cloned();
    // Same call `select-batch` and `tick` make (max_speculative=2),
    // so the number printed here is what `select-batch` would
    // actually return right now, not an estimate of it — see
    // `wave-width-invisible`: READY NOW used to be read as if it were
    // dispatch width. Since the owner decisions of 12 November 2026 only
    // depends_on, claims, the spin guard and -n narrow it; touchpoints
    // are reported, not refused.
    let wave = db.next_n(Some(caller), now, 3).picks;
    let trunk = db.effective_default_branch().to_string();
    let dirty = trunk_dirt(db).unwrap_or_default();

    // Counted over the whole map, archived records included, and that
    // costs nothing: an archived record is a stub the load built out
    // of a directory name, so `done` and `total` are the real numbers
    // without a file having been opened for any of them.
    let total = db.features.len();
    let done = db.features.values().filter(|f| f.status.is_done()).count();
    let archived = db
        .features
        .keys()
        .filter(|id| db.feature_archived(id))
        .count();
    let groups_total = db.groups.len();
    let groups_done = db.groups.keys().filter(|g| db.group_complete(g)).count();

    let roots = match ordered_root_groups(db) {
        Ok(r) => r,
        Err(e) => {
            println!("Error: {}", e);
            return CommandOutcome::failed();
        }
    };

    if json {
        // Sorted by id: a `HashMap` order differs between two processes, and
        // `show-plan` has to equal `show --full` byte for byte.
        let mut live: Vec<(&String, &Feature)> = db
            .features
            .iter()
            .filter(|(id, _)| !db.feature_archived(id))
            .collect();
        live.sort_by(|a, b| a.0.cmp(b.0));
        let features: Vec<serde_json::Value> = live
            .into_iter()
            .map(|(id, feature)| {
                show_plan_feature_json(
                    db,
                    id,
                    feature,
                    ready.contains(id),
                    stackable.contains(id),
                    now,
                )
            })
            .collect();
        let groups = groups_json(db);
        let release_due: Vec<serde_json::Value> = crate::release_due_groups(db, &trunk)
            .into_iter()
            .map(|g| {
                serde_json::json!({
                    "group": g,
                    "sha": crate::release_sha_for(db, &g),
                    "command": format!(
                        "forgectl release-tag {g} {}{}",
                        crate::release_calver(now),
                        crate::release_sha_for(db, &g)
                            .map(|s| format!(" --sha {s}"))
                            .unwrap_or_default()
                    ),
                })
            })
            .collect();
        let mut open_audits: Vec<&forge_core::flake_audit::FlakeAudit> =
            db.flake_audits.values().filter(|a| a.is_open()).collect();
        open_audits.sort_by(|a, b| a.id.cmp(&b.id));
        let out = serde_json::json!({
            "release_due": release_due,
            "flake_audits": open_audits,
            "summary": {
                "features_total": total,
                "features_done": done,
                "features_archived": archived,
                "features_ready": ready.len(),
                "features_stackable": stackable.len(),
                "wave_width": wave.len(),
                "groups_total": groups_total,
                "groups_complete": groups_done,
                "trunk": trunk,
                "trunk_dirty_paths": dirty,
            },
            "next": next,
            "ready": ready,
            "claimed_unblocked": held,
            "stackable": stackable,
            "root_group_order": roots,
            "groups": groups,
            "features": features,
        });
        match serde_json::to_string_pretty(&out) {
            Ok(j) => println!("{}", j),
            Err(e) => {
                eprintln!("Error: {}", e);
                return CommandOutcome::failed();
            }
        }
        return CommandOutcome::ok();
    }

    println!("PLAN — {} features, {} groups", total, groups_total);
    println!(
        "  {}/{} features done, {} ready now; {}/{} groups complete",
        done,
        total,
        ready.len(),
        groups_done,
        groups_total
    );
    if archived > 0 {
        println!(
            "  {} of those are archived (fully completed groups are hidden from this view) \
             — forgectl archive-status",
            archived
        );
    }
    if dirty.is_empty() {
        println!("  trunk: {} (clean)", trunk);
    } else {
        println!(
            "  trunk: {} — {} uncommitted path(s); capture them before starting work",
            trunk,
            dirty.len()
        );
    }

    // `release-tag-cadence`: a complete group with no `<group>/v*`
    // tag on trunk is a release nobody cut. One line here, because a
    // list of every due group buried the plan
    // (`ctl-release-due-not-a-claim-gate`); `show-plan --json` lists
    // each with its command. Never cut here.
    let release_due = crate::release_due_groups(db, &trunk);
    if !release_due.is_empty() {
        println!();
        println!(
            "RELEASE DUE: {} complete group(s) without a release tag on {} (forgectl show-plan --json lists them)",
            release_due.len(),
            trunk
        );
    }

    // `ci-flake-audit-and-recheck-log`: every open flake audit, with
    // its age, owner, expiry and recheck-log length.
    let audit_lines = forge_core::flake_audit::open_audit_lines(&db.flake_audits, now);
    if !audit_lines.is_empty() {
        println!();
        for line in audit_lines {
            println!("{line}");
        }
    }

    // `ci-scheduled-and-tag-triggered-runs`: what flowd's scheduler
    // fired for this project, with every failed or missed run named.
    if let Some(lines) = crate::triggered_runs_section(db) {
        println!();
        for line in lines {
            println!("{line}");
        }
    }

    println!();
    match &next {
        Some(id) => {
            let f = &db.features[id];
            println!("NEXT");
            println!("  {} (risk {})", id, f.risk);
            println!("  {}", truncate_problem(&f.problem, 300));
            if let Some(pos) = db.group_position(id) {
                println!("  {}", pos);
            }
        }
        None => {
            println!("NEXT");
            println!(
                "  Nothing is ready. Run `forgectl idle-work` to see what would unblock the plan."
            );
        }
    }

    if !ready.is_empty() {
        println!();
        // "wave of M" is `select-batch`'s actual return length right
        // now (`Database::select_batch`, same max_speculative=2), not
        // an estimate — ready-count and dispatch-width are different
        // facts, and reporting only the first is what let an operator
        // read "10 ready now" as ten-wide parallelism when
        // `select-batch` could return exactly one.
        println!(
            "READY NOW ({} ready, wave of {}), in pick order",
            ready.len(),
            wave.len()
        );
        // When the wave narrows to one despite more being ready, name
        // the dominant cause here too — this is the view an operator
        // reads first, and it should not need a second command
        // (`select-batch --explain`) just to learn why.
        if wave.len() == 1 && ready.len() > 1 {
            let explanation = db.select_batch_explain(Some(caller), now, 2);
            let ready_set: HashSet<&str> = ready.iter().map(|s| s.as_str()).collect();
            let relevant: Vec<ExplainedSkip> = explanation
                .skipped
                .into_iter()
                .filter(|s| ready_set.contains(s.feature_id.as_str()))
                .collect();
            if let Some((cause, count)) = dominant_skip_cause(&relevant) {
                println!(
                    "  most ({}) are {} — see `forgectl select-batch --explain`",
                    count, cause
                );
            }
        }
        // The forge's own ordering, not a re-derivation of it. Walking
        // the group tree looked equivalent and was not: it knew nothing
        // about bumps, so the instant anything was bumped this list
        // disagreed with what select-next would hand out — the exact
        // failure it exists to prevent.
        for id in &ready {
            let f = &db.features[id];
            let mark = if f.bumped_now { "  (bumped)" } else { "" };
            println!(
                "  {} [{}] rank={} risk={}{}",
                id, f.status, f.priority_rank, f.risk, mark
            );
        }
    }

    if !held.is_empty() {
        println!();
        println!(
            "UNBLOCKED BUT CLAIMED ({}), held by someone else (forgectl show --claimed)",
            held.len()
        );
        for id in &held {
            let f = &db.features[id];
            println!(
                "  {} [{}] risk={} claimed by {}",
                id,
                f.status,
                f.risk,
                f.claimed_by.as_deref().unwrap_or("?")
            );
        }
    }

    if !stackable.is_empty() {
        println!();
        println!(
            "STACKABLE ({}), not ready: each can start on the branch of its one dependency that is in CI",
            stackable.len()
        );
        for id in &stackable {
            let f = &db.features[id];
            println!(
                "  {} [{}] rank={} risk={} on {}",
                id,
                f.status,
                f.priority_rank,
                f.risk,
                forge_core::open_dependencies(&db.features, id).join(", ")
            );
        }
    }

    println!();
    println!("THE PLAN");
    for (i, gid) in roots.iter().enumerate() {
        if i > 0 {
            println!();
        }
        print_group_tree(db, gid, 1, now);
    }
    // Printed as part of the plan rather than left out of it. These
    // features are otherwise nameable in this view only through READY
    // NOW, which filters out anything another caller holds — so a
    // claimed ungrouped feature appeared in no section at all, and the
    // one view an agent is told to read first could not tell it that
    // somebody was already working the feature it was about to start.
    let loose = ungrouped_features(db);
    if !loose.is_empty() {
        println!();
        println!(
            "  UNGROUPED ({}) \u{2014} in no group, so they sort after everything planned",
            loose.len()
        );
        for fid in &loose {
            let f = &db.features[*fid];
            println!("    {}", plan_feature_line(db, fid, f, true, now));
        }
    }
    println!();
    println!("  \u{2713}=done  \u{2192}=ready  \u{b7}=waiting");

    println!();
    println!("HOW TO WORK THIS");
    println!("  1. forgectl select-next --claim      pick and claim the next feature");
    println!("     forgectl claim <id>               ...or claim one you picked yourself; forgectl release-claim <id> gives it back");
    println!("  2. forgectl show-feature <id>        read its criteria, test plan and handoff");
    println!("  3. forgectl ensure-worktree <id>     get a worktree on its branch");
    println!("  4. ...implement, with tests...");
    println!("  5. forgectl sync-all <id>            record what git and CI actually say");
    println!("  6. forgectl check-merge-ready <id>   list anything still blocking");
    println!("  7. forgectl merge-feature <id>       merge (it pushes trunk itself)");
    println!();
    println!("  A feature is done when its acceptance criteria are met and its test plan passes.");
    println!(
        "  Status is derived from git and CI — never hand-set it; set-status takes only wontfix."
    );
    println!(
        "  There are no pull requests and no GitHub issues here; this plan is the source of truth."
    );
    CommandOutcome::ok()
}

/// Parse and validate a group's completion rule from `--completion`/
/// `--n-of-m`, the one place this logic lives so `add-group` and
/// `set-group-completion` cannot drift apart on what counts as valid.
///
/// `--n-of-m 0` is refused rather than accepted as `NOfM(0)`: that variant
/// would read every group as complete before any child finishes, which is
/// never what naming a threshold means.
fn parse_completion_rule(completion: &str, n_of_m: Option<u32>) -> Result<CompletionRule, String> {
    match n_of_m {
        Some(0) => Err("--n-of-m must be at least 1".to_string()),
        Some(n) => Ok(CompletionRule::NOfM(n)),
        None => match completion {
            "all" => Ok(CompletionRule::AllChildrenDone),
            "any" => Ok(CompletionRule::AnyChildDone),
            other => Err(format!(
                "Unknown --completion '{}' (expected 'all' or 'any')",
                other
            )),
        },
    }
}

pub(super) fn supports(command: &Commands) -> bool {
    matches!(
        command,
        Commands::AddGroup { .. }
            | Commands::SetGroupName { .. }
            | Commands::SetGroupGoal { .. }
            | Commands::SetGroupCompletion { .. }
            | Commands::SetGroupPaths { .. }
            | Commands::GroupAddFeature { .. }
            | Commands::GroupRemoveFeature { .. }
            | Commands::GroupAddChild { .. }
            | Commands::GroupRemoveChild { .. }
            | Commands::SetGroupDepends { .. }
            | Commands::RemoveGroupDepends { .. }
            | Commands::SetGroupScoutFeature { .. }
            | Commands::ListGroups
            | Commands::ShowGroup { .. }
            | Commands::Show(_)
            | Commands::ShowReady
            | Commands::Scores(_)
            | Commands::ShowPlan { .. }
            | Commands::ShowWaterfall
            | Commands::CheckMergeReady { .. }
            | Commands::CheckGroupComplete { .. }
            | Commands::ArchiveStatus { .. }
    )
}

pub(super) fn execute(
    db: &mut Database,
    command: Commands,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    match command {
        Commands::AddGroup {
            id,
            name,
            goal,
            completion,
            n_of_m,
        } => {
            // Same reason as `add-feature`: a group id is a file name too.
            if let Err(why) = forge_core::plan::schema::validate_entity_id("group", &id) {
                println!("{}", why);
                return CommandOutcome::refused();
            }
            let rule = match parse_completion_rule(&completion, n_of_m) {
                Ok(rule) => rule,
                Err(why) => {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
            };
            db.add_group(Group {
                id: id.clone(),
                name,
                goal,
                archived_at: None,
                children: Vec::new(),
                depends_on: Vec::new(),
                completion: rule,
                scout_feature_id: None,
                paths: Vec::new(),
            });
            println!("Added group {}", id);
            CommandOutcome::changed()
        }

        Commands::SetGroupName { id, name } => match db.get_group_mut(&id) {
            Some(g) => {
                g.name = name;
                println!("Updated name for {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Group {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetGroupGoal { id, goal } => match db.get_group_mut(&id) {
            Some(g) => {
                g.goal = goal;
                println!("Updated goal for {}", id);
                CommandOutcome::changed()
            }
            None => {
                println!("Group {} not found", id);
                CommandOutcome::refused()
            }
        },

        Commands::SetGroupPaths { group_id, paths } => {
            if let Some(bad) = paths.iter().find(|p| p.trim().is_empty()) {
                println!("Refusing an empty path glob ({:?})", bad);
                return CommandOutcome::refused();
            }
            let mut cleaned: Vec<String> = Vec::new();
            for p in paths {
                if !cleaned.contains(&p) {
                    cleaned.push(p);
                }
            }
            match db.get_group_mut(&group_id) {
                Some(g) => {
                    if g.paths == cleaned {
                        println!("{} paths unchanged", group_id);
                        return CommandOutcome::ok();
                    }
                    g.paths = cleaned;
                    println!(
                        "{} paths={}",
                        group_id,
                        if g.paths.is_empty() {
                            "none".to_string()
                        } else {
                            g.paths.join(", ")
                        }
                    );
                    CommandOutcome::changed()
                }
                None => {
                    println!("Group {} not found", group_id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::SetGroupCompletion {
            id,
            completion,
            n_of_m,
        } => {
            // Checked first, same reason `set-problem` checks the id before
            // the text it is handed: when both the id and the rule are
            // wrong, naming the id is what saves the operator a second
            // failed attempt.
            if !db.groups.contains_key(&id) {
                println!("Group {} not found", id);
                return CommandOutcome::refused();
            }
            let rule = match parse_completion_rule(&completion, n_of_m) {
                Ok(rule) => rule,
                Err(why) => {
                    println!("{}", why);
                    return CommandOutcome::refused();
                }
            };
            let g = db
                .get_group_mut(&id)
                .expect("the group was found a few lines above");
            g.completion = rule;
            println!("Updated completion rule for {}", id);
            CommandOutcome::changed()
        }

        Commands::GroupAddFeature {
            group_id,
            feature_id,
        } => {
            if !db.features.contains_key(&feature_id) {
                println!("Feature {} not found", feature_id);
                return CommandOutcome::refused();
            }
            let child = GroupChild::Feature(feature_id.clone());
            match db.get_group_mut(&group_id) {
                Some(g) => {
                    if !g.children.contains(&child) {
                        g.children.push(child);
                    }
                    println!("Added {} to group {}", feature_id, group_id);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Group {} not found", group_id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::GroupRemoveFeature {
            group_id,
            feature_id,
        } => match db.get_group_mut(&group_id) {
            Some(g) => {
                let len = g.children.len();
                g.children
                    .retain(|c| c != &GroupChild::Feature(feature_id.clone()));
                if g.children.len() == len {
                    println!("Group {} does not contain feature {}", group_id, feature_id);
                    CommandOutcome::ok()
                } else {
                    println!("Removed {} from group {}", feature_id, group_id);
                    CommandOutcome::changed()
                }
            }
            None => {
                println!("Group {} not found", group_id);
                CommandOutcome::refused()
            }
        },

        Commands::GroupAddChild {
            parent_id,
            child_id,
        } => match db.add_child_group(&parent_id, &child_id) {
            Ok(()) => {
                println!("Added {} to group {}", child_id, parent_id);
                CommandOutcome::changed()
            }
            Err(e) => {
                println!("{}", e);
                CommandOutcome::refused()
            }
        },

        Commands::GroupRemoveChild {
            parent_id,
            child_id,
        } => {
            // The parent is checked separately from the child, because the
            // two answers are different events: a group that is not there is a
            // refusal, while a child that is already not in it is the state
            // the caller asked for.
            let Some(parent) = db.groups.get(&parent_id) else {
                println!("Group {} not found", parent_id);
                return CommandOutcome::refused();
            };
            if !parent
                .children
                .contains(&GroupChild::Group(child_id.clone()))
            {
                println!("Group {} does not contain {}", parent_id, child_id);
                return CommandOutcome::ok();
            }
            db.remove_child_group(&parent_id, &child_id);
            println!("Removed {} from group {}", child_id, parent_id);
            CommandOutcome::changed()
        }

        Commands::SetGroupDepends {
            group_id,
            depends_on,
        } => {
            if !db.groups.contains_key(&depends_on) {
                println!("Group {} not found", depends_on);
                return CommandOutcome::refused();
            }
            match db.get_group_mut(&group_id) {
                Some(g) => {
                    if !g.depends_on.contains(&depends_on) {
                        g.depends_on.push(depends_on.clone());
                    }
                    println!("{} now depends on {}", group_id, depends_on);
                    CommandOutcome::changed()
                }
                None => {
                    println!("Group {} not found", group_id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::RemoveGroupDepends {
            group_id,
            depends_on,
        } => match db.get_group_mut(&group_id) {
            Some(g) => {
                let len = g.depends_on.len();
                g.depends_on.retain(|d| d != &depends_on);
                if g.depends_on.len() == len {
                    println!("{} does not depend on {}", group_id, depends_on);
                    CommandOutcome::ok()
                } else {
                    println!("Removed dependency {} from group {}", depends_on, group_id);
                    CommandOutcome::changed()
                }
            }
            None => {
                println!("Group {} not found", group_id);
                CommandOutcome::refused()
            }
        },

        Commands::SetGroupScoutFeature {
            group_id,
            feature_id,
        } => match db.get_group_mut(&group_id) {
            Some(g) => {
                g.scout_feature_id = feature_id.clone();
                println!(
                    "{} scout_feature={}",
                    group_id,
                    feature_id.as_deref().unwrap_or("none")
                );
                CommandOutcome::changed()
            }
            None => {
                println!("Group {} not found", group_id);
                CommandOutcome::refused()
            }
        },

        Commands::ListGroups => {
            let mut archived = 0;
            for (id, group) in &db.groups {
                // The active set, as in `list-features`. An archived group's
                // record is a stub until its file is read, so listing one here
                // would print an empty name and no children — a description of
                // a group that does not exist rather than of the one that did.
                if db.group_archived(id) {
                    archived += 1;
                    continue;
                }
                let done = db.group_complete(id);
                let blocked = !db.group_blocked(id).is_empty();
                let status = if done {
                    "DONE"
                } else if blocked {
                    "BLOCKED"
                } else {
                    "OPEN"
                };
                let deps = if group.depends_on.is_empty() {
                    String::new()
                } else {
                    format!(" deps=[{}]", group.depends_on.join(","))
                };
                println!(
                    "{} [{}] {} ({} children){}",
                    id,
                    status,
                    group.name,
                    group.children.len(),
                    deps
                );
            }
            if archived > 0 {
                println!("({} archived — forgectl archive-status)", archived);
            }
            CommandOutcome::ok()
        }

        Commands::ShowGroup { id } => {
            // Its own record, for the same reason `show-feature` reads one:
            // an archived group loads as a stub whose goal is empty and whose
            // child list is empty, and printing that would describe a group
            // nobody ever wrote.
            if let Err(why) = db.thaw_group(&id) {
                println!("{}", why);
                return CommandOutcome::failed();
            }
            match db.groups.get(&id) {
                Some(g) => {
                    let done = db.group_complete(&id);
                    let blocked = db.group_blocked(&id);
                    let status = if done {
                        "DONE"
                    } else if !blocked.is_empty() {
                        "BLOCKED"
                    } else {
                        "OPEN"
                    };
                    println!("Group: {} ({})", g.id, g.name);
                    println!("  Goal: {}", g.goal);
                    println!("  Completion: {:?}", g.completion);
                    println!("  Status: {}", status);
                    if !blocked.is_empty() {
                        println!("  Blocked by: {}", blocked.join(", "));
                    }
                    if !g.depends_on.is_empty() {
                        println!("  Depends on: {}", g.depends_on.join(", "));
                    }
                    let parents = db.group_parents(&id);
                    println!(
                        "  Parents: {}",
                        if parents.is_empty() {
                            "none".to_string()
                        } else {
                            parents.join(", ")
                        }
                    );
                    if !g.paths.is_empty() {
                        println!("  Paths: {}", g.paths.join(", "));
                    }
                    if let Some(ref sid) = g.scout_feature_id {
                        println!("  Scout feature: {}", sid);
                    }
                    println!("  Children ({}):", g.children.len());
                    for child in &g.children {
                        match child {
                            GroupChild::Feature(fid) => {
                                // An archived child is named by where it is filed
                                // rather than by its status. The status would be a
                                // guess: a record whose file has not been read is
                                // a stub that reports `merged`, because that and
                                // `wontfix` are indistinguishable to everything
                                // that asks — but they are not indistinguishable
                                // to a human reading this line.
                                let status = if db.feature_archived(fid) {
                                    db.features[fid]
                                        .archived_at
                                        .map(|at| format!("archived {}", month_label(at)))
                                        .unwrap_or_else(|| "archived".to_string())
                                } else {
                                    db.features
                                        .get(fid)
                                        .map_or("?".to_string(), |f| f.status.to_string())
                                };
                                println!("    feature {} [{}]", fid, status);
                            }
                            GroupChild::Group(gid) => {
                                let status = if db.group_complete(gid) {
                                    "DONE"
                                } else {
                                    "OPEN"
                                };
                                println!("    group {} [{}]", gid, status);
                            }
                        }
                    }
                    CommandOutcome::ok()
                }
                None => {
                    // Refused, like every other inspection handed an id the
                    // plan does not contain: this did not answer the question,
                    // because there was nothing to look at, and a script that
                    // reads `show-group <id>` to test existence got "yes" for
                    // every typo.
                    println!("Group {} not found", id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::Show(ShowArgs {
            ready,
            include_claimed,
            completed,
            claimed,
            unclaimed,
            blocked,
            group,
            status,
            all,
            json,
            full,
        }) => {
            if full {
                return full_report(db, agent, now, json);
            }
            let status = match status.as_deref().map(parse_show_status).transpose() {
                Ok(s) => s,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            if include_claimed && !ready {
                println!("--include-claimed widens --ready; pass both.");
                return CommandOutcome::refused();
            }
            let filter = forge_core::ShowFilter {
                ready,
                include_claimed,
                completed,
                claimed,
                unclaimed,
                blocked,
                group,
                status,
                all,
            };
            let caller = caller_of(agent);
            let trunk_name = db.effective_default_branch().to_string();
            let release_due_now = crate::release_due_groups(db, &trunk_name);
            // Archived records are stubs: the plan's path-derived tree has
            // them, `show` does not list them.
            // Done work is archived, and an archived record is a stub until
            // its file is read. A view that lists done work reads them all;
            // the default view never does.
            let wants_done = all || completed || filter.status.is_some_and(|s| s.is_done());
            if wants_done {
                if let Err(why) = db.thaw_all() {
                    println!("{why}");
                    return CommandOutcome::failed();
                }
            }
            let view = match db.show_view(Some(caller), now, &filter, wants_done) {
                Ok(v) => v,
                Err(e) => {
                    println!("{e}");
                    return CommandOutcome::refused();
                }
            };
            let archived = db
                .features
                .keys()
                .filter(|id| db.feature_archived(id))
                .count();
            let ready_ids: Vec<&str> = view
                .rows
                .iter()
                .filter(|r| r.state == forge_core::ReadyState::Ready)
                .map(|r| r.id.as_str())
                .collect();
            if json {
                let features: Vec<serde_json::Value> = view
                    .rows
                    .iter()
                    .map(|row| {
                        let f = &db.features[&row.id];
                        let mut v = serde_json::to_value(row).expect("row is JSON");
                        let o = v.as_object_mut().expect("row is an object");
                        o.insert(
                            "ready".into(),
                            (row.state == forge_core::ReadyState::Ready).into(),
                        );
                        o.insert("depends_on".into(), serde_json::json!(f.dependencies));
                        o.insert("barriers".into(), serde_json::json!(f.barriers));
                        // The raw holder, expired or not, as `show-plan --json`
                        // printed it: the cheap loop reaps on it.
                        o.insert("claimed_by".into(), serde_json::json!(f.claimed_by));
                        let cs = claim_state(f, now);
                        o.insert("claim_state".into(), claim_state_label(&cs).into());
                        o.insert("claim_reclaimable".into(), cs.is_reclaimable().into());
                        v
                    })
                    .collect();
                let out = serde_json::json!({
                    "filter": {
                        "ready": ready, "include_claimed": include_claimed,
                        "completed": completed, "claimed": claimed,
                        "unclaimed": unclaimed, "blocked": blocked,
                        "group": filter.group, "status": filter.status.map(|s| s.to_string()),
                        "all": all,
                    },
                    "caller": caller,
                    "order": forge_core::rank::ORDER_NOTE,
                    "release_due": release_due_now
                        .iter()
                        .map(|g| serde_json::json!({
                            "group": g,
                            "sha": crate::release_sha_for(db, g),
                            "command": format!(
                                "forgectl release-tag {g} {}{}",
                                crate::release_calver(now),
                                crate::release_sha_for(db, g)
                                    .map(|s| format!(" --sha {s}"))
                                    .unwrap_or_default()
                            ),
                        }))
                        .collect::<Vec<_>>(),
                    "summary": {
                        "features_shown": view.counts.total,
                        "features_ready": view.counts.ready,
                        "features_claimed_unblocked": view.counts.claimed,
                        "features_spinning": view.counts.spinning,
                        "features_blocked": view.counts.blocked,
                        "features_done": view.counts.done,
                        "features_pending_criteria": view.counts.pending_criteria,
                        "features_total": db.features.len(),
                        "features_archived": archived,
                        "groups_total": db.groups.len(),
                        "groups_complete": db.groups.keys().filter(|g| db.group_complete(g)).count(),
                    },
                    "trunk": {
                        "name": db.effective_default_branch(),
                        "dirty_paths": trunk_dirt(db).unwrap_or_default(),
                    },
                    // The head of the ready set `next` draws from.
                    "next": ready_ids.first().map(|id| serde_json::json!({
                        "id": id,
                        "risk": db.features[*id].risk,
                        "position": db.group_position(id),
                    })),
                    "ready": ready_ids,
                    "claimed_unblocked": view.rows.iter()
                        .filter(|r| r.state == forge_core::ReadyState::Claimed)
                        .map(|r| r.id.as_str()).collect::<Vec<_>>(),
                    "groups": groups_json(db),
                    "features": features,
                });
                return match serde_json::to_string_pretty(&out) {
                    Ok(j) => {
                        println!("{j}");
                        CommandOutcome::ok()
                    }
                    Err(e) => {
                        eprintln!("Error: {e}");
                        CommandOutcome::failed()
                    }
                };
            }

            let c = &view.counts;
            println!(
                "SHOW \u{2014} {} feature(s): {} ready, {} unblocked but claimed, {} blocked, {} spinning, {} done{}",
                c.total,
                c.ready,
                c.claimed,
                c.blocked,
                c.spinning,
                c.done,
                if c.pending_criteria > 0 {
                    format!(", {} merged with criteria open", c.pending_criteria)
                } else {
                    String::new()
                }
            );
            let mut active: Vec<String> = Vec::new();
            for (on, name) in [
                (ready, "ready"),
                (include_claimed, "include-claimed"),
                (completed, "completed"),
                (claimed, "claimed"),
                (unclaimed, "unclaimed"),
                (blocked, "blocked"),
                (all, "all"),
            ] {
                if on {
                    active.push(name.to_string());
                }
            }
            if let Some(g) = &filter.group {
                active.push(format!("group={g}"));
            }
            if let Some(s) = filter.status {
                active.push(format!("status={s}"));
            }
            println!(
                "  filter: {}; {} of {} features in the plan{}",
                if active.is_empty() {
                    "incomplete work".to_string()
                } else {
                    active.join(", ")
                },
                c.total,
                db.features.len(),
                if archived > 0 {
                    format!(" ({archived} archived)")
                } else {
                    String::new()
                }
            );
            if !release_due_now.is_empty() {
                println!(
                    "RELEASE DUE: {} complete group(s) without a release tag on {} (forgectl show --json lists them)",
                    release_due_now.len(),
                    trunk_name
                );
            }
            if view.rows.is_empty() {
                println!("  Nothing matches.");
                return CommandOutcome::ok();
            }
            let by_id: HashMap<&str, &forge_core::FeatureRow> =
                view.rows.iter().map(|r| (r.id.as_str(), r)).collect();
            if !ready_ids.is_empty() {
                println!();
                println!("READY, in pick order");
                for id in &ready_ids {
                    println!("  {}", show_row_line(by_id[id]));
                }
            }
            let held: Vec<&forge_core::FeatureRow> = view
                .rows
                .iter()
                .filter(|r| r.state == forge_core::ReadyState::Claimed)
                .collect();
            if !held.is_empty() {
                println!();
                println!(
                    "UNBLOCKED BUT CLAIMED ({}), held by someone else",
                    held.len()
                );
                for r in held {
                    println!("  {}", show_row_line(r));
                }
            }
            let pending: Vec<&forge_core::FeatureRow> = view
                .rows
                .iter()
                .filter(|r| r.state == forge_core::ReadyState::PendingCriteria)
                .collect();
            if !pending.is_empty() {
                println!();
                println!(
                    "MERGED, CRITERIA OPEN ({}), tick the open items to complete",
                    pending.len()
                );
                for r in pending {
                    println!("  {}", show_row_line(r));
                }
            }
            let roots = match ordered_root_groups(db) {
                Ok(r) => r,
                Err(e) => {
                    println!("Error: {}", e);
                    return CommandOutcome::failed();
                }
            };
            println!();
            println!("THE PLAN");
            let mut printed: HashSet<String> = HashSet::new();
            for gid in &roots {
                print_show_tree(db, gid, 1, &by_id, &mut printed);
            }
            // Roots leave out archived groups, and a done feature lives in
            // one. Whatever the tree did not reach is printed here, so the
            // rows listed are exactly the rows counted.
            let loose: Vec<&forge_core::FeatureRow> = view
                .rows
                .iter()
                .filter(|r| r.group.is_none() && !printed.contains(&r.id))
                .collect();
            let archived_rows: Vec<&forge_core::FeatureRow> = view
                .rows
                .iter()
                .filter(|r| r.group.is_some() && !printed.contains(&r.id))
                .collect();
            if !archived_rows.is_empty() {
                println!("  IN COMPLETED GROUPS ({})", archived_rows.len());
                for r in archived_rows {
                    println!("    {}", show_row_line(r));
                }
            }
            if !loose.is_empty() {
                println!("  UNGROUPED ({})", loose.len());
                for r in loose {
                    println!("    {}", show_row_line(r));
                }
            }
            println!();
            println!("  +=done  >=ready  =unblocked but claimed  ~=spinning  .=blocked");
            CommandOutcome::ok()
        }

        Commands::Scores(crate::ScoresArgs { json }) => {
            // Read-only: plan data in, numbers out. No select history, no
            // caller, nothing written (`workctl-dev-queue-from-forgectl-scores`).
            let scores = db.scores(now);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&scores).unwrap_or_default()
                );
                return CommandOutcome::ok();
            }
            if scores.is_empty() {
                println!("No open features.");
                return CommandOutcome::ok();
            }
            println!(
                "{:<48} {:>6} {:>6} {:>4} {:>5} {:>5}  waits_on / claim",
                "id", "rank", "weight", "risk", "deps", "value"
            );
            for s in &scores {
                let mut waits: Vec<String> = s.depends_on_open.clone();
                waits.extend(s.external_open.iter().map(|r| format!("external:{r}")));
                waits.extend(s.barriers_open.iter().map(|b| format!("barrier:{b}")));
                waits.extend(s.group_gates_open.iter().map(|g| format!("group:{g}")));
                let claim = match (&s.claimed_by, s.claim_active) {
                    (Some(by), true) => format!(" claimed by {by}"),
                    _ => String::new(),
                };
                println!(
                    "{:<48} {:>6} {:>6} {:>4} {:>5} {:>5}  {}{}{}",
                    s.id,
                    s.priority_rank,
                    s.priority_weight,
                    s.risk,
                    s.dependents_transitive_open.len(),
                    s.downstream_value,
                    if s.bumped { "bumped " } else { "" },
                    waits.join(", "),
                    claim
                );
            }
            println!("forgectl reports scores; the dev queue is `workctl queue`.");
            CommandOutcome::ok()
        }

        Commands::ShowReady => {
            deprecated("show-ready", "show --ready");
            // Normalized through `caller_of`, as on trunk before this feature:
            // the arm takes an `Option`, and a caller that supplied none must
            // read its own claim the same way `tick` and `claim` do rather than
            // seeing every live claim as somebody else's.
            let ready = db.ready_ids(Some(caller_of(agent)), now, false);
            if ready.is_empty() {
                println!("No features ready to develop.");
            } else {
                for id in &ready {
                    let f = &db.features[id];
                    println!(
                        "{} [{}] {} (risk={})",
                        id,
                        f.status,
                        one_line(&f.problem),
                        f.risk
                    );
                }
            }
            CommandOutcome::ok()
        }

        Commands::ShowPlan { json } => {
            deprecated("show-plan", "show --full");
            full_report(db, agent, now, json)
        }

        Commands::ShowWaterfall => {
            deprecated("show-waterfall", "show");
            let roots = match ordered_root_groups(db) {
                Ok(r) => r,
                Err(e) => {
                    println!("Error: {}", e);
                    return CommandOutcome::failed();
                }
            };
            for (i, gid) in roots.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                print_group_tree(db, gid, 0, now);
            }
            println!();
            println!("Legend: \u{2713}=done  \u{2192}=ready  \u{b7}=waiting");
            CommandOutcome::ok()
        }

        Commands::CheckMergeReady { id, batch: true } => super::batch::check_batch(db, &id),
        Commands::CheckMergeReady { id, .. } => {
            // An id the plan does not hold is refused rather than answered:
            // `check_merge_ready` would report it as the blocking reason
            // `feature-not-found`, which reads exactly like a real verdict
            // about a real feature, and a typo would then be indistinguishable
            // from a branch with no commits on it.
            if !db.features.contains_key(&id) {
                println!("Feature {} not found", id);
                return CommandOutcome::refused();
            }
            // `ci-run-outlives-submitter`: before answering on CI, take a
            // passing verdict flowd already recorded for the branch head.
            let adoption = forge_workflow::adopt_ledger_verdict(db, &id);
            if let Some(note) = &adoption.message {
                println!("{}", note);
            }
            let mut reasons = db.check_merge_ready(&id);
            // `merge-feature-checks-merged-tree`: the same condition
            // `merge-feature` refuses on, named as a blocker. A verdict git
            // cannot compare with trunk is not counted as covering it.
            if let Some(blocker) = forge_workflow::verdict_blocker(db, &id) {
                reasons.push(blocker);
            }
            // `ci-selection-verified-and-shown-by-forgectl`: the recorded
            // package selection is shown, and a record that omits a package
            // trunk's selector chooses is a blocker.
            if let Err(why) = forge_workflow::verify_recorded_package_selection(db, &id) {
                println!("{}: ci-package-selection-mismatch: {}", id, why);
                reasons.push("ci-package-selection-mismatch");
            }
            if let Some(feature) = db.features.get(&id) {
                println!(
                    "{}: CI {} skipped={}",
                    id,
                    forge_core::ci_counts::ci_counts_label(
                        feature.ci_tests_collected,
                        feature.ci_tests_executed
                    ),
                    feature.ci_tests_skipped
                );
            }
            // `ci-docs-only-profile`: the verdict names which CI profile the
            // recorded result came from, so a light run is never mistaken
            // for the full command.
            for line in forge_workflow::package_selection_lines(db, &id) {
                println!("{}: CI {}", id, line);
            }
            for line in forge_workflow::evidence_reuse_lines(db, &id) {
                println!("{}: CI {}", id, line);
            }
            let profile = forge_workflow::recorded_ci_profile(db, &id)
                .map(|p| format!(" (ci profile: {p})"))
                .unwrap_or_default();
            if let Some(pos) = db.queue_position(&id) {
                let entry = db.queue_entry(&id);
                let tested_tree = entry
                    .and_then(|e| e.speculative_tree.as_deref())
                    .unwrap_or("none");
                let entries = entry
                    .map(|e| e.speculative_entries.as_slice())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.join(", "))
                    .unwrap_or_else(|| "none".to_string());
                println!("{}: queue position: {}", id, pos);
                println!("{}: tested tree: {}", id, tested_tree);
                println!("{}: entries included: {}", id, entries);
            }
            if let Some(conflicts) = db.composition_conflicts.get(&id) {
                if !conflicts.is_empty() {
                    println!("{}: composition conflicts: {}", id, conflicts.join(", "));
                }
            }
            for line in forge_core::flake_audit::open_audit_lines(&db.flake_audits, now) {
                println!("{}: {}", id, line.trim_start());
            }
            if let Some(line) = super::feature::external_dependency_line(db, &id) {
                println!("{}: {}", id, line);
            }
            if reasons.is_empty() {
                println!("{}: READY to merge{}", id, profile);
            } else {
                println!("{}: NOT ready — {}{}", id, reasons.join(", "), profile);
            }
            // Exit 0 for both answers, deliberately, and this is a contract
            // rather than an oversight: the command's job is to answer, and
            // "not ready" is the answer working. `/forgectl:done` runs it as
            // step 3 of a checklist and the operator's own loop runs it before
            // deciding whether to merge; either would break if the answer they
            // ask for arrived as a failure. `merge-feature` is the command
            // that refuses, because it is the command that was asked to do
            // something. An adopted ledger verdict is the one write here,
            // and it is saved so the next command sees the same evidence.
            if adoption.adopted {
                CommandOutcome::changed()
            } else {
                CommandOutcome::ok()
            }
        }

        Commands::CheckGroupComplete { id } => {
            // As in `check-merge-ready`: an unknown group is not "incomplete",
            // it is a question with nothing to ask about. `group_complete`
            // answers `false` for one, which would print an empty open-list
            // and read as a real verdict.
            if !db.groups.contains_key(&id) {
                println!("Group {} not found", id);
                return CommandOutcome::refused();
            }
            if db.group_complete(&id) {
                println!("{}: COMPLETE", id);
            } else {
                let incomplete: Vec<String> = db
                    .groups
                    .get(&id)
                    .map(|g| {
                        g.children
                            .iter()
                            .filter(|c| match c {
                                GroupChild::Feature(fid) => db
                                    .features
                                    .get(fid.as_str())
                                    .is_some_and(|f| !f.status.is_done()),
                                GroupChild::Group(gid) => !db.group_complete(gid),
                            })
                            .map(|c| match c {
                                GroupChild::Feature(fid) => fid.clone(),
                                GroupChild::Group(gid) => gid.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                println!("{}: INCOMPLETE — open: {}", id, incomplete.join(", "));
            }
            CommandOutcome::ok()
        }

        Commands::ArchiveStatus { month, json } => {
            // An archived record is a stub until its file is read, and only
            // the file says whether it was force-closed. Read the month asked
            // for, or the whole archive for the totals.
            let wanted_key = month.as_deref().and_then(schema::month_key);
            let to_read: Vec<String> = db
                .archive_index()
                .into_iter()
                .filter(|(key, _)| wanted_key.is_none_or(|w| w == *key))
                .flat_map(|(_, held)| held.features)
                .collect();
            for id in &to_read {
                if let Err(why) = db.thaw_feature(id) {
                    println!("{why}");
                    return CommandOutcome::failed();
                }
            }
            let index = db.archive_index();
            let active_features = db
                .features
                .keys()
                .filter(|id| !db.feature_archived(id))
                .count();
            let active_groups = db.groups.keys().filter(|id| !db.group_archived(id)).count();

            if let Some(wanted) = &month {
                let Some(key) = schema::month_key(wanted) else {
                    println!("'{}' is not a month; write it as YYYY-MM.", wanted);
                    return CommandOutcome::refused();
                };
                let empty = forge_core::ArchiveMonth::default();
                let held = index.get(&key).unwrap_or(&empty);
                let unattested = |id: &String| {
                    db.features
                        .get(id)
                        .and_then(|f| f.active_force_close())
                        .map(|c| c.kind.as_str())
                };
                if json {
                    let force_closed: serde_json::Map<String, serde_json::Value> = held
                        .features
                        .iter()
                        .filter_map(|id| unattested(id).map(|k| (id.clone(), k.into())))
                        .collect();
                    return print_json(&serde_json::json!({
                        "month": wanted,
                        "features": held.features,
                        "groups": held.groups,
                        "force_closed": force_closed,
                    }));
                }
                println!(
                    "{} — {} feature(s), {} group(s)",
                    wanted,
                    held.features.len(),
                    held.groups.len()
                );
                if !held.features.is_empty() {
                    println!("  features:");
                    for id in &held.features {
                        match unattested(id) {
                            Some(kind) => println!("    {}  UNATTESTED ({})", id, kind),
                            None => println!("    {}", id),
                        }
                    }
                }
                if !held.groups.is_empty() {
                    println!("  groups:");
                    for id in &held.groups {
                        println!("    {}", id);
                    }
                }
                return CommandOutcome::ok();
            }

            let features: usize = index.values().map(|m| m.features.len()).sum();
            let groups: usize = index.values().map(|m| m.groups.len()).sum();
            let outcomes = outcome_counts(db, index.values().flat_map(|m| m.features.iter()));

            if json {
                // Newest first here too, so the reading and the machine views
                // do not disagree about what "the last month" is.
                let months: Vec<serde_json::Value> = index
                    .iter()
                    .rev()
                    .map(|(key, held)| {
                        serde_json::json!({
                            "month": schema::month_label(*key),
                            "features": held.features.len(),
                            "groups": held.groups.len(),
                        })
                    })
                    .collect();
                return print_json(&serde_json::json!({
                    "months": months,
                    "totals": {
                        "features": features,
                        "groups": groups,
                        "months": index.len(),
                    },
                    "outcomes": {
                        "merged": outcomes.merged,
                        "wontfix": outcomes.wontfix,
                        "force_merged": outcomes.force_merged,
                        "force_wontfix": outcomes.force_wontfix,
                    },
                    "active": {
                        "features": active_features,
                        "groups": active_groups,
                    },
                }));
            }

            if index.is_empty() {
                println!("Nothing is archived yet.");
            } else {
                for (key, held) in index.iter().rev() {
                    println!(
                        "  {}   {:>4} features   {:>3} groups",
                        schema::month_label(*key),
                        held.features.len(),
                        held.groups.len()
                    );
                }
                println!(
                    "  total     {:>4} features   {:>3} groups   across {} month(s)",
                    features,
                    groups,
                    index.len()
                );
                println!(
                    "  merged          {:>4}   merge-feature or adopt-merged",
                    outcomes.merged
                );
                println!("  wontfix         {:>4}", outcomes.wontfix);
                println!(
                    "  force-closed    {:>4}   UNATTESTED: {} force-merged, {} force-wontfix; never counted as merged",
                    outcomes.force_merged + outcomes.force_wontfix,
                    outcomes.force_merged,
                    outcomes.force_wontfix
                );
                println!("  forgectl archive-status --month <YYYY-MM> lists one month by id.");
            }
            println!();
            println!(
                "Active: {} feature(s), {} group(s) — this is what every invocation \
                 actually reads.",
                active_features, active_groups
            );
            CommandOutcome::ok()
        }
        _ => unreachable!("plan command dispatcher called for another domain"),
    }
}
