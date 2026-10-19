//! Tests for `revoke-everywhere` against throwaway plan stores and fake nodes.

use super::*;
use crate::executor_trust as et;
use crate::node::Signer;
use crate::plan::test_support::scratch_name;
use crate::Database;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn scratch(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(scratch_name(&format!("forgectl-rev-{name}")));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let store = root.join("proj.plan");
    Database::new().save(&store).unwrap();
    (root, store)
}

fn signer() -> Signer {
    Signer::default()
}

fn enroll(store: &Path, id: &str) {
    crate::roster::write_entry(
        store,
        &crate::roster::RosterEntry {
            id: id.to_string(),
            label: String::new(),
            url: "u".to_string(),
            pubkey: "ssh-ed25519 AAAA".to_string(),
        },
        &signer(),
        "test: add peer",
    )
    .unwrap();
}

fn trust(store: &Path, key: &str) {
    et::trust_executor(
        store,
        "ctl",
        forge_flowd_protocol::TrustedExecutor {
            key_id: key.to_string(),
            public_key: "00".repeat(32),
            allowed_profiles: Vec::new(),
        },
        &signer(),
    )
    .unwrap();
}

/// Fake nodes: each id maps to what delivery does.
#[derive(Default)]
struct Fleet {
    behaviour: BTreeMap<String, Result<Ack, DeliverError>>,
    seen: RefCell<Vec<(String, Order)>>,
}

impl Transport for Fleet {
    fn deliver(&self, node: &str, order: &Order) -> Result<Ack, DeliverError> {
        self.seen
            .borrow_mut()
            .push((node.to_string(), order.clone()));
        self.behaviour
            .get(node)
            .cloned()
            .unwrap_or(Err(DeliverError::Unreachable("no route".to_string())))
    }
}

fn good(generation: u64) -> Result<Ack, DeliverError> {
    Ok(Ack {
        applied_generation: generation,
        denied_new_use: true,
        sessions_revoked: 2,
        runs_cancelled: 1,
    })
}

fn setup(name: &str) -> (PathBuf, PathBuf) {
    let (root, store) = scratch(name);
    for n in ["node-a", "node-b", "node-c"] {
        enroll(&store, n);
    }
    trust(&store, "rk-1");
    (root, store)
}

#[test]
fn id_and_target_set_are_persisted_and_reload() {
    let (root, store) = setup("persist");
    let r = issue(
        &store,
        &IssueSpec {
            kind: KIND_EXECUTOR_KEY,
            subject: "rk-1",
            reason: "leak",
            lease_secs: None,
            extra_targets: &[],
        },
        100,
        &signer(),
    )
    .unwrap();
    assert_eq!(r.id, "rev-1");
    assert_eq!(r.generation, 1);
    let back = read(&store, &r.id).unwrap();
    assert_eq!(back, r);
    let nodes: Vec<_> = back.targets.iter().map(|t| t.node.as_str()).collect();
    assert_eq!(nodes, ["node-a", "node-b", "node-c"]);
    assert!(back.targets.iter().all(|t| t.state == TargetState::Pending));
    // The trust policy itself was revoked through the existing path.
    assert_eq!(et::read_policy(&store).unwrap().unwrap().revoked.len(), 1);
    // A retry does not fork the tracking.
    let again = issue(
        &store,
        &IssueSpec {
            kind: KIND_EXECUTOR_KEY,
            subject: "rk-1",
            reason: "leak",
            lease_secs: None,
            extra_targets: &[],
        },
        200,
        &signer(),
    )
    .unwrap();
    assert_eq!(again.id, r.id);
    assert_eq!(list(&store).unwrap().len(), 1);
    // Nobody to acknowledge is refused, not reported as done.
    let (root2, empty) = scratch("persist-empty");
    assert!(issue(
        &empty,
        &IssueSpec {
            kind: KIND_SECRET,
            subject: "s",
            reason: "",
            lease_secs: None,
            extra_targets: &[]
        },
        1,
        &signer()
    )
    .is_err());
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&root2);
}

