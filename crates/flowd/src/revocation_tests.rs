//! `revoke-everywhere` authority tests: real state files in throwaway
//! directories, fake effects, fake nodes.

use super::*;
use forge_core::revocation as rv;
use std::cell::Cell;
use std::collections::BTreeMap;

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "flowd-rev-{}-{name}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[derive(Default)]
struct Fake {
    sessions: u32,
    runs: u32,
    fail_runs: bool,
    session_calls: Cell<u32>,
}

impl Effects for Fake {
    fn revoke_sessions(&self, _: &str, _: &str) -> Result<u32, String> {
        self.session_calls.set(self.session_calls.get() + 1);
        Ok(self.sessions)
    }
    fn cancel_runs(&self, _: &str, _: &str) -> Result<u32, String> {
        if self.fail_runs {
            Err("supervisor busy".to_string())
        } else {
            Ok(self.runs)
        }
    }
}

fn order(generation: u64, subject: &str) -> Order {
    Order {
        id: format!("rev-{generation}"),
        kind: "secret".to_string(),
        subject: subject.to_string(),
        generation,
        reason: "leak".to_string(),
    }
}

#[test]
fn an_authority_denies_revokes_cancels_and_returns_its_generation() {
    let dir = scratch("apply");
    let a = Authority::new(
        dir.join("state.json"),
        Fake {
            sessions: 3,
            runs: 2,
            ..Fake::default()
        },
    );
    a.check_delivery("secret", "db", 10).unwrap();
    let ack = a.apply(&order(4, "db")).unwrap();
    assert_eq!(ack.applied_generation, 4);
    assert!(ack.denied_new_use);
    assert_eq!((ack.sessions_revoked, ack.runs_cancelled), (3, 2));
    assert!(a.check_delivery("secret", "db", 10).is_err());
    // Another subject is unaffected.
    a.check_delivery("secret", "other", 10).unwrap();
    // Replays are idempotent and an older order never lowers the generation.
    assert_eq!(a.apply(&order(2, "x")).unwrap().applied_generation, 4);
    // The state survives a restart.
    let b = Authority::new(dir.join("state.json"), Fake::default());
    assert!(b.check_delivery("secret", "db", 10).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_effect_is_an_error_not_an_ack_yet_new_use_stays_denied() {
    let dir = scratch("fail");
    let a = Authority::new(
        dir.join("state.json"),
        Fake {
            fail_runs: true,
            ..Fake::default()
        },
    );
    let err = a.apply(&order(1, "db")).unwrap_err();
    assert!(err.contains("cancelling runs failed"), "{err}");
    assert!(a.check_delivery("secret", "db", 1).is_err());
    // The generation was not advanced, so a later ack cannot overstate it.
    let ok = Authority::new(dir.join("state.json"), Fake::default());
    assert_eq!(ok.apply(&order(1, "db")).unwrap().applied_generation, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_lease_refuses_delivery_on_expiry_and_cannot_outlive_a_revocation() {
    let dir = scratch("lease");
    let a = Authority::new(dir.join("state.json"), Fake::default());
    a.grant_lease("secret", "prod-key", 100).unwrap();
    a.check_delivery("secret", "prod-key", 99).unwrap();
    let err = a.check_delivery("secret", "prod-key", 100).unwrap_err();
    assert!(err.contains("lease"), "{err}");
    a.apply(&order(1, "prod-key")).unwrap();
    assert!(a.grant_lease("secret", "prod-key", 9999).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_damaged_state_file_refuses_rather_than_reading_as_nothing_revoked() {
    let dir = scratch("damaged");
    let p = dir.join("state.json");
    // No file: nothing was ever revoked.
    check_delivery(&p, "secret", "db", 1).unwrap();
    std::fs::write(&p, "{ not json").unwrap();
    assert!(check_delivery(&p, "secret", "db", 1).is_err());
    let a = Authority::new(&p, Fake::default());
    assert!(a.apply(&order(1, "db")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Routes by node id: a node maps to a live authority, or is disconnected.
struct Net<'a> {
    nodes: BTreeMap<String, Option<&'a Authority<Fake>>>,
}

impl Transport for Net<'_> {
    fn deliver(&self, node: &str, o: &Order) -> Result<Ack, DeliverError> {
        match self.nodes.get(node) {
            Some(Some(a)) => a.apply(o).map_err(DeliverError::Failed),
            _ => Err(DeliverError::Unreachable("connection refused".to_string())),
        }
    }
}

#[test]
fn two_authorities_and_a_disconnected_third_end_to_end() {
    let dir = scratch("e2e");
    let store = dir.join("proj.plan");
    forge_core::Database::new().save(&store).unwrap();
    let signer = forge_core::node::Signer::default();
    for n in ["n1", "n2", "n3"] {
        forge_core::roster::write_entry(
            &store,
            &forge_core::roster::RosterEntry {
                id: n.to_string(),
                label: String::new(),
                url: "u".to_string(),
                pubkey: "ssh-ed25519 AAAA".to_string(),
            },
            &signer,
            "test: peer",
        )
        .unwrap();
    }
    let mk = |n: &str| {
        Authority::new(
            dir.join(format!("{n}.json")),
            Fake {
                sessions: 1,
                runs: 1,
                ..Fake::default()
            },
        )
    };
    let (a1, a2) = (mk("n1"), mk("n2"));
    let net = Net {
        nodes: BTreeMap::from([
            ("n1".to_string(), Some(&a1)),
            ("n2".to_string(), Some(&a2)),
            ("n3".to_string(), None),
        ]),
    };
    let r = rv::issue(
        &store,
        &rv::IssueSpec {
            kind: "secret",
            subject: "prod-key",
            reason: "leak",
            lease_secs: Some(50),
            extra_targets: &[],
        },
        100,
        &signer,
    )
    .unwrap();
    let rep = rv::fan_out(&store, &r.id, &net, 110, &signer).unwrap();
    assert_eq!(rep.acknowledged, ["n1", "n2"]);
    assert_eq!(rep.unreachable, ["n3"]);
    assert!(!rep.complete());
    assert!(a1.check_delivery("secret", "prod-key", 110).is_err());
    assert!(a2.check_delivery("secret", "prod-key", 110).is_err());
    // Complete only once the third's lease has expired.
    assert!(!rv::report(&store, &r.id, 149).unwrap().complete());
    let late = rv::report(&store, &r.id, 150).unwrap();
    assert!(late.complete());
    assert_eq!(late.lease_expired, ["n3"]);
    let _ = std::fs::remove_dir_all(&dir);
}
