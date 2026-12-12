//! The `ccsd --fencing-config` file (ADR 0027): a JSON document that holds what
//! a recovered store needs to hold itself fenced. It holds public keys and
//! paths. It holds no private key.
//!
//! ```json
//! {
//!   "mode": "infrastructure",
//!   "infrastructure_keys": [{"key_id": "<32 hex>", "public_key": "<64 hex>"}],
//!   "quorum": {"threshold": 2, "keys": [{"key_id": "...", "public_key": "..."}]},
//!   "max_credential_lifetime_secs": 900,
//!   "seal_socket": "/path/seal.sock",
//!   "seal_service_uid": 990,
//!   "seal_service_key": "<64 hex>",
//!   "provider_dir": "/path/providers",
//!   "gateway_dir": "/path/gateway",
//!   "old_instance": "<32 hex>",
//!   "new_instance": "<32 hex>",
//!   "checkpoint_socket": "/path/checkpoint.sock",
//!   "checkpoint_service_uid": 991,
//!   "checkpoint_key": "<64 hex>"
//! }
//! ```
//!
//! The profile is the daemon's `--profile`, not a field: the hardened profile
//! refuses `unfenced_activation` whatever the file says.
//!
//! The three `checkpoint_*` fields go together. They pin the checkpoint store a
//! restore trusts for freshness: its socket, the UID that must hold it and the
//! verifier key its checkpoints are signed with. `ccsd-ctl restore --profile
//! hardened` reads them from this file only, and only when the file belongs to
//! root and no group or other can write it ([`load_install`]), so nothing the
//! caller says decides freshness (ADR 0031, ADR 0033, review of 11 December
//! 2026, finding C3).

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::fencing::{FenceConfig, FencingMode, LocalItem1, Roster};
use crate::operator_seal::SealPeer;
use crate::platform::Profile;
use crate::receipt::PinnedKey;
use crate::runtime::FencingSetup;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    key_id: String,
    public_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuorumFile {
    threshold: usize,
    keys: Vec<KeyFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    mode: String,
    infrastructure_keys: Vec<KeyFile>,
    quorum: QuorumFile,
    max_credential_lifetime_secs: u64,
    seal_socket: PathBuf,
    /// The UID of the seal service (ADR 0038). Needed by the hardened profile.
    #[serde(default)]
    seal_service_uid: Option<u32>,
    /// The seal service's Ed25519 public key, 64 hex digits. Needed by the
    /// hardened profile.
    #[serde(default)]
    seal_service_key: Option<String>,
    provider_dir: PathBuf,
    gateway_dir: PathBuf,
    old_instance: String,
    new_instance: String,
    /// The checkpoint store's socket. Goes with the two fields below.
    #[serde(default)]
    checkpoint_socket: Option<PathBuf>,
    /// The UID that must hold the checkpoint store's socket.
    #[serde(default)]
    checkpoint_service_uid: Option<u32>,
    /// The checkpoint verifier's Ed25519 public key, 64 hex digits.
    #[serde(default)]
    checkpoint_key: Option<String>,
}

/// The checkpoint store a restore trusts, pinned by the install config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointPin {
    pub socket: PathBuf,
    pub service_uid: u32,
    pub verifier_key: [u8; 32],
}

fn hex_fixed<const N: usize>(what: &str, s: &str) -> Result<[u8; N], String> {
    let v = hex::decode(s).map_err(|_| format!("{what} is not hex"))?;
    v.try_into()
        .map_err(|_| format!("{what} must be {N} bytes ({} hex digits)", 2 * N))
}

fn pinned(k: &KeyFile) -> Result<PinnedKey, String> {
    Ok(PinnedKey {
        key_id: hex_fixed::<16>("key_id", &k.key_id)?,
        public_key: hex_fixed::<32>("public_key", &k.public_key)?,
    })
}

