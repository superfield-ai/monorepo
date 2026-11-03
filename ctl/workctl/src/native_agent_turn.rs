// `ctl-native-agent-turn-run`: the native agent turn as workctl runs it.
//
// Docker is the agent sandbox unless the operator switch selects fastenv
// (`workctl sandbox set --agent-backend fastenv`). A selected, ready fastenv
// provider runs the vendor CLI through a wrapper, exactly where the Docker
// sandbox returns its `docker run` wrapper: `workctl native-agent-turn ... --
// {cmd}`. The wrapper reads the prompt on stdin, runs
// `forge_sandbox::native_agent_turn::run_turn` against the provider, prints the
// vendor's reply on stdout and exits with the vendor's code. SIGTERM cancels it:
// it stops its job, shows the subtree gone and removes its volumes before it
// exits (`forge-agent` sends SIGTERM first to a wrapper of this name).
//
// Rules: a native refusal is the result, never a fallback to Docker or the host.
// The login file's path is passed in argv, its bytes are read only by the
// wrapper and are never printed. A read-only review run is refused by name
// because the worktree copy is written back.

/// The wrapper's subcommand, handled before the CLI parses.
const NATIVE_TURN_SUBCOMMAND: &str = forge_sandbox::native_agent_turn::NATIVE_TURN_SUBCOMMAND;
/// Beside the sandbox scratch trees, under the repository's shared git directory.
/// The wrapper flag for a keyless vendor: no login file is read or delivered.
const NATIVE_TURN_NO_LOGIN: &str = "--no-login";
const NATIVE_TURN_JOURNAL_DIR: &str = "forge-native-turns";
/// The job's wall clock. A shorter bound comes from the caller's own timeout, which sends SIGTERM.
const NATIVE_TURN_WALL_CLOCK_SECS: u64 = 3600;
const NATIVE_TURN_MAX_PROMPT_BYTES: u64 = 16 << 20;
const NATIVE_TURN_MAX_LOGIN_BYTES: u64 = 1 << 20;

