//! `pairing-and-roster`: `node pair` / `node join` end to end over real
//! loopback sockets, and the two harness properties the feature's test plan
//! names explicitly:
//!
//! - after pairing, a third node learns the newcomer from the roster
//!   without being told (§7's "the roster syncs like any file") — that is
//!   the roster fact spreading, distinct from that node's own
//!   `authorized_keys` picking it up, which still needs that node to run
//!   `node reconcile-keys` itself (see `crate::access`'s module docs);
//! - removing a roster entry causes every node to drop the key on its own
//!   next `reconcile-keys` ("revocation is removing the roster entry"), not
//!   before.
//!
//! Built on `tests/support/multinode.rs` per this feature's handoff: three
//! independent nodes, each with its own key and plan store, `node pair`
//! spawned in the background (it blocks until claimed or its TTL) and
//! `node join` run synchronously against it, with `Node::sync_from` (a
//! `git pull` over a `file://` remote) standing in for the sync this
//! feature does not itself build — the same substitution `claim_ack`'s
//! tests already make for the same reason.

#[path = "support/multinode.rs"]
mod multinode;

use std::io::{BufRead, BufReader};
use std::sync::mpsc;
use std::time::Duration;

/// Read a spawned `node pair`'s stdout on a background thread until it
/// prints the `forgectl node join <addr> --code <code>` line, and hand back
/// `(addr, code)` — parsed off the exact line `node pair` prints, not
/// reconstructed from parts a test already knows, so a change to that
/// wording breaks this test rather than silently testing something else.
///
/// Both pipes are drained on their own threads for the reason
/// `forge_git::run_in_env`'s doc comment gives for doing the same: a child
/// that writes more than a pipe buffer holds would otherwise deadlock
/// against a parent that has not read it yet.
struct PairListener {
    child: std::process::Child,
    stdout_thread: std::thread::JoinHandle<String>,
    stderr_thread: std::thread::JoinHandle<String>,
}

fn spawn_pair(
    node: &multinode::Node,
    ttl_mins: &str,
    authorized_keys: &std::path::Path,
) -> (PairListener, String, String) {
    let mut child = node.forgectl_spawn(&[
        "node",
        "pair",
        "--ttl-mins",
        ttl_mins,
        "--authorized-keys",
        authorized_keys.to_str().expect("utf8 scratch path"),
    ]);
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let (tx, rx) = mpsc::channel();

    let stdout_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut all = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if let Some(rest) = line.trim().strip_prefix("forgectl node join ") {
                let _ = tx.send(rest.to_string());
            }
            all.push_str(&line);
        }
        all
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut all = String::new();
        std::io::Read::read_to_string(&mut reader, &mut all).ok();
        all
    });

    let printed = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("`node pair` must print its join line before this test's own timeout");
    let mut parts = printed.split_whitespace();
    let addr = parts
        .next()
        .expect("the join line names an address")
        .to_string();
    assert_eq!(parts.next(), Some("--code"), "the join line names --code");
    let code = parts
        .next()
        .expect("the join line carries a code")
        .to_string();

    (
        PairListener {
            child,
            stdout_thread,
            stderr_thread,
        },
        addr,
        code,
    )
}

impl PairListener {
    /// Wait for `node pair` to exit (it closes on a successful coded claim —
    /// well before its TTL, in every scenario this test drives) and return
    /// its combined stdout for assertions.
    fn finish(self) -> String {
        let status = self.child.wait_with_output();
        let stdout = self.stdout_thread.join().unwrap_or_default();
        let _stderr = self.stderr_thread.join().unwrap_or_default();
        assert!(
            status.is_ok(),
            "`node pair` must be waitable: {status:?}\nstdout so far:\n{stdout}"
        );
        stdout
    }
}

