//! `flowd` — the per-node daemon (`docs/technical/daemon.md`).
//! `flowd-bound-scaffold` built the self-check and the socket skeleton.
//! `flowd-switch-run-executor` (this feature) is what makes it actually
//! spawn containers for `run_step`, reconcile orphaned state at startup
//! (§8) before accepting any connection, and write the run ledger (§7.3).

// `workctl-flowd-tests-never-touch-real-home`: unit tests run under a
// scratch HOME and XDG dirs; see `forge_core::test_home`.
#[cfg(test)]
forge_core::scratch_home_ctor!();

use forge_flowd::config::load_flowd_config;
use forge_flowd::selfcheck::{real_paths, self_check};
use forge_flowd::server::{self, ServerRoots};
use std::path::PathBuf;
use std::process::ExitCode;

/// With no `--config`, flowd reads the same-user config
/// (`$XDG_CONFIG_HOME/flowd/config.yaml`, `flowd-xdg-default-paths`). The
/// system config is reached only by naming it: `--system`, or `--config` at
/// its path. With no `HOME` or XDG directory there is no default, and flowd
/// refuses by name.
fn default_config_path() -> Result<PathBuf, String> {
    forge_core::config::FlowdLayout::user_from_process_or_refuse().map(|l| l.config)
}

fn main() -> ExitCode {
    // Only the closed-account install makes a link of this name (`forge_flowd::git_apart`).
    if forge_flowd::git_apart::called_as_git() {
        return forge_flowd::git_apart::relay();
    }
    // `flowd-tenant-isolation-and-merge-lock-leak`: a parent's `flock(1)` lock
    // is an inherited descriptor. flowd serves several consumers and outlives
    // the process that started it, so it must hold nothing it did not open.
    // First thing, before this process opens a descriptor of its own.
    // The closed-account profile's receipt key is the one descriptor systemd may hand over
    // (`forge_flowd::closed_account`). No other start has one.
    let mut handed_key = match forge_flowd::closed_account::take_handed_key() {
        Ok(handed) => handed,
        Err(message) => {
            eprintln!("flowd: refusing to start: {message}");
            return ExitCode::FAILURE;
        }
    };
    match &handed_key {
        Some(key) => forge_core::inherited_fds::close_inherited_fds_except(key.raw_fd()),
        None => forge_core::inherited_fds::close_inherited_fds(),
    }
    let startup_start = std::time::Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.first().map(|s| s.as_str()) == Some("watchdog") {
        let record_flag = args.iter().position(|a| a == "--record");
        if let Some(pos) = record_flag {
            if let Some(path_str) = args.get(pos + 1) {
                if let Err(e) =
                    forge_flowd::watchdog::run_watchdog_loop(std::path::Path::new(path_str))
                {
                    eprintln!("flowd watchdog error: {e}");
                    return ExitCode::FAILURE;
                }
                return ExitCode::SUCCESS;
            }
        }
        eprintln!("Usage: flowd watchdog --record <path>");
        return ExitCode::FAILURE;
    }

    // `flowd grants list [--config <path>] [--json] [--session-token <t>]`:
    // the read-only grant inventory (`grant-inventory`), answered by the
    // running daemon over its unix socket.
    if args.first().map(|s| s.as_str()) == Some("grants") {
        return grants_command(&args[1..]);
    }

    // `flowd bootstrap operator [--config <path>] [--out <file>] [--recover]
    // [--privileged]`: the out-of-band administrative command that mints the first operator
    // credential (`clean-vm-install-test`, `flowd-transports.md` §6.1–6.2).
    // Local disk only, root or the flowd account; never a network method.
    if args.first().map(|s| s.as_str()) == Some("bootstrap") {
        return bootstrap_command(&args[1..]);
    }

    // `flowd receipt-key new --out <path>`: root makes the closed-account profile's key (`daemon.md` §9.5).
    if args.first().map(|s| s.as_str()) == Some("receipt-key") {
        let [_, verb, flag, out] = &args[..] else {
            eprintln!("Usage: flowd receipt-key new --out <path>");
            return ExitCode::FAILURE;
        };
        if verb != "new" || flag != "--out" {
            eprintln!("Usage: flowd receipt-key new --out <path>");
            return ExitCode::FAILURE;
        }
        return match forge_flowd::closed_account::new_key_file(std::path::Path::new(out)) {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                ExitCode::SUCCESS
            }
            Err(message) => {
                eprintln!("flowd receipt-key: {message}");
                ExitCode::FAILURE
            }
        };
    }

    // `flowd git-helper`: git for the closed-account profile, in a unit with no Docker group (`daemon.md` §9.5).
    if args.first().map(|s| s.as_str()) == Some("git-helper") {
        return match forge_flowd::git_apart::serve() {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("flowd git-helper: {message}");
                ExitCode::FAILURE
            }
        };
    }

    // `--version`/`--help` are answered before anything touches the config.
    // They used to fall through to `parse_config_path`, which ignores every
    // flag it does not recognise: `flowd --version` on a host with no
    // `/etc/flowd/config.yaml` printed `refusing to start: ... No such file or
    // directory` instead of a version, and `flowd --config <path> --version`
    // silently *started the daemon* rather than printing one. Both are wrong
    // for a question that never needed a config to answer, and the second is
    // actively harmful — asking a binary what version it is should not leave a
    // daemon running.
    if wants_version(&args) {
        println!(
            "{}",
            forge_core::version_line("flowd", env!("CARGO_PKG_VERSION"))
        );
        return ExitCode::SUCCESS;
    }
    if wants_help(&args) {
        println!(
            "{}",
            forge_core::version_line("flowd", env!("CARGO_PKG_VERSION"))
        );
        println!();
        println!("The per-node daemon (docs/technical/daemon.md).");
        println!();
        println!("Usage: flowd [--config <path> | --system]");
        println!("       flowd grants list [--config <path>] [--json]");
        println!(
            "       flowd bootstrap operator [--config <path>] [--out <file>] [--recover] [--privileged]"
        );
        println!();
        println!("Options:");
        println!(
            "      --config <path>  Config file to load [default: {}]",
            default_config_path().map_or_else(|e| e, |p| p.display().to_string())
        );
        println!(
            "      --system         Load the system install's config instead (daemon.md §9.0)"
        );
        println!("  -V, --version        Print version");
        println!("  -h, --help           Print help");
        return ExitCode::SUCCESS;
    }

    let config_path = match parse_config_path(args.into_iter()) {
        Ok(path) => path,
        Err(message) => {
            eprintln!("flowd: refusing to start: {message}");
            return ExitCode::FAILURE;
        }
    };

    // policy.yaml is config.yaml's sibling — see
    // `forge_flowd::selfcheck`'s doc comment on why this is derived rather
    // than a second hardcoded constant.
    let policy_path = config_path
        .parent()
        .map(|dir| dir.join("policy.yaml"))
        .unwrap_or_else(|| config_path.with_file_name("policy.yaml"));

    // The self-check's path table needs cache_root/log_root, which live in
    // config.yaml — so config.yaml must parse before the table can even be
    // built. `self_check` (called below) re-parses it as part of its own
    // "config parses" check; this first parse exists only to read those two
    // fields, and a parse failure here is reported the same way a parse
    // failure inside `self_check` would be.
    let config = match load_flowd_config(&config_path) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("flowd: refusing to start: {message}");
            return ExitCode::FAILURE;
        }
    };

    let closed_account = config.closed_account.clone();
    if closed_account.is_some() != handed_key.is_some() {
        eprintln!(
            "flowd: refusing to start: key_custody: `closed_account:` in config.yaml and the key descriptor from \
             systemd (OpenFile=) come together, and here is only one of them"
        );
        return ExitCode::FAILURE;
    }

    // Which flowd this is, for the `flowd.instance` label every container
    // spawned below carries and startup reconciliation filters on — pinned
    // before anything can spawn or reconcile (`forge_flowd::reconcile`).
    forge_flowd::reconcile::install_instance_id(&config.run_root);
    // Step env files go under run_root, never the shared temp folder
    // (`ctl-unprivileged-by-default`).
    forge_flowd::spawn::install_env_file_dir(&config.run_root);
    // `flowd-start-tail-latency`: each startup step's time goes to the log.
    let mut startup = forge_flowd::startup_timing::StartupClock::starting_at(startup_start);
    eprintln!("{}", startup.step("config"));
    // `ci-docker-test-lane`: a flowd that died mid-run left its docker_api
    // objects and bound directories; this instance's are swept and returned
    // before anything new can start (`docs/technical/ci-docker-proxy.md`).
    if let Some(root) = &config.docker_api.binds_root {
        if let Err(message) = forge_flowd::docker_api::binds::prepare_binds_root(root) {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    }
    if forge_sandbox::docker_available() {
        for line in forge_flowd::docker_api::wiring::reconcile_at_startup(
            &forge_flowd::docker_api::engine::Engine::from_env(),
            forge_flowd::reconcile::instance_id(),
            config.docker_api.binds_root.as_deref(),
        ) {
            eprintln!("flowd: docker proxy reconcile: {line}");
        }
    }

    eprintln!("{}", startup.step("docker_api_reconcile"));
    // `ci-node-oci-registry`: serve the node registry on loopback for docker
    // and FastEnv, then stock it from its pins on the host. A listener that
    // cannot bind refuses the start, since a configured registry nobody can
    // reach would only fail later and less clearly. The fill runs on its own
    // thread (`oci-fill-off-the-startup-path`): two monorepo pins once held
    // the socket closed for 37.8 s. Until a pin is held the listener answers
    // `404` for it and a run needing it is refused by name; a pin that cannot
    // be fetched is reported and skipped.
    if let Some(registry) = &config.oci_registry {
        let store =
            forge_oci::Store::new(&forge_flowd::oci_registry::store_root(&config.cache_root));
        let served = match forge_flowd::oci_registry::start_host_listener(registry, store.clone()) {
            Ok((_, served)) => served,
            Err(message) => {
                eprintln!("flowd: refusing to start: {message}");
                return ExitCode::FAILURE;
            }
        };
        eprintln!(
            "flowd: oci registry: serving on {}, filling {} pin(s) in the background",
            registry.listen,
            registry.images.len()
        );
        // `oci-registry-sync-command`: a `registry_sync` request reaches this
        // store and listener, so a pin added to the config later needs no restart.
        forge_flowd::oci_registry::publish_host_registry(store.clone(), served.clone());
        forge_flowd::oci_registry::fill_in_background(registry.clone(), store, served, |line| {
            eprintln!("flowd: oci registry: {line}")
        });
    }

    eprintln!("{}", startup.step("oci_registry"));
    // `/run/flowd/` is created fresh by systemd's `RuntimeDirectory=flowd`
    // on every start, owned by the unit's `Group=flowd` — not the
    // `flowd-clients` group §3 lists, since `RuntimeDirectory=` has no
    // separate group knob (`man systemd.exec`). flowd corrects it itself,
    // before the self-check reads it, so a fresh boot does not spuriously
    // refuse to start over ownership only flowd itself (a member of both
    // groups once `scripts/install-flowd.sh` has run) can fix. Best effort:
    // if it fails, the self-check below reports the real, current state —
    // including this one still being wrong — by name.
    let run_dir = config
        .run_root
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| config.socket.with_file_name(""));
    // The closed-account profile has no clients group and other owners: `closed_account::qualify` checks its paths.
    let entries = if closed_account.is_some() {
        Vec::new()
    } else {
        forge_flowd::selfcheck::best_effort_chgrp(&run_dir, "flowd-clients");
        match real_paths(
            &config_path,
            &config.cache_root,
            &config.run_root,
            &config.log_root,
            &config.secret_grants,
        ) {
            Ok(entries) => entries,
            Err(message) => {
                eprintln!("flowd: refusing to start: {message}");
                return ExitCode::FAILURE;
            }
        }
    };

    if let Err(failure) = self_check(&config_path, &policy_path, &entries) {
        eprintln!("flowd: refusing to start: {failure}");
        return ExitCode::FAILURE;
    }

    eprintln!("{}", startup.step("self_check"));
    // `protected-install-profile` (`daemon.md` §9): the active install
    // profile is what this process can prove about itself right now, never
    // `config.yaml`'s `profile:` label. One line names the result and, for
    // developer, every protected check that failed. A config that *declares*
    // protected and does not qualify is refused rather than downgraded.
    let install_profile = if let (Some(closed), Some(key)) = (&closed_account, &handed_key) {
        use forge_flowd::closed_account::{qualify, PROFILE_NAME, RECEIPT_PROFILE};
        let checks = qualify(&config, closed, &config_path, key);
        let failed: Vec<String> = checks
            .iter()
            .filter_map(|c| Some(format!("{}: {}", c.name, c.failure.as_ref()?)))
            .collect();
        if !failed.is_empty() {
            eprintln!(
                "flowd: refusing to start: config.yaml declares `closed_account` but this install is not \
                 {PROFILE_NAME}: {}",
                failed.join("; ")
            );
            return ExitCode::FAILURE;
        }
        eprintln!(
            "flowd: install profile: {PROFILE_NAME} ({} checks passed; a verifier takes its receipts only from a key \
             it names for this profile)",
            checks.len()
        );
        RECEIPT_PROFILE
    } else {
        let qualification =
            forge_flowd::profile::qualify_real(&config_path, &config.run_root, &config.socket);
        eprintln!("{}", qualification.diagnostic_line());
        qualification.profile
    };
    if config.profile == Some(forge_flowd_protocol::InstallProfile::Protected)
        && install_profile != forge_flowd_protocol::InstallProfile::Protected
    {
        eprintln!(
            "flowd: refusing to start: config.yaml declares `profile: protected` but this \
             install did not qualify as protected (see the failed checks above)"
        );
        return ExitCode::FAILURE;
    }
    // The `closed_account` block is that profile's one declaration, and it stands beside no `profile:`.
    if config.profile == Some(forge_flowd_protocol::InstallProfile::ProtectedClosedAccount) {
        eprintln!(
            "flowd: refusing to start: config.yaml declares `profile: protected-closed-account`; that profile is \
             declared by a `closed_account:` block"
        );
        return ExitCode::FAILURE;
    }

    eprintln!("{}", startup.step("profile_qualification"));
    // `execution-profiles-limits`: the named profiles every attempt runs
    // under, what this runtime can enforce of them, and how many `ci-small`
    // attempts this host fits after the authority reserve. Logged, never
    // hard-coded: a fixed slot count that oversubscribes is the failure
    // this line exists to prevent.
    let execution_profiles = match forge_flowd::profile_limits::ExecutionProfiles::from_config(
        &config.execution_profiles,
    ) {
        Ok(profiles) => profiles,
        Err(message) => {
            eprintln!("flowd: refusing to start: {message}");
            return ExitCode::FAILURE;
        }
    };
    // `step_runtime: {kind: fastenv_exec}` (PROTOTYPE ONLY, `forge_flowd::step_fastenv`): attempt steps run through
    // the `fastenv` program. A receipt of such a run must never read as protected, so only a `developer` install
    // may select it, and the program's own probe must pass before flowd serves anything.
    let fastenv_runner = match &config.step_runtime {
        forge_flowd::step_fastenv::StepRuntimeConfig::Docker => None,
        forge_flowd::step_fastenv::StepRuntimeConfig::FastenvExec {
            program,
            root,
            step_seconds,
            read_records,
            build_store,
            profile,
            sharp_selection,
        } => {
            if let Some(selection) = sharp_selection {
                let toolchain_ok = selection
                    .toolchain
                    .as_ref()
                    .is_none_or(|t| t.join("bin").is_dir());
                if !selection.program.is_file() || !toolchain_ok {
                    eprintln!(
                        "flowd: refusing to start: step_runtime.sharp_selection needs the program {} and, when it \
                         names one, a toolchain folder with a bin folder",
                        selection.program.display()
                    );
                    return ExitCode::FAILURE;
                }
                eprintln!(
                    "flowd: PROTOTYPE ONLY: a run that names a trunk commit runs `{} ci-trace` before its first \
                     step, and a step with `select: rust-tests` runs the selected tests or is left out",
                    selection.program.display()
                );
            }
            if let Some(store) = build_store {
                if !store.wrapper.is_file() || !store.root.is_dir() {
                    eprintln!(
                        "flowd: refusing to start: step_runtime.build_store needs the folder {} and the program {}",
                        store.root.display(),
                        store.wrapper.display()
                    );
                    return ExitCode::FAILURE;
                }
                eprintln!(
                    "flowd: PROTOTYPE ONLY: every step borrows its owner's store of compiled crates under {} \
                     read-only, and writes one of its own (at most {} bytes)",
                    store.root.display(),
                    store.job_budget_bytes
                );
            }
            if install_profile != forge_flowd_protocol::InstallProfile::Developer {
                eprintln!(
                    "flowd: refusing to start: `step_runtime: fastenv_exec` is for a developer install only, and \
                     this install is {}. FastEnv CI is not at parity with Docker.",
                    install_profile.as_str()
                );
                return ExitCode::FAILURE;
            }
            let runner = forge_flowd::step_fastenv::FastenvStepRunner::new(
                program.clone(),
                root.clone(),
                config.run_root.clone(),
                *step_seconds,
            )
            .with_read_records(*read_records)
            .with_profile(profile.clone());
            if let Some(profile) = profile {
                eprintln!(
                    "flowd: PROTOTYPE ONLY: every step runs under FastEnv's profile `{}`: at most {} bytes on disk \
                     (observed, not hard), {} seconds of CPU time and {} seconds",
                    profile.name, profile.disk_bytes, profile.cpu_seconds, step_seconds
                );
            }
            match runner.probe() {
                Ok(said) => eprintln!(
                    "flowd: PROTOTYPE ONLY: attempt steps run through `{} exec` (data root {}), not Docker: {said}",
                    program.display(),
                    root.display()
                ),
                Err(why) => {
                    eprintln!("flowd: refusing to start: step_runtime fastenv_exec: {why}");
                    return ExitCode::FAILURE;
                }
            }
            Some(std::sync::Arc::new(runner))
        }
    };
    {
        use forge_flowd::execution::AttemptStepRuntime;
        let capabilities = match &fastenv_runner {
            Some(runner) => runner.capabilities(),
            None => forge_flowd::execution::ConfinedStepRunner.capabilities(),
        };
        eprintln!(
            "flowd: execution profiles {}; runtime enforces pids-limit={} storage-quota={} ({})",
            execution_profiles.names().join(", "),
            capabilities.pids_limit,
            capabilities.storage_quota,
            capabilities.detail
        );
        // Policy projects are the only configured consumers of a named
        // profile. Include their ids in a refusal so an operator can fix the
        // affected registrations without mistaking it for a node-wide CI
        // outage. A missing policy has no consumers to report here; the
        // normal policy checks below still diagnose that condition.
        let consumers_by_profile = forge_flowd::config::load_policy_config(&policy_path)
            .ok()
            .map(|policy| {
                // Hosted projects (owner decision 21, `forge_flowd::hosted_projects`): the template is a consumer
                // of its profile too, on behalf of every project admitted later. Compile only, untested.
                let hosted = policy.hosted_projects.as_ref().map(|rule| {
                    (
                        rule.template.execution_profile().to_string(),
                        "hosted_projects.template".to_string(),
                    )
                });
                let mut by_profile = policy.projects.into_iter().fold(
                    std::collections::HashMap::<String, Vec<String>>::new(),
                    |mut by_profile, project| {
                        by_profile
                            .entry(project.execution_profile)
                            .or_default()
                            .push(project.project_id);
                        by_profile
                    },
                );
                if let Some((profile, consumer)) = hosted {
                    by_profile.entry(profile).or_default().push(consumer);
                }
                by_profile
            })
            .unwrap_or_default();
        for name in execution_profiles.names() {
            let consumers = consumers_by_profile
                .get(name)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if let Err(why) = forge_flowd::profile_limits::admit_with_consumers(
                &execution_profiles,
                name,
                &capabilities,
                consumers,
            ) {
                eprintln!("flowd: {why}");
            }
        }
        let host = forge_flowd::profile_limits::HostCapacity::measure(&config.run_root);
        let hint = forge_flowd::profile_limits::concurrency_hint(
            host,
            config.authority_reserve,
            &forge_flowd::profile_limits::ci_small(),
        );
        eprintln!("flowd: host capacity for ci-small: {hint}");
    }

    eprintln!("{}", startup.step("execution_profiles"));
    let durable_dir = config
        .durable_root
        .clone()
        .or_else(|| forge_flowd::config::default_layout().map(|l| l.durable_root))
        // `load_flowd_config` already refused a config that left a root unset
        // with no user layout to default it from.
        .unwrap_or_default();

    if durable_dir.starts_with(&config.run_root) || config.run_root.starts_with(&durable_dir) {
        eprintln!(
            "flowd: refusing to start: durable_root ({}) must live outside disposable run_root ({})",
            durable_dir.display(),
            config.run_root.display()
        );
        return ExitCode::FAILURE;
    }

    // `flowd-durable-store-open-failure-loud`: an unopenable durable root is
    // a named refusal, checked here before the socket is bound. The store was
    // once opened with `.ok()`, and a host whose default durable root did not
    // exist ran with no durable store from install until 2026-10-15 without
    // a word. There is no opt-out: sessions, idempotency, revocation and
    // crash recovery all live in that store, so a flowd without it is not a
    // degraded flowd but a different one nobody asked for.
    if let Err(message) = probe_durable_root(&durable_dir, &config_path) {
        eprintln!("flowd: refusing to start: {message}");
        return ExitCode::FAILURE;
    }

    // `flowd-secrets` criterion 11's other half: every `SecretSource::EnvVar`
    // must name a variable present in flowd's own environment right now —
    // checked here, alongside the rest of the self-check, before anything
    // below ever resolves a real request against these grants.
    if let Err(failure) =
        forge_flowd::selfcheck::check_secret_env_vars(&config.secret_grants, |name| {
            std::env::var_os(name).is_some()
        })
    {
        eprintln!("flowd: refusing to start: {failure}");
        return ExitCode::FAILURE;
    }

    eprintln!("{}", startup.step("durable_probe"));
    // §3's self-check table defers "docker answers --version" to this
    // feature (`flowd-bound-scaffold`'s own doc comment on
    // `crate::selfcheck`: "none of those mechanisms ... exist in this
    // feature"). It exists now: a run step's confinement is unreachable
    // without docker, and §8's crash-recovery reconciliation below needs it
    // too, so this is checked before either.
    if !forge_sandbox::docker_available() {
        eprintln!(
            "flowd: refusing to start: `docker version` did not succeed. flowd's uid must be \
             able to reach the docker socket (see scripts/install-flowd.sh's SupplementaryGroups \
             docker setting) before it can serve run_step requests."
        );
        return ExitCode::FAILURE;
    }

    eprintln!("{}", startup.step("docker_probe"));
    // §3 / `flowd-network-egress-self-provisioned`: "flowd provisions (not
    // merely checks for) the named egress network ... itself, at startup,
    // rather than refusing over their absence." Checked here, after
    // `docker_available` (a `docker network create`/`inspect` needs docker
    // to answer at all) and before anything else touches docker — a node
    // that grants no network access at all never applies `egress_network`
    // to anything, so this is skipped entirely when `network_grants` is
    // empty (`selfcheck::provision_egress_network`'s own doc comment). This
    // call is safe to run in both the winner and the loser of the
    // unix-socket bind race below (`ensure_network` is idempotent and race
    // tolerant, `crate::spawn::ensure_network`'s own doc comment) — unlike
    // the proxy listener itself, which only the race's winner starts, see
    // below.
    if let Err(failure) = forge_flowd::selfcheck::provision_egress_network(
        config.network_grants.len(),
        &config.egress_network,
        forge_flowd::spawn::ensure_network,
    ) {
        eprintln!("flowd: refusing to start: {failure}");
        return ExitCode::FAILURE;
    }

    eprintln!("{}", startup.step("egress_network"));
    if let Some(line) = config.legacy_authority_diagnostic(forge_flowd::config::unix_now()) {
        eprintln!("{line}");
    }

    let listener = if config.is_legacy_listener_disabled() {
        eprintln!("flowd: legacy UID listener is disabled (isolated v2 mode)");
        None
    } else {
        match server::bind(&config.socket) {
            Ok(listener) => {
                eprintln!("flowd: listening on {}", config.socket.display());
                Some(listener)
            }
            Err(server::BindError::LostRace) => {
                // `flowd-lazy-spawn`, `docs/technical/lazy-spawn.md` §4: another
                // flowd already won the bind() race for this socket path. This
                // is not a failure — "make sure something is listening" is
                // already true — so the loser exits cleanly.
                eprintln!(
                    "flowd: another flowd is already listening on {} — exiting",
                    config.socket.display()
                );
                return ExitCode::SUCCESS;
            }
            Err(server::BindError::Io(e)) => {
                eprintln!(
                    "flowd: refusing to start: could not bind {}: {e}",
                    config.socket.display()
                );
                return ExitCode::FAILURE;
            }
        }
    };

    eprintln!("{}", startup.step("socket_bind"));
    // `concurrent-ci-runs-killed-together`: the sweep below runs only once
    // this process holds the socket (the `bind` above, which a second flowd
    // loses and exits on). It used to run first, so a flowd started against
    // a run_root another flowd was already serving — forge-ci's lazy spawn
    // reached from a test, on 2026-10-10 — reconciled that daemon's live
    // CI containers as orphans and `docker rm -f`'d every one of them.
    // §8: "flowd crashes mid-run. On next start, before accepting: docker ps
    // --filter label=flowd.run → docker rm -f each; rm -rf run_root/*." Done
    // here, after the self-check and the docker check, and strictly before
    // `server::bind`/`serve` — no connection is ever accepted before this
    // returns.
    // `runtime-name-reconcile`: containers and workspaces of attempts that
    // are still live in the durable store are left for the engine's
    // by-name reconciliation (`engine.reconcile()` below), never swept.
    let live_attempts = forge_flowd::runtime_identity::live_attempt_ids_at(
        &durable_dir,
        config.installation.as_deref().unwrap_or("installation-42"),
    );
    match forge_flowd::reconcile::reconcile_orphans_keeping(&config.run_root, &live_attempts) {
        Ok(report) => {
            // `concurrent-ci-runs-killed-together`: every container this
            // sweep removed was someone's run. Say so in the run ledger, by
            // run id, so an exit 137 there reads as interrupted by this
            // flowd's start rather than as an unexplained failure.
            let stopped_by = format!(
                "flowd startup reconcile ({}): orphan of a previous instance",
                forge_core::GIT_COMMIT
            );
            for run_id in report.removed_runs.iter().filter(|r| !r.is_empty()) {
                let line = forge_flowd::ledger::RunLedgerLine {
                    ts: forge_flowd::config::unix_now().to_string(),
                    run_id: run_id.clone(),
                    uid: unsafe { libc::getuid() },
                    project: String::new(),
                    sha: String::new(),
                    workflow_hash: String::new(),
                    step_id: String::new(),
                    exit_code: Some(137),
                    duration_ms: 0,
                    stopped_by: Some(stopped_by.clone()),
                    secrets: Vec::new(),
                    network: false,
                    profile: install_profile,
                    execution_profile: String::new(),
                    workflow_source: None,
                    group: None,
                };
                if let Err(e) = forge_flowd::ledger::append(&config.log_root, &line) {
                    eprintln!("flowd: could not record the reconciled run {run_id}: {e}");
                }
            }
            if !report.removed_containers.is_empty() || !report.removed_run_entries.is_empty() {
                eprintln!(
                    "flowd: reconciled {} orphaned container(s) and {} leftover run \
                     director{}y from a previous run",
                    report.removed_containers.len(),
                    report.removed_run_entries.len(),
                    if report.removed_run_entries.len() == 1 {
                        ""
                    } else {
                        "ies"
                    }
                );
            }
        }
        Err(e) => {
            eprintln!("flowd: refusing to start: could not reconcile orphaned state: {e}");
            return ExitCode::FAILURE;
        }
    }

    // Orphans are gone now, so every process left at this uid must be explained.
    let protection = match &closed_account {
        Some(closed) => {
            let guard = std::sync::Arc::new(forge_flowd::closed_account::ProtectionGuard::new(
                closed,
                &live_attempts,
            ));
            let watched = guard.check_now().and_then(|()| {
                guard
                    .watch()
                    .map_err(|e| format!("no scanning thread: {e}"))
            });
            if let Err(message) = watched {
                eprintln!("flowd: refusing to start: {message}");
                return ExitCode::FAILURE;
            }
            Some(guard)
        }
        None => None,
    };

    eprintln!("{}", startup.step("orphan_reconcile"));
    // `ci-ephemeral-target-partitions`: per-run build directories under flowd's
    // own cache root whose owning run is gone (a killed run, this daemon's
    // previous incarnation) are removed now. Cache roots chosen by clients
    // are swept by `forgectl ci prune`, which knows them.
    {
        let now = forge_flowd::config::unix_now();
        let runs = forge_core::cache::run_dirs(&config.cache_root, now);
        let orphans = forge_core::cache::orphaned_run_dirs(&runs);
        let mut freed = 0u64;
        for dir in &orphans {
            if let Ok(bytes) = forge_core::cache::remove_run_dir(dir) {
                freed += bytes;
            }
        }
        if !orphans.is_empty() {
            eprintln!(
                "flowd: removed {} orphaned run build director{} ({} bytes) from a previous run",
                orphans.len(),
                if orphans.len() == 1 { "y" } else { "ies" },
                freed
            );
        }
    }

    eprintln!("{}", startup.step("cache_sweep"));
    // `egress_enforcement` (default `shared_proxy`) picks how a grant with
    // no `proxy:` is confined; see `forge_flowd::egress_enforcement`.
    let policy_mode = config.egress_enforcement.is_policy_proxy();
    let needs_self_provisioned_proxy = config
        .network_grants
        .iter()
        .any(|grant| grant.proxy.is_none());
    // `flowd-network-egress-self-provisioned`: the self-provisioned proxy
    // is started only here — after `server::bind` above has already
    // resolved the unix-socket bind race — never by whichever process loses
    // that race (it already returned above). This is deliberate, not
    // incidental: `crate::proxy`'s own doc comment explains why a
    // host-process listener needs no crash reconciliation the way a spawned
    // proxy *container* would, but that property ("at most one instance,
    // ever") only holds if at most one flowd process ever attempts to bind
    // it — starting it post-race is what guarantees that (criterion 5's "no
    // duplicate proxy instance, no orphaned one").
    //
    // Only started at all when some `NetworkGrant` actually needs it —
    // criterion 4's "an explicit `proxy` override" path needs no listener
    // of flowd's own; a config where every grant sets its own `proxy` never
    // pays for one.
    let mut proxy_server: Option<forge_flowd::proxy::ProxyServer> = None;
    let default_proxy: Option<String> = if needs_self_provisioned_proxy && !policy_mode {
        let gateway = match forge_flowd::spawn::network_gateway(&config.egress_network) {
            Ok(gateway) => gateway,
            Err(message) => {
                eprintln!(
                    "flowd: refusing to start: could not read egress network '{}'s gateway \
                     address to bind the self-provisioned proxy to: {message}",
                    config.egress_network
                );
                return ExitCode::FAILURE;
            }
        };
        // §5.2's "re-read from disk on every request" applied to the
        // self-provisioned proxy's own allowlist too (`crate::proxy::
        // ProxyServer::start`'s own doc comment): a live edit to
        // `network_grants[].allow` takes effect on this proxy's very next
        // connection, no restart needed.
        let allow_config_path = config_path.clone();
        let allow_provider = move || -> Vec<String> {
            forge_flowd::config::load_flowd_config(&allow_config_path)
                .map(|c| forge_flowd::network::self_provisioned_allowlist(&c.network_grants))
                .unwrap_or_else(|e| {
                    eprintln!(
                        "flowd: proxy: config.yaml unreadable mid-run, treating as an empty \
                         allowlist: {e}"
                    );
                    Vec::new()
                })
        };
        match forge_flowd::proxy::ProxyServer::start(gateway, allow_provider) {
            Ok(server) => {
                let url = server.proxy_url();
                eprintln!(
                    "flowd: self-provisioned egress proxy listening on {url} (egress network \
                     '{}')",
                    config.egress_network
                );
                proxy_server = Some(server);
                Some(url)
            }
            Err(e) => {
                eprintln!(
                    "flowd: refusing to start: could not bind the self-provisioned egress proxy \
                     on {gateway}: {e}"
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    // Kept alive for the rest of `main` — which ends only in
    // `server::serve` below, a function that never returns
    // (`-> !`: either an infinite accept loop or `std::process::exit`) — so
    // this is never dropped before the process itself exits. See
    // `proxy::ProxyServer`'s own doc comment for why that is exactly the
    // lifetime criterion 5 requires.
    let _proxy_server = proxy_server;

    // `egress-policy-proxy-wiring`: one proxy listener per distinct egress
    // policy digest, started only here (after the bind race is resolved, so
    // at most one flowd ever owns them) and refreshed whenever the grants
    // file is re-read (`grants_for_request` below). A grant with an
    // explicit `proxy:` needs none of this and never pays for it.
    let egress_wiring: Option<std::sync::Arc<forge_flowd::egress_wiring::EgressWiring>> =
        if needs_self_provisioned_proxy && policy_mode {
            let gateway = match forge_flowd::spawn::network_gateway(&config.egress_network) {
                Ok(gateway) => gateway,
                Err(message) => {
                    eprintln!(
                        "flowd: refusing to start (egress_enforcement: policy_proxy): could not read egress network '{}'s gateway \
                         address to bind the egress policy proxies to: {message}",
                        config.egress_network
                    );
                    return ExitCode::FAILURE;
                }
            };
            let subnet = match forge_flowd::spawn::network_subnet(&config.egress_network)
                .and_then(|text| forge_flowd::egress_wiring::parse_subnet(&text))
            {
                Ok(subnet) => subnet,
                Err(message) => {
                    eprintln!(
                        "flowd: refusing to start (egress_enforcement: policy_proxy): could not read egress network '{}'s IPv4 \
                         subnet: {message}",
                        config.egress_network
                    );
                    return ExitCode::FAILURE;
                }
            };
            let proxies = forge_flowd::egress_policy::PolicyProxies::new(
                gateway,
                forge_flowd::egress_policy::EgressEnv::system(),
            );
            let wiring = forge_flowd::egress_wiring::EgressWiring::new(
                proxies,
                gateway,
                subnet,
                std::sync::Arc::new(forge_sandbox::egress::SystemRunner),
            );
            match wiring.refresh(&config.network_grants) {
                Ok(digests) => eprintln!(
                    "flowd: egress policy proxies listening on {gateway} for {} policy \
                     digest(s) (egress network '{}')",
                    digests.len(),
                    config.egress_network
                ),
                Err(e) => {
                    eprintln!(
                        "flowd: refusing to start (egress_enforcement: policy_proxy): could not bind the egress policy proxies on \
                         {gateway}: {e}"
                    );
                    return ExitCode::FAILURE;
                }
            }
            Some(std::sync::Arc::new(wiring))
        } else {
            None
        };

    eprintln!("{}", startup.step("egress_proxy"));
    let roots = ServerRoots {
        run_root: config.run_root.clone(),
        cache_root: config.cache_root.clone(),
        log_root: config.log_root.clone(),
        default_proxy,
        egress: egress_wiring.clone(),
        profile: install_profile,
    };
    let idle_timeout = std::time::Duration::from_secs(config.idle_timeout_secs);
    let socket_path = config.socket.clone();
    // §5.2's "re-read from disk on every request" — applied to
    // `capability_grants`/`network_grants`/`egress_network` here too, so a
    // live grant edit (or a renamed egress network) takes effect on the
    // next connection without a restart.
    let grants_config_path = config_path.clone();
    let wiring_for_request = egress_wiring.clone();
    let grants_for_request = move || {
        load_flowd_config(&grants_config_path)
            .inspect(|c| {
                // A re-read grants file refreshes the listener set: a
                // changed allowlist gets a new listener and the old one
                // stops, equal policies share one.
                if let Some(wiring) = &wiring_for_request {
                    if let Err(e) = wiring.refresh(&c.network_grants) {
                        eprintln!("flowd: could not refresh the egress policy proxies: {e}");
                    }
                }
            })
            .map(|c| server::NodeGrants {
                config_path: grants_config_path.clone(),
                capability_grants: c.capability_grants,
                network_grants: c.network_grants,
                egress_network: c.egress_network,
                secret_grants: c.secret_grants,
                docker_api: c.docker_api,
                oci_registry: c.oci_registry,
                host_registry: forge_flowd::oci_registry::host_registry(),
            })
            .unwrap_or_else(|e| {
                eprintln!("flowd: config.yaml unreadable mid-run, treating as no grants: {e}");
                server::NodeGrants {
                    config_path: grants_config_path.clone(),
                    ..Default::default()
                }
            })
    };
    let installation = config
        .installation
        .clone()
        .unwrap_or_else(|| "installation-42".to_string());

    // `signed-receipts`: the dedicated receipt key, generated on first use
    // under the install profile's key custody path and never shared with
    // the TLS key or the push credential. Only a `Succeeded` attempt is
    // ever signed with it (`receipt::ReceiptKey::sign_attempt`).
    let mut receipt_key_from_systemd = None;
    if let Some(key) = handed_key.take() {
        let others: Vec<&std::path::Path> = config.tls_key.as_deref().into_iter().collect();
        match key.into_key(&installation, &others) {
            Ok(key) => receipt_key_from_systemd = Some(key),
            Err(message) => {
                eprintln!("flowd: refusing to start: {message}");
                return ExitCode::FAILURE;
            }
        }
    }
    let receipt_key_path = config
        .receipt_key
        .clone()
        .unwrap_or_else(|| forge_flowd::receipt::default_key_path(install_profile, &config_path));
    if let Err(message) = forge_flowd::receipt::check_key_distinctness(
        Some(&receipt_key_path),
        config.tls_cert.as_deref(),
        config.tls_key.as_deref(),
        config.push.as_ref().map(|p| p.key.as_path()),
        None,
    ) {
        eprintln!("flowd: refusing to start: {message}");
        return ExitCode::FAILURE;
    }
    let loaded_key = match receipt_key_from_systemd {
        Some(key) => {
            eprintln!(
                "flowd: receipt key {} from systemd (public key {})",
                key.key_id(),
                key.public_key_hex()
            );
            Ok((key, None))
        }
        None => forge_flowd::receipt::ReceiptKey::load_or_generate(
            &receipt_key_path,
            None,
            installation.clone(),
        )
        .map(|(key, created)| (key, Some(created))),
    };
    let receipt_key = match loaded_key {
        Ok((key, None)) => std::sync::Arc::new(key),
        Ok((key, Some(created))) => {
            eprintln!(
                "flowd: receipt key {} at {} ({}; public key {})",
                key.key_id(),
                receipt_key_path.display(),
                if created { "generated" } else { "loaded" },
                key.public_key_hex()
            );
            std::sync::Arc::new(key)
        }
        Err(message) => {
            eprintln!("flowd: refusing to start: receipt key: {message}");
            return ExitCode::FAILURE;
        }
    };

    eprintln!("{}", startup.step("receipt_key"));
    let durable = match forge_flowd_proto_grpc::DurableStore::create_or_open(
        &durable_dir,
        &installation,
        forge_flowd_proto_grpc::DurableConfig::with_control_plane(config.control_plane.clone()),
    ) {
        Ok(store) => Some(std::sync::Arc::new(store)),
        Err(e) => {
            eprintln!(
                "flowd: refusing to start: {}",
                durable_root_failure(&durable_dir, &config_path, &e.to_string())
            );
            return ExitCode::FAILURE;
        }
    };
    // `revoke-everywhere-wiring`: the authority flowd serves, over
    // `log_root/revocation-state.json` with the production effects. The run
    // path reads the same state file, so an applied order refuses the next
    // delivery. The network listener is opt-in.
    let revocation_authority = std::sync::Arc::new(forge_flowd::revocation::Authority::new(
        config.log_root.join(forge_flowd::revocation::STATE_FILE),
        forge_flowd::revocation::ProdEffects::new(durable.clone()),
    ));
    let _revocation_listener = match start_revocation_listener(&config, revocation_authority) {
        Ok(l) => l,
        Err(message) => {
            eprintln!("flowd: refusing to start: revocation listener: {message}");
            return ExitCode::FAILURE;
        }
    };
    // `flowd-reuse-receipt`: `mode: enforce` needs the owner's approval in policy.yaml and that same sample in this
    // flowd's own shadow log. Without a `mode: enforce` entry this reads nothing.
    // A policy that does not load holds no approval, so it admits nothing.
    let reuse_policy = forge_flowd::config::load_policy_config(&policy_path)
        .map(|policy| policy.check_reuse)
        .unwrap_or_default();
    let shadow_dir = durable.as_ref().map(|d| d.storage_dir().to_path_buf());
    let reuse_enforced = match forge_flowd::reuse_enforce::admit_enforcement(
        &reuse_policy,
        &shadow_dir.unwrap_or_default(),
        &|id| durable.as_ref()?.load_attempt(&id).ok().flatten(),
        install_profile,
        forge_flowd::config::unix_now(),
    ) {
        Ok(admitted) => admitted,
        Err(message) => {
            eprintln!("flowd: refusing to start: {message}");
            return ExitCode::FAILURE;
        }
    };
    let shared_session_store = durable
        .as_ref()
        .map(|d| forge_flowd_proto_grpc::SessionStore::with_durable(std::sync::Arc::clone(d)));

    eprintln!("{}", startup.step("durable_store"));
    // `flowd-gate-authority`, §5.2: "Both files are re-read from disk on
    // every request" — `policy.yaml` here, alongside `config.yaml`'s own
    // `push`/`repos_root` above, both fresh on every `gate` request, exactly
    // as `grants_for_request` above already does for the run_step grants.
    let gate_config_path = config_path.clone();
    let gate_policy_path = policy_path.clone();
    let gate_session_store = shared_session_store.clone();
    let gate_durable = durable.clone();
    let gate_execution_profiles = execution_profiles.clone();
    let gate_receipt_key = std::sync::Arc::clone(&receipt_key);
    let gate_context_for_request = move || {
        let policy_cfg = forge_flowd::config::load_policy_config(&gate_policy_path);
        let policy = policy_cfg
            .as_ref()
            .map(|p| p.gate.clone())
            .unwrap_or_else(|e| {
                eprintln!("flowd: policy.yaml unreadable mid-run, treating as no policy: {e}");
                Vec::new()
            });
        let registered_projects = policy_cfg
            .and_then(|p| {
                forge_flowd::execution::validate_registered_projects(&p.projects)
                    .map_err(|e| e.to_string())
            })
            .unwrap_or_default();
        let loaded_cfg = load_flowd_config(&gate_config_path).ok();
        let legacy_mode = loaded_cfg
            .as_ref()
            .map(|c| c.effective_legacy_listener_mode_at(forge_flowd::config::unix_now()))
            .unwrap_or(forge_flowd::config::LegacyListenerMode::LegacyUid);
        let (raw_push, repos_root, trust) = loaded_cfg
            .map(|c| (c.push, c.repos_root, c.trust))
            .unwrap_or_else(|| {
                (
                    None,
                    forge_flowd::config::default_repos_root(),
                    forge_flowd::config::TrustConfig::default(),
                )
            });
        // Retained v1 endpoint is explicit, bounded, visibly legacy and cannot share
        // protected credentials or effects that exceed the v2 session path.
        let push = if legacy_mode == forge_flowd::config::LegacyListenerMode::LegacyUid {
            None
        } else {
            raw_push
        };
        forge_flowd::gate::GateContext {
            policy,
            push,
            repos_root,
            registered_projects,
            durable: gate_durable.clone(),
            legacy_listener_mode: Some(legacy_mode),
            session_store: gate_session_store.clone(),
            execution_profiles: gate_execution_profiles.clone(),
            install_profile,
            receipt_key: Some(std::sync::Arc::clone(&gate_receipt_key)),
            policy_path: Some(gate_policy_path.clone()),
            config_path: Some(config_path.clone()),
            trust,
        }
    };

    if config.endpoint.is_some() && (config.tls_cert.is_none() || config.tls_key.is_none()) {
        eprintln!(
            "flowd: refusing to start: endpoint is configured for v2 authority but tls_cert or \
             tls_key is missing"
        );
        return ExitCode::FAILURE;
    }

    let _grpc_thread = if let (Some(cert_path), Some(key_path)) =
        (&config.tls_cert, &config.tls_key)
    {
        let cert = match std::fs::read_to_string(cert_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "flowd: refusing to start: read tls_cert {}: {e}",
                    cert_path.display()
                );
                return ExitCode::FAILURE;
            }
        };
        let key = match std::fs::read_to_string(key_path) {
            Ok(k) => k,
            Err(e) => {
                eprintln!(
                    "flowd: refusing to start: read tls_key {}: {e}",
                    key_path.display()
                );
                return ExitCode::FAILURE;
            }
        };
        // tonic's server picks rustls's process-level CryptoProvider at the
        // first handshake. This binary links both `ring` and `aws-lc-rs`
        // through its dependency graph, so rustls cannot choose one from
        // crate features and panics the accept task instead — every TLS
        // client was refused at the handshake, which the in-process tests
        // never saw because the client crate installs the provider for
        // the whole process (`clean-vm-install-test` caught it against the
        // installed daemon). Install `ring` before the listener exists.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = tonic::transport::Identity::from_pem(cert, key);
        let addr: std::net::SocketAddr = config
            .endpoint
            .as_deref()
            .and_then(|ep| {
                let stripped = ep
                    .strip_prefix("https://")
                    .or_else(|| ep.strip_prefix("http://"))
                    .unwrap_or(ep);
                stripped.parse().ok()
            })
            .unwrap_or_else(|| "127.0.0.1:7443".parse().unwrap());

        let policy_cfg = forge_flowd::config::load_policy_config(&policy_path).unwrap_or_default();
        let projects = forge_flowd::execution::validate_registered_projects(&policy_cfg.projects)
            .unwrap_or_default();
        // Plan: forge prototype plan, owner decision 21 (23 December 2026): hosted projects.
        // Intent: an operator sees at startup that projects may be admitted later, and from where.
        // Approach: one line. The engine takes the rule itself in `with_policy` below.
        // Status: implemented, compile only, untested.
        if let Some(rule) = &policy_cfg.hosted_projects {
            eprintln!("{}", rule.startup_line());
        }
        let engine_durable = durable.clone().unwrap_or_else(|| {
            std::sync::Arc::new(
                forge_flowd_proto_grpc::DurableStore::new_in_memory(
                    &installation,
                    forge_flowd_proto_grpc::DurableConfig::with_control_plane(
                        config.control_plane.clone(),
                    ),
                )
                .expect("durable store"),
            )
        });
        // `control-plane-budgets`: `control_plane.result_retention_secs`.
        let _retention_sweeper = forge_flowd::control_plane::spawn_retention_sweeper(
            std::sync::Arc::clone(&engine_durable),
            &config.control_plane,
        );
        // `execution-watchdog`: the independent watchdog beside our socket,
        // or an in-process stand-in that reports the node degraded.
        let (attempt_watchdog, external) = match forge_flowd::watchdog::production_watchdog(
            &config.socket,
            engine_durable.storage_dir(),
        ) {
            Ok(pair) => pair,
            Err(message) => {
                eprintln!("flowd: refusing to start: watchdog: {message}");
                return ExitCode::FAILURE;
            }
        };
        let application_policy = forge_flowd::execution::application_request_policy(
            &projects,
            engine_durable.request_policy(),
        );
        let mut engine = forge_flowd::execution::AttemptEngine::new(
            projects,
            std::sync::Arc::clone(&engine_durable),
            config.repos_root.clone(),
            config.run_root.clone(),
        );
        if let Some(guard) = protection {
            engine = engine.with_protection(guard);
        }
        if let Some(runner) = &fastenv_runner {
            // The supervisor answers from the runner's own step files, so no Docker call decides a step's fate.
            engine = engine
                .with_step_runner(runner.clone())
                .with_runtime_supervisor(std::sync::Arc::new(
                    forge_flowd::step_fastenv::FastenvRuntimeSupervisor::new(
                        config.run_root.clone(),
                    ),
                ))
                .with_docker_probe(std::sync::Arc::new(|| true));
        }
        let engine = std::sync::Arc::new(
            engine
                .with_install_profile(install_profile)
                .with_policy(&policy_cfg)
                .with_reuse_enforcement(reuse_enforced)
                .with_execution_profiles(execution_profiles.clone())
                .with_cache_root(config.cache_root.clone())
                .with_build_store(match &config.step_runtime {
                    forge_flowd::step_fastenv::StepRuntimeConfig::FastenvExec {
                        build_store,
                        ..
                    } => build_store.clone(),
                    forge_flowd::step_fastenv::StepRuntimeConfig::Docker => None,
                })
                .with_sharp_selection(match &config.step_runtime {
                    forge_flowd::step_fastenv::StepRuntimeConfig::FastenvExec {
                        sharp_selection,
                        ..
                    } => sharp_selection.clone(),
                    forge_flowd::step_fastenv::StepRuntimeConfig::Docker => None,
                })
                .with_build_context_grants(config.build_contexts.clone())
                .with_receipt_key(std::sync::Arc::clone(&receipt_key))
                .with_attempt_watchdog(attempt_watchdog),
        );

        if let Err(e) = engine.reconcile() {
            eprintln!("flowd: failed to reconcile attempts: {}", e);
        }
        if !external {
            engine.set_degraded(true);
        }
        engine.start_reaper();

        let session_store_instance = shared_session_store
            .clone()
            .unwrap_or_else(|| forge_flowd_proto_grpc::SessionStore::new(&installation));
        session_store_instance
            .durable()
            .set_request_policy(application_policy);
        let gate_engine = std::sync::Arc::new(forge_flowd::gate::GateEngine::new(
            gate_context_for_request.clone(),
            config.log_root.clone(),
        ));
        let flowd_svc = forge_flowd_proto_grpc::FlowdService::new_with_session_store(
            &installation,
            session_store_instance.clone(),
        )
        .with_execution_backend(engine)
        .with_gate_backend(gate_engine)
        .with_install_profile(install_profile)
        .with_control_plane_budgets(config.control_plane.clone())
        .with_build_commit(forge_core::GIT_COMMIT);
        // `ctx-flowd-service`: the context domain service, on the same
        // authenticated carrier and the same session store. A root that cannot
        // be opened leaves the context service off and says so; it never
        // stops the execution service.
        let context_svc = match forge_flowd::context_host::ContextHost::open(
            &config.context_root,
            config.control_plane.clone(),
            install_profile,
        ) {
            Ok(host) => Some(
                forge_flowd::context_service::ContextGrpc::new(
                    std::sync::Arc::new(host),
                    session_store_instance.clone(),
                )
                .create_server(),
            ),
            Err(e) => {
                eprintln!(
                    "flowd: context service disabled: {}: {e}",
                    config.context_root.display()
                );
                None
            }
        };
        let admin_svc = forge_flowd_proto_grpc::FlowdAdminService::new(session_store_instance)
            .with_control_plane_budgets(config.control_plane.clone());

        eprintln!("flowd: v2 authority listening on {} (TLS)", addr);
        Some(std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(async move {
                let _ = tonic::transport::Server::builder()
                    .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
                    .expect("tls config")
                    .add_service(flowd_svc.create_server())
                    .add_service(admin_svc.create_server())
                    .add_optional_service(context_svc)
                    .serve(addr)
                    .await;
            });
        }))
    } else {
        None
    };

    eprintln!("{}", startup.step("v2_authority"));
    // Criterion 10: The daemon startup budget is measured and recorded (<= 2.0s).
    let startup_elapsed = startup_start.elapsed();
    eprintln!(
        "flowd: startup completed in {:.4}s (budget <= 2.0s)",
        startup_elapsed.as_secs_f64()
    );

    if let Some(listener) = listener {
        // `ci-scheduled-and-tag-triggered-runs`: flowd owns the clock for
        // `schedule:` profiles and runs `on_tag:` profiles after its own tag
        // pushes (`forge_flowd::triggers`).
        forge_flowd::triggers::spawn_scheduler(
            config.log_root.clone(),
            std::sync::Arc::new(forge_flowd::triggers::ConfinedRunner {
                roots: roots.clone(),
                grants: grants_for_request.clone(),
            }),
        );
        server::serve(
            listener,
            &socket_path,
            idle_timeout,
            &roots,
            grants_for_request,
            gate_context_for_request,
        );
    } else if let Some(grpc_thread) = _grpc_thread {
        eprintln!("flowd: running v2 authority with legacy listener disabled");
        let _ = grpc_thread.join();
        ExitCode::SUCCESS
    } else {
        eprintln!("flowd: neither legacy listener nor v2 authority endpoint is active");
        ExitCode::FAILURE
    }
}

