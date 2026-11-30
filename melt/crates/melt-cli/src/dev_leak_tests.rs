//! Unit tests of `melt dev scan` and `melt dev private-keys`: which lines are values, which bytes are keys, what is
//! printed, what is left out, and how a process that cannot be read is taken. `tests/dev_leak_scan.rs` runs the
//! built command.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::*;

fn values(name: &str, content: &str) -> Vec<String> {
    values_in(OsStr::new(name), content.as_bytes())
        .into_iter()
        .map(|v| String::from_utf8_lossy(v).into_owned())
        .collect()
}

#[test]
fn a_value_is_a_line_of_at_least_16_bytes_that_is_no_pem_armor() {
    let content = "fifteen-bytes-x\nsixteen-bytes-xx\r\n\n-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49\n\
                   -----END PRIVATE KEY-----\nlast-line-has-no-newline";
    assert_eq!(
        values("token", content),
        [
            "sixteen-bytes-xx",
            "MIGHAgEAMBMGByqGSM49",
            "last-line-has-no-newline"
        ]
    );
}

const CERTIFICATE_BLOCK: &str =
    "-----BEGIN CERTIFICATE-----\nMIIBcertificatebodyline0000\n-----END CERTIFICATE-----\n";

#[test]
fn a_pem_file_leaves_out_its_certificate_blocks_and_nothing_else() {
    let certificate = CERTIFICATE_BLOCK;
    let none = Vec::<String>::new();
    assert_eq!(values("ca.pem", certificate), none);
    let trusted = "-----BEGIN TRUSTED CERTIFICATE-----  \r\nMIIBtrustedbodyline00000000\r\n\
                   -----END TRUSTED CERTIFICATE-----\r\n";
    assert_eq!(
        values("chain.pem", &format!("{certificate}{trusted}")),
        none
    );
    // Every other line is a value: text beside a block, a key, and a block of another kind.
    let mixed = format!(
        "a line before the certificate\n{certificate}a line after the certificate\n\
         -----BEGIN PRIVATE KEY-----\nMIGHprivatekeybodyline00000\n-----END PRIVATE KEY-----\n\
         -----BEGIN CERTIFICATE REQUEST-----\nMIIBrequestbodyline00000000\n-----END CERTIFICATE REQUEST-----\n"
    );
    assert_eq!(
        values("mixed.pem", &mixed),
        [
            "a line before the certificate",
            "a line after the certificate",
            "MIGHprivatekeybodyline00000",
            "MIIBrequestbodyline00000000"
        ]
    );
    // A block with no END is not left out, at the end of the file or before another block.
    let cut = "-----BEGIN CERTIFICATE-----\nMIIBunterminatedbodyline000\n";
    assert_eq!(values("cut.pem", cut), ["MIIBunterminatedbodyline000"]);
    assert_eq!(
        values("cut.pem", &format!("{cut}{certificate}")),
        ["MIIBunterminatedbodyline000"]
    );
    // The same lines in a file with another name are values.
    assert_eq!(
        values("ca.crt", certificate),
        ["MIIBcertificatebodyline0000"]
    );
}

const ARMOR_TEXT: &str = "-----BEGIN PRIVATE KEY-----";

