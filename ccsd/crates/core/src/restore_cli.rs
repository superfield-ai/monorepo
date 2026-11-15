//! `ccsd-ctl restore` (ADR 0033): the operator's restore of a vault backup into
//! a new store directory, with freshness read from the external checkpoint
//! store (ADR 0031).
//!
//! It is an offline command. It opens no daemon socket: the new store does not
//! exist yet, so no daemon can serve it. It runs `Runtime::restore` as the
//! invoking user, who must be an administrator of the new store (the command
//! makes the invoker the administrator). In its own module because
//! `ccsd-ctl.rs` is near the source line ceiling.
//!
//! ```text
//! ccsd-ctl restore --backup FILE --store DIR --store-id HEX32
//!     [--kek-dir DIR] [--prior-latch FILE]
//!     --checkpoint-socket SOCKET --checkpoint-key HEX64
//!     [--checkpoint-publisher-seed-file FILE]
//!     [--checkpoint-hardened] [--development-reset]
//! ```
//!
//! Without `--development-reset` the freshness is `External`: the sink's newest
//! checkpoint decides, and a stale, forged, missing or unreachable one refuses.
//! With it the restore is the explicit development exception, and a hardened
//! store refuses it. The evidence is the development exception: writer fencing
//! is not configured here (a restore under fencing stays a library call).

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::checkpoint::{CheckpointSetup, RemoteCheckpointStore};
use crate::runtime::{Config, FencingEvidence, Freshness, PriorLatch, RestoreRequest, Runtime};

pub const USAGE: &str = "restore --backup FILE --store DIR --store-id HEX32 [--kek-dir DIR] \
[--prior-latch FILE] --checkpoint-socket SOCKET --checkpoint-key HEX64 \
[--checkpoint-publisher-seed-file FILE] [--checkpoint-hardened] [--development-reset]";

/// Why the command failed: a usage error (exit 2) or a refused restore (exit 1).
pub enum Failure {
    Usage(String),
    Refused(String),
}

fn unhex<const N: usize>(name: &str, v: &str) -> Result<[u8; N], Failure> {
    let bad = || Failure::Usage(format!("{name} must be {} hex digits", N * 2));
    if v.len() != N * 2 || !v.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

fn parse(args: &[String]) -> Result<(BTreeMap<String, String>, BTreeSet<String>), Failure> {
    let mut vals = BTreeMap::new();
    let mut bools = BTreeSet::new();
    let mut it = args.iter();
    while let Some(k) = it.next() {
        match k.as_str() {
            "--checkpoint-hardened" | "--development-reset" => {
                bools.insert(k.clone());
            }
            "--backup"
            | "--store"
            | "--store-id"
            | "--kek-dir"
            | "--prior-latch"
            | "--checkpoint-socket"
            | "--checkpoint-publisher-seed-file"
            | "--checkpoint-key" => {
                let v = it
                    .next()
                    .ok_or_else(|| Failure::Usage(format!("{k} needs a value")))?;
                if vals.insert(k.clone(), v.clone()).is_some() {
                    return Err(Failure::Usage(format!("{k} is given twice")));
                }
            }
            other => return Err(Failure::Usage(format!("unexpected argument {other:?}"))),
        }
    }
    Ok((vals, bools))
}

/// Runs `restore`. `args` follow the word `restore`. Returns the report text.
pub fn run(args: &[String]) -> Result<String, Failure> {
    let (v, b) = parse(args)?;
    let need = |k: &str| {
        v.get(k)
            .cloned()
            .ok_or_else(|| Failure::Usage(format!("{k} is required")))
    };
    let backup = PathBuf::from(need("--backup")?);
    let store = PathBuf::from(need("--store")?);
    let store_id: [u8; 16] = unhex("--store-id", &need("--store-id")?)?;
    let key: [u8; 32] = unhex("--checkpoint-key", &need("--checkpoint-key")?)?;
    let socket = PathBuf::from(need("--checkpoint-socket")?);
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !store.exists() {
        std::fs::create_dir_all(&store)
            .and_then(|_| std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)))
            .map_err(|e| Failure::Refused(format!("cannot create {}: {e}", store.display())))?;
    }
    let mut cfg = Config::new(&store, store_id);
    cfg.admins = BTreeSet::from([uid]);
    cfg.responders = BTreeSet::from([uid]);
    if let Some(k) = v.get("--kek-dir") {
        cfg.kek_dir = PathBuf::from(k);
    }
    let mut remote = RemoteCheckpointStore::new(&socket);
    let hardened = b.contains("--checkpoint-hardened");
    match v.get("--checkpoint-publisher-seed-file") {
        // The restore's own commit publishes, so it signs like the daemon.
        Some(f) => {
            let signer = crate::checkpoint::load_publisher_signer(std::path::Path::new(f))
                .map_err(Failure::Refused)?;
            remote = remote.with_publisher(Arc::new(signer));
        }
        None if hardened => {
            return Err(Failure::Usage(
                "--checkpoint-hardened needs --checkpoint-publisher-seed-file".into(),
            ))
        }
        None => {}
    }
    cfg.checkpoint = Some(CheckpointSetup {
        store: Arc::new(remote),
        verifier_key: key,
        hardened: b.contains("--checkpoint-hardened"),
    });
    let req = RestoreRequest {
        uid,
        evidence: FencingEvidence::DevelopmentUnfenced,
        freshness: if b.contains("--development-reset") {
            Freshness::DevelopmentReset
        } else {
            Freshness::External
        },
        prior_latch: v.get("--prior-latch").map_or(PriorLatch::Unavailable, |p| {
            PriorLatch::Path(PathBuf::from(p))
        }),
        prior_seal_instance: None,
    };
    let (rt, r) = Runtime::restore(cfg, &backup, req)
        .map_err(|e| Failure::Refused(format!("restore refused: {e:?}")))?;
    let _ = rt.shutdown_clean();
    Ok(format!(
        "restored incarnation {} -> {}\nfrom_counter {}\nvault_counter {}\nentries_rewrapped {}\n\
         freshness {}\nstate {:?}\n",
        r.prior_incarnation,
        r.new_incarnation,
        r.from_counter,
        r.vault_counter,
        r.entries_rewrapped,
        if r.freshness_proven {
            "proven"
        } else {
            "unproven"
        },
        r.recovery.state,
    ))
}
