//! `migrate-groups --preview`: the read-only half of the group-to-rank
//! migration in `forge_core::migrate`.
//!
//! The arm loads nothing and saves nothing: it reads the database `run`
//! already loaded (or, with `--at`, the plan files at a commit of the store's
//! own git history), prints the legacy enumeration, the proposal, the
//! diagnostics and the old-vs-new comparisons, and returns a non-dirty
//! outcome on every path. `--write-plan` is the one write it can make, to a
//! file the caller names, and it refuses a path inside the store so that the
//! "never mutates the plan store" property is not one careless flag away.

use std::collections::BTreeMap;
use std::path::Path;

use forge_core::exit::EXIT_REFUSED;
use forge_core::migrate::{
    self, Divergence, MigrationPreview, PreviewOptions, Resolutions, Severity,
};

use crate::{caller_of, CommandOutcome, Commands, Database};

pub(super) fn supports(command: &Commands) -> bool {
    matches!(command, Commands::MigrateGroups { .. })
}

pub(super) fn execute(
    db: &mut Database,
    command: Commands,
    agent: Option<&str>,
    now: u64,
) -> CommandOutcome {
    let Commands::MigrateGroups {
        preview,
        at,
        write_plan,
        resolutions,
        steps,
        max_speculative,
    } = command
    else {
        unreachable!("migrate command dispatcher called for another domain")
    };
    if !preview {
        println!(
            "migrate-groups only previews for now: pass --preview. There is no --apply \
             yet; --write-plan <file> dumps the proposal for a later apply command."
        );
        return CommandOutcome::refused();
    }
    let store = db.store_root();
    if let Some(target) = write_plan.as_deref() {
        if inside(&store, target) {
            println!(
                "--write-plan {} is inside the plan store {}; the preview never writes \
                 there, name a file outside it",
                target.display(),
                store.display()
            );
            return CommandOutcome::refused();
        }
    }
    let recorded = match resolutions.as_deref().map(read_resolutions) {
        Some(Ok(map)) => map,
        Some(Err(e)) => {
            println!("Error: {}", e);
            return CommandOutcome::refused();
        }
        None => BTreeMap::new(),
    };

    // `--at` reads a second database out of git; the loaded one is left
    // alone either way (`db` is `&mut` only because every arm's is).
    let snapshot;
    let (source, source_commit) = match at.as_deref() {
        Some(revision) => {
            let commit = match migrate::resolve_commit(&store, revision) {
                Ok(c) => c,
                Err(e) => {
                    println!("Error: cannot resolve plan commit {}: {}", revision, e);
                    return CommandOutcome::refused();
                }
            };
            snapshot = match migrate::load_at(&store, &commit, now) {
                Ok(d) => d,
                Err(e) => {
                    println!("Error: cannot read the plan at {}: {}", commit, e);
                    return CommandOutcome::refused();
                }
            };
            (&snapshot, Some(commit))
        }
        None => (&*db, migrate::resolve_commit(&store, "HEAD").ok()),
    };

    let options = PreviewOptions {
        steps,
        max_speculative,
        resolutions: recorded,
        source_commit,
    };
    let report = migrate::preview(source, Some(caller_of(agent)), now, &options);
    print_report(&report, at.is_some());

    if let Some(target) = write_plan.as_deref() {
        match forge_core::plan::yaml::emit(&report).and_then(|text| {
            std::fs::write(target, text).map_err(|e| format!("{}: {}", target.display(), e))
        }) {
            Ok(()) => println!("\nProposal written to {}", target.display()),
            Err(e) => {
                println!("\nError: could not write the proposal: {}", e);
                return CommandOutcome::failed();
            }
        }
    }

    let unresolved = report.unresolved();
    let pending = report.unresolved_diagnostics();
    if unresolved.is_empty() && pending.is_empty() {
        println!(
            "\nRESULT: no unacknowledged divergence; the proposal preserves legacy behaviour."
        );
        CommandOutcome::ok()
    } else {
        println!(
            "\nRESULT: {} divergence(s) and {} diagnostic(s) without a recorded resolution. \
             Record each decision under `resolutions:` in a migration document and pass it \
             with --resolutions <file>.",
            unresolved.len(),
            pending.len()
        );
        CommandOutcome::with_code(EXIT_REFUSED)
    }
}

fn inside(store: &Path, target: &Path) -> bool {
    if store.as_os_str().is_empty() {
        return false;
    }
    let store = std::fs::canonicalize(store).unwrap_or_else(|_| store.to_path_buf());
    let parent = target.parent().unwrap_or(Path::new("."));
    let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    parent.starts_with(&store)
}

fn read_resolutions(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let parsed: Resolutions = forge_core::plan::yaml::parse(&text)
        .map_err(|e| format!("{}: not a resolutions file: {}", path.display(), e))?;
    Ok(parsed.resolutions)
}

fn list(ids: &[String]) -> String {
    if ids.is_empty() {
        "(none)".to_string()
    } else {
        ids.join(", ")
    }
}

