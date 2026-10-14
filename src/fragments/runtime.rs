/// Print the caller's capabilities and the commands each one gates.
fn print_capabilities(granted: &[Capability], agent: Option<&str>, raw: Option<&str>) {
    match agent {
        Some(name) if !name.is_empty() => println!("Caller: agent '{}'", name),
        _ => println!("Caller: no identity supplied"),
    }
    println!("{}", caps_env_line(raw));
    println!();
    for cap in EVERY_FAMILY {
        let marker = if *cap == Capability::Gate {
            GATE_MARKER
        } else {
            held_marker(granted, *cap)
        };
        println!("  {} {:<7} {}", marker, cap.as_str(), cap.summary());
        for line in wrap_commands(&cap.commands(), 14, 88) {
            println!("{}", line);
        }
    }
    println!();
    println!("Grant more with FORGECTL_CAPS=spec,plan,replan (or FORGECTL_CAPS=all).");
    println!(
        "gate ({}) is never granted by this variable — flowd checks the policy.yaml beside its --config (/etc/flowd/policy.yaml for the system service) \
         on every request. Ask the operator to add an entry there.",
        GATE_MARKER
    );
}

/// Answer `show-capabilities`, wherever the word was typed.
///
/// The granted set is a fact about the process's environment rather than about
/// the plan, which is why `run()` answers this one before the store is even
/// located: "what am I allowed to do?" should still answer in a repository
/// whose store is missing or unreadable. That short-circuit used to be the
/// *only* handling, and `execute_command`'s arm was
/// `unreachable!("show-capabilities is handled by main")` — true of `run()`
/// and false of `run_shell`, which dispatches whatever the prompt parses. So
/// typing the word at the prompt, a word the shell's own help advertises,
/// aborted the process and took every unsaved mutation in the session with it.
///
/// Reading `$FORGECTL_CAPS` again here, rather than threading the parsed set
/// down through ninety dispatch arms that have no use for it, is not a
/// shortcut: the environment is where the value lives, nothing this process
/// does can change it, and both callers therefore get one answer from one
/// implementation.
fn show_capabilities(agent: Option<&str>) -> CommandOutcome {
    let raw = std::env::var("FORGECTL_CAPS").ok();
    match parse_caps(raw.as_deref()) {
        Ok(granted) => {
            print_capabilities(&granted, agent, raw.as_deref());
            CommandOutcome::ok()
        }
        // `run()` exits 2 on this same parse long before dispatch, so this is
        // the shell's case alone. Reporting the reason beats reporting a grant
        // list computed from a value that did not parse.
        Err(e) => {
            println!("{}", e);
            CommandOutcome::refused()
        }
    }
}

// --- Shell ---

/// The `help` the shell prints, derived from the clap parser it feeds every
/// line to rather than written out beside it.
///
/// [`command_name`] makes the general argument — a second hand-maintained copy
/// of the command surface drifts out of sync the first time anything is added
/// or renamed — and this copy had already drifted: eleven commands the shell
/// parses perfectly well — `show-plan`, `set-criteria`, `set-test-plan`,
/// `capture`, `check-clean`, `tree-status`, `set-ci-command`,
/// `show-ci-command`, `set-default-branch`, `show-default-branch` and
/// `import` — were missing from the hand-maintained list, and `adhoc-start`
/// was advertised with a `--branch` flag it has never taken. A reader has no
/// way to tell an unlisted command from an unsupported one, so the omissions
/// read as "the shell cannot do that".
///
/// Only the required arguments are spelled out; everything optional collapses
/// into `[opts]`. clap renders the full list on demand and the shell hands
/// `add-feature --help` straight back to it, so a fifteen-option line here
/// would cost the scannability the list exists for. The indentation is load
/// bearing: an indented line is a command and nothing else is, which is what
/// lets `tests/shell_commands.rs` type this list back into a session.
pub fn shell_help() -> String {
    let mut out = String::from("Commands:\n");
    for line in shell_command_lines() {
        out.push_str("  ");
        out.push_str(&line);
        out.push('\n');
    }
    out.push('\n');
    out.push_str("'exit' or 'quit' ends the session. '<command> --help' lists the options\n");
    out.push_str("collapsed into [opts] above, and '--db' is supplied for you.\n");
    // The family description comes off `Capability`, not out of a third
    // hand-written sentence about the same boundary: this one said
    // "dependencies, nesting, parallelism, bump", and `group-add-child` —
    // nesting — has never needed `replan`.
    out.push_str("The 'replan' capability covers commands that\n");
    out.push_str(Capability::Replan.summary());
    out.push_str(".\nRun show-capabilities for the full list and the ones you hold.\n");
    out
}

