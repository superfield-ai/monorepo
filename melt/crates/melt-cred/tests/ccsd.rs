//! The `ccsd` client against a real `ccsd` daemon.
//!
//! melt-cred links only `ccsd-protocol`, never the daemon. The test builds the `ccsd` binary with cargo.
//! It runs the binary as a separate process on a socket in a temporary directory. A test process has
//! one UID, so the refused-peer case starts a daemon that allows a different UID.

use melt_cred::ccsd::{CcsdClient, CcsdError, Refusal, KEY_ID_LEN, SIGN_DOMAIN};
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{Signature, VerifyingKey};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Build `ccsd` once per test binary and return its path. Fails loudly: this test may not skip.
fn ccsd_bin() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args([
                "build",
                "-q",
                "-p",
                "ccsd-core",
                "--bin",
                "ccsd",
                "--message-format=json",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for ccsd");
        assert!(out.status.success(), "cargo build -p ccsd-core failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let path = stdout
            .lines()
            .filter_map(|line| line.split("\"executable\":\"").nth(1))
            .filter_map(|rest| rest.split('"').next())
            .find(|p| p.ends_with("/ccsd"))
            .expect("cargo reported no ccsd executable");
        PathBuf::from(path)
    })
}

struct Daemon {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Daemon {
    fn start(allowed_uid: u32) -> Daemon {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ccsd.sock");
        let mut child = Command::new(ccsd_bin())
            .arg("--socket")
            .arg(&socket)
            .arg("--allow-uid")
            .arg(allowed_uid.to_string())
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !socket.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("ccsd exited before listening: {status}");
            }
            assert!(started.elapsed() < TIMEOUT, "ccsd did not bind");
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon {
            child,
            socket,
            _dir: dir,
        }
    }

    fn client(&self) -> CcsdClient {
        CcsdClient::connect(&self.socket, TIMEOUT).unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The uid the daemon will see for this process. `/proc/self` is owned by the process's effective uid, so this holds
/// for root and for an unprivileged user alike. A tempdir's owner is not the process uid under every CI profile.
fn own_uid() -> u32 {
    std::fs::metadata("/proc/self").unwrap().uid()
}

#[test]
fn create_inspect_and_sign_through_melt() {
    let daemon = Daemon::start(own_uid());
    let mut client = daemon.client();
    client.ping(b"hello").unwrap();

    let key = client.create_key().unwrap();
    assert_eq!(key.public_key[0], 0x04);
    // Inspect answers the same key on a second connection of the same UID.
    assert_eq!(daemon.client().inspect_key(&key.key_id).unwrap(), key);

    let challenge = b"claim challenge";
    let sig = client.sign(&key.key_id, challenge).unwrap();
    let signature = Signature::from_slice(&sig).unwrap();
    assert!(signature.normalize_s() == signature, "ccsd returned high S");
    let verifying = VerifyingKey::from_sec1_bytes(&key.public_key).unwrap();
    let mut signed = SIGN_DOMAIN.to_vec();
    signed.extend_from_slice(challenge);
    verifying.verify(&signed, &signature).unwrap();
    // Without the domain prefix it is not a signature over the bare message.
    assert!(verifying.verify(challenge, &signature).is_err());
}

#[test]
fn missing_key_is_a_typed_refusal_and_closes_the_client() {
    let daemon = Daemon::start(own_uid());
    let mut client = daemon.client();
    let missing = [7u8; KEY_ID_LEN];
    assert!(matches!(
        client.inspect_key(&missing),
        Err(CcsdError::Refused(Refusal::UnknownKey))
    ));
    // The daemon closed the connection, and the client knows it.
    assert!(matches!(client.create_key(), Err(CcsdError::Io(_))));
    let mut fresh = daemon.client();
    assert!(matches!(
        fresh.sign(&missing, b"m"),
        Err(CcsdError::Refused(Refusal::UnknownKey))
    ));
}

#[test]
fn peer_not_on_the_allow_list_is_refused() {
    let daemon = Daemon::start(own_uid().wrapping_add(1));
    let mut client = daemon.client();
    assert!(matches!(
        client.create_key(),
        Err(CcsdError::Refused(Refusal::Unauthorized))
    ));
}

/// The daemon refuses a disallowed peer as soon as it accepts. A client that sends its first request later
/// (a loaded host, a slow scheduler) must still read the typed refusal, never a broken pipe.
#[test]
fn late_request_from_a_refused_peer_still_gets_the_typed_refusal() {
    let daemon = Daemon::start(own_uid().wrapping_add(1));
    let mut client = daemon.client();
    assert!(
        client.wait_readable(TIMEOUT).unwrap(),
        "the refusal was not readable"
    );
    match client.create_key() {
        Err(CcsdError::Refused(Refusal::Unauthorized)) => {}
        other => panic!("expected the typed Unauthorized refusal, got {other:?}"),
    }
}

#[test]
fn oversized_message_is_refused_before_sending() {
    let daemon = Daemon::start(own_uid());
    let mut client = daemon.client();
    let key = client.create_key().unwrap();
    assert!(matches!(
        client.sign(&key.key_id, &vec![0u8; 65_537]),
        Err(CcsdError::MessageTooLong)
    ));
}