/// Reads and checks the file.
pub fn load(path: &Path, profile: Profile) -> Result<FencingSetup, String> {
    let raw = std::fs::read(path)
        .map_err(|e| format!("--fencing-config: cannot read {}: {e}", path.display()))?;
    parse(&raw, profile).map(|(s, _)| s)
}

/// Reads the file as the install config of a restore: the fencing setup and
/// the pinned checkpoint store, if the file names one. With `owner` (root,
/// UID 0, outside tests) the file must belong to it and no group or other may
/// write it. Ownership and mode are read from the open file, so the bytes
/// checked are the bytes read.
pub fn load_install(
    path: &Path,
    profile: Profile,
    owner: Option<u32>,
) -> Result<(FencingSetup, Option<CheckpointPin>), String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let cannot =
        |e: std::io::Error| format!("--fencing-config: cannot read {}: {e}", path.display());
    let mut f = std::fs::File::open(path).map_err(cannot)?;
    let m = f.metadata().map_err(cannot)?;
    if let Some(owner) = owner.filter(|&o| !m.is_file() || m.uid() != o || m.mode() & 0o022 != 0) {
        return Err(format!(
            "--fencing-config: {} must be a file owned by UID {owner} and not group or other \
             writable (uid {}, mode {:04o}): the install config decides freshness",
            path.display(),
            m.uid(),
            m.mode() & 0o7777
        ));
    }
    let mut raw = Vec::new();
    f.by_ref()
        .take(64 * 1024 + 1)
        .read_to_end(&mut raw)
        .map_err(cannot)?;
    parse(&raw, profile)
}