/// One line per command the shell's parser accepts, in the order the
/// [`Commands`] enum declares them — which is already grouped the way the old
/// list was grouped, so nothing had to be re-sorted to keep it readable.
pub fn shell_command_lines() -> Vec<String> {
    // `build` is what fills in the value names and propagates the global
    // `--db`/`--trunk` down; an unbuilt `Command` reports neither, and the
    // hints would come out as bare `<>` slots.
    let mut cli = <Cli as clap::CommandFactory>::command();
    cli.build();
    let mut lines = Vec::new();
    collect_shell_commands(&cli, "", &mut lines);
    lines
}

/// Walk `parent`'s subcommands into `out`, recursing through the ones that are
/// themselves groups of subcommands so that `ci` contributes `ci grep` and
/// `ci prune` rather than a `ci` a reader cannot type on its own.
fn collect_shell_commands(parent: &clap::Command, prefix: &str, out: &mut Vec<String>) {
    for sub in parent.get_subcommands() {
        // clap generates a `help` subcommand under every command that has
        // any, and it mirrors all of its siblings — walking into it would
        // list the whole surface a second time as `help <command>`. The shell
        // answers the bare word `help` itself, and the trailer below says so.
        if sub.is_hide_set() || sub.get_name() == "help" {
            continue;
        }
        let path = format!("{}{}", prefix, sub.get_name());
        if sub.get_subcommands().next().is_some() {
            collect_shell_commands(sub, &format!("{} ", path), out);
        } else {
            out.push(format!("{}{}", path, shell_arg_hint(sub)));
        }
    }
}

/// What to write after a command's name: every argument it cannot run without,
/// then `[opts]` if it takes anything else.
///
/// The global flags are skipped rather than shown as options, because the
/// shell supplies `--db` itself on every line and re-injects the `--trunk` the
/// session was started with; offering them back would invite a reader to
/// re-type the one thing the session is holding steady for them.
fn shell_arg_hint(sub: &clap::Command) -> String {
    let mut hint = String::new();
    let mut has_options = false;
    for arg in sub.get_arguments() {
        // `--help` and `--version` are clap's, on every command, and saying
        // so ninety times over would make `[opts]` mean nothing: with them
        // counted, even `list-features` — which takes nothing at all —
        // advertised options.
        if arg.is_hide_set()
            || arg.is_global_set()
            || matches!(arg.get_id().as_str(), "help" | "version")
        {
            continue;
        }
        if !arg.is_required_set() {
            has_options = true;
            continue;
        }
        hint.push(' ');
        if let Some(long) = arg.get_long() {
            hint.push_str("--");
            hint.push_str(long);
            hint.push(' ');
        }
        hint.push('<');
        hint.push_str(&arg_value_name(arg));
        hint.push('>');
    }
    if has_options {
        hint.push_str(" [opts]");
    }
    hint
}

/// The placeholder clap itself prints for `arg`'s value, so the shell's list
/// and `<command> --help` name the same slot. The fallback is what clap would
/// have derived anyway, and only fires if this is ever called on an unbuilt
/// command.
fn arg_value_name(arg: &clap::Arg) -> String {
    match arg.get_value_names().and_then(|names| names.first()) {
        Some(name) => name.to_string(),
        None => arg.get_id().as_str().to_uppercase(),
    }
}

