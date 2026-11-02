// `forgectl ci prune` and `forgectl ci capacity`: the two surfaces that
// read and release the persisted disk reservations (`ci-disk-reservations-
// never-released`, `ci-capacity-remeasures-finished-reservations`). Split
// from `ci_support.rs` to keep that file under the navigation ceiling.

fn run_ci_prune(
    db: &Database,
    root: &std::path::Path,
    dry_run: bool,
    idle_secs: Option<u64>,
    now: u64,
) -> CommandOutcome {
    // `ci-disk-reservations-never-released`: the disk a finished run
    // kept reserved for its log goes back when the log does, and this
    // is the command the refusal names — so it has to do it, dry run
    // reporting what it would do.
    let release = |dry_run: bool| {
        let node_root = forge_ci::log::node_root(db.config());
        let disk_dir = node_root.join("capacity").join("disk");
        // `ci-capacity-remeasures-finished-reservations`: records
        // whose logs are still retained count as the log's measured
        // size. Measure the overstatement before reconcile rewrites
        // the records, so both modes report what it gives back.
        let overstated: u64 = forge_ci::capacity::persisted_reservations(&disk_dir, now)
            .iter()
            .map(|r| r.stored_bytes.saturating_sub(r.disk_bytes))
            .sum();
        let stale = if dry_run {
            forge_ci::capacity::stale_disk_reservations(&disk_dir, root, now)
        } else {
            forge_ci::capacity::reconcile_disk_reservations(&disk_dir, root)
        };
        if overstated > 0 {
            println!(
                "  {} {} bytes of stored working-set estimates down to retained log sizes",
                if dry_run { "would re-measure" } else { "re-measured" },
                overstated
            );
        }
        let verb = if dry_run { "would release" } else { "released" };
        if stale.is_empty() {
            println!("  no disk reservation to release: every persisted one still has its log");
        } else {
            for r in &stale {
                println!("  {} disk reservation {} ({} bytes)", verb, r.run_id, r.disk_bytes);
            }
            println!(
                "  {} {} disk reservation(s), {} bytes",
                verb,
                stale.len(),
                stale.iter().map(|r| r.disk_bytes).sum::<u64>()
            );
        }
    };
    // `ci-cache-partitions-reclaimed`: a per-checkout cache partition whose
    // checkout is gone (or, with --idle-secs, one unused that long) goes
    // back; a partition with no checkout marker is never touched.
    let reclaim = |dry_run: bool| {
        let cache_root = forge_ci::log::node_root(db.config()).join("cache");
        // `ci-ephemeral-target-partitions`: per-run build directories whose
        // run is gone (killed, or its flowd restarted) go too.
        let runs = forge_core::cache::run_dirs(&cache_root, now);
        let orphans = forge_core::cache::orphaned_run_dirs(&runs);
        let verb = if dry_run { "would remove" } else { "removed" };
        let mut run_bytes = 0u64;
        for dir in &orphans {
            if dry_run {
                println!("  {verb} orphaned run directory {} ({} bytes, owner pid {} gone)", dir.relative, dir.bytes, dir.owner_pid);
                run_bytes += dir.bytes;
            } else {
                match forge_core::cache::remove_run_dir(dir) {
                    Ok(bytes) => {
                        println!("  {verb} orphaned run directory {} ({bytes} bytes, owner pid {} gone)", dir.relative, dir.owner_pid);
                        run_bytes += bytes;
                    }
                    Err(e) => println!("  {e}"),
                }
            }
        }
        if !orphans.is_empty() {
            println!("  {verb} {} orphaned run directory(ies), {run_bytes} bytes", orphans.len());
        }
        let parts = forge_core::cache::mark_merged(
            forge_core::cache::checkout_partitions(&cache_root, now),
            &forge_git::merged_into_trunk,
        );
        let due = forge_core::cache::reclaimable_partitions(&parts, idle_secs);
        let verb = if dry_run { "would reclaim" } else { "reclaimed" };
        if due.is_empty() {
            println!(
                "  no cache partition to reclaim: {} per-checkout partition(s), every checkout \
                 still present",
                parts.len()
            );
            return;
        }
        let mut freed = 0u64;
        let mut count = 0usize;
        for part in due {
            let why = if part.checkout_exists && part.checkout_merged {
                format!("checkout {} is merged to trunk", part.checkout.display())
            } else if part.checkout_exists {
                format!("idle {}s", part.idle_secs)
            } else {
                format!("checkout {} is gone", part.checkout.display())
            };
            if dry_run {
                println!(
                    "  {verb} cache partition {} ({} bytes, {why})",
                    part.relative, part.bytes
                );
                freed += part.bytes;
                count += 1;
                continue;
            }
            match forge_core::cache::remove_partition(part) {
                Ok(bytes) => {
                    println!(
                        "  {verb} cache partition {} ({bytes} bytes, {why})",
                        part.relative
                    );
                    freed += bytes;
                    count += 1;
                }
                Err(e) => println!("  {e}"),
            }
        }
        println!("  {verb} {count} cache partition(s), {freed} bytes");
    };
    // `ctl-docker-image-retention`: superseded `forge-sandbox/*` images go
    // with the logs. The tags the sandbox and CI Dockerfiles resolve to now
    // stay; an image a container uses stays too (docker refuses its removal),
    // and so does a tag a live run holds (`ctl-sandbox-build-prunes-live-run-tags`).
    let images = |dry_run: bool| {
        let keep: Vec<String> = [db.config().sandbox_image.value.as_str(), db.effective_ci_image()]
            .into_iter()
            .filter_map(|image| {
                forge_sandbox::images::current_tag(image, root.to_str())
            })
            .collect();
        let report = forge_sandbox::images::prune_superseded(&keep, dry_run);
        let verb = if dry_run { "would remove" } else { "removed" };
        for image in &report.removed {
            println!("  {verb} superseded sandbox image {image}");
        }
        for (image, why) in &report.kept {
            println!("  kept sandbox image {image}: {why}");
        }
        if report.removed.is_empty() && report.kept.is_empty() {
            println!("  no superseded sandbox image");
        } else {
            println!("  {verb} {} superseded sandbox image(s)", report.removed.len());
        }
    };
    match forge_ci::log::prune(root, db, now, dry_run) {
        Ok(report) => {
            for line in report.lines() {
                println!("{}", line);
            }
            release(dry_run);
            reclaim(dry_run);
            images(dry_run);
            CommandOutcome::ok()
        }
        // The report travels with the failure: this command deletes
        // directories oldest first, so what it managed before it
        // stopped is the half that cannot be undone and has to be
        // printed.
        Err(failure) => {
            for line in failure.lines() {
                println!("{}", line);
            }
            CommandOutcome::failed()
        }
    }
}

