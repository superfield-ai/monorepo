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

// ---- revoke-everywhere-wiring: production effects, listener, leases ----

mod wiring {
    use super::*;
    use forge_core::revocation_net::{Listener, NetTransport, Reply, Request};
    use std::sync::Mutex;

    const KEY: &[u8] = b"wiring-test-key-0123456789";

    /// Effects over a private registry; the stopper records what it was
    /// asked to stop instead of touching docker.
    fn prod(runs: &Arc<LiveRuns>, stopped: &Arc<Mutex<Vec<String>>>) -> ProdEffects {
        let s = stopped.clone();
        ProdEffects::new(None).with_runs(
            runs.clone(),
            Box::new(move |id| {
                s.lock().unwrap().push(id.to_string());
                Ok(1)
            }),
        )
    }

    #[test]
    fn only_the_runs_holding_the_revoked_secret_are_cancelled() {
        let dir = scratch("cancel");
        let runs = Arc::new(LiveRuns::default());
        let stopped = Arc::new(Mutex::new(Vec::new()));
        let _a = runs.register("run-a", &["tok".to_string()]);
        let _b = runs.register("run-b", &["other".to_string()]);
        let auth = Authority::new(dir.join("state.json"), prod(&runs, &stopped));
        let ack = auth.apply(&order(1, "tok")).unwrap();
        assert_eq!(ack.runs_cancelled, 1);
        assert_eq!(*stopped.lock().unwrap(), vec!["run-a".to_string()]);
        assert!(runs.ids().contains(&"run-b".to_string()));
        assert!(!_b.is_cancelled());
        assert!(_a.is_cancelled());
        drop(_a);
        assert_eq!(runs.ids(), vec!["run-b".to_string()]);
    }

    #[test]
    fn a_run_that_cannot_be_stopped_is_an_error_and_the_generation_is_not_advanced() {
        let dir = scratch("cancel-fail");
        let runs = Arc::new(LiveRuns::default());
        let _a = runs.register("run-a", &["tok".to_string()]);
        let bad = ProdEffects::new(None)
            .with_runs(runs.clone(), Box::new(|_| Err("docker down".to_string())));
        let auth = Authority::new(dir.join("state.json"), bad);
        let err = auth.apply(&order(7, "tok")).unwrap_err();
        assert!(err.contains("cancelling runs failed"), "{err}");
        // Through the transport the coordinator records failed, never acked.
        assert!(matches!(
            Transport::deliver(&auth, "n", &order(7, "tok")),
            Err(DeliverError::Failed(_))
        ));
        // Generation 7 was never persisted: a later healthy apply of an
        // older order reports its own generation, not 7.
        let ok = Authority::new(dir.join("state.json"), Fake::default());
        assert_eq!(ok.apply(&order(1, "tok")).unwrap().applied_generation, 1);
    }

    fn durable() -> Arc<forge_flowd_proto_grpc::DurableStore> {
        Arc::new(
            forge_flowd_proto_grpc::DurableStore::new_in_memory(
                "rev-wiring",
                forge_flowd_proto_grpc::DurableConfig::default(),
            )
            .unwrap(),
        )
    }

    fn live(store: &forge_flowd_proto_grpc::DurableStore, id: &str) -> bool {
        store.get_session(id).unwrap().unwrap().revoked_at.is_none()
    }

    #[test]
    fn bound_sessions_are_revoked_through_the_durable_path_and_counted() {
        let dir = scratch("sessions");
        let store = durable();
        for id in ["s1", "s2", "s3"] {
            store
                .register_simple_session(&format!("tok-{id}"), id, vec![], u64::MAX / 2)
                .unwrap();
        }
        store.bind_session_subject("s1", "secret/db").unwrap();
        store.bind_session_subject("s2", "secret/db").unwrap();
        store.bind_session_subject("s3", "secret/other").unwrap();
        let eff = ProdEffects::new(Some(store.clone()));
        let auth = Authority::new(dir.join("state.json"), eff);
        let ack = auth.apply(&order(1, "db")).unwrap();
        assert_eq!(ack.sessions_revoked, 2);
        assert!(!live(&store, "s1") && !live(&store, "s2"));
        assert!(live(&store, "s3"), "a session bound to another subject");
    }

    #[test]
    fn no_binding_means_zero_because_none_was_found() {
        let dir = scratch("nobind");
        let store = durable();
        store
            .register_simple_session("t", "s1", vec![], u64::MAX / 2)
            .unwrap();
        let eff = ProdEffects::new(Some(store.clone()));
        assert_eq!(eff.revoke_sessions("secret", "db"), Ok(0));
        assert!(live(&store, "s1"), "an unbound session must not be touched");
        let _ = dir;
    }

