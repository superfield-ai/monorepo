//! ADVISORY acceptance for `melt-agent-flow-runtime` at the fixture tier. See melt/docs/architecture.md, "melt-flow",
//! for what was not observed (real containers, real credentials, flowd wire, scheduler/API/Worker loop).
use melt_flow::fixture::*;
use melt_flow::graph::*;
use melt_flow::journal::*;
use melt_flow::runner::*;
use std::num::NonZeroU64;

fn wl(id: &str, needs: &[&str], attempts: u64) -> NodeIntent {
    NodeIntent {
        id: id.into(),
        needs: needs.iter().map(|s| s.to_string()).collect(),
        action: ActionIntent::Workload {
            deployment: format!("dep-{id}"),
            effect_key: format!("fx-{id}"),
        },
        attempts: NonZeroU64::new(attempts).unwrap(),
    }
}
fn join(id: &str, needs: &[&str]) -> NodeIntent {
    NodeIntent {
        id: id.into(),
        needs: needs.iter().map(|s| s.to_string()).collect(),
        action: ActionIntent::Join,
        attempts: NonZeroU64::new(1).unwrap(),
    }
}
fn approval(id: &str, needs: &[&str]) -> NodeIntent {
    NodeIntent {
        id: id.into(),
        needs: needs.iter().map(|s| s.to_string()).collect(),
        action: ActionIntent::HumanApproval {
            action_digest: [1; 32],
            artifact_digest: [2; 32],
            environment: "prod".into(),
        },
        attempts: NonZeroU64::new(1).unwrap(),
    }
}
fn graph(nodes: Vec<NodeIntent>) -> GraphIntent {
    GraphIntent {
        digest: [9; 32],
        nodes,
        cancellation_id: "cancel-1".into(),
    }
}
fn linear() -> GraphIntent {
    graph(vec![
        wl("fetch", &[], 2),
        wl("summarize", &["fetch"], 2),
        wl("store", &["summarize"], 2),
    ])
}
fn fanout() -> GraphIntent {
    graph(vec![
        wl("a", &[], 1),
        wl("b", &["a"], 2),
        wl("c", &["a"], 2),
        join("j", &["b", "c"]),
        wl("z", &["j"], 1),
    ])
}
fn gated() -> GraphIntent {
    graph(vec![
        wl("build", &[], 1),
        approval("ok", &["build"]),
        wl("ship", &["ok"], 1),
    ])
}
fn grant(approver: &str) -> ApprovalDecision {
    ApprovalDecision::Granted(ApprovalGrant {
        action_digest: [1; 32],
        artifact_digest: [2; 32],
        environment: "prod".into(),
        approver: approver.into(),
    })
}

struct Rig {
    ex: FixtureExecutor,
    br: FixtureBroker,
    ap: FixtureApprovals,
    te: FixtureTelemetry,
}
impl Rig {
    fn new() -> Self {
        Rig {
            ex: Default::default(),
            br: Default::default(),
            ap: Default::default(),
            te: Default::default(),
        }
    }
    fn run(
        &self,
        g: &GraphIntent,
        j: &mut dyn Journal,
        c: &CancelToken,
    ) -> Result<RunReport, FlowError> {
        let ports = Ports {
            executor: &self.ex,
            credentials: &self.br,
            approvals: &self.ap,
            telemetry: &self.te,
        };
        run(g, "exec-1", c, &ports, j)
    }
}

#[test]
fn linear_runs_each_effect_once_with_scoped_leases_and_spans() {
    let r = Rig::new();
    let rep = r
        .run(
            &linear(),
            &mut MemoryJournal::default(),
            &CancelToken::default(),
        )
        .unwrap();
    assert_eq!(rep.state, RunState::Completed);
    for k in ["fx-fetch", "fx-summarize", "fx-store"] {
        assert_eq!(r.ex.effect_count(k), 1);
    }
    let issued = r.br.issued.lock().unwrap();
    assert_eq!(issued.len(), 3);
    assert!(issued.iter().all(|l| l.scope.starts_with("exec-1/")));
    assert!(r.br.live.lock().unwrap().is_empty(), "every lease revoked");
    let spans = r.te.spans.lock().unwrap();
    assert!(spans.iter().any(|s| s.name == "flow.step.start"));
    assert!(spans.iter().all(|s| !s.detail.contains("secret")));
}

#[test]
fn bounded_retry_then_success_and_exhaustion() {
    let r = Rig::new();
    r.ex.fail_times.lock().unwrap().insert("fetch".into(), 1);
    assert_eq!(
        r.run(
            &linear(),
            &mut MemoryJournal::default(),
            &CancelToken::default()
        )
        .unwrap()
        .state,
        RunState::Completed
    );
    let r = Rig::new();
    r.ex.fail_times.lock().unwrap().insert("fetch".into(), 5);
    let rep = r
        .run(
            &linear(),
            &mut MemoryJournal::default(),
            &CancelToken::default(),
        )
        .unwrap();
    assert!(matches!(rep.state, RunState::Failed { ref node, .. } if node == "fetch"));
    assert_eq!(r.ex.effect_count("fx-summarize"), 0);
}

