//! The runner on the melt-cred lease store through `LeaseBroker`: every step gets its own live lease and can read
//! the deployment's secret with it, and every lease is revoked when its step ends.
use melt_cred::kms::{Kms, KEY_LEN};
use melt_cred::lease::{LeaseError, LeaseId, LeasePolicy, LeaseStore, SystemClock};
use melt_flow::fixture::*;
use melt_flow::graph::*;
use melt_flow::journal::*;
use melt_flow::lease_broker::LeaseBroker;
use melt_flow::runner::*;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn wl(id: &str, needs: &[&str]) -> NodeIntent {
    NodeIntent {
        id: id.into(),
        needs: needs.iter().map(|s| s.to_string()).collect(),
        action: ActionIntent::Workload {
            deployment: format!("dep-{id}"),
            effect_key: format!("fx-{id}"),
        },
        attempts: NonZeroU64::new(1).unwrap(),
    }
}

/// Reads the deployment's secret with the step's lease, then acknowledges.
struct ReadingExecutor {
    store: Arc<LeaseStore>,
    uid: u32,
    seen: Mutex<Vec<(String, String, Vec<u8>)>>,
}
impl StepExecutor for ReadingExecutor {
    fn run(&self, req: &StepRequest) -> StepOutcome {
        let id = LeaseId::parse(&req.lease.id).expect("a melt-cred lease id");
        match self.store.read(self.uid, &id) {
            Ok(s) => {
                self.seen.lock().unwrap().push((
                    req.lease.id.clone(),
                    req.lease.scope.clone(),
                    s.expose().to_vec(),
                ));
                StepOutcome::Acknowledged
            }
            Err(e) => StepOutcome::Fatal(e.to_string()),
        }
    }
    fn cancel(&self, _execution: &str) {}
    fn active_children(&self, _execution: &str) -> usize {
        0
    }
}

fn store(uid: u32) -> Arc<LeaseStore> {
    let mut policy = LeasePolicy::new();
    for d in ["dep-a", "dep-b"] {
        policy = policy.allow(uid, d, Duration::from_secs(30));
    }
    let kms = Kms::new(vec![(1, [5u8; KEY_LEN])]).unwrap();
    let s = Arc::new(LeaseStore::new(kms, policy, Arc::new(SystemClock)));
    s.put("dep-a", b"secret-a").unwrap();
    s.put("dep-b", b"secret-b").unwrap();
    s
}

fn ports<'a>(
    ex: &'a dyn StepExecutor,
    br: &'a LeaseBroker,
    ap: &'a FixtureApprovals,
    te: &'a FixtureTelemetry,
) -> Ports<'a> {
    Ports {
        executor: ex,
        credentials: br,
        approvals: ap,
        telemetry: te,
    }
}

#[test]
fn each_step_reads_its_secret_under_its_own_lease_and_the_lease_is_revoked_after() {
    let uid = 1000;
    let st = store(uid);
    let br = LeaseBroker::new(st.clone(), uid, Duration::from_secs(30));
    let ex = ReadingExecutor {
        store: st.clone(),
        uid,
        seen: Mutex::new(Vec::new()),
    };
    let (ap, te) = (FixtureApprovals::default(), FixtureTelemetry::default());
    let g = GraphIntent {
        digest: [3; 32],
        nodes: vec![wl("a", &[]), wl("b", &["a"])],
        cancellation_id: "c".into(),
    };
    let rep = run(
        &g,
        "exec-1",
        &CancelToken::default(),
        &ports(&ex, &br, &ap, &te),
        &mut MemoryJournal::default(),
    )
    .unwrap();
    assert_eq!(rep.state, RunState::Completed);
    let seen = ex.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].1, "exec-1/a");
    assert_eq!(seen[0].2, b"secret-a");
    assert_eq!(seen[1].1, "exec-1/b");
    assert_eq!(seen[1].2, b"secret-b");
    assert_ne!(
        seen[0].0, seen[1].0,
        "a lease is never shared between nodes"
    );
    assert!(st.live().is_empty(), "every lease revoked");
    for (id, _, _) in seen.iter() {
        let id = LeaseId::parse(id).unwrap();
        assert_eq!(st.read(uid, &id).unwrap_err(), LeaseError::Revoked);
    }
    let spans = te.spans.lock().unwrap();
    assert!(spans.iter().all(|s| !s.detail.contains("secret-")));
}

#[test]
fn a_deployment_the_policy_does_not_allow_fails_the_step_without_running_it() {
    let uid = 1000;
    let st = store(uid);
    let br = LeaseBroker::new(st.clone(), uid + 1, Duration::from_secs(30));
    let ex = ReadingExecutor {
        store: st.clone(),
        uid,
        seen: Mutex::new(Vec::new()),
    };
    let (ap, te) = (FixtureApprovals::default(), FixtureTelemetry::default());
    let g = GraphIntent {
        digest: [4; 32],
        nodes: vec![wl("a", &[])],
        cancellation_id: "c".into(),
    };
    let rep = run(
        &g,
        "exec-2",
        &CancelToken::default(),
        &ports(&ex, &br, &ap, &te),
        &mut MemoryJournal::default(),
    )
    .unwrap();
    assert!(
        matches!(&rep.state, RunState::Failed { reason, .. } if reason.contains("credential lease refused")),
        "{:?}",
        rep.state
    );
    assert!(ex.seen.lock().unwrap().is_empty());
    assert!(st.live().is_empty());
}
