//! `melt web-bundle sign` against a real CCSD: the shipped `ccsd` and `ccsd-ctl`, a store on disk and a
//! `--typed-sign` file with a `release_manifest` policy (`melt/docs/design/web-bundle.md`, "Sign through CCSD").
//!
//! The test process is CCSD's administrator, the key's owner and `melt`'s caller: one UID. A key owned by another
//! UID stands for a name the caller does not own. The binaries are built by cargo, and the test fails when that
//! fails: it never skips. No assertion prints the bytes of the imported private key.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine as _;
use ccsd_core::audit::AuditRecord;
use melt_cred::ccsd::verify_release_manifest;
use p256::ecdsa::{SigningKey, VerifyingKey};
use p256::pkcs8::{DecodePublicKey as _, EncodePrivateKey as _};
use sha2::{Digest as _, Sha256};

const TIMEOUT: Duration = Duration::from_secs(30);
/// A UID that is not this test's UID, and never a real login.
const OTHER: u32 = 4242;
const KEY: &str = "web";
/// CCSD's audit action `ReleaseManifestSign` (ccsd ADR 0040).
const RELEASE_MANIFEST_SIGN: u8 = 114;

/// The uid the daemon sees for this process.
fn me() -> u32 {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata("/proc/self").unwrap().uid()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Builds `ccsd`, `ccsd-ctl` and `ccsd-seal-service` once per test binary and returns their paths.
fn binaries() -> &'static (PathBuf, PathBuf, PathBuf) {
    static BINS: OnceLock<(PathBuf, PathBuf, PathBuf)> = OnceLock::new();
    BINS.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args(["build", "-q", "-p", "ccsd-core", "--bin", "ccsd"])
            .args(["--bin", "ccsd-ctl", "--bin", "ccsd-seal-service"])
            .arg("--message-format=json")
            .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for ccsd, ccsd-ctl and ccsd-seal-service");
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
        (find("ccsd"), find("ccsd-ctl"), find("ccsd-seal-service"))
    })
}

/// A test directory holding a dist and CCSD's store, policy and ledger, with a running `ccsd`.
struct Site {
    dir: tempfile::TempDir,
    child: Child,
    /// The seal service that holds CCSD's KEK (feature `ccsd-software-seal-retired`).
    seal: Child,
}

