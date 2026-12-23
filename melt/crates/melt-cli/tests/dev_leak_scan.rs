//! `melt dev scan` and `melt dev private-keys`: the built binary against temporary roots with planted values, keys,
//! kept directories and child processes (`docs/design/deploy.md`, "Dev run checks").
//!
//! Every run of the binary is checked first: neither stream holds a secret value in any form. A failed assertion
//! prints a stream only after that check, so no message of this file holds a value either.
//!
//! The tests run in parallel and start processes of their own. So each scan is narrowed to its own processes, but the
//! one that asks for a real scan with [`Root::scan_command`].

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use melt_test::password::generate;
use sha2::{Digest, Sha256};

/// The variable that empties the value list of a debug build of `melt dev scan`.
const HOOK: &str = "MELT_DEV_SCAN_TEST_EMPTY_VALUES";

/// The variable that narrows the processes a debug build of `melt dev scan` reads.
const PROCESSES_HOOK: &str = "MELT_DEV_SCAN_TEST_PROCESSES";

/// A runtime root of one test with a `secrets` directory in it, removed when dropped.
struct Root(PathBuf);

impl Root {
    fn new(tag: &str) -> Root {
        let dir = Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .join(format!("leak-{tag}-{}", generate(8)));
        fs::create_dir_all(dir.join("secrets")).unwrap();
        Root(fs::canonicalize(dir).unwrap())
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    /// Write `content` to `relative`, making its directories.
    fn put(&self, relative: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    /// A fresh secret value of the run, in a file under `secrets`.
    fn secret(&self, name: &str) -> String {
        let value = generate(32);
        self.put(&format!("secrets/{name}"), &value);
        value
    }

    /// `melt dev scan` of this root as a caller runs it: a real scan, which reads every process of the user.
    fn scan_command(&self) -> Command {
        let mut command = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
        command
            .args(["dev", "scan", "--root"])
            .arg(&self.0)
            .arg("--secrets")
            .arg(self.path("secrets"))
            .env_remove(PROCESSES_HOOK);
        command
    }

    /// [`Root::scan_command`] narrowed to the scan itself, this test process and `children`, so that it never reads
    /// the process of another test.
    fn narrowed_scan_command(&self, children: &[&Held]) -> Command {
        let ids: Vec<String> = std::iter::once(std::process::id())
            .chain(children.iter().map(|child| child.0.id()))
            .map(|id| id.to_string())
            .collect();
        let mut command = self.scan_command();
        command.env(PROCESSES_HOOK, ids.join(","));
        command
    }

    fn scan(&self, secrets: &[&str]) -> Run {
        self.scan_with(secrets, &[])
    }

    fn scan_with(&self, secrets: &[&str], env: &[(&str, &str)]) -> Run {
        let mut command = self.narrowed_scan_command(&[]);
        command.envs(env.iter().copied());
        Run::of(command, secrets)
    }

    fn private_keys(&self, allow: Option<&Path>) -> Run {
        let mut command = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
        command.args(["dev", "private-keys", "--root"]).arg(&self.0);
        if let Some(allow) = allow {
            command.arg("--allow").arg(allow);
        }
        Run::of(command, &[])
    }

    /// The names directly under the root.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The encoded forms of a value, each with its name. They are written here and not taken from the code under test, so
/// a form it stops searching for is still planted and still looked for.
fn forms(secret: &str) -> [(&'static str, String); 6] {
    [
        ("plaintext", secret.to_owned()),
        ("lowercase", secret.to_lowercase()),
        ("hex", hex(secret.as_bytes())),
        ("base64", STANDARD.encode(secret)),
        ("base64 unpadded", STANDARD_NO_PAD.encode(secret)),
        ("base64url", URL_SAFE_NO_PAD.encode(secret)),
    ]
}

/// Fail when `text` holds `secret`: any of its encoded forms, in any case, or any 12 bytes of it. The message never
/// holds the secret or the text.
fn assert_hidden(stream: &str, text: &str, secret: &str) {
    let lower = text.to_lowercase();
    for (name, form) in forms(secret) {
        assert!(
            !lower.contains(&form.to_lowercase()),
            "{stream} holds a secret value as {name}"
        );
    }
    for part in secret.to_lowercase().as_bytes().windows(12) {
        assert!(
            !lower.contains(std::str::from_utf8(part).unwrap()),
            "{stream} holds a part of a secret value"
        );
    }
}

/// One finished run of the binary.
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    fn of(mut command: Command, secrets: &[&str]) -> Run {
        let out = command.output().unwrap();
        let run = Run {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        for secret in secrets {
            assert_hidden("stdout", &run.stdout, secret);
            assert_hidden("stderr", &run.stderr, secret);
        }
        run
    }

    /// Whether some line is `line`.
    fn says(&self, line: &str) -> bool {
        self.stderr.lines().any(|l| l == line)
    }

    /// The lines that report a secret.
    fn hits(&self) -> Vec<&str> {
        self.stderr
            .lines()
            .filter(|l| l.contains("a secret value is in"))
            .collect()
    }

    fn expect(&self, code: i32) -> &Run {
        assert_eq!(self.code, Some(code), "stderr:\n{}", self.stderr);
        self
    }
}

fn in_file(path: &Path) -> String {
    format!(
        "melt dev scan: a secret value is in the file {}",
        path.display()
    )
}

#[test]
fn a_planted_value_is_found_by_path_and_never_printed() {
    let root = Root::new("planted");
    // A value whose base64 holds `+` and `/`, so its base64url form is another string, and that base64 pads.
    let secret = format!("{}???>>>x", generate(24));
    root.put("secrets/token", &secret);
    let hexed = hex(secret.as_bytes());
    let (padded, url_form) = (STANDARD.encode(&secret), URL_SAFE_NO_PAD.encode(&secret));
    assert!(padded.ends_with('=') && padded.contains('+') && padded.contains('/'));
    assert!(url_form.contains('-') && url_form.contains('_'));
    root.put("logs/clean.log", "nothing of the run\n");
    root.scan(&[&secret]).expect(0);

    let plain = root.put("logs/app.log", format!("start\ntoken={secret};\n"));
    let in_hex = root.put("tmp/hex", &hexed);
    let upper = root.put("tmp/upper", hexed.to_uppercase());
    let in_base64 = root.put("tmp/base64", format!("x {padded} y"));
    let url = root.put("tmp/url", &url_form);
    // Far into a large file of bytes that are not text.
    let mut large = vec![0u8; 3 << 20];
    large.extend_from_slice(secret.as_bytes());
    let far = root.put("tmp/large", large);
    let run = root.scan(&[&secret]);
    run.expect(1);
    for path in [&plain, &in_hex, &upper, &in_base64, &url, &far] {
        assert!(
            run.says(&in_file(path)),
            "{}:\n{}",
            path.display(),
            run.stderr
        );
    }
    assert_eq!(run.hits().len(), 6, "{}", run.stderr);
    assert!(!run.stderr.contains("clean.log"), "{}", run.stderr);
    assert_eq!(run.stdout, "");
}

#[test]
fn a_file_named_after_a_value_is_reported_with_the_value_blanked() {
    let root = Root::new("named");
    let secret = root.secret("token");
    root.put(&format!("tmp/{secret}/note"), "nothing");
    let run = root.scan(&[&secret]);
    run.expect(1);
    let tmp = root.path("tmp");
    assert!(
        run.says(&format!(
            "melt dev scan: a secret value is in the name of {}/[redacted]",
            tmp.display()
        )),
        "{}",
        run.stderr
    );
    // The same for the file in it, whose path holds the value.
    root.put(&format!("tmp/{secret}/copy"), &secret);
    let run = root.scan(&[&secret]);
    run.expect(1);
    assert!(
        run.says(&in_file(&tmp.join("[redacted]/copy"))),
        "{}",
        run.stderr
    );
}

/// A child process, ended when dropped.
struct Held(Child);

impl Held {
    /// Start `command` and wait until the child shows its own argv and no empty environment. `spawn` can return while
    /// the child still shows the memory of this process, or none yet.
    fn spawn(command: &mut Command) -> Held {
        let argv: Vec<u8> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .flat_map(|arg| arg.as_bytes().iter().copied().chain([0]))
            .collect();
        let held = Held(
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let process = PathBuf::from(format!("/proc/{}", held.0.id()));
        let deadline = Instant::now() + Duration::from_secs(60);
        while fs::read(process.join("cmdline")).unwrap() != argv
            || fs::read(process.join("environ")).is_ok_and(|environ| environ.is_empty())
        {
            assert!(
                Instant::now() < deadline,
                "the child did not start its program"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        held
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_process_with_a_value_in_argv_or_environment_is_named_by_pid_and_part() {
    let root = Root::new("processes");
    let secret = root.secret("token");
    let in_argv = Held::spawn(Command::new("sh").args([
        "-c",
        "while :; do sleep 1; done",
        "holder",
        &format!("--token={secret}"),
    ]));
    let in_environment = Held::spawn(Command::new("sleep").arg("600").env("DEV_TOKEN", &secret));
    let run = Run::of(
        root.narrowed_scan_command(&[&in_argv, &in_environment]),
        &[&secret],
    );
    run.expect(1);
    let (a, e) = (in_argv.0.id(), in_environment.0.id());
    let held = [
        format!("melt dev scan: a secret value is in the cmdline of process {a}"),
        format!("melt dev scan: a secret value is in the environ of process {e}"),
    ];
    for line in &held {
        assert!(run.says(line), "{line}:\n{}", run.stderr);
    }
    let mut hits = run.hits();
    hits.sort_unstable();
    let mut held: Vec<&str> = held.iter().map(String::as_str).collect();
    held.sort_unstable();
    assert_eq!(hits, held, "{}", run.stderr);
    drop((in_argv, in_environment));
    root.scan(&[&secret]).expect(0);
}

/// A process whose environment its own user may not read: Linux makes a process non-dumpable when it runs a program
/// the user may not read. The program is a copy of `sleep` in `dir`, which must be outside the scanned root. `cp`
/// writes it, so that no child of another test inherits a write descriptor and makes it "Text file busy".
fn unreadable_process(dir: &Root) -> Held {
    let program = dir.path("sleep");
    let copied = Command::new("cp")
        .arg("/bin/sleep")
        .arg(&program)
        .status()
        .unwrap();
    assert!(copied.success());
    set_mode(&program, 0o111);
    let held = Held::spawn(Command::new(&program).arg("600"));
    let read = fs::read(format!("/proc/{}/environ", held.0.id()));
    assert_eq!(
        read.map(|_| ()).map_err(|e| e.kind()),
        Err(std::io::ErrorKind::PermissionDenied),
        "this test needs a user the kernel binds, never root"
    );
    held
}

#[test]
fn a_narrowed_scan_passes_beside_an_unreadable_process_outside_its_set() {
    let (root, programs) = (Root::new("outside"), Root::new("outside-program"));
    let secret = root.secret("token");
    // Made after the secrets, so no scan that reads it can pass it over as an older process.
    let _outside = unreadable_process(&programs);
    let run = root.scan(&[&secret]);
    run.expect(0);
    assert!(
        run.stderr.lines().any(|l| l.starts_with(
            "melt dev scan: NARROWED by the test hook MELT_DEV_SCAN_TEST_PROCESSES: "
        )),
        "{}",
        run.stderr
    );
    assert!(
        run.says(
            "melt dev scan: 1 secret values, 0 hits, 0 cannot be checked, 0 older processes passed over unchecked"
        ),
        "{}",
        run.stderr
    );
}

#[test]
fn a_scan_fails_naming_an_unreadable_process_it_reads_that_was_made_after_the_secrets() {
    let (root, programs) = (Root::new("inside"), Root::new("inside-program"));
    let secret = root.secret("token");
    let holder = unreadable_process(&programs);
    let line = format!(
        "melt dev scan: the environ of process {} cannot be checked: ",
        holder.0.id()
    );
    // A real scan, and one narrowed to a set that holds the process.
    for (command, narrowed) in [
        (root.scan_command(), false),
        (root.narrowed_scan_command(&[&holder]), true),
    ] {
        let run = Run::of(command, &[&secret]);
        run.expect(1);
        assert!(
            run.stderr.lines().any(|l| l.starts_with(&line)),
            "{line}:\n{}",
            run.stderr
        );
        assert_eq!(run.stderr.contains("NARROWED"), narrowed, "{}", run.stderr);
    }
}

#[test]
fn a_process_list_that_does_not_parse_refuses_the_scan() {
    let root = Root::new("list");
    let secret = root.secret("token");
    for list in ["", "all", "1,", "1, 2", "-1"] {
        let mut command = root.scan_command();
        command.env(PROCESSES_HOOK, list);
        let run = Run::of(command, &[&secret]);
        run.expect(2);
        assert_eq!(
            run.stderr, "error: MELT_DEV_SCAN_TEST_PROCESSES: not a list of process ids\n",
            "{list:?}"
        );
    }
    // The refusal came before the scan, which planted nothing.
    assert_eq!(root.names(), ["secrets"]);
}

#[test]
fn the_secrets_and_the_default_kept_directories_hold_values_and_the_record_does_not() {
    let root = Root::new("kept");
    let secret = root.secret("api/first.password");
    let digest = hex(&Sha256::digest(secret.as_bytes()));
    // melt's own copy of a secret file, beside its record: under the runtime root, or one level down.
    root.put(&format!("native/shop.files/{digest}"), &secret);
    root.put("native/shop.json", "{\"deployment\":\"shop\"}");
    root.put(&format!("melt/native/api.files/{digest}"), &secret);
    root.put("melt/native/api.json", "{}");
    // fastenv's file store, in its state directory.
    root.put(
        &format!("fe-1/state/state/secret-files/scope/{digest}"),
        &secret,
    );
    root.put("fe-1/state/state/journal/journal.log", "");
    root.put("fe-1/state/state/specs/spec.json", "{}");
    let run = root.scan(&[&secret]);
    run.expect(0);
    assert_eq!(run.hits(), Vec::<&str>::new(), "{}", run.stderr);

    // The record is searched, and so is every other file beside the kept ones.
    let record = root.put("native/shop.json", format!("{{\"content\":\"{secret}\"}}"));
    let spec = root.put("fe-1/state/state/specs/spec.json", &secret);
    let run = root.scan(&[&secret]);
    run.expect(1);
    assert!(run.says(&in_file(&record)), "{}", run.stderr);
    assert!(run.says(&in_file(&spec)), "{}", run.stderr);
    assert_eq!(run.hits().len(), 2, "{}", run.stderr);
    root.put("native/shop.json", "{}");
    root.put("fe-1/state/state/specs/spec.json", "{}");

    // A directory with such a name that is not melt's or fastenv's is searched.
    let no_record = root.put(&format!("native/other.files/{digest}"), &secret);
    let no_journal = root.put(&format!("app/secret-files/{digest}"), &secret);
    let run = root.scan(&[&secret]);
    run.expect(1);
    assert!(run.says(&in_file(&no_record)), "{}", run.stderr);
    assert!(run.says(&in_file(&no_journal)), "{}", run.stderr);
    assert_eq!(run.hits().len(), 2, "{}", run.stderr);

    // `--keep` leaves out what the caller names, besides.
    let mut command = root.narrowed_scan_command(&[]);
    command
        .arg("--keep")
        .arg(root.path("native/other.files"))
        .arg("--keep")
        .arg(root.path("app"));
    Run::of(command, &[&secret]).expect(0);
}

#[test]
fn short_lines_pem_armor_and_certificates_are_not_searched_for() {
    let root = Root::new("excluded");
    let short = generate(15);
    let floor = generate(16);
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])
        .unwrap()
        .cert
        .pem();
    let key = rcgen::KeyPair::generate().unwrap().serialize_pem();
    let armor: Vec<&str> = key.lines().filter(|l| l.starts_with("-----")).collect();
    assert_eq!(armor.len(), 2);
    root.put("secrets/short", format!("{short}\n"));
    root.put("secrets/floor", &floor);
    root.put("secrets/tls.key", &key);
    root.put("secrets/ca.pem", &certificate);
    // Copies of all of them but the value of 16 bytes: a public certificate, armor lines, and the short value.
    root.put("web/ca.pem", &certificate);
    root.put("web/armor.txt", armor.join("\n"));
    root.put("web/short.txt", &short);
    // The value of 16 bytes and every line of the key stay out of both streams, so no message below prints them.
    let hidden: Vec<&str> = std::iter::once(floor.as_str())
        .chain(key.lines().filter(|l| !l.starts_with("-----")))
        .collect();
    let run = root.scan(&hidden);
    run.expect(0);
    assert_eq!(run.hits(), Vec::<&str>::new(), "{}", run.stderr);

    let planted = root.put("web/floor.txt", &floor);
    let key_line = root.put("web/key-line.txt", hidden[1]);
    let run = root.scan(&hidden);
    run.expect(1);
    assert!(run.says(&in_file(&planted)), "{}", run.stderr);
    assert!(run.says(&in_file(&key_line)), "{}", run.stderr);
    assert_eq!(run.hits().len(), 2, "{}", run.stderr);
}

/// The base64 lines of a PEM key, joined.
fn body(pem: &str) -> String {
    pem.lines().filter(|l| !l.starts_with("-----")).collect()
}

/// Where the 32 private bytes of a P-256 DER key start: after its second octet string's header.
fn der_key_bytes_at(der: &[u8]) -> usize {
    der.windows(2).position(|w| w == [0x04, 0x20]).unwrap() + 2
}

/// Run `private-keys` and fail when a stream holds bytes of one of `keys`: 16 base64 bytes of its PEM body, or its
/// private bytes in hex. No message holds a key or a stream, so every later message may print a stream.
fn private_keys_hiding(root: &Root, allow: Option<&Path>, keys: &[rcgen::KeyPair]) -> Run {
    let run = root.private_keys(allow);
    for key in keys {
        let pem = body(&key.serialize_pem());
        let der = key.serialize_der();
        let private = hex(&der[der_key_bytes_at(&der)..][..32]);
        for stream in [&run.stdout, &run.stderr] {
            for part in pem.as_bytes().windows(16) {
                assert!(
                    !stream.contains(std::str::from_utf8(part).unwrap()),
                    "a stream holds key bytes as base64"
                );
            }
            assert!(
                !stream.to_lowercase().contains(&private),
                "a stream holds key bytes in hex"
            );
        }
    }
    run
}

#[test]
fn private_keys_names_each_planted_key_and_passes_allowed_keys_and_program_constants() {
    let root = Root::new("keys");
    let keys: Vec<rcgen::KeyPair> = (0..5)
        .map(|_| rcgen::KeyPair::generate().unwrap())
        .collect();
    let pem = keys[0].serialize_pem();
    let planted = [
        root.put("tmp/planted.pem", &pem),
        // Base64 right after the armor.
        root.put(
            "tmp/one-line.conf",
            format!(
                "key = -----BEGIN RSA PRIVATE KEY-----{} -----END\n",
                body(&keys[1].serialize_pem())
            ),
        ),
        // The armor and an escaped newline, as a JSON string holds a key.
        root.put(
            "logs/request.json",
            format!(
                "{{\"key\":\"-----BEGIN PRIVATE KEY-----\\n{}\\n-----END PRIVATE KEY-----\"}}\n",
                body(&keys[2].serialize_pem())
            ),
        ),
        // A P-256 PKCS#8 DER key, inside other bytes.
        root.put(
            "tmp/planted.bin",
            [
                b"\x7fELF\0\n".as_slice(),
                &keys[3].serialize_der(),
                b"\0tail",
            ]
            .concat(),
        ),
    ];
    // A key the run allows, by the digest of its file, and a copy of it.
    let allowed = keys[4].serialize_pem();
    root.put("secrets/api/queue.key", &allowed);
    root.put("melt/copy.key", &allowed);
    let list = Root::new("keys-allow");
    let allow = list.put(
        "tls-keys.sha256",
        format!("{}\n", hex(&Sha256::digest(allowed.as_bytes()))),
    );
    // Program constants: an armor before a NUL byte or other text, and a DER prefix with no key bytes.
    let der = keys[0].serialize_der();
    root.put(
        "image/program",
        [
            b"-----BEGIN PRIVATE KEY-----\0-----END PRIVATE KEY-----\0".as_slice(),
            b"expected -----BEGIN PRIVATE KEY----- at the start\n",
            &der[..der_key_bytes_at(&der)],
            b"\xa1\x44\x03\x42\x00 more of the program",
        ]
        .concat(),
    );

    let run = private_keys_hiding(&root, Some(&allow), &keys);
    run.expect(1);
    let found: Vec<&str> = run
        .stderr
        .lines()
        .filter(|l| l.ends_with("holds a private key"))
        .collect();
    for path in &planted {
        let line = format!(
            "melt dev private-keys: the file {} holds a private key",
            path.display()
        );
        assert!(run.says(&line), "{line}:\n{}", run.stderr);
    }
    assert_eq!(found.len(), planted.len(), "{}", run.stderr);

    // Without the allow file, the run's own keys are hits too.
    let run = private_keys_hiding(&root, None, &keys);
    run.expect(1);
    for relative in ["secrets/api/queue.key", "melt/copy.key"] {
        assert!(
            run.stderr
                .contains(&root.path(relative).display().to_string()),
            "{relative}:\n{}",
            run.stderr
        );
    }

    for path in &planted {
        fs::remove_file(path).unwrap();
    }
    let run = private_keys_hiding(&root, Some(&allow), &keys);
    run.expect(0);
    assert!(
        run.says("melt dev private-keys: 0 hits, 0 not checked"),
        "{}",
        run.stderr
    );
    assert_eq!(root.names(), ["image", "logs", "melt", "secrets", "tmp"]);
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_file_or_directory_that_cannot_be_read_cannot_be_checked() {
    let root = Root::new("unreadable");
    let secret = root.secret("token");
    root.private_keys(None).expect(0);
    let locked = root.put("tmp/locked", "bytes nobody reads");
    set_mode(&locked, 0);
    assert!(
        fs::read(&locked).is_err(),
        "this test needs a user a file mode binds, never root"
    );
    let line = |command: &str| {
        format!(
            "melt dev {command}: the file {} cannot be checked: ",
            locked.display()
        )
    };

    let run = root.private_keys(None);
    run.expect(1);
    assert!(
        run.stderr
            .lines()
            .any(|l| l.starts_with(&line("private-keys"))),
        "{}",
        run.stderr
    );
    let run = root.scan(&[&secret]);
    run.expect(1);
    assert!(
        run.stderr.lines().any(|l| l.starts_with(&line("scan"))),
        "{}",
        run.stderr
    );
    set_mode(&locked, 0o600);

    let closed = root.path("tmp/closed");
    fs::create_dir(&closed).unwrap();
    set_mode(&closed, 0);
    for run in [root.private_keys(None), root.scan(&[&secret])] {
        run.expect(1);
        assert!(
            run.stderr
                .contains(&format!("{} cannot be checked: ", closed.display())),
            "{}",
            run.stderr
        );
    }
    set_mode(&closed, 0o700);
}

#[test]
fn a_scan_whose_values_are_emptied_misses_its_control_and_fails() {
    let root = Root::new("control");
    let secret = root.secret("token");
    root.scan(&[&secret]).expect(0);
    // With the hook the scan fails whether or not a value leaked.
    for leaked in [false, true] {
        if leaked {
            root.put("leak", &secret);
        }
        let run = root.scan_with(&[&secret], &[(HOOK, "1")]);
        run.expect(1);
        assert!(
            run.stderr.lines().any(|l| l.starts_with(
                "melt dev scan: missed control: the value check did not find the planted control value in "
            ) && l.contains("/.melt-dev-control-")),
            "{}",
            run.stderr
        );
    }
    // The controls are removed, after a pass and after a failure.
    assert_eq!(root.names(), ["leak", "secrets"]);
}

#[test]
fn arguments_that_name_no_directory_are_refused_and_never_printed_back() {
    let root = Root::new("refused");
    let secret = root.secret("token");
    let melt = || Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    let missing = root.path("absent");
    let mut no_root = melt();
    no_root
        .args(["dev", "scan", "--root"])
        .arg(&missing)
        .arg("--secrets")
        .arg(root.path("secrets"));
    let mut no_secrets = melt();
    no_secrets
        .args(["dev", "scan", "--root"])
        .arg(&root.0)
        .arg("--secrets")
        .arg(&missing);
    let mut no_keys_root = melt();
    no_keys_root
        .args(["dev", "private-keys", "--root"])
        .arg(&missing);
    let mut no_allow = melt();
    no_allow
        .args(["dev", "private-keys", "--root"])
        .arg(&root.0)
        .arg("--allow")
        .arg(&missing);
    // A secret passed by mistake is not echoed.
    let mut mistake = melt();
    mistake.args(["dev", "scan", "--token", &secret]);
    for command in [no_root, no_secrets, no_keys_root, no_allow, mistake] {
        let run = Run::of(command, &[&secret]);
        run.expect(2);
    }
}
