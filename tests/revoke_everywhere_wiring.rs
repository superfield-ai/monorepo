//! `revoke-everywhere-wiring`, end to end through the real binary: a
//! throwaway plan store, in-process nodes on loopback ports the OS picked,
//! one node dead. Nothing here touches a real flowd, its sockets, or a real
//! plan store.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use forge_core::revocation_net::Listener;
use forge_flowd::revocation::{handle_request, Authority, Effects};

use crate::support;

const KEY: &[u8] = b"cli-wiring-test-key-0123456789";

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-revwire-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn forgectl(root: &Path, args: &[&str]) -> Output {
    let home = root.join("home");
    let cfg = home.join("config").join("forgectl");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("config.yaml"), "flowd:\n  socket: /dev/null\n").unwrap();
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(root.join("proj.plan"))
        .args(args)
        .current_dir(root)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_DB")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t.t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t.t")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn init_store(root: &Path) -> PathBuf {
    forge_core::Database::new()
        .save(&root.join("proj.plan"))
        .unwrap();
    let key = root.join("key");
    std::fs::write(&key, KEY).unwrap();
    key
}

struct Nothing;
impl Effects for Nothing {
    fn revoke_sessions(&self, _: &str, _: &str) -> Result<u32, String> {
        Ok(0)
    }
    fn cancel_runs(&self, _: &str, _: &str) -> Result<u32, String> {
        Ok(1)
    }
}

fn node(dir: &Path, now: u64) -> (Listener, Arc<Authority<Nothing>>) {
    std::fs::create_dir_all(dir).unwrap();
    let auth = Arc::new(Authority::new(dir.join("state.json"), Nothing));
    let a = auth.clone();
    let l = Listener::spawn(
        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
        KEY.to_vec(),
        Arc::new(move |req| handle_request(&a, req, now)),
    )
    .unwrap();
    (l, auth)
}

fn dead_addr() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap().to_string();
    drop(l);
    a
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn issue(root: &Path, extra: &[&str]) {
    let mut args = vec![
        "node",
        "revoke",
        "issue",
        "--kind",
        "secret",
        "--subject",
        "tok",
        "--target",
        "live",
        "--target",
        "dead",
    ];
    args.extend_from_slice(extra);
    let o = forgectl(root, &args);
    assert!(o.status.success(), "{}", text(&o));
}

#[test]
fn deliver_acks_the_live_node_marks_the_dead_one_unreachable_and_is_not_complete() {
    let root = scratch("deliver");
    let key = init_store(&root);
    let (l, auth) = node(&root.join("live"), 1_000);
    issue(&root, &[]);
    let live = format!("live={}", l.addr());
    let dead = format!("dead={}", dead_addr());
    let key = key.display().to_string();
    let o = forgectl(
        &root,
        &[
            "node",
            "revoke",
            "deliver",
            "rev-1",
            "--addr",
            &live,
            "--addr",
            &dead,
            "--key-file",
            &key,
        ],
    );
    let out = text(&o);
    assert!(
        !o.status.success(),
        "must exit non-zero while incomplete: {out}"
    );
    assert!(out.contains("acknowledged: live"), "{out}");
    assert!(
        out.contains("unreachable (pending, not revoked): dead"),
        "{out}"
    );
    assert!(out.contains("INCOMPLETE"), "{out}");
    assert!(
        auth.check_delivery("secret", "tok", 1).is_err(),
        "live node enforces"
    );
    // The record says the same, with no hand-recorded outcome.
    let st = text(&forgectl(&root, &["node", "revoke", "status", "rev-1"]));
    assert!(
        st.contains("acknowledged: live") && st.contains("dead"),
        "{st}"
    );
    assert!(!st.contains("acknowledged: live, dead"), "{st}");
}

#[test]
fn deliver_is_complete_when_every_node_acknowledges_and_hand_recording_still_works() {
    let root = scratch("complete");
    let key = init_store(&root).display().to_string();
    let (l1, _a1) = node(&root.join("live"), 1_000);
    let (l2, _a2) = node(&root.join("dead"), 1_000);
    issue(&root, &[]);
    let (a1, a2) = (format!("live={}", l1.addr()), format!("dead={}", l2.addr()));
    let o = forgectl(
        &root,
        &[
            "node",
            "revoke",
            "deliver",
            "rev-1",
            "--addr",
            &a1,
            "--addr",
            &a2,
            "--key-file",
            &key,
        ],
    );
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("complete"));
    // The hand-record actions remain: a fresh revocation of another subject.
    let o = forgectl(
        &root,
        &[
            "node",
            "revoke",
            "issue",
            "--kind",
            "secret",
            "--subject",
            "x",
            "--target",
            "n1",
        ],
    );
    assert!(o.status.success(), "{}", text(&o));
    let o = forgectl(
        &root,
        &["node", "revoke", "unreachable", "rev-2", "--node", "n1"],
    );
    assert!(text(&o).contains("Unreachable"), "{}", text(&o));
}

#[test]
fn a_wrong_key_never_produces_an_acknowledgement() {
    let root = scratch("wrongkey");
    let _ = init_store(&root);
    let (l, auth) = node(&root.join("live"), 1_000);
    issue(&root, &[]);
    let bad = root.join("badkey");
    std::fs::write(&bad, b"a-completely-different-key-xyz").unwrap();
    let live = format!("live={}", l.addr());
    let o = forgectl(
        &root,
        &[
            "node",
            "revoke",
            "deliver",
            "rev-1",
            "--addr",
            &live,
            "--key-file",
            &bad.display().to_string(),
        ],
    );
    let out = text(&o);
    assert!(!o.status.success(), "{out}");
    assert!(!out.contains("acknowledged: live"), "{out}");
    assert!(out.contains("failed (not revoked): live"), "{out}");
    auth.check_delivery("secret", "tok", 1).unwrap();
}

#[test]
fn a_lease_is_set_and_renewed_over_the_listener_and_lapses_without_renewal() {
    let root = scratch("lease");
    let key = init_store(&root).display().to_string();
    let (l, auth) = node(&root.join("live"), 1_000);
    let live = format!("live={}", l.addr());
    let set = forgectl(
        &root,
        &[
            "node",
            "revoke",
            "lease",
            "--kind",
            "secret",
            "--subject",
            "hi",
            "--lease-secs",
            "100",
            "--addr",
            &live,
            "--key-file",
            &key,
        ],
    );
    assert!(set.status.success(), "{}", text(&set));
    auth.check_delivery("secret", "hi", 1_099).unwrap();
    assert!(auth.check_delivery("secret", "hi", 1_100).is_err());
    let renew = forgectl(
        &root,
        &[
            "node",
            "revoke",
            "lease",
            "--renew",
            "--kind",
            "secret",
            "--subject",
            "hi",
            "--lease-secs",
            "500",
            "--addr",
            &live,
            "--key-file",
            &key,
        ],
    );
    assert!(renew.status.success(), "{}", text(&renew));
    auth.check_delivery("secret", "hi", 1_499).unwrap();
    assert!(auth.check_delivery("secret", "hi", 1_500).is_err());
}

#[test]
fn a_store_with_no_revocations_behaves_as_before() {
    let root = scratch("none");
    let _ = init_store(&root);
    let o = forgectl(&root, &["node", "revoke", "list"]);
    assert!(o.status.success(), "{}", text(&o));
}
