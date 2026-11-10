//! The stateless executor `forgectl ci-exec` is: [`ci_exec`] takes a slot,
//! checks the sha out into a throwaway worktree ([`make_worktree`]), runs the
//! step there through [`RunExecutor`], writes the JSONL log and puts the
//! worktree back ([`remove_worktree`]). It reads no plan and takes no `--db`.
//! A child of `exec` (see that module's doc), split out of `exec.rs` to keep
//! it under the source navigation ceiling (`tests/source_layout.rs`).

use super::*;

/// Everything one `ci-exec` invocation is given.
///
/// No database, no feature id, no plan path: the whole point is that a node
/// can answer this without holding any of the plan. What it does need are
/// directories to write in, and those are handed in rather than discovered, so
/// a caller over ssh can put them wherever that node keeps scratch.
pub struct CiExec<'a> {
    /// The repository to make the worktree from.
    pub repo: &'a Path,
    pub sha: &'a str,
    pub workflow: &'a str,
    pub workflow_hash: &'a str,
    /// The config file `workflow_hash` came from; empty when unknown.
    pub workflow_source: &'a str,
    pub step: &'a FlowStep,
    pub image: Option<&'a str>,
    /// Where this node's flowd listens — read off `Config::flowd_socket` by
    /// every caller that has a `Config` (`ci-exec`'s own CLI arm, `forgectl
    /// ci-worker`). Replaces the pre-`flowd-switch-run-executor`
    /// `capability_grants` field: this node no longer holds the operator's
    /// grants at all, only where to ask for a decision
    /// (`docs/technical/daemon.md` §4/§10).
    pub flowd_socket: &'a Path,
    /// The project name flowd's run ledger records this run under
    /// (`docs/technical/daemon.md` §7.3) — the project id `sync-all`/
    /// `check-merge-ready` already key on, or empty for a caller with none.
    pub project: &'a str,
    /// Where this node keeps persistent step caches — `<node_root>/cache` for
    /// every real caller (`forgectl ci-exec`'s CLI arm, `forgectl ci-worker`),
    /// the same `node_root` `log_root`/`work_root`/`slot_dir` are already
    /// derived from. Required, unlike `capability_grants`: a cache is never a
    /// trust boundary a caller might deliberately withhold, only a directory
    /// a caller might not have anywhere useful to put — and every real caller
    /// does. See `forge_core::cache`'s module doc.
    pub cache_root: &'a Path,
    pub log_root: &'a Path,
    pub work_root: &'a Path,
    pub slot_dir: &'a Path,
    pub slots: usize,
    /// Unix seconds; the run's log partition follows from it.
    pub now: u64,
}

/// What one `ci-exec` invocation produced.
#[derive(Debug)]
pub struct CiExecReport {
    pub conclusion: StepConclusion,
    pub exit_code: Option<i32>,
    pub outcome: serde_json::Value,
    /// The JSONL log, when one could be written. A log that could not be
    /// written is reported in `log_note` and does not fail the run — the
    /// verdict matters more than the record of it, which is the rule `run_ci`
    /// already follows.
    pub log: Option<PathBuf>,
    pub log_note: Option<String>,
    pub slot: usize,
    pub duration_secs: u64,
    pub cost: RunCost,
    /// Whether the throwaway worktree is gone again. False means it is named
    /// in `cleanup_note` and still on disk.
    pub cleaned_up: bool,
    pub cleanup_note: Option<String>,
}

impl CiExecReport {
    /// The one word a caller over ssh reads off stdout.
    pub fn conclusion_label(&self) -> &'static str {
        if self.conclusion.is_success() {
            "success"
        } else {
            "failure"
        }
    }
}

/// The two things asking a node to run a step can produce.
#[derive(Debug)]
pub enum CiExecResult {
    Ran(Box<CiExecReport>),
    /// Every slot is taken. Immediately, and with nothing done: no worktree
    /// was made and no log was written, so the caller is free to ask another
    /// node.
    Busy {
        total: usize,
    },
}