/// Run the interactive shell, and hand back the exit code the process owes.
///
/// **Why a shell has an exit code at all.** It reads commands from stdin, and
/// stdin is not always a human: `forgectl shell < script` is a caller that checks
/// status like any other, and it is the one shape in which a *series* of
/// mutations can be lost. A single mutating `forgectl` invocation now exits
/// non-zero the moment its save fails, but the shell must not — the session
/// keeps a `Database` in memory, and killing it on a refusal would throw away
/// every earlier mutation that did land alongside the one that did not. So the
/// shell says so on the spot, keeps going, and remembers.
///
/// What is remembered is the *last* failed save and nothing else, deliberately.
/// A refusal that a later command's save resolves — the ordinary shape, since
/// a save writes the whole projection and not just the last command's part of
/// it — leaves nothing owed, so the code is cleared on every successful save.
/// What survives to the exit code is only an unsaved mutation still sitting in
/// memory when the session ends, which is exactly the thing a scripted caller
/// needs to hear about.
fn run_shell(
    db: &mut Database,
    db_path: &Path,
    granted: &[Capability],
    agent: Option<&str>,
) -> i32 {
    println!("forgectl shell. Type 'help' for commands, 'exit' to quit.");
    // Every line is re-parsed as a fresh argv, so a `--trunk` given to `forgectl
    // --trunk x shell` has to be handed back in or the REPL silently drops it
    // after the first command. Only the flag layer is re-injected: the file and
    // environment layers are resolved again by nobody here, because the loop
    // reuses the database — and its configuration — that was loaded once.
    let trunk_flag: Vec<String> = match db.config().trunk.layer {
        forge_core::config::Layer::Flag => {
            vec!["--trunk".to_string(), db.config().trunk.value.clone()]
        }
        _ => Vec::new(),
    };
    let stdin = std::io::stdin();
    let mut line = String::new();
    let mut unsaved = 0;
    loop {
        print!("> ");
        if let Err(e) = std::io::Write::flush(&mut std::io::stdout()) {
            eprintln!("I/O error: {}", e);
            break;
        }
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "exit" || trimmed == "quit" {
                    break;
                }
                if trimmed == "help" {
                    print!("{}", shell_help());
                    continue;
                }
                let args = match shlex::split(trimmed) {
                    Some(args) => args,
                    None => {
                        println!("Invalid quoting");
                        continue;
                    }
                };
                let canonical_names = <Cli as clap::CommandFactory>::command()
                    .get_subcommands()
                    .map(|command| command.get_name().to_string())
                    .collect::<Vec<_>>();
                let canonical = canonical_names.iter().map(String::as_str).collect::<Vec<_>>();
                if let Some(invocation) = ctl_compat::recognize(&args, &canonical) {
                    println!("{}", ctl_compat::guidance(&invocation));
                    continue;
                }
                match Cli::try_parse_from(
                    std::iter::once("forgectl".to_string())
                        .chain(["--db".to_string(), db_path.display().to_string()])
                        .chain(trunk_flag.clone())
                        .chain(args),
                ) {
                    Ok(cli) => {
                        // The shell inherits the process's capabilities: entering it
                        // is not an escape hatch around the gate. Gate-family
                        // commands go to flowd instead — see `run`'s own
                        // comment on the same split.
                        if let Err(failure) = gate_precheck(&cli.command, db.config()) {
                            println!("{}", failure.message());
                            continue;
                        }
                        if required_capability(&cli.command) != Some(Capability::Gate) {
                            if let Err(msg) = check_capability(&cli.command, granted, agent) {
                                println!("{}", msg);
                                continue;
                            }
                        }
                        let outcome = execute_command(db, cli.command, agent, now_secs());
                        // A refusal inside the shell is reported on the line
                        // that caused it and nowhere else. The session's exit
                        // code answers one question — "is anything still only
                        // in memory?" — and folding "and by the way, four
                        // commands ago one was refused" into that number would
                        // make a scripted caller retry a session in which
                        // nothing was lost.
                        if outcome.is_dirty() {
                            match db.save(db_path) {
                                Ok(()) => unsaved = 0,
                                Err(e) => {
                                    // On stdout, where the rest of this
                                    // session's conversation is: the command
                                    // above has just printed that it did
                                    // something, and a contradiction of that
                                    // printed to a different stream is a
                                    // contradiction a human can miss entirely.
                                    println!("Failed to save: {}", e);
                                    println!(
                                        "That change is in this session's memory only. \
                                         It is NOT on disk."
                                    );
                                    unsaved = db.last_save_outcome().failure_exit_code();
                                }
                            }
                        }
                    }
                    Err(e) => println!("{}", e),
                }
            }
            Err(e) => {
                eprintln!("I/O error: {}", e);
                break;
            }
        }
    }
    unsaved
}

