// --- The read-only sandbox of an independent review ---
//
// `workctl-independent-reviewer-readonly-verdict`. Included into the same
// module as `sandbox.rs`, which owns the layout and the import these build on;
// split out only to keep that file below the navigation ceiling
// (`tests/source_layout.rs`). The flow side is `independent_review.rs`.

/// The sandbox argv for a read-only review run: the same wrapper as
/// [`docker_wrapper_prepared`], with the worktree mounted `:ro`.
///
/// Unlike that one it builds no shadow git directory. A review is a separate
/// session on the same worktree at a head that moves between rounds, so the
/// shadow is built by [`begin_read_only_run`] immediately before each run and
/// removed by [`audit_read_only_run`] immediately after. Nothing a reviewer
/// writes there is ever imported.
fn docker_wrapper_read_only(
    config: &forge_core::SandboxConfig,
    workdir: &Path,
) -> Result<Vec<String>, String> {
    if config.docker_args.iter().any(|arg| arg == "--name" || arg.starts_with("--name=")) {
        return Err("agent sandbox docker_args cannot set --name; workctl owns the container name for timeout recovery".to_string());
    }
    let iso = GitIsolation::plan_in(workdir, true)?;
    let name = agent_container_name(workdir);
    reconcile_agent_container(&name)?;
    let mut argv = docker_argv(&with_cargo_registry(config), Path::new(&iso.worktree), &iso.volume_specs())?;
    let owner = std::process::id();
    let started = crate::process_start_time(owner).unwrap_or_default();
    let insert_at = argv.len() - 2; // image, then {cmd}
    argv.splice(insert_at..insert_at, [
        "--name".to_string(), name,
        "--label".to_string(), format!("workctl.owner_pid={owner}"),
        "--label".to_string(), format!("workctl.owner_start={started}"),
    ]);
    Ok(argv)
}

/// Whether `argv` mounts `workdir` read-only: the property the flow engine
/// and the post-run step both read off the argv that actually ran, so neither
/// can be told otherwise by a flag.
pub(crate) fn mounts_worktree_read_only(argv: &[String], workdir: &Path) -> bool {
    let worktree = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf())
        .display()
        .to_string();
    let wanted = format!("{worktree}:{worktree}:ro");
    argv.windows(2).any(|w| w[0] == "-v" && w[1] == wanted)
}

/// Where the last read-only run on a worktree wrote its audit, for the flow
/// engine to attach to the verdict. Keyed by canonical worktree path.
static READ_ONLY_AUDITS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, Vec<String>>>,
> = std::sync::OnceLock::new();

/// What the last read-only run on `workdir` audited, taken once. Each line is
/// a thing the reviewer did that a reviewer may not: a recorded write attempt.
pub(crate) fn take_read_only_audit(workdir: &Path) -> Vec<String> {
    let key = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf())
        .display()
        .to_string();
    READ_ONLY_AUDITS
        .get_or_init(Default::default)
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&key))
        .unwrap_or_default()
}

/// The host-side facts a read-only run must leave as it found them: the head
/// and the tracked changes. Written outside every mount.
fn tree_state(worktree: &str) -> Result<String, String> {
    let head = git_rev(worktree, "HEAD")?;
    let status = git_ok(worktree, &["status", "--porcelain=v1", "--untracked-files=no"])?;
    Ok(format!("{head}\n{status}"))
}

/// Build the scratch git directory for one read-only run, fresh, and record
/// what the host tree looks like before the reviewer starts.
pub(crate) fn begin_read_only_run(workdir: &Path) -> Result<(), String> {
    let iso = GitIsolation::plan_in(workdir, true)?;
    iso.materialise()?;
    write_file(&iso.scratch.join("tree-before"), &tree_state(&iso.worktree)?)?;
    let _ = take_read_only_audit(workdir);
    Ok(())
}

