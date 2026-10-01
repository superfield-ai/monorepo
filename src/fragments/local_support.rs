
/// Decide and run the forced command: `forge_core::access::decide` answers
/// what to do, and a `Run` decision is executed with `forge_git`'s
/// stdio-inherited spawn — the only function in this codebase built for
/// relaying a live git wire-protocol pipe rather than capturing output. See
/// `forge_core::access`'s module docs for why the decision and the exec are
/// split across two crates.
/// The `forgectl plan-merge-driver` handler: pure argument-shuffling into
/// `forge_core::plan::merge_driver`, which does the actual merge and prints
/// its own diagnostic. Kept this thin on purpose — the argument contract
/// (`%O %A %B %L %P`, in that order) is git's, not ours, and the one thing
/// this layer owns is turning it into `merge_driver::DriverArgs`.
fn run_plan_merge_driver(
    ancestor: &Path,
    current: &Path,
    other: &Path,
    marker_size: &str,
    path: &str,
) -> i32 {
    let args = forge_core::plan::merge_driver::DriverArgs::parse(
        &ancestor.to_string_lossy(),
        &current.to_string_lossy(),
        &other.to_string_lossy(),
        marker_size,
        path,
    );
    forge_core::plan::merge_driver::run_driver(&args)
}

fn run_git_serve(node: &str, repo: &Path) -> i32 {
    let original = std::env::var("SSH_ORIGINAL_COMMAND").ok();
    match forge_core::access::decide(node, repo, original.as_deref()) {
        forge_core::access::ServeDecision::Refuse(why) => {
            eprintln!("forgectl: {why}");
            1
        }
        forge_core::access::ServeDecision::Run { verb, repo, env } => {
            match forge_git::run_inherited_env(
                "git",
                &[verb, repo.to_str().unwrap_or_default()],
                None,
                &env,
            ) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("forgectl: {e}");
                    1
                }
            }
        }
    }
}

/// Uncommitted paths in the trunk working tree, or `None` when there is
/// nothing to complain about.
///
/// Deliberately narrow. It fires only in the main checkout with HEAD on the
/// configured trunk, because that is the actual hazard: work stranded where no
/// branch will ever carry it. A dirty *feature* worktree is just work in
/// progress, and a guard that fired there would be noise.
fn trunk_dirt(db: &Database) -> Option<Vec<String>> {
    if forge_git::git_is_worktree_clean() {
        return None;
    }
    if forge_git::git_is_linked_worktree() {
        return None;
    }
    let trunk = db.effective_default_branch();
    match forge_git::git_current_branch() {
        Some(b) if b == trunk => Some(forge_git::git_dirty_paths()),
        _ => None,
    }
}

/// Why `tree-status` has no opinion about this working tree.
///
/// These are stable tokens, not prose: callers match on them, so they must not
/// drift with wording. `trunk_dirt` collapses all of these into `None`, which
/// is why a machine caller could not previously tell "clean" from "this
/// question does not apply here".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotApplicable {
    NotARepo,
    NoDatabase,
    LinkedWorktree,
    OffTrunk,
}

impl NotApplicable {
    pub fn token(&self) -> &'static str {
        match self {
            NotApplicable::NotARepo => "not-a-repo",
            NotApplicable::NoDatabase => "no-database",
            NotApplicable::LinkedWorktree => "linked-worktree",
            NotApplicable::OffTrunk => "off-trunk",
        }
    }

    pub fn explain(&self) -> &'static str {
        match self {
            NotApplicable::NotARepo => "not inside a git repository",
            NotApplicable::NoDatabase => "no forgectl database — this repo is not forge-managed",
            NotApplicable::LinkedWorktree => {
                "inside a linked worktree — trunk lives in the main checkout"
            }
            NotApplicable::OffTrunk => "HEAD is not on the trunk branch",
        }
    }
}

/// The whole answer `tree-status` gives, independent of how it is rendered.
#[derive(Debug, Clone)]
pub struct TreeReport {
    pub trunk: String,
    pub branch: Option<String>,
    /// Dirty paths, each with the features whose touchpoints claim it.
    pub dirty: Vec<(String, Vec<String>)>,
    pub not_applicable: Option<NotApplicable>,
}

