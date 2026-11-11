// --- Gate classification ---
//
// forgectl gates no plan edit (owner decision, 4 November 2026: the old
// `spec`/`plan`/`replan` families came from an environment variable any
// caller could set for itself, so they protected nothing). What is left is
// the one question flowd's gate authority needs answered before the plan
// store loads: is this command one flowd's policy decides?

/// The line printed once to stderr when the retired capability variable is
/// still set and not empty, or `None` when there is nothing to say.
///
/// Pure, so the wording is pinned by a test without a subprocess. Nothing
/// parses the value: a typo, `all`, or the long-retired `gate` token all get
/// the same note, and none of them changes what the command does.
pub fn stale_caps_note(raw: Option<&str>) -> Option<String> {
    match raw {
        Some(value) if !value.trim().is_empty() => Some(
            "forgectl: FORGECTL_CAPS is ignored: forgectl no longer gates plan edits \
             (owner decision 4 Nov 2026)"
                .to_string(),
        ),
        _ => None,
    }
}

/// Print [`stale_caps_note`] for this process's environment, at most once.
///
/// A stale script that still exports the variable believes a gate exists.
/// Saying nothing would leave it believing that, so the note says plainly
/// that the variable does nothing, and the command carries on unchanged.
pub fn warn_if_stale_caps() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let raw = std::env::var("FORGECTL_CAPS").ok();
        if let Some(note) = stale_caps_note(raw.as_deref()) {
            eprintln!("{}", note);
        }
    });
}

/// Declare which commands flowd's gate decides, once, for everything that
/// depends on the answer.
///
/// Expands to [`is_gate_command`], the exhaustive match `gate_precheck`
/// consults, and to [`gate_commands`], the same list spelled the way a caller
/// types it. Every other command is listed one by one rather than caught by a
/// `_` arm on purpose: with a catch-all, a new command that declares
/// something merge-safe would silently skip flowd. Exhaustiveness turns that
/// into a compile error, so the decision has to be made rather than
/// defaulted into.
///
/// Each arm matches `Commands::Foo { .. }` uniformly, whether or not `Foo`
/// actually has fields, so a variant gaining or losing a field never turns
/// into a diff here. `unneeded_struct_pattern` disagrees for the unit
/// variants; overridden rather than fragmenting the style.
macro_rules! gate_family {
    (gate: [$($gate:ident),* $(,)?], ungated: [$($other:ident),* $(,)?] $(,)?) => {
        /// Whether flowd's policy decides `command` (`set-ci`,
        /// `merge-feature`, `adopt-merged`, `release-tag`,
        /// `set-default-branch`, `import`, and `pr merge`).
        #[allow(clippy::unneeded_struct_pattern)]
        pub fn is_gate_command(command: &Commands) -> bool {
            match command {
                Commands::BuildOutput { .. } => false,
                Commands::FlakeAudit { .. } => false,
                Commands::Pr { command: pr_cmd } => match pr_cmd {
                    crate::PrCommands::List => false,
                    crate::PrCommands::Checks { .. } => false,
                    crate::PrCommands::Merge { .. } => true,
                },
                $(Commands::$gate { .. } => true,)*
                $(Commands::$other { .. } => false,)*
            }
        }

        /// The top-level commands [`is_gate_command`] answers `true` for, in
        /// declaration order and spelled the way a caller types them. `pr
        /// merge` is a hidden alias of `merge-feature` and is not listed.
        pub fn gate_commands() -> Vec<String> {
            vec![$(kebab_case(stringify!($gate)),)*]
        }
    };
}

