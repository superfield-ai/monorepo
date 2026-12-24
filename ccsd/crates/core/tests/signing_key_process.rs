//! Durable code-signing keys against the real binaries (ADR 0040): the shipped
//! `ccsd` and `ccsd-ctl`, a store on disk, a `--typed-sign` file and SIGKILL.
//!
//! - `an_administrator_creates_a_key_and_a_non_administrator_is_refused`
//! - `a_key_survives_a_kill_and_a_clean_stop_and_a_signed_version_stays_spent`
//! - `an_imported_key_signs_and_other_encodings_are_refused_by_name`
//! - `no_file_log_argument_or_environment_holds_a_private_key`
//! - `a_tier_2_key_is_refused_naming_the_missing_ceremony`
//! - `delete_erases_the_key_for_good`
//! - `a_start_with_an_unopenable_key_names_it`

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use base64::Engine as _;
use ccsd_protocol::{read_frame, write_frame, Frame, KeyId, Message, TYPED_SIGN_DOMAIN};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePublicKey, EncodePrivateKey};
use sha2::{Digest, Sha256};

/// A UID that is not this test's UID, and never a real login.
const OTHER: u32 = 4242;
const NAME: &str = "web-dev";
const GOLDEN: &str = include_str!("data/release_manifest_v1.json");

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The golden manifest at another version.
fn manifest(version: u64) -> Vec<u8> {
    let at = GOLDEN.find("\"version\":").unwrap() + "\"version\":".len();
    let end = at + GOLDEN[at..].find(',').unwrap();
    format!("{}{version}{}", &GOLDEN[..at], &GOLDEN[end..]).into_bytes()
}

/// A store directory, the policy file, the ledger and the daemon log.
struct Site {
    dir: tempfile::TempDir,
    admin: u32,
    /// Starts `ccsd` with every signing key entry failing to open (feature
    /// `test-unopenable-signing-key`).
    unopenable: std::cell::Cell<bool>,
}

