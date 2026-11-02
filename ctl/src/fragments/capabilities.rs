#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Capability {
    // Each variant's one-line description lives on `Capability::summary`, not
    // here, because that one is printed: keeping a second wording beside the
    // enum is how the printed descriptions drifted from the gate in the first
    // place. `capability_families!` is the list of what each covers.
    Spec,
    Plan,
    Replan,
    Gate,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Spec => "spec",
            Capability::Plan => "plan",
            Capability::Replan => "replan",
            Capability::Gate => "gate",
        }
    }

    /// The shape of what this capability covers, in one line, above the list
    /// of commands that make it up.
    ///
    /// Hand-written prose, and the only hand-written thing either capability
    /// surface prints about a family. Two rules keep it from drifting the way
    /// the sentences it replaced did. It names no command — naming them in
    /// prose is what let the old descriptions fall behind the gate, and
    /// `no_capability_summary_names_a_command` fails the build if one
    /// reappears here. And it has to cover every member of its family, since
    /// [`Capability::commands`] prints that list directly underneath: the
    /// `plan` line says "annotate" because `set-group-serialization-reason`
    /// is in that family, and the `replan` line says "revive" because
    /// `reopen` is in its own.
    pub fn summary(self) -> &'static str {
        match self {
            Capability::Spec => "edit the spec of work already in the plan",
            Capability::Plan => {
                "add features and groups, place them in the tree, and annotate them"
            }
            Capability::Replan => {
                "re-wire, unplace, delete or revive planned work, and force execution order"
            }
            Capability::Gate => {
                "declare test results, merge a feature into trunk, change the \
                 default branch, or overwrite the whole plan from a file"
            }
        }
    }

    /// Every command the gate assigns to this capability, spelled the way a
    /// caller types it.
    ///
    /// Generated from the same `capability_families!` declaration
    /// [`required_capability`] is generated from, so a command that changes
    /// family changes this list in the same commit. That covers the command
    /// names and which family each falls under, which is the part a reader
    /// turns into a command line; the sentence above the list is prose (see
    /// [`Capability::summary`]).
    pub fn commands(self) -> Vec<String> {
        commands_requiring(self)
    }

    pub fn parse(token: &str) -> Option<Capability> {
        match token {
            "spec" => Some(Capability::Spec),
            "plan" => Some(Capability::Plan),
            "replan" => Some(Capability::Replan),
            "gate" => Some(Capability::Gate),
            _ => None,
        }
    }
}

/// The capabilities granted when $FORGECTL_CAPS is unset. `replan` is
/// deliberately absent: reorganizing the plan is the thing that has to be
/// asked for.
pub const DEFAULT_CAPS: &[Capability] = &[Capability::Spec, Capability::Plan];

/// Every capability `$FORGECTL_CAPS` can still grant — `gate` is
/// deliberately absent (`flowd-gate-authority`): merge authority comes only
/// from flowd's own `/etc/flowd/policy.yaml` now, set by the operator, out
/// of band, and this environment variable can no longer touch it at all.
/// `FORGECTL_CAPS=all` grants exactly this set, never `gate` — see
/// [`parse_caps`].
pub const ALL_CAPS: &[Capability] = &[Capability::Spec, Capability::Plan, Capability::Replan];

/// Every capability family that exists, `gate` included — for
/// documentation/enumeration surfaces (`show-capabilities`,
/// `show-plan`'s footer) that still need to describe the whole boundary to a
/// reader, even though [`ALL_CAPS`] (what this environment variable can
/// actually grant) no longer lists `gate` at all.
pub const EVERY_FAMILY: &[Capability] = &[
    Capability::Spec,
    Capability::Plan,
    Capability::Replan,
    Capability::Gate,
];

/// The one-line explanation `parse_caps` gives when `gate` appears as a
/// token — printed instead of the generic "unknown capability" message so a
/// caller who remembers the old boundary is told what replaced it, not just
/// that the word no longer parses.
fn gate_token_retired_message() -> String {
    "FORGECTL_CAPS no longer recognizes 'gate' (exit 2): merge authority for set-ci, \
     merge-feature, set-default-branch and import moved behind flowd \
     (flowd-gate-authority). Ask the operator to add an entry to the policy.yaml beside \
     flowd's --config (`flowd --help` shows the default; docs/technical/daemon.md section 5.2) instead of setting this variable."
        .to_string()
}