#[cfg(test)]
thread_local! {
    // The test switch that turns the no-silent-fallback guard off, for the defeat run.
    static NATIVE_FALLS_BACK_TO_DOCKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn native_profile_to_json(p: &forge_sandbox::AuthProfile) -> serde_json::Value {
    serde_json::json!({
        "vendor": p.vendor,
        "credential_paths": p.credential_paths,
        "api_key_env": p.api_key_env,
        "egress_hosts": p.egress_hosts,
        "container_env": p.container_env,
    })
}

fn native_profile_from_json(v: &serde_json::Value) -> Result<forge_sandbox::AuthProfile, String> {
    let strings = |k: &str| -> Result<Vec<String>, String> {
        v.get(k)
            .and_then(|a| a.as_array())
            .ok_or_else(|| format!("native turn: profile lacks {k}"))?
            .iter()
            .map(|s| s.as_str().map(str::to_string).ok_or_else(|| format!("native turn: bad {k}")))
            .collect()
    };
    let pairs = v
        .get("container_env")
        .and_then(|a| a.as_array())
        .ok_or("native turn: profile lacks container_env")?
        .iter()
        .map(|p| {
            let p = p.as_array()?;
            Some((p.first()?.as_str()?.to_string(), p.get(1)?.as_str()?.to_string()))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or("native turn: bad container_env")?;
    Ok(forge_sandbox::AuthProfile {
        vendor: v
            .get("vendor")
            .and_then(|s| s.as_str())
            .ok_or("native turn: profile lacks vendor")?
            .to_string(),
        credential_paths: strings("credential_paths")?,
        api_key_env: strings("api_key_env")?,
        egress_hosts: strings("egress_hosts")?,
        expiry_json_path: Vec::new(),
        login_hint: String::new(),
        host_credential_files: Vec::new(),
        container_env: pairs,
        source_note: String::new(),
    })
}

/// The job spec of a turn with placeholder volumes, to refuse a bad config up front, before the wrapper runs.
fn native_precheck_spec<'a>(
    config: &'a forge_core::SandboxConfig,
    profile: &'a forge_sandbox::AuthProfile,
    workdir: &'a Path,
    repo: &str,
    digest: &str,
    host_env: &'a dyn Fn(&str) -> Option<String>,
) -> forge_sandbox::native_agent::AgentJobSpec<'a> {
    forge_sandbox::native_agent::AgentJobSpec {
        config,
        profile: Some(profile),
        vendor_argv: vec!["vendor".to_string()],
        worktree: workdir,
        worktree_volume: "ctl-agent-check-wt".to_string(),
        login_volume: "ctl-agent-check-home".to_string(),
        head_sha: "check".to_string(),
        grant: forge_sandbox::native_ci::NativeGrant {
            principal: "workctl".to_string(),
            domain: "workctl".to_string(),
        },
        controller_epoch: std::num::NonZeroU64::new(1).expect("one is not zero"),
        image_repository: repo.to_string(),
        image_digest: digest.to_string(),
        uid: 1,
        gid: 1,
        wall_clock_secs: NATIVE_TURN_WALL_CLOCK_SECS,
        credential: forge_sandbox::native_agent::CredentialDelivery::PrivateLoginCopy,
        host_env,
    }
}

/// The wrapper argv of a native turn, or the refusal by name. Pure: it reads no file and starts nothing.
fn native_wrapper_argv(
    exe: &Path,
    config: &forge_core::SandboxConfig,
    profile: &forge_sandbox::AuthProfile,
    workdir: &Path,
    login_file: Option<&Path>,
    journal: &Path,
    host_env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>, String> {
    let (repo, digest) = forge_sandbox::native_agent_turn::split_pinned_image(&config.image)
        .map_err(|r| r.to_string())?;
    forge_sandbox::native_agent::build_request(&native_precheck_spec(
        config, profile, workdir, &repo, &digest, host_env,
    ))
    .map_err(|r| r.to_string())?;
    // A profile with a credential file needs its login file. A keyless profile has none, and says so.
    let login_args = match (login_file, profile.credential_paths.is_empty()) {
        (Some(f), false) if f.is_absolute() => {
            vec!["--login-file".to_string(), f.display().to_string()]
        }
        (Some(_), false) => {
            return Err("native turn: the login file is not an absolute path".to_string())
        }
        (None, true) => vec![NATIVE_TURN_NO_LOGIN.to_string()],
        (Some(_), true) => {
            return Err(format!("native turn: {} needs no login, and one was named", profile.vendor))
        }
        (None, false) => {
            return Err(format!("native turn: {} needs a login file", profile.vendor))
        }
    };
    let config_json = serde_json::to_string(config).map_err(|e| e.to_string())?;
    let mut argv = vec![
        exe.display().to_string(),
        NATIVE_TURN_SUBCOMMAND.to_string(),
        "--worktree".to_string(),
        workdir.display().to_string(),
    ];
    argv.extend(login_args);
    argv.extend([
        "--journal".to_string(),
        journal.display().to_string(),
        "--wall-clock-secs".to_string(),
        NATIVE_TURN_WALL_CLOCK_SECS.to_string(),
        "--profile-json".to_string(),
        native_profile_to_json(profile).to_string(),
        "--config-json".to_string(),
        config_json,
        "--".to_string(),
        forge_sandbox::CMD_PLACEHOLDER.to_string(),
    ]);
    Ok(argv)
}

/// The refusal for a selected native sandbox where there is no vendor login profile to run it with.
fn native_without_vendor_profile() -> String {
    forge_sandbox::native_agent::no_vendor_profile().to_string()
}

/// The native wrapper for one vendor and its lease on a fetched login. Every refusal is by name.
fn native_agent_wrapper(
    db: &Database,
    harness: &str,
    login: Option<&str>,
    workdir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Vec<String>, Option<forge_agent::credentials::FetchedLogin>), String> {
    let credentials = forge_agent::credentials::load_default(env)?;
    let run_dir = login_dir_for(workdir)?;
    let Some(prepared) =
        forge_agent::credentials::prepare_login(harness, login, &credentials, env, Some(&run_dir))?
    else {
        return Err(native_without_vendor_profile());
    };
    let home = env("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set, so the CLI login cannot be found".to_string())?;
    // A missing or expired login refuses before any job, volume or network exists.
    forge_sandbox::check_login(&prepared.profile, &home, now_secs())?;
    let login_file = prepared.profile.host_credential_path(0, &home);
    native_wrapper_for(db, &prepared.profile, Some(&login_file), workdir, env).map(|a| (a, prepared.fetched))
}

/// `workctl-native-vendor-login-profiles`: the native wrapper for a vendor that needs no account (opencode,
/// codex). Nothing is fetched and no login file is read. A raw key still refuses by name.
fn native_keyless_wrapper(
    db: &Database,
    profile: &forge_sandbox::AuthProfile,
    workdir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>, String> {
    native_wrapper_for(db, profile, None, workdir, env)
}

fn native_wrapper_for(
    db: &Database,
    profile: &forge_sandbox::AuthProfile,
    login_file: Option<&Path>,
    workdir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>, String> {
    let iso = GitIsolation::plan(workdir)?;
    let journal = Path::new(&iso.common).join(NATIVE_TURN_JOURNAL_DIR);
    let exe = std::env::current_exe().map_err(|e| format!("cannot find workctl itself: {e}"))?;
    native_wrapper_argv(
        &exe,
        &db.sandbox,
        profile,
        Path::new(&iso.worktree),
        login_file,
        &journal,
        env,
    )
}

// ---- the wrapper process ----------------------------------------------------------------------------

struct NativeTurnArgs {
    worktree: PathBuf,
    /// `None` is a keyless vendor: no login is read or delivered.
    login_file: Option<PathBuf>,
    journal: PathBuf,
    wall_clock_secs: u64,
    profile: forge_sandbox::AuthProfile,
    config: forge_core::SandboxConfig,
    vendor_argv: Vec<String>,
}

fn parse_native_turn_args(args: &[String]) -> Result<NativeTurnArgs, String> {
    let mut it = args.iter();
    let (mut worktree, mut login_file, mut journal) = (None, None, None);
    let mut no_login = false;
    let (mut wall, mut profile, mut config) = (None, None, None);
    let mut vendor_argv = Vec::new();
    while let Some(a) = it.next() {
        if a == "--" {
            vendor_argv = it.by_ref().cloned().collect();
            break;
        }
        if a == NATIVE_TURN_NO_LOGIN {
            no_login = true;
            continue;
        }
        let value = it
            .next()
            .ok_or_else(|| format!("native turn: {a} needs a value"))?;
        match a.as_str() {
            "--worktree" => worktree = Some(PathBuf::from(value)),
            "--login-file" => login_file = Some(PathBuf::from(value)),
            "--journal" => journal = Some(PathBuf::from(value)),
            "--wall-clock-secs" => {
                wall = Some(value.parse::<u64>().map_err(|e| format!("native turn: {e}"))?)
            }
            "--profile-json" => {
                let v: serde_json::Value =
                    serde_json::from_str(value).map_err(|e| format!("native turn: {e}"))?;
                profile = Some(native_profile_from_json(&v)?);
            }
            "--config-json" => {
                config = Some(
                    serde_json::from_str::<forge_core::SandboxConfig>(value)
                        .map_err(|e| format!("native turn: {e}"))?,
                )
            }
            other => return Err(format!("native turn: unknown argument {other}")),
        }
    }
    if vendor_argv.is_empty() {
        return Err("native turn: no vendor command after `--`".to_string());
    }
    let need = |what: &str| format!("native turn: {what} is required");
    Ok(NativeTurnArgs {
        worktree: worktree.ok_or_else(|| need("--worktree"))?,
        login_file: match (login_file, no_login) {
            (Some(_), true) => return Err("native turn: --login-file and --no-login together".to_string()),
            (Some(f), false) => Some(f),
            (None, true) => None,
            (None, false) => return Err(need("--login-file")),
        },
        journal: journal.ok_or_else(|| need("--journal"))?,
        wall_clock_secs: wall.ok_or_else(|| need("--wall-clock-secs"))?,
        profile: profile.ok_or_else(|| need("--profile-json"))?,
        config: config.ok_or_else(|| need("--config-json"))?,
        vendor_argv,
    })
}

/// Read at most `max` bytes; more is an error, never a truncation.
fn read_bounded_input(mut r: impl std::io::Read, max: u64, what: &str) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    (&mut r)
        .take(max + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("native turn: cannot read {what}: {e}"))?;
    if buf.len() as u64 > max {
        return Err(format!("native turn: {what} is over {max} bytes"));
    }
    Ok(buf)
}

/// Run the wrapper. Returns the process exit code.
fn native_turn_main(args: Vec<String>) -> i32 {
    use forge_sandbox::native_agent_turn as turn;
    let a = match parse_native_turn_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return turn::EXIT_REFUSED;
        }
    };
    // The login bytes are read here, by the delivery step, and are never printed or put in an argv.
    let login_read = match &a.login_file {
        None => Ok(Vec::new()),
        Some(path) => std::fs::File::open(path)
            .map_err(|e| format!("native turn: cannot open the login file {}: {e}", path.display()))
            .and_then(|f| read_bounded_input(f, NATIVE_TURN_MAX_LOGIN_BYTES, "the login file")),
    };
    let login = match login_read {
        Ok(b) => turn::LoginBytes(b),
        Err(e) => {
            eprintln!("{e}");
            return turn::EXIT_REFUSED;
        }
    };
    let prompt = match read_bounded_input(std::io::stdin(), NATIVE_TURN_MAX_PROMPT_BYTES, "the prompt") {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return turn::EXIT_REFUSED;
        }
    };
    let deployment =
        std::env::var("FASTENV_DEPLOYMENT").unwrap_or_else(|_| "workctl".to_string());
    let probe = forge_sandbox::native_wire::Probe::from_env();
    let host = match forge_sandbox::native_agent_wire::connect_agent_host(
        &probe,
        forge_sandbox::native_wire::WireScope {
            deployment_id: deployment.clone(),
        },
    ) {
        Ok(h) => h,
        Err(e) => {
            eprintln!(
                "agent sandbox 'fastenv' refused (native-agent-not-ready): cannot reach the provider: {e:?}. \
                 There is no fallback to Docker or to the host."
            );
            return turn::EXIT_REFUSED;
        }
    };
    let cancelled = install_sigterm_handler();
    let pause = || std::thread::sleep(Duration::from_millis(100));
    // A controller that died left jobs and volumes. Stop and remove them now, before this turn adds more.
    match turn::reap_dead_turns(&host, &a.journal, &pause) {
        Ok(done) if !done.is_empty() => {
            eprintln!("native turn: removed {} turn(s) a dead controller left", done.len())
        }
        Ok(_) => {}
        Err(e) => eprintln!("native turn: a dead controller's turn is not confirmed removed: {e}"),
    }
    let (uid, gid) = std::fs::metadata("/proc/self")
        .map(|m| {
            use std::os::unix::fs::MetadataExt;
            (m.uid(), m.gid())
        })
        .unwrap_or((0, 0));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(&a.worktree)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "uncommitted".to_string());
    let (repo, digest) = match turn::split_pinned_image(&a.config.image) {
        Ok(p) => p,
        Err(r) => {
            eprintln!("{r}");
            return turn::EXIT_REFUSED;
        }
    };
    let turn_id = format!("t{nanos:x}");
    let root = a
        .worktree
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    let spec = turn::TurnSpec {
        job: forge_sandbox::native_agent::AgentJobSpec {
            config: &a.config,
            profile: Some(&a.profile),
            vendor_argv: a.vendor_argv.clone(),
            worktree: &a.worktree,
            worktree_volume: String::new(),
            login_volume: String::new(),
            head_sha: head,
            grant: forge_sandbox::native_ci::NativeGrant {
                principal: format!("uid-{uid}"),
                domain: deployment,
            },
            controller_epoch: std::num::NonZeroU64::new((nanos as u64).max(1)).expect("non-zero"),
            image_repository: repo,
            image_digest: digest,
            uid,
            gid,
            wall_clock_secs: a.wall_clock_secs,
            credential: forge_sandbox::native_agent::CredentialDelivery::PrivateLoginCopy,
            host_env: &|n| std::env::var(n).ok(),
        },
        turn_id: &turn_id,
        worktrees_root: &root,
        prompt: (!prompt.is_empty()).then_some(prompt.as_slice()),
        login: &login,
        journal: Some(&a.journal),
    };
    let now = now_secs;
    let is_cancelled = || cancelled.load(std::sync::atomic::Ordering::SeqCst);
    let env = forge_sandbox::native_ci::RunEnv {
        now_secs: &now,
        pause: &pause,
        cancelled: &is_cancelled,
    };
    native_turn_report(turn::run_turn(&host, &spec, &env))
}

