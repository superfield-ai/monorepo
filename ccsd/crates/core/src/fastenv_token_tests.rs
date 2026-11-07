//! The watcher token after start (`crate::fastenv_token`, feature
//! `ccsd-refreshes-fastenv-token-end-to-end`).
//!
//! REAL: a `fastenv::wire_server::Server` in this process on a real journal,
//! serving its real Unix socket behind the real socket grant gate, and
//! tokens issued by fastenv's own operator path (`watcher_token::issue`) to
//! real processes: this one, or a `sleep` child. Real files with real owners
//! and modes. FIXTURE: fastenv's cgroup host is its fixture host, and the
//! scope check's crafted claims are hand-written JSON. Advisory, development
//! host. The shipped `ccsd` against fastenv in its own process is
//! `tests/fastenv_token_refresh.rs`.

use std::collections::BTreeSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use fastenv::activation::{ActivationConfig, Enrollment as FastenvEnrollment};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::watcher_token::{self, IssueRequest};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

use super::*;
use crate::binding::ReceiptSigner;

const WATCHER: &str = "ccsd-watcher";

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

// ---- the scope check, on crafted claims ---------------------------------------

/// A token in fastenv's wire form whose claims are `claims`. The MAC is
/// zeros: ccsd never verifies it.
fn crafted(claims: &Value) -> String {
    format!(
        "fgt1.gen.{}.{}",
        hex::encode(claims.to_string()),
        "00".repeat(32)
    )
}

fn claims(grant: Value) -> Value {
    json!({
        "v": 1, "tid": "t", "aud_service": "fastenv", "aud_principal": WATCHER,
        "svc_gen": "gen", "incarnation": "", "job": WATCHER, "ancestors": [],
        "grant": grant, "iat_ms": 1, "exp_ms": 2_000,
    })
}

fn watcher_grant() -> Value {
    json!({
        "ops": WATCHER_OPS, "deployments": [], "services": [], "images": [],
        "endpoints": [], "mounts": [], "tiers": [], "profiles": [],
        "ceilings": {}, "mutation_budget": null, "delegate": false,
    })
}

fn wider(c: &Value, what: &str) {
    match read_claims(&crafted(c)) {
        Err(ClaimsFault::Wider(w)) => assert!(w.contains(what), "{w:?} does not name {what:?}"),
        other => panic!("{c} was not refused as wider: {other:?}"),
    }
}

#[test]
fn a_token_that_grants_more_than_the_three_ops_is_refused_by_name() {
    let ok = read_claims(&crafted(&claims(watcher_grant()))).expect("the watcher grant");
    assert_eq!(ok.exp_ms, 2_000);
    assert_eq!(
        ok.ops,
        WATCHER_OPS
            .iter()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>()
    );

    let mut g = watcher_grant();
    g["ops"] = json!(["attest", "exec"]);
    wider(&claims(g), "\"exec\"");
    for f in [
        "deployments",
        "services",
        "images",
        "endpoints",
        "mounts",
        "tiers",
        "profiles",
    ] {
        let mut g = watcher_grant();
        g[f] = json!(["x"]);
        wider(&claims(g), f);
    }
    let mut g = watcher_grant();
    g["ceilings"] = json!({"cpus": 1});
    wider(&claims(g), "ceilings");
    let mut g = watcher_grant();
    g["delegate"] = json!(true);
    wider(&claims(g), "delegation");
    let mut g = watcher_grant();
    g["launch_anything"] = json!(true);
    wider(&claims(g), "unknown field");
    let mut c = claims(watcher_grant());
    c["incarnation"] = json!("00000000-0000-4000-8000-000000000001");
    wider(&c, "sandbox caller");

    // Not a fastenv token, or claims ccsd cannot read: never used.
    for t in [
        "a-token".to_owned(),
        "fgt1.gen.zz.00".to_owned(),
        format!(
            "fgt2.gen.{}.00",
            hex::encode(claims(watcher_grant()).to_string())
        ),
        crafted(&json!({"grant": watcher_grant()})),
        crafted(&claims(json!({"ops": []}))),
    ] {
        assert_eq!(read_claims(&t), Err(ClaimsFault::Unreadable), "{t}");
    }
}