impl Site {
    fn new(admin: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let site = Site {
            dir,
            admin,
            unopenable: std::cell::Cell::new(false),
        };
        std::fs::create_dir(site.store()).unwrap();
        std::fs::set_permissions(site.store(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let golden: serde_json::Value = serde_json::from_str(GOLDEN).unwrap();
        let policy = serde_json::json!({
            "ledger": site.dir.path().join("nonces"),
            "chain_ids": [],
            "destinations": [],
            "max_fee_per_gas": 0,
            "max_value": 0,
            "budget_per_key": 0,
            "release_manifest": {
                "environments": [golden["environment"]],
                "names": [golden["name"]],
                "budget_per_key": 100
            }
        });
        std::fs::write(site.path("policy.json"), policy.to_string()).unwrap();
        site
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn store(&self) -> PathBuf {
        self.path("store")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("ccsd.log")).unwrap_or_default()
    }

    /// The `ccsd` command: a new store the first time, then the same store.
    fn command(&self, socket: &Path) -> Command {
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        if self.unopenable.get() {
            c.env("CCSD_TEST_UNOPENABLE_SIGNING_KEY", "1");
        }
        c.arg("--socket")
            .arg(socket)
            .args(["--allow-uid", &me().to_string()])
            .args(["--admin", &self.admin.to_string()])
            .args(["--allow-uid", &self.admin.to_string()])
            .args(["--responder", &me().to_string()])
            .args(["--test-software-seal", "--store"])
            .arg(self.store())
            .arg("--typed-sign")
            .arg(self.path("policy.json"));
        match self.log().split("with store id ").nth(1) {
            Some(rest) => c.args(["--store-id", &rest[..32]]),
            None => c.arg("--create-store"),
        };
        c
    }

    /// Starts `ccsd`: a new store the first time, then the same store.
    fn start(&self) -> Daemon {
        let socket = self.path("s");
        let _ = std::fs::remove_file(&socket);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("ccsd.log"))
            .unwrap();
        let mut c = self.command(&socket);
        let mut child = c
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let started = Instant::now();
        while UnixStream::connect(&socket).is_err() {
            if let Some(s) = child.try_wait().unwrap() {
                panic!("ccsd exited before listening: {s}\n{}", self.log());
            }
            assert!(started.elapsed() < LISTEN_WAIT, "no bind\n{}", self.log());
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon { child, socket }
    }
}

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [5; 16],
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    fn ctl_command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak());
        c.arg("--socket")
            .arg(&self.socket)
            .arg("signing-key")
            .args(args);
        c
    }

    fn ctl(&self, args: &[&str], stdin: &[u8]) -> Output {
        let mut child = self
            .ctl_command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The command may exit before it reads: a broken pipe is fine.
        let _ = child.stdin.take().unwrap().write_all(stdin);
        child.wait_with_output().unwrap()
    }

    fn create(&self, name: &str) -> (KeyId, [u8; 65]) {
        let uid = me().to_string();
        key_lines(&self.ctl(&["create", "--name", name, "--owner-uid", &uid], b""))
    }

    fn import(&self, name: &str, der: &[u8]) -> Output {
        let uid = me().to_string();
        self.ctl(&["import", "--name", name, "--owner-uid", &uid], der)
    }

    /// `signing-key public`, with the PEM file it wrote.
    fn public(&self, name: &str, out: &Path) -> ((KeyId, [u8; 65]), VerifyingKey) {
        let o = self.ctl(
            &["public", "--name", name, "--out", out.to_str().unwrap()],
            b"",
        );
        let info = key_lines(&o);
        let pem = std::fs::read_to_string(out).unwrap();
        assert!(pem.starts_with("-----BEGIN PUBLIC KEY-----\n"), "{pem}");
        let key = VerifyingKey::from_public_key_pem(&pem).unwrap();
        assert_eq!(key.to_sec1_point(false).as_bytes(), info.1);
        (info, key)
    }

    fn sign(&self, key_id: KeyId, version: u64) -> Message {
        let payload = manifest(version);
        self.call(Message::KeySignTyped {
            key_id,
            format: 2,
            nonce: version,
            approved_digest: Sha256::digest(&payload).into(),
            payload,
        })
    }

    /// SIGKILL: no clean shutdown runs.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    fn stop(self) {
        assert!(self.terminate().success());
    }

    /// SIGTERM to a daemon that waits for a reconcile: the clean stop is
    /// refused and the exit says so (ADR 0010).
    fn stop_unreconciled(self) {
        let status = self.terminate();
        assert_eq!(status.code(), Some(1), "ccsd ended with {status}");
    }

    fn terminate(mut self) -> std::process::ExitStatus {
        // SAFETY: the child is ours and not yet reaped.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        self.child.wait().unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn key_lines(o: &Output) -> (KeyId, [u8; 65]) {
    assert!(o.status.success(), "{}", text(o));
    let out = String::from_utf8_lossy(&o.stdout);
    let field = |name: &str| {
        let line = out.lines().find_map(|l| l.strip_prefix(name));
        unhex(line.unwrap_or_else(|| panic!("no {name}in {out}")))
    };
    (
        field("key_id ").try_into().unwrap(),
        field("public_key ").try_into().unwrap(),
    )
}

fn refused(o: &Output, reason: &str) {
    assert!(!o.status.success(), "{}", text(o));
    assert!(text(o).contains(reason), "{reason}: {}", text(o));
}

fn verifies(key: &VerifyingKey, version: u64, reply: &Message) -> bool {
    let Message::Signature(sig) = reply else {
        panic!("expected a signature, got {reply:?}");
    };
    let signed = [TYPED_SIGN_DOMAIN, &[2], &manifest(version)].concat();
    key.verify(&signed, &Signature::from_slice(sig).unwrap())
        .is_ok()
}

fn code(reply: &Message) -> u16 {
    match reply {
        Message::RuntimeRefused { code, .. } => *code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A fresh P-256 key: the private scalar and its PKCS#8 DER.
fn p256_pkcs8() -> ([u8; 32], Vec<u8>, VerifyingKey) {
    let mut scalar = [0u8; 32];
    getrandom::fill(&mut scalar).unwrap();
    let key = SigningKey::from_slice(&scalar).unwrap();
    let der = key.to_pkcs8_der().unwrap().as_bytes().to_vec();
    (scalar, der, *key.verifying_key())
}

/// One DER element with a short-form length.
fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    assert!(body.len() < 128);
    [&[tag, body.len() as u8][..], body].concat()
}

fn pkcs8(algorithm: &[&[u8]], private: &[u8]) -> Vec<u8> {
    let oids: Vec<u8> = algorithm.iter().flat_map(|o| der(0x06, o)).collect();
    let body = [der(0x02, &[0]), der(0x30, &oids), der(0x04, private)].concat();
    der(0x30, &body)
}

fn secp256k1_pkcs8() -> Vec<u8> {
    let ec = der(0x30, &[der(0x02, &[1]), der(0x04, &[7; 32])].concat());
    // 1.2.840.10045.2.1 and 1.3.132.0.10
    pkcs8(
        &[
            &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01],
            &[0x2b, 0x81, 0x04, 0x00, 0x0a],
        ],
        &ec,
    )
}