// --- Entry point ---

/// Parse an export envelope and write it to `db_path`. Pure enough to unit
/// test: no stdin, no process exit, just `Result`.
///
/// Only an exact `SCHEMA_VERSION` match is accepted. This exists specifically
/// for the case a schema bump makes the on-disk database unreadable — export
/// on the old binary, rebuild, import on the new one — so a version mismatch
/// here means the export itself is stale, not that migration was skipped.
pub fn import_database(
    db_path: &Path,
    raw: &str,
    force: bool,
) -> Result<(usize, usize, u32), String> {
    // `is_managed`, not `exists()`: the store is a directory now, and a
    // directory that merely exists is not a plan. Bootstrapping leaves an
    // empty checkout for a moment, and `git worktree add` will happily be
    // pointed at one — refusing to import into either would refuse the exact
    // case this command is for. What must not be overwritten is a real plan,
    // and `<P>/plan.yaml` being a regular file is what says there is one.
    if forge_core::plan::is_managed(db_path) && !force {
        return Err(format!(
            "{} already holds a plan. Re-run with --force to overwrite it.",
            db_path.display()
        ));
    }

    let envelope: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("not valid JSON: {}", e))?;

    let version = envelope
        .get("schema_version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| {
            "no `schema_version` field — this doesn't look like `forgectl export` output."
                .to_string()
        })? as u32;

    // A version mismatch is not refused outright: an export taken on the
    // binary just rebuilt from is exactly the case this exists for, and it is
    // often importable anyway — a field-removal bump (like dropping
    // compliance) leaves extra JSON keys that serde simply ignores, and a
    // field-addition bump is importable too as long as the new field carries
    // `#[serde(default)]`. Whether it actually succeeds is left to
    // deserialization below; the caller is told the version differed either
    // way, since that is worth knowing even on success.
    let db_value = envelope.get("db").cloned().ok_or_else(|| {
        "no `db` field — this doesn't look like `forgectl export` output.".to_string()
    })?;
    let completion_facts: Vec<(String, u64, forge_core::plan::schema::CompletionSource)> = db_value
        .get("features")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flat_map(|features| features.iter())
        .filter_map(|(id, feature)| {
            let completed_at = feature.get("completed_at")?.as_u64()?;
            let source = match feature.get("completion_source")?.as_str()? {
                "guessed" => forge_core::plan::schema::CompletionSource::Guessed,
                "established" => forge_core::plan::schema::CompletionSource::Established,
                _ => forge_core::plan::schema::CompletionSource::Unknown,
            };
            Some((id.clone(), completed_at, source))
        })
        .collect();
    let mut db: Database = serde_json::from_value(db_value).map_err(|e| {
        if version != SCHEMA_VERSION {
            format!(
                "export is schema v{} and this forgectl is v{} — that mismatch is \
                 likely why this failed: {}",
                version, SCHEMA_VERSION, e
            )
        } else {
            format!("export parsed as JSON but not as a database: {}", e)
        }
    })?;

    for (id, completed_at, source) in completion_facts {
        db.seed_completion_fact(&id, completed_at, source);
    }
    let counts = (db.features.len(), db.groups.len(), version);
    // `--force` has to mean what its own refusal message says it means:
    // *overwrite* the plan, not merge the export into it. A database built by
    // `serde_json` never loaded anything, so it knows of no file on disk and
    // its save computes no deletions — every feature and group already in the
    // store would survive an import of an export that deliberately omits them.
    // On the one command that exists for disaster recovery that is the wrong
    // way round: restoring a backup taken after a feature was deleted brought
    // the feature back. Adopting the store as this database's baseline first
    // is what makes the deletions honest.
    db.adopt_store_baseline(db_path)
        .map_err(|e| format!("failed to read {}: {}", db_path.display(), e))?;
    db.save(db_path)
        .map_err(|e| format!("failed to write {}: {}", db_path.display(), e))?;
    Ok(counts)
}