gate_family! {
    // A gate verdict is mutable, hand-settable state: `set-ci` stamps it,
    // `merge-feature` merges on the strength of it, `adopt-merged` declares a
    // feature merged, `release-tag` cuts a release from it, and
    // `set-default-branch` changes which branch that verdict is even about.
    // `import --force` replaces every feature and group in the store
    // wholesale. Each lets a caller declare something safe to ship, so flowd's
    // policy decides each (`docs/technical/daemon.md` section 5.2).
    // SCOUT(forgectl-gate-authority-not-caller-chosen) EDIT: decision pending: if the round trip is removed, move
    // SetCi, AdoptMerged, SetDefaultBranch and Import from gate: to ungated: (this list drives is_gate_command,
    // gate_commands() and gate_precheck); also fix the comment block above it and the doc comment on
    // is_gate_command that name these commands.
    gate: [
        SetCi,
        MergeFeature,
        AdoptMerged,
        ReleaseTag,
        SetDefaultBranch,
        Import,
    ],
    ungated: [
        AddDependency,
        RemoveDependency,
        AddExternalDependency,
        RemoveExternalDependency,
        ResolveExternalDependency,
        SetParallelSafe,
        SetParallelGroup,
        GroupRemoveFeature,
        GroupRemoveChild,
        SetGroupDepends,
        RemoveGroupDepends,
        SetGroupParallel,
        SetGroupScoutFeature,
        AddParallelGroup,
        RemoveParallelGroup,
        Bump,
        BumpNow,
        ClearBumpNow,
        SetPriorityRank,
        AddBarrier,
        SetFeatureBarrier,
        RemoveFeatureBarrier,
        Reopen,
        AdhocIntegrate,
        RemoveFeature,
        AddFeature,
        AddGroup,
        SetGroupName,
        SetGroupGoal,
        SetGroupCompletion,
        SetGroupPaths,
        GroupAddFeature,
        GroupAddChild,
        AdhocStart,
        Capture,
        SetGroupSerializationReason,
        SetCriteria,
        SetTestPlan,
        SetHandoff,
        SetProblem,
        SetKind,
        SetRisk,
        SetSpecQuality,
        SetTouchpoints,
        SetTestSurfaces,
        AddChecklistGroup,
        AddChecklistItem,
        WorkflowConvert,
        GhMap,
        SetStatus,
        SetBranch,
        ListFeatures,
        ShowFeature,
        Show,
        Next,
        CompleteChecklistItem,
        ReopenChecklistItem,
        SetChecklistEvidence,
        ShowChecklist,
        ListGroups,
        ShowGroup,
        ListBarriers,
        ShowBarrier,
        ShowReady,
        ShowWaterfall,
        MigrateGroups,
        ShowPlan,
        CheckMergeReady,
        CheckGroupComplete,
        ArchiveStatus,
        Ci,
        Cache,
        Registry,
        Node,
        PeerStatus,
        Peers,
        CiExec,
        CiEnqueue,
        CiWorker,
        GitServe,
        PlanMergeDriver,
        Export,
        Shell,
        SyncBranch,
        RunCi,
        SyncAll,
        SyncAllFeatures,
        EnsureWorktree,
        FindWorktree,
        CleanupWorktrees,
        WorktreeStatus,
        CheckClean,
        TreeStatus,
        SelectNext,
        SelectBatch,
        Claim,
        ReleaseClaim,
        LeaseBatch,
        PlanPosition,
        QueueAdd,
        QueueReconcile,
        StatusSummary,
        Backup,
        ValidateFeature,
        Tick,
        AutoLoop,
        RetryStalled,
        Remediate,
        IdleWork,
        AuditFeatures,
        AuditGroups,
        AdhocStatus,
        SetCiCommand,
        BootstrapCi,
        ShowCiCommand,
        ShowDefaultBranch,
        PinPolicy,
    ],
}

/// The subcommand name as the user typed it, for error messages.
///
/// Taken from the derived `Debug` variant name and kebab-cased the way clap
/// does, rather than a second hand-maintained match that would silently drift
/// out of sync the first time a command is renamed.
pub fn command_name(command: &Commands) -> String {
    let debug = format!("{:?}", command);
    kebab_case(debug.split([' ', '(', '{']).next().unwrap_or("<unknown>"))
}

