//! `melt web-bundle sign` and `melt web-bundle verify` (`melt/docs/design/web-bundle.md`). `sign` asks CCSD for the
//! signature (`web_bundle_ccsd.rs`). `verify` checks a signed static web bundle with pinned public keys.
//!
//! Neither takes a private key in any form or reads an environment variable.

use std::path::PathBuf;

use melt_web_bundle::{sign, verify, Refusal, SignError, SignOptions, TrustedKey, MANIFEST_FILE};
use sha2::{Digest as _, Sha256};

use crate::web_bundle_ccsd::CcsdSigner;

pub const USAGE: &str = "usage: melt web-bundle verify --bundle <dir> --trusted-key <file>... --env <name> --name <name> [--served-version <n>]
       melt web-bundle sign --dist <dir> --out <dir> --env <name> --name <name> --version <n> --build-id <id> --git-sha <sha> --ccsd-socket <path> --key <signing key name>";

/// Why the command did not sign or verify a bundle.
pub enum Failure {
    /// The arguments are wrong. Exit 2.
    Usage(String),
    /// The bundle or a trusted key was refused. Exit 1.
    Refused(Refusal),
    /// `sign` wrote no bundle: the line to print. Exit 1.
    NotSigned(String),
}

struct SignArgs {
    dist: PathBuf,
    out: PathBuf,
    options: SignOptions,
    ccsd_socket: PathBuf,
    key: String,
}

fn parse_sign(args: &[String]) -> Result<SignArgs, String> {
    const FLAGS: [&str; 9] = [
        "--dist",
        "--out",
        "--env",
        "--name",
        "--version",
        "--build-id",
        "--git-sha",
        "--ccsd-socket",
        "--key",
    ];
    let mut values: [Option<String>; 9] = Default::default();
    let mut it = args.iter().peekable();
    while let Some(flag) = it.next() {
        let at = FLAGS
            .iter()
            .position(|f| f == flag)
            .ok_or_else(|| format!("unknown argument {flag:?}\n{USAGE}"))?;
        let value = it
            .next_if(|v| !v.starts_with("--"))
            .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?;
        if values[at].replace(value.clone()).is_some() {
            return Err(format!("{flag} is given twice\n{USAGE}"));
        }
    }
    if let Some((flag, _)) = FLAGS.iter().zip(&values).find(|(_, v)| v.is_none()) {
        return Err(format!("{flag} is missing\n{USAGE}"));
    }
    let [dist, out, environment, name, version, build_id, git_sha, ccsd_socket, key] =
        values.map(Option::unwrap_or_default);
    let version = version
        .parse()
        .map_err(|_| format!("--version is not a number: {version:?}"))?;
    let ccsd_socket = PathBuf::from(ccsd_socket);
    if !ccsd_socket.is_absolute() {
        return Err("--ccsd-socket must be an absolute path".to_string());
    }
    Ok(SignArgs {
        dist: PathBuf::from(dist),
        out: PathBuf::from(out),
        options: SignOptions {
            environment,
            name,
            version,
            build_id,
            git_sha,
        },
        ccsd_socket,
        key,
    })
}

fn sign_cli(args: &[String]) -> Result<String, Failure> {
    let args = parse_sign(args).map_err(Failure::Usage)?;
    let mut signer = CcsdSigner::new(&args.ccsd_socket, &args.key);
    let signed = sign(&args.dist, &args.out, &args.options, &mut signer).map_err(|e| {
        Failure::NotSigned(match e {
            // CCSD's refusal or socket error, already named.
            SignError::Signer(why) => why.to_string(),
            other => format!("refused: {other}"),
        })
    })?;
    let sha256: String = Sha256::digest(&signed.manifest_bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(format!(
        "manifest: {}\nkey: {}\nversion: {}\nmanifest sha256: {sha256}\n",
        args.out.join(MANIFEST_FILE).display(),
        signed.fingerprint,
        signed.manifest.version,
    ))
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
    if let Some(("sign", rest)) = args.split_first().map(|(c, r)| (c.as_str(), r)) {
        return sign_cli(rest);
    }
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
