//! The `ccsd` client against a real `ccsd` daemon.
//!
//! melt-cred links only `ccsd-protocol`, never the daemon. The test builds the `ccsd` binary with cargo.
//! It runs the binary as a separate process on a socket in a temporary directory. A test process has
//! one UID, so the refused-peer case starts a daemon that allows a different UID.

use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use melt_cred::ccsd::{
    verify_release_manifest, CcsdClient, CcsdError, Refusal, KEY_ID_LEN, SIGN_DOMAIN,
    TYPED_SIGN_DOMAIN,
};
use melt_web_bundle::Manifest;
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{Signature, VerifyingKey};
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Build `ccsd` and `ccsd-seal-service` once per test binary and return their paths. Fails loudly: this test may not
/// skip.
fn bins() -> &'static (PathBuf, PathBuf) {
    static BIN: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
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
                "--bin",
                "ccsd-seal-service",
                "--message-format=json",
            ])
            .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for ccsd");
        assert!(out.status.success(), "cargo build -p ccsd-core failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let find = |name: &str| {
            let end = format!("/{name}");
            stdout
                .lines()
                .filter_map(|line| line.split("\"executable\":\"").nth(1))
                .filter_map(|rest| rest.split('"').next())
                .find(|p| p.ends_with(&end))
                .map(PathBuf::from)
                .unwrap_or_else(|| panic!("cargo reported no {name} executable"))
        };
        (find("ccsd"), find("ccsd-seal-service"))
    })
}

fn ccsd_bin() -> &'static PathBuf {
    &bins().0
}

/// Starts `ccsd-seal-service` with its KEK in `dir/seal` and its socket at `dir/seal.sock`, and returns it with the
/// flags that make `ccsd` keep no KEK and ask it: no software seal is left (feature `ccsd-software-seal-retired`).
fn seal_service(dir: &std::path::Path, uid: u32) -> (Child, Vec<String>) {
    let socket = dir.join("seal.sock");
    let mut child = Command::new(&bins().1)
        .arg("--dir")
        .arg(dir.join("seal"))
        .arg("--socket")
        .arg(&socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut key = None;
    let mut line = String::new();
    while std::io::BufRead::read_line(&mut err, &mut line).unwrap_or(0) > 0 {
        if let Some(k) = line.strip_prefix("ccsd-seal-service: public key ") {
            key = Some(k.trim().to_owned());
        }
        if line.contains("listening on") {
            break;
        }
        line.clear();
    }
    let key = key.unwrap_or_else(|| panic!("ccsd-seal-service printed no public key: {line}"));
    // Keep its stderr open, so a later line never meets a closed pipe.
    std::thread::spawn(move || std::io::copy(&mut err, &mut std::io::sink()));
    let flags = vec![
        "--seal-service".into(),
        socket.display().to_string(),
        "--seal-service-uid".into(),
        uid.to_string(),
        "--seal-service-key".into(),
        key,
    ];
    (child, flags)
}

struct Daemon {
    child: Child,
    socket: PathBuf,
    /// The seal service of a daemon with a store.
    seal: Option<Child>,
    _dir: tempfile::TempDir,
}

impl Daemon {
    fn start(allowed_uid: u32) -> Daemon {
        Daemon::start_in(tempfile::tempdir().unwrap(), allowed_uid, &[])
    }

    fn start_in(dir: tempfile::TempDir, allowed_uid: u32, more: &[&std::ffi::OsStr]) -> Daemon {
        let socket = dir.path().join("ccsd.sock");
        let mut child = Command::new(ccsd_bin())
            .arg("--socket")
            .arg(&socket)
            .arg("--allow-uid")
            .arg(allowed_uid.to_string())
            .args(more)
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
            seal: None,
            _dir: dir,
        }
    }

    fn client(&self) -> CcsdClient {
        CcsdClient::connect(&self.socket, TIMEOUT).unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        for child in std::iter::once(&mut self.child).chain(self.seal.as_mut()) {
            let _ = child.kill();
            let _ = child.wait();
        }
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

/// The golden release manifest of `melt-web-bundle`, which CCSD must accept byte for byte.
const MANIFEST: &[u8] = include_bytes!("../../melt-web-bundle/tests/data/release_manifest_v1.json");

#[test]
fn a_release_manifest_signed_by_a_real_ccsd_verifies() {
    let golden = Manifest::parse(MANIFEST).unwrap();
    let version = golden.version;
    let uid = own_uid();
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    std::fs::create_dir(&store).unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    let policy = dir.path().join("policy.json");
    // A temporary path, an environment and a name hold no byte JSON escapes.
    std::fs::write(
        &policy,
        format!(
            r#"{{"ledger":"{}","chain_ids":[],"destinations":[],"max_fee_per_gas":0,"max_value":0,
"budget_per_key":0,"release_manifest":{{"environments":["{}"],"names":["{}"],"budget_per_key":10}}}}"#,
            dir.path().join("nonces").display(),
            golden.environment,
            golden.name
        ),
    )
    .unwrap();
    let admin = uid.to_string();
    let (seal, seal_flags) = seal_service(dir.path(), uid);
    let mut daemon = Daemon::start_in(
        dir,
        uid,
        &[
            "--store".as_ref(),
            store.as_os_str(),
            seal_flags[0].as_ref(),
            seal_flags[1].as_ref(),
            seal_flags[2].as_ref(),
            seal_flags[3].as_ref(),
            seal_flags[4].as_ref(),
            seal_flags[5].as_ref(),
            "--create-store".as_ref(),
            "--admin".as_ref(),
            admin.as_ref(),
            "--typed-sign".as_ref(),
            policy.as_os_str(),
        ],
    );
    daemon.seal = Some(seal);
    daemon.client().vault_init().unwrap();
    // Melt has no call that makes a key: an operator does, with `ccsd-ctl`.
    let mut operator = UnixStream::connect(&daemon.socket).unwrap();
    operator.set_read_timeout(Some(TIMEOUT)).unwrap();
    write_frame(
        &mut operator,
        &Frame {
            request_id: [1; 16],
            message: Message::SigningKeyCreate {
                name: "web".into(),
                owner_uid: uid,
                tier: 1,
            },
        },
    )
    .unwrap();
    let Message::KeyInfo { key_id, public_key } = read_frame(&mut operator).unwrap().message else {
        panic!("no code-signing key");
    };

    let mut client = daemon.client();
    let key = client.signing_key_public("web").unwrap();
    assert_eq!((key.key_id, key.public_key), (key_id, public_key));
    let signature = client
        .sign_release_manifest(&key.key_id, version, MANIFEST)
        .unwrap();
    assert!(verify_release_manifest(
        &key.public_key,
        MANIFEST,
        &signature
    ));
    // The same check by hand, so the helper is not checked only against itself.
    let signed = [TYPED_SIGN_DOMAIN, &[2], MANIFEST].concat();
    VerifyingKey::from_sec1_bytes(&key.public_key)
        .unwrap()
        .verify(&signed, &Signature::from_slice(&signature).unwrap())
        .unwrap();
    let mut other = MANIFEST.to_vec();
    other[20] ^= 1;
    assert!(!verify_release_manifest(
        &key.public_key,
        &other,
        &signature
    ));
    let mut flipped = signature;
    flipped[0] ^= 1;
    assert!(!verify_release_manifest(
        &key.public_key,
        MANIFEST,
        &flipped
    ));

    match client.sign_release_manifest(&key.key_id, version, MANIFEST) {
        Err(CcsdError::RuntimeRefused { code: 119, reason }) => assert_eq!(reason, "NonceReused"),
        got => panic!("expected the replay refusal, got {got:?}"),
    }
    match daemon.client().signing_key_public("absent") {
        Err(CcsdError::RuntimeRefused { code: 126, reason }) => {
            assert_eq!(reason, "SigningKey(NoSuchKey)")
        }
        got => panic!("expected no such key, got {got:?}"),
    }
}

