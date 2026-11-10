//! `ctx-bounded-maintenance`: idempotent refresh and investigation triggers,
//! per-target coalescing that keeps the required frontier, depth/call/cost/
//! retry limits that park visibly, and contradictions that become proposal
//! requests rather than knowledge (`docs/contextctl/architecture.md` §§7.2, 9.2, 10).

use contextctl::propagation::*;
use std::collections::{BTreeMap, BTreeSet};

fn limits() -> Limits {
    Limits {
        max_queue: 16,
        max_depth: 6,
        max_calls_per_root: 100,
        max_cost_per_root: 1_000,
        max_retries: 2,
    }
}

fn refresh(target: &str) -> TargetKey {
    TargetKey {
        kind: OpKind::Refresh,
        target: target.into(),
    }
}

fn commit(target: &str, seq: u64) -> Trigger {
    Trigger::commit(OpKind::Refresh, target, seq, "maintenance:ctl")
}

/// Drain the ledger with `run` until nothing is ready. Returns how many
/// operations ran. Panics if any frontier is ever lost.
fn drain(ledger: &mut Ledger, per_tick: usize, run: &mut dyn FnMut(&Work) -> WorkResult) -> usize {
    let mut ran = 0;
    for _ in 0..10_000 {
        let batch = ledger.dispatch(per_tick);
        if batch.is_empty() {
            return ran;
        }
        for w in batch {
            let result = run(&w);
            ledger.complete(w.token, 1, result).unwrap();
            ran += 1;
            assert_no_lost(ledger);
        }
    }
    panic!("did not drain");
}

fn assert_no_lost(ledger: &Ledger) {
    let lost: Vec<_> = ledger
        .gaps()
        .into_iter()
        .filter(|g| g.state == GapState::Lost)
        .collect();
    assert!(lost.is_empty(), "lost frontiers: {lost:?}");
}

#[test]
fn the_same_trigger_is_one_operation_and_triggers_for_one_target_coalesce_to_the_highest_frontier()
{
    let mut l = Ledger::new("ctl", limits());
    let first = l.admit(commit("a", 3));
    assert!(matches!(first, Admission::Queued(_)));
    assert!(matches!(l.admit(commit("a", 5)), Admission::Coalesced(_)));
    assert!(matches!(l.admit(commit("a", 4)), Admission::Coalesced(_)));
    // A replayed commit, and a replayed rule revision, are duplicates.
    let Admission::Queued(op) = first else {
        unreachable!()
    };
    assert_eq!(l.admit(commit("a", 3)), Admission::Duplicate(op.clone()));
    let rule = Trigger::rule(OpKind::Investigate, "a", "policy", "p2", 5, "rules:ctl");
    assert!(matches!(l.admit(rule.clone()), Admission::Queued(_)));
    assert!(matches!(l.admit(rule), Admission::Duplicate(_)));
    // The id is derived, not issued: another ledger agrees.
    assert_eq!(operation_id("ctl", &commit("a", 3)), op);
    assert_ne!(operation_id("other", &commit("a", 3)), op);

    let pending: Vec<_> = l.pending().cloned().collect();
    let a = pending.iter().find(|p| p.key == refresh("a")).unwrap();
    assert_eq!(a.frontier, 5);
    assert_eq!(a.operations.len(), 3);
    assert_eq!(l.required_through(&refresh("a")), 5);

    let work = l.dispatch(10);
    assert_eq!(work.len(), 2, "one refresh, one investigation");
    for w in work {
        l.complete(w.token, 1, WorkResult::NoOp).unwrap();
    }
    assert_eq!(l.completed_through(&refresh("a")), 5);
    assert!(l.gaps().is_empty());
}

#[test]
fn a_full_queue_refuses_a_new_target_but_still_coalesces_known_ones() {
    let mut l = Ledger::new(
        "ctl",
        Limits {
            max_queue: 2,
            ..limits()
        },
    );
    l.admit(commit("a", 1));
    l.admit(commit("b", 1));
    assert_eq!(l.admit(commit("c", 1)), Admission::Busy);
    // Refused is not admitted: the same trigger is accepted once there is room.
    assert!(matches!(l.admit(commit("a", 2)), Admission::Coalesced(_)));
    assert_eq!(l.required_through(&refresh("c")), 0);
    drain(&mut l, 10, &mut |_| WorkResult::NoOp);
    assert!(matches!(l.admit(commit("c", 1)), Admission::Queued(_)));
}