impl TreeReport {
    /// 0 clean, 1 dirty, 128 not applicable — git's convention, where 128 is
    /// "I could not answer" rather than a boolean.
    pub fn exit_code(&self) -> i32 {
        match (&self.not_applicable, self.dirty.is_empty()) {
            (Some(_), _) => 128,
            (None, true) => 0,
            (None, false) => 1,
        }
    }

    pub fn state(&self) -> &'static str {
        match (&self.not_applicable, self.dirty.is_empty()) {
            (Some(_), _) => "not-applicable",
            (None, true) => "clean",
            (None, false) => "dirty",
        }
    }
}

/// Assemble the report. Split from rendering so every output form and every
/// test sees the same answer.
fn tree_report(db: &Database) -> TreeReport {
    let trunk = db.effective_default_branch().to_string();
    let branch = forge_git::git_current_branch();
    let mut report = TreeReport {
        trunk: trunk.clone(),
        branch: branch.clone(),
        dirty: Vec::new(),
        not_applicable: None,
    };
    if !forge_git::run("git", &["rev-parse", "--is-inside-work-tree"]).exit_ok {
        report.not_applicable = Some(NotApplicable::NotARepo);
        return report;
    }
    if forge_git::git_is_linked_worktree() {
        report.not_applicable = Some(NotApplicable::LinkedWorktree);
        return report;
    }
    match &branch {
        Some(b) if *b == trunk => {}
        _ => {
            report.not_applicable = Some(NotApplicable::OffTrunk);
            return report;
        }
    }
    report.dirty = forge_git::git_dirty_paths()
        .into_iter()
        .map(|path| {
            let claims = features_claiming(db, &path);
            (path, claims)
        })
        .collect();
    report
}

/// Render a report in whichever form was asked for, and hand back the answer.
///
/// This used to be `-> !` and end in `std::process::exit`, which is the one
/// thing a command arm must not do: inside `forgectl shell` it took the session
/// down with it, so a `tree-status` typed mid-session ended the shell, skipped
/// every line after it, and reported its own verdict as the session's — over
/// the top of an earlier save that had failed and was the only thing the
/// shell's exit code is supposed to answer for.
fn print_tree_report(report: &TreeReport, porcelain: bool, json: bool) -> CommandOutcome {
    if json {
        let out = serde_json::json!({
            "applicable": report.not_applicable.is_none(),
            "reason": report.not_applicable.as_ref().map(|r| r.token()),
            "branch": report.branch,
            "trunk": report.trunk,
            "state": report.state(),
            "paths": report.dirty.iter().map(|(p, t)| serde_json::json!({
                "path": p,
                "touchpoints": t,
            })).collect::<Vec<_>>(),
        });
        match serde_json::to_string(&out) {
            Ok(j) => println!("{}", j),
            Err(e) => eprintln!("Error: {}", e),
        }
    } else if porcelain {
        println!(
            "applicable {}",
            if report.not_applicable.is_none() {
                1
            } else {
                0
            }
        );
        if let Some(reason) = &report.not_applicable {
            println!("reason {}", reason.token());
        }
        if let Some(branch) = &report.branch {
            println!("branch {}", branch);
        }
        println!("trunk {}", report.trunk);
        println!("state {}", report.state());
        for (path, claims) in &report.dirty {
            if claims.is_empty() {
                println!("path {}", path);
            } else {
                println!("path {} {}", path, claims.join(" "));
            }
        }
    } else if let Some(reason) = &report.not_applicable {
        println!("not applicable: {}", reason.explain());
    } else if report.dirty.is_empty() {
        println!("trunk {}, on trunk, clean", report.trunk);
    } else {
        println!(
            "trunk {}, on trunk, {} uncommitted path(s)",
            report.trunk,
            report.dirty.len()
        );
        for (path, claims) in &report.dirty {
            match claims.as_slice() {
                [] => println!("  {}", path),
                ids => println!("  {}  (touchpoint of: {})", path, ids.join(", ")),
            }
        }
        println!("Capture them with: forgectl capture <id> [-- <paths>]");
    }
    CommandOutcome::with_code(report.exit_code())
}

/// Features whose declared touchpoints cover `path`.
///
/// The body lives in `forge_core::dag` so that `select_batch`, which has to
/// ask the same path-vs-touchpoint question about two features rather than
/// about a dirty file, gets the answer from the same rule this command
/// renders — see `forge_core::touchpoint_covers`.
fn features_claiming(db: &Database, path: &str) -> Vec<String> {
    forge_core::features_claiming(&db.features, path)
}

