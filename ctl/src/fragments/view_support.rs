/// Render JSON on stdout and report serialization failures.
fn print_json(value: &serde_json::Value) -> CommandOutcome {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{}", text);
            CommandOutcome::ok()
        }
        Err(e) => {
            eprintln!("Failed to render JSON: {}", e);
            CommandOutcome::failed()
        }
    }
}

/// Root groups in dependency order — the spine both `show-waterfall` and
/// `show-plan` render. Roots are groups no other group lists as a child;
/// ordering is a topological walk over `depends_on`. Returns the cycle as an
/// error rather than looping, since a cycle is a real plan defect and audits
/// are what should report it.
pub fn ordered_root_groups(db: &Database) -> Result<Vec<String>, String> {
    // Archived groups are not part of the plan tree, and they are taken out of
    // *both* halves of this. Out of the roots for the obvious reason: the plan
    // views are about open work. Out of the containment set for a less obvious
    // one — a group is archived only once everything beneath it is done, but
    // an empty subgroup is vacuously done, so an archived group can still be
    // the only thing naming a live group as a child. Leaving it in the set
    // would make that live group contained by something nobody renders, and it
    // would disappear from the plan entirely.
    let contained: HashSet<String> = db
        .groups
        .iter()
        .filter(|(id, _)| !db.group_archived(id))
        .flat_map(|(_, g)| {
            g.children.iter().filter_map(|c| match c {
                GroupChild::Group(gid) => Some(gid.clone()),
                GroupChild::Feature(_) => None,
            })
        })
        .collect();
    let roots: Vec<String> = db
        .groups
        .keys()
        .filter(|id| !contained.contains(*id) && !db.group_archived(id))
        .cloned()
        .collect();

    fn visit(
        group_id: &str,
        groups: &HashMap<String, Group>,
        visited: &mut HashSet<String>,
        in_stack: &mut HashSet<String>,
        sorted: &mut Vec<String>,
    ) -> Result<(), String> {
        // in_stack is checked *before* visited, deliberately. The other order
        // — which show-waterfall shipped with — lets the visited check
        // short-circuit a revisit before in_stack can flag it, making the
        // cycle branch unreachable: it terminated, but silently emitted an
        // order that ignored the cycle instead of reporting it.
        if in_stack.contains(group_id) {
            return Err(format!("cycle detected involving group {}", group_id));
        }
        if !visited.insert(group_id.to_string()) {
            return Ok(());
        }
        in_stack.insert(group_id.to_string());
        if let Some(group) = groups.get(group_id) {
            for dep in &group.depends_on {
                visit(dep, groups, visited, in_stack, sorted)?;
            }
        }
        in_stack.remove(group_id);
        sorted.push(group_id.to_string());
        Ok(())
    }

    let mut sorted = Vec::new();
    let mut visited = HashSet::new();
    let mut in_stack = HashSet::new();
    let mut ordered_roots: Vec<String> = roots.clone();
    ordered_roots.sort();
    for gid in &ordered_roots {
        visit(gid, &db.groups, &mut visited, &mut in_stack, &mut sorted)?;
    }
    // And out of the walk's output as well, not just its starting points. A
    // live group is allowed to `depends_on` a finished phase — that is the
    // normal shape of a plan — and the walk visits a dependency before the
    // group that names it, so filtering the roots alone puts every archived
    // group a live one depends on straight back into the list. `show-plan`
    // then renders it from its stub, with the id for a name and nothing for a
    // goal, which is a placeholder printed to a human where a real phase used
    // to be. The cycle check above still sees the whole graph, archived edges
    // included, which is the reason this happens here and not inside `visit`.
    sorted.retain(|id| !db.group_archived(id));
    Ok(sorted)
}