fn print_report(report: &MigrationPreview, at_commit: bool) {
    println!("MIGRATION PREVIEW (read-only; nothing in the plan store is changed)");
    match &report.source_commit {
        Some(c) if at_commit => println!("  Plan read at commit {}", c),
        Some(c) => println!("  Plan checkout at commit {}", c),
        None => println!("  Plan store has no git history to pin a commit to"),
    }

    let legacy = &report.legacy;
    println!(
        "\nLEGACY TOTAL ORDER ({} open features; bump, rank, plan order, id)",
        legacy.order.len()
    );
    for (i, e) in legacy.order.iter().enumerate() {
        println!(
            "  {:>3}. {}  bump={} rank={} plan_order={} groups={}",
            i + 1,
            e.id,
            if e.bumped { "now" } else { "none" },
            e.priority_rank,
            e.plan_order,
            list(&e.groups)
        );
    }

    println!("\nGROUP GATES IN FORCE ({})", legacy.group_gates.len());
    for g in &legacy.group_gates {
        println!(
            "  {} depends on {} [{}] {} — open prerequisites: {}; gates: {}",
            g.group,
            g.depends_on,
            g.rule,
            if g.complete { "complete" } else { "OPEN" },
            list(&g.open_prerequisites),
            list(&g.gated_features)
        );
    }
    println!(
        "\nOPEN FEATURE DEPENDENCIES ({})",
        legacy.open_dependencies.len()
    );
    for (f, deps) in &legacy.open_dependencies {
        println!("  {} waits on {}", f, deps.join(", "));
    }
    println!(
        "\nOPEN BARRIERS ALREADY IN FORCE ({})",
        legacy.open_barriers.len()
    );
    for (f, ids) in &legacy.open_barriers {
        println!("  {} waits on barrier(s) {}", f, ids.join(", "));
    }
    println!("\nBUMPED NOW: {}", list(&legacy.bumped));
    println!("\nCONCURRENCY RESTRICTIONS");
    for c in &legacy.concurrency {
        let mut why = Vec::new();
        if !c.parallel_safe {
            why.push("not parallel-safe".to_string());
        }
        if !c.declares_touchpoints {
            why.push("no touchpoints (blind)".to_string());
        }
        if !c.same_group_peers.is_empty() {
            why.push(format!(
                "same-group exclusion with {}",
                c.same_group_peers.join(", ")
            ));
        }
        if why.is_empty() {
            why.push("none beyond touchpoint overlap".to_string());
        }
        println!("  {}: {}", c.feature, why.join("; "));
    }
    println!("\nAMBIGUOUS MEMBERSHIPS ({})", legacy.ambiguities.len());
    for a in &legacy.ambiguities {
        let blockers: Vec<String> = a
            .blockers_by_parent
            .iter()
            .map(|(p, b)| format!("{} blocked on [{}]", p, b.join(", ")))
            .collect();
        println!(
            "  {} listed by {} — {}",
            a.feature,
            a.parents.join(", "),
            blockers.join("; ")
        );
    }

    let proposal = &report.proposal;
    println!("\nPROPOSED RANKS (gap {})", report.rank_gap);
    for r in &proposal.ranks {
        println!("  {:>6}  {}", r.rank, r.id);
    }
    println!("\nPROPOSED BARRIERS ({})", proposal.barriers.len());
    for b in &proposal.barriers {
        println!(
            "  {} [{}] \"{}\" from group {}: prerequisites {}; waited on by {}",
            b.id,
            b.condition,
            b.name,
            b.source_group,
            list(&b.prerequisites.iter().cloned().collect::<Vec<_>>()),
            list(&b.dependents.iter().cloned().collect::<Vec<_>>())
        );
    }
    println!(
        "\nGROUP DEPENDENCIES RETIRED: {}",
        list(&proposal.retired_group_dependencies)
    );

    println!("\nDIAGNOSTICS ({})", report.diagnostics.len());
    for d in &report.diagnostics {
        let tag = match (d.severity, &d.resolution) {
            (Severity::Info, _) => "info".to_string(),
            (Severity::RequiresResolution, Some(r)) => format!("resolved: {}", r),
            (Severity::RequiresResolution, None) => "REQUIRES RESOLUTION".to_string(),
        };
        println!("  {} [{}]\n      {}", d.id, tag, d.message);
    }

    println!(
        "\nOLD vs NEW ({} state(s): current, then after each legacy pick completes)",
        report.steps.len()
    );
    for s in &report.steps {
        match &s.completed {
            Some(id) => println!("  step {} (after completing {}):", s.step, id),
            None => println!("  step {} (current state):", s.step),
        }
        print_pair("ready", &s.legacy.ready, &s.proposed.ready);
        print_pair("order", &s.legacy.order, &s.proposed.order);
        print_pair("wave ", &s.legacy.wave, &s.proposed.wave);
    }

    println!("\nDIVERGENCES ({})", report.divergences.len());
    for d in &report.divergences {
        print_divergence(d);
    }
}

fn print_pair(label: &str, legacy: &[String], proposed: &[String]) {
    if legacy == proposed {
        println!("    {}  old=new: {}", label, list(legacy));
    } else {
        println!(
            "    {}  old: {}\n           new: {}   <-- DIVERGES",
            label,
            list(legacy),
            list(proposed)
        );
    }
}

fn print_divergence(d: &Divergence) {
    println!(
        "  step {} {}: old [{}] vs new [{}] — features {} — {}",
        d.step,
        d.kind.as_str(),
        d.legacy.join(", "),
        d.proposed.join(", "),
        d.features.join(", "),
        if d.covered_by.is_empty() {
            "UNACKNOWLEDGED".to_string()
        } else {
            format!("acknowledged by {}", d.covered_by.join(", "))
        }
    );
}