/// `superfield-build-cleanup`: the git answer (`forge_git::trunk_reach`) in
/// the shape `forge_core::build_cleanup` decides on.
pub(crate) fn classify_checkout(dir: &std::path::Path) -> forge_core::build_cleanup::MergeState {
    use forge_core::build_cleanup::MergeState;
    match forge_git::trunk_reach(dir) {
        forge_git::TrunkReach::MergeCommit => MergeState::Merged,
        forge_git::TrunkReach::FirstParent { branch } => MergeState::FirstParent { branch },
        forge_git::TrunkReach::NotReached => MergeState::Live,
    }
}

fn recorded_head_merged(head: &str) -> bool {
    ["main", "master"]
        .into_iter()
        .any(|trunk| forge_git::git_is_ancestor(head, trunk))
}

/// `build-cleanup-scope-own-repo-only`: what `forge_core::build_cleanup`
/// asks of git, answered by forge-git.
pub(crate) fn build_cleanup_probe() -> forge_core::build_cleanup::Probe<'static> {
    forge_core::build_cleanup::Probe {
        classify: &classify_checkout,
        dirty: &forge_git::worktree_dirty,
        recorded_head_merged: &recorded_head_merged,
        now: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    }
}

/// `superfield-build-cleanup`: delete (or, dry run, list) the `target/` of
/// every superfield worktree whose branch is merged or whose worktree is
/// removed, in this repo's own worktree folder only, then reclaim this
/// repo's CI cache partitions of dead or merged checkouts.
fn run_build_cleanup(
    db: &Database,
    dry_run: bool,
    now: u64,
) -> CommandOutcome {
    // The root first: under a test harness it is what refuses the real home.
    let Some(root) = forge_core::build_cleanup::default_worktrees_root() else {
        eprintln!("build-cleanup: no HOME, so no worktrees root to sweep");
        return CommandOutcome::failed();
    };
    let Some(scope) = forge_git::git_common_dir()
        .and_then(|c| forge_core::build_cleanup::Scope::for_repo(&root, &c))
    else {
        eprintln!("build-cleanup: not in a git repository, so no worktree folder to sweep");
        return CommandOutcome::failed();
    };
    let (lines, ok) = forge_core::build_cleanup::sweep(&scope, dry_run, &build_cleanup_probe());
    let mut ok = ok;
    for line in lines {
        println!("{line}");
    }
    // Cargo target dirs left directly under `$HOME/tmp`, outside the root.
    if let Some(tmp) = root.parent() {
        if let Some(home) = tmp.parent() {
            let (tmp_lines, tmp_ok) = forge_core::build_cleanup::sweep_tmp_targets(
                home,
                tmp,
                dry_run,
                now,
                &forge_core::build_cleanup::live_cargo_process_in,
            );
            for line in tmp_lines {
                println!("{line}");
            }
            ok &= tmp_ok;
        }
    }
    let cache_root = forge_ci::log::node_root(db.config()).join("cache");
    let parts = forge_core::cache::mark_merged(
        forge_core::cache::checkout_partitions(&cache_root, now),
        &forge_git::merged_into_trunk,
    );
    let verb = if dry_run { "would reclaim" } else { "reclaimed" };
    let mut freed = 0u64;
    for part in parts.iter().filter(|p| forge_core::cache::partition_is_dead(p)) {
        if dry_run {
            println!("  {verb} cache partition {} ({} bytes)", part.relative, part.bytes);
            freed += part.bytes;
            continue;
        }
        match forge_core::cache::remove_partition(part) {
            Ok(b) => {
                println!("  {verb} cache partition {} ({b} bytes)", part.relative);
                freed += b;
            }
            Err(e) => println!("  {e}"),
        }
    }
    println!("  {verb} {freed} bytes of CI cache partitions");
    if ok {
        CommandOutcome::ok()
    } else {
        CommandOutcome::failed()
    }
}

