//! Typed transaction signing over the `ccsd` socket (ADR 0018, testing-design
//! A3): the real binary, a policy file and a ledger file. The fixture chain
//! verifies the signature with the public key and its own transaction bytes.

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
        let socket = dir.join("ccsd.sock");
        let _ = std::fs::remove_file(&socket);
        let mut child = Command::new(env!("CARGO_BIN_EXE_ccsd"))
            .arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &uid.to_string()])
            .arg("--typed-sign")
            .arg(policy)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !socket.exists() {
            if let Some(s) = child.try_wait().unwrap() {
                panic!("ccsd exited before listening: {s}");
            }
            assert!(started.elapsed() < Duration::from_secs(10), "no bind");
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon { child, socket }
    }
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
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
