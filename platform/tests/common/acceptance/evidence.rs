//! The run record of the Stage 3 acceptance suite, and the check that decides whether a run counts as hosted
//! evidence (`docs/engineering-strategy.md`, Stage 3 exit, and the "Optional external items" decision).
//!
//! A run counts only when it names a host target address that is not the runner's own default loopback edge, and
//! the certificate chain the deployed edge served on that address. The chain is read from the wire with
//! `openssl s_client`, so it is what the deployed workload answered with, not a file the test wrote. The
//! authority must come from the operator's own `superfield-platform cert` commands, run as a separate process,
//! never from a certificate made inside the test process. The record also names its tier. This host-neutral
//! tier is not the real production host, and the check refuses a record that does not say so.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

/// Where the authority that signed the edge certificate came from.
#[derive(Clone, Debug, PartialEq)]
pub enum Authority {
    /// `superfield-platform cert init-authority` and `cert issue`, each its own process (the runbook's steps).
    OperatorCli { dir: String },
    /// Made by code inside the test process. It does not count.
    InProcess,
    /// Issued over ACME by the authority at `directory` (the tier `local-acme-separate-host`: a local Pebble).
    Acme { directory: String },
}

/// One certificate of the chain the edge served.
#[derive(Clone, Debug)]
pub struct Cert {
    pub subject: String,
    pub issuer: String,
    pub sha256: String,
    pub serial: String,
    pub not_after: String,
}

/// One scenario's run against one deployed edge.
#[derive(Clone, Debug)]
pub struct Record {
    pub scenario: String,
    pub addr: String,
    pub port: u16,
    /// The DNS name clients reach the edge by, or the address when they use the address.
    pub name: String,
    pub origin: String,
    pub tier: String,
    pub authority: Authority,
    /// The chain the edge served, leaf first.
    pub served_chain: Vec<Cert>,
    /// `openssl verify -CAfile <authority> -verify_ip/-verify_hostname <addr> <leaf>` accepted the leaf.
    pub verified: bool,
}

pub const TIER_NOTE: &str = "host-neutral target, not the real production host";

/// The tier of a run on a separate host whose name a local DNS server resolves and whose certificate a local ACME
/// authority issued (owner decision of 11 December 2026, `docs/engineering-strategy.md` section 4).
pub const SEPARATE_HOST_TIER: &str = "local-acme-separate-host";

/// The full tier text of a `local-acme-separate-host` run. It says what is not proven.
pub fn separate_host_tier() -> String {
    format!(
        "{SEPARATE_HOST_TIER}: {TIER_NOTE} (a separate container host with its own network namespace and address, \
         sharing the developer host's kernel; the name from a local CoreDNS; the certificate over ACME from a local \
         Pebble authority; not public DNS, not a public certificate authority)"
    )
}

/// True for an address on the developer host's own loopback.
pub fn is_loopback(addr: &str) -> bool {
    addr == "localhost"
        || addr
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// The tier's name for an address.
pub fn tier_of(addr: &str) -> String {
    let kind = if addr.starts_with("127.") {
        "loopback-range address other than 127.0.0.1"
    } else {
        "non-loopback address"
    };
    format!("{TIER_NOTE} ({kind}, certificate from the operator `cert` commands)")
}

/// Every reason the record is not hosted evidence. An empty list means the record counts.
pub fn refusals(r: &Record) -> Vec<String> {
    let mut why = Vec::new();
    if r.addr == "127.0.0.1" || r.addr == "localhost" || r.addr == "::1" {
        why.push(format!(
            "the run used the runner's own loopback edge ({}), not a host target",
            r.addr
        ));
    }
    if !r.origin.starts_with(&format!("https://{}:", r.addr))
        && !r.origin.starts_with(&format!("https://{}:", r.name))
    {
        why.push(format!(
            "the origin {} is not https on the named host target address {} or its name {}",
            r.origin, r.addr, r.name
        ));
    }
    if r.tier.starts_with(SEPARATE_HOST_TIER) {
        if is_loopback(&r.addr) {
            why.push(format!(
                "a loopback edge on the developer host ({}) is not separate-host evidence",
                r.addr
            ));
        }
        if !matches!(r.authority, Authority::Acme { .. }) {
            why.push("the certificate was not issued over ACME, so the run is not separate-host evidence".into());
        }
    }
    if r.authority == Authority::InProcess {
        why.push(
            "the authority was made inside the test process, not by the operator `cert` commands"
                .into(),
        );
    }
    match r.served_chain.as_slice() {
        [] => why.push("the record names no certificate chain".into()),
        [_] => why.push("the served chain holds no authority certificate above the leaf".into()),
        [leaf, ca, ..] => {
            if leaf.issuer != ca.subject {
                why.push(format!(
                    "the leaf issuer `{}` is not the next certificate's subject `{}`",
                    leaf.issuer, ca.subject
                ));
            }
            if leaf.sha256 == ca.sha256 {
                why.push("the leaf and the authority are the same certificate".into());
            }
        }
    }
    if !r.verified {
        why.push("the served leaf did not verify against the authority for the address".into());
    }
    if !r.tier.contains(TIER_NOTE) {
        why.push(format!("the tier `{}` does not say `{TIER_NOTE}`", r.tier));
    }
    why
}

/// Err with every reason when `r` does not count.
pub fn check(r: &Record) -> Result<(), String> {
    let why = refusals(r);
    if why.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "scenario `{}` is not hosted evidence: {}",
            r.scenario,
            why.join("; ")
        ))
    }
}