/// Print a turn's outcome and return the exit code.
fn native_turn_report(outcome: forge_sandbox::native_agent_turn::TurnOutcome) -> i32 {
    use forge_sandbox::native_agent_turn::{self as turn, NotReply, TurnOutcome};
    use std::io::Write;
    match outcome {
        TurnOutcome::Reply {
            exit_code,
            stdout,
            tier,
            written,
            deleted,
        } => {
            let _ = std::io::stdout().write_all(&stdout);
            let _ = std::io::stdout().flush();
            eprintln!(
                "native turn: exit {exit_code}, evidence {}, {} file(s) written back, {} deleted. The copy has \
                 no .git, so edits are uncommitted.",
                tier.label(),
                written.len(),
                deleted.len()
            );
            exit_code.clamp(0, 255)
        }
        TurnOutcome::Refused(r) => {
            eprintln!("{r}");
            turn::EXIT_REFUSED
        }
        TurnOutcome::NotReply {
            why,
            detail,
            cleanup_confirmed,
        } => {
            eprintln!("native turn is not a reply ({why:?}): {detail}");
            if !cleanup_confirmed {
                turn::EXIT_CLEANUP_UNCONFIRMED
            } else if why == NotReply::Cancelled {
                turn::EXIT_CANCELLED
            } else {
                turn::EXIT_NOT_A_REPLY
            }
        }
    }
}