    #[test]
    fn a_failed_session_revoke_is_an_error_and_the_generation_is_not_advanced() {
        let dir = scratch("sess-fail");
        let store = durable();
        store
            .register_simple_session("t", "s1", vec![], u64::MAX / 2)
            .unwrap();
        store.bind_session_subject("s1", "secret/db").unwrap();
        // Break the durable path: the session record can no longer be written.
        let sessions = store.storage_dir().join("sessions");
        std::fs::remove_dir_all(&sessions).unwrap();
        std::fs::write(&sessions, "not a directory").unwrap();
        let auth = Authority::new(dir.join("state.json"), ProdEffects::new(Some(store)));
        let err = auth.apply(&order(9, "db")).unwrap_err();
        assert!(err.contains("revoking sessions failed"), "{err}");
        let ok = Authority::new(dir.join("state.json"), Fake::default());
        assert_eq!(ok.apply(&order(1, "db")).unwrap().applied_generation, 1);
    }

    fn serve_authority<E: Effects + Send + Sync + 'static>(
        dir: &Path,
        eff: E,
        key: &[u8],
    ) -> (Listener, Arc<Authority<E>>) {
        let auth = Arc::new(Authority::new(dir.join("state.json"), eff));
        let a = auth.clone();
        let l = Listener::spawn(
            std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
            key.to_vec(),
            Arc::new(move |req| handle_request(&a, req, 1_000)),
        )
        .unwrap();
        (l, auth)
    }

    fn net(l: &Listener, key: &[u8]) -> NetTransport {
        NetTransport::new(
            BTreeMap::from([("n".to_string(), l.addr().to_string())]),
            key.to_vec(),
        )
    }

    struct Failing;
    impl Effects for Failing {
        fn revoke_sessions(&self, _: &str, _: &str) -> Result<u32, String> {
            Ok(0)
        }
        fn cancel_runs(&self, _: &str, _: &str) -> Result<u32, String> {
            Err("stuck".to_string())
        }
    }

    #[test]
    fn a_served_authority_acks_goes_unreachable_fails_and_refuses_strangers() {
        let dir = scratch("loop");
        let runs = Arc::new(LiveRuns::default());
        let stopped = Arc::new(Mutex::new(Vec::new()));
        let _r = runs.register("run-a", &["tok".to_string()]);
        let (l, auth) = serve_authority(&dir, prod(&runs, &stopped), KEY);
        let t = net(&l, KEY);
        let ack = Transport::deliver(&t, "n", &order(1, "tok")).unwrap();
        assert_eq!((ack.applied_generation, ack.runs_cancelled), (1, 1));
        assert!(auth.check_delivery("secret", "tok", 1).is_err());
        // A stranger is refused and changes nothing.
        let stranger = net(&l, b"some-other-key-material-xyz");
        assert!(Transport::deliver(&stranger, "n", &order(2, "fresh")).is_err());
        auth.check_delivery("secret", "fresh", 1).unwrap();
        // Listener gone: unreachable.
        l.stop();
        assert!(matches!(
            Transport::deliver(&t, "n", &order(3, "tok")),
            Err(DeliverError::Unreachable(_))
        ));
        // An authority whose effects fail answers a refusal: failed.
        let dir2 = scratch("loop-fail");
        let (l2, _) = serve_authority(&dir2, Failing, KEY);
        match Transport::deliver(&net(&l2, KEY), "n", &order(1, "tok")) {
            Err(DeliverError::Failed(w)) => assert!(w.contains("cancelling runs failed"), "{w}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_lease_expires_without_renewal_and_a_checkin_renews_it() {
        let dir = scratch("lease-net");
        let a = Authority::new(dir.join("state.json"), Fake::default());
        let granted = handle_request(
            &a,
            Request::Lease {
                kind: "secret".into(),
                subject: "hi".into(),
                secs: 100,
            },
            1_000,
        );
        assert_eq!(granted, Reply::Done);
        a.check_delivery("secret", "hi", 1_099).unwrap();
        // A check-in at 1_050 moves expiry to 1_150.
        let renewed = handle_request(
            &a,
            Request::Checkin {
                kind: "secret".into(),
                subject: "hi".into(),
                secs: 100,
            },
            1_050,
        );
        assert_eq!(renewed, Reply::Done);
        a.check_delivery("secret", "hi", 1_149).unwrap();
        // No further check-in: refused on expiry, no operator action.
        assert!(a
            .check_delivery("secret", "hi", 1_150)
            .unwrap_err()
            .contains("lease"));
        // A check-in never creates a lease for a subject that has none.
        handle_request(
            &a,
            Request::Checkin {
                kind: "secret".into(),
                subject: "plain".into(),
                secs: 1,
            },
            1_000,
        );
        a.check_delivery("secret", "plain", 9_999_999).unwrap();
        // And never renews a revoked subject.
        a.apply(&order(1, "hi")).unwrap();
        assert!(matches!(
            handle_request(
                &a,
                Request::Checkin {
                    kind: "secret".into(),
                    subject: "hi".into(),
                    secs: 100
                },
                1_200
            ),
            Reply::Refused { .. }
        ));
    }
}
