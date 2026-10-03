//! `credd`: runs the core's local Unix socket daemon.
//!
//! ```text
//! credd --socket PATH --allow-uid UID [--allow-uid UID ...] [--frame-deadline-ms MS]
//! ```
//!
//! At least one `--allow-uid` is required; there is no default peer. The
//! daemon removes its socket file on SIGINT or SIGTERM.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use credd_core::daemon::{Config, Daemon, DEFAULT_FRAME_DEADLINE};
use tokio::signal::unix::{signal, SignalKind};

const USAGE: &str =
    "usage: credd --socket PATH --allow-uid UID [--allow-uid UID ...] [--frame-deadline-ms MS]";

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Config, String> {
    let mut socket_path = None;
    let mut allowed_uids = BTreeSet::new();
    let mut frame_deadline = DEFAULT_FRAME_DEADLINE;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--socket" => socket_path = Some(PathBuf::from(value()?)),
            "--allow-uid" => {
                let v = value()?;
                let uid = v.parse().map_err(|_| format!("invalid UID {v:?}"))?;
                allowed_uids.insert(uid);
            }
            "--frame-deadline-ms" => {
                let v = value()?;
                let ms: u64 = v.parse().map_err(|_| format!("invalid deadline {v:?}"))?;
                if ms == 0 {
                    return Err("--frame-deadline-ms must be positive".into());
                }
                frame_deadline = Duration::from_millis(ms);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let socket_path = socket_path.ok_or("--socket is required")?;
    if allowed_uids.is_empty() {
        return Err("at least one --allow-uid is required".into());
    }
    Ok(Config {
        socket_path,
        allowed_uids,
        frame_deadline,
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let config = match parse_args(std::env::args().skip(1)) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("credd: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let socket_path = config.socket_path.clone();
    let daemon = match Daemon::bind(config) {
        Ok(daemon) => daemon,
        Err(e) => {
            eprintln!("credd: cannot bind {}: {e}", socket_path.display());
            return ExitCode::FAILURE;
        }
    };
    eprintln!("credd: listening on {}", socket_path.display());

    let (mut sigint, mut sigterm) = match (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) {
        (Ok(i), Ok(t)) => (i, t),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("credd: cannot install signal handlers: {e}");
            let _ = std::fs::remove_file(&socket_path);
            return ExitCode::FAILURE;
        }
    };
    let code = tokio::select! {
        result = daemon.run() => {
            if let Err(e) = result {
                eprintln!("credd: accept failed: {e}");
            }
            ExitCode::FAILURE
        }
        _ = sigint.recv() => ExitCode::SUCCESS,
        _ = sigterm.recv() => ExitCode::SUCCESS,
    };
    let _ = std::fs::remove_file(&socket_path);
    code
}