/// Kebab-case a `Commands` variant name the way clap renders it as a
/// subcommand: `SetCiCommand` becomes `set-ci-command`.
pub fn kebab_case(variant: &str) -> String {
    let mut out = String::new();
    for (i, ch) in variant.char_indices() {
        if ch.is_ascii_uppercase() {
            if i != 0 {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

// --- Configuration ---

/// One configurable value, as `show-ci-command` and `show-default-branch` have
/// to talk about it: its name in the file, the two overrides above the file,
/// and the command that moves the deprecated plan-store copy into the file.
///
/// A struct rather than four `match` arms keyed off a string, because every
/// one of these spellings is user-visible and the compiler should be the thing
/// that notices when a key gains a flag.
pub struct ConfigKey {
    /// The key's path in `.forgectl.yaml`, as a reader would grep for it.
    name: &'static str,
    /// The CLI flag that overrides it, when one exists.
    flag: Option<&'static str>,
    /// The environment variable that overrides it.
    env: &'static str,
    /// The subcommand that writes it into the project file.
    setter: &'static str,
}

pub const TRUNK_KEY: ConfigKey = ConfigKey {
    name: "trunk",
    flag: Some("--trunk"),
    env: "FORGECTL_TRUNK",
    setter: "set-default-branch",
};

pub const CI_COMMAND_KEY: ConfigKey = ConfigKey {
    name: "ci.command",
    // No flag, deliberately: a CI command handed to one invocation is a CI run
    // nobody can reproduce. `set-ci-command` is how it changes.
    flag: None,
    env: "FORGECTL_CI_COMMAND",
    setter: "set-ci-command",
};

/// One sentence saying which layer answered, for stderr.
///
/// Pure, so the wording is pinned by a unit test rather than by capturing a
/// subprocess's output — and so that adding a layer cannot quietly produce a
/// sentence nobody has read.
pub fn provenance(
    key: &ConfigKey,
    value: &str,
    layer: forge_core::config::Layer,
    config: &forge_core::config::Config,
) -> String {
    use forge_core::config::Layer;
    match layer {
        Layer::Flag => match key.flag {
            Some(flag) => format!("{} '{}' came from the {} flag.", key.name, value, flag),
            None => format!("{} '{}' came from a command-line flag.", key.name, value),
        },
        Layer::Env => format!("{} '{}' came from ${}.", key.name, value, key.env),
        Layer::Project | Layer::Global => {
            format!(
                "{} '{}' came from {}.",
                key.name,
                value,
                layer.describe(config)
            )
        }
        // The one layer whose sentence carries an instruction, because it is
        // the one layer a reader is expected to leave. The command comes last
        // and unwrapped so that it is pasteable: a CI command full of spaces
        // has to be quoted, and quoting it inside a quoted sentence is how a
        // reader ends up pasting one apostrophe too many.
        Layer::PlanStore => format!(
            "{} '{}' came from plan.yaml in the plan store, which is deprecated. \
             Move it into {} with: forgectl {} {}",
            key.name,
            value,
            forge_core::config::PROJECT_CONFIG_NAME,
            key.setter,
            shell_quote(value),
        ),
        Layer::Default => format!(
            "{} '{}' is the built-in default; no layer sets it.",
            key.name, value
        ),
    }
}

/// A value as it would have to be typed back into a shell. Only ever used
/// inside the migration sentence above, where the value is a branch name or a
/// whole CI command and the reader is meant to be able to paste the line.
fn shell_quote(value: &str) -> String {
    match shlex::try_quote(value) {
        Ok(quoted) => quoted.into_owned(),
        // `try_quote` refuses only on an interior NUL, which no shell can
        // carry anyway; printing it raw is more honest than inventing an
        // escape for it.
        Err(_) => value.to_string(),
    }
}

/// Apply one edit to the committed `.forgectl.yaml` at the code repo root, and
/// say which file it landed in — or why it did not.
///
/// The three failures here each used to end in `std::process::exit(1)`, on the
/// grounds that afterwards the on-disk `.forgectl.yaml` and the in-memory
/// configuration disagree about what the project is configured to do, and
/// there is nothing sensible left to do with a database in that state. That
/// argument was wrong about what it was ending. Both callers are dispatch
/// arms, and inside `forgectl shell` an arm that exits ends the *session* on the
/// line that typed it: `set-ci-command` in a directory that is not a git
/// working tree skipped every remaining line of the script and dropped
/// whatever the session had changed and not yet saved — a much larger loss
/// than one stale configuration key, and the same defect [`print_tree_report`]
/// and [`BackupReport`] were pulled back from `-> !` to close.
///
/// So the failure is handed back. The arm prints it and reports
/// [`CommandOutcome::failed`], which is exit 1 — the ordinary failure code, as
/// [`forge_core::exit`] documents it: 4 and 5 belong to the plan store's save
/// outcomes and mean something specific about a different file — so a
/// command-line caller sees exactly the number it saw before.
///
/// The stale-configuration worry is answered rather than dropped: on the first
/// two failures nothing was written, and on the third the file *was* written
/// and only re-reading it failed, so the message names that file. In every
/// case the caller stops before printing that anything changed and before the
/// plan-store migration that follows, which leaves the session holding what it
/// held before the line was typed.
fn edit_project_config<F>(db: &mut Database, command: &str, edit: F) -> Result<PathBuf, String>
where
    F: FnOnce(&mut forge_core::config::ProjectConfig),
{
    let Some(root) = db.config().project_root.clone() else {
        return Err(format!(
            "{} edits {} at the code repo root, and there is no git working tree \
             here to put it in. Run it from inside the repository.",
            command,
            forge_core::config::PROJECT_CONFIG_NAME
        ));
    };
    let path = forge_core::config::update_project(&root, edit).map_err(|e| e.to_string())?;
    // The database is holding a configuration resolved *before* that write, and
    // in `forgectl shell` the next command reads it. Re-resolving is how the answer
    // this process gives after a setter matches the answer the next process
    // would give — including the case where a `--trunk` on the command line
    // goes on out-voting the file that was just edited.
    let flags = flags_from(db.config());
    match forge_core::config::resolve_from_process(&flags) {
        Ok(config) => db.set_config(config),
        Err(e) => {
            return Err(format!(
                "{} was written, but re-reading it failed: {}",
                path.display(),
                e
            ));
        }
    }
    Ok(path)
}

/// Recover the flag layer from a configuration that has already been resolved.
///
/// A value stamped `Layer::Flag` *is* the flag that was passed, so the two
/// overrides `Overrides` carries can be read back off the result rather than
/// threaded through every command arm — the same trick `run_shell` uses to
/// re-inject `--trunk` into each line it parses.
fn flags_from(config: &forge_core::config::Config) -> forge_core::config::Overrides {
    use forge_core::config::Layer;
    forge_core::config::Overrides {
        trunk: match config.trunk.layer {
            Layer::Flag => Some(config.trunk.value.clone()),
            _ => None,
        },
        plan_path: match config.plan_path.layer {
            Layer::Flag => config.plan_path.value.clone(),
            _ => None,
        },
    }
}

/// What `forgectl backup` did: which branch it pushed, and how that went.
///
/// Split out from the command arm the same way `TreeReport` is, and for the
/// same reason: the arm used to end in `std::process::exit` on failure, which
/// would have taken the test harness down with it, so the tests drive this
/// instead and the arm is left with nothing but printing and the exit code.
/// The arm hands the code back now rather than exiting — see
/// [`edit_project_config`] for what an exiting arm does to an `forgectl shell`
/// session — but the split is what lets a failed push be tested at all.
pub struct BackupReport {
    branch: String,
    outcome: forge_git::PushOutcome,
    /// `release-tag-cadence`: how many `<group>/v*` tags went with trunk,
    /// or why they did not.
    tags: Option<Result<usize, String>>,
    /// A pending push record (from a merge that landed locally without
    /// pushing) was cleared by this push.
    cleared: bool,
}

impl BackupReport {
    /// The single line the command prints. A failed push repeats git's own
    /// words rather than summarising them — "push failed" alone leaves the
    /// operator to re-run git by hand just to find out why.
    pub fn message(&self) -> String {
        let tags = match &self.tags {
            Some(Ok(0)) | None => String::new(),
            Some(Ok(n)) => format!("; {n} release tag(s) pushed"),
            Some(Err(why)) => format!("; release tags not pushed: {why}"),
        };
        match &self.outcome {
            forge_git::PushOutcome::Pushed if self.cleared => {
                format!(
                    "pushed origin/{}; the pending push is cleared{tags}",
                    self.branch
                )
            }
            forge_git::PushOutcome::Pushed => format!("pushed origin/{}{tags}", self.branch),
            forge_git::PushOutcome::NoRemote => format!(
                "no 'origin' remote configured — nothing to push {} to",
                self.branch
            ),
            forge_git::PushOutcome::Failed(err) => {
                format!("push of {} to origin failed: {}", self.branch, err)
            }
            forge_git::PushOutcome::Unreachable(err) => {
                format!("push of {} failed — arbiter unreachable: {}", self.branch, err)
            }
            forge_git::PushOutcome::Stale(err) => {
                format!("push of {} rejected — trunk moved on arbiter: {}", self.branch, err)
            }
            // Worded as a refusal rather than a failure because git was never
            // run: the argument reaches `git push` in refspec position, where
            // a name like ':refs/heads/x' would delete that branch on the
            // remote and report success, so it is turned away first.
            forge_git::PushOutcome::InvalidBranch => format!(
                "'{}' is not a valid git branch name — nothing was pushed",
                self.branch
            ),
        }
    }

    /// 1, the ordinary failure code, for anything that left the branch
    /// unpushed. Missing remote included: pushing is the whole of this
    /// command's job, so having nowhere to push to is a failure of it, even
    /// though `merge-feature` reasonably treats the same outcome as a note.
    pub fn exit_code(&self) -> i32 {
        match self.outcome {
            forge_git::PushOutcome::Pushed => 0,
            _ => 1,
        }
    }
}

/// Push `branch`, or the configured trunk when no branch is named.
///
/// Resolving the trunk is deliberately this function's job rather than the
/// caller's: the point of the command is that a caller — a shell script, a
/// Claude Code command file — never has to know the trunk's name, ask for it,
/// or compose a push out of it.
pub fn backup(db: &Database, branch: Option<String>) -> BackupReport {
    let branch = branch.unwrap_or_else(|| db.effective_default_branch().to_string());
    let arbiter = db.config().arbiter.value.trim().to_string();
    let trunk = db.effective_default_branch();
    // Trunk pushes go to the arbiter when one is configured; other branches to origin.
    let outcome = if !arbiter.is_empty() && branch == trunk {
        if !forge_git::git_has_remote(&arbiter) {
            forge_git::PushOutcome::NoRemote
        } else {
            // Best-effort lease: use the remote-tracking tip as expected, if we have one.
            let expected = forge_git::run(
                "git",
                &["rev-parse", &format!("{}/{}", arbiter, trunk)],
            );
            if expected.exit_ok {
                forge_git::git_push_with_lease(&arbiter, &branch, expected.stdout.trim())
            } else {
                // No tracking branch yet — plain push to arbiter.
                let refspec = format!("refs/heads/{0}:refs/heads/{0}", branch);
                let push = forge_git::run("git", &["push", "-u", &arbiter, &refspec]);
                if push.exit_ok {
                    forge_git::PushOutcome::Pushed
                } else {
                    let msg = push.stderr.trim().to_string();
                    if forge_git::is_unreachable_error(&msg) {
                        forge_git::PushOutcome::Unreachable(msg)
                    } else {
                        forge_git::PushOutcome::Failed(msg)
                    }
                }
            }
        }
    } else {
        forge_git::git_push_to_origin(&branch)
    };
    // A pushed trunk settles a landing whose push was pending.
    let mut cleared = false;
    let mut tags = None;
    if matches!(outcome, forge_git::PushOutcome::Pushed) && branch == trunk {
        if let Some((pending_trunk, _, _)) = forge_git::pending_push() {
            if pending_trunk == branch {
                forge_git::clear_pending_push();
                cleared = true;
            }
        }
        // `release-tag-cadence`: trunk's release tags travel with trunk. A
        // tag cut by hand on a node whose flowd withholds the push credential
        // (AGENTS.md, "Cutting a release tag") reaches the remote here.
        let remote = if arbiter.is_empty() { "origin" } else { arbiter.as_str() };
        tags = Some(push_release_tags(remote, &branch));
    }
    BackupReport {
        branch,
        outcome,
        tags,
        cleared,
    }
}

/// Push every local `<group>/v*` tag reachable from `trunk` to `remote`,
/// each by its fully qualified refspec (never `--tags`, never a glob git
/// could read as something else). Returns how many were sent.
pub fn push_release_tags(remote: &str, trunk: &str) -> Result<usize, String> {
    let tags = crate::release_tags_on(trunk);
    if tags.is_empty() {
        return Ok(0);
    }
    let refspecs: Vec<String> = tags
        .iter()
        .map(|t| format!("refs/tags/{t}:refs/tags/{t}"))
        .collect();
    let mut args: Vec<&str> = vec!["push", remote];
    args.extend(refspecs.iter().map(String::as_str));
    let push = forge_git::run("git", &args);
    if push.exit_ok {
        Ok(tags.len())
    } else {
        Err(push.stderr.trim().to_string())
    }
}