fn run_ci_capacity(db: &Database, json: bool, now: u64) -> CommandOutcome {
    let cfg = db.config();
    let node_root = forge_ci::log::node_root(cfg);
    let slot_dir = node_root.join("slots");
    let disk_dir = node_root.join("capacity").join("disk");
    let raw = forge_ci::capacity::observe_raw(&cfg.state_dir.value, &node_root);
    let usable = forge_ci::capacity::usable_from_raw(&raw, &forge_ci::capacity::headroom_from_config(cfg));
    let reserved = forge_ci::capacity::current_reserved(&slot_dir, &disk_dir);
    let (total_slots, which) = forge_ci::capacity::effective_slots(cfg, &raw);
    let free = forge_ci::capacity::Reserved {
        cpu_millicores: usable.cores_millicores.saturating_sub(reserved.cpu_millicores),
        memory_bytes: usable.memory_bytes.saturating_sub(reserved.memory_bytes),
        disk_bytes: usable.disk_bytes.saturating_sub(reserved.disk_bytes),
    };
    let reservations = forge_ci::capacity::persisted_reservations(&disk_dir, now);
    // `ci-cache-partitions-reclaimed`: the per-checkout cache partitions,
    // with their size and whether the checkout still exists.
    let partitions = forge_core::cache::checkout_partitions(&node_root.join("cache"), now);
    let run_dirs = forge_core::cache::run_dirs(&node_root.join("cache"), now);
    // `ci-rustc-content-cache`: the content-addressed compile store(s) under
    // the cache root, one per project and trust partition.
    let stores = rustc_stores(&node_root.join("cache"));
    // `ci-build-footprint-budget`: the budget, where the bytes are, and what
    // eviction would take next.
    let budget = cfg.ci_cache_budget_bytes.value;
    let floor = cfg.ci_min_free_disk_bytes.value;
    let guard = forge_core::cache_budget::IN_USE_GUARD_SECS;
    let breakdown = forge_core::cache_budget::breakdown(&node_root.join("cache"), now, guard);
    let next_evictions: Vec<_> = forge_core::cache_budget::candidates(&node_root.join("cache"), now, guard)
        .into_iter()
        .filter(|c| !c.protected)
        .take(5)
        .collect();
    let disk_free = forge_ci::capacity::free_bytes(&node_root);
    if json {
        return print_json(&serde_json::json!({
            "reservations": reservations,
            "cache_partitions": partitions,
            "run_dirs": run_dirs,
            "cache_budget": serde_json::json!({
                "budget_bytes": budget,
                "min_free_disk_bytes": floor,
                "free_disk_bytes": disk_free,
                "breakdown": breakdown,
                "next_evictions": next_evictions,
            }),
            "rustc_stores": stores.iter().map(|(path, report)| serde_json::json!({
                "path": path.display().to_string(),
                "report": report,
            })).collect::<Vec<_>>(),
            "release_command": forge_ci::capacity::RELEASE_COMMAND,
            "raw": { "cores_millicores": raw.cores_millicores, "memory_bytes": raw.memory_bytes, "disk_bytes": raw.disk_bytes },
            "usable": { "cores_millicores": usable.cores_millicores, "memory_bytes": usable.memory_bytes, "disk_bytes": usable.disk_bytes },
            "reserved": { "cpu_millicores": reserved.cpu_millicores, "memory_bytes": reserved.memory_bytes, "disk_bytes": reserved.disk_bytes },
            "free": { "cpu_millicores": free.cpu_millicores, "memory_bytes": free.memory_bytes, "disk_bytes": free.disk_bytes },
            "slots_total": total_slots,
            "slots_which": which,
            "headroom": { "cpu": cfg.ci_cpu_headroom.value, "memory": cfg.ci_memory_headroom.value, "disk": cfg.ci_disk_headroom.value },
        }));
    }
    println!("capacity computed: cores={}m memory={}B disk={}B", raw.cores_millicores, raw.memory_bytes, raw.disk_bytes);
    println!("capacity usable (after headroom cpu={:.2} mem={:.2} disk={:.2}): cores={}m memory={}B disk={}B", cfg.ci_cpu_headroom.value, cfg.ci_memory_headroom.value, cfg.ci_disk_headroom.value, usable.cores_millicores, usable.memory_bytes, usable.disk_bytes);
    println!("capacity reserved: cpu={}m memory={}B disk={}B", reserved.cpu_millicores, reserved.memory_bytes, reserved.disk_bytes);
    println!("capacity free: cpu={}m memory={}B disk={}B", free.cpu_millicores, free.memory_bytes, free.disk_bytes);
    let limit_which = if cfg.ci_max_concurrent.value.is_some() { "override (ci.max_concurrent)" } else { "derived" };
    println!("limit: {} slots ({})", total_slots, limit_which);
    // Who holds the disk, one line each, oldest first — and the one
    // command that lets go of a holder whose log is gone.
    let held: u64 = reservations.iter().map(|r| r.disk_bytes).sum();
    println!(
        "persisted disk reservations: {} holding {}B; released by `{}` once a run's log is gone",
        reservations.len(),
        held,
        forge_ci::capacity::RELEASE_COMMAND
    );
    for r in &reservations {
        if r.stored_bytes != r.disk_bytes {
            println!(
                "  {}  {}B  {}s old  (estimated {}B at reservation)",
                r.run_id, r.disk_bytes, r.age_secs, r.stored_bytes
            );
        } else {
            println!("  {}  {}B  {}s old", r.run_id, r.disk_bytes, r.age_secs);
        }
    }
    let held: u64 = partitions.iter().map(|p| p.bytes).sum();
    println!(
        "cache partitions: {} per-checkout holding {}B; reclaimed by `forgectl ci prune` once a \
         checkout is gone (or --idle-secs)",
        partitions.len(),
        held
    );
    for p in &partitions {
        println!(
            "  {}  {}B  checkout {} ({})  idle {}s",
            p.relative,
            p.bytes,
            p.checkout.display(),
            if p.checkout_exists { "present" } else { "gone" },
            p.idle_secs
        );
    }
    // `ci-cache-auto-reclaim`: partitions written before the checkout marker
    // existed have no known checkout. They are never removed automatically.
    let cache_root_for_unknown = forge_ci::log::node_root(db.config()).join("cache");
    let unknown = forge_core::cache::unmarked_partitions(&cache_root_for_unknown);
    if !unknown.is_empty() {
        println!(
            "unknown cache partitions: {} written before the checkout marker, holding {}B; never \
             removed automatically (delete by hand if no checkout needs them)",
            unknown.len(),
            unknown.iter().map(|u| u.bytes).sum::<u64>()
        );
        for u in &unknown {
            println!("  unknown  {}  {}B", u.relative, u.bytes);
        }
    }
    let orphaned: Vec<_> = forge_core::cache::orphaned_run_dirs(&run_dirs);
    println!(
        "run build directories: {} live, {} orphaned holding {}B; orphans are removed by `forgectl ci prune`",
        run_dirs.len() - orphaned.len(),
        orphaned.len(),
        orphaned.iter().map(|d| d.bytes).sum::<u64>()
    );
    for d in &orphaned {
        println!("  orphaned  {}  {}B  owner pid {}  {}s old", d.relative, d.bytes, d.owner_pid, d.age_secs);
    }
    println!(
        "cache budget: {} of {} bytes used (floor: {} bytes free required, {} free now)",
        breakdown.total_persistent,
        budget,
        floor,
        disk_free.map(|f| f.to_string()).unwrap_or_else(|| "unknown".to_string())
    );
    println!(
        "  compile store {}B in {} entries; per-checkout partitions {}B; registry {}B; git {}B; \
         orphaned run dirs {}B; other {}B; live run dirs {}B (not counted)",
        breakdown.store_entries,
        breakdown.store_entry_count,
        breakdown.checkout_partitions,
        breakdown.registry,
        breakdown.git,
        breakdown.orphaned_run_dirs,
        breakdown.other,
        breakdown.live_run_dirs
    );
    if next_evictions.is_empty() {
        println!("  nothing is evictable right now");
    }
    for c in &next_evictions {
        println!(
            "  would evict next: {} {} ({}B, unused {}s)",
            c.kind.label(),
            c.path.display(),
            c.bytes,
            c.idle_secs
        );
    }
    for (path, report) in &stores {
        println!("compile store {}:", path.display());
        for line in report.lines().filter(|l| !l.starts_with("rustc_cache_hits")
            && !l.starts_with("rustc_cache_misses")
            && !l.starts_with("rustc_cache_hit_bytes")
            && !l.starts_with("rustc_cache_stored_bytes")
            && !l.starts_with("rustc_cache_passthrough"))
        {
            println!("  {line}");
        }
    }
    CommandOutcome::ok()
}

/// Every `rustc-store` mount directory under the cache root with its report:
/// `<root>/<project>/<trust>/<step>/rustc-store/<key>/p0`.
fn rustc_stores(cache_root: &std::path::Path) -> Vec<(std::path::PathBuf, String)> {
    let mut found = Vec::new();
    let mut stack = vec![(cache_root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if dir.file_name().is_some_and(|n| n == "rustc-store") {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for key in rd.flatten() {
                    let p0 = key.path().join("p0");
                    if p0.is_dir() {
                        found.push((p0.clone(), forge_rustc_cache::stats::report(&p0)));
                    }
                }
            }
            continue;
        }
        if depth < 6 {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() && !p.is_symlink() {
                        stack.push((p, depth + 1));
                    }
                }
            }
        }
    }
    found.sort();
    found
}
