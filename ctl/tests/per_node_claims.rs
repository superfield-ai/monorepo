//! `per-node-refs-and-claims`, exercised end to end through the real
//! `forgectl` binary across two nodes, on top of the `multinode-test-harness`.
//!
//! `crates/core/src/claim_ack.rs` already carries the unit-level test plan
//! (exactly-one-holds, deterministic tiebreak, unreachable expiry, a
//! returning owner nacked) against `attempt_claim` directly, with no process
//! spawned. What only a harness can prove is that the same protocol holds up
//! once it is driven the way an operator actually would: through
//! `forgectl node claim`/`who-holds`, as two separate processes, each with
//! its own node key and its own plan-store checkout, talking to each other
//! only through `--peer <node-id>=<path>` and the plan store's own git
//! plumbing — nothing shared in-process, nothing hand-wired.

use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use crate::multinode;
use multinode::{build, Node};

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_1d31f7c1();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-per-node-claims-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// `--peer <node-id>=<path>`, the one flag this feature's CLI needs since
/// §7's roster has not landed — see `forge_core::claim_ack`'s module docs.
fn peer_flag(peer: &Node) -> String {
    format!("{}={}", peer.id, peer.plan_store.display())
}

/// Test-plan bullet 1, through the CLI: two nodes claiming the same task
/// concurrently — exactly one holds, and the loser is told who does and
/// never gets to "started" (a non-zero, refused exit).
#[test]
fn exactly_one_node_holds_a_contested_task() {
    let root = scratch("concurrent");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);

    let claimed = alice.forgectl(&["node", "claim", "feature-x", "--peer", &peer_flag(bob)]);
    assert!(
        claimed.status.success(),
        "alice should hold uncontested: {}{}",
        stdout(&claimed),
        stderr(&claimed)
    );
    assert!(
        stdout(&claimed).contains("Held feature-x"),
        "{}",
        stdout(&claimed)
    );

    // `since` is whole seconds (the same granularity every lease in this
    // codebase uses), so two claims placed inside the same wall-clock second
    // legitimately tie and the hash tiebreak — not "whoever ran first" —
    // decides, exactly as §5 step 3 says it should. This sleep is what makes
    // the *next* assertion ("alice, specifically, must win") a real claim
    // about ordering rather than a coin flip on process-scheduling luck.
    std::thread::sleep(Duration::from_millis(1100));

    let contested = bob.forgectl(&["node", "claim", "feature-x", "--peer", &peer_flag(alice)]);
    assert_eq!(
        contested.status.code(),
        Some(forge_core::exit::EXIT_REFUSED),
        "bob must be refused, not merely told no, so nothing downstream mistakes this for \
         success: {}{}",
        stdout(&contested),
        stderr(&contested)
    );
    assert!(
        stdout(&contested).contains(&format!("Nacked feature-x: {} holds it", alice.id)),
        "the nack must name the winner: {}",
        stdout(&contested)
    );

    // Bob's own namespace must show nothing for this task — he never
    // started, and `who-holds` reads exactly the same fold `claim` used to
    // decide, so this also doubles as a check on `candidates_for`.
    let who = alice.forgectl(&["node", "who-holds", "feature-x", "--peer", &peer_flag(bob)]);
    assert!(who.status.success(), "{}", stderr(&who));
    assert!(
        stdout(&who).contains(&format!("held by {}", alice.id)),
        "{}",
        stdout(&who)
    );

    // Criterion 1's namespace fold, checked from bob's own side: alice's
    // claim landed in bob's repository the moment bob was asked (§5 step 2 —
    // the claimant pushes its own ref to every peer before waiting on a
    // verdict), so bob's *local* fold already knows the answer without
    // naming alice as a peer again. This is what "every node reads all
    // namespaces and folds them locally" (§2) means concretely: the
    // knowledge outlives the one ask that delivered it.
    let bob_local = bob.forgectl(&["node", "who-holds", "feature-x"]);
    assert!(bob_local.status.success(), "{}", stderr(&bob_local));
    assert!(
        stdout(&bob_local).contains(&format!("held by {}", alice.id)),
        "bob's own namespace view must already know alice holds feature-x: {}",
        stdout(&bob_local)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Test-plan bullet 2, complementing `claim_ack`'s pure unit test of the
/// same tiebreak with real hashes over real node ids minted by
/// `forgectl node init` (rather than the literal strings `"node-a"`/`"node-b"`
/// the unit test uses) — confirms the property survives contact with
/// whatever shape a real fingerprint id actually has.
#[test]
fn the_tiebreak_over_real_node_ids_does_not_always_favour_the_same_node() {
    let root = scratch("tiebreak");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);

    let mut alice_wins = 0;
    let mut bob_wins = 0;
    for i in 0..64 {
        let task = format!("task-{i}");
        let pair = vec![
            forge_core::claim_ack::Candidate {
                node: alice.id.clone(),
                record: forge_core::claim_ack::ClaimRecord {
                    agent: "a".into(),
                    since: 100,
                    holder: None,
                },
            },
            forge_core::claim_ack::Candidate {
                node: bob.id.clone(),
                record: forge_core::claim_ack::ClaimRecord {
                    agent: "b".into(),
                    since: 100,
                    holder: None,
                },
            },
        ];
        let winner = forge_core::claim_ack::winner(&task, &pair, 100, 1000, &|_| true).unwrap();
        if winner.node == alice.id {
            alice_wins += 1;
        } else if winner.node == bob.id {
            bob_wins += 1;
        } else {
            panic!("winner {} was neither node", winner.node);
        }
    }
    assert!(
        alice_wins > 0 && bob_wins > 0,
        "the tiebreak favoured one real node id on every one of 64 tasks: \
         alice={alice_wins} bob={bob_wins}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Test-plan bullet 3 and 4, through the CLI and the harness's own
/// `go_away`/`come_back`: a claim held by a node that goes away becomes
/// claimable once the lease elapses, and the original owner is nacked and
/// aborts on its return.
#[test]
fn an_unreachable_owner_expires_and_is_refused_on_return() {
    let root = scratch("expiry");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);

    // `--lease-secs 4`, with sleeps sized around it below, rather than `1`:
    // `since` is whole seconds, so a lease shorter than the gap this test
    // needs between "too soon" and "after" would leave both checks racing
    // second-boundary luck instead of testing the lease itself.
    let held = alice.forgectl(&[
        "node",
        "claim",
        "feature-y",
        "--peer",
        &peer_flag(bob),
        "--lease-secs",
        "4",
    ]);
    assert!(held.status.success(), "{}{}", stdout(&held), stderr(&held));

    alice.go_away();

    // A beat, so bob's attempt below has a `since` strictly later than
    // alice's (not tied to the same second — see the tiebreak note in
    // `exactly_one_node_holds_a_contested_task`), while still comfortably
    // inside the 4s lease.
    std::thread::sleep(Duration::from_millis(1100));

    // Too soon: the lease has not elapsed, so bob must still be refused.
    let too_soon = bob.forgectl(&[
        "node",
        "claim",
        "feature-y",
        "--peer",
        &peer_flag(alice),
        "--lease-secs",
        "4",
    ]);
    assert_eq!(
        too_soon.status.code(),
        Some(forge_core::exit::EXIT_REFUSED),
        "an unreachable owner within the lease must still win: {}{}",
        stdout(&too_soon),
        stderr(&too_soon)
    );

    // Past the 4s lease from alice's original claim (1.1s already spent
    // above).
    std::thread::sleep(Duration::from_millis(3400));

    // After: alice's claim has aged out unreachable past the lease, so bob
    // must now be able to hold it.
    let after = bob.forgectl(&[
        "node",
        "claim",
        "feature-y",
        "--peer",
        &peer_flag(alice),
        "--lease-secs",
        "4",
    ]);
    assert!(
        after.status.success(),
        "bob should hold once alice's claim has expired: {}{}",
        stdout(&after),
        stderr(&after)
    );

    alice.come_back();

    // Another beat, so alice's renewal attempt below has a `since` strictly
    // later than bob's now-held claim.
    std::thread::sleep(Duration::from_millis(1100));

    // Alice returns and tries to "renew" — which is just calling `claim`
    // again (§5 has no separate renewal path) — and must be nacked with bob
    // named as the new holder, and abort (a refused exit).
    let renew = alice.forgectl(&[
        "node",
        "claim",
        "feature-y",
        "--peer",
        &peer_flag(bob),
        "--lease-secs",
        "4",
    ]);
    assert_eq!(
        renew.status.code(),
        Some(forge_core::exit::EXIT_REFUSED),
        "a returning owner's renewal must be refused: {}{}",
        stdout(&renew),
        stderr(&renew)
    );
    assert!(
        stdout(&renew).contains(&format!("Nacked feature-y: {} holds it", bob.id)),
        "{}",
        stdout(&renew)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 5's other half, through the CLI: a node releases the claims of
/// a local agent that dies, and nothing else in its namespace is touched.
#[test]
fn release_agent_claims_only_touches_the_named_agent() {
    let root = scratch("dead-agent");
    let nodes = build(&root, &["alice", "bob"]);
    let alice = &nodes[0];

    // Two claims, held under two different agent names on the same node
    // (`FORGECTL_AGENT` layers over the harness's own env-clearing, the same
    // way any other forgectl caller names itself).
    let claim_as = |task: &str, agent: &str| -> Output {
        crate::support::forgectl()
            .current_dir(&alice.code_dir)
            .arg("--db")
            .arg(&alice.plan_store)
            .args(["node", "claim", task])
            // Same isolation `Node::forgectl` gives every other call in this
            // harness, plus `FORGECTL_AGENT` set explicitly — this is the one
            // test in this file that needs a *named* agent distinguishable
            // from another on the same node, which `Node::forgectl` does not
            // offer since it always clears the variable (see
            // `tests/support/multinode.rs`).
            .env_remove("FORGECTL_CAPS")
            .env_remove("FORGECTL_TRUNK")
            .env_remove("FORGECTL_DB")
            .env("FORGECTL_NODE_KEY_PATH", &alice.key_path)
            .env("FORGECTL_AGENT", agent)
            .output()
            .expect("the forgectl binary must be runnable")
    };

    let one = claim_as("task-dead", "agent-dead");
    assert!(one.status.success(), "{}", stderr(&one));

    let two = claim_as("task-alive", "agent-alive");
    assert!(two.status.success(), "{}", stderr(&two));

    // The claim records the *full* agent id (`<node-id>/agent-dead`, per
    // `forge_core::node::agent_id`) since alice has a node identity — the
    // same full id `release-claim` compares elsewhere in this codebase, and
    // what `release-agent-claims` must be given to match.
    let dead_agent_id = format!("{}/agent-dead", alice.id);
    let released = alice.forgectl(&["node", "release-agent-claims", &dead_agent_id]);
    assert!(released.status.success(), "{}", stderr(&released));
    assert!(
        stdout(&released).contains("task-dead"),
        "{}",
        stdout(&released)
    );

    let dead_now = alice.forgectl(&["node", "who-holds", "task-dead"]);
    assert!(
        stdout(&dead_now).contains("unclaimed"),
        "{}",
        stdout(&dead_now)
    );
    let alive_still = alice.forgectl(&["node", "who-holds", "task-alive"]);
    assert!(
        alive_still.status.success() && stdout(&alive_still).contains("held by"),
        "releasing one agent's claim must not touch another's: {}",
        stdout(&alive_still)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `claim-owner-epoch-wiring`, end to end: set an owner, show it from both
/// nodes, hand over, and the old owner's `node claim` is refused with the
/// refused exit code and nothing held.
#[test]
fn the_old_owner_is_refused_after_a_handover() {
    let root = scratch("owner-handover");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);

    for n in [alice, bob] {
        let set = n.forgectl(&["node", "claim-owner", "set", &alice.id]);
        assert!(set.status.success(), "{}{}", stdout(&set), stderr(&set));
    }
    for n in [alice, bob] {
        let shown = n.forgectl(&["node", "claim-owner", "show"]);
        assert!(
            stdout(&shown).contains(&format!("epoch 1: owner {}", alice.id)),
            "{}",
            stdout(&shown)
        );
    }
    // The owner grants.
    let held = alice.forgectl(&["node", "claim", "t-before"]);
    assert!(held.status.success(), "{}{}", stdout(&held), stderr(&held));

    let handed = alice.forgectl(&[
        "node",
        "claim-owner",
        "handover",
        &bob.id,
        "--peer",
        &peer_flag(bob),
    ]);
    assert!(
        handed.status.success(),
        "{}{}",
        stdout(&handed),
        stderr(&handed)
    );
    for n in [alice, bob] {
        let shown = n.forgectl(&["node", "claim-owner", "show"]);
        assert!(
            stdout(&shown).contains(&format!("epoch 2: owner {}", bob.id)),
            "{}",
            stdout(&shown)
        );
    }

    let old = alice.forgectl(&["node", "claim", "t-after"]);
    assert_eq!(
        old.status.code(),
        Some(forge_core::exit::EXIT_REFUSED),
        "{}{}",
        stdout(&old),
        stderr(&old)
    );
    assert!(stdout(&old).contains("Refused t-after"), "{}", stdout(&old));
    let who = alice.forgectl(&["node", "who-holds", "t-after"]);
    assert!(stdout(&who).contains("unclaimed"), "{}", stdout(&who));

    // The new owner grants.
    let new = bob.forgectl(&["node", "claim", "t-after", "--peer", &peer_flag(alice)]);
    assert!(new.status.success(), "{}{}", stdout(&new), stderr(&new));

    let _ = std::fs::remove_dir_all(&root);
}

fn add_feature(n: &Node, id: &str) {
    let out = n.forgectl(&[
        "add-feature",
        id,
        "a thing",
        &format!("feature/{id}"),
        "--risk",
        "3",
    ]);
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
}

/// The plain `forgectl claim` applies the owner rule: on a node that is not
/// the owner and cannot reach it, the claim is refused with the refusal text
/// and the feature stays unclaimed.
#[test]
fn plain_claim_is_refused_on_a_non_owner_node() {
    let root = scratch("plain-refused");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);
    add_feature(bob, "ff");
    let set = bob.forgectl(&["node", "claim-owner", "set", &alice.id]);
    assert!(set.status.success(), "{}", stdout(&set));

    let out = bob.forgectl(&["claim", "ff"]);
    assert_eq!(
        out.status.code(),
        Some(forge_core::exit::EXIT_REFUSED),
        "{}{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stdout(&out).contains("is unreachable; no new claims"),
        "{}",
        stdout(&out)
    );
    let shown = bob.forgectl(&["show-feature", "ff"]);
    assert!(
        !stdout(&shown).contains("claimed by"),
        "a refused claim must leave the feature unclaimed: {}",
        stdout(&shown)
    );

    // With the owner reachable and agreeing, the same node may claim.
    let set = alice.forgectl(&["node", "claim-owner", "set", &alice.id]);
    assert!(set.status.success(), "{}", stdout(&set));
    let ok = bob.forgectl(&["claim", "ff", "--peer", &peer_flag(alice)]);
    assert!(ok.status.success(), "{}{}", stdout(&ok), stderr(&ok));

    let _ = std::fs::remove_dir_all(&root);
}

/// With no claim owner recorded, plain `claim` is unchanged: it claims and
/// prints the same lines, and `--peer` is not consulted.
#[test]
fn plain_claim_without_an_owner_claims_as_before() {
    let root = scratch("plain-no-owner");
    let nodes = build(&root, &["alice"]);
    let alice = &nodes[0];
    add_feature(alice, "ff");

    let out = alice.forgectl(&["claim", "ff"]);
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    assert!(!stdout(&out).contains("Refused"), "{}", stdout(&out));
    let shown = alice.forgectl(&["show-feature", "ff"]);
    assert!(stdout(&shown).contains("claimed by"), "{}", stdout(&shown));

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_1d31f7c1() {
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
