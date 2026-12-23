//! Typed signing over the `ccsd` socket (ADR 0018, testing-design A3, and ADR
//! 0040): the real binary, a policy file and a ledger file. The fixture chain
//! verifies the signature with the public key and its own transaction bytes.
//! Format 2 is checked the same way against a durable code-signing key.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ccsd_protocol::{
    read_frame, write_frame, Frame, KeyId, Message, PUBLIC_KEY_LEN, TYPED_SIGN_DOMAIN,
};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    fn start(dir: &Path, uid: u32, policy: &Path) -> Self {
        Self::start_with(dir, uid, policy, &[])
    }

    fn start_with(dir: &Path, uid: u32, policy: &Path, more: &[&std::ffi::OsStr]) -> Self {
        let socket = dir.join("ccsd.sock");
        let _ = std::fs::remove_file(&socket);
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &uid.to_string()])
            .arg("--typed-sign")
            .arg(policy)
            .args(more)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !socket.exists() {
            if let Some(s) = child.try_wait().unwrap() {
                panic!("ccsd exited before listening: {s}");
            }
            assert!(started.elapsed() < Duration::from_secs(300), "no bind");
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon { child, socket }
    }
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [7; 16],
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn len_prefix(base: u8, len: usize) -> Vec<u8> {
    assert!(len < 56);
    vec![base + len as u8]
}

/// An EIP-1559 transfer with small fields, all one-byte integers.
fn tx(nonce: u8, value: u8) -> Vec<u8> {
    let mut body = vec![0x82, 0x7a, 0x69]; // chain 31337
    body.push(if nonce == 0 { 0x80 } else { nonce });
    body.extend([0x01, 0x64, 0x82, 0x52, 0x08]); // tip 1, fee 100, gas 21000
    body.push(0x94);
    body.extend([0xab; 20]);
    body.push(value);
    body.extend([0x80, 0xc0]);
    let mut out = vec![0x02];
    out.extend(len_prefix(0xc0, body.len()));
    out.extend(body);
    out
}

fn typed(key_id: KeyId, format: u8, nonce: u64, payload: &[u8], approved: &[u8]) -> Message {
    Message::KeySignTyped {
        key_id,
        format,
        nonce,
        approved_digest: Sha256::digest(approved).into(),
        payload: payload.to_vec(),
    }
}

fn refused_code(m: &Message) -> u16 {
    match m {
        Message::RuntimeRefused { code, .. } => *code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn typed_signing_over_the_socket_and_across_a_daemon_restart() {
    let dir = tempfile::tempdir().unwrap();
    let uid = std::fs::metadata(dir.path()).unwrap().uid();
    let policy = dir.path().join("policy.json");
    let ledger = dir.path().join("nonces");
    std::fs::write(
        &policy,
        format!(
            r#"{{"ledger":{:?},"chain_ids":[31337],"destinations":["{}"],
"max_fee_per_gas":1000,"max_value":100,"budget_per_key":2}}"#,
            ledger.display().to_string(),
            "ab".repeat(20)
        ),
    )
    .unwrap();

    let d = Daemon::start(dir.path(), uid, &policy);
    let Message::KeyInfo { key_id, public_key } = d.call(Message::KeyCreate) else {
        panic!("no key");
    };
    let public: [u8; PUBLIC_KEY_LEN] = public_key;

    // Accepted: the chain verifies the signature over the exact bytes.
    let p0 = tx(0, 5);
    let Message::Signature(sig) = d.call(typed(key_id, 1, 0, &p0, &p0)) else {
        panic!("expected a signature");
    };
    let mut signed = TYPED_SIGN_DOMAIN.to_vec();
    signed.push(1);
    signed.extend(&p0);
    let vk = VerifyingKey::from_sec1_bytes(&public).unwrap();
    assert!(vk
        .verify(&signed, &Signature::from_slice(&sig).unwrap())
        .is_ok());
    // No private key or signature in the ledger file: ids, nonces, tags.
    let raw = std::fs::read(&ledger).unwrap();
    assert_eq!(raw.len(), 32);
    assert!(!raw.windows(64).any(|w| w == sig));

    // Altered bytes, unknown format and a replayed nonce are refused.
    let altered = tx(1, 6);
    assert_eq!(
        refused_code(&d.call(typed(key_id, 1, 1, &altered, &tx(1, 5)))),
        111
    );
    assert_eq!(
        refused_code(&d.call(typed(key_id, 9, 1, &tx(1, 5), &tx(1, 5)))),
        110
    );
    assert_eq!(refused_code(&d.call(typed(key_id, 1, 0, &p0, &p0))), 119);
    assert_eq!(std::fs::read(&ledger).unwrap().len(), 32);

    // The ledger survives a restart. The key does not (keys are in memory),
    // so a new key starts at nonce 0 with its own budget.
    drop(d);
    let d = Daemon::start(dir.path(), uid, &policy);
    let Message::KeyInfo { key_id: k2, .. } = d.call(Message::KeyCreate) else {
        panic!("no key");
    };
    assert!(matches!(
        d.call(typed(k2, 1, 0, &p0, &p0)),
        Message::Signature(_)
    ));
    assert_eq!(std::fs::read(&ledger).unwrap().len(), 64);
}