// ---- the reread, against a real fastenv server --------------------------------

struct Rig {
    dir: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    sock: PathBuf,
    token_file: PathBuf,
    source: FastenvSource,
    lines: Arc<Mutex<Vec<String>>>,
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("ccsd-ft-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn rig(tag: &str) -> Rig {
    let dir = private_dir(tag);
    let signer = ReceiptSigner::generate().unwrap();
    let host = fixture::Host::new(&dir.path().join("host")).unwrap();
    let job = dir.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        dir.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    cfg.activation = Some(ActivationConfig {
        enrollment: FastenvEnrollment {
            issuer_id: [7; 16],
            key_epoch: 3,
            audience: "fastenv-dom".into(),
            domain: "dom".into(),
            public_key: signer.public_key(),
        },
        policy_epoch: 1,
        slots: vec![],
        resources: Default::default(),
        prepare_ttl_ms: 60_000,
    });
    let server = wire_server::Server::open(
        cfg,
        Arc::new(PlainHold {
            dir: job,
            defeat: None,
        }),
        Box::new(host.probe()),
    )
    .unwrap();
    let sock = dir.path().join("v1.sock");
    let listener = fastenv::service::bind(&sock).unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });
    let token_file = dir.path().join("fastenv.token");
    let source = FastenvSource::without_token(sock.clone(), crate::runtime::system_clock());
    Rig {
        dir,
        server,
        sock,
        token_file,
        source,
        lines: Arc::new(Mutex::new(Vec::new())),
    }
}

