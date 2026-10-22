// Release cadence (`release-tag-cadence`): one `<group>/v<version>` tag per
// completed plan group, cut right after the merge that completes it. ctl had
// `forgectl release-tag` for a week and never cut a tag, because nothing in
// the loop said when; these helpers are what `merge-feature` and `show-plan`
// use to say so. They name the command and never run it — cutting a tag is
// the operator's or the loop's explicit act (AGENTS.md, "Cutting a release
// tag").
//
// Included from `lib.rs` with `include!`, like the other fragments.

/// Every `<group>/v<version>` tag reachable from `trunk`, as git lists them.
/// A repository git cannot answer for (no checkout, no such branch) has no
/// tags: the reminder then names every complete group, which is the honest
/// reading of "nothing is tagged here".
pub fn release_tags_on(trunk: &str) -> Vec<String> {
    let out = forge_git::run("git", &["tag", "--merged", trunk, "--list", "*/v*"]);
    if !out.exit_ok {
        return Vec::new();
    }
    out.stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `tags` carries a release tag of `group`.
pub fn group_has_release_tag(tags: &[String], group: &str) -> bool {
    let prefix = format!("{group}/v");
    tags.iter().any(|t| t.starts_with(&prefix))
}

/// The features beneath `group_id`, through nested groups, each once.
pub fn release_leaf_features(db: &Database, group_id: &str) -> Vec<String> {
    fn walk(db: &Database, gid: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        if !seen.insert(gid.to_string()) {
            return;
        }
        let Some(group) = db.groups.get(gid) else {
            return;
        };
        for child in &group.children {
            match child {
                GroupChild::Feature(fid) => {
                    if db.features.contains_key(fid) && !out.contains(fid) {
                        out.push(fid.clone());
                    }
                }
                GroupChild::Group(sub) => walk(db, sub, seen, out),
            }
        }
    }
    let mut out = Vec::new();
    walk(db, group_id, &mut HashSet::new(), &mut out);
    out
}

/// Groups that are complete by their own rule and have at least one merged
/// feature beneath them, sorted by id. An empty group is vacuously complete
/// and a group closed only by `wontfix` shipped nothing: neither is a release.
pub fn release_complete_groups(db: &Database) -> Vec<String> {
    let mut out: Vec<String> = db
        .groups
        .keys()
        .filter(|gid| {
            db.group_complete(gid)
                && release_leaf_features(db, gid)
                    .iter()
                    .any(|fid| db.features[fid].status == FeatureStatus::Merged)
        })
        .cloned()
        .collect();
    out.sort();
    out
}

/// The complete groups with no `<group>/v*` tag among `tags`.
pub fn release_untagged_groups(db: &Database, tags: &[String]) -> Vec<String> {
    release_complete_groups(db)
        .into_iter()
        .filter(|g| !group_has_release_tag(tags, g))
        .collect()
}

/// The groups `feature_id` sits in: its direct parents and every group above
/// them, sorted by id.
pub fn release_groups_containing(db: &Database, feature_id: &str) -> Vec<String> {
    let child = GroupChild::Feature(feature_id.to_string());
    let mut pending: Vec<String> = db
        .groups
        .values()
        .filter(|g| g.children.contains(&child))
        .map(|g| g.id.clone())
        .collect();
    let mut out: Vec<String> = Vec::new();
    while let Some(gid) = pending.pop() {
        if out.contains(&gid) {
            continue;
        }
        pending.extend(db.group_parents(&gid));
        out.push(gid);
    }
    out.sort();
    out
}

/// The commit a release tag of `group` points at: the branch head of the
/// feature merged last — the exact commit its CI run was recorded for, on
/// trunk through its merge — or that feature's merge commit when no branch
/// head was recorded.
pub fn release_sha_for(db: &Database, group: &str) -> Option<String> {
    release_leaf_features(db, group)
        .into_iter()
        .filter_map(|fid| db.features.get(&fid))
        .filter(|f| f.status == FeatureStatus::Merged)
        .filter_map(|f| {
            let sha = f.branch_sha.clone().or_else(|| f.merge_commit.clone())?;
            // Latest landing wins: the merge commit's time when recorded,
            // else the branch head's, else the plan's archive date.
            let when = f
                .merge_commit
                .as_deref()
                .or(f.branch_sha.as_deref())
                .and_then(commit_time)
                .or(f.archived_at)
                .unwrap_or(0);
            Some((when, f.id.clone(), sha))
        })
        .max()
        .map(|(_, _, sha)| sha)
}

/// The committer time of `sha` in this checkout, when git knows it.
fn commit_time(sha: &str) -> Option<u64> {
    let out = forge_git::run("git", &["log", "-1", "--format=%ct", sha]);
    if !out.exit_ok {
        return None;
    }
    out.stdout.trim().parse().ok()
}

/// `YYYY.MM.DD` for a unix time: the version a tag cut today carries
/// (AGENTS.md: a second tag of the same group on one day appends `.1`).
pub fn release_calver(unix_secs: u64) -> String {
    // Howard Hinnant's civil-from-days, days since 1970-01-01.
    let days = (unix_secs / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}.{m:02}.{d:02}")
}

/// The reminder for `groups`, each complete and untagged: what is missing
/// and the exact command that cuts it. One pair of lines per group, no
/// command run.
pub fn release_reminder_lines(
    db: &Database,
    trunk: &str,
    groups: &[String],
    now: u64,
) -> Vec<String> {
    let version = release_calver(now);
    let mut lines = Vec::new();
    for group in groups {
        lines.push(format!(
            "group {group} is complete and has no {group}/v* tag on {trunk}; cut it with:"
        ));
        let sha = release_sha_for(db, group)
            .map(|s| format!(" --sha {s}"))
            .unwrap_or_default();
        lines.push(format!(
            "  forgectl release-tag {group} {version}{sha}"
        ));
    }
    lines
}

/// The complete, untagged groups of this plan with their records read: an
/// archived group is loaded as a stub with no children until it is thawed,
/// and a stub cannot say what it contains or which commit finished it. Thaws
/// every archived group (one small file each) and the features of the groups
/// found due, so the reminder can name the commit. Nothing is saved: thawing
/// changes what is in memory, not what is on disk.
pub fn release_due_groups(db: &mut Database, trunk: &str) -> Vec<String> {
    db.thaw_groups();
    let tags = release_tags_on(trunk);
    // Thaw the features of every untagged candidate *before* deciding: an
    // archived feature stub reads as merged whatever its file says, and a
    // group closed by `wontfix` alone must not be asked for a tag
    // (`release-due-ignores-wontfix-stubs`).
    for group in release_untagged_groups(db, &tags) {
        for fid in release_leaf_features(db, &group) {
            if let Err(why) = db.thaw_feature(&fid) {
                eprintln!("{why}");
            }
        }
    }
    release_untagged_groups(db, &tags)
}

/// What `merge-feature` prints after landing `feature_id`: a reminder for
/// each group the merge just completed and nobody has tagged on `trunk`.
pub fn release_reminders_after_merge(
    db: &mut Database,
    feature_id: &str,
    trunk: &str,
) -> Vec<String> {
    let untagged = release_due_groups(db, trunk);
    let mine: Vec<String> = release_groups_containing(db, feature_id)
        .into_iter()
        .filter(|g| untagged.contains(g))
        .collect();
    release_reminder_lines(db, trunk, &mine, forge_core::pairing::unix_now())
        .into_iter()
        .map(|l| format!("release: {}", l.trim_start()))
        .collect()
}
