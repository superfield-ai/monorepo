//! `ctx-bounded-maintenance` in flowd: committed changes and rule revisions
//! trigger idempotent refreshes and investigations through the bounded ledger;
//! a cyclic dependency graph converges on content no-ops; failures park with
//! owner and reason; a throttled, paused and restarted dispatcher reconciles
//! every frontier while interactive reads stay immediate and truthful
//! (`docs/contextctl/architecture.md` §§7.2, 9.2, 10).

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use contextctl::coding::evidence::{record_failed_approach, FailedApproach};
use contextctl::coding::scope::WorkspaceScope;
use contextctl::freshness::Freshness;
use contextctl::maintained::{Delta, MaintainedState, Selector};
use contextctl::propagation::{
    Admission, Event, Finding, GapState, Limits, OpKind, ParkReason, WorkResult,
};
use contextctl::schema::{Identifier, NamespaceId, ProjectionLifecycle, SectionKind};
use contextctl::store::NamespaceStore;
use contextctl::template::*;
use forge_flowd::context_maintained::*;
use forge_flowd::context_maintenance::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-maintenance-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(name: &str) -> (PathBuf, NamespaceStore) {
    let dir = scratch(name);
    let store = NamespaceStore::open(&dir, &NamespaceId::new("ctl").unwrap()).unwrap();
    (dir, store)
}

fn scope() -> WorkspaceScope {
    WorkspaceScope {
        repository: "ctl".into(),
        branch: "main".into(),
        commit: "c1".into(),
        dirty_digest: None,
        dependencies: BTreeMap::from([("widgetlib".to_string(), "1.0.0".to_string())]),
    }
}

fn capture(store: &NamespaceStore, id: &str) {
    let approach = FailedApproach {
        id: id.into(),
        description: format!("{id} fails"),
        relevant_dependencies: vec!["widgetlib".into()],
        evidence: None,
    };
    record_failed_approach(store, &approach, &scope(), "harness").unwrap();
}

fn template() -> TemplateDef {
    let section = |id: &str, kind: SectionKind, required: bool, editor: Option<&str>| SectionDef {
        id: id.into(),
        kind,
        required,
        editors: editor.into_iter().map(String::from).collect(),
        input_selector: None,
        applicability: Applicability::Always,
        rules: vec![],
        max_bytes: None,
        fixed: None,
    };
    let mut title = section("title", SectionKind::Literal, true, None);
    title.fixed = Some("Coding dossier".into());
    let mut summary = section("summary", SectionKind::Generated, true, Some("generator"));
    summary.rules = vec![Rule::NonEmpty];
    TemplateDef {
        id: "dossier".into(),
        revision: "t1".into(),
        sections: vec![title, summary],
        invariants: vec![],
    }
}

fn selectors(prefix: &str, max_members: u32) -> Vec<Selector> {
    vec![Selector {
        id: format!("failed-{prefix}"),
        revision: "v1".into(),
        kind: "records".into(),
        scope_prefix: format!("failed-{prefix}"),
        max_members,
    }]
}

fn draft(id: &str) -> MaintainedState {
    let projection = assemble(
        &template(),
        id,
        ProjectionLifecycle::Maintained,
        &|_: &str| None::<String>,
        &Context::default(),
    )
    .unwrap();
    MaintainedState {
        projection,
        inputs: BTreeMap::new(),
        covered_through: 0,
    }
}

/// The generator: list the live inputs against the head it was given.
fn generator(_id: &str, delta: &Delta, s: &MaintainedState) -> Patch {
    let listed: Vec<String> = delta.live.keys().cloned().collect();
    let text = format!("Inputs: {}.", listed.join(", "));
    let op = match s.projection.projection.sections.get("summary") {
        Some(old) => PatchOp::Replace {
            section: "summary".into(),
            content: text,
            base_digest: content_digest(old),
            inputs: vec![],
        },
        None => PatchOp::Add {
            section: "summary".into(),
            content: text,
            inputs: vec![],
        },
    };
    Patch {
        template_id: "dossier".into(),
        template_revision: "t1".into(),
        base_projection_revision: s.projection.projection.revision.clone(),
        base_policy: BasePolicy::TouchedSections,
        editor: "generator".into(),
        ops: vec![op],
        incorporates: BTreeSet::new(),
    }
}

fn no_investigation(_: &str, _: &NamespaceStore) -> WorkResult {
    WorkResult::NoOp
}

fn limits() -> Limits {
    Limits {
        max_queue: 8,
        max_depth: 4,
        max_calls_per_root: 50,
        max_cost_per_root: 50,
        max_retries: 2,
    }
}