/// The frame `call` sends, read raw from a socket that answers nothing. The request ID is random, so it is
/// returned as zeros.
fn sent_by(call: impl FnOnce(&mut CcsdClient) + Send + 'static) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let listener = UnixListener::bind(&socket).unwrap();
    let client = std::thread::spawn({
        let socket = socket.clone();
        move || call(&mut CcsdClient::connect(&socket, TIMEOUT).unwrap())
    });
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut prefix = [0u8; 4];
    stream.read_exact(&mut prefix).unwrap();
    let mut payload = vec![0u8; u32::from_be_bytes(prefix) as usize];
    stream.read_exact(&mut payload).unwrap();
    drop(stream);
    client.join().unwrap();
    // array(4), version, message type (two bytes), bytes(16): the request ID follows.
    assert_eq!(payload[4], 0x50);
    payload[5..21].fill(0);
    [prefix.to_vec(), payload].concat()
}

#[test]
fn golden_release_manifest_requests_pin_their_bytes() {
    let sent = sent_by(|c| {
        assert!(c.sign_release_manifest(&[9; KEY_ID_LEN], 7, b"{}").is_err());
    });
    // length, array(4), 1, uint 121, bytes(16) request ID, array(5) [bytes(16) key ID, 2, 7,
    // bytes(32) SHA-256 of "{}", bytes(2) "{}"]
    let mut payload = vec![0x84, 0x01, 0x18, 0x79, 0x50];
    payload.extend([0u8; 16]);
    payload.extend([0x85, 0x50]);
    payload.extend([9u8; 16]);
    payload.extend([0x02, 0x07, 0x58, 0x20]);
    payload.extend([
        0x44, 0x13, 0x6f, 0xa3, 0x55, 0xb3, 0x67, 0x8a, 0x11, 0x46, 0xad, 0x16, 0xf7, 0xe8, 0x64,
        0x9e, 0x94, 0xfb, 0x4f, 0xc2, 0x1f, 0xe7, 0x7e, 0x83, 0x10, 0xc0, 0x60, 0xf6, 0x1c, 0xaa,
        0xff, 0x8a,
    ]);
    payload.extend([0x42, b'{', b'}']);
    let prefix = (payload.len() as u32).to_be_bytes().to_vec();
    assert_eq!(sent, [prefix, payload].concat());

    let sent = sent_by(|c| assert!(c.signing_key_public("web").is_err()));
    // array(4), 1, uint 216, bytes(16) request ID, array(1) [text(3) "web"]
    let mut payload = vec![0x84, 0x01, 0x18, 0xd8, 0x50];
    payload.extend([0u8; 16]);
    payload.extend([0x81, 0x63, b'w', b'e', b'b']);
    let prefix = (payload.len() as u32).to_be_bytes().to_vec();
    assert_eq!(sent, [prefix, payload].concat());
}
