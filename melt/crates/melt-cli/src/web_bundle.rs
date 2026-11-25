//! `melt web-bundle verify`: checks a signed static web bundle with pinned public keys
//! (`melt/docs/design/web-bundle.md`).
//!
//! It takes no private key in any form and reads no environment variable.

use std::path::PathBuf;

use melt_web_bundle::{verify, Refusal, TrustedKey};

pub const USAGE: &str = "usage: melt web-bundle verify --bundle <dir> --trusted-key <file>... --env <name> --name <name> [--served-version <n>]";

/// Why the command did not verify a bundle.
pub enum Failure {
    /// The arguments are wrong. Exit 2.
    Usage(String),
    /// The bundle or a trusted key was refused. Exit 1.
    Refused(Refusal),
}

struct Args {
    bundle: PathBuf,
    trusted_keys: Vec<PathBuf>,
    environment: String,
    name: String,
    served_version: u64,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let (first, rest) = args.split_first().ok_or(USAGE)?;
    if first != "verify" {
        return Err(USAGE.to_string());
    }
    let (mut bundle, mut environment, mut name, mut served) = (None, None, None, None);
    let mut trusted_keys = Vec::new();
    let mut it = rest.iter().peekable();
    while let Some(flag) = it.next() {
        let slot = match flag.as_str() {
            "--bundle" => &mut bundle,
            "--env" => &mut environment,
            "--name" => &mut name,
            "--served-version" => &mut served,
            "--trusted-key" => {
                let before = trusted_keys.len();
                while let Some(file) = it.next_if(|v| !v.starts_with("--")) {
                    trusted_keys.push(PathBuf::from(file));
                }
                if trusted_keys.len() == before {
                    return Err(format!("--trusted-key needs a file\n{USAGE}"));
                }
                continue;
            }
            other => return Err(format!("unknown argument {other:?}\n{USAGE}")),
        };
        let value = it
            .next_if(|v| !v.starts_with("--"))
            .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?;
        if slot.replace(value.clone()).is_some() {
            return Err(format!("{flag} is given twice\n{USAGE}"));
        }
    }
    let need =
        |v: Option<String>, flag: &str| v.ok_or_else(|| format!("{flag} is missing\n{USAGE}"));
    if trusted_keys.is_empty() {
        return Err(format!("--trusted-key is missing\n{USAGE}"));
    }
    Ok(Args {
        bundle: PathBuf::from(need(bundle, "--bundle")?),
        trusted_keys,
        environment: need(environment, "--env")?,
        name: need(name, "--name")?,
        served_version: match served {
            None => 0,
            Some(v) => v
                .parse()
                .map_err(|_| format!("--served-version is not a number: {v:?}"))?,
        },
    })
}

/// Runs the command. On success it returns the lines to print.
pub fn cli(args: &[String]) -> Result<String, Failure> {
    let args = parse(args).map_err(Failure::Usage)?;
    let keys = args
        .trusted_keys
        .iter()
        .map(|p| TrustedKey::read(p))
        .collect::<Result<Vec<_>, _>>()
        .map_err(Failure::Refused)?;
    let verified = verify(
        &args.bundle,
        &keys,
        &args.environment,
        &args.name,
        args.served_version,
    )
    .map_err(Failure::Refused)?;
    Ok(format!(
        "version: {}\nbuild id: {}\nkey: {}\n",
        verified.manifest.version, verified.manifest.build_id, verified.fingerprint
    ))
}
