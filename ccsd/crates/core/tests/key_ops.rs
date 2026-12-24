//! End-to-end tests of key create, sign, and inspect over the `ccsd` socket.
//!
//! The real `ccsd` binary runs on a socket in a temporary directory. A test
//! process has one UID, so the wrong-peer cases use two routes: a daemon that
//! does not allow this UID, and a key store asked on behalf of a second UID.

use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ccsd_core::keys::{KeyError, KeyStore, MAX_KEYS_PER_UID};
use ccsd_protocol::{
    read_frame, write_frame, ErrorCode, Frame, KeyId, Message, KEY_ID_LEN, PUBLIC_KEY_LEN,
    SIGNATURE_LEN, SIGN_DOMAIN,
};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};

struct Daemon {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Daemon {
    fn start(allowed_uids: &[u32]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ccsd.sock");
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket").arg(&socket);
        for uid in allowed_uids {
            cmd.arg("--allow-uid").arg(uid.to_string());
        }
        cmd.stdin(Stdio::null()).stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let started = Instant::now();
        while !socket.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("ccsd exited before listening: {status}");
            }
            assert!(started.elapsed() < Duration::from_secs(300), "no bind");
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon {
            child,
            socket,
            _dir: dir,
        }
    }

    fn connect(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(300)))
            .unwrap();
        stream
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn own_uid() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    std::fs::metadata(dir.path()).unwrap().uid()
}

fn call(stream: &mut UnixStream, message: Message) -> Message {
    let request_id = [7u8; 16];
    write_frame(
        stream,
        &Frame {
            request_id,
            message,
        },
    )
    .unwrap();
    let reply = read_frame(stream).unwrap();
    assert_eq!(reply.request_id, request_id);
    reply.message
}

fn create(stream: &mut UnixStream) -> (KeyId, [u8; PUBLIC_KEY_LEN]) {
    match call(stream, Message::KeyCreate) {
        Message::KeyInfo { key_id, public_key } => (key_id, public_key),
        other => panic!("expected KeyInfo, got {other:?}"),
    }
}

#[test]
fn create_inspect_and_sign_prove_possession() {
    let daemon = Daemon::start(&[own_uid()]);
    let mut stream = daemon.connect();

    let (key_id, public_key) = create(&mut stream);
    let (other_id, other_public) = create(&mut stream);
    assert_ne!(key_id, other_id);
    assert_ne!(public_key, other_public);

    // Inspect answers the same ID and public key, on any connection of the owner.
    let mut second = daemon.connect();
    assert_eq!(
        call(&mut second, Message::KeyInspect(key_id)),
        Message::KeyInfo { key_id, public_key }
    );

    // The signature verifies under the public key over the domain prefix and
    // the message, and under no other key or message.
    let challenge = b"claim challenge 1";
    let Message::Signature(sig) = call(
        &mut stream,
        Message::KeySign {
            key_id,
            message: challenge.to_vec(),
        },
    ) else {
        panic!("expected Signature");
    };
    // `VerifyingKey::verify` hashes with SHA-256: this is the ES256 check
    // `melt-auth` makes on its own tokens.
    let signature = Signature::from_slice(&sig).unwrap();
    let verify = |public: &[u8; PUBLIC_KEY_LEN], message: &[u8]| {
        let mut signed = SIGN_DOMAIN.to_vec();
        signed.extend_from_slice(message);
        VerifyingKey::from_sec1_bytes(public)
            .unwrap()
            .verify(&signed, &signature)
    };
    assert!(verify(&public_key, challenge).is_ok());
    assert!(verify(&public_key, b"claim challenge 2").is_err());
    assert!(verify(&other_public, challenge).is_err());
    // Without the domain prefix the signature is not a signature over the bare message.
    let bare = VerifyingKey::from_sec1_bytes(&public_key)
        .unwrap()
        .verify(challenge, &signature);
    assert!(bare.is_err());
}

#[test]
fn unknown_key_is_refused_and_closes_the_connection() {
    let daemon = Daemon::start(&[own_uid()]);
    let mut stream = daemon.connect();
    let missing = [9u8; KEY_ID_LEN];
    for message in [
        Message::KeyInspect(missing),
        Message::KeySign {
            key_id: missing,
            message: b"x".to_vec(),
        },
    ] {
        let mut stream = daemon.connect();
        assert_eq!(
            call(&mut stream, message),
            Message::Error(ErrorCode::UnknownKey)
        );
        assert!(read_frame(&mut stream).is_err(), "connection stays open");
    }
    // The first connection is unaffected.
    assert!(matches!(
        call(&mut stream, Message::KeyCreate),
        Message::KeyInfo { .. }
    ));
}

#[test]
fn peer_not_on_the_allow_list_cannot_create_or_sign() {
    let me = own_uid();
    let daemon = Daemon::start(&[me.wrapping_add(1)]);
    for message in [
        Message::KeyCreate,
        Message::KeySign {
            key_id: [1; KEY_ID_LEN],
            message: b"x".to_vec(),
        },
    ] {
        let mut stream = daemon.connect();
        let _ = write_frame(
            &mut stream,
            &Frame {
                request_id: [1; 16],
                message,
            },
        );
        let reply = read_frame(&mut stream).unwrap();
        assert_eq!(reply.message, Message::Error(ErrorCode::Unauthorized));
    }
}