/// Parse a $FORGECTL_CAPS value. `None` (variable unset) yields the default set.
/// Unknown tokens are reported so a typo like `re-plan` fails loudly instead of
/// silently granting nothing. `gate` is a special case of "unknown": it used
/// to parse, and `flowd-gate-authority` retired it on purpose, so it gets its
/// own message (see [`gate_token_retired_message`]) rather than being folded
/// into the generic unknown-token list.
pub fn parse_caps(raw: Option<&str>) -> Result<Vec<Capability>, String> {
    let raw = match raw {
        None => return Ok(DEFAULT_CAPS.to_vec()),
        Some(raw) => raw,
    };
    let mut caps = Vec::new();
    let mut unknown = Vec::new();
    for token in raw.split([',', ' ', '\t']).filter(|t| !t.is_empty()) {
        let token = token.trim().to_ascii_lowercase();
        if token == "all" {
            return Ok(ALL_CAPS.to_vec());
        }
        if token == "gate" {
            return Err(gate_token_retired_message());
        }
        match Capability::parse(&token) {
            Some(cap) => {
                if !caps.contains(&cap) {
                    caps.push(cap);
                }
            }
            None => unknown.push(token),
        }
    }
    if !unknown.is_empty() {
        return Err(format!(
            "FORGECTL_CAPS contains unknown capabilit{}: {} (known: spec, plan, replan, all)",
            if unknown.len() == 1 { "y" } else { "ies" },
            unknown.join(", "),
        ));
    }
    caps.sort();
    Ok(caps)
}

/// Declare which capability each subcommand needs — once, for everything that
/// depends on the answer.
///
/// Expands to [`required_capability`], the exhaustive match the gate consults,
/// and to `commands_requiring`, the command list `show-capabilities` and
/// `show-plan`'s footer print. Those descriptions used to be prose written out
/// beside this match, and they drifted from it: the footer said reshaping the
/// DAG "(dependencies, groups, bump)" needed `replan`, while
/// `group-add-feature` has been gated on `plan` — granted by default — since
/// the commit that introduced capabilities. `AGENTS.md` opens by telling every
/// agent to run `show-plan` before anything else, so the contradiction was
/// being read far more often than the gate was being hit. One declaration
/// removes the room for it.
///
/// Each arm matches `Commands::Foo { .. }` uniformly, whether or not `Foo`
/// actually has fields — deliberately, so a variant gaining or losing a field
/// never turns into a diff here. `unneeded_struct_pattern` disagrees for the
/// unit variants; overridden rather than fragmenting the style.
macro_rules! capability_families {
    ($($cap:expr => [$($variant:ident),* $(,)?],)*) => {
        /// The capability a command requires, or `None` if it is ungated.
        ///
        /// Ungated by design: every read-only query, and everything that
        /// records what git/CI/review actually did. Those describe reality;
        /// they don't reshape the plan, and gating them would only push agents
        /// into editing the DB by hand.
        #[allow(clippy::unneeded_struct_pattern)]
        pub fn required_capability(command: &Commands) -> Option<Capability> {
            match command {
                Commands::BuildOutput { .. } => None,
                Commands::FlakeAudit { command } => {
                    crate::cmd::flake_audit::required_capability(command)
                }
                Commands::Pr { command: pr_cmd } => match pr_cmd {
                    crate::PrCommands::List => None,
                    crate::PrCommands::Checks { .. } => None,
                    crate::PrCommands::Merge { .. } => Some(Capability::Gate),
                },
                $($(Commands::$variant { .. } => $cap,)*)*
            }
        }

        /// The commands `required_capability` answers `cap` for, in the order
        /// the declaration above lists them and spelled the way a caller types
        /// them.
        pub fn commands_requiring(cap: Capability) -> Vec<String> {
            let mut out = Vec::new();
            $(
                if $cap == Some(cap) {
                    $(out.push(kebab_case(stringify!($variant)));)*
                }
            )*
            out
        }
    };
}