#[test]
fn each_pem_key_pattern_is_a_key() {
    let a = ARMOR_TEXT;
    for key in [
        format!("{a}\nMIGH"),
        a.to_string(),
        format!("  key: |\n    {a}  \t\r\n"),
        "-----BEGIN RSA PRIVATE KEY-----\n".to_string(),
        "-----BEGIN OPENSSH PRIVATE KEY-----\n".to_string(),
        "-----BEGIN ENCRYPTED PRIVATE KEY-----\n".to_string(),
        // Base64 right after the armor, and after blanks.
        format!("{a}MIGHAgEAMBMGByqG"),
        format!("x = \"{a} \t MIGHAgEAMBMGByqG\"\n"),
        // An escaped newline and base64, escaped once or more, with or without an escaped carriage return.
        format!(r#"{{"key":"{a}\nM"}}"#),
        format!(r"{a}\\nM"),
        format!(r"{a}\r\nM"),
        format!(r"{a}\\\\r\\\\nM"),
        format!("binary\0\0{a}\\nMIGH\0"),
    ] {
        assert!(holds_private_key(key.as_bytes()).unwrap(), "{key:?}");
    }
}

#[test]
fn a_program_constant_armor_is_no_key() {
    let a = ARMOR_TEXT;
    for constant in [
        format!("{a}\0\0"),
        format!("{a} is the armor of a key\n"),
        format!("\"{a}\", \"-----END PRIVATE KEY-----\"\n"),
        // Fifteen base64 bytes are not a run.
        format!("{a} MIGHAgEAMBMGByq."),
        format!(r"{a}\n-----END PRIVATE KEY-----"),
        format!(r"{a}\n"),
        format!(r"{a}\tMIGH"),
        "-----BEGIN PUBLIC KEY-----\n".to_string(),
        "-----BEGIN CERTIFICATE-----\n".to_string(),
        "-----BEGIN private KEY-----\n".to_string(),
    ] {
        assert!(
            !holds_private_key(constant.as_bytes()).unwrap(),
            "{constant:?}"
        );
    }
}

/// A P-256 PKCS#8 key in DER, up to its 32 key bytes.
const DER_PREFIX: &[u8] = &[
    0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02,
    0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30, 0x6b, 0x02,
    0x01, 0x01, 0x04, 0x20,
];

#[test]
fn a_p256_pkcs8_der_key_is_found_wherever_it_lies() {
    let der = rcgen::KeyPair::generate().unwrap().serialize_der();
    assert_eq!(
        &der[..DER_PREFIX.len()],
        DER_PREFIX,
        "the shape of a generated key"
    );
    assert!(holds_private_key(der.as_slice()).unwrap());
    // After any number of bytes, with and without line ends around and inside its key bytes.
    for before in 0..200 {
        for filler in *b"x\n" {
            for key_byte in *b"k\n" {
                let mut file = vec![filler; before];
                file.extend_from_slice(DER_PREFIX);
                file.extend_from_slice(&[key_byte; 32]);
                file.extend_from_slice(b"\xa1\x44\x03\x42\x00");
                assert!(
                    holds_private_key(file.as_slice()).unwrap(),
                    "before {before}, filler {filler}, key byte {key_byte}"
                );
            }
        }
    }
}

#[test]
fn a_der_key_that_starts_with_the_public_key_tag_is_a_key() {
    // About one key in 65536. The tag is there again after its 32 bytes.
    let mut key = [b'k'; 32];
    key[..2].copy_from_slice(DER_PUBLIC_TAG);
    for before in 0..300 {
        for filler in *b"x\n" {
            let mut file = vec![filler; before];
            file.extend_from_slice(DER_PREFIX);
            file.extend_from_slice(&key);
            file.extend_from_slice(b"\xa1\x44\x03\x42\x00");
            assert!(
                holds_private_key(file.as_slice()).unwrap(),
                "before {before}, filler {filler}"
            );
        }
    }
}

#[test]
fn a_der_prefix_with_no_key_bytes_is_a_program_constant() {
    for before in [0, 1, 63, 64, 65, 127, 128, 129, 500] {
        let mut constant = vec![b'\n'; before];
        constant.extend_from_slice(DER_PREFIX);
        constant.extend_from_slice(b"\xa1\x44\x03\x42\x00 and more of the program\n");
        constant.extend_from_slice(&[0; 200]);
        assert!(!holds_private_key(constant.as_slice()).unwrap(), "{before}");
        // At the end of a file too.
        constant.truncate(before + DER_PREFIX.len() + DER_PUBLIC_TAG.len());
        assert!(!holds_private_key(constant.as_slice()).unwrap(), "{before}");
    }
    // Another curve's algorithm identifier is not this pattern.
    let mut other = DER_PREFIX.to_vec();
    other[26] = 0x22;
    other.extend_from_slice(&[b'k'; 32]);
    assert!(!holds_private_key(other.as_slice()).unwrap());
}

#[test]
fn the_digest_is_of_every_byte_read() {
    let file = [
        b"-----BEGIN PRIVATE KEY-----\nbody\n".as_slice(),
        &[7; 5000],
    ]
    .concat();
    let (found, digest) = read_for_key(file.as_slice()).unwrap();
    assert!(found);
    assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(&file)));
}

#[test]
fn an_allow_file_lists_one_digest_on_each_line() {
    let one = "ab".repeat(32);
    let two = "CD".repeat(32);
    let text = format!(
        "{one}\n {two} \r\n{one}  a-file-name\nshort\n{}\n",
        "zz".repeat(32)
    );
    assert_eq!(
        allowed_digests(text.as_bytes()),
        BTreeSet::from([[0xab; 32], [0xcd; 32]])
    );
}