/// Run one step at one sha on this node, holding no plan state at all.
pub fn ci_exec(request: &CiExec<'_>) -> Result<CiExecResult, String> {
    let executor = RunExecutor;
    // First, and before a slot or a worktree or a log: a refused step must
    // cost the node nothing. `supports` and `refusal` are the same pair
    // `StepExecutor::execute` consults, so a step definition refused here and
    // the same step refused inside a flow give the caller one message rather
    // than two wordings of it.
    let kind = request.step.kind();
    if !executor.supports(kind) {
        return Err(executor.refusal(kind));
    }
    // Same reasoning, for the same guard order: an unconfined CI run is not a
    // cheaper failure than a refused one, so this is checked before a slot, a
    // worktree or a log exists too. `ci-exec` is deliberately stateless and
    // holds no configuration to fall back to (`CiExec` takes every path and
    // setting explicitly — see the struct doc above) — `--image` is the only
    // source (`grep -n 'args.image' src/lib.rs`: passed straight through, no
    // `effective_ci_image` in between), unlike `forge_workflow::run_ci`,
    // which does fall back to `sandbox.image` because it holds a resolved
    // `Config`.
    let image_spec = match request.image.filter(|i| !i.is_empty()) {
        Some(image) => image,
        None => {
            return Err(
                "ci-exec has no image to confine the step in \u{2014} pass --image (see \
                 docs/technical/universal-isolation.md: there is no unconfined fallback)"
                    .to_string(),
            )
        }
    };
    // Criterion 12/§4: socket unreachable is a refusal by the client, before
    // any request is sent — checked here, zero-cost, before a slot or a
    // worktree exists, the same guard position `refuse_without_docker` held
    // before this feature. Image resolution (a `dockerfile:` build included)
    // and the docker-availability check both move to flowd's own uid now —
    // this process never touches the docker socket for a run step again, so
    // there is nothing left here to check locally about docker itself.
    // `flowd-lazy-spawn`: give a cold socket one chance to become a warm one
    // before this preflight's own connect attempt (`crate::lazy_spawn`'s
    // module doc explains why the actual spawn lives here, not in
    // `forge_core::bound` itself).
    let spawned = crate::lazy_spawn::ensure_flowd_reachable(request.flowd_socket);
    bound::refuse_if_unreachable(request.flowd_socket, "forgectl ci-exec").map_err(|message| {
        crate::lazy_spawn::with_spawn_note(message, &spawned, request.flowd_socket)
    })?;
    let image = image_spec.to_string();

    let repo = request
        .repo
        .to_str()
        .ok_or_else(|| format!("repository path is not utf-8: {}", request.repo.display()))?;

    // The confined container is about to build/test the source it will be
    // handed at `request.sha`, but it cannot compute that sha itself: its
    // bind-mounted worktree carries a `.git` file pointing at a gitdir on the
    // host it cannot see, so both `crates/core/build.rs`'s own live `git`
    // call and `tests/binary_version_stamp.rs`'s independent check would fail
    // inside it. Hand down the same answer computed out here, where `repo`
    // has real access to the object database — see `FORGE_GIT_COMMIT_OVERRIDE`
    // in both. No dirty suffix: `request.sha` names an exact, already
    // committed commit that `make_worktree` below checks out fresh, before
    // any build step runs, so it is clean by construction.
    let mut docker_args = Vec::new();
    if let Some(sha) = forge_git::git_rev_parse_short_in(repo, request.sha) {
        docker_args.push("-e".to_string());
        docker_args.push(format!("FORGE_GIT_COMMIT_OVERRIDE={}", sha));
    }
    // `flowd-ci-sandbox-without-docker`: the backend declaration is the
    // one committed at `request.sha`, read before any worktree or log exists
    // so a missing backend is refused first. flowd probes it again when it
    // spawns.
    let (ci_sandbox, ci_require) = crate::ci_sandbox::committed_ci_sandbox(repo, request.sha)?;
    if forge_core::ci_backend::is_declared(&ci_sandbox, &ci_require) {
        forge_sandbox::backend::select_backend(
            &ci_sandbox,
            &ci_require,
            crate::ci_sandbox::backend_probe(),
        )?;
        forge_core::ci_backend::refuse_unpinned_image(&image, |path| {
            let shown = forge_git::run_in(
                "git",
                &["show", &format!("{}:{path}", request.sha)],
                Some(repo),
            );
            shown.exit_ok.then_some(shown.stdout)
        })?;
    }
    let sandbox = SandboxConfig {
        image: image.clone(),
        docker_args,
        ci_sandbox,
        ci_require,
        ..SandboxConfig::default()
    };

    // The capability-grant check that used to run again here (a local
    // cost-optimization ahead of the shared `run_full_env_with_grants` path)
    // is gone: this process holds no grants to check against any more — only
    // flowd does (`docs/technical/daemon.md` §10). `run_full_env_with_grants`
    // below still refuses before a container is spawned, but the refusal
    // itself now costs one round trip to flowd rather than zero; flowd's own
    // `Refused` answer is still zero-cost on *its* side (§6 step 2: no
    // container started), which is what criterion 2 actually asks for.

    let pess = crate::capacity::Pessimistic::default();
    let est = crate::capacity::JobEstimate::pessimistic(&pess);
    // Local admission is authoritative: even a step placed by the fleet is
    // still checked here, so a stale view can delay but never oversubscribe.
    // What this host can give CI, after headroom: the admission check below and
    // the cpu cap both read it (`crate::capacity::usable_from_raw`).
    let usable_cpu = crate::capacity::usable_from_raw(
        &crate::capacity::observe_raw(request.work_root, request.work_root),
        &crate::capacity::Headroom::default(),
    );
    {
        let disk_dir = request
            .slot_dir
            .parent()
            .unwrap_or(request.slot_dir)
            .join("capacity")
            .join("disk");
        let reserved = crate::capacity::current_reserved(request.slot_dir, &disk_dir);
        let holders = crate::capacity::disk_holders_now(&disk_dir);
        crate::capacity::can_admit_with_holders(&est, &usable_cpu, &reserved, Some(&holders))?;
    }
    let mut slot = match crate::slots::acquire_with_reservation(
        request.slot_dir,
        request.slots,
        Some(&est),
    )? {
        crate::slots::Acquired::Slot(slot) => slot,
        crate::slots::Acquired::Busy { total } => return Ok(CiExecResult::Busy { total }),
    };
    // The step's cpu cap, computed from the live reservations while this
    // slot is held (`crate::cpu_cap`).
    let capped =
        crate::cpu_cap::apply(&mut slot, &est, &usable_cpu, pess.cpu_millicores, &sandbox)?;
    let cpu_cap_millicores = capped.millicores;
    let sandbox = capped.sandbox;

    let slot_index = slot.index();
    // `?` here drops `slot` on the way out, so a node that could not check the
    // sha out does not leave a slot held for the life of the process.
    let worktree = make_worktree(repo, request.work_root, &request.step.id, request.sha)?;

    let (log, log_note) =
        match crate::log::RunLog::open(request.log_root, &request.step.id, request.now) {
            Ok(log) => {
                // Written before the command is spawned, so a run killed
                // halfway still leaves a record of what was attempted.
                let _ = log.event(
                    "run_start",
                    request.now,
                    serde_json::json!({
                        "sha": request.sha,
                        "workflow": request.workflow,
                        "workflow_hash": request.workflow_hash,
                        "step": request.step.id,
                        "image": image,
                        "commands": request.step.run,
                        "slot": slot_index,
                        "cpu_cap_millicores": cpu_cap_millicores,
                        "worktree": worktree.to_string_lossy(),
                    }),
                );
                (Some(log), None)
            }
            Err(why) => (None, Some(format!("log unwritten: {}", why))),
        };

    let output = executor.run_full_env_with_grants(
        request.step,
        Some(&worktree),
        Some(&sandbox),
        &[],
        request.flowd_socket,
        Some(request.cache_root),
        &RunLedgerContext {
            project: request.project,
            sha: request.sha,
            workflow_hash: request.workflow_hash,
            workflow_source: request.workflow_source,
            group: "",
            allow_unconfined: false,
        },
    );
    let ended = now_secs();

    let mut log_note = log_note;
    if let Some(log) = &log {
        let mut trouble: Vec<String> = Vec::new();
        let mut note = |result: Result<(), String>| {
            if let Err(why) = result {
                trouble.push(why);
            }
        };
        // `output.stdout`, not the outcome's copy of it: the outcome is bounded
        // to `RUN_OUTPUT_LIMIT` because it travels into a later prompt, and the
        // log is the place the whole of what the command printed survives.
        note(log.output("stdout", ended, &output.stdout));
        note(log.output("stderr", ended, &output.stderr));
        note(log.event(
            "run_end",
            ended,
            serde_json::json!({
                "conclusion": if output.success { "success" } else { "failure" },
                "exit_code": output.exit_code,
                "failed_command": output.failed_command,
                "duration_secs": ended.saturating_sub(request.now),
            }),
        ));
        note(log.cost(
            ended,
            &crate::log::CostSample {
                format_version: crate::log::COST_FORMAT_VERSION,
                key: crate::log::CostKey {
                    workflow: request.workflow.to_string(),
                    workflow_hash: request.workflow_hash.to_string(),
                    step: request.step.id.clone(),
                    image: image.clone(),
                },
                conclusion: if output.success {
                    "success".to_string()
                } else {
                    "failure".to_string()
                },
                cost: output.cost.clone(),
            },
        ));
        if let Some(why) = trouble.first() {
            log_note = Some(format!("log incomplete: {}", why));
        }
    }

    // Before the slot is given back, so the node never reports a free slot
    // whose worktree is still on disk.
    let (cleaned_up, cleanup_note) = remove_worktree(repo, &worktree);
    drop(slot);

    Ok(CiExecResult::Ran(Box::new(CiExecReport {
        conclusion: output.conclusion(),
        exit_code: output.exit_code,
        outcome: output.value(),
        log: log.as_ref().map(|l| l.path().to_path_buf()),
        log_note,
        slot: slot_index,
        duration_secs: ended.saturating_sub(request.now),
        cost: output.cost,
        cleaned_up,
        cleanup_note,
    })))
}