/// Whether `auto-loop` should stop after a tick that came back with `tick`.
///
/// A refusal means the tick did nothing, and the reason it gave — a dirty
/// trunk, almost always — is one the next tick meets unchanged. For a bounded
/// run that is the end of the story: it was asked for `max` ticks and there is
/// nothing left for them to do, so it stops and reports the refusal.
///
/// `--max 0` is a different question. That is the daemon shape, and it is
/// verbatim what `forge-supervisor` spawns by default: it was asked to keep
/// going until something stops it, and a trunk somebody cleans a minute from
/// now is precisely what the next tick should pick up. Breaking there turned a
/// loop that used to wait out a dirty trunk into one that exits 6 immediately
/// and takes its supervisor's whole restart budget down with it.
///
/// A tick that *failed* never stops the loop: one feature's gate erroring says
/// nothing about the next tick, and the folded outcome still carries it.
pub fn auto_loop_stops_here(max: u32, tick: CommandOutcome) -> bool {
    max > 0 && tick.exit_code() == EXIT_REFUSED
}

/// Refuse to hand out new work on a dirty trunk, unless told not to care.
/// Returns true when the caller should stop.
fn refuse_on_dirty_trunk(db: &Database, allow_dirty: bool, what: &str) -> bool {
    if allow_dirty {
        return false;
    }
    let dirt = match trunk_dirt(db) {
        Some(d) if !d.is_empty() => d,
        _ => return false,
    };
    let trunk = db.effective_default_branch();
    // stderr, like every other refusal that carries a non-zero status. The
    // caller that reads this is `workctl`, which builds its report of a failed
    // forge subprocess out of stderr — with the refusal on stdout it had
    // nothing there but the version banner, and duly reported
    // "forge ensure-worktree failed: forgectl 0.1.0 (…) · by superfield.co".
    eprintln!(
        "Refusing to {}: {} has {} uncommitted path(s).",
        what,
        trunk,
        dirt.len()
    );
    eprintln!(
        "  Starting work on a dirty base strands those edits where no branch will carry them."
    );
    eprintln!("  Capture them first:  forgectl capture <id>");
    eprintln!("  Or override:         forgectl {} --allow-dirty", what);
    true
}

/// A span of seconds as the coarsest unit that still says something useful.
///
/// Claim ages are read to answer one question — is this worth waiting for, or
/// is it dead — and a raw epoch (which is what the feature view used to print)
/// answers it only for a reader willing to do arithmetic.
pub fn human_duration(secs: u64) -> String {
    match secs {
        0..=89 => format!("{}s", secs),
        90..=5399 => format!("{}m", secs / 60),
        5400..=172_799 => format!("{:.1}h", secs as f64 / 3600.0),
        _ => format!("{:.1}d", secs as f64 / 86_400.0),
    }
}

/// One line describing what a claim currently means, or `None` when there is
/// nothing to say about it.
///
/// Shared by every surface that reports a claim so they cannot drift into
/// disagreeing about the same feature — the drift that let `show-plan` call a
/// two-day-dead claim "claimed by worker-race" while `select-next` was
/// already handing that very feature to whoever asked next.
pub fn claim_line(state: &ClaimState) -> Option<String> {
    match state {
        ClaimState::Unclaimed => None,
        ClaimState::Held { by, secs_held } => Some(format!(
            "claimed by {} ({} ago)",
            by,
            human_duration(*secs_held)
        )),
        ClaimState::Expired { by, secs_ago } => Some(format!(
            "claim expired ({}, lease ran out {} ago) \u{2014} free to take",
            by,
            human_duration(*secs_ago)
        )),
        ClaimState::Released { by } => Some(format!("claim released ({}, done)", by)),
    }
}

/// The claim state as a stable machine-readable token for JSON consumers.
/// Separate from [`claim_line`] on purpose: the prose there is free to be
/// reworded, these tokens are not.
pub fn claim_state_label(state: &ClaimState) -> &'static str {
    match state {
        ClaimState::Unclaimed => "unclaimed",
        ClaimState::Held { .. } => "held",
        ClaimState::Expired { .. } => "expired",
        ClaimState::Released { .. } => "released",
    }
}

/// `YYYY-MM` for a completion timestamp.
///
/// The mapping itself lives beside the one the archive's directory names use,
/// so that what `archive-status --month` accepts and what the load recognises
/// as a month cannot drift apart; see [`forge_core::plan::schema::month_label`].
fn month_label(at: u64) -> String {
    schema::month_label(schema::utc_year_month(at))
}