fn ed25519_pkcs8() -> Vec<u8> {
    // 1.3.101.112
    pkcs8(&[&[0x2b, 0x65, 0x70]], &der(0x04, &[7; 32]))
}

#[test]
fn an_administrator_creates_a_key_and_a_non_administrator_is_refused() {
    let site = Site::new(me());
    let d = site.start();
    let (id, public) = d.create(NAME);
    assert_eq!(public[0], 4);
    let ((found, found_public), _) = d.public(NAME, &site.path("k.pem"));
    assert_eq!((found, found_public), (id, public));
    // The public key file is never overwritten.
    let out = site.path("k.pem");
    let again = ["public", "--name", NAME, "--out", out.to_str().unwrap()];
    refused(&d.ctl(&again, b""), "exists");
    let uid = me().to_string();
    refused(
        &d.ctl(&["create", "--name", NAME, "--owner-uid", &uid], b""),
        "SigningKey(NameTaken)",
    );
    refused(
        &d.ctl(&["create", "--name", "Web_Dev", "--owner-uid", &uid], b""),
        "SigningKey(BadName)",
    );
    // The same refusal on the wire has its own code.
    assert_eq!(
        code(&d.call(Message::SigningKeyCreate {
            name: NAME.into(),
            owner_uid: me(),
            tier: 1,
        })),
        126
    );
    d.stop();

    // This UID is not an administrator of the second daemon.
    let other = Site::new(OTHER);
    let d = other.start();
    let uid = me().to_string();
    refused(
        &d.ctl(&["create", "--name", NAME, "--owner-uid", &uid], b""),
        "Unauthorized",
    );
    refused(&d.import(NAME, &p256_pkcs8().1), "Unauthorized");
    refused(&d.ctl(&["delete", "--name", NAME], b""), "Unauthorized");
    let absent = other.path("none.pem");
    refused(
        &d.ctl(
            &["public", "--name", NAME, "--out", absent.to_str().unwrap()],
            b"",
        ),
        "Unauthorized",
    );
    assert!(!absent.exists());
    assert!(!other.store().join("vault.db").exists());
    assert_eq!(
        d.call(Message::SigningKeyCreate {
            name: NAME.into(),
            owner_uid: me(),
            tier: 1,
        }),
        Message::RuntimeRefused {
            code: 1,
            reason: "Unauthorized".into()
        }
    );
}

#[test]
fn a_key_survives_a_kill_and_a_clean_stop_and_a_signed_version_stays_spent() {
    let site = Site::new(me());
    let d = site.start();
    let (id, public) = d.create(NAME);
    let (_, saved) = d.public(NAME, &site.path("before.pem"));
    assert!(verifies(&saved, 1, &d.sign(id, 1)));
    d.kill();

    let d = site.start();
    let ((after_id, after_public), _) = d.public(NAME, &site.path("after.pem"));
    assert_eq!((after_id, after_public), (id, public));
    // An unclean shutdown signs nothing until a responder reconciles
    // (ADR 0010). The refusal spends no version.
    assert_eq!(code(&d.sign(id, 2)), 2);
    assert_eq!(d.call(Message::ConfirmReconcile), Message::ControlOk);
    assert!(verifies(&saved, 2, &d.sign(id, 2)));
    assert_eq!(code(&d.sign(id, 1)), 119);
    d.stop();

    let d = site.start();
    assert!(verifies(&saved, 3, &d.sign(id, 3)));
    assert_eq!(code(&d.sign(id, 2)), 119);
    d.stop();
    ccsd_core::runtime::verify_audit_trail(&site.store().join("journal.log")).unwrap();
}