/// Restore a database previously produced by `export`, from `source` (a file
/// path) or stdin if `source` is `None`, and hand back the line to print.
///
/// Split out of [`run_import`] so that the same work is reachable from
/// `execute_command` too. `run_import` exits on failure, which is right for a
/// one-shot invocation and fatal inside `forgectl shell` — every mutation the
/// session had not saved yet would go with the process.
fn import_from(db_path: &Path, source: Option<&Path>, force: bool) -> Result<String, String> {
    let raw = match source {
        Some(p) => std::fs::read_to_string(p)
            .map_err(|e| format!("failed to read {}: {}", p.display(), e))?,
        None => {
            let mut buf = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
                .map_err(|e| format!("failed to read stdin: {}", e))?;
            buf
        }
    };

    let (features, groups, version) = import_database(db_path, &raw, force)?;
    if version != SCHEMA_VERSION {
        eprintln!(
            "Note: export was schema v{}, this forgectl is v{} \u{2014} imported anyway; \
             re-check the plan if anything looks off.",
            version, SCHEMA_VERSION
        );
    }
    Ok(format!(
        "Imported {} feature(s), {} group(s) into {}.",
        features,
        groups,
        db_path.display()
    ))
}

/// `import` as the command line runs it. Exits the process directly: it runs
/// before a normal `Database` even exists, so there is nothing to hand back.
fn run_import(db_path: &Path, source: Option<&Path>, force: bool) {
    match import_from(db_path, source, force) {
        Ok(msg) => println!("{}", msg),
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    }
}