#[test]
fn two_acks_and_a_disconnected_third_stay_incomplete_until_it_acks() {
    let (root, store) = setup("incomplete");
    let r = issue(
        &store,
        &IssueSpec {
            kind: KIND_EXECUTOR_KEY,
            subject: "rk-1",
            reason: "x",
            lease_secs: None,
            extra_targets: &[],
        },
        100,
        &signer(),
    )
    .unwrap();
    let mut fleet = Fleet::default();
    fleet.behaviour.insert("node-a".into(), good(1));
    fleet.behaviour.insert("node-b".into(), good(1));
    let rep = fan_out(&store, &r.id, &fleet, 101, &signer()).unwrap();
    assert_eq!(rep.acknowledged, ["node-a", "node-b"]);
    assert_eq!(rep.unreachable, ["node-c"]);
    assert!(rep.failed.is_empty() && rep.pending.is_empty());
    assert!(!rep.complete());

    // Still incomplete later, and node-c is never called revoked.
    let rep = report(&store, &r.id, 10_000).unwrap();
    assert!(!rep.complete());
    assert!(!rep.acknowledged.contains(&"node-c".to_string()));

    // The third node comes back and acknowledges.
    fleet.behaviour.insert("node-c".into(), good(1));
    let rep = fan_out(&store, &r.id, &fleet, 102, &signer()).unwrap();
    assert!(rep.complete());
    assert_eq!(rep.acknowledged.len(), 3);
    // Acknowledged nodes are not asked again.
    let asked_c = fleet
        .seen
        .borrow()
        .iter()
        .filter(|s| s.0 == "node-a")
        .count();
    assert_eq!(asked_c, 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn failed_unreachable_and_short_acks_are_separate_and_never_count() {
    let (root, store) = setup("separate");
    let r = issue(
        &store,
        &IssueSpec {
            kind: KIND_GRANT,
            subject: "g1",
            reason: "x",
            lease_secs: None,
            extra_targets: &[],
        },
        100,
        &signer(),
    )
    .unwrap();
    let mut fleet = Fleet::default();
    fleet
        .behaviour
        .insert("node-a".into(), Err(DeliverError::Failed("disk".into())));
    // node-b acks an older generation: not acceptable.
    fleet.behaviour.insert("node-b".into(), good(0));
    let rep = fan_out(&store, &r.id, &fleet, 101, &signer()).unwrap();
    assert_eq!(rep.failed, ["node-a", "node-b"]);
    assert_eq!(rep.unreachable, ["node-c"]);
    assert!(rep.acknowledged.is_empty());
    assert!(!rep.complete());
    // An ack that did not deny new use is refused too.
    let mut bad = good(1).unwrap();
    bad.denied_new_use = false;
    let st = record_outcome(&store, &r.id, "node-a", Outcome::Acked(bad), &signer()).unwrap();
    assert_eq!(st, TargetState::Failed);
    // Someone who is not a target cannot acknowledge.
    assert!(record_outcome(
        &store,
        &r.id,
        "stranger",
        Outcome::Acked(good(1).unwrap()),
        &signer()
    )
    .is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_expired_lease_contains_the_node_but_is_not_an_ack() {
    let (root, store) = setup("lease");
    let r = issue(
        &store,
        &IssueSpec {
            kind: KIND_SECRET,
            subject: "db-pass",
            reason: "x",
            lease_secs: Some(60),
            extra_targets: &[],
        },
        100,
        &signer(),
    )
    .unwrap();
    let mut fleet = Fleet::default();
    fleet.behaviour.insert("node-a".into(), good(1));
    fleet.behaviour.insert("node-b".into(), good(1));
    let rep = fan_out(&store, &r.id, &fleet, 120, &signer()).unwrap();
    assert!(!rep.complete());
    assert_eq!(rep.unreachable, ["node-c"]);
    // Before expiry still incomplete; at expiry it is contained, not acked.
    assert!(!report(&store, &r.id, 159).unwrap().complete());
    let rep = report(&store, &r.id, 160).unwrap();
    assert!(rep.complete());
    assert_eq!(rep.lease_expired, ["node-c"]);
    assert!(!rep.acknowledged.contains(&"node-c".to_string()));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_new_node_installs_the_latest_generation_before_material() {
    let (root, store) = setup("install");
    issue(
        &store,
        &IssueSpec {
            kind: KIND_GRANT,
            subject: "g1",
            reason: "x",
            lease_secs: None,
            extra_targets: &[],
        },
        100,
        &signer(),
    )
    .unwrap();
    issue(
        &store,
        &IssueSpec {
            kind: KIND_GRANT,
            subject: "g2",
            reason: "x",
            lease_secs: None,
            extra_targets: &[],
        },
        101,
        &signer(),
    )
    .unwrap();
    assert_eq!(latest_generation(&store).unwrap(), 2);
    enroll(&store, "node-new");
    let err = material_gate(&store, "node-new", KIND_GRANT, "g3").unwrap_err();
    assert!(err.contains("install the latest generation"), "{err}");
    assert_eq!(install_latest(&store, "node-new", &signer()).unwrap(), 2);
    material_gate(&store, "node-new", KIND_GRANT, "g3").unwrap();
    // A revoked subject is still refused after installing.
    assert!(material_gate(&store, "node-new", KIND_GRANT, "g1").is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_re_enrolled_node_cannot_resurrect_a_revoked_key() {
    let (root, store) = setup("resurrect");
    issue(
        &store,
        &IssueSpec {
            kind: KIND_EXECUTOR_KEY,
            subject: "rk-1",
            reason: "x",
            lease_secs: None,
            extra_targets: &[],
        },
        100,
        &signer(),
    )
    .unwrap();
    // The node leaves the roster and enrolls again claiming the same key.
    crate::roster::remove_entry(&store, "node-a", &signer(), "test: drop").unwrap();
    enroll(&store, "node-a");
    assert!(et::record_node(&store, "node-a", vec!["rk-1".into()], 2, "", &signer()).is_err());
    assert!(trust_again(&store).is_err());
    // A fresh key is fine.
    let g2 = et::policy_commit_for_generation(&store, 2)
        .unwrap()
        .unwrap();
    et::record_node(&store, "node-a", vec!["rk-2".into()], 2, &g2, &signer()).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

fn trust_again(store: &Path) -> Result<et::TrustPolicy, String> {
    et::trust_executor(
        store,
        "ctl",
        forge_flowd_protocol::TrustedExecutor {
            key_id: "rk-1".to_string(),
            public_key: "00".repeat(32),
            allowed_profiles: Vec::new(),
        },
        &signer(),
    )
}

#[test]
fn a_store_with_no_revocations_behaves_as_before() {
    let (root, store) = scratch("none");
    assert!(list(&store).unwrap().is_empty());
    assert_eq!(latest_generation(&store).unwrap(), 0);
    material_gate(&store, "any", KIND_GRANT, "g").unwrap();
    et::record_node(&store, "n", vec!["rk".into()], 0, "", &signer()).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_record_written_without_the_new_optional_fields_still_loads() {
    let (root, store) = scratch("legacy");
    let dir = store.join(REVOCATION_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("rev-1.yaml"),
        "id: rev-1\nkind: grant\nsubject: g\nissued_at: 5\ngeneration: 1\ntargets:\n  - node: n1\n",
    )
    .unwrap();
    let r = read(&store, "rev-1").unwrap();
    assert_eq!(r.targets[0].state, TargetState::Pending);
    assert!(!report(&store, "rev-1", 9).unwrap().complete());
    // A damaged record is an error, not an absence.
    std::fs::write(dir.join("rev-2.yaml"), "id: [").unwrap();
    assert!(list(&store).is_err());
    assert!(is_revoked(&store, KIND_GRANT, "g").is_err());
    let _ = std::fs::remove_dir_all(&root);
}