#[test]
fn fanout_join_restart_does_not_repeat_acknowledged_effects() {
    let r = Rig::new();
    r.ex.fatal.lock().unwrap().insert("c".into());
    let mut j = MemoryJournal::default();
    let rep = r.run(&fanout(), &mut j, &CancelToken::default()).unwrap();
    assert!(matches!(rep.state, RunState::Failed { ref node, .. } if node == "c"));
    assert_eq!(r.ex.effect_count("fx-b"), 1);
    // restart: same journal, same execution id, the fault is gone
    r.ex.fatal.lock().unwrap().clear();
    let rep = r.run(&fanout(), &mut j, &CancelToken::default()).unwrap();
    assert_eq!(rep.state, RunState::Completed);
    for k in ["fx-a", "fx-b", "fx-c", "fx-z"] {
        assert_eq!(r.ex.effect_count(k), 1, "{k}");
    }
}

#[test]
fn defeat_run_repeated_effect_is_detected() {
    // Without a journal-driven resume and effect dedupe the same acceptance assertion fails.
    let r = Rig {
        ex: FixtureExecutor {
            dedupe: false,
            ..Default::default()
        },
        ..Rig::new()
    };
    r.ex.fatal.lock().unwrap().insert("c".into());
    let mut j = MemoryJournal::default();
    r.run(&fanout(), &mut j, &CancelToken::default()).unwrap();
    r.ex.fatal.lock().unwrap().clear();
    // a fresh journal models a runner that lost its identity: every effect repeats
    r.run(
        &fanout(),
        &mut MemoryJournal::default(),
        &CancelToken::default(),
    )
    .unwrap();
    assert_eq!(
        r.ex.effect_count("fx-a"),
        2,
        "the acceptance check sees the repeat"
    );
}

#[test]
fn approval_waits_survives_restart_and_gates_the_dependent() {
    let r = Rig::new();
    let dir = std::env::temp_dir().join(format!("melt-flow-{}", std::process::id()));
    let _ = std::fs::remove_file(&dir);
    let rep = r
        .run(
            &gated(),
            &mut FileJournal::new(&dir),
            &CancelToken::default(),
        )
        .unwrap();
    assert_eq!(rep.state, RunState::Waiting(vec!["ok".into()]));
    assert_eq!(r.ex.effect_count("fx-ship"), 0);
    r.ap.set("ok", grant("alice"));
    let rep = r
        .run(
            &gated(),
            &mut FileJournal::new(&dir),
            &CancelToken::default(),
        )
        .unwrap();
    assert_eq!(rep.state, RunState::Completed);
    assert_eq!(r.ex.effect_count("fx-build"), 1);
    assert_eq!(r.ex.effect_count("fx-ship"), 1);
    let _ = std::fs::remove_file(&dir);
}

#[test]
fn approval_bypass_attempts_refuse_or_fail() {
    let r = Rig::new();
    let mut wrong = ApprovalGrant {
        action_digest: [7; 32],
        artifact_digest: [2; 32],
        environment: "prod".into(),
        approver: "a".into(),
    };
    r.ap.set("ok", ApprovalDecision::Granted(wrong.clone()));
    assert!(matches!(
        r.run(
            &gated(),
            &mut MemoryJournal::default(),
            &CancelToken::default()
        ),
        Err(FlowError::Refused(_))
    ));
    wrong.action_digest = [1; 32];
    wrong.environment = "stage".into();
    r.ap.set("ok", ApprovalDecision::Granted(wrong));
    assert!(matches!(
        r.run(
            &gated(),
            &mut MemoryJournal::default(),
            &CancelToken::default()
        ),
        Err(FlowError::Refused(_))
    ));
    r.ap.set("ok", ApprovalDecision::Denied);
    let rep = r
        .run(
            &gated(),
            &mut MemoryJournal::default(),
            &CancelToken::default(),
        )
        .unwrap();
    assert!(matches!(rep.state, RunState::Failed { .. }));
    assert_eq!(r.ex.effect_count("fx-ship"), 0);
}

