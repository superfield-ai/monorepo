//! `ccsd-monitor`: the leak monitor as its own process (ADR 0006).
//!
//! ```text
//! ccsd-monitor --core-socket PATH --monitor-uid UID --source ID
//!     --kind file|spool|proxy|container|ci|terminal --path PATH --fingerprint-key-file FILE
//!     [--known-secrets-file FILE] [--poll-ms MS] [--proxy-uid UID]
//! ```
//!
//! `--kind proxy` makes `--path` a Unix stream socket the monitor binds (mode 0600,
//! `crate::proxy_receiver`). `ccsd-proxy --monitor-socket` connects to it, and
//! the received lines are the source `ProxySource` scans. Only a peer whose kernel
//! UID is `--proxy-uid` (default: `--monitor-uid`) is served. When the proxy
//! connection ends without its clean-shutdown line, the source is reported
//! unavailable until a proxy connects again. The queue is in this process's
//! memory: a restarted monitor starts a new generation.
//!
//! The daemon starts it under the configured monitor UID (`ccsd --monitor`,
//! `crate::monitor_supervisor`). It refuses to start when its real or
//! effective UID is not `--monitor-uid`, or is root. Core's own check is the
//! boundary: core reads this process's kernel UID from its socket and accepts
//! the monitor calls only from a configured monitor UID.
//!
//! It owns no durable state. At start it asks core for its cursor and resumes
//! from it, then scans, stores incidents through core, moves core's cursor and
//! only then acknowledges the source (`crate::monitor::Monitor`). A source
//! it cannot read is reported unhealthy and tried again. A refusal or a loss of
//! core's socket ends the process with a failure status, and the daemon starts
//! it again.
//!
//! `--fingerprint-key-file` holds 64 hex digits and must be owned by this UID
//! with no group or other access. The key never leaves this process.
//! `--known-secrets-file` is operator-provisioned, fixture-grade attribution: a
//! JSON array of `{"lease": HEX32, "secret_file": PATH}`, each secret file read
//! once at start and wiped after it is fingerprinted. Without it the detector
//! knows no secret, so every hit is a vendor-pattern guess that freezes the
//! source and denies nothing. No core-to-monitor push of live secrets exists.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::capture_source::{CiLogSource, ContainerStdoutSource, TerminalCaptureSource};
use crate::file_source::FileSource;
use crate::log_source::{SourceFault, SourceHealth, SpoolSource};
use crate::monitor::Pass;
use crate::monitor::{Monitor, MonitorError};
use crate::monitor_core::{MonitorCore, MonitorWire};
use crate::proxy_receiver;
use crate::proxy_source::{ProxySource, ProxyStream};
use ccsd_scanner::{Detector, Fingerprints};
use serde::Deserialize;
use zeroize::Zeroize;

const USAGE: &str = "usage: ccsd-monitor --core-socket PATH --monitor-uid UID --source ID \
--kind file|spool|proxy|container|ci|terminal --path PATH --fingerprint-key-file FILE \
[--known-secrets-file FILE] [--poll-ms MS] [--proxy-uid UID]";

/// Bytes an unacknowledged backlog may hold before the source reports stale.
const HELD_LIMIT: u64 = 8 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Spool,
    Proxy,
    Container,
    Ci,
    Terminal,
}

struct Args {
    core_socket: PathBuf,
    uid: u32,
    source: String,
    kind: Kind,
    path: PathBuf,
    key_file: PathBuf,
    known: Option<PathBuf>,
    poll: Duration,
    proxy_uid: Option<u32>,
}

