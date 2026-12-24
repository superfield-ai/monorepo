//! `superfield-platform cert issue|renew|check` against a local test authority (`src/tls_cert.rs`). The real
//! binary runs. `openssl` checks the files the way the runbook does. No real authority is contacted.
//!
//! Defeat run: with the renewal skipped, the expiry check fails.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Dir(PathBuf);
impl Dir {
    fn new() -> Dir {
        let d = std::env::temp_dir().join(format!(
            "platform-tls-cert-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn p(&self, n: &str) -> String {
        self.0.join(n).to_str().unwrap().to_string()
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn platform(args: &[&str]) -> Output {
    Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .arg("cert")
    .args(args)
    .output()
    .unwrap()
}

fn ok(args: &[&str]) -> String {
    let o = platform(args);
    assert!(
        o.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn openssl(args: &[&str]) -> Output {
    Command::new("openssl")
        .args(args)
        .output()
        .expect("openssl is on PATH")
}

fn not_after(cert: &str) -> String {
    let o = openssl(&["x509", "-noout", "-enddate", "-in", cert]);
    assert!(o.status.success());
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}

fn mode(p: &str) -> u32 {
    std::fs::metadata(Path::new(p))
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

const NAME: &str = "edge.example.test";

fn issue_short(d: &Dir) {
    ok(&["init-authority", "--dir", &d.p("ca")]);
    ok(&[
        "issue",
        "--name",
        NAME,
        "--authority",
        &format!("file:{}", d.p("ca")),
        "--cert",
        &d.p("edge.crt"),
        "--key",
        &d.p("edge.key"),
        "--ca-bundle",
        &d.p("ca.pem"),
        "--valid-days",
        "3",
    ]);
}

#[test]
fn issue_then_renew_moves_the_expiry_and_openssl_agrees() {
    let d = Dir::new();
    issue_short(&d);
    // Owner-only files, signed by the authority for the name.
    for f in ["edge.crt", "edge.key"] {
        assert_eq!(mode(&d.p(f)), 0o600, "{f}");
    }
    let v = openssl(&[
        "verify",
        "-CAfile",
        &d.p("ca.pem"),
        "-verify_hostname",
        NAME,
        &d.p("edge.crt"),
    ]);
    assert!(v.status.success(), "{}", String::from_utf8_lossy(&v.stderr));
    let first = not_after(&d.p("edge.crt"));
    let key_before = std::fs::read(d.p("edge.key")).unwrap();
    // The runbook's evidence: three days left is inside seven, so the check fails now.
    assert!(
        !platform(&["check", "--cert", &d.p("edge.crt"), "--min-days", "7"])
            .status
            .success()
    );
    assert!(!openssl(&[
        "x509",
        "-noout",
        "-checkend",
        &(7 * 86400).to_string(),
        "-in",
        &d.p("edge.crt")
    ])
    .status
    .success());
    // Renew.
    let out = ok(&[
        "renew",
        "--name",
        NAME,
        "--authority",
        &format!("file:{}", d.p("ca")),
        "--cert",
        &d.p("edge.crt"),
        "--key",
        &d.p("edge.key"),
        "--within-days",
        "7",
    ]);
    assert!(out.contains("renewed"), "{out}");
    let second = not_after(&d.p("edge.crt"));
    assert_ne!(first, second, "the expiry must move");
    assert!(
        platform(&["check", "--cert", &d.p("edge.crt"), "--min-days", "7"])
            .status
            .success()
    );
    assert!(openssl(&[
        "x509",
        "-noout",
        "-checkend",
        &(7 * 86400).to_string(),
        "-in",
        &d.p("edge.crt")
    ])
    .status
    .success());
    assert_ne!(
        std::fs::read(d.p("edge.key")).unwrap(),
        key_before,
        "renewal makes a new key"
    );
    assert_eq!(mode(&d.p("edge.key")), 0o600);
    // The renewed pair still verifies, and renewing again outside the window writes nothing.
    let v = openssl(&[
        "verify",
        "-CAfile",
        &d.p("ca.pem"),
        "-verify_hostname",
        NAME,
        &d.p("edge.crt"),
    ]);
    assert!(v.status.success());
    let before = std::fs::read(d.p("edge.crt")).unwrap();
    let out = ok(&[
        "renew",
        "--name",
        NAME,
        "--authority",
        &d.p("ca"),
        "--cert",
        &d.p("edge.crt"),
        "--key",
        &d.p("edge.key"),
        "--within-days",
        "7",
    ]);
    assert!(out.contains("not due"), "{out}");
    assert_eq!(std::fs::read(d.p("edge.crt")).unwrap(), before);
}

#[test]
fn defeat_skipping_the_renewal_leaves_the_expiry_check_failing() {
    let d = Dir::new();
    issue_short(&d);
    let o = platform(&["check", "--cert", &d.p("edge.crt"), "--min-days", "7"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("less than the 7 required"));
    assert!(!openssl(&[
        "x509",
        "-noout",
        "-checkend",
        &(7 * 86400).to_string(),
        "-in",
        &d.p("edge.crt")
    ])
    .status
    .success());
}

#[test]
fn a_bad_authority_writes_nothing_and_an_acme_url_is_refused() {
    let d = Dir::new();
    let o = platform(&[
        "issue",
        "--name",
        NAME,
        "--authority",
        "https://acme.example.test/dir",
        "--cert",
        &d.p("c"),
        "--key",
        &d.p("k"),
    ]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("no ACME client is built"));
    let o = platform(&[
        "issue",
        "--name",
        NAME,
        "--authority",
        &d.p("missing"),
        "--cert",
        &d.p("c"),
        "--key",
        &d.p("k"),
    ]);
    assert!(!o.status.success());
    assert!(!Path::new(&d.p("c")).exists() && !Path::new(&d.p("k")).exists());
}