/// Two heads: `dossier` over every failed approach, `brief` over `failed-a*`.
fn dispatcher(heads: &[(&str, &str, MaintainedState)], max_members: u32) -> Dispatcher {
    let mut d = Dispatcher::new(prerequisites(Some("coding-harness"))).unwrap();
    for (_, prefix, state) in heads {
        d.register(
            template(),
            Context::default(),
            selectors(prefix, max_members),
            state.clone(),
        )
        .unwrap();
    }
    d
}

fn two_heads() -> Vec<(&'static str, &'static str, MaintainedState)> {
    vec![
        ("dossier", "", draft("dossier")),
        ("brief", "a", draft("brief")),
    ]
}

fn maintenance(per_tick: usize, limits: Limits) -> Maintenance {
    Maintenance::new(
        dispatcher(&two_heads(), 100),
        "ctl",
        limits,
        per_tick,
        "maintenance:ctl",
    )
}

fn drain(m: &mut Maintenance, store: &NamespaceStore) -> usize {
    let mut ran = 0;
    for _ in 0..200 {
        let out = m.tick(store, &generator, &no_investigation);
        if out.is_empty() {
            return ran;
        }
        ran += out.len();
    }
    panic!("did not drain");
}

#[test]
fn commits_trigger_each_affected_head_once_and_a_cyclic_dependency_converges() {
    let (dir, store) = open("cycle");
    let mut m = maintenance(4, limits());
    m.depends_on("brief", "dossier");
    m.depends_on("dossier", "brief");

    capture(&store, "a1");
    capture(&store, "b1");
    let seen = m.observe(&store).unwrap();
    assert_eq!(seen.cursor, store.head_commit_seq());
    // a1 affects both heads, b1 only the dossier, which coalesces.
    assert_eq!(seen.admitted, 3);
    assert_eq!(m.ledger().pending().count(), 2);
    assert_eq!(m.observe(&store).unwrap().admitted, 0, "nothing new");

    drain(&mut m, &store);
    assert!(m.ledger().gaps().is_empty());
    assert_eq!(m.ledger().parked().count(), 0);
    let events = m.ledger().events();
    assert!(events.iter().any(|e| matches!(e, Event::NoOp { .. })));
    for id in ["dossier", "brief"] {
        let r = m.read(&store, id, 0).unwrap().unwrap();
        assert_eq!(r.freshness, Freshness::Current, "{id}");
    }
    assert_eq!(
        m.read(&store, "brief", 0)
            .unwrap()
            .unwrap()
            .projection
            .sections["summary"],
        "Inputs: records/failed-a1."
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rule_revision_is_one_operation_however_often_it_is_announced() {
    let (dir, store) = open("rule");
    let mut m = maintenance(4, limits());
    capture(&store, "a1");
    let seq = store.head_commit_seq();
    let first = m.rule_revised("policy", "p2", OpKind::Refresh, &["dossier", "brief"], seq);
    assert!(first.iter().all(|a| matches!(a, Admission::Queued(_))));
    let again = m.rule_revised("policy", "p2", OpKind::Refresh, &["dossier", "brief"], seq);
    assert!(again.iter().all(|a| matches!(a, Admission::Duplicate(_))));
    assert_eq!(drain(&mut m, &store), 2);
    // The commits behind the revision are already reconciled: refreshing again is a no-op.
    m.observe(&store).unwrap();
    drain(&mut m, &store);
    assert!(m.ledger().gaps().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_busy_ledger_holds_the_cursor_and_loses_no_commit() {
    let (dir, store) = open("busy");
    let mut m = maintenance(
        4,
        Limits {
            max_queue: 1,
            ..limits()
        },
    );
    capture(&store, "a1");
    let seen = m.observe(&store).unwrap();
    assert!(seen.busy, "the second head did not fit");
    assert_eq!(seen.cursor, 0, "the commit is not passed over");
    drain(&mut m, &store);
    let seen = m.observe(&store).unwrap();
    assert!(!seen.busy);
    assert_eq!(seen.cursor, store.head_commit_seq());
    drain(&mut m, &store);
    assert!(m.ledger().gaps().is_empty());
    for id in ["dossier", "brief"] {
        assert!(m
            .read(&store, id, 0)
            .unwrap()
            .unwrap()
            .freshness
            .is_current());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_merge_burst_under_throttling_pause_and_restart_reconciles_without_starving_reads() {
    let (dir, store) = open("burst");
    let state_file = dir.join("maintenance.json");
    let mut m = maintenance(1, limits());
    m.depends_on("brief", "dossier");
    capture(&store, "a0");
    m.observe(&store).unwrap();
    drain(&mut m, &store);
    let settled = m.read(&store, "dossier", 0).unwrap().unwrap();
    assert!(settled.freshness.is_current());

    // Paused: a burst of thirty merges is admitted and coalesced, not run.
    m.pause();
    for i in 1..=30 {
        capture(
            &store,
            &format!("{}{i}", if i % 2 == 0 { "a" } else { "b" }),
        );
        m.observe(&store).unwrap();
        // Interactive reads answer at once, truthfully stale, content intact.
        let r = m.read(&store, "dossier", 0).unwrap().unwrap();
        assert!(matches!(r.freshness, Freshness::Stale(_)), "{i}");
        assert_eq!(r.projection, settled.projection);
    }
    assert!(m.tick(&store, &generator, &no_investigation).is_empty());
    assert_eq!(
        m.ledger().pending().count(),
        2,
        "thirty merges, two targets"
    );
    let head = store.head_commit_seq();
    for p in m.ledger().pending() {
        assert_eq!(p.frontier, head, "the highest frontier survives coalescing");
    }

    // One operation runs, then the process restarts with the other queued.
    m.resume();
    assert_eq!(m.tick(&store, &generator, &no_investigation).len(), 1);
    m.save(&state_file).unwrap();
    let heads: Vec<_> = two_heads()
        .into_iter()
        .map(|(id, prefix, _)| (id, prefix, m.dispatcher().state(id).unwrap().clone()))
        .collect();
    drop(m);

    let mut m =
        Maintenance::restore(dispatcher(&heads, 100), &state_file, 1, "maintenance:ctl").unwrap();
    m.depends_on("brief", "dossier");
    assert!(m.ledger().gaps().iter().all(|g| g.state != GapState::Lost));
    assert_eq!(m.observe(&store).unwrap().admitted, 0, "cursor survived");
    let mut ticks = 0;
    loop {
        let ran = m.tick(&store, &generator, &no_investigation);
        assert!(ran.len() <= 1, "throttled to one operation per tick");
        // A read between every tick, never waiting on maintenance.
        let r = m.read(&store, "brief", 0).unwrap().unwrap();
        assert!(matches!(
            r.freshness,
            Freshness::Current | Freshness::Stale(_)
        ));
        if ran.is_empty() {
            break;
        }
        ticks += 1;
        assert!(ticks < 20);
    }
    assert!(m.ledger().gaps().is_empty());
    for id in ["dossier", "brief"] {
        let r = m.read(&store, id, 0).unwrap().unwrap();
        assert!(r.freshness.is_current(), "{id}: {:?}", r.freshness);
        assert_eq!(r.covered_through, head);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failing_retrieval_parks_with_owner_and_reason_and_resumes_after_repair() {
    let (dir, store) = open("park");
    let mut m = Maintenance::new(
        dispatcher(&[("dossier", "", draft("dossier"))], 0),
        "ctl",
        limits(),
        4,
        "maintenance:ctl",
    );
    capture(&store, "a1");
    m.observe(&store).unwrap();
    drain(&mut m, &store);
    let parked: Vec<_> = m.ledger().parked().cloned().collect();
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].owner, "maintenance:ctl");
    assert!(matches!(
        &parked[0].reason,
        ParkReason::RetriesExhausted { attempts: 3, last_error } if last_error.contains("more than 0 members")
    ));
    let r = m.read(&store, "dossier", 0).unwrap().unwrap();
    assert!(!r.freshness.is_current(), "never current while parked");
    assert!(matches!(r.last_refresh, RefreshStatus::Failed { .. }));

    // The owner repairs the selector bound and resumes.
    m.dispatcher_mut()
        .register(
            template(),
            Context::default(),
            selectors("", 100),
            draft("dossier"),
        )
        .unwrap();
    assert!(m.unpark(OpKind::Refresh, "dossier", "operator"));
    drain(&mut m, &store);
    assert!(m.ledger().gaps().is_empty());
    assert!(m
        .read(&store, "dossier", 0)
        .unwrap()
        .unwrap()
        .freshness
        .is_current());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_investigation_records_a_contradiction_as_a_proposal_request_and_changes_no_head() {
    let (dir, store) = open("investigate");
    let mut m = maintenance(4, limits());
    capture(&store, "a1");
    m.observe(&store).unwrap();
    drain(&mut m, &store);
    let before = m.read(&store, "brief", 0).unwrap().unwrap();

    let finding = Finding {
        record: "records/failed-a1".into(),
        base_revision: "r1".into(),
        claim: "a1 now succeeds".into(),
        evidence: BTreeSet::from(["delivery-7".to_string()]),
    };
    let investigate = |_: &str, _: &NamespaceStore| WorkResult::Contradiction(finding.clone());
    for revision in ["p1", "p2", "p3"] {
        m.rule_revised(
            "policy",
            revision,
            OpKind::Investigate,
            &["records/failed-a1"],
            store.head_commit_seq(),
        );
        m.tick(&store, &generator, &investigate);
    }
    let requests: Vec<_> = m.ledger().proposal_requests().cloned().collect();
    assert_eq!(requests.len(), 1, "repetition is one request, not three");
    assert_eq!(requests[0].operations.len(), 3);
    let after = m.read(&store, "brief", 0).unwrap().unwrap();
    assert_eq!(after.projection, before.projection);
    assert!(after.freshness.is_current());
    let _ = std::fs::remove_dir_all(&dir);
}

// --- ctx-support-profile: flowd owns challenge operations -------------------

fn support_case(id: &str, at: u64) -> contextctl::support::challenge::OriginatingCase {
    contextctl::support::challenge::OriginatingCase {
        case_id: id.into(),
        external_ref: format!("zendesk:{id}"),
        customer: "acme".into(),
        observed_at: at,
        disclosure: contextctl::schema::Disclosure::default(),
    }
}

fn support_spec(id: &str, deadline: u64) -> contextctl::support::challenge::ChallengeSpec {
    contextctl::support::challenge::ChallengeSpec {
        id: id.into(),
        target: "records/failed-a1".into(),
        claim: "a1 now succeeds".into(),
        owner: None,
        target_authority: "policy-owner".into(),
        deadline,
        external_case_ref: "jira:SUP-1".into(),
        case: support_case(id, 10),
    }
}

#[test]
fn flowd_runs_challenge_investigations_and_escalations_durably_across_a_restart() {
    use forge_flowd::context_support::SupportOperations;
    let (dir, store) = open("support");
    // A one-slot queue: the second challenge's investigation waits, it is
    // never dropped.
    let mut m = maintenance(
        4,
        Limits {
            max_queue: 1,
            ..limits()
        },
    );
    let mut ops = SupportOperations::new();
    ops.book_mut().open(support_spec("ch-1", 100), 0);
    let mut second = support_spec("ch-2", 100);
    second.target = "records/failed-a2".into();
    ops.book_mut().open(second, 0);

    let tick = ops.tick(&mut m, store.head_commit_seq(), 50);
    assert_eq!((tick.admitted, tick.deferred), (1, 1));
    assert!(tick.escalated.is_empty());
    assert_eq!(drain(&mut m, &store), 1);

    // Restart: the deferred investigation and the book come back.
    let path = dir.join("support.json");
    ops.save(&path).unwrap();
    let mut ops = SupportOperations::restore(&path).unwrap();
    let tick = ops.tick(&mut m, store.head_commit_seq(), 100);
    assert_eq!((tick.admitted, tick.deferred), (1, 0));
    // Both deadlines have passed with no owner: escalated once each.
    assert_eq!(tick.escalated.len(), 2);
    assert!(tick.escalated.iter().all(|e| e.reason == "no owner"));
    assert!(ops
        .tick(&mut m, store.head_commit_seq(), 200)
        .escalated
        .is_empty());
    assert_eq!(drain(&mut m, &store), 1);

    // A recurrence after rejection reopens: a new generation is new work
    // the ledger admits rather than deduplicates.
    let c = ops.book_mut().get_mut("ch-1").unwrap();
    c.reject("olivia", "not reproducible", 210).unwrap();
    assert!(c.report_recurrence(support_case("c9", 220), 220));
    let tick = ops.tick(&mut m, store.head_commit_seq(), 230);
    assert_eq!(tick.admitted, 1);
    // The reopened challenge is past its deadline again: escalated again.
    assert_eq!(
        tick.escalated
            .iter()
            .map(|e| e.challenge.as_str())
            .collect::<Vec<_>>(),
        vec!["ch-1"]
    );
    assert_eq!(drain(&mut m, &store), 1);
    assert_eq!(ops.escalations().len(), 3);
    let saved = dir.join("support-2.json");
    ops.save(&saved).unwrap();
    assert_eq!(SupportOperations::restore(&saved).unwrap(), ops);
    let _ = std::fs::remove_dir_all(&dir);
}