/// A two-node cycle whose content settles: each refresh changes its target
/// until the target reaches a fixed point, then reports a no-op.
#[test]
fn a_cyclic_trigger_graph_converges_once_content_settles() {
    let mut l = Ledger::new("ctl", limits());
    let graph = BTreeMap::from([("a", vec!["b"]), ("b", vec!["a"])]);
    let mut changes_left = BTreeMap::from([("a".to_string(), 2), ("b".to_string(), 2)]);
    l.admit(commit("a", 7));
    let ran = drain(&mut l, 1, &mut |w| {
        let left = changes_left.get_mut(w.target()).unwrap();
        if *left == 0 {
            return WorkResult::NoOp;
        }
        *left -= 1;
        WorkResult::Changed {
            followups: graph[w.target()].iter().map(|t| refresh(t)).collect(),
        }
    });
    assert_eq!(ran, 5, "a, b, a, b changed; then a no-op stops the cycle");
    assert!(l.gaps().is_empty());
    assert_eq!(l.parked().count(), 0);
    assert_eq!(l.completed_through(&refresh("b")), 7);
    let noops = l
        .events()
        .iter()
        .filter(|e| matches!(e, Event::NoOp { .. }))
        .count();
    assert_eq!(noops, 1);
}

#[test]
fn a_cycle_that_never_settles_parks_by_depth_with_owner_reason_and_frontier() {
    let mut l = Ledger::new("ctl", limits());
    l.admit(commit("a", 9));
    drain(&mut l, 1, &mut |w| WorkResult::Changed {
        followups: vec![refresh(if w.target() == "a" { "b" } else { "a" })],
    });
    let parked: Vec<_> = l.parked().cloned().collect();
    assert_eq!(parked.len(), 1);
    let p = &parked[0];
    assert_eq!(p.owner, "maintenance:ctl");
    assert_eq!(p.work.frontier, 9);
    assert_eq!(p.reason, ParkReason::DepthExceeded { depth: 7, max: 6 });
    let gaps = l.gaps();
    assert!(gaps
        .iter()
        .all(|g| g.state == GapState::Parked || g.completed >= g.required));
    assert!(l.events().iter().any(|e| matches!(
        e,
        Event::Parked { owner, reason: ParkReason::DepthExceeded { .. }, frontier: 9, .. }
            if owner == "maintenance:ctl"
    )));

    // A new commit for the parked target folds into it: still parked, still visible.
    let key = p.work.key.clone();
    assert!(matches!(
        l.admit(commit(&key.target, 12)),
        Admission::Parked(_, ParkReason::DepthExceeded { .. })
    ));
    assert_eq!(l.parked().next().unwrap().work.frontier, 12);

    // Resuming starts a fresh causation chain, which settles this time.
    assert!(l.resume(&key, "operator"));
    assert!(!l.resume(&key, "operator"));
    drain(&mut l, 1, &mut |_| WorkResult::NoOp);
    assert_eq!(l.completed_through(&key), 12);
    assert!(l.gaps().is_empty());
}

#[test]
fn an_edit_racing_an_in_flight_refresh_keeps_its_frontier_for_the_next_run() {
    let mut l = Ledger::new("ctl", limits());
    l.admit(commit("a", 5));
    let w = l.dispatch(10).pop().unwrap();
    assert!(l.dispatch(10).is_empty());
    // Two edits land while the refresh runs.
    l.admit(commit("a", 6));
    l.admit(commit("a", 7));
    assert!(l.dispatch(10).is_empty(), "one run per target at a time");
    let gap = &l.gaps()[0];
    assert_eq!((gap.required, gap.completed), (7, 0));
    assert_eq!(gap.state, GapState::InFlight);

    l.complete(w.token, 1, WorkResult::Changed { followups: vec![] })
        .unwrap();
    assert_eq!(l.completed_through(&refresh("a")), 5);
    assert_eq!(l.gaps()[0].state, GapState::Queued);
    let next = l.dispatch(10).pop().unwrap();
    assert_eq!(next.work.frontier, 7);
    l.complete(next.token, 1, WorkResult::NoOp).unwrap();
    assert!(l.gaps().is_empty());
    // A completion for a token already done is fenced.
    assert_eq!(
        l.complete(w.token, 1, WorkResult::NoOp),
        Err(CompletionError::Fenced(w.token))
    );
}