fn parse(raw: &[u8], profile: Profile) -> Result<(FencingSetup, Option<CheckpointPin>), String> {
    if raw.len() > 64 * 1024 {
        return Err("--fencing-config: file is too large".into());
    }
    let f: File = serde_json::from_slice(raw).map_err(|e| format!("--fencing-config: {e}"))?;
    let checkpoint = match (
        &f.checkpoint_socket,
        f.checkpoint_service_uid,
        &f.checkpoint_key,
    ) {
        (None, None, None) => None,
        (Some(socket), Some(service_uid), Some(k)) => Some(CheckpointPin {
            socket: socket.clone(),
            service_uid,
            verifier_key: hex_fixed::<32>("checkpoint_key", k)?,
        }),
        _ => {
            return Err(
                "--fencing-config: checkpoint_socket, checkpoint_service_uid and \
                 checkpoint_key go together"
                    .into(),
            )
        }
    };
    let mode = match f.mode.as_str() {
        "infrastructure" => FencingMode::Infrastructure,
        "manual" => FencingMode::Manual,
        other => return Err(format!("--fencing-config: unknown mode {other:?}")),
    };
    let keys = |v: &[KeyFile]| v.iter().map(pinned).collect::<Result<Vec<_>, _>>();
    let quorum = Roster {
        keys: keys(&f.quorum.keys)?,
        threshold: f.quorum.threshold,
    };
    if quorum.threshold == 0 || quorum.threshold > quorum.keys.len() {
        return Err("--fencing-config: quorum threshold must be 1 to the number of keys".into());
    }
    // One signer listed twice would meet a threshold alone.
    for (i, k) in quorum.keys.iter().enumerate() {
        if quorum.keys[..i]
            .iter()
            .any(|o| o.key_id == k.key_id || o.public_key == k.public_key)
        {
            return Err("--fencing-config: a quorum key is listed twice".into());
        }
    }
    // A zero wait would satisfy item 2 with no termination evidence.
    if profile == Profile::Hardened && f.max_credential_lifetime_secs == 0 {
        return Err(
            "--fencing-config: the hardened profile needs max_credential_lifetime_secs above 0"
                .into(),
        );
    }
    let old_instance = hex_fixed::<16>("old_instance", &f.old_instance)?;
    let new_instance = hex_fixed::<16>("new_instance", &f.new_instance)?;
    if old_instance == new_instance {
        return Err("--fencing-config: old_instance and new_instance are the same".into());
    }
    let seal_peer = match (f.seal_service_uid, &f.seal_service_key) {
        (Some(uid), Some(k)) => SealPeer {
            uid,
            key: Some(hex_fixed::<32>("seal_service_key", k)?),
        },
        _ if profile == Profile::Hardened => {
            return Err(
                "--fencing-config: the hardened profile needs seal_service_uid and \
                 seal_service_key (the seal service must be authenticated)"
                    .into(),
            )
        }
        (None, None) => SealPeer::own(),
        _ => {
            return Err(
                "--fencing-config: seal_service_uid and seal_service_key go together".into(),
            )
        }
    };
    Ok((
        FencingSetup {
            config: FenceConfig::new(
                profile,
                mode,
                keys(&f.infrastructure_keys)?,
                quorum,
                f.max_credential_lifetime_secs,
            ),
            item1: LocalItem1 {
                seal_socket: f.seal_socket,
                seal_peer,
                provider_dir: f.provider_dir,
                gateway_dir: f.gateway_dir,
            },
            old_instance,
            new_instance,
        },
        checkpoint,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("f.json");
        std::fs::write(&p, body).unwrap();
        p
    }

    fn good(old: &str) -> String {
        let k = format!(
            r#"{{"key_id":"{}","public_key":"{}"}}"#,
            "01".repeat(16),
            "02".repeat(32)
        );
        format!(
            r#"{{"mode":"manual","infrastructure_keys":[{k}],"quorum":{{"threshold":1,"keys":[{k}]}},
            "max_credential_lifetime_secs":900,"seal_socket":"/s","seal_service_uid":990,"seal_service_key":"{key}","provider_dir":"/p","gateway_dir":"/g",
            "old_instance":"{old}","new_instance":"{}"}}"#,
            "bb".repeat(16),
            key = "03".repeat(32)
        )
    }

    #[test]
    fn a_good_file_loads_and_a_bad_one_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let ok = file(d.path(), &good(&"aa".repeat(16)));
        let s = load(&ok, Profile::Hardened).unwrap();
        assert_eq!(s.config.mode, FencingMode::Manual);
        assert_eq!(s.config.profile, Profile::Hardened);
        let same = file(d.path(), &good(&"bb".repeat(16)));
        assert!(load(&same, Profile::Hardened).is_err());
        let short = file(d.path(), &good("aa"));
        assert!(load(&short, Profile::Hardened).is_err());
        let junk = file(d.path(), "{}");
        assert!(load(&junk, Profile::Hardened).is_err());
    }

    /// Review of 11 December 2026, finding F5.
    #[test]
    fn a_duplicated_quorum_key_or_a_zero_wait_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let same_key = format!(
            r#"{{"key_id":"{}","public_key":"{}"}}"#,
            "04".repeat(16),
            "02".repeat(32)
        );
        let two = good(&"aa".repeat(16)).replace(
            r#""quorum":{"threshold":1,"keys":["#,
            &format!(r#""quorum":{{"threshold":2,"keys":[{same_key},"#),
        );
        let e = load(&file(d.path(), &two), Profile::Development)
            .err()
            .unwrap();
        assert!(e.contains("listed twice"), "{e}");
        let zero = good(&"aa".repeat(16)).replace(
            r#""max_credential_lifetime_secs":900"#,
            r#""max_credential_lifetime_secs":0"#,
        );
        let e = load(&file(d.path(), &zero), Profile::Hardened)
            .err()
            .unwrap();
        assert!(e.contains("above 0"), "{e}");
        assert!(load(&file(d.path(), &zero), Profile::Development).is_ok());
    }

    #[test]
    fn the_hardened_profile_needs_an_authenticated_seal_service() {
        let d = tempfile::tempdir().unwrap();
        let bare = good(&"aa".repeat(16))
            .replace(r#""seal_service_uid":990,"#, "")
            .replace(&format!(r#""seal_service_key":"{}","#, "03".repeat(32)), "");
        let p = file(d.path(), &bare);
        let e = load(&p, Profile::Hardened).err().unwrap();
        assert!(e.contains("seal_service_uid"), "{e}");
        // Development accepts it and takes the current UID with no pinned key.
        let s = load(&p, Profile::Development).unwrap();
        assert_eq!(s.item1.seal_peer, SealPeer::own());
        let full = load(&file(d.path(), &good(&"aa".repeat(16))), Profile::Hardened).unwrap();
        assert_eq!(full.item1.seal_peer.uid, 990);
        assert_eq!(full.item1.seal_peer.key, Some([3; 32]));
    }
}

#[cfg(test)]
mod pin_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn me() -> u32 {
        // SAFETY: getuid has no preconditions.
        unsafe { libc::getuid() }
    }

    fn body(extra: &str) -> String {
        let k = format!(
            r#"{{"key_id":"{}","public_key":"{}"}}"#,
            "01".repeat(16),
            "02".repeat(32)
        );
        format!(
            r#"{{"mode":"manual","infrastructure_keys":[{k}],"quorum":{{"threshold":1,"keys":[{k}]}},
            "max_credential_lifetime_secs":900,"seal_socket":"/s","seal_service_uid":990,"seal_service_key":"{}","provider_dir":"/p","gateway_dir":"/g",
            "old_instance":"{}","new_instance":"{}"{extra}}}"#,
            "03".repeat(32),
            "aa".repeat(16),
            "bb".repeat(16)
        )
    }

    fn write(dir: &Path, text: &str, mode: u32) -> PathBuf {
        let p = dir.join("install.json");
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    const PIN: &str = r#","checkpoint_socket":"/k","checkpoint_service_uid":991,"checkpoint_key":"4444444444444444444444444444444444444444444444444444444444444444""#;

    #[test]
    fn the_checkpoint_pin_loads_and_its_fields_go_together() {
        let d = tempfile::tempdir().unwrap();
        let p = write(d.path(), &body(PIN), 0o644);
        let (_, pin) = load_install(&p, Profile::Hardened, Some(me())).unwrap();
        assert_eq!(
            pin,
            Some(CheckpointPin {
                socket: PathBuf::from("/k"),
                service_uid: 991,
                verifier_key: [0x44; 32],
            })
        );
        let p = write(d.path(), &body(""), 0o644);
        assert_eq!(
            load_install(&p, Profile::Hardened, Some(me())).unwrap().1,
            None
        );
        let p = write(d.path(), &body(r#","checkpoint_socket":"/k""#), 0o644);
        let e = load_install(&p, Profile::Hardened, Some(me()))
            .err()
            .unwrap();
        assert!(e.contains("go together"), "{e}");
        // The daemon's loader accepts the same file.
        let p = write(d.path(), &body(PIN), 0o644);
        assert!(load(&p, Profile::Hardened).is_ok());
    }

    #[test]
    fn an_install_config_of_another_owner_or_writable_by_others_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let p = write(d.path(), &body(PIN), 0o644);
        // Root's file is what production asks for. This one is ours.
        let e = load_install(&p, Profile::Hardened, Some(0)).err();
        if me() != 0 {
            assert!(e.unwrap().contains("must be a file owned by UID 0"));
        }
        let e = load_install(&p, Profile::Hardened, Some(me() + 1))
            .err()
            .unwrap();
        assert!(e.contains("owned by UID"), "{e}");
        for mode in [0o664, 0o646] {
            let p = write(d.path(), &body(PIN), mode);
            let e = load_install(&p, Profile::Hardened, Some(me()))
                .err()
                .unwrap();
            assert!(e.contains("not group or other"), "{mode:o}: {e}");
        }
        // Without an owner (development) neither is checked.
        let p = write(d.path(), &body(PIN), 0o666);
        assert!(load_install(&p, Profile::Development, None).is_ok());
    }
}