fn parse_args(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let (mut core, mut uid, mut source, mut kind) = (None, None, None, None);
    let (mut path, mut key, mut known) = (None, None, None);
    let mut poll = Duration::from_millis(500);
    let mut proxy_uid = None;
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--core-socket" => core = Some(PathBuf::from(value()?)),
            "--monitor-uid" => {
                uid = Some(
                    value()?
                        .parse::<u32>()
                        .map_err(|_| "--monitor-uid must be a number".to_string())?,
                )
            }
            "--source" => source = Some(value()?),
            "--kind" => {
                kind = Some(match value()?.as_str() {
                    "file" => Kind::File,
                    "spool" => Kind::Spool,
                    "proxy" => Kind::Proxy,
                    "container" => Kind::Container,
                    "ci" => Kind::Ci,
                    "terminal" => Kind::Terminal,
                    v => {
                        return Err(format!(
                        "--kind must be file, spool, proxy, container, ci or terminal, got {v:?}"
                    ))
                    }
                })
            }
            "--path" => path = Some(PathBuf::from(value()?)),
            "--fingerprint-key-file" => key = Some(PathBuf::from(value()?)),
            "--known-secrets-file" => known = Some(PathBuf::from(value()?)),
            "--proxy-uid" => {
                proxy_uid = Some(
                    value()?
                        .parse::<u32>()
                        .map_err(|_| "--proxy-uid must be a number".to_string())?,
                )
            }
            "--poll-ms" => {
                poll = match value()?.parse::<u64>() {
                    Ok(ms) if ms > 0 => Duration::from_millis(ms),
                    _ => return Err("--poll-ms must be a positive number".into()),
                }
            }
            other => return Err(format!("unknown flag {other:?}")),
        }
    }
    let need = |n: &str| format!("{n} is required");
    Ok(Args {
        core_socket: core.ok_or_else(|| need("--core-socket"))?,
        uid: uid.ok_or_else(|| need("--monitor-uid"))?,
        source: source.ok_or_else(|| need("--source"))?,
        kind: kind.ok_or_else(|| need("--kind"))?,
        path: path.ok_or_else(|| need("--path"))?,
        key_file: key.ok_or_else(|| need("--fingerprint-key-file"))?,
        known,
        poll,
        proxy_uid,
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn private_file(path: &Path, what: &str, uid: u32) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("{what} {}: {e}", path.display()))?;
    if meta.uid() != uid {
        return Err(format!(
            "{what} {} is not owned by UID {uid}",
            path.display()
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{what} {} has mode {:o}; it must have no group or other access",
            path.display(),
            meta.mode() & 0o777
        ));
    }
    std::fs::read(path).map_err(|e| format!("{what} {}: {e}", path.display()))
}

fn hex_decode<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s = s.trim();
    if s.len() != 2 * N || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Known {
    lease: String,
    secret_file: PathBuf,
}

fn detector(a: &Args) -> Result<Detector, String> {
    let raw = private_file(&a.key_file, "--fingerprint-key-file", a.uid)?;
    let text = String::from_utf8(raw).map_err(|_| "--fingerprint-key-file is not text")?;
    let key: [u8; 32] = hex_decode(&text)
        .ok_or("--fingerprint-key-file must hold exactly 64 hex digits".to_string())?;
    let mut fp = Fingerprints::new(key);
    if let Some(k) = &a.known {
        let raw = private_file(k, "--known-secrets-file", a.uid)?;
        let known: Vec<Known> = serde_json::from_slice(&raw)
            .map_err(|e| format!("--known-secrets-file {}: {e}", k.display()))?;
        for entry in known {
            let lease: [u8; 16] = hex_decode(&entry.lease)
                .ok_or_else(|| "a known secret's lease must be 32 hex digits".to_string())?;
            let mut secret = private_file(&entry.secret_file, "a known secret file", a.uid)?;
            // `register` wipes the secret; a length it refuses is declared as a
            // coverage gap by the detector, not hidden.
            let _ = fp.register(lease, &mut secret);
            secret.zeroize();
        }
    }
    Ok(Detector::new(fp).with_vendor_patterns())
}

fn log(line: &str) {
    eprintln!("ccsd-monitor: {line}");
}