/// `flowd --config <path>`; defaults to the same-user config
/// (`$XDG_CONFIG_HOME/flowd/config.yaml`). No other
/// flags — a socket-path override belongs to config.yaml, not the CLI
/// (criterion 2's "configuration, not a constant" applies to flowd's own
/// side too).
/// `flowd bootstrap operator`: mint the installation's first operator
/// credential, or replace a lost one (`--recover --privileged`, root only). Local disk,
/// never the network — see `crate::bootstrap`.
fn bootstrap_command(args: &[String]) -> ExitCode {
    if args.first().map(|s| s.as_str()) != Some("operator") {
        eprintln!(
            "Usage: flowd bootstrap operator [--config <path>] [--out <file>] [--recover] [--privileged]"
        );
        return ExitCode::FAILURE;
    }
    let rest = &args[1..];
    let config_path = match parse_config_path(rest.iter().cloned()) {
        Ok(path) => path,
        Err(message) => {
            eprintln!("flowd: bootstrap: {message}");
            return ExitCode::FAILURE;
        }
    };
    let out = rest
        .iter()
        .position(|a| a == "--out")
        .and_then(|i| rest.get(i + 1).cloned())
        .map(PathBuf::from);
    let recover = rest.iter().any(|a| a == "--recover");
    let privileged = rest.iter().any(|a| a == "--privileged");
    let request = forge_flowd::bootstrap::BootstrapRequest {
        config_path,
        out,
        recover,
        privileged,
    };
    match forge_flowd::bootstrap::run(&request, forge_flowd::bootstrap::Invoker::real()) {
        Ok(outcome) => {
            for line in outcome.lines() {
                println!("flowd: bootstrap: {line}");
            }
            if outcome.written_to.is_none() {
                // The one place the secret is ever shown: stdout, once.
                println!("{}", outcome.bearer_token.as_str());
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("flowd: bootstrap: {message}");
            ExitCode::FAILURE
        }
    }
}

/// `flowd grants list`: print the node's grant inventory.
fn grants_command(args: &[String]) -> ExitCode {
    if args.first().map(|s| s.as_str()) != Some("list") {
        eprintln!("Usage: flowd grants list [--config <path>] [--json] [--session-token <t>]");
        return ExitCode::FAILURE;
    }
    let rest = &args[1..];
    let config_path = match parse_config_path(rest.iter().cloned()) {
        Ok(path) => path,
        Err(message) => {
            eprintln!("flowd: cannot read config: {message}");
            return ExitCode::FAILURE;
        }
    };
    let token = rest
        .iter()
        .position(|a| a == "--session-token")
        .and_then(|i| rest.get(i + 1).cloned());
    let socket = match load_flowd_config(&config_path) {
        Ok(c) => c.socket,
        Err(e) => {
            eprintln!("flowd: cannot read config: {e}");
            return ExitCode::FAILURE;
        }
    };
    use forge_flowd::grants_inventory::{fetch, render_table, GrantsListResponse};
    match fetch(&socket, token) {
        Ok(GrantsListResponse::Done {
            policy_generation,
            grants,
        }) => {
            if rest.iter().any(|a| a == "--json") {
                println!(
                    "{}",
                    serde_json::json!({"policy_generation": policy_generation, "grants": grants})
                );
            } else {
                print!("{}", render_table(&policy_generation, &grants));
            }
            ExitCode::SUCCESS
        }
        Ok(GrantsListResponse::Refused { reason }) => {
            eprintln!("flowd: {reason}");
            ExitCode::FAILURE
        }
        Ok(GrantsListResponse::Error { message, .. }) => {
            eprintln!("flowd: {message}");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("flowd: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Whether `--version`/`-V` appears anywhere in `args`.
///
/// Answered before the config is read, and *before* `parse_config_path`,
/// which ignores unrecognised flags — that fall-through is what made
/// `flowd --config <path> --version` start the daemon instead of printing a
/// version.
fn wants_version(args: &[String]) -> bool {
    args.iter().any(|a| a == "--version" || a == "-V")
}

/// Whether `--help`/`-h` appears anywhere in `args`. Same reasoning as
/// [`wants_version`].
fn wants_help(args: &[String]) -> bool {
    args.iter().any(|a| a == "--help" || a == "-h")
}

/// `--config <path>`, else `--system` (the system install's config, the one
/// explicit way to reach that tree, `ctl-unprivileged-by-default`), else the
/// same-user default. Naming both is refused rather than picking one.
fn parse_config_path(args: impl Iterator<Item = String>) -> Result<PathBuf, String> {
    let mut config = None;
    let mut system = false;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if arg == "--config" {
            if let Some(path) = args.next() {
                config.get_or_insert(PathBuf::from(path));
            }
        } else if let Some(path) = arg.strip_prefix("--config=") {
            config.get_or_insert(PathBuf::from(path));
        } else if arg == "--system" {
            system = true;
        }
    }
    match (config, system) {
        (Some(_), true) => Err("--system and --config name two configs; pass one".to_string()),
        (Some(path), false) => Ok(path),
        (None, true) => Ok(forge_core::config::FlowdLayout::system().config),
        (None, false) => default_config_path(),
    }
}

/// Opt-in revocation listener: nothing is opened unless `revocation_listen`
/// is set, and it is refused without a usable shared key.
fn start_revocation_listener(
    config: &forge_flowd::config::FlowdConfig,
    authority: std::sync::Arc<
        forge_flowd::revocation::Authority<forge_flowd::revocation::ProdEffects>,
    >,
) -> Result<Option<forge_core::revocation_net::Listener>, String> {
    let Some(addr) = &config.revocation_listen else {
        return Ok(None);
    };
    let key_path = config
        .revocation_key_file
        .as_ref()
        .ok_or_else(|| "revocation_listen needs revocation_key_file".to_string())?;
    let key = forge_core::revocation_net::read_key(key_path)?;
    let listener = std::net::TcpListener::bind(addr).map_err(|e| format!("{addr}: {e}"))?;
    let handler = std::sync::Arc::new(move |req| {
        forge_flowd::revocation::handle_request(
            &authority,
            req,
            forge_flowd::control_plane::unix_now(),
        )
    });
    forge_core::revocation_net::Listener::spawn(listener, key, handler).map(Some)
}

/// The refusal for a durable root flowd cannot open: the path, the error,
/// and the two ways to fix it. The config named is the one this daemon
/// loaded (`flowd-messages-name-loaded-config`).
fn durable_root_failure(dir: &std::path::Path, config: &std::path::Path, error: &str) -> String {
    format!(
        "durable store: cannot open durable_root {}: {error}. Create that directory \
         (writable by flowd's uid), or set `durable_root:` in {} to one that is.",
        dir.display(),
        config.display()
    )
}

/// Creates `dir` if absent and proves it is a writable directory, without
/// opening the store itself (that runs crash recovery, which only the
/// socket's owner may do).
fn probe_durable_root(dir: &std::path::Path, config: &std::path::Path) -> Result<(), String> {
    let fail = |e: std::io::Error| durable_root_failure(dir, config, &e.to_string());
    std::fs::create_dir_all(dir).map_err(fail)?;
    let probe = dir.join(format!(".flowd-probe-{}", std::process::id()));
    std::fs::write(&probe, b"").map_err(fail)?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// `flowd-messages-name-loaded-config`: a durable root refusal names the
    /// config this daemon loaded, and never a fixed root `etc` path.
    #[test]
    fn a_durable_root_refusal_names_the_loaded_config() {
        let loaded = std::path::Path::new("/home/u/.config/flowd/config.yaml");
        let refusal = durable_root_failure(
            std::path::Path::new("/home/u/.local/state/flowd/durable"),
            loaded,
            "Permission denied",
        );
        assert!(refusal.contains(&loaded.display().to_string()), "{refusal}");
        assert!(!refusal.contains("/etc/flowd"), "{refusal}");
    }

    #[test]
    fn version_is_recognised_on_its_own() {
        assert!(wants_version(&argv(&["--version"])));
        assert!(wants_version(&argv(&["-V"])));
        assert!(wants_help(&argv(&["--help"])));
        assert!(wants_help(&argv(&["-h"])));
    }

    /// The regression: `--version` after `--config` used to be swallowed by
    /// `parse_config_path`, so flowd started serving instead of answering.
    #[test]
    fn version_is_recognised_even_after_a_config_flag() {
        assert!(wants_version(&argv(&[
            "--config",
            "/tmp/c.yaml",
            "--version"
        ])));
        assert!(wants_version(&argv(&["--config=/tmp/c.yaml", "-V"])));
    }

    #[test]
    fn an_ordinary_serve_invocation_asks_for_neither() {
        assert!(!wants_version(&argv(&["--config", "/tmp/c.yaml"])));
        assert!(!wants_help(&argv(&["--config", "/tmp/c.yaml"])));
    }

    #[test]
    fn defaults_to_the_same_user_config_path() {
        let path = parse_config_path(std::iter::empty()).unwrap();
        let user = forge_core::config::FlowdLayout::user_from_process().unwrap();
        assert_eq!(path, user.config);
        assert_ne!(path, forge_core::config::FlowdLayout::system().config);
    }

    #[test]
    fn only_the_system_flag_reaches_the_system_config() {
        let system = forge_core::config::FlowdLayout::system().config;
        assert_eq!(
            parse_config_path(argv(&["--system"]).into_iter()).unwrap(),
            system
        );
        let err = parse_config_path(argv(&["--system", "--config", "/scratch/c.yaml"]).into_iter())
            .unwrap_err();
        assert!(err.contains("--system and --config"), "{err}");
        assert_ne!(parse_config_path(argv(&[]).into_iter()).unwrap(), system);
    }

    #[test]
    fn accepts_space_separated_config_flag() {
        let path = parse_config_path(
            vec![
                "--config".to_string(),
                "/scratch/etc/flowd/config.yaml".to_string(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(path, PathBuf::from("/scratch/etc/flowd/config.yaml"));
    }

    #[test]
    fn accepts_equals_form_config_flag() {
        let path = parse_config_path(
            vec!["--config=/scratch/etc/flowd/config.yaml".to_string()].into_iter(),
        )
        .unwrap();
        assert_eq!(path, PathBuf::from("/scratch/etc/flowd/config.yaml"));
    }
}