fn matcher(value: &str) -> Matcher {
    Matcher::new(&BTreeSet::from([value.as_bytes().to_vec()])).unwrap()
}

#[test]
fn no_printed_line_holds_a_value_form_or_anything_after_a_key_armor() {
    let secret = "Zk3-printable-secret-value";
    let search = matcher(secret);
    for (name, form) in byte_forms(secret.as_bytes()) {
        let upper = String::from_utf8_lossy(&form).to_uppercase();
        for form in [String::from_utf8_lossy(&form).into_owned(), upper] {
            let line = format!("a secret value is in the file /root/{form}{form}/x");
            let printed = printable(line.as_bytes(), &search);
            assert!(
                melt_test::password::scan(&printed, secret).is_empty(),
                "the {name} form is printed"
            );
            assert_eq!(
                printed, "a secret value is in the file /root/[redacted]/x",
                "{name}"
            );
        }
    }
    let line = format!("the file /root/{ARMOR_TEXT}MIGHsecret holds a private key");
    assert_eq!(
        printable(line.as_bytes(), &Matcher(None)),
        "the file /root/[redacted]"
    );
    assert_eq!(
        printable(b"a name with\na line end", &Matcher(None)),
        "a name with\\na line end"
    );
}

fn write(path: &Path, content: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

#[test]
fn only_melts_and_fastenvs_file_stores_are_kept_by_default() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in [
        "melt/native/shop.files",
        "melt/native/a.b.files",
        "melt/native/orphan.files",
        "melt/other/shop.files",
        "melt/native/shop.scheduler",
        "fastenv/state/secret-files",
        "elsewhere/secret-files",
        "melt/native/.files",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for file in [
        "melt/native/shop.json",
        "melt/native/a.b.json",
        "melt/other/shop.json",
        "melt/native/.json",
        "fastenv/state/journal/journal.log",
    ] {
        write(&root.join(file), b"{}");
    }
    let kept = |dir: &str| default_kept(&root.join(dir));
    assert!(kept("melt/native/shop.files"));
    assert!(kept("melt/native/a.b.files"));
    assert!(kept("fastenv/state/secret-files"));
    for dir in [
        "melt/native/orphan.files",
        "melt/other/shop.files",
        "melt/native/shop.scheduler",
        "elsewhere/secret-files",
        "melt/native/.files",
        "melt/native",
    ] {
        assert!(!kept(dir), "{dir}");
    }
}

// ---- the processes ------------------------------------------------------------------------------

const SECRET: &str = "fake-proc-secret-value-0001";
const UPTIME: u64 = 100_000;

/// A directory shaped as `/proc`, whose processes belong to the user who runs the test.
struct FakeProc {
    dir: tempfile::TempDir,
    uid: u32,
}

impl FakeProc {
    /// With this process, pid 1, readable and holding nothing.
    fn new() -> FakeProc {
        let dir = tempfile::tempdir().unwrap();
        let uid = fs::metadata(dir.path()).unwrap().uid();
        write(
            &dir.path().join("uptime"),
            format!("{UPTIME}.00 1.00").as_bytes(),
        );
        let proc = FakeProc { dir, uid };
        proc.process(1, "S", 0, b"melt\0dev\0scan\0", Some(b"HOME=/h\0"));
        proc
    }

    /// A process that started `age` seconds ago. `environ: None` is one that cannot be read.
    fn process(&self, pid: u32, state: &str, age: u64, cmdline: &[u8], environ: Option<&[u8]>) {
        // SAFETY: sysconf takes any name.
        let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
        let start = (UPTIME - age) * per_second;
        let dir = self.dir.path().join(pid.to_string());
        let stat =
            format!("{pid} (a ) name) {state} 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0\n");
        write(&dir.join("stat"), stat.as_bytes());
        write(&dir.join("cmdline"), cmdline);
        write(&dir.join("environ"), environ.unwrap_or_default());
        if environ.is_none() {
            fs::set_permissions(dir.join("environ"), fs::Permissions::from_mode(0o000)).unwrap();
            assert!(
                fs::read(dir.join("environ")).is_err(),
                "this test needs a user a file mode binds, never root"
            );
        }
    }

    /// The check of these processes, for secrets made `secrets_age` seconds ago.
    fn check(&self, uid: u32, secrets_age: u64) -> Report {
        let processes = Processes {
            proc_dir: self.dir.path().to_path_buf(),
            uid,
            own: 1,
            only: None,
        };
        let mut findings = Findings::new("scan");
        let made = SystemTime::now() - Duration::from_secs(secrets_age);
        check_processes(&processes, &matcher(SECRET), Some(made), &mut findings);
        findings.report(&matcher(SECRET))
    }
}

#[test]
fn a_process_that_holds_a_value_is_named_with_the_part_that_holds_it() {
    let proc = FakeProc::new();
    proc.process(
        7,
        "S",
        1,
        format!("sh\0{SECRET}\0").as_bytes(),
        Some(b"A=b\0"),
    );
    proc.process(
        8,
        "S",
        1,
        b"sh\0",
        Some(format!("TOKEN={SECRET}\0").as_bytes()),
    );
    let report = proc.check(proc.uid, 10);
    assert!(!report.passed);
    assert_eq!(
        report.lines,
        [
            "scan: a secret value is in the cmdline of process 7",
            "scan: a secret value is in the environ of process 8"
        ]
    );
}

#[test]
fn an_unreadable_environment_fails_unless_its_process_is_older_than_the_secrets() {
    // Started after the secrets were made: it may hold one.
    let proc = FakeProc::new();
    proc.process(7, "S", 1, b"agent\0", None);
    let report = proc.check(proc.uid, 60);
    assert!(!report.passed);
    assert_eq!(report.lines.len(), 1, "{:?}", report.lines);
    assert!(
        report.lines[0].starts_with("scan: the environ of process 7 cannot be checked: "),
        "{:?}",
        report.lines
    );
    // Started a few seconds before them, within the margin: still unchecked.
    let proc = FakeProc::new();
    proc.process(7, "S", 63, b"agent\0", None);
    assert!(!proc.check(proc.uid, 60).passed);
    // Started long before them: named as not checked, and no failure. Its argv is still searched.
    let proc = FakeProc::new();
    proc.process(7, "S", 600, b"agent\0", None);
    let report = proc.check(proc.uid, 60);
    assert!(report.passed, "{:?}", report.lines);
    assert_eq!(
        report.lines,
        ["scan: not checked: the environ of process 7 is unreadable, and the process started before the secrets"]
    );
    proc.process(8, "S", 600, format!("agent\0{SECRET}\0").as_bytes(), None);
    assert!(!proc.check(proc.uid, 60).passed);
}

#[test]
fn with_no_time_for_the_secrets_every_unreadable_environment_fails() {
    let proc = FakeProc::new();
    proc.process(7, "S", 600, b"agent\0", None);
    let processes = Processes {
        proc_dir: proc.dir.path().to_path_buf(),
        uid: proc.uid,
        own: 1,
        only: None,
    };
    let mut findings = Findings::new("scan");
    check_processes(&processes, &matcher(SECRET), None, &mut findings);
    assert!(!findings.report(&matcher(SECRET)).passed);
}

#[test]
fn an_ended_process_holds_nothing() {
    let proc = FakeProc::new();
    proc.process(7, "Z", 1, b"", None);
    let report = proc.check(proc.uid, 60);
    assert!(report.passed, "{:?}", report.lines);
}

#[test]
fn a_check_that_does_not_read_this_process_fails() {
    // Every process belongs to another user, this one included.
    let proc = FakeProc::new();
    proc.process(7, "S", 1, SECRET.as_bytes(), Some(b""));
    let report = proc.check(proc.uid + 1, 60);
    assert!(!report.passed);
    assert_eq!(report.lines.len(), 1, "{:?}", report.lines);
    assert!(report.lines[0].contains("this process is not read among them"));
    // No process table at all.
    let gone = Processes {
        proc_dir: PathBuf::from("/nonexistent-proc"),
        uid: proc.uid,
        own: 1,
        only: None,
    };
    let mut findings = Findings::new("scan");
    check_processes(&gone, &matcher(SECRET), None, &mut findings);
    assert!(!findings.report(&matcher(SECRET)).passed);
}

// ---- the whole check ----------------------------------------------------------------------------

/// A root with a secrets directory that holds one value, and a process table with this process alone.
fn a_run() -> (tempfile::TempDir, FakeProc, Scan) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    write(&root.join("secrets/token"), SECRET.as_bytes());
    let scan = Scan {
        secrets: root.join("secrets"),
        root,
        keep: Vec::new(),
        empty_values: false,
    };
    (tmp, FakeProc::new(), scan)
}