impl Drop for Site {
    fn drop(&mut self) {
        for child in [&mut self.child, &mut self.seal] {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Starts `ccsd-seal-service` with its KEK in `dir/seal` and its socket at `dir/seal.sock`, and returns it with the
/// flags that make `ccsd` keep no KEK and ask it: no software seal is left (ccsd ADR 0022).
fn seal_service(dir: &Path) -> (Child, Vec<String>) {
    let socket = dir.join("seal.sock");
    let mut child = Command::new(&binaries().2)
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
        me().to_string(),
        "--seal-service-key".into(),
        key,
    ];
    (child, flags)
}

impl Site {
    /// Starts `ccsd` with `admin` as its administrator. The policy allows environment `dev` and name `web`.
    fn start(admin: u32) -> Site {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for name in ["ccsd", "ccsd/store", "dist", "home", "tmp"] {
            std::fs::create_dir(at(name)).unwrap();
        }
        std::fs::set_permissions(at("ccsd/store"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(at("dist/index.html"), b"<!doctype html>\n").unwrap();
        std::fs::write(at("dist/app.js"), b"console.log(\"web\");\n").unwrap();
        // A temporary path holds no byte JSON escapes.
        std::fs::write(
            at("ccsd/policy.json"),
            format!(
                r#"{{"ledger":"{}","chain_ids":[],"destinations":[],"max_fee_per_gas":0,"max_value":0,
"budget_per_key":0,"release_manifest":{{"environments":["dev"],"names":["web"],"budget_per_key":100}}}}"#,
                at("ccsd/nonces").display()
            ),
        )
        .unwrap();
        let socket = at("s");
        let (uid, admin) = (me().to_string(), admin.to_string());
        let (seal, seal_flags) = seal_service(&at("ccsd"));
        let child = Command::new(&binaries().0)
            .arg("--socket")
            .arg(&socket)
            .args([
                "--allow-uid",
                &uid,
                "--allow-uid",
                &admin,
                "--admin",
                &admin,
            ])
            .arg("--store")
            .arg(at("ccsd/store"))
            .args(&seal_flags)
            .arg("--create-store")
            .arg("--typed-sign")
            .arg(at("ccsd/policy.json"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut site = Site { dir, child, seal };
        let started = Instant::now();
        while UnixStream::connect(&socket).is_err() {
            if let Some(status) = site.child.try_wait().unwrap() {
                panic!("ccsd exited before listening: {status}");
            }
            assert!(started.elapsed() < TIMEOUT, "ccsd did not bind");
            std::thread::sleep(Duration::from_millis(10));
        }
        site
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn socket(&self) -> PathBuf {
        self.path("s")
    }

    fn ctl(&self, args: &[&str], stdin: &[u8]) {
        let mut child = Command::new(&binaries().1)
            .arg("--socket")
            .arg(self.socket())
            .arg("signing-key")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "ccsd-ctl signing-key {}: {}",
            args[0],
            text(&out.stderr)
        );
    }

    fn create_key(&self, name: &str, owner_uid: u32) {
        let owner = owner_uid.to_string();
        self.ctl(&["create", "--name", name, "--owner-uid", &owner], b"");
    }

    /// `ccsd-ctl signing-key public`: the PEM file it wrote.
    fn public_key_file(&self) -> PathBuf {
        let out = self.path("release.pem");
        self.ctl(&["public", "--name", KEY, "--out", path_str(&out)], b"");
        out
    }

    /// The arguments of a sign of the site's dist into `out`.
    fn sign_args(&self, socket: &Path, out: &str, flags: &[(&str, &str)]) -> Vec<String> {
        let dist = self.path("dist");
        let out = self.path(out);
        let mut all = vec![
            ("--dist", path_str(&dist)),
            ("--out", path_str(&out)),
            ("--env", "dev"),
            ("--name", "web"),
            ("--version", "7"),
            ("--build-id", "2026.11.25-1"),
            ("--git-sha", "99b001a30f22c30cd43b1746b58088cadc7f73cb"),
            ("--ccsd-socket", path_str(socket)),
            ("--key", KEY),
        ];
        for &(flag, value) in flags {
            all.iter_mut().find(|(f, _)| *f == flag).unwrap().1 = value;
        }
        ["web-bundle", "sign"]
            .into_iter()
            .chain(all.into_iter().flat_map(|(f, v)| [f, v]))
            .map(String::from)
            .collect()
    }

    /// `melt` with a home, a temporary and a working directory inside the test directory.
    fn melt_command(&self, args: &[String]) -> Command {
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
        c.args(args)
            .env("HOME", self.path("home"))
            .env("TMPDIR", self.path("tmp"))
            .current_dir(self.path("tmp"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    fn sign(&self, out: &str, flags: &[(&str, &str)]) -> Output {
        let args = self.sign_args(&self.socket(), out, flags);
        self.melt_command(&args).output().unwrap()
    }

    /// Every release manifest signing record of CCSD's journal, as `(outcome, detail)`.
    fn release_records(&self) -> Vec<(u16, [u8; 32])> {
        let mut records = Vec::new();
        ccsd_core::journal::replay_readonly(&self.path("ccsd/store/journal.log"), |_, signed| {
            if let Some(signed) = signed {
                let r = AuditRecord::decode(&signed.bytes).unwrap();
                if r.action == RELEASE_MANIFEST_SIGN {
                    records.push((r.outcome, r.detail));
                }
            }
            Ok(())
        })
        .unwrap();
        records
    }
}

#[track_caller]
fn assert_signed(out: &Output) {
    assert_eq!(text(&out.stderr), "");
    assert_eq!(out.status.code(), Some(0));
}

/// Exit 1 with exactly `line`, and no file at `out`.
#[track_caller]
fn assert_refused(out: &Output, line: &str, bundle: &Path) {
    assert_eq!(text(&out.stderr), format!("{line}\n"));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(out.status.code(), Some(1), "{line}");
    assert!(!bundle.exists(), "{line}: --out was written");
}

#[test]
fn a_bundle_signed_through_ccsd_verifies_and_is_in_the_audit_log() {
    let site = Site::start(me());
    site.create_key(KEY, me());
    let pem = site.public_key_file();
    assert!(site.release_records().is_empty());

    let out = site.sign("bundle", &[]);
    assert_signed(&out);

    let bundle = site.path("bundle");
    let manifest = std::fs::read(bundle.join("manifest.json")).unwrap();
    let digest: [u8; 32] = Sha256::digest(&manifest).into();
    let public =
        VerifyingKey::from_public_key_pem(&std::fs::read_to_string(&pem).unwrap()).unwrap();
    let public: [u8; 65] = public.to_sec1_point(false).as_bytes().try_into().unwrap();
    let fingerprint = hex(&Sha256::digest(public)[..8]);
    assert_eq!(
        text(&out.stdout),
        format!(
            "manifest: {}\nkey: {fingerprint}\nversion: 7\nmanifest sha256: {}\n",
            bundle.join("manifest.json").display(),
            hex(&digest)
        )
    );

    let verified = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["web-bundle", "verify", "--bundle", path_str(&bundle)])
        .args(["--trusted-key", path_str(&pem)])
        .args(["--env", "dev", "--name", "web"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(text(&verified.stderr), "");
    assert_eq!(
        text(&verified.stdout),
        format!("version: 7\nbuild id: 2026.11.25-1\nkey: {fingerprint}\n")
    );
    assert_eq!(verified.status.code(), Some(0));

    let line = std::fs::read_to_string(bundle.join("manifest.sig")).unwrap();
    let encoded = line.trim_end().rsplit(' ').next().unwrap();
    let signature: [u8; 64] = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap()
        .try_into()
        .unwrap();
    assert!(verify_release_manifest(&public, &manifest, &signature));

    // One record, an accepted signature (outcome 0), bound to the printed digest.
    assert_eq!(site.release_records(), [(0, digest)]);
}

#[test]
fn the_manifest_format_and_signing_domain_agree_with_ccsd() {
    let melt: &[u8] = include_bytes!("../../melt-web-bundle/tests/data/release_manifest_v1.json");
    let ccsd: &[u8] =
        include_bytes!("../../../../ccsd/crates/core/tests/data/release_manifest_v1.json");
    assert!(!melt.is_empty());
    assert_eq!(melt, ccsd, "the golden release manifests differ");
    assert_eq!(
        melt_web_bundle::FORMAT_MELT_RELEASE_MANIFEST,
        ccsd_core::typed_sign::FORMAT_MELT_RELEASE_MANIFEST
    );
    assert_eq!(
        melt_web_bundle::TYPED_SIGN_DOMAIN,
        melt_cred::ccsd::TYPED_SIGN_DOMAIN
    );
    // And the bytes melt-web-bundle verifies over start with that domain.
    assert_eq!(
        melt_web_bundle::signed_bytes(melt),
        [
            melt_cred::ccsd::TYPED_SIGN_DOMAIN,
            &[ccsd_core::typed_sign::FORMAT_MELT_RELEASE_MANIFEST],
            ccsd
        ]
        .concat()
    );
}

#[test]
fn a_second_sign_of_one_version_is_refused_and_writes_nothing() {
    let site = Site::start(me());
    site.create_key(KEY, me());
    assert_signed(&site.sign("first", &[]));
    assert_refused(
        &site.sign("second", &[]),
        "ccsd refused: version already signed",
        &site.path("second"),
    );
    // An `--out` that exists and is empty stays empty.
    std::fs::create_dir(site.path("empty")).unwrap();
    let out = site.sign("empty", &[]);
    assert_eq!(text(&out.stderr), "ccsd refused: version already signed\n");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(std::fs::read_dir(site.path("empty")).unwrap().count(), 0);
    // The next version signs, so the refusal was about the version.
    assert_signed(&site.sign("third", &[("--version", "8")]));
}

#[test]
fn each_ccsd_failure_is_named_and_writes_nothing() {
    let site = Site::start(me());
    site.create_key(KEY, me());
    site.create_key("theirs", OTHER);
    let cases: [(&[(&str, &str)], &str); 4] = [
        (&[("--key", "theirs")], "ccsd refused: unauthorized"),
        (
            &[("--env", "prod")],
            "ccsd refused: environment not allowed",
        ),
        (&[("--name", "admin")], "ccsd refused: name not allowed"),
        (&[("--key", "absent")], "ccsd refused: unknown key"),
    ];
    for (flags, line) in cases {
        assert_refused(&site.sign("bundle", flags), line, &site.path("bundle"));
    }

    let nobody = site.path("nobody.sock");
    let args = site.sign_args(&nobody, "bundle", &[]);
    let out = site.melt_command(&args).output().unwrap();
    assert!(
        text(&out.stderr).starts_with("ccsd socket: "),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(text(&out.stdout), "");
    assert_eq!(out.status.code(), Some(1));
    assert!(!site.path("bundle").exists());

    // The same command with nothing changed signs, so each refusal had the cause it names.
    assert_signed(&site.sign("bundle", &[]));

    // A caller that is no administrator is refused before CCSD says whether the name exists.
    let other = Site::start(OTHER);
    assert_refused(
        &other.sign("bundle", &[]),
        "ccsd refused: unauthorized",
        &other.path("bundle"),
    );
}

/// What CCSD answers to `KeySignTyped` of the site's key with `format`, sent as a raw frame.
fn typed_sign_with_format(site: &Site, format: u8) -> ccsd_protocol::Message {
    let mut client = melt_cred::ccsd::CcsdClient::connect(&site.socket(), TIMEOUT).unwrap();
    let key = client.signing_key_public(KEY).unwrap();
    let mut stream = UnixStream::connect(site.socket()).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let manifest = b"{}";
    ccsd_protocol::write_frame(
        &mut stream,
        &ccsd_protocol::Frame {
            request_id: [3; 16],
            message: ccsd_protocol::Message::KeySignTyped {
                key_id: key.key_id,
                format,
                nonce: 9,
                approved_digest: Sha256::digest(manifest).into(),
                payload: manifest.to_vec(),
            },
        },
    )
    .unwrap();
    ccsd_protocol::read_frame(&mut stream).unwrap().message
}

/// The defeat run of the signing request: format 1 (a transaction payload) instead of format 2. CCSD parses the
/// payload as a transaction before it looks at the key class, so it refuses as `Malformed` (code 112), never as
/// `wrong key class` (`docs/decisions.md` 2026-11-25, `docs/design/web-bundle.md`, "Tests").
#[test]
fn a_format_1_request_is_refused_by_ccsd_as_malformed() {
    let site = Site::start(me());
    site.create_key(KEY, me());
    match typed_sign_with_format(&site, 1) {
        ccsd_protocol::Message::RuntimeRefused { code, reason } => {
            assert_eq!((code, reason.as_str()), (112, "Malformed"));
            assert_eq!(
                melt_cred::ccsd::CcsdError::RuntimeRefused { code, reason }.to_string(),
                "ccsd refused (code 112): Malformed"
            );
        }
        other => panic!("format 1 was not refused: {other:?}"),
    }
}

#[test]
fn a_wrong_command_line_exits_2_and_never_reaches_ccsd() {
    let site = Site::start(me());
    let listener = UnixListener::bind(site.path("watch.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let good = site.sign_args(&site.path("watch.sock"), "bundle", &[]);
    let run = |args: &[String]| {
        let out = site.melt_command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(text(&out.stdout), "", "{args:?}");
        assert!(!site.path("bundle").exists());
        text(&out.stderr)
    };

    // Every flag is required: `--ccsd-socket` and `--key` among them.
    let flags: Vec<String> = good[2..].iter().step_by(2).cloned().collect();
    assert_eq!(flags.len(), 9);
    for flag in &flags {
        let at = good.iter().position(|a| a == flag).unwrap();
        let mut args = good.clone();
        args.drain(at..at + 2);
        let err = run(&args);
        assert!(
            err.starts_with(&format!("error: {flag} is missing\n")),
            "{err}"
        );
    }
    // No flag takes a key file or key bytes, and the usage names none.
    for flag in [
        "--key-file",
        "--key-bytes",
        "--private-key",
        "--private-key-file",
        "--signing-key",
        "--key-pem",
        "--trusted-key",
    ] {
        let mut args = good.clone();
        args.extend([flag.to_string(), "x".to_string()]);
        let err = run(&args);
        assert!(
            err.starts_with(&format!("error: unknown argument {flag:?}\n")),
            "{err}"
        );
    }
    let usage = run(&good[..2]);
    let sign = usage
        .lines()
        .find(|l| l.contains("melt web-bundle sign "))
        .unwrap();
    let named: Vec<&str> = sign
        .split_whitespace()
        .filter(|w| w.starts_with("--"))
        .collect();
    assert_eq!(named, flags);
    let relative = site.sign_args(Path::new("watch.sock"), "bundle", &[]);
    assert!(run(&relative).starts_with("error: --ccsd-socket must be an absolute path\n"));
    let not_a_number = site.sign_args(&site.path("watch.sock"), "bundle", &[("--version", "x")]);
    assert!(run(&not_a_number).starts_with("error: --version is not a number"));

    assert_eq!(
        listener.accept().map(|_| ()).map_err(|e| e.kind()),
        Err(std::io::ErrorKind::WouldBlock),
        "melt contacted CCSD"
    );
}

/// The forms the private bytes of `secrets` could take.
fn forms(secrets: &[&[u8]]) -> Vec<Vec<u8>> {
    secrets
        .iter()
        .flat_map(|s| {
            [
                s.to_vec(),
                hex(s).into_bytes(),
                hex(s).to_uppercase().into_bytes(),
                // No padding, so it is also found in the padded form.
                STANDARD_NO_PAD.encode(s).into_bytes(),
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(s)
                    .into_bytes(),
                // The `Debug` form of a byte slice.
                format!("{s:?}")
                    .trim_matches(['[', ']'])
                    .as_bytes()
                    .to_vec(),
            ]
        })
        .collect()
}

/// Whether `hay` holds one of `needles`, also across the line breaks of a PEM body.
fn holds(hay: &[u8], needles: &[Vec<u8>]) -> bool {
    let joined: Vec<u8> = hay.iter().copied().filter(|&b| b != b'\n').collect();
    needles.iter().any(|n| {
        [hay, &joined]
            .iter()
            .any(|h| h.windows(n.len()).any(|w| w == n))
    })
}

/// Every regular file under `dir`, not entering the directory `skip`. The caller passes the CCSD key store alone.
fn files_under(dir: &Path, skip: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path != skip {
                files_under(&path, skip, out);
            }
        } else if path.is_file() {
            out.push(path);
        }
    }
}

/// What one `melt` run through the relay showed.
struct Relayed {
    out: Output,
    /// `/proc/<pid>/environ` of `melt`, read while it waited for CCSD.
    environ: Vec<u8>,
    /// Every byte between `melt` and CCSD, both ways.
    wire: Vec<u8>,
}

/// Copies `from` to `to` until it ends, and returns the bytes.
fn copy(mut from: UnixStream, mut to: UnixStream) -> Vec<u8> {
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n @ 1..) = from.read(&mut buf) {
        seen.extend_from_slice(&buf[..n]);
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Write);
    seen
}

/// Signs `version` through a relay that holds `melt`'s first request until its environment has been read.
fn sign_relayed(site: &Site, out: &str, version: &str, env: &[(&str, &str)]) -> Relayed {
    let relay = site.path(&format!("{out}.sock"));
    let listener = UnixListener::bind(&relay).unwrap();
    listener.set_nonblocking(true).unwrap();
    let args = site.sign_args(&relay, out, &[("--version", version)]);
    let mut command = site.melt_command(&args);
    command.envs(env.iter().copied());
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    let melt = loop {
        if let Ok((stream, _)) = listener.accept() {
            break stream;
        }
        assert!(child.try_wait().unwrap().is_none(), "melt exited early");
        assert!(started.elapsed() < TIMEOUT, "melt did not connect");
        std::thread::sleep(Duration::from_millis(5));
    };
    melt.set_nonblocking(false).unwrap();
    melt.set_read_timeout(Some(TIMEOUT)).unwrap();
    // `melt` now waits for an answer, so it is alive.
    let environ = std::fs::read(format!("/proc/{}/environ", child.id())).unwrap();
    let ccsd = UnixStream::connect(site.socket()).unwrap();
    ccsd.set_read_timeout(Some(TIMEOUT)).unwrap();
    let (done, answers) = mpsc::channel();
    let (from, to) = (ccsd.try_clone().unwrap(), melt.try_clone().unwrap());
    std::thread::spawn(move || done.send(copy(from, to)));
    let mut wire = copy(melt, ccsd);
    wire.extend(answers.recv_timeout(TIMEOUT).unwrap());
    Relayed {
        out: child.wait_with_output().unwrap(),
        environ,
        wire,
    }
}

#[test]
fn no_private_key_bytes_leave_ccsd() {
    let site = Site::start(me());
    let mut scalar = [0u8; 32];
    getrandom::fill(&mut scalar).unwrap();
    let key = SigningKey::from_slice(&scalar).unwrap();
    let der = key.to_pkcs8_der().unwrap();
    let secret = forms(&[&scalar, der.as_bytes()]);
    // The key goes to `ccsd-ctl` on a pipe. The test never writes it to a file or an environment.
    let owner = me().to_string();
    site.ctl(
        &["import", "--name", KEY, "--owner-uid", &owner],
        der.as_bytes(),
    );

    let signed = sign_relayed(&site, "bundle", "7", &[]);
    for (what, bytes) in [
        ("melt's environment", &signed.environ),
        ("melt's standard output", &signed.out.stdout),
        ("melt's standard error", &signed.out.stderr),
        ("the traffic between melt and CCSD", &signed.wire),
    ] {
        assert!(!holds(bytes, &secret), "{what} holds the private key");
    }
    assert_signed(&signed.out);
    // The signature is by the imported key, so this was the key under test.
    let public: [u8; 65] = key
        .verifying_key()
        .to_sec1_point(false)
        .as_bytes()
        .try_into()
        .unwrap();
    let fingerprint = hex(&Sha256::digest(public)[..8]);
    assert!(text(&signed.out.stdout).contains(&format!("\nkey: {fingerprint}\n")));
    // The scans saw the real process and the real traffic.
    assert!(holds(&signed.environ, &[b"HOME=".to_vec()]));
    assert!(holds(&signed.wire, &[public.to_vec()]));

    // The scan skips the key store, where CCSD holds the key by design, and nothing else under the site.
    let store = site.path("ccsd/store");
    let scan = || {
        let mut files = Vec::new();
        files_under(site.dir.path(), &store, &mut files);
        let holding: Vec<PathBuf> = files
            .iter()
            .filter(|f| holds(&std::fs::read(f).unwrap(), &secret))
            .cloned()
            .collect();
        (files, holding)
    };
    let (files, holding) = scan();
    for name in ["manifest.json", "manifest.sig", "app.js", "index.html"] {
        assert!(files.contains(&site.path("bundle").join(name)), "{name}");
    }
    assert!(
        holding.is_empty(),
        "files hold the private key: {holding:?}"
    );

    // The scans are not blind: a planted copy is found in a file and in `melt`'s environment.
    let planted = site.path("home/planted");
    std::fs::write(&planted, hex(&scalar)).unwrap();
    // A copy in the CCSD directory outside the key store is found too: that directory holds more than the store.
    let planted_in_ccsd = site.path("ccsd/planted");
    std::fs::write(&planted_in_ccsd, hex(&scalar)).unwrap();
    let mut found = scan().1;
    found.sort();
    assert_eq!(found, [planted_in_ccsd, planted]);
    let with_env = sign_relayed(&site, "control", "8", &[("PLANTED", &hex(&scalar))]);
    assert!(holds(&with_env.environ, &secret));
}
