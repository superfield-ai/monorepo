//! The enrollment's refusals by name (`crate::fastenv_watch`, feature
//! `ccsd-daemon-renews-from-fastenv`). REAL: real files with real owners and
//! modes, and a real listening Unix socket whose peer UID the kernel reports.
//! The whole loop against a real fastenv server is `tests/fastenv_renewal.rs`.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

use serde_json::{json, Value};

use super::*;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

struct Setup {
    dir: tempfile::TempDir,
    _listener: UnixListener,
    socket: PathBuf,
    token: PathBuf,
    key: PathBuf,
}

fn setup(tag: &str) -> Setup {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix(&format!("ccsd-fw-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    let socket = dir.path().join("fastenv.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "a-token-line\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let key = dir.path().join("receipt.key");
    let signer = ReceiptSigner::generate().unwrap();
    std::fs::write(&key, signer.to_key_text().as_bytes()).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    Setup {
        dir,
        _listener: listener,
        socket,
        token,
        key,
    }
}

impl Setup {
    fn body(&self) -> Value {
        json!({
            "socket": self.socket,
            "peer_uid": me(),
            "token_file": self.token,
            "receipt_key_file": self.key,
            "domain": "dom",
            "audience": "fastenv-dom",
            "issuer_id": "07070707070707070707070707070707",
            "key_epoch": 3,
        })
    }

    fn enroll_with(&self, body: &Value) -> Result<Enrolled, String> {
        let f = self.dir.path().join("fastenv.json");
        std::fs::write(&f, body.to_string()).unwrap();
        enroll(&f, crate::runtime::system_clock())
    }

    fn refused(&self, body: &Value, words: &[&str]) {
        match self.enroll_with(body) {
            Ok(_) => panic!("{body} was enrolled"),
            Err(e) => {
                assert!(e.starts_with("--fastenv "), "{e}");
                for w in words {
                    assert!(e.contains(w), "{e:?} does not name {w:?}");
                }
            }
        }
    }
}

#[test]
fn a_complete_enrollment_pins_the_serving_uid_and_the_receipt_key() {
    let s = setup("ok");
    let e = s.enroll_with(&s.body()).expect("enrolled");
    assert_eq!(
        e.watcher().source().peer(),
        format!("fastenv uid={} at {}", me(), s.socket.display())
    );
}

#[test]
fn a_missing_or_foreign_socket_is_refused_by_name() {
    let s = setup("sock");
    let mut b = s.body();
    b["socket"] = json!(s.dir.path().join("absent.sock"));
    s.refused(&b, &["socket", "absent.sock", "missing"]);

    b["socket"] = json!(s.token);
    s.refused(&b, &["socket", "is not a socket"]);

    b["socket"] = json!("relative.sock");
    s.refused(&b, &["socket must be an absolute path"]);

    // Served by this UID, enrolled as another: a foreign socket.
    let mut b = s.body();
    b["peer_uid"] = json!(me() + 1);
    s.refused(
        &b,
        &[
            "socket",
            "is foreign",
            &format!("served by UID {}", me()),
            &format!("fastenv UID {}", me() + 1),
        ],
    );
}

#[test]
fn a_missing_or_foreign_token_is_refused_by_name() {
    let s = setup("token");
    let mut b = s.body();
    b["token_file"] = json!(s.dir.path().join("no-token"));
    s.refused(&b, &["token_file", "no-token", "missing"]);

    std::fs::set_permissions(&s.token, std::fs::Permissions::from_mode(0o640)).unwrap();
    s.refused(&s.body(), &["token_file", "is foreign", "640"]);
    std::fs::set_permissions(&s.token, std::fs::Permissions::from_mode(0o600)).unwrap();

    let link = s.dir.path().join("token-link");
    std::os::unix::fs::symlink(&s.token, &link).unwrap();
    let mut b = s.body();
    b["token_file"] = json!(link);
    s.refused(&b, &["token_file", "not a regular file"]);

    std::fs::write(&s.token, "\n").unwrap();
    s.refused(&s.body(), &["token_file", "one token line"]);
}

#[test]
fn a_missing_foreign_or_malformed_receipt_key_is_refused_by_name() {
    let s = setup("key");
    let mut b = s.body();
    b["receipt_key_file"] = json!(s.dir.path().join("no-key"));
    s.refused(&b, &["receipt_key_file", "no-key", "missing"]);

    std::fs::set_permissions(&s.key, std::fs::Permissions::from_mode(0o604)).unwrap();
    s.refused(&s.body(), &["receipt_key_file", "is foreign", "604"]);
    std::fs::set_permissions(&s.key, std::fs::Permissions::from_mode(0o600)).unwrap();

    std::fs::write(&s.key, "not a key\n").unwrap();
    s.refused(&s.body(), &["receipt_key_file", "P-256 receipt key"]);
    // The zero scalar is not a key.
    std::fs::write(&s.key, format!("{}\n", "0".repeat(64))).unwrap();
    s.refused(&s.body(), &["receipt_key_file", "P-256 receipt key"]);
}

#[test]
fn an_incomplete_or_unknown_enrollment_field_is_refused_by_name() {
    let s = setup("fields");
    let mut b = s.body();
    b["issuer_id"] = json!("07");
    s.refused(&b, &["issuer_id must be 32 hex digits"]);
    let mut b = s.body();
    b["domain"] = json!("");
    s.refused(&b, &["domain"]);
    let mut b = s.body();
    b["audience"] = json!("a b");
    s.refused(&b, &["audience"]);
    let mut b = s.body();
    b["password"] = json!("x");
    s.refused(&b, &["unknown field"]);
    let mut b = s.body();
    b.as_object_mut().unwrap().remove("token_file");
    s.refused(&b, &["token_file"]);
}

#[test]
fn a_receipt_key_file_round_trips_and_signs_as_the_same_issuer() {
    let signer = ReceiptSigner::generate().unwrap();
    let text = signer.to_key_text();
    assert_eq!(text.len(), 65);
    let again = ReceiptSigner::from_key_text(&text).unwrap();
    assert_eq!(again.public_key(), signer.public_key());
    assert!(ReceiptSigner::from_key_text(text.trim_end()).is_some());
    assert!(ReceiptSigner::from_key_text(&format!("{}\n\n", text.trim_end())).is_none());
}

// ---- one file per workload account (feature `melt-separate-accounts-ccsd-proxy-credentials`)

#[test]
fn a_set_of_account_enrollments_needs_a_distinct_account_uid_and_socket_each() {
    let (a, b) = (setup("acct-a"), setup("acct-b"));
    let with = |s: &Setup, uid: Option<u32>| {
        let mut body = s.body();
        if let Some(u) = uid {
            body["account_uid"] = json!(u);
        }
        s.enroll_with(&body).expect("enrolled")
    };
    // One file per account, each naming its own.
    let set = [with(&a, Some(5101)), with(&b, Some(5102))];
    assert_eq!(set[0].account_uid(), Some(5101));
    check_set(&set).expect("two accounts");
    // One file without account_uid is the one-server model.
    check_set(&[with(&a, None)]).expect("one server");
    // More than one file: each names its account.
    let e = check_set(&[with(&a, Some(5101)), with(&b, None)]).unwrap_err();
    assert!(e.contains("account_uid is required"), "{e}");
    // Two files for one account.
    let e = check_set(&[with(&a, Some(5101)), with(&b, Some(5101))]).unwrap_err();
    assert!(e.contains("account_uid 5101 is also"), "{e}");
    // Two accounts on one server.
    let e = check_set(&[with(&a, Some(5101)), with(&a, Some(5102))]).unwrap_err();
    assert!(e.contains("is also the socket"), "{e}");
    // Root is no workload account.
    let mut body = a.body();
    body["account_uid"] = json!(0);
    a.refused(&body, &["account_uid", "root"]);
}