/// Check `sha` out into a throwaway worktree under `work_root`.
///
/// The name carries the step and the sha so a directory left behind by a
/// killed run says what it was, and a counter so two runs of one step at one
/// sha cannot collide. `git worktree add` refuses a path that already exists,
/// which is what makes the counter a claim rather than a guess.
pub(crate) fn make_worktree(
    repo: &str,
    work_root: &Path,
    step_id: &str,
    sha: &str,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(work_root)
        .map_err(|e| format!("cannot create {}: {}", work_root.display(), e))?;
    let short: String = sha.chars().take(12).collect();
    let slug: String = step_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut last = String::new();
    for attempt in 1..=MAX_WORKTREE_NAME_ATTEMPTS {
        let name = if attempt == 1 {
            format!("{}-{}", slug, short)
        } else {
            format!("{}-{}-{}", slug, short, attempt)
        };
        let path = work_root.join(&name);
        if path.exists() {
            continue;
        }
        let added = forge_git::git_worktree_add_detached_in(
            repo,
            path.to_str()
                .ok_or_else(|| format!("worktree path is not utf-8: {}", path.display()))?,
            sha,
        );
        if added.exit_ok {
            return Ok(path);
        }
        last = added.stderr.trim().to_string();
        // Only a name somebody else took between the `exists` check and here
        // is worth another attempt. Every other refusal — an unknown sha, an
        // unwritable `work_root`, a repository that is not one — says the same
        // thing 64 times, and 64 `git worktree add` invocations is a long way
        // to travel to repeat an answer already given.
        if !last.contains("already exists") {
            break;
        }
    }
    Err(format!(
        "cannot check {} out of {}: {}",
        sha,
        repo,
        if last.is_empty() {
            "no free worktree name".to_string()
        } else {
            last
        }
    ))
}