capability_families! {
    // --- Re-wiring the DAG ---
    Some(Capability::Replan) => [
        AddDependency,
        RemoveDependency,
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
        // A rank reorders the plan the same way a bump does, so it is gated
        // the same way.
        SetPriorityRank,
        // A barrier is a scheduling gate: creating one and pointing a feature
        // at it re-decide what may run when, the same as `add-dependency`.
        // `show-barrier`/`list-barriers` are queries and stay ungated.
        AddBarrier,
        SetFeatureBarrier,
        RemoveFeatureBarrier,
        // `set-status` is safe to leave ungated because it is forward-only and
        // takes only `wontfix`: an agent may drop work from the plan, never put
        // it back. `reopen` is exactly that inverse — a decision a human made
        // not to do something, undone — so it is gated like every other verb
        // that returns work to the selectable set.
        Reopen,
        AdhocIntegrate,
        // Deleting a record is filed here and not under `plan` for the reason
        // the whole family exists: `plan` adds work and `replan` re-decides
        // what the ledger holds, and taking a feature out of it is the second.
        // The family already holds the other command that destroys a record
        // rather than unwiring one: `RemoveParallelGroup`, listed above, drops
        // a whole `ParallelGroup` and its `feature_ids`. So this sits with its
        // own kind, on the side of the line that has to be asked for.
        RemoveFeature,
    ],

    // --- Adding work to the plan ---
    //
    // Placing a feature in a group lives here, not above: putting new work
    // where it belongs is part of recording it, and an agent that cannot do it
    // leaves the work ungrouped, which sorts behind everything planned.
    Some(Capability::Plan) => [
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
    ],

    // --- Specifying work already in the plan ---
    //
    // `add-checklist-group`/`add-checklist-item` sit here rather than in the
    // ungated set below because they reshape the spec — a new obligation
    // exists that did not before — the same reason `set-criteria` (the field
    // they replace) and `set-test-plan` are `spec`. Completing, reopening and
    // attaching evidence are a different kind of act: an agent recording its
    // own account of progress against obligations that already exist, never
    // adding or removing one, so they are ungated instead — see the
    // "Ungated" block below for why that is the same reasoning `set-branch`
    // and the `sync-*` family get.
    Some(Capability::Spec) => [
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
    ],

    // --- Declaring a verdict binding, and acting on it ---
    //
    // A gate verdict is mutable, hand-settable state: `set-ci`
    // stamps it, `merge-feature` merges on the strength of it, and
    // `set-default-branch` changes which branch that verdict is even about.
    // None of the four reshapes the plan's DAG — that is what `plan` and
    // `replan` already cover — but every one of them lets a caller declare a
    // feature safe to ship, which is a stronger claim than recording what
    // git/CI actually did. `import --force` belongs beside them for the same
    // reason: it is not a read and not a record of reality either, it
    // replaces every feature and group in the store wholesale, which is a
    // strictly stronger rewrite than anything `replan` grants a name for.
    // Kept as its own family rather than folded into `replan` so that a
    // caller can be handed permission to reorder the DAG without also being
    // handed permission to declare something merge-safe, and the reverse.
    Some(Capability::Gate) => [
        SetCi,
        MergeFeature,
        // Declares a feature merged, the claim `merge-feature` makes, so
        // flowd's policy decides it the same way.
        AdoptMerged,
        ReleaseTag,
        SetDefaultBranch,
        Import,
    ],

    // --- Ungated ---
    //
    // Listed one by one rather than caught by a `_` arm on purpose: with a
    // catch-all, a newly added command silently defaults to ungated, and the
    // one command most likely to be added here is another way to reshape the
    // plan. Exhaustiveness turns that into a compile error, so the decision has
    // to be made rather than defaulted into.
    None => [
        // Reads one file and prints a diff. `--write` only creates a new path
        // and refuses to overwrite, so it never touches the plan or a workflow.
        WorkflowConvert,
        GhMap,
        SetStatus,
        SetBranch,
        ListFeatures,
        ShowFeature,
        // The two read subcommands that replaced the ten overlapping ones
        // (owner decision, 31 October 2026). `next --claim` records a claim,
        // a fact about who is working, and is ungated for the same reason
        // `select-next --claim` and `claim` are.
        Show,
        Next,
        // Recording an agent's or operator's own account of checklist
        // progress — not a reshaping of the spec, the same family
        // `set-branch` and `sync-*` are ungated for. Never wired into
        // merge-readiness, so there is nothing here for a capability to
        // protect: see `dag::check_merge_ready` and the defeat test
        // `defeat_checklist_completion_does_not_grant_merge_readiness`.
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
        // Read-only by construction: it has no `--apply`, returns a
        // non-dirty outcome on every path, and `--write-plan` writes a file
        // the caller names outside the store.
        MigrateGroups,
        ShowPlan,
        CheckMergeReady,
        CheckGroupComplete,
        ArchiveStatus,
        // Reading this node's own CI logs, and enforcing the operator's own
        // retention policy over them: neither reshapes the plan, and `ci prune`
        // is exactly the "recording what actually happened to the disk" case
        // the ungated set is for.
        Ci,
        // The host compile store: this node's own cache, never the plan.
        Cache,
        // The node OCI registry flowd hosts: asking flowd to fill pins its own
        // config already names. Nothing here reads or writes the plan.
        Registry,
        // Generating this node's own key and printing it: neither reshapes the
        // plan, and `node init` is the one command a caller holding no grant
        // at all has to be able to run — it is what gives that caller an
        // identity to be refused under.
        Node,
        // This node reporting its own protocol version to whoever asks: a
        // fact about this node, not a reshaping of the plan, same family as
        // `node init`/`node show` right above.
        PeerStatus,
        Peers,
        // Ungated because there is nothing for a capability to protect: it
        // never opens the plan store. The gate is checked before the store is
        // loaded and so before this command runs at all, which is the order
        // that lets it be ungated and stateless at the same time.
        CiExec,
        // The pull-scheduling queue and the worker that drains it
        // (`ci-worker-pull-loop`): coordination facts about who is running
        // what, in the same family as `Claim`/`Ci` just above — recording
        // and acting on operational reality, not reshaping the plan's DAG.
        CiEnqueue,
        CiWorker,
        // The forced-command entry point (`docs/technical/multimaster-forge.md`
        // §7): an admitted peer's forced ssh command *is* the gate, and it
        // reads no plan (the store it may touch is named by `--repo`, not
        // resolved from config) — the same reasoning `CiExec` is ungated for,
        // just above.
        GitServe,
        // Invoked by git itself during a merge, with git's own `%O %A %B %L
        // %P` argument contract, not a plan-shaping command a caller could
        // even name a capability for — same family as `GitServe`, and same
        // reason: intercepted before capability parsing runs at all (see
        // `run()`), so this arm is never actually reached, only required for
        // exhaustiveness.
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
        // Ungated for the same reason `select-next --claim` is: a claim is a
        // fact about who is working, not a reshaping of the plan, and the
        // caller told to record one is by definition the one holding no
        // capability grant worth the name. `lease-batch` claims every pick
        // in its wave rather than only the primary, but it is the same fact
        // recorded more than once, not a different kind of fact.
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
        ShowCapabilities,
        // Reads the trunk ref's committed policy and prints it: it never
        // opens a plan write path and declares nothing merge-safe.
        PinPolicy,
    ],
}