fn run_scan(proc: &FakeProc, run: &Scan) -> Report {
    let processes = Processes {
        proc_dir: proc.dir.path().to_path_buf(),
        uid: proc.uid,
        own: 1,
        only: None,
    };
    scan(run, &processes).unwrap()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_clean_run_passes_and_leaves_no_control_behind() {
    let (_tmp, proc, run) = a_run();
    let report = run_scan(&proc, &run);
    assert!(report.passed, "{:?}", report.lines);
    assert_eq!(
        report.lines,
        ["melt dev scan: 1 secret values, 0 hits, 0 cannot be checked, 0 older processes passed over unchecked"]
    );
    assert_eq!(entries(&run.root), ["secrets"]);
}

#[test]
fn the_summary_counts_each_older_process_passed_over() {
    let (_tmp, proc, run) = a_run();
    proc.process(7, "S", 600, b"agent\0", None);
    proc.process(8, "S", 600, b"agent\0", None);
    let report = run_scan(&proc, &run);
    assert!(report.passed, "{:?}", report.lines);
    assert_eq!(report.lines.len(), 3, "{:?}", report.lines);
    assert_eq!(
        report.lines[2],
        "melt dev scan: 1 secret values, 0 hits, 0 cannot be checked, 2 older processes passed over unchecked"
    );
}

#[test]
fn a_scan_that_searches_for_no_value_misses_its_control_and_fails() {
    let (_tmp, proc, mut run) = a_run();
    run.empty_values = true;
    let report = run_scan(&proc, &run);
    assert!(!report.passed);
    assert_eq!(report.lines.len(), 1, "{:?}", report.lines);
    assert!(
        report.lines[0]
            .contains("missed control: the value check did not find the planted control value in "),
        "{:?}",
        report.lines
    );
    assert_eq!(entries(&run.root), ["secrets"]);
}

#[test]
fn a_root_that_is_left_out_misses_every_control() {
    let (_tmp, proc, mut run) = a_run();
    run.keep = vec![run.root.clone()];
    let report = run_scan(&proc, &run);
    assert!(!report.passed);
    let missed = report
        .lines
        .iter()
        .filter(|l| l.contains("missed control: "))
        .count();
    assert_eq!(missed, 3, "{:?}", report.lines);
    let keys = private_keys(&KeyCheck {
        root: run.root.clone(),
        allow: None,
        keep: run.keep.clone(),
    })
    .unwrap();
    assert!(!keys.passed);
    assert_eq!(keys.lines.len(), 2, "{:?}", keys.lines);
}

#[test]
fn secrets_with_no_value_fail_the_scan() {
    let (_tmp, proc, run) = a_run();
    fs::write(run.secrets.join("token"), b"too short").unwrap();
    let report = run_scan(&proc, &run);
    assert!(!report.passed);
    assert!(
        report
            .lines
            .iter()
            .any(|l| l.contains("holds no value of at least 16 bytes")),
        "{:?}",
        report.lines
    );
}

#[test]
fn a_secret_file_that_cannot_be_read_fails_the_scan() {
    let (_tmp, proc, run) = a_run();
    let locked = run.secrets.join("locked");
    fs::write(&locked, b"another value of the run").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let report = run_scan(&proc, &run);
    assert!(!report.passed);
    assert!(
        report
            .lines
            .iter()
            .any(|l| l.contains("secrets/locked cannot be checked: ")),
        "{:?}",
        report.lines
    );
}

#[test]
fn a_value_in_the_target_of_a_link_is_found() {
    let (_tmp, proc, run) = a_run();
    std::os::unix::fs::symlink(format!("/nowhere/{SECRET}"), run.root.join("link")).unwrap();
    let report = run_scan(&proc, &run);
    assert!(!report.passed);
    assert!(
        report
            .lines
            .iter()
            .any(|l| l.ends_with("/root/link") && l.contains("in the target of the link")),
        "{:?}",
        report.lines
    );
    assert!(report.lines.iter().all(|l| !l.contains(SECRET)));
}

#[test]
fn a_call_that_is_not_of_either_command_is_refused() {
    let call = |words: &str| {
        let args: Vec<String> = words.split_whitespace().map(String::from).collect();
        run(&args).is_none()
    };
    for words in [
        "",
        "scan",
        "scan --root /r",
        "scan --root /r --secrets /s --allow /a",
        "scan --root /r --root /r --secrets /s",
        "scan --root /r --secrets",
        "scan --root /r --secrets /s --other x",
        "private-keys --root /r --secrets /s",
        "private-keys --allow /a",
        "other --root /r",
    ] {
        assert!(call(words), "{words}");
    }
}