/// A criterion has evidence only when a record that counts exists for each scenario it needs.
pub fn require_scenarios(records: &[Record], need: &[&str]) -> Result<(), String> {
    let mut missing = Vec::new();
    for n in need {
        match records.iter().find(|r| r.scenario == *n) {
            None => missing.push(format!("no run record for `{n}`")),
            Some(r) => {
                if let Err(e) = check(r) {
                    missing.push(e);
                }
            }
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing.join("; "))
    }
}

/// The record as one line, for the log and the record file.
pub fn line(r: &Record) -> String {
    let chain: Vec<String> = r
        .served_chain
        .iter()
        .map(|c| {
            format!(
                "[subject={} issuer={} sha256={} serial={} not_after={}]",
                c.subject, c.issuer, c.sha256, c.serial, c.not_after
            )
        })
        .collect();
    let authority = match &r.authority {
        Authority::OperatorCli { .. } => "operator-cert-cli".to_string(),
        Authority::InProcess => "in-process".to_string(),
        Authority::Acme { directory } => format!("acme({directory})"),
    };
    format!(
        "scenario={} host-target={}:{} name={} origin={} tier=\"{}\" authority={} verified={} chain={}",
        r.scenario,
        r.addr,
        r.port,
        r.name,
        r.origin,
        r.tier,
        authority,
        r.verified,
        chain.join(" ")
    )
}

/// Print the record and append it to `PLATFORM_STAGE3_RECORD` when that names a file.
pub fn publish(r: &Record) {
    let l = line(r);
    println!("STAGE3-RUN-RECORD {l}");
    if let Ok(path) = std::env::var("PLATFORM_STAGE3_RECORD") {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(f, "{l}").unwrap();
    }
}

fn openssl(args: &[&str], stdin: &[u8]) -> Result<String, String> {
    let mut child = Command::new("openssl")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("openssl is not on PATH: {e}"))?;
    child.stdin.take().unwrap().write_all(stdin).ok();
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "openssl {args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// The PEM blocks of `text`, in order.
fn pem_blocks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    for line in text.lines() {
        if line.starts_with("-----BEGIN CERTIFICATE-----") {
            cur = Some(String::new());
        }
        if let Some(c) = cur.as_mut() {
            c.push_str(line);
            c.push('\n');
        }
        if line.starts_with("-----END CERTIFICATE-----") {
            out.extend(cur.take());
        }
    }
    out
}

/// What `openssl x509` says about one PEM certificate.
pub fn describe_pem(pem: &str) -> Result<Cert, String> {
    let text = openssl(
        &[
            "x509",
            "-noout",
            "-subject",
            "-issuer",
            "-serial",
            "-enddate",
            "-fingerprint",
            "-sha256",
        ],
        pem.as_bytes(),
    )?;
    let field = |k: &str| -> String {
        text.lines()
            .find_map(|l| l.strip_prefix(k))
            .unwrap_or("")
            .trim()
            .to_string()
    };
    Ok(Cert {
        subject: field("subject="),
        issuer: field("issuer="),
        sha256: field("sha256 Fingerprint="),
        serial: field("serial="),
        not_after: field("notAfter="),
    })
}

/// Connect to `addr:port` the way an outside client does, take the chain the edge serves, and verify its leaf
/// against the authority file `ca` for `name` (an address or a DNS name). The certificates the edge served above
/// the leaf are offered as untrusted intermediates, so a chain through an intermediate verifies only up to `ca`.
/// Returns the chain (leaf first) and whether the leaf verified.
pub fn observe(
    addr: &str,
    name: &str,
    port: u16,
    ca: &Path,
    scratch: &Path,
) -> Result<(Vec<Cert>, bool), String> {
    let connect = format!("{addr}:{port}");
    let mut args = vec!["s_client", "-connect", &connect, "-showcerts"];
    if name.parse::<std::net::IpAddr>().is_err() {
        args.extend(["-servername", name]);
    }
    let shown = openssl(&args, b"")?;
    let blocks = pem_blocks(&shown);
    let chain = blocks
        .iter()
        .map(|b| describe_pem(b))
        .collect::<Result<Vec<_>, _>>()?;
    let Some(leaf) = blocks.first() else {
        return Ok((chain, false));
    };
    let leaf_file = scratch.join("served-leaf.pem");
    std::fs::write(&leaf_file, leaf).map_err(|e| e.to_string())?;
    let above_file = scratch.join("served-above-leaf.pem");
    std::fs::write(&above_file, blocks[1..].concat()).map_err(|e| e.to_string())?;
    let is_ip = name.parse::<std::net::IpAddr>().is_ok();
    let mut args = vec!["verify", "-CAfile", ca.to_str().unwrap()];
    if blocks.len() > 1 {
        args.extend(["-untrusted", above_file.to_str().unwrap()]);
    }
    args.extend([
        if is_ip {
            "-verify_ip"
        } else {
            "-verify_hostname"
        },
        name,
        leaf_file.to_str().unwrap(),
    ]);
    let verified = openssl(&args, b"").is_ok();
    Ok((chain, verified))
}