/// A process of this UID that is not this one.
fn other_process() -> Child {
    Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

impl Rig {
    fn issue(&self, pid: u32, ops: &[&str]) -> watcher_token::IssuedToken {
        let req = IssueRequest {
            principal: WATCHER.into(),
            pid,
            ops: ops.iter().map(|s| s.to_string()).collect(),
            ttl_secs: Some(120),
        };
        watcher_token::issue(&self.server, &BTreeSet::from([WATCHER.to_owned()]), &req)
            .expect("issued")
    }

    /// Writes `token` to the token file as the operator's command does.
    fn write(&self, token: &str) {
        watcher_token::write_token_file(
            &self.token_file,
            &fastenv::socket_grant::Token::from_wire(token),
        )
        .unwrap();
    }

    fn file(&self) -> TokenFile {
        TokenFile::new(
            self.token_file.clone(),
            16 * 1024,
            format!("fastenv uid={} at {}", me(), self.sock.display()),
            None,
            None,
            None,
        )
    }

    fn tick(&self, f: &mut TokenFile) -> Reread {
        let sink = Arc::clone(&self.lines);
        f.tick(&self.source, now_ms(), &move |l: &str| {
            sink.lock().unwrap().push(l.to_owned())
        })
    }

    /// Whether the source's current token reads fastenv.
    fn reads(&self) -> bool {
        crate::binding::LifecycleSource::snapshot(&self.source).is_ok()
    }
}

#[test]
fn a_token_issued_to_this_process_after_start_is_adopted_on_the_next_reread() {
    let r = rig("adopt");
    let mut f = r.file();
    // Before the operator writes anything, nothing is read and nothing sent.
    assert_eq!(r.tick(&mut f), Reread::Unchanged);
    assert!(!r.source.has_token());
    assert!(!r.reads());

    let t = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(t.token.expose());
    assert_eq!(
        r.tick(&mut f),
        Reread::Adopted {
            exp_ms: t.expires_ms
        }
    );
    assert!(r.reads(), "the adopted token reads fastenv");
    assert_eq!(f.current_exp_ms(), Some(t.expires_ms));
    // The same file is judged once.
    assert_eq!(r.tick(&mut f), Reread::Unchanged);

    // The operator issues again before the first ends: the next one is adopted.
    let t2 = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(t2.token.expose());
    assert_eq!(
        r.tick(&mut f),
        Reread::Adopted {
            exp_ms: t2.expires_ms
        }
    );
    assert!(r.reads());
    let log = r.lines.lock().unwrap().join("\n");
    assert_eq!(
        log.matches("adopted the new watcher token").count(),
        2,
        "{log}"
    );
    assert!(!log.contains(t.token.expose()), "a token was logged: {log}");
    assert!(
        !log.contains(t2.token.expose()),
        "a token was logged: {log}"
    );
}

/// A rename over `token_file` updates the replaced file's ctime a moment
/// before the path shows the new file, so a reread can see the old token
/// under a new file identity (`ccsd-fastenv-token-refresh-fails-on-main`).
/// Changing only the ctime, as that race does, must not adopt the same token
/// again. Defeat run: drop the digest check in `TokenFile::reread` and the
/// second tick adopts and logs the same token twice.
#[test]
fn the_same_token_under_a_new_file_identity_is_not_adopted_again() {
    let r = rig("same");
    let mut f = r.file();
    let t = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(t.token.expose());
    assert!(matches!(r.tick(&mut f), Reread::Adopted { .. }));

    let before = std::fs::symlink_metadata(&r.token_file).unwrap();
    let mut after = before.clone();
    while after.ctime_nsec() == before.ctime_nsec() && after.ctime() == before.ctime() {
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::set_permissions(&r.token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        after = std::fs::symlink_metadata(&r.token_file).unwrap();
    }
    assert_eq!(after.ino(), before.ino(), "the same file, a new ctime");
    assert_eq!(r.tick(&mut f), Reread::Unchanged);
    let log = r.lines.lock().unwrap().join("\n");
    assert_eq!(
        log.matches("adopted the new watcher token").count(),
        1,
        "{log}"
    );

    // A new token is still adopted.
    let t2 = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(t2.token.expose());
    assert_eq!(
        r.tick(&mut f),
        Reread::Adopted {
            exp_ms: t2.expires_ms
        }
    );
}

/// fastenv that does not answer judges nothing, so ccsd presents the new
/// token again on the next reread (`ccsd-fastenv-token-refresh-still-fails-one-in-three`).
/// First the socket is gone, so the connection is refused. Then a listener
/// that never replies holds the path, so the probe times out after
/// `CALL_TIMEOUT`. Each leaves the current token in place and logs one line.
/// When fastenv serves again the new token is adopted. Defeat run: judge the
/// token before the probe answers, as before, and it is never adopted.
#[test]
fn a_token_fastenv_did_not_answer_for_is_presented_again_and_adopted() {
    let r = rig("unanswered");
    let mut f = r.file();
    let first = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(first.token.expose());
    assert!(matches!(r.tick(&mut f), Reread::Adopted { .. }));

    let next = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(next.token.expose());
    let away = r.sock.with_extension("away");
    std::fs::rename(&r.sock, &away).unwrap();
    // The socket refuses the connection.
    assert_eq!(r.tick(&mut f), Reread::Unanswered);
    assert_eq!(r.tick(&mut f), Reread::Unanswered);
    // A listener that never replies: the probe times out.
    let silent = std::os::unix::net::UnixListener::bind(&r.sock).unwrap();
    let began = std::time::Instant::now();
    assert_eq!(r.tick(&mut f), Reread::Unanswered);
    assert!(
        began.elapsed() >= crate::fastenv_source::CALL_TIMEOUT,
        "the probe returned in {:?}, before the call timeout",
        began.elapsed()
    );
    assert_eq!(f.current_exp_ms(), Some(first.expires_ms));
    drop(silent);
    std::fs::remove_file(&r.sock).unwrap();
    std::fs::rename(&away, &r.sock).unwrap();

    assert_eq!(
        r.tick(&mut f),
        Reread::Adopted {
            exp_ms: next.expires_ms
        }
    );
    assert!(r.reads(), "the new token reads fastenv");
    assert_eq!(r.tick(&mut f), Reread::Unchanged);
    let log = r.lines.lock().unwrap().join("\n");
    assert_eq!(log.matches("fastenv did not answer").count(), 1, "{log}");
    assert_eq!(
        log.matches("adopted the new watcher token").count(),
        2,
        "{log}"
    );
    assert!(!log.contains("refused"), "{log}");
}

#[test]
fn a_token_issued_to_another_process_is_refused_and_the_current_one_kept() {
    let r = rig("other");
    let mut f = r.file();
    let mine = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(mine.token.expose());
    assert!(matches!(r.tick(&mut f), Reread::Adopted { .. }));

    // A token fastenv issued to another process of this UID, written where
    // ccsd reads. ccsd presents it once, fastenv refuses it, ccsd keeps its
    // own. (Issuing it replaced the principal's enrollment in fastenv, so
    // ccsd's own token is refused from now on too: the watcher reads nothing
    // until the operator issues to ccsd's pid again.)
    let mut child = other_process();
    let theirs = r.issue(child.id(), &WATCHER_OPS);
    r.write(theirs.token.expose());
    match r.tick(&mut f) {
        Reread::Refused(why) => assert!(
            why.contains("fastenv refused it") && why.contains("another process"),
            "{why}"
        ),
        other => panic!("a token issued to another process was {other:?}"),
    }
    assert_eq!(
        f.current_exp_ms(),
        Some(mine.expires_ms),
        "the current token was replaced"
    );
    assert!(
        !r.reads(),
        "fastenv still admits ccsd's replaced enrollment"
    );
    // Judged once: the next tick does not present it again.
    assert_eq!(r.tick(&mut f), Reread::Unchanged);

    // The operator issues to ccsd's pid again: adopted.
    let again = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(again.token.expose());
    assert!(matches!(r.tick(&mut f), Reread::Adopted { .. }));
    assert!(r.reads());
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn a_foreign_file_or_a_wider_token_is_refused_unsent_and_the_current_one_kept() {
    let r = rig("foreign");
    let mut f = r.file();
    let mine = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(mine.token.expose());
    assert!(matches!(r.tick(&mut f), Reread::Adopted { .. }));

    // Readable by others: foreign, as at start.
    let next = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(next.token.expose());
    std::fs::set_permissions(&r.token_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    match r.tick(&mut f) {
        Reread::Refused(why) => assert!(why.contains("is foreign"), "{why}"),
        other => panic!("a foreign file was {other:?}"),
    }
    // A symlink is refused.
    std::fs::remove_file(&r.token_file).unwrap();
    let real = r.dir.path().join("elsewhere");
    std::fs::write(&real, format!("{}\n", next.token.expose())).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&real, &r.token_file).unwrap();
    match r.tick(&mut f) {
        Reread::Refused(why) => assert!(why.contains("not a regular file"), "{why}"),
        other => panic!("a symlink was {other:?}"),
    }
    std::fs::remove_file(&r.token_file).unwrap();
    // A token whose claims grant an op beyond the three. It is refused before
    // it is sent anywhere.
    let crafted_wider = {
        let mut g = watcher_grant();
        g["ops"] = json!(["attest", "operation"]);
        let mut c = claims(g);
        c["exp_ms"] = json!(now_ms() + 60_000);
        crafted(&c)
    };
    r.write(&crafted_wider);
    match r.tick(&mut f) {
        Reread::Refused(why) => assert!(why.contains("\"operation\""), "{why}"),
        other => panic!("a wider token was {other:?}"),
    }
    // An ended token is never adopted.
    let mut c = claims(watcher_grant());
    c["exp_ms"] = json!(1);
    r.write(&crafted(&c));
    match r.tick(&mut f) {
        Reread::Refused(why) => assert!(why.contains("already ended"), "{why}"),
        other => panic!("an ended token was {other:?}"),
    }
    assert_eq!(f.current_exp_ms(), Some(mine.expires_ms));
    assert!(r.reads(), "ccsd's own token was dropped");
    let log = r.lines.lock().unwrap().join("\n");
    assert_eq!(log.matches("the current token is kept").count(), 4, "{log}");
}

/// fastenv's own wider token, issued with its scope check turned off
/// (`watcher_token::Defeat::SkipScopeCheck`, debug builds only): ccsd
/// refuses it by its claims before it presents it.
#[cfg(debug_assertions)]
#[test]
fn a_wider_token_fastenv_issued_with_its_scope_check_off_is_refused_by_ccsd() {
    let r = rig("wider");
    let mut f = r.file();
    let req = IssueRequest {
        principal: WATCHER.into(),
        pid: std::process::id(),
        ops: vec!["attest".into(), "operation".into()],
        ttl_secs: Some(120),
    };
    let t = watcher_token::issue_with_defeat(
        &r.server,
        &BTreeSet::from([WATCHER.to_owned()]),
        &req,
        watcher_token::Defeat::SkipScopeCheck,
    )
    .expect("issued with the defeat");
    r.write(t.token.expose());
    match r.tick(&mut f) {
        Reread::Refused(why) => assert!(why.contains("\"operation\""), "{why}"),
        other => panic!("fastenv's wider token was {other:?}"),
    }
    assert!(!r.source.has_token());
}

#[test]
fn ended_is_logged_once_when_no_newer_token_comes() {
    let r = rig("ended");
    let mut f = r.file();
    let t = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(t.token.expose());
    assert!(matches!(r.tick(&mut f), Reread::Adopted { .. }));
    let sink = Arc::clone(&r.lines);
    let log = move |l: &str| sink.lock().unwrap().push(l.to_owned());
    for _ in 0..3 {
        assert_eq!(f.tick(&r.source, t.expires_ms + 1, &log), Reread::Unchanged);
    }
    let lines = r.lines.lock().unwrap().join("\n");
    assert_eq!(
        lines.matches("the watcher token ended").count(),
        1,
        "{lines}"
    );
}

// ---- enrollment ----------------------------------------------------------------

fn enrollment_file(r: &Rig, key: &Path) -> PathBuf {
    let f = r.dir.path().join("fastenv.json");
    std::fs::write(
        &f,
        json!({
            "socket": r.sock,
            "peer_uid": me(),
            "token_file": r.token_file,
            "receipt_key_file": key,
            "domain": "dom",
            "audience": "fastenv-dom",
            "issuer_id": "07070707070707070707070707070707",
            "key_epoch": 3,
        })
        .to_string(),
    )
    .unwrap();
    f
}

#[test]
fn at_start_a_wider_token_is_refused_by_name_and_a_placeholder_gives_no_token() {
    let r = rig("start");
    let key = r.dir.path().join("receipt.key");
    std::fs::write(&key, ReceiptSigner::generate().unwrap().to_key_text()).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let file = enrollment_file(&r, &key);

    let mut g = watcher_grant();
    g["delegate"] = json!(true);
    r.write(&crafted(&claims(g)));
    match crate::fastenv_watch::enroll(&file, crate::runtime::system_clock()) {
        Ok(_) => panic!("a delegable token was enrolled"),
        Err(e) => assert!(
            e.contains("token_file") && e.contains("is refused") && e.contains("delegation"),
            "{e}"
        ),
    }

    // A placeholder written before ccsd's pid was known: enrolled with no
    // token, so the watcher sends nothing until a token is adopted.
    r.write("placeholder");
    let e = crate::fastenv_watch::enroll(&file, crate::runtime::system_clock()).expect("enrolled");
    assert!(!e.has_token());

    // A real token for this process: enrolled with it.
    let t = r.issue(std::process::id(), &WATCHER_OPS);
    r.write(t.token.expose());
    let e = crate::fastenv_watch::enroll(&file, crate::runtime::system_clock()).expect("enrolled");
    assert!(e.has_token());
}
