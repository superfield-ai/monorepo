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
//!     [--profile development|hardened] [--fencing-config FILE]
//!     [--seal-socket SOCKET] [--prior-seal-instance HEX32] [--development-unfenced]
//! ```
//!
//! Without `--development-reset` the freshness is `External`: the sink's newest
//! checkpoint decides, and a stale, forged, missing or unreachable one refuses.
//! With it the restore is the explicit development exception, and a hardened
//! store refuses it.
//!
//! Fencing (ADR 0039, ADR 0027): `--fencing-config FILE` makes the restore
//! write `fence.log` and start the new store fenced. The report names the fence
//! state and the evidence still owed. Without it the command refuses unless
//! `--development-unfenced` is given, and then it says the old writer is not
//! fenced. `--seal-socket` points at the operator seal service (ADR 0029).
//! `--profile hardened` forces the hardened checkpoint profile (no opt-out),
//! needs the publisher seed and a fencing config, and refuses
//! `--development-reset` and `--development-unfenced`.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::checkpoint::{CheckpointSetup, RemoteCheckpointStore};
use crate::fencing::FencingMode;
use crate::platform::Profile;
use crate::runtime::{Config, FencingEvidence, Freshness, PriorLatch, RestoreRequest, Runtime};

pub const USAGE: &str = "restore --backup FILE --store DIR --store-id HEX32 [--kek-dir DIR] \
[--prior-latch FILE] --checkpoint-socket SOCKET --checkpoint-key HEX64 \
[--checkpoint-publisher-seed-file FILE] [--checkpoint-hardened] [--development-reset] \
[--profile development|hardened] [--fencing-config FILE] [--seal-socket SOCKET] \
[--prior-seal-instance HEX32] [--development-unfenced]";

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
            "--checkpoint-hardened" | "--development-reset" | "--development-unfenced" => {
                bools.insert(k.clone());
            }
            "--backup"
            | "--store"
            | "--store-id"
            | "--kek-dir"
            | "--prior-latch"
            | "--checkpoint-socket"
            | "--checkpoint-publisher-seed-file"
            | "--profile"
            | "--fencing-config"
            | "--seal-socket"
            | "--prior-seal-instance"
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
    let profile = match v.get("--profile") {
        Some(p) => Profile::parse(p).map_err(Failure::Usage)?,
        None => Profile::default(),
    };
    let strict = profile == Profile::Hardened;
    let reset = b.contains("--development-reset");
    let unfenced = b.contains("--development-unfenced");
    if strict && (reset || unfenced) {
        return Err(Failure::Refused(format!(
            "restore refused: --profile hardened refuses {}: freshness and writer fencing \
             have no development exception there",
            if reset {
                "--development-reset"
            } else {
                "--development-unfenced"
            }
        )));
    }
    let fencing = match v.get("--fencing-config") {
        Some(f) => Some(
            crate::fencing_config::load(std::path::Path::new(f), profile)
                .map_err(Failure::Usage)?,
        ),
        None => None,
    };
    if fencing.is_some() && unfenced {
        return Err(Failure::Usage(
            "--development-unfenced contradicts --fencing-config".into(),
        ));
    }
    if fencing.is_none() && !unfenced {
        return Err(Failure::Refused(
            "restore refused: no --fencing-config, so the old writer would not be fenced. \
             Give --fencing-config, or --development-unfenced in the development profile"
                .into(),
        ));
    }
    let evidence = match &fencing {
        None => FencingEvidence::DevelopmentUnfenced,
        Some(f) if f.config.mode == FencingMode::Manual => FencingEvidence::ManualAttestation,
        Some(_) => FencingEvidence::TrustedInfrastructure,
    };
    let mut cfg = Config::new(&store, store_id);
    cfg.fencing = fencing;
    seal_setup(&mut cfg, v.get("--seal-socket").map(String::as_str))?;
    let prior_seal_instance = match v.get("--prior-seal-instance") {
        Some(h) => Some(unhex::<16>("--prior-seal-instance", h)?),
        None => None,
    };
    cfg.admins = BTreeSet::from([uid]);
    cfg.responders = BTreeSet::from([uid]);
    if let Some(k) = v.get("--kek-dir") {
        cfg.kek_dir = PathBuf::from(k);
    }
    let mut remote = RemoteCheckpointStore::new(&socket);
    // The hardened profile makes the hardened checkpoint profile the only one.
    let hardened = strict || b.contains("--checkpoint-hardened");
    match v.get("--checkpoint-publisher-seed-file") {
        // The restore's own commit publishes, so it signs like the daemon.
        Some(f) => {
            let signer = crate::checkpoint::load_publisher_signer(std::path::Path::new(f))
                .map_err(Failure::Refused)?;
            remote = remote.with_publisher(Arc::new(signer));
        }
        None if hardened => return Err(Failure::Usage(
            "--checkpoint-hardened (and --profile hardened) needs --checkpoint-publisher-seed-file"
                .into(),
        )),
        None => {}
    }
    cfg.checkpoint = Some(CheckpointSetup {
        store: Arc::new(remote),
        verifier_key: key,
        hardened,
    });
    let req = RestoreRequest {
        uid,
        evidence,
        freshness: if reset {
            Freshness::DevelopmentReset
        } else {
            Freshness::External
        },
        prior_latch: v.get("--prior-latch").map_or(PriorLatch::Unavailable, |p| {
            PriorLatch::Path(PathBuf::from(p))
        }),
        prior_seal_instance,
    };
    let (rt, r) = Runtime::restore(cfg, &backup, req)
        .map_err(|e| Failure::Refused(format!("restore refused: {e:?}")))?;
    let fence_report = fence_lines(&rt, uid, unfenced);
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
    ) + &fence_report)
}