/// Lay a command list out as comma-separated lines no wider than `width`,
/// each indented by `indent` spaces.
///
/// The lists are long enough that a single line would wrap wherever the
/// reader's terminal happened to end, which is the one thing a list of names
/// somebody has to type must not do.
fn wrap_commands(items: &[String], indent: usize, width: usize) -> Vec<String> {
    let pad = " ".repeat(indent);
    let mut lines = Vec::new();
    let mut line = String::new();
    for (i, item) in items.iter().enumerate() {
        let piece = if i + 1 == items.len() {
            item.clone()
        } else {
            format!("{},", item)
        };
        if line.is_empty() {
            line = format!("{}{}", pad, piece);
        } else if line.chars().count() + 1 + piece.chars().count() > width {
            lines.push(std::mem::take(&mut line));
            line = format!("{}{}", pad, piece);
        } else {
            line.push(' ');
            line.push_str(&piece);
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// How `$FORGECTL_CAPS` was read, in the one wording both capability surfaces
/// use.
///
/// `show-capabilities` and `show-plan`'s footer are describing the same
/// environment variable in the same process; one function is what stops them
/// describing it differently.
fn caps_env_line(raw: Option<&str>) -> String {
    match raw {
        None => "FORGECTL_CAPS: unset (default grant)".to_string(),
        Some("") => "FORGECTL_CAPS: set but empty (no grants — read-only)".to_string(),
        Some(v) => format!("FORGECTL_CAPS: {}", v),
    }
}

/// `[yes]` or `[NO ]`: whether *this caller* holds `cap`, in the one marker
/// both capability surfaces use.
///
/// It reads the granted set, never `DEFAULT_CAPS`. The footer used to label
/// families "granted by default" / "withheld by default", which told a caller
/// running under an explicit `$FORGECTL_CAPS` about a grant it did not have.
fn held_marker(granted: &[Capability], cap: Capability) -> &'static str {
    if granted.contains(&cap) {
        "[yes]"
    } else {
        "[NO ]"
    }
}

/// The capability block `show-plan` prints at the end of its output, for the
/// grant `granted` describes.
///
/// Generated, not written here: the command names under each family and which
/// family each one falls under, from `capability_families!` by way of
/// [`Capability::commands`]; and each family's `[yes]`/`[NO ]` marker, from
/// `granted`. So the part a reader copies into a shell is the part the gate
/// itself produces, and a command that changes family changes this block in
/// the same commit.
///
/// Written here, and prose: the heading, the closing advice, and — via
/// [`Capability::summary`] — the one line above each command list. Those are
/// only as current as prose is, which is why the summary names no command and
/// a test enforces it.
///
/// What this replaced was a hand-written pair of lines that filed grouping
/// under `replan`, which the gate has never asked for it.
/// The marker printed for `gate`, in place of `held_marker`'s `[yes]`/`[NO ]`:
/// this environment variable can never grant it, so a `[NO ]` would read as
/// "ask for it the way you ask for `replan`", which is exactly the etiquette
/// `flowd-gate-authority` retired.
const GATE_MARKER: &str = "[pol]";

pub fn capability_footer_lines(granted: &[Capability], raw: Option<&str>) -> Vec<String> {
    let mut out = vec![format!("CAPABILITIES — {}", caps_env_line(raw))];
    for cap in EVERY_FAMILY {
        let marker = if *cap == Capability::Gate {
            GATE_MARKER.to_string()
        } else {
            held_marker(granted, *cap).to_string()
        };
        out.push(format!("  {:<7} {:<6}{}", cap.as_str(), marker, cap.summary()));
        out.extend(wrap_commands(&cap.commands(), 4, 88));
    }
    // Only when there is something to write up. Under `FORGECTL_CAPS=all`
    // there is no *local* family this caller cannot use, and advice about
    // handing refusals to the operator would be describing a refusal that
    // cannot happen — `gate` is never in `ALL_CAPS`, so this condition is
    // about spec/plan/replan alone, exactly as it always was.
    if ALL_CAPS.iter().any(|cap| !granted.contains(cap)) {
        out.push(
            "  A family marked [NO ] refuses this caller: write those commands up and hand"
                .to_string(),
        );
        out.push("  them to the operator rather than self-granting.".to_string());
    }
    out.push(format!(
        "  {} gate is never granted by $FORGECTL_CAPS (not even 'all') — flowd checks",
        GATE_MARKER
    ));
    out.push(
        "  the policy.yaml beside its --config (`flowd --help` shows the default)\n  \
         on every request. Ask the operator to add an entry there."
            .to_string(),
    );
    out
}

/// The capability footer for the grant this process is actually running under.
///
/// The granted set is read from the environment here rather than threaded down
/// through `execute_command`, for the reason [`show_capabilities`] gives: the
/// value lives in the environment, nothing this process does can change it,
/// and every printer of it therefore answers from its own read.
fn capability_footer() -> Vec<String> {
    let raw = std::env::var("FORGECTL_CAPS").ok();
    match parse_caps(raw.as_deref()) {
        Ok(granted) => capability_footer_lines(&granted, raw.as_deref()),
        // Neither path that reaches `show-plan` gets here today: `run` runs
        // this same parse before it looks at the command and exits 2 on an
        // error, and `run_shell` is handed the set `run` already parsed. Kept
        // as a printable line rather than a panic, and reporting the reason
        // beats reporting a grant computed from a value that did not parse.
        Err(e) => vec![format!("CAPABILITIES — {}", e)],
    }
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

/// Check `command` against the caller's capabilities. Returns the refusal
/// message to print when it is not permitted.
///
/// For the `gate` family this always refuses, whatever `granted` holds:
/// `flowd-gate-authority` moved gate authority entirely behind flowd's own
/// `/etc/flowd/policy.yaml`, so `$FORGECTL_CAPS` — the only thing `granted`
/// can ever reflect — is never sufficient on its own, by construction
/// (`parse_caps` cannot even produce a `granted` containing `Capability::Gate`
/// any more). The real dispatch path for a gate-family command
/// (`run`/`run_shell`, `src/fragments/runtime.rs`) does not call this
/// function at all for one: it goes straight to `crate::gate`'s flowd round
/// trip instead, so a local grant can never be the thing that decides
/// whether a gate action happens. This function still answers the question
/// "would `$FORGECTL_CAPS` grant this?" correctly for the surfaces that
/// describe the boundary to a reader (`show-capabilities`, `show-plan`'s
/// footer, and this file's own tests) — and per `daemon.md` section 10, its
/// message names `/etc/flowd/policy.yaml` instead of `FORGECTL_CAPS=`.
pub fn check_capability(
    command: &Commands,
    granted: &[Capability],
    agent: Option<&str>,
) -> Result<(), String> {
    let required = match required_capability(command) {
        None => return Ok(()),
        Some(cap) => cap,
    };
    if required == Capability::Gate {
        let caller = match agent {
            Some(name) if !name.is_empty() => format!("agent '{}'", name),
            _ => "a caller that supplied no identity".to_string(),
        };
        return Err(format!(
            "error: '{}' is governed by flowd's own policy, not $FORGECTL_CAPS\n  caller: {}\n  \
             flowd checks the policy.yaml beside flowd's --config (`flowd --help` shows the default) \
             on every request; ask the operator to add an entry there (docs/technical/daemon.md section 5.2)",
            command_name(command),
            caller,
        ));
    }
    if granted.contains(&required) {
        return Ok(());
    }
    let granted_list = if granted.is_empty() {
        "none".to_string()
    } else {
        granted
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    // Named without saying which layer named it. The agent id is
    // `<node-id>/<agent-name>` (§7) and the name half can come from
    // `$FORGECTL_AGENT`, from a global `agent_name:`, or from this process's
    // generated nonce — this function is handed the resolved string and cannot
    // tell those apart, so it does not claim to. `forgectl show-capabilities`
    // prints the same id, and `forgectl node show` is where the layers are named.
    let caller = match agent {
        Some(name) if !name.is_empty() => format!("agent '{}'", name),
        _ => "a caller that supplied no identity".to_string(),
    };
    let grant_value = {
        let mut all: Vec<&str> = granted.iter().map(|c| c.as_str()).collect();
        all.push(required.as_str());
        all.join(",")
    };
    Err(format!(
        "error: '{}' requires the '{}' capability\n  caller: {}\n  granted: {}\n  grant with: FORGECTL_CAPS={} <command>",
        command_name(command),
        required.as_str(),
        caller,
        granted_list,
        grant_value,
    ))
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