#[test]
fn cancel_with_child_active_cleans_up_and_is_terminal() {
    let r = Rig::new();
    *r.ex.cancel_on.lock().unwrap() = Some("b".into());
    let mut j = MemoryJournal::default();
    let rep = r.run(&fanout(), &mut j, &CancelToken::default()).unwrap();
    assert_eq!(rep.state, RunState::Cancelled);
    assert_eq!(r.ex.active_children("exec-1"), 0);
    assert!(r.br.live.lock().unwrap().is_empty());
    // a restart never resumes a cancelled execution
    *r.ex.cancel_on.lock().unwrap() = None;
    assert_eq!(
        r.run(&fanout(), &mut j, &CancelToken::default())
            .unwrap()
            .state,
        RunState::Cancelled
    );
    assert_eq!(r.ex.effect_count("fx-z"), 0);
}

#[test]
fn defeat_run_lost_child_cleanup_is_detected() {
    let r = Rig {
        ex: FixtureExecutor {
            clears_children: false,
            ..Default::default()
        },
        ..Rig::new()
    };
    *r.ex.cancel_on.lock().unwrap() = Some("b".into());
    let e = r
        .run(
            &fanout(),
            &mut MemoryJournal::default(),
            &CancelToken::default(),
        )
        .unwrap_err();
    assert_eq!(e, FlowError::ChildCleanupLost(1));
}

#[test]
fn execution_identity_is_bound_to_the_graph_digest() {
    let r = Rig::new();
    let mut j = MemoryJournal::default();
    r.run(&linear(), &mut j, &CancelToken::default()).unwrap();
    let mut other = linear();
    other.digest = [8; 32];
    assert_eq!(
        r.run(&other, &mut j, &CancelToken::default()),
        Err(FlowError::Journal(JournalError::DigestMismatch))
    );
}

#[test]
fn credential_refusal_fails_the_step_without_running_it() {
    let r = Rig {
        br: FixtureBroker {
            refuse: true,
            ..Default::default()
        },
        ..Rig::new()
    };
    let rep = r
        .run(
            &linear(),
            &mut MemoryJournal::default(),
            &CancelToken::default(),
        )
        .unwrap();
    assert!(matches!(rep.state, RunState::Failed { .. }));
    assert_eq!(r.ex.effect_count("fx-fetch"), 0);
}

#[test]
fn unsupported_graph_semantics_refuse_before_any_step() {
    let mut cases: Vec<GraphIntent> = Vec::new();
    cases.push(graph(vec![]));
    cases.push(graph(vec![wl("a", &["b"], 1), wl("b", &["a"], 1)])); // cycle
    cases.push(graph(vec![wl("a", &["ghost"], 1)])); // unknown need
    cases.push(graph(vec![wl("a", &[], 1), wl("a", &[], 1)])); // duplicate id
    cases.push(graph(vec![wl("a", &[], 99)])); // unbounded retries
    cases.push(graph(vec![wl("a", &[], 1), join("j", &["a"])])); // one-input join
    cases.push(
        graph(vec![
            wl("a", &[], 1),
            NodeIntent {
                attempts: NonZeroU64::new(1).unwrap(),
                ..approval("p", &["a"])
            },
        ])
        .tap(|g| {
            if let ActionIntent::HumanApproval { action_digest, .. } = &mut g.nodes[1].action {
                *action_digest = [0; 32]; // unpinned approval
            }
        }),
    );
    cases.push(graph(
        (0..65).map(|i| wl(&format!("n{i}"), &[], 1)).collect(),
    ));
    let mut shared = graph(vec![wl("a", &[], 1), wl("b", &[], 1)]);
    shared.nodes[1].action = ActionIntent::Workload {
        deployment: "d".into(),
        effect_key: "fx-a".into(),
    };
    cases.push(shared);
    for g in cases {
        let r = Rig::new();
        assert!(matches!(
            r.run(&g, &mut MemoryJournal::default(), &CancelToken::default()),
            Err(FlowError::Refused(_))
        ));
        assert!(r.br.issued.lock().unwrap().is_empty(), "no step started");
    }
}

trait Tap: Sized {
    fn tap(mut self, f: impl FnOnce(&mut Self)) -> Self {
        f(&mut self);
        self
    }
}
impl Tap for GraphIntent {}

#[test]
fn crate_links_no_ctl_implementation_crate() {
    let toml = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    let mut in_deps = false;
    let mut seen = 0;
    for line in toml.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_deps = l.contains("dependencies");
            continue;
        }
        if !in_deps || l.is_empty() || l.starts_with('#') {
            continue;
        }
        let name = l.split('=').next().unwrap().trim();
        seen += 1;
        assert!(
            !l.contains("../../../ctl") && !l.contains("/ctl/"),
            "{name} is a ctl path"
        );
        for banned in ["forge", "flowd", "workctl", "forgectl", "ctl"] {
            assert!(
                !name.starts_with(banned),
                "melt-flow must not depend on {name}"
            );
        }
    }
    assert!(seen >= 5, "the dependency scan read the manifest");
}