fn run<S: crate::log_source::LogSource>(
    a: &Args,
    core: &MonitorWire,
    detector: Detector,
    source: S,
    mut after_pass: impl FnMut(&mut Monitor<'_, S>, &Pass) -> Result<(), MonitorError>,
) -> ExitCode {
    let mut m = Monitor::new(core, detector, source, a.uid);
    let mut opened = false;
    loop {
        if !opened {
            match m.open() {
                Ok(c) => {
                    log(&format!(
                        "source {:?} opened at generation {} segment {} offset {}",
                        a.source, c.generation, c.at.segment, c.at.offset
                    ));
                    opened = true;
                }
                Err(MonitorError::Source(f)) => {
                    log(&format!("source {:?} cannot be opened: {f}", a.source));
                    if let Err(e) = m.report(&SourceHealth::Unavailable { reason: f }) {
                        log(&format!("cannot report: {e}"));
                        return ExitCode::FAILURE;
                    }
                    std::thread::sleep(a.poll);
                    continue;
                }
                Err(e) => {
                    log(&format!("cannot open: {e}"));
                    return ExitCode::FAILURE;
                }
            }
        }
        match m.poll(now_secs()) {
            Ok(pass) => {
                if pass.findings > 0 || !pass.gaps.is_empty() {
                    log(&format!(
                        "pass: {} finding(s), {} stored, {} duplicate(s), {} denied, {} frozen",
                        pass.findings,
                        pass.stored,
                        pass.duplicates,
                        pass.denied.len(),
                        pass.frozen.len()
                    ));
                }
                if let Err(e) = after_pass(&mut m, &pass) {
                    log(&format!("cannot report: {e}"));
                    return ExitCode::FAILURE;
                }
                if pass.bytes == 0 {
                    std::thread::sleep(a.poll);
                }
            }
            Err(MonitorError::Source(f)) => {
                log(&format!("source {:?}: {f}", a.source));
                let f: SourceFault = f;
                if let Err(e) = m.report(&SourceHealth::Unavailable { reason: f }) {
                    log(&format!("cannot report: {e}"));
                    return ExitCode::FAILURE;
                }
                std::thread::sleep(a.poll);
            }
            Err(e) => {
                log(&format!("pass failed: {e}"));
                return ExitCode::FAILURE;
            }
        }
    }
}

/// The `ccsd-monitor` program. See [the contract](crate::programs).
pub fn ccsd_monitor(args: Vec<std::ffi::OsString>) -> ExitCode {
    let a = match parse_args(super::utf8_args(args)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ccsd-monitor: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // SAFETY: getuid and geteuid have no preconditions.
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    if uid == 0 || euid == 0 || uid != a.uid || euid != a.uid {
        eprintln!(
            "ccsd-monitor: must run as --monitor-uid {} and never as root (real {uid}, effective {euid})",
            a.uid
        );
        return ExitCode::from(2);
    }
    let det = match detector(&a) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("ccsd-monitor: {e}");
            return ExitCode::from(2);
        }
    };
    let core = MonitorWire::new(&a.core_socket);
    log(&format!(
        "monitoring {:?} ({}) {}",
        a.source,
        match a.kind {
            Kind::File => "file",
            Kind::Spool => "spool",
            Kind::Proxy => "proxy",
            Kind::Container => "container",
            Kind::Ci => "ci",
            Kind::Terminal => "terminal",
        },
        a.path.display()
    ));
    match a.kind {
        Kind::File => {
            let src = FileSource::new(&a.source, &a.path, now_secs(), HELD_LIMIT);
            run(&a, &core, det, src, |_, _| Ok(()))
        }
        Kind::Proxy => run_proxy(&a, &core, det),
        Kind::Container => {
            let src = ContainerStdoutSource::new(&a.source, &a.path, now_secs(), HELD_LIMIT);
            run(&a, &core, det, src, |_, _| Ok(()))
        }
        Kind::Ci => {
            let src = CiLogSource::new(&a.source, &a.path, now_secs(), HELD_LIMIT);
            run(&a, &core, det, src, |_, _| Ok(()))
        }
        Kind::Terminal => {
            let src = TerminalCaptureSource::new(&a.source, &a.path, now_secs(), HELD_LIMIT);
            run(&a, &core, det, src, |_, _| Ok(()))
        }
        Kind::Spool => {
            // The spool directory must exist and be owner-only before the
            // first byte is read. Until it is, the source is unavailable.
            loop {
                match SpoolSource::open_dir(&a.source, &a.path, now_secs(), HELD_LIMIT) {
                    Ok(src) => return run(&a, &core, det, src, |_, _| Ok(())),
                    Err(f) => {
                        log(&format!("spool {} cannot be opened: {f}", a.path.display()));
                        let _ = core
                            .report_source_health(a.uid, &a.source, false)
                            .map_err(|e| log(&format!("cannot report: {e}")));
                        std::thread::sleep(a.poll);
                    }
                }
            }
        }
    }
}

/// Bytes the proxy event queue holds before the oldest go (a counted gap).
const PROXY_QUEUE_BYTES: usize = 1 << 20;

/// The proxy event source: binds the socket, scans what the proxy sends, and
/// reports the source unavailable while the proxy's connection is down.
fn run_proxy(a: &Args, core: &MonitorWire, det: Detector) -> ExitCode {
    let stream = ProxyStream::new(PROXY_QUEUE_BYTES);
    let link = match proxy_receiver::spawn(&a.path, a.proxy_uid.unwrap_or(a.uid), stream.clone()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ccsd-monitor: cannot listen on {}: {e}", a.path.display());
            return ExitCode::from(2);
        }
    };
    let src = ProxySource::new(&a.source, stream, now_secs(), HELD_LIMIT);
    let mut was_down = false;
    run(a, core, det, src, |m, pass| {
        // Events that decoded, and only when this pass found no credential:
        // a hit means a destination could carry one, and it is not echoed.
        if pass.findings == 0 {
            for e in m.source().last_events() {
                log(&format!(
                    "proxy event: id={} status={} request_bytes={} response_bytes={} destination={}",
                    e.request_id, e.status, e.request_bytes, e.response_bytes, e.destination
                ));
            }
        }
        if !pass.gaps.is_empty() {
            let c = m.source().coverage();
            log(&format!(
                "proxy coverage: dropped_events={} dropped_bytes={} malformed={} complete={}",
                c.dropped_events, c.dropped_bytes, c.malformed_records, c.complete
            ));
        }
        let down = link.is_down();
        if down != was_down {
            was_down = down;
            log(if down {
                "proxy transport down without a clean shutdown: source unavailable until a proxy connects"
            } else {
                "proxy transport connected: source reporting normally"
            });
        }
        if down {
            m.report(&SourceHealth::Unavailable {
                reason: SourceFault::Unreadable,
            })?;
        }
        Ok(())
    })
}