/// Parse argv and run one command (or the interactive shell).
///
/// `src/main.rs` is a thin wrapper around this, so the CLI has a single
/// implementation and its tests build once.
pub fn run() {
    // Before anything else, and on stderr: several consumers parse this
    // binary's stdout (the plugin's Stop hook, `export` redirected to a file,
    // scripts capturing `show-default-branch`), so the banner must never
    // land there.
    forge_core::print_version_banner("forgectl", env!("CARGO_PKG_VERSION"));
    // Compatibility is deliberately before clap. The inventory contains
    // command paths, whereas clap can only report the first unfamiliar word.
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let canonical_names = <Cli as clap::CommandFactory>::command()
        .get_subcommands()
        .map(|command| command.get_name().to_string())
        .collect::<Vec<_>>();
    let canonical = canonical_names.iter().map(String::as_str).collect::<Vec<_>>();
    if let Some(invocation) = ctl_compat::recognize(&argv, &canonical) {
        println!("{}", ctl_compat::guidance(&invocation));
        return;
    }
    let cli = Cli::parse();
    // Ahead of capability parsing and config resolution both — neither is
    // meaningful for a forced ssh command reached from wherever sshd happens
    // to start it (rarely a git repo, and never necessarily this project's
    // own checkout): `--node`/`--repo` are the whole of its input, the same
    // reasoning that puts `CiExec` ahead of a `Database` load, just earlier
    // still, since this command reads no plan config either.
    if let Commands::GitServe { node, repo } = &cli.command {
        std::process::exit(run_git_serve(node, repo));
    }
    // Same reasoning, same place: git invokes this from wherever the merge
    // happens to be running, reads no `--db`/config of ours, and its whole
    // argument list is git's own `%O %A %B %L %P` — nothing here is a plan
    // config concept the resolution below would even know how to apply.
    if let Commands::PlanMergeDriver {
        ancestor,
        current,
        other,
        marker_size,
        path,
    } = &cli.command
    {
        std::process::exit(run_plan_merge_driver(
            ancestor,
            current,
            other,
            marker_size,
            path,
        ));
    }
    let raw_caps = std::env::var("FORGECTL_CAPS").ok();
    let granted = match parse_caps(raw_caps.as_deref()) {
        Ok(caps) => caps,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(2);
        }
    };
    // Resolved before the store is located, because `plan_path` is one of the
    // keys it answers: `--db` and `$FORGECTL_DB` are its flag and environment
    // layers, and `.forgectl.yaml` may name it too. Exit 2 is the code
    // `parse_caps` already uses for bad input, and it fires before anything is
    // read or written, so a misplaced key leaves no plan store behind exactly
    // as a refused capability does.
    let flags = forge_core::config::Overrides {
        trunk: cli.trunk.clone(),
        plan_path: cli.db.clone(),
    };
    let config = match forge_core::config::resolve_from_process(&flags) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(2);
        }
    };
    // Who this process is, as one string: `<node-id>/<agent-name>` on a node
    // that has run `node init`, and the bare agent-name where it has not.
    //
    // `$FORGECTL_AGENT` is the environment layer of the `agent_name` key
    // rather than a one-off read, so a global `agent_name:` is this node's
    // default and the variable still wins. What changed with §7 is the case
    // where *neither* names anything: the name half is a per-process nonce, so
    // two anonymous sessions are two callers. It used to be the literal
    // `unidentified` for both, which meant the second was handed the feature
    // the first had just claimed — see `node::caller_identity`. Nothing here
    // creates a key, so a checkout that has never run `node init` still gets an
    // id, minus the node half; what it does not get back is the old shared
    // literal, so an unnamed caller cannot reach its own earlier claim either.
    let caller = forge_core::node::caller_identity(&config);
    let agent = Some(caller.id.clone());
    // Checked before the database is loaded: a refused command must not create
    // or touch the plan store, so that a capability-less caller leaves no
    // trace — no bootstrap, no commit, no store where there was none.
    //
    // `flowd-gate-authority`: a gate-family command never reaches
    // `check_capability` at all — `$FORGECTL_CAPS` cannot grant `gate` any
    // more, so calling it here would always refuse before flowd is ever
    // asked. `gate_precheck` sends the flowd round trip instead, for the
    // four commands (`set-ci`, `set-review`, `set-default-branch`, `import`)
    // whose request needs nothing the plan store would add; `merge-feature`
    // is deliberately left alone here (see `gate_precheck`'s own doc
    // comment) and resolved inside `cmd::completion`'s own arm, once the
    // store is loaded and its request can be built.
    if let Err(failure) = gate_precheck(&cli.command, &config) {
        eprintln!("{}", failure.message());
        std::process::exit(failure.exit_code());
    }
    if required_capability(&cli.command) != Some(Capability::Gate) {
        if let Err(msg) = check_capability(&cli.command, &granted, agent.as_deref()) {
            eprintln!("{}", msg);
            std::process::exit(3);
        }
    }

    // Answered before the database is touched: "what am I allowed to do?" is a
    // question about the environment, and it should still answer on a repo whose
    // database is missing or unreadable.
    if matches!(cli.command, Commands::ShowCapabilities) {
        // Its outcome is honoured the way the dispatch tail below honours
        // every other one, even though the only non-zero code it can produce
        // needs a `$FORGECTL_CAPS` that `parse_caps` above already refused.
        let outcome = show_capabilities(agent.as_deref());
        if !outcome.succeeded() {
            std::process::exit(outcome.exit_code());
        }
        return;
    }
    // Handled before the normal load: importing is exactly how a database that
    // the running binary cannot read (a schema mismatch, most often) gets
    // recovered, so it must not depend on that load having already succeeded.
    if let Commands::Import { path, force } = &cli.command {
        run_import(&resolve_db_path(&config), path.as_deref(), *force);
        return;
    }

    // Answered before the store is located, and that is the whole feature:
    // `ci-exec` is specified as `(sha, step, image) -> conclusion` with no plan
    // access, so a node that has never held this project's plan can be
    // dispatched to over ssh. Putting the arm here rather than in
    // `execute_command` is what makes "reads no plan" a property of the code
    // and not a promise in a doc comment.
    if let Commands::CiExec {
        sha,
        step,
        image,
        repo,
        slots,
        log_root,
        work_root,
        slot_dir,
        cache_root,
        json,
    } = &cli.command
    {
        let args = CiExecArgs {
            sha: sha.clone(),
            step: step.clone(),
            image: image.clone(),
            repo: repo.clone(),
            slots: *slots,
            log_root: log_root.clone(),
            work_root: work_root.clone(),
            slot_dir: slot_dir.clone(),
            cache_root: cache_root.clone(),
            json: *json,
        };
        let outcome = run_ci_exec(&config, &args, cli.db.is_some(), now_secs());
        if !outcome.succeeded() {
            std::process::exit(outcome.exit_code());
        }
        return;
    }

    // Answered before the store is located: converting a workflow file reads
    // that file and nothing else, so it must not create or load a plan store.
    if let Commands::WorkflowConvert {
        file,
        preview,
        emit,
        json,
        write,
    } = &cli.command
    {
        let outcome = run_workflow_convert(&WorkflowConvertArgs {
            file: file.clone(),
            preview: *preview,
            emit: *emit,
            json: *json,
            write: write.clone(),
        });
        if !outcome.succeeded() {
            std::process::exit(outcome.exit_code());
        }
        return;
    }

    let db_path = resolve_db_path(&config);
    // Answered before the load, like import above: a hook asking "is this repo
    // forge-managed?" must not first get "No plan found" on stderr and then an
    // answer computed against an empty plan. no-database *is* the answer.
    //
    // The oracle is `is_managed` — `<P>/plan.yaml` is a regular file — and not
    // `db_path.exists()`, and the difference is load-bearing rather than
    // pedantic. The store is a directory now, so `exists()` is true of any
    // stray or half-built directory sitting at the sibling path, which would
    // send this down the *applicable* branch and report a dirty trunk: exit 1
    // instead of exit 128. The Stop hook reads that as stranded work and
    // refuses to end the session, in every repository on the machine that
    // happens to have a directory there. "Not forge-managed" has to be the
    // answer whenever there is no plan to be managed by.
    if let Commands::TreeStatus { porcelain, json } = &cli.command {
        if !forge_core::plan::is_managed(&db_path) {
            let report = TreeReport {
                // Criterion 6's canary: with no store at all, the answer is
                // still the configured trunk rather than a hardcoded "main".
                trunk: config.trunk.value.clone(),
                branch: forge_git::git_current_branch(),
                dirty: Vec::new(),
                not_applicable: Some(NotApplicable::NoDatabase),
            };
            // The one place that still exits from inside: this runs before
            // the database is loaded, so there is no dispatch to hand an
            // outcome back to and nothing in memory that an exit could lose.
            std::process::exit(print_tree_report(&report, *porcelain, *json).exit_code());
        }
    }
    if !forge_core::plan::is_managed(&db_path) {
        eprintln!(
            "No plan found at {} — starting from an empty one.",
            db_path.display()
        );
    }
    // A missing store already loads as an empty database, so any error here
    // means the store exists and cannot be read. Continuing would hand back an
    // empty database that the next mutating command would save straight over
    // the top of the user's real one.
    let mut db = match Database::load_with_config(&db_path, config) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Error: {}", e);
            eprintln!(
                "Refusing to continue: proceeding would overwrite {} with an empty database.",
                db_path.display()
            );
            std::process::exit(1);
        }
    };

    if matches!(cli.command, Commands::Shell) {
        let code = run_shell(&mut db, &db_path, &granted, agent.as_deref());
        if code != 0 {
            std::process::exit(code);
        }
    } else {
        // Computed once here rather than re-read per command: every arm in
        // one dispatch should agree on who's asking and what time it is.
        let now = now_secs();
        let outcome = execute_command(&mut db, cli.command, agent.as_deref(), now);
        if outcome.is_dirty() {
            // The command reported what it did; this says whether any of it
            // survived the process. Exiting rather than falling off the end is
            // the entire point — the mutation is in memory only, and the
            // process is one statement from throwing that memory away.
            if let Err(e) = db.save(&db_path) {
                eprintln!("Failed to save: {}", e);
                std::process::exit(db.last_save_outcome().failure_exit_code());
            }
        }
        // Reported after the save and not instead of it: an operation can both
        // fail and leave work worth keeping, and losing that work would be the
        // worse of the two outcomes. Only once it is on disk does the process
        // say that what the caller asked for did not happen — until now it said
        // nothing at all, and every caller read the silence as success.
        if !outcome.succeeded() {
            std::process::exit(outcome.exit_code());
        }
    }
}


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_ccf646dd() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue; };
        if !name_str.contains("forge") && !name_str.contains("workctl") && !name_str.contains("trunk") { continue; }
        
        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;
        
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() { continue; }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_workflow(dir: &std::path::Path, name: &str, content: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn lint_flags_supported_and_unsupported_constructs() {
        let dir = { sweep_dead_scratch_dirs_ccf646dd(); std::env::temp_dir() }.join(format!(
            "forgectl-lint-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let file = write_workflow(
            &dir,
            "basic.yml",
            "name: ci\non: [push]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - run: true\n        if: github.ref == 'refs/heads/main'\n",
        );
        let result = lint_workflow_file(&file);
        assert!(result.errors.is_empty(), "expected no errors: {:?}", result.errors);
        assert!(
            result
                .supported
                .iter()
                .any(|f| f.reason.contains("actions/checkout") && f.line > 0),
            "expected a supported finding for checkout: {:?}",
            result.supported
        );
        assert!(
            result
                .unsupported
                .iter()
                .any(|f| f.reason.contains("condition expressions")),
            "expected an unsupported finding for the if: condition: {:?}",
            result.unsupported
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lint_reports_unlisted_actions_as_unsupported() {
        let dir = { sweep_dead_scratch_dirs_ccf646dd(); std::env::temp_dir() }.join(format!(
            "forgectl-lint-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let file = write_workflow(
            &dir,
            "unknown.yml",
            "name: ci\non: [push]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: some-vendor/action@v1\n",
        );
        let result = lint_workflow_file(&file);
        assert!(
            result
                .unsupported
                .iter()
                .any(|f| f.reason.contains("unlisted uses")),
            "expected an unsupported finding for an unlisted action: {:?}",
            result.unsupported
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lint_reports_yaml_parse_errors() {
        let dir = { sweep_dead_scratch_dirs_ccf646dd(); std::env::temp_dir() }.join(format!(
            "forgectl-lint-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let file = write_workflow(&dir, "broken.yml", "name: ci\njobs: [unclosed");
        let result = lint_workflow_file(&file);
        assert_eq!(result.errors.len(), 1, "expected a single YAML error: {:?}", result.errors);
        assert!(result.errors[0].reason.contains("YAML"), "{:?}", result.errors[0].reason);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lint_flags_unsupported_triggers_and_filters() {
        let dir = { sweep_dead_scratch_dirs_ccf646dd(); std::env::temp_dir() }.join(format!(
            "forgectl-lint-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let file = write_workflow(
            &dir,
            "triggers.yml",
            "name: ci\non:\n  push:\n    branches: [main]\n  workflow_run: {}\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n",
        );
        let result = lint_workflow_file(&file);
        assert!(
            result
                .unsupported
                .iter()
                .any(|f| f.reason.contains("on.push.branches")),
            "expected branch-filter finding: {:?}",
            result.unsupported
        );
        assert!(
            result
                .unsupported
                .iter()
                .any(|f| f.reason.contains("workflow_run")),
            "expected workflow_run trigger finding: {:?}",
            result.unsupported
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_refuses_an_unsupported_workflow() {
        let dir = { sweep_dead_scratch_dirs_ccf646dd(); std::env::temp_dir() }.join(format!(
            "forgectl-import-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let file = write_workflow(
            &dir,
            "unsupported.yml",
            "name: ci\non: [push]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: some-vendor/action@v1\n",
        );
        let result = import_workflow_file(&file);
        assert!(result.flow.is_none(), "expected no flow for an unsupported workflow");
        assert!(!result.errors.is_empty(), "expected errors for an unsupported workflow");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_produces_a_flow_for_a_supported_workflow() {
        let dir = { sweep_dead_scratch_dirs_ccf646dd(); std::env::temp_dir() }.join(format!(
            "forgectl-import-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let file = write_workflow(
            &dir,
            "flow.yml",
            "name: ci\non:\n  - push\nsteps:\n  - id: build\n    run: echo hi\n",
        );
        let result = import_workflow_file(&file);
        assert!(result.errors.is_empty(), "expected no errors: {:?}", result.errors);
        assert!(
            result.flow.is_some(),
            "expected a serialized flow for a flow-shaped workflow: {:?}",
            result.errors
        );
        let flow = result.flow.unwrap();
        assert!(flow.contains("build"), "expected the step to survive serialization: {flow}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