/// Render one group and its children, recursively. Shared by both plan views.
fn print_group_tree(db: &Database, group_id: &str, depth: usize, now: u64) {
    let indent = "  ".repeat(depth);
    let Some(group) = db.groups.get(group_id) else {
        return;
    };
    let blocked = db.group_blocked(group_id);
    let status = if db.group_complete(group_id) {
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
    if !group.paths.is_empty() {
        println!("{}  paths: {}", indent, group.paths.join(", "));
    }
    for child in &group.children {
        match child {
            GroupChild::Feature(fid) => {
                let Some(f) = db.features.get(fid) else {
                    println!("{}  ? {} [missing]", indent, fid);
                    continue;
                };
                // An archived child is named and nothing more. Its record is a
                // stub until somebody reads its file, so risk and problem
                // would print as `0` and blank — and this line is the reason
                // `? <id> [missing]` above stopped firing for merged children,
                // which is what it used to do when they left the map.
                if db.feature_archived(fid) {
                    println!(
                        "{}  \u{2713} {} [archived {}]",
                        indent,
                        fid,
                        f.archived_at.map(month_label).unwrap_or_default()
                    );
                    continue;
                }
                println!(
                    "{}  {}",
                    indent,
                    plan_feature_line(db, fid, f, blocked.is_empty(), now)
                );
            }
            GroupChild::Group(gid) => {
                if db.group_archived(gid) {
                    let at = db.groups.get(gid).and_then(|g| g.archived_at);
                    println!(
                        "{}  {} [ARCHIVED {}]",
                        indent,
                        gid,
                        at.map(month_label).unwrap_or_default()
                    );
                    continue;
                }
                print_group_tree(db, gid, depth + 1, now)
            }
        }
    }
}

/// One feature's row in a plan view: readiness marker, status, risk, problem,
/// what it is still waiting on, and who holds it.
///
/// Lifted out of [`print_group_tree`] so that the ungrouped listing below
/// cannot drift from the grouped tree above it. It drifted once already, and
/// in exactly the direction that hurt: the claim was rendered only inside the
/// group walk, so a feature in no group — which is where every newly added
/// feature starts, and where all three of the features worked in parallel on
/// 2026-08-24 sat — showed its holder nowhere but `show-feature`.
///
/// `group_open` is whether the containing group is itself unblocked; a feature
/// with every dependency closed is still waiting if the group around it is
/// not. Ungrouped features pass `true`, having no group to be blocked by.
pub fn plan_feature_line(
    db: &Database,
    fid: &str,
    f: &Feature,
    group_open: bool,
    now: u64,
) -> String {
    let unblocked = db.unblocked(fid);
    let marker = if f.status.is_done() {
        "\u{2713}"
    } else if unblocked && group_open {
        "\u{2192}"
    } else {
        "\u{b7}"
    };
    let mut suffix = String::new();
    if !f.dependencies.is_empty() {
        let unmet: Vec<&str> = f
            .dependencies
            .iter()
            .filter(|d| !db.features.get(*d).is_some_and(|x| x.status.is_done()))
            .map(|d| d.as_str())
            .collect();
        if !unmet.is_empty() {
            suffix = format!("  needs: {}", unmet.join(", "));
        }
    }
    if let Some(line) = claim_line(&claim_state(f, now)) {
        suffix.push_str(&format!("  {}", line));
    }
    format!(
        "{} {} [{}] risk={} \u{2014} {}{}",
        marker,
        fid,
        f.status,
        f.risk,
        truncate_problem(&f.problem, 72),
        suffix
    )
}

/// What the ledger says about the feature a worktree is checked out for, as
/// the tail of its `worktree-status` row.
///
/// A worktree is the most expensive evidence there is that somebody means to
/// work a feature, and until now this listing reported git's opinion of it —
/// clean, dirty, detached — while saying nothing about the ledger's. The two
/// disagreeing is the exact failure this feature exists for: on 2026-08-24
/// three worktrees stood on three feature branches that the plan showed as
/// unclaimed, so a second session or a `workctl` loop would have handed the
/// same work out again. `unclaimed` is spelled out rather than left blank
/// because a blank column reads as "nothing to report" — which is the
/// opposite of what it means here.
///
/// `feature_id` is whatever the caller resolved from the branch name, `"?"`
/// included: a worktree on a branch no feature names has no claim state to
/// report, and saying so beats printing a state for a feature that is not
/// there.
///
/// A finished feature's worktree is reported as finished rather than as
/// unclaimed, and that is not a nicety. `claim` refuses merged and wontfix
/// work outright — `<id> is <status> — finished work cannot be claimed.`,
/// exit 6 — so the UNCLAIMED line would be handing the operator a command
/// this same binary rejects, and not on a rare row: a worktree outlives the
/// merge that finished its feature, which is the whole reason
/// `cleanup-worktrees` exists at all. Counting those rows as unclaimed also
/// costs the string its meaning, since "a worktree exists but nobody claimed
/// it" is the state criterion 5 exists to make visible.
pub fn worktree_claim_note(db: &Database, feature_id: &str, now: u64) -> String {
    let Some(f) = db.features.get(feature_id) else {
        return "claim=? (no feature has this branch)".to_string();
    };
    if f.status.is_done() {
        return format!(
            "{} \u{2014} finished; leftover worktree, forgectl cleanup-worktrees",
            f.status
        );
    }
    if f.status == forge_core::FeatureStatus::MergedPendingCriteria
        && !matches!(claim_state(f, now), forge_core::ClaimState::Held { .. })
    {
        return format!("{} \u{2014} merged; tick its open checklist items", f.status);
    }
    match claim_line(&claim_state(f, now)) {
        Some(line) => line,
        None => format!(
            "UNCLAIMED \u{2014} nobody holds it; forgectl claim {}",
            feature_id
        ),
    }
}

/// Every live feature no group contains, in id order.
///
/// Containment is read off the groups rather than off the feature, because
/// that is where the plan records it: a feature holds no pointer to its
/// group. Archived work is kept out by the
/// `feature_archived` filter below and by nothing else — an archived group is
/// no help, because it loads as a stub with an empty `children`
/// (`Group::archived_stub`) and so contains nothing as far as this scan can
/// see. Without that filter every archived feature would be listed here as
/// loose work.
pub fn ungrouped_features(db: &Database) -> Vec<&str> {
    let contained: HashSet<&str> = db
        .groups
        .values()
        .flat_map(|g| {
            g.children.iter().filter_map(|c| match c {
                GroupChild::Feature(fid) => Some(fid.as_str()),
                GroupChild::Group(_) => None,
            })
        })
        .collect();
    let mut loose: Vec<&str> = db
        .features
        .keys()
        .map(|id| id.as_str())
        .filter(|id| !contained.contains(id) && !db.feature_archived(id))
        .collect();
    loose.sort_unstable();
    loose
}

/// Prose flattened onto a single row: every control character becomes a space.
///
/// The same treatment `plan::printable` gives a commit subject, and for the
/// same reason. Listings print one entity per row and hang columns off the end
/// of the text — `show-ready`'s `(risk=N)`, `list-features`' `deps=[…]`, the
/// tree's markers — while a problem statement pasted out of an editor arrives
/// carrying the newlines it was wrapped in. Left alone, one such statement
/// splits its row in two and those columns land against a line that names no
/// feature. `show-feature` prints the stored text untouched and stays the way
/// to read a statement as it was written.
pub fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// First N characters of a problem statement, on one line, for listings where
/// the full text would drown the structure.
pub fn truncate_problem(s: &str, max: usize) -> String {
    let flat = one_line(s);
    if flat.chars().count() <= max {
        return flat;
    }
    let kept: String = flat.chars().take(max).collect();
    format!("{}\u{2026}", kept)
}