#[test]
fn a_third_node_learns_the_newcomer_from_the_roster_without_being_told_and_drops_it_on_revocation()
{
    let root = {
        sweep_dead_scratch_dirs_33ae6d5c();
        std::env::temp_dir()
    }
    .join(format!("forgectl-multinode-pairing-{}", std::process::id()));
    let nodes = multinode::build(&root, &["bob", "alice", "carol"]);
    let bob = &nodes[0];
    let alice = &nodes[1];
    let carol = &nodes[2];

    let bob_ak = bob.authorized_keys_path();
    let alice_ak = alice.authorized_keys_path();
    let carol_ak = carol.authorized_keys_path();

    // --- Pair bob and alice over a real loopback socket ---
    let (listener, addr, code) = spawn_pair(bob, "2", &bob_ak);

    let join = alice.forgectl(&[
        "node",
        "join",
        &addr,
        "--code",
        &code,
        "--label",
        "alice",
        "--authorized-keys",
        alice_ak.to_str().unwrap(),
    ]);
    assert!(
        join.status.success(),
        "join failed: {}",
        String::from_utf8_lossy(&join.stderr)
    );
    let join_stdout = String::from_utf8_lossy(&join.stdout);
    assert!(
        join_stdout.contains("Paired with"),
        "join stdout: {join_stdout}"
    );

    let pair_stdout = listener.finish();
    assert!(
        pair_stdout.contains("admitted 1 peer"),
        "pair stdout: {pair_stdout}"
    );

    // Bob's roster and authorized_keys both name alice directly.
    assert!(
        bob.plan_store
            .join("peers")
            .join(format!("{}.yaml", alice.id))
            .is_file(),
        "bob must have committed peers/{}.yaml",
        alice.id
    );
    let bob_ak_text = std::fs::read_to_string(&bob_ak).unwrap();
    assert!(
        bob_ak_text.contains(&format!("--node {}", alice.id)),
        "bob's authorized_keys: {bob_ak_text}"
    );

    // --- Criterion: a third node learns the newcomer without being told ---
    //
    // Carol never runs `pair` or `join` for alice at all — she only pulls
    // bob's plan branch, the harness's stand-in for sync, and reads it back.
    carol
        .sync_from(bob)
        .expect("carol must be able to sync from bob");

    let carol_list = carol.forgectl(&["node", "list"]);
    assert!(carol_list.status.success());
    let carol_list_stdout = String::from_utf8_lossy(&carol_list.stdout);
    assert!(
        carol_list_stdout.contains(&alice.id),
        "carol must have learned alice from the roster via sync alone, got:\n{carol_list_stdout}"
    );

    // Carol reconciles her own authorized_keys off that same roster. This
    // command is itself the second human step the roster fact alone does
    // not save her from: nothing runs it for her (see
    // `crate::access::reconcile`'s doc comment for why "next sync" here
    // means "the next time an operator on this node runs `reconcile-keys`",
    // not an automatic effect of the sync above).
    let carol_reconcile_1 = carol.forgectl(&[
        "node",
        "reconcile-keys",
        "--authorized-keys",
        carol_ak.to_str().unwrap(),
    ]);
    assert!(carol_reconcile_1.status.success());
    let carol_ak_text_1 = std::fs::read_to_string(&carol_ak).unwrap();
    assert!(
        carol_ak_text_1.contains(&format!("--node {}", alice.id)),
        "carol's authorized_keys after learning alice: {carol_ak_text_1}"
    );

    // --- Criterion: removing a roster entry causes every node to drop the key ---
    let remove = bob.forgectl(&[
        "node",
        "remove",
        &alice.id,
        "--authorized-keys",
        bob_ak.to_str().unwrap(),
    ]);
    assert!(
        remove.status.success(),
        "remove failed: {}",
        String::from_utf8_lossy(&remove.stderr)
    );
    assert!(
        !bob.plan_store
            .join("peers")
            .join(format!("{}.yaml", alice.id))
            .exists(),
        "bob's roster entry for alice must be gone"
    );
    let bob_ak_after_revoke = std::fs::read_to_string(&bob_ak).unwrap();
    assert!(
        !bob_ak_after_revoke.contains(&alice.id),
        "bob's own authorized_keys must drop alice's line immediately: {bob_ak_after_revoke}"
    );

    // Carol syncs the revocation the same way she synced the admission —
    // ordinary git pull, nobody told her directly — and reconciling again
    // must drop the line her first reconcile put there.
    carol
        .sync_from(bob)
        .expect("carol must be able to sync the revocation from bob");
    let carol_reconcile_2 = carol.forgectl(&[
        "node",
        "reconcile-keys",
        "--authorized-keys",
        carol_ak.to_str().unwrap(),
    ]);
    assert!(carol_reconcile_2.status.success());
    let carol_ak_text_2 = std::fs::read_to_string(&carol_ak).unwrap();
    assert!(
        !carol_ak_text_2.contains(&alice.id),
        "carol must drop alice's key on her next sync+reconcile after revocation: {carol_ak_text_2}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn joining_with_the_wrong_code_is_refused_and_the_real_code_still_works() {
    let root = {
        sweep_dead_scratch_dirs_33ae6d5c();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-multinode-pairing-wrong-code-{}",
        std::process::id()
    ));
    let nodes = multinode::build(&root, &["bob", "alice"]);
    let bob = &nodes[0];
    let alice = &nodes[1];
    let bob_ak = bob.authorized_keys_path();
    let alice_ak = alice.authorized_keys_path();

    let (listener, addr, real_code) = spawn_pair(bob, "2", &bob_ak);

    // A wrong code (right shape, wrong bytes) must not consume the session's
    // one claim. Flip the first hex character of the secret half, keeping
    // length and shape intact — this is the "well-formed but wrong" guess a
    // naive attacker or a fat-fingered operator would produce.
    let mut chars: Vec<char> = real_code.chars().collect();
    chars[0] = if chars[0] == '0' { '1' } else { '0' };
    let wrong_code: String = chars.into_iter().collect();
    let bad_join = alice.forgectl(&[
        "node",
        "join",
        &addr,
        "--code",
        &wrong_code,
        "--authorized-keys",
        alice_ak.to_str().unwrap(),
    ]);
    assert!(
        !bad_join.status.success(),
        "a wrong code must be refused: {}",
        String::from_utf8_lossy(&bad_join.stdout)
    );

    let good_join = alice.forgectl(&[
        "node",
        "join",
        &addr,
        "--code",
        &real_code,
        "--authorized-keys",
        alice_ak.to_str().unwrap(),
    ]);
    assert!(
        good_join.status.success(),
        "the real code must still work after a wrong guess: {}",
        String::from_utf8_lossy(&good_join.stderr)
    );

    let pair_stdout = listener.finish();
    assert!(pair_stdout.contains("admitted 1 peer"), "{pair_stdout}");

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_33ae6d5c() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