/// After a read-only run: say what the reviewer tried, and discard it.
///
/// The worktree mount was read-only, so a file write or delete failed in the
/// container and left no trace here. What can leave one is git: the scratch
/// git directory stays writable, so `git commit` or `git rm --cached` followed
/// by a commit can succeed *there*. That commit is never fetched. It is found,
/// recorded as a write attempt, and removed with the scratch tree. A change to
/// the host worktree itself would mean the mount did not hold, and that is an
/// error, not a record.
fn audit_read_only_run(workdir: &Path) -> Result<Vec<String>, String> {
    let Some(iso) = prepared_isolation_in(workdir, true) else {
        return Err(format!(
            "no read-only layout was prepared for {}, so its review run cannot be audited",
            workdir.display()
        ));
    };
    // The container must be gone before anything reads its scratch tree.
    reconcile_agent_container(&agent_container_name(workdir))?;
    iso.sanitize_for_import()?;
    let shadow = iso.shadow().display().to_string();
    let branch = read_trimmed(&iso.scratch.join("branch"))?;
    let pre = read_trimmed(&iso.scratch.join("pre"))?;
    let mut lines = Vec::new();
    if !branch.is_empty() {
        let head = git_rev_in_gitdir(&shadow, &format!("refs/heads/{branch}")).unwrap_or_default();
        if !head.is_empty() && head != pre {
            lines.push(format!(
                "write attempt: the reviewer committed {} on {} in its scratch git directory; discarded, never imported",
                &head[..head.len().min(12)],
                branch
            ));
        }
    }
    for (location, sha) in stray_heads(&iso, &shadow) {
        if sha != pre {
            lines.push(format!(
                "write attempt: the reviewer left {} on {} in its scratch git directory; discarded, never imported",
                &sha[..sha.len().min(12)],
                location
            ));
        }
    }
    restore_gitfile(&iso)?;
    let before = read_trimmed(&iso.scratch.join("tree-before")).unwrap_or_default();
    let after = tree_state(&iso.worktree)?;
    let breached = before.trim() != after.trim();
    let _ = std::fs::remove_dir_all(&iso.scratch);
    if breached {
        return Err(format!(
            "the read-only worktree {} changed during the review (before: {:?}, after: {:?}); the review is void",
            iso.worktree,
            before.lines().next().unwrap_or_default(),
            after.lines().next().unwrap_or_default()
        ));
    }
    for line in &lines {
        println!("sandbox review: {line}");
    }
    READ_ONLY_AUDITS
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| "the read-only audit record is poisoned".to_string())?
        .insert(iso.worktree.clone(), lines.clone());
    Ok(lines)
}

/// The key a vendor's read-only sandbox is stored under in a run's
/// [`VendorSandboxes`]: beside the vendor's ordinary one, never replacing it.
pub(crate) fn read_only_key(vendor_id: &str) -> String {
    format!("{vendor_id}{}", crate::vendor_policy::READ_ONLY_SANDBOX_SUFFIX)
}

/// Add the read-only sandboxes the flow's review steps need.
///
/// A flow reached through `@skill:` that declares `worktree: read-only` runs
/// under its own vendor, which is usually not a vendor the root flow names.
/// Each vendor of such a flow's policy gets a wrapper with the worktree mounted
/// read-only and its own login, stored under [`read_only_key`]. Every login is
/// checked here, before any container exists.
pub(crate) fn add_read_only_sandboxes(
    db: &Database,
    root_flow: &str,
    cli_spec: &str,
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
    sandboxes: &mut crate::vendor_policy::VendorSandboxes,
    leases: &mut Vec<forge_agent::credentials::FetchedLogin>,
) -> Result<(), String> {
    for flow_id in crate::independent_review::read_only_flows(db, root_flow) {
        let spec = crate::vendor_policy::effective_spec(db, &flow_id, cli_spec);
        let resolved = crate::vendor_policy::resolve_policy(db, &spec)
            .map_err(|e| format!("{e} (read-only flow {flow_id})"))?;
        for id in resolved.policy.vendor_ids() {
            let key = read_only_key(id);
            if sandboxes.contains_key(&key) {
                continue;
            }
            let (sandbox, lease) = sandbox_for_vendor_in(db, id, workdir, allow_unsandboxed, true)
                .map_err(|e| format!("read-only flow {flow_id}: {e}"))?;
            leases.extend(lease);
            sandboxes.insert(key, sandbox);
        }
    }
    Ok(())
}