/// Put the worktree back. Reports rather than fails: the verdict is already
/// known, and a node that could not tidy up must still answer.
pub(crate) fn remove_worktree(repo: &str, path: &Path) -> (bool, Option<String>) {
    let Some(text) = path.to_str() else {
        return (
            false,
            Some(format!("path is not utf-8: {}", path.display())),
        );
    };
    // Somebody's checkout is never ours to delete: a branch checked out, or
    // a primary repository (`.git` a directory, never a tool-made worktree).
    // Neither `--force` nor the by-hand fallback below may touch it.
    if path.join(".git").is_dir() || forge_git::git_worktree_has_branch(text) {
        let note = format!(
            "kept worktree {}: it has a branch checked out or is a primary checkout, not a CI-made detached worktree",
            path.display()
        );
        eprintln!("{}", note);
        return (false, Some(note));
    }
    if forge_git::git_worktree_remove_in(repo, text) {
        forge_git::git_worktree_prune_in(repo);
        return (true, None);
    }
    // git refused a detached, tool-made worktree (or the path is no longer
    // a worktree at all) — take the directory out from under it and let prune settle
    // the administrative record, which is the state `git worktree prune`
    // exists for.
    let removed = std::fs::remove_dir_all(path).is_ok();
    forge_git::git_worktree_prune_in(repo);
    if removed && !path.exists() {
        (true, Some(format!("removed {} by hand", path.display())))
    } else {
        (false, Some(format!("worktree left at {}", path.display())))
    }
}
