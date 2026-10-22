// `unattended-run-refuses-no-sandbox`: `workctl run` is the loop nobody
// watches, so it never starts an agent on the host. `--no-sandbox` would run
// the agent as the operator's uid with the operator's files, keys and docker
// access; `work` and `loop` keep the flag for a supervised session.

/// Honoured only by a debug build, so the installed release can never be told
/// to run unattended and unconfined. workctl's own integration tests drive
/// `run` with stand-in vendors and no container, and set it.
const UNATTENDED_NO_SANDBOX_TEST_ENV: &str = "WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX";

fn unattended_no_sandbox_test_override() -> bool {
    cfg!(debug_assertions) && std::env::var_os(UNATTENDED_NO_SANDBOX_TEST_ENV).is_some()
}

/// Refuse an unattended run that would start an agent unconfined, or confined
/// in a container that can reach flowd's files, the plan store or the docker
/// socket. Runs before the loop selects, claims or spawns anything.
fn refuse_unattended_unconfined(
    db: &Database,
    db_path: &Path,
    no_sandbox: bool,
) -> Result<(), String> {
    if no_sandbox {
        if !unattended_no_sandbox_test_override() {
            return Err(
                "workctl run refuses --no-sandbox: an unattended run never starts an agent \
                 on the host, where it would run as your uid with your files, keys and \
                 docker access.\n\
                 Set up the agent sandbox:  workctl sandbox set --image <image-with-the-agent-cli>\n\
                 A supervised session can still use `workctl work --no-sandbox`."
                    .to_string(),
            );
        }
        eprintln!(
            "Warning: {} is set in a debug build; this unattended run starts agents unconfined.",
            UNATTENDED_NO_SANDBOX_TEST_ENV
        );
        return Ok(());
    }
    if db.sandbox.is_configured() {
        unattended_exposure(&db.sandbox, &unattended_protected_paths(db, db_path))?;
    }
    Ok(())
}

/// What an unattended agent container must never see on a same-user install:
/// flowd's config (its policy and push credentials), its runtime directory
/// (the socket), its state and cache, this node's signing key, the plan store
/// (the ledger), and the docker socket.
fn unattended_protected_paths(db: &Database, db_path: &Path) -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/docker.sock"),
        db.config().node_key_path.value.clone(),
        db_path.to_path_buf(),
    ];
    if let Some(layout) = forge_core::config::FlowdLayout::user_from_process() {
        for dir in [&layout.config, &layout.socket, &layout.log_root] {
            if let Some(parent) = dir.parent() {
                paths.push(parent.to_path_buf());
            }
        }
        paths.push(layout.cache_root.clone());
    }
    paths
}

/// Refuse a sandbox whose `docker_args` hand the container the docker socket
/// or bind-mount anything that contains, or sits inside, a protected path.
/// Every other mount the agent gets is built by workctl itself: the worktree
/// and its shadow git tree, a private HOME, and the vendor login.
fn unattended_exposure(
    config: &forge_core::SandboxConfig,
    protected: &[PathBuf],
) -> Result<(), String> {
    if forge_sandbox::identity::docker_socket_mounted(&config.docker_args) {
        return Err(
            "workctl run refuses this sandbox: its docker_args give the agent the docker socket"
                .to_string(),
        );
    }
    if config.env.iter().any(|name| name == "DOCKER_HOST") {
        return Err(
            "workctl run refuses this sandbox: it forwards DOCKER_HOST into the agent".to_string(),
        );
    }
    for source in docker_mount_sources(&config.docker_args) {
        let source = Path::new(&source);
        if !source.is_absolute() {
            continue; // a named volume, not a host path
        }
        if let Some(hit) = protected
            .iter()
            .find(|p| source.starts_with(p) || p.starts_with(source))
        {
            return Err(format!(
                "workctl run refuses this sandbox: its docker_args mount {} into the agent, \
                 which exposes {}",
                source.display(),
                hit.display()
            ));
        }
    }
    Ok(())
}

/// The host side of every `-v`/`--volume`/`--mount` in `docker_args`.
fn docker_mount_sources(docker_args: &[String]) -> Vec<String> {
    let mut sources = Vec::new();
    let mut args = docker_args.iter();
    while let Some(arg) = args.next() {
        let (spec, is_mount) = match arg.as_str() {
            "-v" | "--volume" => (args.next().cloned(), false),
            "--mount" => (args.next().cloned(), true),
            a => match a.strip_prefix("--mount=") {
                Some(spec) => (Some(spec.to_string()), true),
                None => (
                    a.strip_prefix("--volume=")
                        .or_else(|| a.strip_prefix("-v").filter(|s| !s.is_empty()))
                        .map(str::to_string),
                    false,
                ),
            },
        };
        let Some(spec) = spec else { continue };
        let source = if is_mount {
            spec.split(',').find_map(|field| {
                field
                    .strip_prefix("source=")
                    .or_else(|| field.strip_prefix("src="))
                    .map(str::to_string)
            })
        } else {
            spec.split(':').next().map(str::to_string)
        };
        sources.extend(source);
    }
    sources
}