#[test]
fn key_is_usable_only_by_its_owner_uid() {
    let store = KeyStore::default();
    let (id, public) = store.create(1000).unwrap();
    assert_eq!(store.inspect(1000, &id), Ok(public));
    assert!(store.sign(1000, &id, b"m").is_ok());
    // A second UID is refused for both sign and inspect, with the owner untouched.
    assert_eq!(store.sign(1001, &id, b"m"), Err(KeyError::NotOwner));
    assert_eq!(store.inspect(1001, &id), Err(KeyError::NotOwner));
    assert_eq!(
        store.sign(1001, &[0; KEY_ID_LEN], b"m"),
        Err(KeyError::Unknown)
    );
    assert!(store.sign(1000, &id, b"m").is_ok());
}

#[test]
fn one_uid_at_its_key_quota_leaves_room_for_another_uid() {
    let store = KeyStore::default();
    for _ in 0..MAX_KEYS_PER_UID {
        store.create(1000).unwrap();
    }
    assert_eq!(store.create(1000).err(), Some(KeyError::QuotaExceeded));
    // Another UID is not starved.
    assert!(store.create(1001).is_ok());
}

#[test]
fn a_deleted_key_frees_quota_for_its_owner() {
    let store = KeyStore::default();
    let ids: Vec<KeyId> = (0..MAX_KEYS_PER_UID)
        .map(|_| store.create(1000).unwrap().0)
        .collect();
    assert_eq!(store.create(1000).err(), Some(KeyError::QuotaExceeded));
    store.delete(1000, &ids[0]).unwrap();
    assert!(store.create(1000).is_ok());
}

#[test]
fn only_the_owner_uid_can_delete_a_key() {
    let store = KeyStore::default();
    let (id, _) = store.create(1000).unwrap();
    assert_eq!(store.delete(1001, &id), Err(KeyError::NotOwner));
    assert!(store.sign(1000, &id, b"m").is_ok());
    assert_eq!(store.delete(1000, &id), Ok(()));
    assert_eq!(store.sign(1000, &id, b"m"), Err(KeyError::Unknown));
    assert_eq!(store.inspect(1000, &id), Err(KeyError::Unknown));
    assert_eq!(store.delete(1000, &id), Err(KeyError::Unknown));
}

#[test]
fn key_delete_over_the_socket_removes_the_key() {
    let daemon = Daemon::start(&[own_uid()]);
    let mut stream = daemon.connect();
    let (key_id, _) = create(&mut stream);
    assert_eq!(
        call(&mut stream, Message::KeyDelete(key_id)),
        Message::ControlOk
    );
    let mut second = daemon.connect();
    assert_eq!(
        call(&mut second, Message::KeyInspect(key_id)),
        Message::Error(ErrorCode::UnknownKey)
    );
}

#[test]
fn keys_and_signatures_follow_the_es256_profile() {
    let store = KeyStore::default();
    let (id, public) = store.create(1000).unwrap();
    // An uncompressed SEC1 point on P-256, as the discovery contract states.
    assert_eq!(public[0], 0x04);
    let verifying = VerifyingKey::from_sec1_bytes(&public).unwrap();
    for n in 0u32..64 {
        let message = n.to_be_bytes();
        let sig: [u8; SIGNATURE_LEN] = store.sign(1000, &id, &message).unwrap();
        let signature = Signature::from_slice(&sig).unwrap();
        // ADR 0001: fixed r || s, normalized to low S.
        assert!(
            signature.normalize_s() == signature,
            "signature {n} has high S"
        );
        let mut signed = SIGN_DOMAIN.to_vec();
        signed.extend_from_slice(&message);
        assert!(verifying.verify(&signed, &signature).is_ok());
    }
}

// ---- a workload key does not survive a restart (ADR 0036) -------------------

#[test]
fn no_key_survives_a_restart_and_a_retired_key_is_refused_by_name() {
    let uid = own_uid();
    let first = KeyStore::default();
    let (kept, _) = first.create(uid).unwrap();
    let (retired, _) = first.create(uid).unwrap();
    first.delete(uid, &retired).unwrap();
    assert_eq!(first.delete(uid, &retired), Err(KeyError::Unknown));
    assert!(first.sign(uid, &kept, b"m").is_ok());
    // A restart is a new store: it holds no key, the kept one included.
    let after = KeyStore::default();
    assert_eq!(after.inspect(uid, &kept), Err(KeyError::Unknown));
    assert_eq!(after.sign(uid, &kept, b"m"), Err(KeyError::Unknown));
    assert_eq!(after.inspect(uid, &retired), Err(KeyError::Unknown));
    // The workload makes a new key, and it is a different key.
    let (again, public) = after.create(uid).unwrap();
    assert_ne!(again, kept);
    assert!(after.sign(uid, &again, b"m").is_ok());
    assert_eq!(after.inspect(uid, &again), Ok(public));
}

#[test]
fn defeat_run_a_store_that_keeps_a_deleted_key_wrongly_still_signs() {
    let uid = own_uid();
    let store = KeyStore::default();
    store.defeat_keep_deleted_keys();
    let (id, _) = store.create(uid).unwrap();
    store.delete(uid, &id).unwrap();
    // The real store refuses here with `Unknown`. With the switch it signs.
    assert!(
        store.sign(uid, &id, b"m").is_ok(),
        "the defeat switch did not keep the retired key"
    );
}