// ---- the switch and the route (moved here from sandbox.rs, which is at the file-size ceiling) -------------------

/// `ctl-agent-sandbox-on-fastenv`: the agent sandbox switch. Docker, the
/// default, is `Ok(Docker)`. A selected `fastenv` is refused by name, naming the
/// first missing native piece, and never falls back to Docker or the host
/// (`forge_sandbox::native_agent::agent_route`). A ready provider is
/// `Ok(Fastenv)` and the caller runs the turn on it
/// (`ctl-native-agent-turn-run`, `native_agent_turn.rs`).
fn agent_backend_choice(
    sandbox: &forge_core::SandboxConfig,
) -> Result<forge_sandbox::native_agent::AgentBackend, String> {
    agent_backend_decision(sandbox, || {
        forge_sandbox::native_agent::agent_readiness(
            &forge_sandbox::native_wire::Probe::from_env(),
        )
    })
}

/// `agent_backend_choice` with the native readiness handed in.
fn agent_backend_decision(
    sandbox: &forge_core::SandboxConfig,
    native_ready: impl FnOnce() -> Result<(), String>,
) -> Result<forge_sandbox::native_agent::AgentBackend, String> {
    forge_sandbox::native_agent::agent_route(sandbox, native_ready).map_err(|r| r.to_string())
}