/// What `forgectl ci grep` prints, a line at a time.
///
/// Pure, and separate from the arm that prints it, so the format criterion 5
/// names — run id, date, matching line — is covered by a test rather than by
/// reading the code. Unreadable partitions are listed after the hits and never
/// instead of them: one bad `.gz` must not turn "here are three matches" into
/// silence, which is the whole point of `grep` handing back both lists.
pub fn grep_lines(root: &Path, pattern: &str, report: &forge_ci::log::GrepReport) -> Vec<String> {
    let mut out = Vec::new();
    // Date, run and line on one line each, so the output of a search is itself
    // something to grep.
    for hit in &report.matches {
        out.push(format!(
            "{}  {}  {}  {}",
            forge_ci::log::day_label(hit.day),
            hit.run_id,
            hit.kind,
            hit.line
        ));
    }
    if report.matches.is_empty() {
        out.push(format!(
            "No CI log under {} holds '{}'.",
            root.display(),
            pattern
        ));
    } else {
        out.push(format!(
            "{} line(s) in {}",
            report.matches.len(),
            root.display()
        ));
    }
    for why in &report.unreadable {
        out.push(format!("unsearched: {}", why));
    }
    out
}

/// The same content as JSON, for consumption rather than reading.
pub fn grep_json(
    root: &Path,
    pattern: &str,
    report: &forge_ci::log::GrepReport,
) -> serde_json::Value {
    let matches: Vec<serde_json::Value> = report
        .matches
        .iter()
        .map(|hit| {
            serde_json::json!({
                "date": forge_ci::log::day_label(hit.day),
                "run_id": hit.run_id,
                "kind": hit.kind,
                "line": hit.line,
                "file": hit.file.display().to_string(),
            })
        })
        .collect();
    serde_json::json!({
        "root": root.display().to_string(),
        "pattern": pattern,
        "matches": matches,
        "unsearched": report.unreadable,
    })
}


/// The git sparse patterns for a feature's worktree, or `None` for a full
/// checkout.
///
/// A feature in a group that declares no paths, or in no group, has nothing to
/// limit the tree to, so it gets the whole tree. Otherwise the set is the
/// group's paths plus the project's `sparse.shared` paths, and every
/// touchpoint of the feature has to fall inside it: a worktree that cannot
/// hold the files the feature says it will edit is refused up front, naming
/// them, rather than discovered at the first missing file.
pub fn sparse_set(
    group_paths: &[String],
    shared: &[String],
    touchpoints: &[String],
) -> Result<Option<Vec<String>>, String> {
    if group_paths.is_empty() {
        return Ok(None);
    }
    let mut globs: Vec<&String> = group_paths.iter().collect();
    for s in shared {
        if !globs.contains(&s) {
            globs.push(s);
        }
    }
    let outside: Vec<&str> = touchpoints
        .iter()
        .filter(|tp| !globs.iter().any(|g| forge_core::ownership::glob_covers(g, tp)))
        .map(|s| s.as_str())
        .collect();
    if !outside.is_empty() {
        return Err(format!(
            "touchpoints outside the sparse set: {} (sparse set: {}); use --full or add them to the group's paths or sparse.shared",
            outside.join(", "),
            globs.iter().map(|g| g.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    // Anchored at the repository root, as git's non-cone patterns are
    // otherwise matched at any depth.
    Ok(Some(
        globs
            .iter()
            .map(|g| format!("/{}", g.trim_matches('/')))
            .collect(),
    ))
}

/// [`sparse_set`] for feature `id`, reading its direct group out of the plan
/// and the shared paths out of the project's `.forgectl.yaml`.
fn sparse_patterns(
    db: &Database,
    id: &str,
    touchpoints: &[String],
) -> Result<Option<Vec<String>>, String> {
    let target = forge_core::GroupChild::Feature(id.to_string());
    let Some(group) = db.groups.values().find(|g| g.children.contains(&target)) else {
        return Ok(None);
    };
    let shared = match forge_git::git_repo_root() {
        Some(root) => forge_core::config::ProjectConfig::load(std::path::Path::new(&root))?
            .map(|p| p.sparse.shared)
            .unwrap_or_default(),
        None => Vec::new(),
    };
    sparse_set(&group.paths, &shared, touchpoints)
}