#[test]
fn an_imported_key_signs_and_other_encodings_are_refused_by_name() {
    let site = Site::new(me());
    let d = site.start();
    let (_, good, expected) = p256_pkcs8();
    let truncated = good[..good.len() - 1].to_vec();
    let trailing = [good.clone(), vec![0]].concat();
    for (bytes, reason) in [
        (secp256k1_pkcs8(), "SigningKey(Secp256k1KeyRefused)"),
        (ed25519_pkcs8(), "SigningKey(Ed25519KeyRefused)"),
        (truncated, "SigningKey(MalformedPkcs8Der)"),
        (trailing, "SigningKey(MalformedPkcs8Der)"),
        (vec![0x30, 0x03, 1, 2, 3], "SigningKey(MalformedPkcs8Der)"),
        (
            b"-----BEGIN PRIVATE KEY-----\n".to_vec(),
            "SigningKey(MalformedPkcs8Der)",
        ),
    ] {
        refused(&d.import(NAME, &bytes), reason);
    }
    refused(&d.import(NAME, b""), "no key on standard input");

    let (id, public) = key_lines(&d.import(NAME, &good));
    assert_eq!(expected.to_sec1_point(false).as_bytes(), public);
    assert!(verifies(&expected, 1, &d.sign(id, 1)));
    refused(&d.import("copy", &good), "SigningKey(KeyAlreadyHeld)");
    d.stop();

    let d = site.start();
    assert!(verifies(&expected, 2, &d.sign(id, 2)));
    d.stop();
}

#[test]
fn a_tier_2_key_is_refused_naming_the_missing_ceremony() {
    let site = Site::new(me());
    let d = site.start();
    let uid = me().to_string();
    let flags = ["--name", NAME, "--owner-uid", &uid, "--tier", "2"];
    for verb in ["create", "import"] {
        let args: Vec<&str> = [verb].into_iter().chain(flags).collect();
        let o = d.ctl(&args, &p256_pkcs8().1);
        refused(&o, "SigningKey(Tier2SigningCeremonyMissing)");
        assert!(text(&o).contains("Tier 2 signing ceremony"), "{}", text(&o));
    }
    // Nothing was made, not even a vault.
    assert!(!site.store().join("vault.db").exists());
    d.stop();
}

#[test]
fn a_start_with_an_unopenable_key_names_it() {
    let site = Site::new(me());
    let d = site.start();
    d.create(NAME);
    d.stop();

    site.unopenable.set(true);
    let socket = site.path("s2");
    let out = site.command(&socket).stdin(Stdio::null()).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("/ccsd/signing-keys/web-dev"), "{err}");
    assert!(!socket.exists(), "nothing was served");

    // Defeat run: the same store starts when its key opens.
    site.unopenable.set(false);
    let d = site.start();
    d.public(NAME, &site.path("again.pem"));
    // The start that was refused left the store unclean.
    d.stop_unreconciled();
}

#[test]
fn delete_erases_the_key_for_good() {
    let site = Site::new(me());
    let d = site.start();
    let (id, _) = d.create(NAME);
    let o = d.ctl(&["delete", "--name", NAME], b"");
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(code(&d.sign(id, 1)), 122);
    let gone = site.path("gone.pem");
    let public = ["public", "--name", NAME, "--out", gone.to_str().unwrap()];
    refused(&d.ctl(&public, b""), "SigningKey(NoSuchKey)");
    refused(
        &d.ctl(&["delete", "--name", NAME], b""),
        "SigningKey(NoSuchKey)",
    );
    d.stop();
    let d = site.start();
    assert_eq!(code(&d.sign(id, 1)), 122);
    d.stop();
}

/// The forms private bytes could take in a file, a log or a process image.
fn forms(secrets: &[&[u8]]) -> Vec<Vec<u8>> {
    let b64 = base64::engine::general_purpose::STANDARD_NO_PAD;
    secrets
        .iter()
        .flat_map(|s| {
            [
                s.to_vec(),
                hex(s).into_bytes(),
                hex(s).to_uppercase().into_bytes(),
                b64.encode(s).into_bytes(),
                // The `Debug` form of a byte slice.
                format!("{s:?}")
                    .trim_matches(['[', ']'])
                    .as_bytes()
                    .to_vec(),
            ]
        })
        .collect()
}

fn holds(hay: &[u8], needles: &[Vec<u8>]) -> bool {
    needles.iter().any(|n| hay.windows(n.len()).any(|w| w == n))
}