#[test]
fn failed_retrieval_is_recorded_retried_and_parked_never_counted_as_coverage() {
    let mut l = Ledger::new("ctl", limits());
    l.admit(commit("a", 4));
    drain(&mut l, 1, &mut |_| WorkResult::RetrievalFailed {
        reason: "selector over bound".into(),
    });
    assert_eq!(l.completed_through(&refresh("a")), 0);
    let p = l.parked().next().unwrap().clone();
    assert_eq!(
        p.reason,
        ParkReason::RetriesExhausted {
            attempts: 3,
            last_error: "selector over bound".into()
        }
    );
    let failures = l
        .events()
        .iter()
        .filter(|e| matches!(e, Event::RetrievalFailed { .. }))
        .count();
    assert_eq!(failures, 3);
    assert_eq!(l.gaps()[0].state, GapState::Parked);
}

#[test]
fn calls_and_cost_are_charged_to_the_causation_root_and_park_when_spent() {
    let mut l = Ledger::new(
        "ctl",
        Limits {
            max_calls_per_root: 3,
            max_depth: 100,
            ..limits()
        },
    );
    l.admit(commit("a", 1));
    drain(&mut l, 1, &mut |w| WorkResult::Changed {
        followups: vec![refresh(&format!("{}x", w.target()))],
    });
    let p = l.parked().next().unwrap();
    assert!(
        matches!(
            p.reason,
            ParkReason::CallLimit {
                calls: 3,
                max: 3,
                ..
            }
        ),
        "{:?}",
        p.reason
    );

    let mut l = Ledger::new(
        "ctl",
        Limits {
            max_cost_per_root: 25,
            max_depth: 100,
            ..limits()
        },
    );
    l.admit(commit("a", 1));
    let mut runs = 0;
    for _ in 0..100 {
        let Some(w) = l.dispatch(1).pop() else { break };
        runs += 1;
        l.complete(
            w.token,
            10,
            WorkResult::Changed {
                followups: vec![refresh(&format!("{}x", w.target()))],
            },
        )
        .unwrap();
    }
    assert_eq!(runs, 3);
    assert!(matches!(
        l.parked().next().unwrap().reason,
        ParkReason::CostLimit {
            cost: 30,
            max: 25,
            ..
        }
    ));
}

#[test]
fn a_restart_requeues_in_flight_work_fences_its_old_token_and_keeps_parked_work() {
    let mut l = Ledger::new("ctl", limits());
    l.admit(commit("a", 3));
    l.admit(commit("b", 3));
    l.admit(commit("c", 3));
    let batch = l.dispatch(2);
    assert_eq!(batch.len(), 2);
    // The first completes; the process dies with the second in flight.
    l.complete(batch[0].token, 1, WorkResult::NoOp).unwrap();
    l.admit(commit(batch[1].target(), 8));
    let saved = l.to_json();

    let mut restarted = Ledger::from_json(&saved).unwrap();
    assert!(restarted.in_flight().is_empty());
    assert_eq!(
        restarted.complete(batch[1].token, 1, WorkResult::NoOp),
        Err(CompletionError::Fenced(batch[1].token))
    );
    assert!(restarted
        .events()
        .iter()
        .any(|e| matches!(e, Event::Requeued { token, .. } if *token == batch[1].token)));
    assert_no_lost(&restarted);
    drain(&mut restarted, 1, &mut |_| WorkResult::NoOp);
    assert!(restarted.gaps().is_empty());
    assert_eq!(restarted.completed_through(&refresh(batch[1].target())), 8);
    // Replay of commits already admitted before the restart is still a duplicate.
    assert!(matches!(
        restarted.admit(commit("c", 3)),
        Admission::Duplicate(_)
    ));
}

