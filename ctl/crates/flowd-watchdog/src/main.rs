//! `flowd-watchdog` — see the crate doc and `docs/technical/daemon.md` §4.2.
//!
//! ```text
//! flowd-watchdog [--system] [--config <json>] [--socket <path>] [--token <path>]
//!                [--registry <path>] [--grace-secs N] [--confirm-secs N]
//!                [--tick-millis N]
//! ```

// `workctl-flowd-tests-never-touch-real-home`: unit tests run under a
// scratch HOME and XDG dirs; see `forge_core::test_home`.
#[cfg(test)]
forge_core::scratch_home_ctor!();

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use flowd_watchdog::{Core, DockerRuntime, Registry, Runtime, Timings, WatchdogConfig};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("flowd-watchdog {}", env!("CARGO_PKG_VERSION"));
        println!();
        println!("The authority-owned execution watchdog (docs/technical/daemon.md §4.2).");
        println!();
        println!(
            "Usage: flowd-watchdog [--system] [--config <json>] [--socket <path>] [--token <path>]"
        );
        println!("                      [--registry <path>] [--grace-secs N] [--confirm-secs N]");
        println!("                      [--tick-millis N]");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("flowd-watchdog {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("flowd-watchdog: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let config_path = args
        .iter()
        .position(|a| a == "--config")
        .and_then(|i| args.get(i + 1))
        .map(std::path::PathBuf::from);
    // The same-user paths by default; the system install's only with
    // `--system` (`ctl-unprivileged-by-default`).
    let base = match config_path {
        Some(path) => WatchdogConfig::load(&path)?,
        None if args.iter().any(|a| a == "--system") => WatchdogConfig::system(),
        None => WatchdogConfig::default(),
    };
    let config = base.apply_args(args)?.require_paths()?;

    let registry = Registry::open(&config.registry)?;
    let token = flowd_watchdog::server::write_token(&config.token)?;
    let timings = Timings {
        grace: Duration::from_secs(config.grace_secs),
        confirm: Duration::from_secs(config.confirm_secs),
        poll: Duration::from_millis(250),
    };
    let core = Arc::new(Core::new(
        registry,
        Arc::new(DockerRuntime) as Arc<dyn Runtime>,
        token,
        timings,
    ));
    // Reconcile the registry against docker before serving: this does not
    // wait for, or ask, flowd.
    let (enforced, live) = core.reconcile_startup();
    eprintln!(
        "flowd-watchdog: registry {} reconciled ({enforced} enforced, {live} live); listening on {}",
        config.registry.display(),
        config.socket.display()
    );
    flowd_watchdog::server::serve(
        core,
        &config.socket,
        Duration::from_millis(config.tick_millis.max(50)),
    )
}
