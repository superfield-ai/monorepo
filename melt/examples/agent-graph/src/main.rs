//! Example: the three first-subset graphs (linear, fan-out with join, human approval) on `melt-flow`.
//! It runs on the fixture adapters, so it is ADVISORY: no container, credential host or flowd wire is involved.
use melt_flow::fixture::*;
use melt_flow::graph::*;
use melt_flow::journal::MemoryJournal;
use melt_flow::runner::*;
use std::num::NonZeroU64;

fn wl(id: &str, needs: &[&str]) -> NodeIntent {
    NodeIntent {
        id: id.into(),
        needs: needs.iter().map(|s| s.to_string()).collect(),
        action: ActionIntent::Workload {
            deployment: format!("dep-{id}"),
            effect_key: format!("fx-{id}"),
        },
        attempts: NonZeroU64::new(2).unwrap(),
    }
}

fn main() {
    let join = NodeIntent {
        id: "join".into(),
        needs: vec!["left".into(), "right".into()],
        action: ActionIntent::Join,
        attempts: NonZeroU64::new(1).unwrap(),
    };
    let approve = NodeIntent {
        id: "approve".into(),
        needs: vec!["build".into()],
        action: ActionIntent::HumanApproval {
            action_digest: [1; 32],
            artifact_digest: [2; 32],
            environment: "prod".into(),
        },
        attempts: NonZeroU64::new(1).unwrap(),
    };
    let graphs = [
        (
            "linear",
            vec![
                wl("fetch", &[]),
                wl("summarize", &["fetch"]),
                wl("store", &["summarize"]),
            ],
        ),
        (
            "fan-out",
            vec![
                wl("root", &[]),
                wl("left", &["root"]),
                wl("right", &["root"]),
                join,
                wl("merge", &["join"]),
            ],
        ),
        (
            "approval",
            vec![wl("build", &[]), approve, wl("ship", &["approve"])],
        ),
    ];
    for (name, nodes) in graphs {
        let (ex, br, ap, te) = (
            FixtureExecutor::default(),
            FixtureBroker::default(),
            FixtureApprovals::default(),
            FixtureTelemetry::default(),
        );
        let ports = Ports {
            executor: &ex,
            credentials: &br,
            approvals: &ap,
            telemetry: &te,
        };
        let g = GraphIntent {
            digest: [3; 32],
            nodes,
            cancellation_id: format!("cancel-{name}"),
        };
        let mut j = MemoryJournal::default();
        let first = run(&g, name, &CancelToken::default(), &ports, &mut j).expect("run");
        println!("{name}: first run {:?}", first.state);
        if matches!(first.state, RunState::Waiting(_)) {
            ap.set(
                "approve",
                ApprovalDecision::Granted(ApprovalGrant {
                    action_digest: [1; 32],
                    artifact_digest: [2; 32],
                    environment: "prod".into(),
                    approver: "owner".into(),
                }),
            );
            let second = run(&g, name, &CancelToken::default(), &ports, &mut j).expect("resume");
            println!("{name}: resumed {:?}", second.state);
        }
        println!(
            "{name}: {} spans (advisory, fixture adapters)",
            te.spans.lock().unwrap().len()
        );
    }
}