#[test]
fn a_repeated_contradiction_is_one_proposal_request_and_adds_no_weight() {
    let mut l = Ledger::new("ctl", limits());
    let finding = Finding {
        record: "runbook".into(),
        base_revision: "r1".into(),
        claim: "step 3 now fails".into(),
        evidence: BTreeSet::from(["delivery-9".to_string()]),
    };
    for (i, rev) in ["p1", "p2", "p3"].iter().enumerate() {
        l.admit(Trigger::rule(
            OpKind::Investigate,
            "runbook",
            "policy",
            rev,
            i as u64,
            "rules:ctl",
        ));
        drain(&mut l, 1, &mut |_| {
            WorkResult::Contradiction(finding.clone())
        });
    }
    let requests: Vec<_> = l.proposal_requests().cloned().collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].finding, finding);
    assert_eq!(requests[0].operations.len(), 3);
    let repeated: Vec<bool> = l
        .events()
        .iter()
        .filter_map(|e| match e {
            Event::Contradiction { repeated, .. } => Some(*repeated),
            _ => None,
        })
        .collect();
    assert_eq!(repeated, vec![false, true, true]);
    // A changed base or claim is a different request.
    l.admit(Trigger::rule(
        OpKind::Investigate,
        "runbook",
        "policy",
        "p4",
        9,
        "rules:ctl",
    ));
    drain(&mut l, 1, &mut |_| {
        WorkResult::Contradiction(Finding {
            base_revision: "r2".into(),
            ..finding.clone()
        })
    });
    assert_eq!(l.proposal_requests().count(), 2);
}

/// A small deterministic generator, so the randomized run is reproducible.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A five-node graph with cycles, edits racing in-flight work, retrieval
/// failures, a busy queue and restarts. Throughout, no frontier is ever lost;
/// at the end every target is reconciled through its last edit or parked
/// with a reason.
#[test]
fn racing_edits_failures_and_restarts_on_a_cyclic_graph_converge_or_park_visibly() {
    for seed in 1..=20u64 {
        let mut rng = Lcg(seed);
        let nodes = ["a", "b", "c", "d", "e"];
        let edges: BTreeMap<&str, Vec<&str>> = BTreeMap::from([
            ("a", vec!["b", "c"]),
            ("b", vec!["c"]),
            ("c", vec!["a", "d"]),
            ("d", vec!["e"]),
            ("e", vec!["b"]),
        ]);
        let mut l = Ledger::new(
            "ctl",
            Limits {
                max_queue: 4,
                ..limits()
            },
        );
        // Content version per node and the version each node last derived from.
        let mut version: BTreeMap<&str, u64> = nodes.iter().map(|n| (*n, 0)).collect();
        let mut seq = 0u64;
        let mut refused = Vec::new();
        for _round in 0..60 {
            // Edits, some refused as busy and retried later by the caller.
            for _ in 0..rng.below(3) {
                seq += 1;
                let node = nodes[rng.below(5) as usize];
                *version.get_mut(node).unwrap() += 1;
                refused.push(commit(node, seq));
            }
            refused.retain(|t| l.admit(t.clone()) == Admission::Busy);
            for w in l.dispatch(2) {
                let result = match rng.below(10) {
                    0 => WorkResult::RetrievalFailed {
                        reason: "store behind acknowledged commit".into(),
                    },
                    1..=3 => WorkResult::Changed {
                        followups: edges[w.target()].iter().map(|t| refresh(t)).collect(),
                    },
                    _ => WorkResult::NoOp,
                };
                l.complete(w.token, 1, result).unwrap();
            }
            if rng.below(15) == 0 {
                l = Ledger::from_json(&l.to_json()).unwrap();
            }
            assert_no_lost(&l);
        }
        // Edits stop; the caller retries what was refused, then the ledger drains.
        while !refused.is_empty() {
            refused.retain(|t| l.admit(t.clone()) == Admission::Busy);
            drain(&mut l, 2, &mut |_| WorkResult::NoOp);
        }
        drain(&mut l, 2, &mut |_| WorkResult::NoOp);
        for gap in l.gaps() {
            assert_eq!(gap.state, GapState::Parked, "seed {seed}: {gap:?}");
        }
        for p in l.parked() {
            assert!(!p.owner.is_empty());
            assert!(p.work.frontier > l.completed_through(&p.work.key));
        }
        // Every parked target can be resumed and reconciled.
        let keys: Vec<_> = l.parked().map(|p| p.work.key.clone()).collect();
        for k in &keys {
            assert!(l.resume(k, "operator"));
        }
        drain(&mut l, 2, &mut |_| WorkResult::NoOp);
        assert!(l.gaps().is_empty(), "seed {seed}");
        for n in nodes {
            assert!(l.completed_through(&refresh(n)) >= l.required_through(&refresh(n)));
        }
    }
}