/// Whether any 32 bytes of `hay`, raw or written as 64 hex digits, are the
/// private scalar of `public`. It finds a key the test never saw.
fn holds_scalar_of(hay: &[u8], public: &[u8; 65]) -> bool {
    let is_it = |c: &[u8]| {
        SigningKey::from_slice(c)
            .is_ok_and(|k| k.verifying_key().to_sec1_point(false).as_bytes() == public)
    };
    let raw = hay.windows(32).any(|w| {
        // A scalar from the OS has few repeated bytes: skip the padding runs.
        let mut distinct = [false; 256];
        w.iter().for_each(|&b| distinct[b as usize] = true);
        distinct.iter().filter(|&&d| d).count() >= 20 && is_it(w)
    });
    raw || hay.windows(64).any(|w| {
        w.iter().all(u8::is_ascii_hexdigit) && is_it(&unhex(std::str::from_utf8(w).unwrap()))
    })
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            files_under(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

/// The argv and environ of the running process `pid`. Right after a spawn the
/// kernel may not show them yet, so it waits for both.
fn process_image(pid: u32) -> Vec<u8> {
    let read = |f: &str| std::fs::read(format!("/proc/{pid}/{f}")).unwrap();
    let started = Instant::now();
    loop {
        let (argv, env) = (read("cmdline"), read("environ"));
        let ours = argv.windows(4).any(|w| w == b"ccsd");
        if ours && !env.is_empty() {
            return [argv, env].concat();
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no process image for {pid}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn no_file_log_argument_or_environment_holds_a_private_key() {
    let site = Site::new(me());
    let d = site.start();
    let (_, created) = d.create("made");
    let (scalar, pkcs8, _) = p256_pkcs8();
    let secret = forms(&[&scalar, &pkcs8]);

    // The import command's own process image, while it holds half the key and
    // before and after.
    let mut images = Vec::new();
    let uid = me().to_string();
    let mut child = d
        .ctl_command(&["import", "--name", "brought", "--owner-uid", &uid])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    images.push(process_image(child.id()));
    stdin.write_all(&pkcs8[..pkcs8.len() / 2]).unwrap();
    images.push(process_image(child.id()));
    stdin.write_all(&pkcs8[pkcs8.len() / 2..]).unwrap();
    images.push(process_image(child.id()));
    drop(stdin);
    let imported = child.wait_with_output().unwrap();
    let (id, brought) = key_lines(&imported);
    assert!(matches!(d.sign(id, 1), Message::Signature(_)));
    images.push(process_image(d.child.id()));
    // A refused import must not echo what it read either.
    let again = d.import("again", &pkcs8);
    refused(&again, "SigningKey(KeyAlreadyHeld)");
    for i in &images {
        assert!(!holds(i, &secret), "a process image holds the key");
        assert!(!holds_scalar_of(i, &created));
    }
    for o in [&imported, &again] {
        assert!(!holds(text(o).as_bytes(), &secret), "{}", text(o));
    }
    d.kill();
    let d = site.start();
    images.push(process_image(d.child.id()));
    assert!(!holds(images.last().unwrap(), &secret));
    // The restarted daemon answers with the key it loaded.
    d.public("made", &site.path("restarted.pem"));
    // The kill left the store unclean.
    d.stop_unreconciled();

    let log = site.log();
    assert!(log.contains("refused request"), "{log}");
    assert!(!holds(log.as_bytes(), &secret), "{log}");
    assert!(!holds_scalar_of(log.as_bytes(), &created));

    let mut files = Vec::new();
    files_under(site.dir.path(), &mut files);
    let vault = site.store().join("vault.db");
    assert!(files.contains(&vault));
    assert!(files.contains(&site.store().join("journal.log")));
    for f in &files {
        let bytes = std::fs::read(f).unwrap();
        // The vault holds the keys sealed, so it has no plaintext either.
        assert!(!holds(&bytes, &secret), "{}", f.display());
        assert!(!holds_scalar_of(&bytes, &created), "{}", f.display());
        assert!(!holds_scalar_of(&bytes, &brought), "{}", f.display());
    }

    // The scans are not blind.
    let planted = [b"x".to_vec(), hex(&scalar).into_bytes()].concat();
    assert!(holds(&planted, &secret));
    assert!(holds_scalar_of(&planted, &brought));
    assert!(holds_scalar_of(
        &[&[0u8; 7][..], &scalar].concat(),
        &brought
    ));
}
