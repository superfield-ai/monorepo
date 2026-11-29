//! `melt-web-host`: parses the flags and calls [`melt_web_host::Host::start`]. It reads no environment variable and
//! takes no key bytes.

use std::path::PathBuf;
use std::process::ExitCode;

use melt_web_host::{Config, Host};
use tokio::signal::unix::{signal, SignalKind};

const USAGE: &str = "usage: melt-web-host --listen <addr> --bundle <dir> --trusted-key <file>... --env <name> --name <name> --api-upstream <http://host:port> [--previous <dir>] [--no-transform]";

fn parse(args: impl Iterator<Item = std::ffi::OsString>) -> Result<Config, String> {
    let (mut listen, mut bundle, mut environment, mut name) = (None, None, None, None);
    let (mut upstream, mut previous, mut keys) = (None, None, Vec::new());
    let mut no_transform = false;
    let mut args = args;
    while let Some(flag) = args.next() {
        let flag = flag.to_string_lossy().into_owned();
        let slot = match flag.as_str() {
            "--listen" => &mut listen,
            "--bundle" => &mut bundle,
            "--env" => &mut environment,
            "--name" => &mut name,
            "--api-upstream" => &mut upstream,
            "--previous" => &mut previous,
            "--trusted-key" => {
                let value = args.next().ok_or("--trusted-key needs a value")?;
                keys.push(PathBuf::from(value));
                continue;
            }
            // The one flag with no value.
            "--no-transform" => {
                if std::mem::replace(&mut no_transform, true) {
                    return Err(format!("{flag} is given twice"));
                }
                continue;
            }
            _ => return Err(format!("unknown argument {flag}")),
        };
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        if slot.replace(value).is_some() {
            return Err(format!("{flag} is given twice"));
        }
    }
    let required = |slot: Option<std::ffi::OsString>, flag: &str| {
        slot.ok_or_else(|| format!("{flag} is required"))
    };
    let text = |slot, flag: &str| {
        required(slot, flag)?
            .into_string()
            .map_err(|_| format!("{flag} is not UTF-8"))
    };
    if keys.is_empty() {
        return Err("--trusted-key is required".into());
    }
    Ok(Config {
        listen: text(listen, "--listen")?
            .parse()
            .map_err(|_| "--listen is not an address such as 0.0.0.0:8080")?,
        bundle: required(bundle, "--bundle")?.into(),
        trusted_keys: keys,
        environment: text(environment, "--env")?,
        name: text(name, "--name")?,
        api_upstream: text(upstream, "--api-upstream")?,
        previous: previous.map(PathBuf::from),
        no_transform,
    })
}

fn main() -> ExitCode {
    let config = match parse(std::env::args_os().skip(1)) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("melt-web-host: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // The worker count is set here, so tokio reads no environment variable for it.
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("melt-web-host: the runtime did not start: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(run(config))
}

async fn run(config: Config) -> ExitCode {
    // Installed before the start line, so a stop sent after that line is never lost. A container's first process
    // gets no default action for SIGTERM.
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        eprintln!("melt-web-host: cannot watch for signals");
        return ExitCode::FAILURE;
    };
    let host = match Host::start(config).await {
        Ok(host) => host,
        Err(refusal) => {
            eprintln!("refused: {refusal}");
            return ExitCode::FAILURE;
        }
    };
    let release = host.release();
    println!(
        "melt-web-host: serving environment={} name={} version={} build_id={} key={} listen={}",
        release.environment,
        release.name,
        release.version,
        release.build_id,
        release.fingerprint,
        host.address()
    );
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    host.shutdown().await;
    ExitCode::SUCCESS
}
