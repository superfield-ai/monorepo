//! Milestone barrier commands: `add-barrier`, `show-barrier`, `list-barriers`,
//! `set-feature-barrier`, `remove-feature-barrier`.
//!
//! A barrier is a frozen set of feature ids plus an all-complete condition
//! (`forge_core::barrier`). `add-barrier --from-group` *copies* the group's
//! descendant feature ids at that moment; nothing here, and nothing in the
//! core, reads the group again on the barrier's behalf. The mutating verbs
//! are `replan`-gated, like `add-dependency`, because they re-wire what may
//! run when.

use std::collections::BTreeSet;

use forge_core::Barrier;

use crate::{CommandOutcome, Commands, Database};

pub(super) fn supports(command: &Commands) -> bool {
    matches!(
        command,
        Commands::AddBarrier { .. }
            | Commands::ShowBarrier { .. }
            | Commands::ListBarriers
            | Commands::SetFeatureBarrier { .. }
            | Commands::RemoveFeatureBarrier { .. }
    )
}

pub(super) fn execute(
    db: &mut Database,
    command: Commands,
    _agent: Option<&str>,
    _now: u64,
) -> CommandOutcome {
    match command {
        Commands::AddBarrier {
            id,
            name,
            from_group,
            prerequisite,
        } => {
            // A barrier id is a file name, for the same reason a feature id is.
            if let Err(why) = forge_core::plan::schema::validate_entity_id("barrier", &id) {
                println!("{}", why);
                return CommandOutcome::refused();
            }
            if from_group.is_none() && prerequisite.is_empty() {
                println!(
                    "add-barrier {} needs --from-group <group> or at least one \
                     --prerequisite <feature>; a barrier over nothing is complete \
                     before anything happens, so say what it waits on",
                    id
                );
                return CommandOutcome::refused();
            }
            let mut prerequisites: BTreeSet<String> = prerequisite.into_iter().collect();
            if let Some(group_id) = from_group.as_deref() {
                if !db.groups.contains_key(group_id) {
                    println!("Group {} not found", group_id);
                    return CommandOutcome::refused();
                }
                // Read once, here, and never again: the set below is what the
                // barrier holds from now on, whatever happens to the group.
                prerequisites.extend(forge_core::barrier::descendant_feature_ids(
                    &db.groups, group_id,
                ));
                if prerequisites.is_empty() {
                    println!(
                        "Group {} holds no features, so a barrier snapshotted from it \
                         would wait on nothing; add features to the group first or \
                         name them with --prerequisite",
                        group_id
                    );
                    return CommandOutcome::refused();
                }
            }
            match db.add_barrier(Barrier::new(&id, &name, prerequisites)) {
                Ok(msg) => {
                    println!("{}", msg);
                    if let Some(group_id) = from_group {
                        println!(
                            "  Snapshotted from group {}; later edits to that group do not \
                             change this barrier",
                            group_id
                        );
                    }
                    CommandOutcome::changed()
                }
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::ShowBarrier { id } => {
            match db.barriers.get(&id) {
                Some(b) => {
                    let complete = b.is_complete(&db.features);
                    println!("Barrier: {} ({})", b.id, b.name);
                    println!("  Condition: {}", b.condition.as_str());
                    println!("  Status: {}", if complete { "COMPLETE" } else { "OPEN" });
                    println!("  Prerequisites ({}):", b.prerequisites.len());
                    for fid in &b.prerequisites {
                        match db.features.get(fid) {
                            Some(f) if f.status.is_done() => println!("    - {} [done]", fid),
                            Some(f) => println!("    - {} [open: {}]", fid, f.status),
                            None => println!(
                            "    - {} [MISSING: not in the plan, so the barrier cannot complete]",
                            fid
                        ),
                        }
                    }
                    let mut dependents: Vec<&String> = db
                        .features
                        .iter()
                        .filter(|(_, f)| f.barriers.iter().any(|x| x == &id))
                        .map(|(fid, _)| fid)
                        .collect();
                    dependents.sort();
                    if dependents.is_empty() {
                        println!("  Waited on by: nobody yet (set-feature-barrier <feature> --barrier {})", id);
                    } else {
                        println!(
                            "  Waited on by: {}",
                            dependents
                                .iter()
                                .map(|s| s.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                    CommandOutcome::ok()
                }
                None => {
                    println!("Barrier {} not found", id);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::ListBarriers => {
            let mut ids: Vec<&String> = db.barriers.keys().collect();
            ids.sort();
            if ids.is_empty() {
                println!(
                    "No barriers. Create one with add-barrier <id> --name <n> --from-group <group>"
                );
            }
            for id in ids {
                let b = &db.barriers[id];
                let open = b.open_prerequisites(&db.features);
                let status = if open.is_empty() { "COMPLETE" } else { "OPEN" };
                let dependents = db
                    .features
                    .values()
                    .filter(|f| f.barriers.iter().any(|x| x == id))
                    .count();
                println!(
                    "  {} [{}] {} — {}/{} prerequisites done, {} dependent(s)",
                    id,
                    status,
                    b.name,
                    b.prerequisites.len() - open.len(),
                    b.prerequisites.len(),
                    dependents
                );
            }
            CommandOutcome::ok()
        }

        Commands::SetFeatureBarrier { feature, barrier } => {
            match db.set_feature_barrier(&feature, &barrier) {
                Ok(msg) => {
                    println!("{}", msg);
                    CommandOutcome::changed()
                }
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::refused()
                }
            }
        }

        Commands::RemoveFeatureBarrier { feature, barrier } => {
            match db.remove_feature_barrier(&feature, &barrier) {
                Ok(true) => {
                    println!("{} no longer waits on barrier {}", feature, barrier);
                    CommandOutcome::changed()
                }
                Ok(false) => {
                    println!("{} does not wait on barrier {}", feature, barrier);
                    CommandOutcome::ok()
                }
                Err(e) => {
                    println!("Error: {}", e);
                    CommandOutcome::refused()
                }
            }
        }

        _ => unreachable!("barrier command dispatcher called for another domain"),
    }
}