/// For a caller that has no vendor login profile to build a native turn from:
/// `Ok` only for Docker. A selected native sandbox is refused by name.
fn agent_backend_is_docker(sandbox: &forge_core::SandboxConfig) -> Result<(), String> {
    match agent_backend_choice(sandbox)? {
        forge_sandbox::native_agent::AgentBackend::Docker => Ok(()),
        forge_sandbox::native_agent::AgentBackend::Fastenv => Err(native_without_vendor_profile()),
    }
}


/// Whether a native failure is served by Docker instead. Never, except in the defeat run that shows the
/// no-silent-fallback test catches it.
fn native_falls_back_to_docker() -> bool {
    #[cfg(test)]
    {
        NATIVE_FALLS_BACK_TO_DOCKER.with(|d| d.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// [`sandbox_for_vendor_in`] with the environment and the native readiness handed in, so a test decides both.
fn sandbox_for_vendor_ready(
    db: &Database,
    vendor_id: &str,
    workdir: Option<&PathBuf>,
    allow_unsandboxed: bool,
    read_only: bool,
    env: &dyn Fn(&str) -> Option<String>,
    native_ready: &dyn Fn() -> Result<(), String>,
) -> Result<(Option<Vec<String>>, Option<forge_agent::credentials::FetchedLogin>), String> {
    let (harness, login) = login_identity(db, vendor_id);
    let login = login.as_deref();
    // opencode and codex also have a keyless profile for the native sandbox (`native_keyless_profile`).
    let keyless = forge_agent::presets::native_keyless_profile(&harness);
    let has_login_profile = forge_agent::presets::auth_profile(&harness).is_some();
    if !has_login_profile && keyless.is_none() {
        return sandbox_for_config_in(&db.sandbox, workdir, allow_unsandboxed, read_only).map(|s| (s, None));
    }
    if !db.sandbox.is_configured() {
        if allow_unsandboxed && has_login_profile {
            // Refuses a manager source by name: no confined mount to put it in.
            let profile = forge_agent::credentials::auth_profile_for(&harness, login, env)?
                .expect("a harness with a preset profile resolves one");
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            forge_sandbox::check_login(&profile, &home, now)?;
        }
        return sandbox_for_config_in(&db.sandbox, workdir, allow_unsandboxed, read_only).map(|s| (s, None));
    }
    // Before any login is fetched: a selected native sandbox refuses here, by name, or runs the turn natively.
    let backend = agent_backend_decision(&db.sandbox, native_ready)?;
    let Some(workdir) = workdir else {
        // Says why a sandbox needs a directory, exactly as before.
        return sandbox_for_config_in(&db.sandbox, None, allow_unsandboxed, read_only).map(|s| (s, None));
    };
    if backend == forge_sandbox::native_agent::AgentBackend::Docker && !has_login_profile {
        // opencode on Docker: no login profile there, exactly as before.
        return sandbox_for_config_in(&db.sandbox, Some(workdir), allow_unsandboxed, read_only).map(|s| (s, None));
    }
    if backend == forge_sandbox::native_agent::AgentBackend::Fastenv {
        if read_only {
            return Err(forge_sandbox::native_agent::read_only_not_served().to_string());
        }
        if let Some(profile) = &keyless {
            // No account: the native wrapper has no login to fetch, read or deliver. A refusal is the result.
            // The defeat run serves the failure on Docker instead, with the switch cleared.
            return match native_keyless_wrapper(db, profile, workdir, env) {
                Ok(argv) => Ok((Some(argv), None)),
                Err(e) if !native_falls_back_to_docker() => Err(e),
                Err(_) => {
                    let mut cleared = db.sandbox.clone();
                    cleared.agent_backend.clear();
                    sandbox_for_config_in(&cleared, Some(workdir), allow_unsandboxed, read_only).map(|s| (s, None))
                }
            };
        }
        // The wrapper that runs the turn on the native provider. A refusal is the result: it is never served by
        // Docker or by the host.
        match native_agent_wrapper(db, &harness, login, workdir, env) {
            Ok((argv, lease)) => return Ok((Some(argv), lease)),
            Err(e) if !native_falls_back_to_docker() => return Err(e),
            // Only the defeat run gets here: the native failure is served by Docker with the switch cleared.
            Err(_) => {
                let mut cleared = db.sandbox.clone();
                cleared.agent_backend.clear();
                let (config, lease) =
                    login_sandbox_config_for_run(&cleared, &harness, login, env, workdir)?;
                let argv = sandbox_for_config_in(&config, Some(workdir), allow_unsandboxed, read_only)?;
                return Ok((argv, lease));
            }
        }
    }
    let (config, lease) =
        login_sandbox_config_for_run(&db.sandbox, &harness, login, env, workdir)?;
    let argv = sandbox_for_config_in(&config, Some(workdir), allow_unsandboxed, read_only)?;
    Ok((argv, lease))
}