#[test]
fn a_secp256k1_key_signs_over_the_socket_and_recovers_to_its_address() {
    use k256::ecdsa::{RecoveryId, Signature as KSig, VerifyingKey as KVerifying};
    use sha3::Keccak256;

    let dir = tempfile::tempdir().unwrap();
    let uid = std::fs::metadata(dir.path()).unwrap().uid();
    let policy = dir.path().join("policy.json");
    let ledger = dir.path().join("nonces");
    std::fs::write(
        &policy,
        format!(
            r#"{{"ledger":{:?},"chain_ids":[31337],"destinations":["{}"],
"max_fee_per_gas":1000,"max_value":100,"budget_per_key":2}}"#,
            ledger.display().to_string(),
            "ab".repeat(20)
        ),
    )
    .unwrap();
    let d = Daemon::start(dir.path(), uid, &policy);
    let Message::KeyInfo { key_id, public_key } = d.call(Message::KeyCreateSecp256k1) else {
        panic!("no key");
    };
    let address = &Keccak256::digest(&public_key[1..])[12..].to_vec();

    let p0 = tx(0, 5);
    let Message::SignatureRecoverable(sig) = d.call(typed(key_id, 1, 0, &p0, &p0)) else {
        panic!("expected a recoverable signature");
    };
    let recover = |payload: &[u8]| {
        let hash = Keccak256::digest(payload);
        let s = KSig::from_slice(&sig[..64]).unwrap();
        let vk =
            KVerifying::recover_from_prehash(&hash, &s, RecoveryId::from_byte(sig[64]).unwrap())
                .ok()?;
        Some(Keccak256::digest(&vk.to_sec1_point(false).as_bytes()[1..])[12..].to_vec())
    };
    assert_eq!(recover(&p0).as_ref(), Some(address));
    assert_ne!(recover(&tx(0, 6)).as_ref(), Some(address));

    // Proof of possession is refused for this key, altered bytes and a replay too.
    assert!(matches!(
        d.call(Message::KeySign {
            key_id,
            message: b"x".to_vec()
        }),
        Message::Error(_)
    ));
    assert_eq!(
        refused_code(&d.call(typed(key_id, 1, 1, &tx(1, 6), &tx(1, 5)))),
        111
    );
    assert_eq!(refused_code(&d.call(typed(key_id, 1, 0, &p0, &p0))), 119);
    assert_eq!(std::fs::read(&ledger).unwrap().len(), 32);
}

#[test]
fn a_release_manifest_signs_over_the_socket_and_format_1_is_unchanged_beside_it() {
    const GOLDEN: &[u8] = include_bytes!("data/release_manifest_v1.json");
    let dir = tempfile::tempdir().unwrap();
    let uid = std::fs::metadata(dir.path()).unwrap().uid();
    let policy = dir.path().join("policy.json");
    let ledger = dir.path().join("nonces");
    let golden: serde_json::Value = serde_json::from_slice(GOLDEN).unwrap();
    let version = golden["version"].as_u64().unwrap();
    std::fs::write(
        &policy,
        serde_json::json!({
            "ledger": ledger,
            "chain_ids": [31337],
            "destinations": ["ab".repeat(20)],
            "max_fee_per_gas": 1000,
            "max_value": 100,
            "budget_per_key": 2,
            "release_manifest": {
                "environments": [golden["environment"]],
                "names": [golden["name"]],
                "budget_per_key": 2
            }
        })
        .to_string(),
    )
    .unwrap();
    let store = dir.path().join("store");
    std::fs::create_dir(&store).unwrap();
    std::fs::set_permissions(&store, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let admin = uid.to_string();
    let d = Daemon::start_with(
        dir.path(),
        uid,
        &policy,
        &[
            "--test-software-seal".as_ref(),
            "--store".as_ref(),
            store.as_os_str(),
            "--create-store".as_ref(),
            "--admin".as_ref(),
            admin.as_ref(),
        ],
    );
    assert_eq!(d.call(Message::VaultInit), Message::ControlOk);
    let Message::KeyInfo { key_id, public_key } = d.call(Message::SigningKeyCreate {
        name: "web".into(),
        owner_uid: uid,
        tier: 1,
    }) else {
        panic!("no code-signing key");
    };
    let Message::Signature(sig) = d.call(typed(key_id, 2, version, GOLDEN, GOLDEN)) else {
        panic!("expected a signature");
    };
    let signed = [TYPED_SIGN_DOMAIN, &[2], GOLDEN].concat();
    assert!(VerifyingKey::from_sec1_bytes(&public_key)
        .unwrap()
        .verify(&signed, &Signature::from_slice(&sig).unwrap())
        .is_ok());
    // Altered bytes and a replayed version are refused.
    assert_eq!(
        refused_code(&d.call(typed(key_id, 2, version, GOLDEN, b"other"))),
        111
    );
    assert_eq!(
        refused_code(&d.call(typed(key_id, 2, version, GOLDEN, GOLDEN))),
        119
    );

    // Format 1 beside it: a workload key signs a transfer as before, and the
    // two classes never cross.
    let Message::KeyInfo { key_id: w, .. } = d.call(Message::KeyCreate) else {
        panic!("no key");
    };
    let p0 = tx(0, 5);
    assert!(matches!(
        d.call(typed(w, 1, 0, &p0, &p0)),
        Message::Signature(_)
    ));
    assert_eq!(refused_code(&d.call(typed(key_id, 1, 0, &p0, &p0))), 125);
    assert_eq!(
        refused_code(&d.call(typed(w, 2, version, GOLDEN, GOLDEN))),
        125
    );
    // One record each: two accepted formats share one ledger.
    assert_eq!(std::fs::read(&ledger).unwrap().len(), 64);
}