/// Points the restore at the seal service. With a fencing config the custody
/// calls use the config's authenticated peer (service UID and pinned key, ADR
/// 0038), the same one the fence probes use, and `--seal-socket` must name the
/// config's `seal_socket`: a restore sends plaintext data keys to this socket,
/// so it never talks to an unauthenticated or a second service.
fn seal_setup(cfg: &mut Config, seal_socket: Option<&str>) -> Result<(), Failure> {
    let Some(sock) = seal_socket else {
        return Ok(());
    };
    let sock = PathBuf::from(sock);
    if let Some(f) = &cfg.fencing {
        if f.item1.seal_socket != sock {
            return Err(Failure::Usage(format!(
                "--seal-socket {} differs from the fencing config's seal_socket {}",
                sock.display(),
                f.item1.seal_socket.display()
            )));
        }
        cfg.seal_peer = f.item1.seal_peer.clone();
    }
    cfg.seal_service = Some(sock);
    Ok(())
}

/// The fence state and the evidence still owed, or the plain statement that
/// the old writer is not fenced.
fn fence_lines(rt: &Runtime, uid: u32, unfenced: bool) -> String {
    if unfenced {
        return "writer_fence none\nold_writer NOT FENCED (--development-unfenced): the old \
                writer may still serve\n"
            .into();
    }
    match rt.fence_view(uid) {
        Ok(v) => {
            let owed = if v.missing.is_empty() {
                "none".to_string()
            } else {
                v.missing
                    .iter()
                    .map(|m| format!("{m:?}"))
                    .collect::<Vec<_>>()
                    .join(",")
            };
            format!(
                "writer_fence {:?}\nnew_incarnation {}\nnonce {}\nevidence_owed {owed}\n\
                 serving no: the store serves nothing until fencing evidence activates it\n",
                v.state,
                v.request.new_incarnation,
                v.request
                    .nonce
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
            )
        }
        Err(e) => format!("writer_fence unreadable: {e:?}\n"),
    }
}

#[cfg(test)]
mod seal_tests {
    use super::*;

    fn fencing(dir: &std::path::Path) -> crate::runtime::FencingSetup {
        let k = format!(
            r#"{{"key_id":"{}","public_key":"{}"}}"#,
            "01".repeat(16),
            "02".repeat(32)
        );
        let body = format!(
            r#"{{"mode":"manual","infrastructure_keys":[{k}],"quorum":{{"threshold":1,"keys":[{k}]}},
            "max_credential_lifetime_secs":900,"seal_socket":"/s","seal_service_uid":990,"seal_service_key":"{}","provider_dir":"/p","gateway_dir":"/g",
            "old_instance":"{}","new_instance":"{}"}}"#,
            "03".repeat(32),
            "aa".repeat(16),
            "bb".repeat(16)
        );
        let p = dir.join("f.json");
        std::fs::write(&p, body).unwrap();
        crate::fencing_config::load(&p, Profile::Hardened).unwrap()
    }

    /// The restore's custody calls carry plaintext data keys to the seal
    /// service, so they must use the fencing config's authenticated peer.
    #[test]
    fn a_fenced_restore_talks_to_the_seal_service_as_the_pinned_peer() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config::new(d.path(), [7; 16]);
        cfg.fencing = Some(fencing(d.path()));
        assert!(seal_setup(&mut cfg, Some("/s")).is_ok());
        assert_eq!(cfg.seal_service, Some(PathBuf::from("/s")));
        assert_eq!(cfg.seal_peer.uid, 990);
        assert_eq!(cfg.seal_peer.key, Some([3; 32]));
    }

    #[test]
    fn a_seal_socket_other_than_the_fencing_configs_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config::new(d.path(), [7; 16]);
        cfg.fencing = Some(fencing(d.path()));
        let refused = matches!(
            seal_setup(&mut cfg, Some("/other")),
            Err(Failure::Usage(m)) if m.contains("differs")
        );
        assert!(refused, "a second seal socket must be refused");
        assert_eq!(cfg.seal_service, None);
    }
}
