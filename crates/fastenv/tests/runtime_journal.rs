//! The runtime journal and restart recovery (feature `fastenv-runtime-journal-recovery`).
//!
//! These are unit and integration tests of `fastenv::journal` and
//! `fastenv::recovery`. No fastenv server and no container runs. The fake
//! world stands in for the host process table, and one test group runs real
//! child processes through the Linux probe. Evidence is advisory
//! (developer host), not a protected profile.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fastenv::backend::*;
use fastenv::journal::*;
use fastenv::recovery::*;
use serde_json::{json, Value};

// ---- helpers ----------------------------------------------------------------

const P: &str = "principal-a";
const BOOT: &str = "boot-1";
const CG: &str = "/fastenv";

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

struct Clk(AtomicU64);
impl Clock for Clk {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn clock() -> Arc<Clk> {
    Arc::new(Clk(AtomicU64::new(1_000_000)))
}

fn opts(clk: &Arc<Clk>, boot: &str) -> Options {
    let mut o = Options::new(boot, CG);
    o.clock = clk.clone();
    o.reserve_bytes = 4096;
    o
}

fn tmp() -> tempfile::TempDir {
    let base = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
    tempfile::Builder::new()
        .prefix("fastenv-journal-")
        .tempdir_in(base)
        .unwrap()
}

fn scope(s: &str) -> Scope {
    Scope {
        deployment_id: DeploymentId::parse("shop").unwrap(),
        service_id: ServiceId::parse(s).unwrap(),
    }
}

fn spec(cmd: &str) -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: format!("sha256:{}", "a".repeat(64)),
        },
        command: vec![cmd.into()],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits::default(),
        tier: "grant".into(),
        profile: "native-worker".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

fn env(
    session: u64,
    request: u64,
    svc: &str,
    gen: Option<u64>,
    inc: Option<&str>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: 1,
        session: SessionId::parse(&uuid(session)).unwrap(),
        request: RequestId::parse(&uuid(request)).unwrap(),
        scope: scope(svc),
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.map(|i| IncarnationId::parse(i).unwrap()),
        body,
    }
}

fn sess(n: u64) -> SessionId {
    SessionId::parse(&uuid(n)).unwrap()
}

fn req(n: u64) -> RequestId {
    RequestId::parse(&uuid(n)).unwrap()
}

fn open(dir: &Path, clk: &Arc<Clk>) -> (Journal, Recovery) {
    Journal::open(dir, opts(clk, BOOT)).unwrap()
}

fn fresh(b: Begin) -> Ticket {
    match b {
        Begin::Fresh(t) => t,
        other => panic!("expected an operation to start, got {other:?}"),
    }
}

fn identity(pid: u32, inc: &IncarnationId) -> ProcessIdentity {
    ProcessIdentity {
        boot_id: BOOT.into(),
        pid,
        start_time: 5000 + pid as u64,
        cgroup: format!("{CG}/{}", cgroup_name(inc)),
    }
}

/// Create a service, prepare and activate one incarnation. Returns its ID.
fn running(j: &Journal, svc: &str, base: u64, pid: u32) -> IncarnationId {
    let t = fresh(
        j.begin(
            P,
            &env(
                1,
                base,
                svc,
                None,
                None,
                Mutation::Create {
                    spec: spec("/bin/a"),
                },
            ),
        )
        .unwrap(),
    );
    j.allocate_generation(&t, &spec("/bin/a")).unwrap();
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    prepare_and_activate(j, svc, base + 1, 1, pid)
}

fn prepare_and_activate(j: &Journal, svc: &str, base: u64, gen: u64, pid: u32) -> IncarnationId {
    let t = fresh(
        j.begin(P, &env(1, base, svc, Some(gen), None, Mutation::Prepare))
            .unwrap(),
    );
    let id = j.allocate_incarnation(&t).unwrap();
    j.transition(&id, Lifecycle::Preparing, None, None).unwrap();
    j.record_identity(&id, identity(pid, &id)).unwrap();
    j.complete(
        &t,
        Outcome::Succeeded(json!({ "incarnation": id })),
        Some((id.clone(), Lifecycle::Prepared, None)),
    )
    .unwrap();
    let a = fresh(
        j.begin(
            P,
            &env(
                1,
                base + 1,
                svc,
                Some(gen),
                Some(id.as_str()),
                Mutation::Activate,
            ),
        )
        .unwrap(),
    );
    j.transition(&id, Lifecycle::Activating, None, None)
        .unwrap();
    j.complete(
        &a,
        Outcome::Succeeded(json!({})),
        Some((id.clone(), Lifecycle::Running, None)),
    )
    .unwrap();
    id
}

fn session_open(j: &Journal) {
    j.open_session(P, &sess(1)).unwrap();
}

// ---- dedup, sessions, unknown ----------------------------------------------

#[test]
fn a_repeated_request_returns_the_stored_result_and_never_runs_again() {
    let d = tmp();
    let (j, _) = open(d.path(), &clock());
    session_open(&j);
    let e = env(
        1,
        10,
        "web",
        None,
        None,
        Mutation::Create {
            spec: spec("/bin/a"),
        },
    );
    let t = fresh(j.begin(P, &e).unwrap());
    j.allocate_generation(&t, &spec("/bin/a")).unwrap();
    j.complete(&t, Outcome::Succeeded(json!({ "ok": 1 })), None)
        .unwrap();
    match j.begin(P, &e).unwrap() {
        Begin::Replay(op) => assert!(op.is_succeeded()),
        other => panic!("a repeat must replay, got {other:?}"),
    }
    // A pending operation also replays as pending.
    let e2 = env(1, 11, "web", Some(1), None, Mutation::Prepare);
    let _t2 = fresh(j.begin(P, &e2).unwrap());
    match j.begin(P, &e2).unwrap() {
        Begin::Replay(op) => assert_eq!(op.state, OperationState::Pending),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_changed_body_or_a_foreign_session_or_request_is_refused() {
    let d = tmp();
    let (j, _) = open(d.path(), &clock());
    session_open(&j);
    j.open_session("principal-b", &sess(2)).unwrap();
    let e = env(
        1,
        10,
        "web",
        None,
        None,
        Mutation::Create {
            spec: spec("/bin/a"),
        },
    );
    fresh(j.begin(P, &e).unwrap());
    let changed = env(
        1,
        10,
        "web",
        None,
        None,
        Mutation::Create {
            spec: spec("/bin/evil"),
        },
    );
    assert!(matches!(
        j.begin(P, &changed),
        Err(JournalError::ChangedBody)
    ));
    // The same request ID under another session of the same principal.
    j.open_session(P, &sess(3)).unwrap();
    let moved = env(
        3,
        10,
        "web",
        None,
        None,
        Mutation::Create {
            spec: spec("/bin/a"),
        },
    );
    assert!(matches!(
        j.begin(P, &moved),
        Err(JournalError::RequestOwnedByOtherSession)
    ));
    // A stolen session handle: another principal presents session 1.
    assert!(matches!(
        j.begin("principal-b", &e),
        Err(JournalError::ForeignSession)
    ));
    assert!(matches!(
        j.open_session("principal-b", &sess(1)),
        Err(JournalError::ForeignSession)
    ));
    // Another principal cannot query the operation either.
    assert!(j.operation("principal-b", &req(10)).is_none());
}

#[test]
fn an_unseen_closed_or_expired_session_is_refused_for_every_request() {
    let d = tmp();
    let clk = clock();
    let (j, _) = open(d.path(), &clk);
    let e = env(
        1,
        10,
        "web",
        None,
        None,
        Mutation::Create {
            spec: spec("/bin/a"),
        },
    );
    assert!(matches!(j.begin(P, &e), Err(JournalError::SessionUnknown)));
    session_open(&j);
    let t = fresh(j.begin(P, &e).unwrap());
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    // Closing is durable, and survives a restart.
    j.close_session(P, &sess(1)).unwrap();
    assert!(matches!(j.begin(P, &e), Err(JournalError::SessionExpired)));
    let fresh_req = env(
        1,
        99,
        "web",
        None,
        None,
        Mutation::Pull {
            image: spec("/x").image,
        },
    );
    assert!(matches!(
        j.begin(P, &fresh_req),
        Err(JournalError::SessionExpired)
    ));
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert!(matches!(j.begin(P, &e), Err(JournalError::SessionExpired)));
    assert!(matches!(
        j.open_session(P, &sess(1)),
        Err(JournalError::SessionExpired)
    ));
    // The stored result stays queryable inside the retry window.
    assert!(j.operation(P, &req(10)).unwrap().is_succeeded());
    // An open session past 24 hours refuses unseen IDs too.
    j.open_session(P, &sess(5)).unwrap();
    clk.0.fetch_add(24 * 3600 * 1000 + 1, Ordering::SeqCst);
    let late = env(
        5,
        77,
        "web",
        None,
        None,
        Mutation::Pull {
            image: spec("/x").image,
        },
    );
    assert!(matches!(
        j.begin(P, &late),
        Err(JournalError::SessionExpired)
    ));
}

#[test]
fn a_crash_after_intent_leaves_exec_unknown_and_it_is_never_run_again() {
    let d = tmp();
    let clk = clock();
    let (j, _) = open(d.path(), &clk);
    session_open(&j);
    let id = running(&j, "web", 20, 4242);
    let ex = env(
        1,
        30,
        "web",
        Some(1),
        Some(id.as_str()),
        Mutation::Exec {
            command: vec!["marker".into()],
            limits: Limits::default(),
        },
    );
    let _t = fresh(j.begin(P, &ex).unwrap());
    // The effect may have run. The daemon dies before the result.
    drop(j);
    let (j, rec) = open(d.path(), &clk);
    assert_eq!(rec.interrupted, vec![req(30)]);
    match j.begin(P, &ex).unwrap() {
        Begin::Replay(op) => assert!(op.is_unknown(), "exec must stay unknown"),
        other => panic!("exec must not run again: {other:?}"),
    }
    // Asking again, even after more restarts, still does not run it.
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert!(matches!(j.begin(P, &ex).unwrap(), Begin::Replay(op) if op.is_unknown()));
    // Abandoning is audited and needs an actor.
    assert!(j
        .resolve(P, &req(30), ResolveOutcome::Abandoned, " ", "n")
        .is_err());
    let op = j
        .resolve(
            P,
            &req(30),
            ResolveOutcome::Abandoned,
            "operator-1",
            "checked the marker",
        )
        .unwrap();
    assert!(
        matches!(op.state, OperationState::Failed { ref reason } if reason.contains("operator-1"))
    );
    assert_eq!(
        j.resolution(&req(30)),
        Some(("operator-1".into(), "checked the marker".into()))
    );
    // The abandoned request does not run under a new session either.
    j.open_session(P, &sess(9)).unwrap();
    let moved = env(9, 30, "web", Some(1), Some(id.as_str()), ex.body.clone());
    assert!(matches!(
        j.begin(P, &moved),
        Err(JournalError::RequestOwnedByOtherSession)
    ));
    // A resolved operation cannot be resolved twice.
    assert!(matches!(
        j.resolve(
            P,
            &req(30),
            ResolveOutcome::Abandoned,
            "operator-1",
            "again"
        ),
        Err(JournalError::NotUnknown)
    ));
}

#[test]
fn an_interrupted_idempotent_operation_is_unknown_too_until_a_caller_resolves_it() {
    let d = tmp();
    let clk = clock();
    let (j, _) = open(d.path(), &clk);
    session_open(&j);
    let id = running(&j, "web", 20, 4242);
    let stop = env(
        1,
        40,
        "web",
        Some(1),
        Some(id.as_str()),
        Mutation::Stop { grace_secs: 5 },
    );
    let t = fresh(j.begin(P, &stop).unwrap());
    // While it is in flight, a repeat replays as pending.
    assert!(
        matches!(j.begin(P, &stop).unwrap(), Begin::Replay(op) if op.state == OperationState::Pending)
    );
    drop(j);
    let (j, rec) = open(d.path(), &clk);
    assert_eq!(rec.interrupted, vec![req(40)]);
    // "Never retried automatically": the same request ID is not driven again, even for stop.
    assert!(matches!(j.begin(P, &stop).unwrap(), Begin::Replay(op) if op.is_unknown()));
    // The old ticket is dead.
    assert!(matches!(
        j.complete(&t, Outcome::Succeeded(json!({})), None),
        Err(JournalError::NotPending)
    ));
    // A caller resolves it as succeeded, with evidence, and the answer is stored.
    let op = j
        .resolve(
            P,
            &req(40),
            ResolveOutcome::Succeeded {
                result: json!({ "observed": "exited" }),
            },
            "operator-2",
            "pidfd showed exit",
        )
        .unwrap();
    assert!(op.is_succeeded());
    assert!(matches!(j.begin(P, &stop).unwrap(), Begin::Replay(op) if op.is_succeeded()));
    // A completed ticket completes once.
    let ex = env(
        1,
        41,
        "web",
        Some(1),
        Some(id.as_str()),
        Mutation::Signal { signal: 0 },
    );
    let t = fresh(j.begin(P, &ex).unwrap());
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    assert!(matches!(
        j.complete(&t, Outcome::Succeeded(json!({})), None),
        Err(JournalError::NotPending)
    ));
}

// ---- generations and incarnations ------------------------------------------

#[test]
fn a_stale_request_cannot_target_a_replacement() {
    let d = tmp();
    let (j, _) = open(d.path(), &clock());
    session_open(&j);
    let a = running(&j, "web", 20, 4001);
    // Replace: generation 1 -> 2, compare and swap.
    let r = env(
        1,
        30,
        "web",
        Some(1),
        None,
        Mutation::Replace {
            spec: spec("/bin/b"),
        },
    );
    let t = fresh(j.begin(P, &r).unwrap());
    assert_eq!(j.allocate_generation(&t, &spec("/bin/b")).unwrap().get(), 2);
    // Allocating again for the same request returns the same generation.
    assert_eq!(j.allocate_generation(&t, &spec("/bin/b")).unwrap().get(), 2);
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    // A second replace that still expects generation 1 loses.
    let r2 = env(
        1,
        31,
        "web",
        Some(1),
        None,
        Mutation::Replace {
            spec: spec("/bin/c"),
        },
    );
    assert!(matches!(
        j.begin(P, &r2),
        Err(JournalError::StaleGeneration { current: 2 })
    ));
    // Generation 1 is immutable: its digest is the first spec's.
    assert_eq!(
        j.spec_digest_of(P, &scope("web"), Generation::new(1).unwrap()),
        Some(spec_digest(&spec("/bin/a")))
    );
    let b = prepare_and_activate(&j, "web", 40, 2, 4002);
    assert_ne!(a, b, "an incarnation ID is never reused");
    // A stale stop: it names the replacement but carries generation 1.
    let stale = env(
        1,
        50,
        "web",
        Some(1),
        Some(b.as_str()),
        Mutation::Stop { grace_secs: 1 },
    );
    assert!(matches!(
        j.begin(P, &stale),
        Err(JournalError::StaleGeneration { current: 2 })
    ));
    // A stop with no incarnation, only a name, is never authority.
    let named = env(
        1,
        51,
        "web",
        Some(2),
        None,
        Mutation::Stop { grace_secs: 1 },
    );
    assert!(matches!(
        j.begin(P, &named),
        Err(JournalError::UnknownIncarnation)
    ));
    // Another service's scope cannot name this incarnation.
    let foreign = env(
        1,
        52,
        "db",
        Some(2),
        Some(b.as_str()),
        Mutation::Stop { grace_secs: 1 },
    );
    assert!(matches!(
        j.begin(P, &foreign),
        Err(JournalError::UnknownIncarnation)
    ));
    // Another principal cannot either, even with the same labels.
    j.open_session("principal-b", &sess(2)).unwrap();
    let other = env(
        2,
        53,
        "web",
        Some(2),
        Some(b.as_str()),
        Mutation::Stop { grace_secs: 1 },
    );
    assert!(matches!(
        j.begin("principal-b", &other),
        Err(JournalError::UnknownIncarnation)
    ));
    // The right stop of the old incarnation affects only the old one.
    let ok = env(
        1,
        54,
        "web",
        Some(1),
        Some(a.as_str()),
        Mutation::Stop { grace_secs: 1 },
    );
    let t = fresh(j.begin(P, &ok).unwrap());
    assert_eq!(t.incarnation.as_ref(), Some(&a));
    j.transition(&a, Lifecycle::Stopping, None, None).unwrap();
    j.complete(
        &t,
        Outcome::Succeeded(json!({})),
        Some((a.clone(), Lifecycle::Exited, Some(ExitView::Code(0)))),
    )
    .unwrap();
    assert_eq!(j.incarnation(&b).unwrap().lifecycle, Lifecycle::Running);
    // A retired incarnation takes no more operations.
    let again = env(
        1,
        55,
        "web",
        Some(1),
        Some(a.as_str()),
        Mutation::Exec {
            command: vec!["x".into()],
            limits: Limits::default(),
        },
    );
    assert!(matches!(
        j.begin(P, &again),
        Err(JournalError::IncarnationState(Lifecycle::Exited))
    ));
    // A second live incarnation of the running generation is refused.
    let p2 = env(1, 56, "web", Some(2), None, Mutation::Prepare);
    assert!(matches!(
        j.begin(P, &p2),
        Err(JournalError::IncarnationLive)
    ));
    // Create over an existing service is refused.
    let c = env(
        1,
        57,
        "web",
        None,
        None,
        Mutation::Create {
            spec: spec("/bin/a"),
        },
    );
    assert!(matches!(j.begin(P, &c), Err(JournalError::AlreadyExists)));
}

#[test]
fn activation_waits_for_a_durable_identity_and_the_identity_must_be_ours() {
    let d = tmp();
    let (j, _) = open(d.path(), &clock());
    session_open(&j);
    let t = fresh(
        j.begin(
            P,
            &env(
                1,
                10,
                "web",
                None,
                None,
                Mutation::Create {
                    spec: spec("/bin/a"),
                },
            ),
        )
        .unwrap(),
    );
    j.allocate_generation(&t, &spec("/bin/a")).unwrap();
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    let t = fresh(
        j.begin(P, &env(1, 11, "web", Some(1), None, Mutation::Prepare))
            .unwrap(),
    );
    let id = j.allocate_incarnation(&t).unwrap();
    j.transition(&id, Lifecycle::Preparing, None, None).unwrap();
    // No identity yet: the barrier cannot be released.
    assert!(matches!(
        j.transition(&id, Lifecycle::Activating, None, None),
        Err(JournalError::IllegalTransition { .. }) | Err(JournalError::IdentityNotDurable)
    ));
    let mut bad = identity(77, &id);
    bad.boot_id = "another-boot".into();
    assert!(matches!(
        j.record_identity(&id, bad),
        Err(JournalError::BadIdentity(_))
    ));
    let mut bad = identity(77, &id);
    bad.cgroup = format!("{CG}/inc-{}", uuid(999));
    assert!(matches!(
        j.record_identity(&id, bad),
        Err(JournalError::BadIdentity(_))
    ));
    j.record_identity(&id, identity(77, &id)).unwrap();
    // The identity is immutable once recorded.
    assert!(j.record_identity(&id, identity(78, &id)).is_err());
    j.complete(
        &t,
        Outcome::Succeeded(json!({})),
        Some((id.clone(), Lifecycle::Prepared, None)),
    )
    .unwrap();
    // An illegal lifecycle move is refused.
    assert!(matches!(
        j.transition(&id, Lifecycle::Running, None, None),
        Err(JournalError::IllegalTransition { .. })
    ));
}

#[test]
fn the_lifecycle_diagram_is_enforced() {
    use Lifecycle::*;
    assert!(can_transition(Created, Preparing));
    assert!(can_transition(Prepared, Activating));
    assert!(can_transition(Running, Stopping));
    assert!(!can_transition(Created, Running), "no skipping the barrier");
    assert!(
        !can_transition(Exited, Running),
        "an exited incarnation never restarts"
    );
    assert!(!can_transition(Removed, Created));
    assert!(!can_transition(Running, Prepared));
    assert!(
        !can_transition(Uncertain, Removed),
        "uncertain ownership is never removed"
    );
    let d = tmp();
    let (j, _) = open(d.path(), &clock());
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    assert!(matches!(
        j.transition(&id, Lifecycle::Prepared, None, None),
        Err(JournalError::IllegalTransition { .. })
    ));
    let rm = env(1, 70, "web", Some(1), Some(id.as_str()), Mutation::Remove);
    assert!(matches!(
        j.begin(P, &rm),
        Err(JournalError::IncarnationState(Lifecycle::Running))
    ));
}

/// Feature `fastenv-rollback-leaves-no-orphaned-scope`: a scope whose only incarnation was removed holds nothing,
/// so the owner's `create` adopts it at the next generation, and the adoption replays after a restart. A scope
/// with a live incarnation is still refused `already-exists`.
#[test]
fn create_adopts_an_empty_scope_of_the_same_owner_and_refuses_a_live_one() {
    let d = tmp();
    let (j, _) = open(d.path(), &clock());
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    let c = |n: u64| {
        env(
            1,
            n,
            "web",
            None,
            None,
            Mutation::Create {
                spec: spec("/bin/b"),
            },
        )
    };
    // A scope with a live incarnation is not empty.
    assert!(matches!(
        j.begin(P, &c(80)),
        Err(JournalError::AlreadyExists)
    ));
    // The rollback ends and removes the only incarnation: the scope is empty.
    j.transition(&id, Lifecycle::Exited, Some(ExitView::Code(0)), None)
        .unwrap();
    j.transition(&id, Lifecycle::Removed, None, None).unwrap();
    let t = fresh(j.begin(P, &c(81)).unwrap());
    let g = j.allocate_generation(&t, &spec("/bin/b")).unwrap();
    assert_eq!(g.get(), 2, "the adopted scope continues its generations");
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    let again = prepare_and_activate(&j, "web", 90, 2, 4002);
    // A second create over the new live incarnation is refused.
    assert!(matches!(
        j.begin(P, &c(82)),
        Err(JournalError::AlreadyExists)
    ));
    drop(j);
    let (j2, _) = open(d.path(), &clock());
    assert_eq!(
        j2.incarnation(&again).unwrap().generation,
        Generation::new(2).unwrap(),
        "the adoption replays"
    );
}

// ---- corruption, torn tails, competing roots --------------------------------

fn log_path(d: &Path) -> PathBuf {
    d.join("journal.log")
}

fn populated(d: &Path, clk: &Arc<Clk>) {
    let (j, _) = open(d, clk);
    session_open(&j);
    running(&j, "web", 20, 4001);
}

#[test]
fn a_torn_final_record_is_dropped_and_a_corrupt_history_is_refused() {
    let d = tmp();
    let clk = clock();
    populated(d.path(), &clk);
    let good = std::fs::read(log_path(d.path())).unwrap();

    // Torn: the final record has no newline. It is ignored, and the log is repaired.
    let mut torn = good.clone();
    let cut = torn.len() - 7;
    torn.truncate(cut);
    std::fs::write(log_path(d.path()), &torn).unwrap();
    let (j, rec) = open(d.path(), &clk);
    assert!(rec.torn_tail_bytes > 0);
    assert!(j.verify().is_ok());
    drop(j);

    // A flipped byte inside an early record is corruption.
    let mut flipped = good.clone();
    let at = flipped.iter().position(|b| *b == b'\n').unwrap() + 40;
    flipped[at] ^= 0x01;
    std::fs::write(log_path(d.path()), &flipped).unwrap();
    assert!(matches!(
        Journal::open(d.path(), opts(&clk, BOOT)),
        Err(JournalError::Corrupt(_))
    ));

    // A deleted middle record breaks the chain.
    let lines: Vec<&[u8]> = good.split_inclusive(|b| *b == b'\n').collect();
    assert!(lines.len() > 5);
    let mut cutmid = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if i != 3 {
            cutmid.extend_from_slice(l);
        }
    }
    std::fs::write(log_path(d.path()), &cutmid).unwrap();
    assert!(matches!(
        Journal::open(d.path(), opts(&clk, BOOT)),
        Err(JournalError::Corrupt(_))
    ));

    // Two records swapped.
    let mut swapped: Vec<&[u8]> = lines.clone();
    swapped.swap(3, 4);
    std::fs::write(log_path(d.path()), swapped.concat()).unwrap();
    assert!(matches!(
        Journal::open(d.path(), opts(&clk, BOOT)),
        Err(JournalError::Corrupt(_))
    ));

    // A complete final record whose checksum is wrong is corruption, not a torn write.
    let mut bad_tail = good.clone();
    let n = bad_tail.len();
    bad_tail[n - 3] ^= 0x01;
    std::fs::write(log_path(d.path()), &bad_tail).unwrap();
    assert!(matches!(
        Journal::open(d.path(), opts(&clk, BOOT)),
        Err(JournalError::Corrupt(_))
    ));

    // Garbage is corruption.
    std::fs::write(log_path(d.path()), b"not a journal\n").unwrap();
    assert!(matches!(
        Journal::open(d.path(), opts(&clk, BOOT)),
        Err(JournalError::Corrupt(_))
    ));
}

#[test]
fn a_record_with_a_valid_checksum_but_a_malformed_id_is_corruption_not_a_panic() {
    use sha2::{Digest, Sha256};
    let d = tmp();
    let clk = clock();
    populated(d.path(), &clk);
    let text = std::fs::read_to_string(log_path(d.path())).unwrap();
    let last = text.lines().last().unwrap();
    let (prev_sum, json) = last.split_once('\t').unwrap();
    let seq = serde_json::from_str::<Value>(json).unwrap()["seq"]
        .as_u64()
        .unwrap();
    let forged = json!({
        "seq": seq + 1,
        "prev": prev_sum,
        "rec": {
            "t": "intent", "request": "not-a-uuid", "session": uuid(1), "principal": P,
            "digest": "sha256:x", "op": "pull",
            "scope": { "deployment_id": "shop", "service_id": "web" },
            "expected_generation": null, "incarnation": null, "at_ms": 1
        }
    })
    .to_string();
    let mut h = Sha256::new();
    h.update(prev_sum.as_bytes());
    h.update(b"\n");
    h.update(forged.as_bytes());
    let line = format!("{}\t{}\n", hex::encode(h.finalize()), forged);
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(log_path(d.path()))
        .unwrap();
    f.write_all(line.as_bytes()).unwrap();
    drop(f);
    assert!(matches!(
        Journal::open(d.path(), opts(&clk, BOOT)),
        Err(JournalError::Corrupt(_))
    ));
}

#[test]
fn a_second_daemon_on_the_same_root_or_cgroup_root_is_refused() {
    let d = tmp();
    let clk = clock();
    let (_j, _) = open(d.path(), &clk);
    assert!(matches!(
        Journal::open(d.path(), opts(&clk, BOOT)),
        Err(JournalError::Locked(_))
    ));
    drop(_j);
    // The same journal under another cgroup root is a competing root.
    let r = Journal::open(d.path(), {
        let mut o = opts(&clk, BOOT);
        o.cgroup_root = "/somebody-else".into();
        o
    });
    assert!(matches!(r, Err(JournalError::RootMismatch(_))));
    // The lock is released by drop, so the right daemon opens it.
    assert!(Journal::open(d.path(), opts(&clk, BOOT)).is_ok());
}

#[test]
fn compaction_keeps_state_and_survives_a_crash_between_its_steps() {
    let d = tmp();
    let clk = clock();
    let (j, _) = open(d.path(), &clk);
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    let before = j.snapshot(P);
    j.compact().unwrap();
    assert_eq!(std::fs::metadata(log_path(d.path())).unwrap().len(), 0);
    let ex = env(
        1,
        90,
        "web",
        Some(1),
        Some(id.as_str()),
        Mutation::Signal { signal: 10 },
    );
    let t = fresh(j.begin(P, &ex).unwrap());
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert!(j.operation(P, &req(90)).unwrap().is_succeeded());
    assert_eq!(j.snapshot(P).services, before.services);
    assert!(j.verify().is_ok());
    drop(j);

    // Crash after the snapshot is renamed and before the log is rewritten.
    let d2 = tmp();
    let hook: FaultHook = Arc::new(|kind, p, _| {
        if kind == "snapshot" && p == Point::AfterSync {
            Fault::Crash
        } else {
            Fault::None
        }
    });
    let mut o = opts(&clk, BOOT);
    o.fault = Some(hook);
    let (j, _) = Journal::open(d2.path(), o).unwrap();
    session_open(&j);
    running(&j, "web", 20, 4001);
    let want = j.snapshot(P).services;
    assert!(matches!(j.compact(), Err(JournalError::Crashed)));
    assert!(
        matches!(j.compact(), Err(JournalError::Crashed)),
        "a crashed instance refuses everything"
    );
    drop(j);
    let (j, rec) = open(d2.path(), &clk);
    assert!(
        rec.replayed_records > 0,
        "the overlapping log is verified and skipped"
    );
    assert_eq!(j.snapshot(P).services, want);
    // A damaged snapshot is refused.
    drop(j);
    let snap = std::fs::read_to_string(d2.path().join("snapshot.json")).unwrap();
    std::fs::write(d2.path().join("snapshot.json"), snap.replace("web", "wev")).unwrap();
    assert!(matches!(
        Journal::open(d2.path(), opts(&clk, BOOT)),
        Err(JournalError::Corrupt(_))
    ));
}

#[test]
fn automatic_compaction_bounds_the_log() {
    let d = tmp();
    let clk = clock();
    let mut o = opts(&clk, BOOT);
    o.compact_every = 20;
    let (j, _) = Journal::open(d.path(), o).unwrap();
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    for n in 0..30u64 {
        let ex = env(
            1,
            100 + n,
            "web",
            Some(1),
            Some(id.as_str()),
            Mutation::Signal { signal: 0 },
        );
        let t = fresh(j.begin(P, &ex).unwrap());
        j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    }
    let lines = std::fs::read(log_path(d.path()))
        .unwrap()
        .iter()
        .filter(|b| **b == b'\n')
        .count();
    assert!(
        lines < 25,
        "the log was compacted, it holds {lines} records"
    );
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert!(j.operation(P, &req(129)).unwrap().is_succeeded());
}

#[test]
fn prune_drops_old_terminal_results_but_keeps_unknown_ones() {
    let d = tmp();
    let clk = clock();
    let (j, _) = open(d.path(), &clk);
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    let ex = env(
        1,
        30,
        "web",
        Some(1),
        Some(id.as_str()),
        Mutation::Signal { signal: 1 },
    );
    let _t = fresh(j.begin(P, &ex).unwrap());
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert!(j.operation(P, &req(30)).unwrap().is_unknown());
    clk.0.fetch_add(25 * 3600 * 1000, Ordering::SeqCst);
    j.prune().unwrap();
    assert!(
        j.operation(P, &req(21)).is_none(),
        "an old terminal result is gone"
    );
    assert!(
        j.operation(P, &req(30)).unwrap().is_unknown(),
        "unknown is kept until reconciled"
    );
}

// ---- events -----------------------------------------------------------------

fn page(j: &Journal, after: u64) -> (Vec<Event>, u64) {
    match j.events(P, Cursor(after), 1000).unwrap() {
        EventPage::Events { events, next } => (events, next.0),
        EventPage::Gap { .. } => panic!("unexpected gap"),
    }
}

#[test]
fn events_replay_from_a_persisted_cursor_across_restarts() {
    let d = tmp();
    let clk = clock();
    let (j, _) = open(d.path(), &clk);
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    let (all, head) = page(&j, 0);
    assert!(
        all.windows(2).all(|w| w[0].cursor < w[1].cursor),
        "cursors are strictly increasing"
    );
    assert!(all
        .iter()
        .any(|e| e.kind == "lifecycle" && e.incarnation.as_ref() == Some(&id)));
    // A client applied the first half and persisted that cursor.
    let mid = all[all.len() / 2].cursor.0;
    drop(j);
    let (j, _) = open(d.path(), &clk);
    let (rest, head2) = page(&j, mid);
    assert_eq!(rest.first().unwrap().cursor.0, mid + 1);
    assert_eq!(head2, head, "the restart added no event");
    // Reading again from the same cursor delivers the same events (at least once, harmless).
    assert_eq!(page(&j, mid).0, rest);
    // Nothing new after the head.
    assert!(page(&j, head).0.is_empty());
    // A cursor from the future is refused.
    assert!(matches!(
        j.events(P, Cursor(head + 5), 10),
        Err(JournalError::CursorAhead)
    ));
    // Another principal sees none of these events.
    match j.events("principal-b", Cursor(0), 100).unwrap() {
        EventPage::Events { events, .. } => assert!(events.is_empty()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_lagging_subscriber_gets_an_explicit_gap_and_reconciles_from_a_snapshot() {
    let d = tmp();
    let clk = clock();
    let mut o = opts(&clk, BOOT);
    o.max_events = 8;
    let (j, _) = Journal::open(d.path(), o).unwrap();
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    match j.events(P, Cursor(1), 100).unwrap() {
        EventPage::Gap {
            snapshot_revision,
            earliest_cursor,
        } => {
            assert!(earliest_cursor.0 > 2);
            let snap = j.snapshot(P);
            assert!(snap.revision >= snapshot_revision);
            // The snapshot is the authority for live state: it still names the running incarnation.
            assert_eq!(snap.services[0].incarnation.as_ref(), Some(&id));
            assert_eq!(snap.services[0].lifecycle, Lifecycle::Running);
            // Resuming from the snapshot cursor works.
            assert!(matches!(
                j.events(P, snap.cursor, 10).unwrap(),
                EventPage::Events { ref events, .. } if events.is_empty()
            ));
        }
        other => panic!("expected a gap, got {other:?}"),
    }
    // The gap survives a restart.
    drop(j);
    let mut o = opts(&clk, BOOT);
    o.max_events = 8;
    let (j, _) = Journal::open(d.path(), o).unwrap();
    assert!(matches!(
        j.events(P, Cursor(1), 10).unwrap(),
        EventPage::Gap { .. }
    ));
}

// ---- denials ----------------------------------------------------------------

#[test]
fn a_refusal_leaves_an_attributable_record_without_the_request_body() {
    let d = tmp();
    let (j, _) = open(d.path(), &clock());
    session_open(&j);
    j.open_session("principal-b", &sess(2)).unwrap();
    let e = env(
        1,
        10,
        "web",
        None,
        None,
        Mutation::Create {
            spec: spec("/bin/launch-the-missiles"),
        },
    );
    // Principal b presents principal a's session.
    assert!(matches!(
        j.begin("principal-b", &e),
        Err(JournalError::ForeignSession)
    ));
    assert_eq!(
        j.denial_count("principal-b"),
        1,
        "attributed to the presenter"
    );
    assert_eq!(j.denial_count(P), 0);
    match j.events("principal-b", Cursor(0), 100).unwrap() {
        EventPage::Events { events, .. } => {
            let d = events
                .iter()
                .find(|e| e.kind == "denial")
                .expect("a denial event");
            assert_eq!(d.data["reason"], "session-foreign");
        }
        other => panic!("{other:?}"),
    }
    // The owner sees no event about the attacker's attempt.
    match j.events(P, Cursor(0), 100).unwrap() {
        EventPage::Events { events, .. } => assert!(events.iter().all(|e| e.kind != "denial")),
        other => panic!("{other:?}"),
    }
    let log = std::fs::read_to_string(log_path(d.path())).unwrap();
    assert!(log.contains("session-foreign"));
    assert!(
        !log.contains("launch-the-missiles"),
        "no request body in the journal"
    );
    // The denial survives a restart.
    drop(j);
    let (j, _) = open(d.path(), &clock());
    assert_eq!(j.denial_count("principal-b"), 1);
}

#[test]
fn a_flood_of_refusals_cannot_grow_the_log_without_bound() {
    let d = tmp();
    let (j, _) = open(d.path(), &clock());
    session_open(&j);
    let before = std::fs::metadata(log_path(d.path())).unwrap().len();
    for n in 0..400u64 {
        let stale = env(
            1,
            1000 + n,
            "web",
            Some(7),
            Some(&uuid(5)),
            Mutation::Stop { grace_secs: 1 },
        );
        assert!(j.begin(P, &stale).is_err());
    }
    assert_eq!(j.denial_count(P), MAX_DENIALS_PER_BOOT as u64);
    assert_eq!(j.denials_suppressed(), 400 - MAX_DENIALS_PER_BOOT as u64);
    let grown = std::fs::metadata(log_path(d.path())).unwrap().len() - before;
    assert!(grown < 256 * 700, "the log grew {grown} bytes");
}

// ---- revocations ------------------------------------------------------------

#[test]
fn a_revocation_is_durable_before_it_is_acknowledged() {
    let d = tmp();
    let clk = clock();
    let (j, _) = open(d.path(), &clk);
    j.revoke_token("tok-1", "job cancelled").unwrap();
    assert!(j.is_revoked("tok-1"));
    assert!(!j.is_revoked("tok-2"));
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert!(j.is_revoked("tok-1"), "a revocation survives a restart");
    // A crash during the revocation write: the caller sees no acknowledgement.
    drop(j);
    let hook: FaultHook = Arc::new(|kind, p, _| {
        if kind == "revoke" && p == Point::BeforeWrite {
            Fault::Crash
        } else {
            Fault::None
        }
    });
    let mut o = opts(&clk, BOOT);
    o.fault = Some(hook);
    let (j, _) = Journal::open(d.path(), o).unwrap();
    assert!(matches!(
        j.revoke_token("tok-9", "x"),
        Err(JournalError::Crashed)
    ));
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert!(
        !j.is_revoked("tok-9"),
        "never acknowledged, so never half-applied"
    );
}

// ---- disk pressure ----------------------------------------------------------

#[test]
fn a_full_disk_stops_new_work_and_a_terminal_record_uses_the_reserve() {
    let d = tmp();
    let clk = clock();
    let full = Arc::new(AtomicUsize::new(0));
    let f2 = full.clone();
    // While `full` is 1, a write fails with no space until the reserve is released
    // (the journal retries a terminal record once after it releases the reserve).
    let hook: FaultHook = Arc::new(move |_, p, attempt| {
        if f2.load(Ordering::SeqCst) == 1 && p == Point::BeforeWrite && attempt == 0 {
            Fault::NoSpace
        } else {
            Fault::None
        }
    });
    let mut o = opts(&clk, BOOT);
    o.fault = Some(hook);
    let (j, _) = Journal::open(d.path(), o).unwrap();
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    let ex = env(
        1,
        30,
        "web",
        Some(1),
        Some(id.as_str()),
        Mutation::Signal { signal: 1 },
    );
    let t = fresh(j.begin(P, &ex).unwrap());
    full.store(1, Ordering::SeqCst);
    // The terminal record is written from the reserve.
    let done = j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    assert!(done.durable, "the reserve made the terminal record durable");
    assert!(!d.path().join("reserve").exists(), "the reserve was spent");
    // New admission is refused: the disk is still full.
    let next = env(
        1,
        31,
        "web",
        Some(1),
        Some(id.as_str()),
        Mutation::Signal { signal: 2 },
    );
    assert!(matches!(j.begin(P, &next), Err(JournalError::Degraded(_))));
    assert!(j.degraded().is_some());
    // Killing unsafe work stays allowed: a stop's outcome with no space left anywhere is reported as not durable.
    drop(j);
}

#[test]
fn a_revocation_with_no_space_is_held_and_every_repeat_is_refused_until_it_is_written() {
    let d = tmp();
    let clk = clock();
    let full = Arc::new(AtomicUsize::new(0));
    let f2 = full.clone();
    let hook: FaultHook = Arc::new(move |_, p, _| {
        if f2.load(Ordering::SeqCst) == 1 && p == Point::BeforeWrite {
            Fault::NoSpace
        } else {
            Fault::None
        }
    });
    let mut o = opts(&clk, BOOT);
    o.fault = Some(hook);
    let (j, _) = Journal::open(d.path(), o).unwrap();
    j.revoke_token("tok-durable", "r").unwrap();
    full.store(1, Ordering::SeqCst);
    for _ in 0..3 {
        assert!(matches!(
            j.revoke_token("tok-held", "r"),
            Err(JournalError::Degraded(_))
        ));
        assert!(j.is_revoked("tok-held"));
        assert_eq!(j.undurable_count(), 1);
    }
    // A revocation that is already on disk stays a success.
    j.revoke_token("tok-durable", "r").unwrap();
    full.store(0, Ordering::SeqCst);
    j.revoke_token("tok-held", "r").unwrap();
    assert_eq!(j.undurable_count(), 0);
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert!(j.is_revoked("tok-held") && j.is_revoked("tok-durable"));
}

#[test]
fn a_terminal_outcome_with_no_space_at_all_is_reported_as_not_durable_then_flushed() {
    let d = tmp();
    let clk = clock();
    let full = Arc::new(AtomicUsize::new(0));
    let f2 = full.clone();
    // Every write fails while full: attempt 0 and the retry after the reserve is released.
    let hook: FaultHook = Arc::new(move |_, p, _| {
        if f2.load(Ordering::SeqCst) == 1 && p == Point::BeforeWrite {
            Fault::NoSpace
        } else {
            Fault::None
        }
    });
    let mut o = opts(&clk, BOOT);
    o.fault = Some(hook);
    let (j, _) = Journal::open(d.path(), o).unwrap();
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    let stop = env(
        1,
        30,
        "web",
        Some(1),
        Some(id.as_str()),
        Mutation::Stop { grace_secs: 1 },
    );
    let t = fresh(j.begin(P, &stop).unwrap());
    j.transition(&id, Lifecycle::Stopping, None, None).unwrap();
    full.store(1, Ordering::SeqCst);
    let done = j
        .complete(
            &t,
            Outcome::Succeeded(json!({})),
            Some((id.clone(), Lifecycle::Exited, Some(ExitView::Code(0)))),
        )
        .unwrap();
    assert!(
        !done.durable,
        "the outcome must be reported as not yet durable"
    );
    assert_eq!(j.undurable_count(), 1);
    assert!(
        done.operation.is_succeeded(),
        "the in-memory view is truthful"
    );
    // New work is refused.
    assert!(matches!(
        j.begin(P, &env(1, 31, "web", Some(1), None, Mutation::Prepare)),
        Err(JournalError::Degraded(_))
    ));
    // Space returns. The next terminal write flushes the held outcome first.
    full.store(0, Ordering::SeqCst);
    j.revoke_token("tok", "r").unwrap();
    assert_eq!(j.undurable_count(), 0);
    assert!(j.degraded().is_none());
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert!(j.operation(P, &req(30)).unwrap().is_succeeded());
    assert!(j.is_revoked("tok"));

    // If the daemon dies while an outcome is only in memory, recovery reads it as unknown.
    let d2 = tmp();
    let full = Arc::new(AtomicUsize::new(0));
    let f2 = full.clone();
    let hook: FaultHook = Arc::new(move |_, p, _| {
        if f2.load(Ordering::SeqCst) == 1 && p == Point::BeforeWrite {
            Fault::NoSpace
        } else {
            Fault::None
        }
    });
    let mut o = opts(&clk, BOOT);
    o.fault = Some(hook);
    let (j, _) = Journal::open(d2.path(), o).unwrap();
    session_open(&j);
    let id = running(&j, "web", 20, 4001);
    let stop = env(
        1,
        30,
        "web",
        Some(1),
        Some(id.as_str()),
        Mutation::Stop { grace_secs: 1 },
    );
    let t = fresh(j.begin(P, &stop).unwrap());
    full.store(1, Ordering::SeqCst);
    assert!(
        !j.complete(&t, Outcome::Succeeded(json!({})), None)
            .unwrap()
            .durable
    );
    drop(j);
    let (j, rec) = open(d2.path(), &clk);
    assert_eq!(rec.interrupted, vec![req(30)]);
    assert!(j.operation(P, &req(30)).unwrap().is_unknown());
}

// ---- the exhaustive crash matrix --------------------------------------------

/// The host: a process table and a log of every effect. It outlives a daemon crash.
#[derive(Clone, Default)]
struct World {
    procs: Arc<Mutex<BTreeMap<u32, Observed>>>,
    cgroups: Arc<Mutex<BTreeMap<String, Vec<u32>>>>,
    next_pid: Arc<AtomicU64>,
    marker: Arc<Mutex<Vec<String>>>,
    /// (request, incarnation) of every kill the daemon performed.
    kills: Arc<Mutex<Vec<(String, String)>>>,
    /// Processes by incarnation.
    owner: Arc<Mutex<BTreeMap<u32, String>>>,
}

impl World {
    fn spawn(&self, inc: &IncarnationId) -> u32 {
        let pid = 3000 + self.next_pid.fetch_add(1, Ordering::SeqCst) as u32;
        let cg = format!("{CG}/{}", cgroup_name(inc));
        self.procs.lock().unwrap().insert(
            pid,
            Observed {
                start_time: 5000 + pid as u64,
                cgroup: cg,
            },
        );
        self.cgroups
            .lock()
            .unwrap()
            .entry(cgroup_name(inc))
            .or_default()
            .push(pid);
        self.owner.lock().unwrap().insert(pid, inc.to_string());
        pid
    }
    fn kill(&self, request: &str, inc: &IncarnationId) {
        self.kills
            .lock()
            .unwrap()
            .push((request.to_owned(), inc.to_string()));
        let owner = self.owner.lock().unwrap().clone();
        for (pid, o) in owner {
            if o == inc.as_str() {
                self.procs.lock().unwrap().remove(&pid);
            }
        }
        self.cgroups.lock().unwrap().remove(&cgroup_name(inc));
    }
    fn alive_of(&self, inc: &str) -> bool {
        let owner = self.owner.lock().unwrap();
        let procs = self.procs.lock().unwrap();
        owner
            .iter()
            .any(|(pid, o)| o == inc && procs.contains_key(pid))
    }
}

struct FakePin {
    w: World,
    pid: u32,
    /// What the pin reports. `None` follows the process table.
    forced: Option<Option<Observed>>,
}

impl Pin for FakePin {
    fn observed(&self) -> std::io::Result<Option<Observed>> {
        if let Some(f) = &self.forced {
            return Ok(f.clone());
        }
        Ok(self.w.procs.lock().unwrap().get(&self.pid).cloned())
    }
    fn kill(&self) -> std::io::Result<()> {
        self.w
            .kills
            .lock()
            .unwrap()
            .push(("pin".into(), format!("pid-{}", self.pid)));
        self.w.procs.lock().unwrap().remove(&self.pid);
        Ok(())
    }
}

struct FakeProbe {
    w: World,
    boot: String,
    /// Report this at pin time instead of the table (a PID reused between observe and pin).
    swap_at_pin: Option<Observed>,
    fail_observe: bool,
}

impl FakeProbe {
    fn new(w: &World) -> FakeProbe {
        FakeProbe {
            w: w.clone(),
            boot: BOOT.into(),
            swap_at_pin: None,
            fail_observe: false,
        }
    }
}

impl ProcessProbe for FakeProbe {
    fn boot_id(&self) -> std::io::Result<String> {
        Ok(self.boot.clone())
    }
    fn observe(&self, pid: u32) -> std::io::Result<Option<Observed>> {
        if self.fail_observe {
            return Err(std::io::Error::other("proc unreadable"));
        }
        Ok(self.w.procs.lock().unwrap().get(&pid).cloned())
    }
    fn pin(&self, pid: u32) -> std::io::Result<Option<Box<dyn Pin>>> {
        if !self.w.procs.lock().unwrap().contains_key(&pid) {
            return Ok(None);
        }
        Ok(Some(Box::new(FakePin {
            w: self.w.clone(),
            pid,
            forced: self.swap_at_pin.clone().map(Some),
        })))
    }
    fn cgroup_pids(&self, name: &str) -> std::io::Result<Vec<u32>> {
        Ok(self
            .w
            .cgroups
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_default())
    }
    fn kill_cgroup(&self, name: &str) -> std::io::Result<()> {
        self.w
            .kills
            .lock()
            .unwrap()
            .push(("cgroup".into(), name.to_owned()));
        let pids = self
            .w
            .cgroups
            .lock()
            .unwrap()
            .remove(name)
            .unwrap_or_default();
        for p in pids {
            self.w.procs.lock().unwrap().remove(&p);
        }
        Ok(())
    }
    fn list_reserved(&self) -> std::io::Result<Vec<String>> {
        Ok(self.w.cgroups.lock().unwrap().keys().cloned().collect())
    }
}

struct Driver {
    dir: PathBuf,
    clk: Arc<Clk>,
    w: World,
    counter: Arc<AtomicUsize>,
    /// Fire `fault` at the hook call with this index.
    target: Option<(usize, Fault)>,
    fired: Arc<AtomicUsize>,
    trace: Arc<Mutex<Vec<(String, Point)>>>,
    j: Option<Journal>,
    restarts: usize,
    abandoned: Vec<u64>,
    /// The request ID currently used for a logical step. An abandoned step retries under a new one.
    alias: BTreeMap<u64, u64>,
}

impl Driver {
    fn new(dir: &Path, target: Option<(usize, Fault)>) -> Driver {
        Driver {
            dir: dir.to_path_buf(),
            clk: clock(),
            w: World::default(),
            counter: Arc::new(AtomicUsize::new(0)),
            target,
            fired: Arc::new(AtomicUsize::new(0)),
            trace: Arc::new(Mutex::new(vec![])),
            j: None,
            restarts: 0,
            abandoned: vec![],
            alias: BTreeMap::new(),
        }
    }

    fn start(&mut self) {
        self.j = None;
        let counter = self.counter.clone();
        let fired = self.fired.clone();
        let trace = self.trace.clone();
        let target = self.target;
        let hook: FaultHook = Arc::new(move |kind, p, attempt| {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                trace.lock().unwrap().push((kind.to_owned(), p));
            }
            match target {
                Some((i, f)) if i == n => {
                    let ok = match f {
                        Fault::Crash => true,
                        Fault::Torn | Fault::NoSpace => p == Point::BeforeWrite,
                        // The matrix targets no refusal.
                        Fault::None | Fault::Refuse => false,
                    };
                    if ok {
                        fired.fetch_add(1, Ordering::SeqCst);
                        f
                    } else {
                        Fault::None
                    }
                }
                _ => Fault::None,
            }
        });
        // A crash during open or recovery is a crash like any other: start again.
        let j = loop {
            assert!(self.restarts < 80, "restart never succeeded");
            let mut o = opts(&self.clk, BOOT);
            o.fault = Some(hook.clone());
            o.reserve_bytes = 0;
            let j = match Journal::open(&self.dir, o) {
                Ok((j, _)) => j,
                Err(JournalError::Crashed) | Err(JournalError::Degraded(_)) => {
                    self.restarts += 1;
                    continue;
                }
                Err(e) => panic!("the journal must reopen after any crash: {e}"),
            };
            // Restart recovery runs before any request.
            match j.open_session(P, &sess(1)) {
                Ok(()) => {}
                Err(JournalError::Crashed) | Err(JournalError::Degraded(_)) => {
                    self.restarts += 1;
                    continue;
                }
                Err(e) => panic!("session: {e}"),
            }
            match reconcile(&j, &FakeProbe::new(&self.w)) {
                Ok(_) => break j,
                Err(RecoveryError::Journal(JournalError::Crashed | JournalError::Degraded(_))) => {
                    self.restarts += 1;
                }
                Err(e) => panic!("reconcile after restart failed: {e}"),
            }
        };
        self.j = Some(j);
    }

    fn j(&self) -> &Journal {
        self.j.as_ref().unwrap()
    }

    /// The incarnation a prepare request produced, if it succeeded.
    fn rid(&self, logical: u64) -> u64 {
        self.alias.get(&logical).copied().unwrap_or(logical)
    }

    fn inc_of(&self, logical: u64) -> Option<IncarnationId> {
        match self.j().operation(P, &req(self.rid(logical)))?.state {
            OperationState::Succeeded { result } => result["incarnation"]
                .as_str()
                .and_then(|s| IncarnationId::parse(s).ok()),
            _ => None,
        }
    }

    /// Drive one envelope to the end of its effect. `Err(true)` means the daemon died.
    fn step(&self, e: &Envelope) -> Result<Option<Operation>, bool> {
        let j = self.j();
        let ticket = match j.begin(P, e) {
            Ok(Begin::Replay(op)) => return Ok(Some(op)),
            Ok(Begin::Fresh(t)) => t,
            Err(JournalError::Crashed) | Err(JournalError::Degraded(_)) => return Err(true),
            Err(_) => return Ok(None),
        };
        let r = self.effect(&ticket, e);
        match r {
            Ok(()) => Ok(j.operation(P, &e.request)),
            Err(JournalError::Crashed) | Err(JournalError::Degraded(_)) => Err(true),
            Err(_) => Ok(None),
        }
    }

    fn effect(&self, t: &Ticket, e: &Envelope) -> Result<(), JournalError> {
        let j = self.j.as_ref().unwrap();
        let w = self.w.clone();
        let rq = t.request.to_string();
        match &e.body {
            Mutation::Create { spec } | Mutation::Replace { spec } => {
                let g = j.allocate_generation(t, spec)?;
                j.complete(
                    t,
                    Outcome::Succeeded(json!({ "generation": g.get() })),
                    None,
                )?;
            }
            Mutation::Prepare => {
                let id = j.allocate_incarnation(t)?;
                j.transition(&id, Lifecycle::Preparing, None, None)?;
                let pid = w.spawn(&id);
                j.record_identity(&id, identity(pid, &id).with_start(5000 + pid as u64))?;
                j.complete(
                    t,
                    Outcome::Succeeded(json!({ "incarnation": id })),
                    Some((id, Lifecycle::Prepared, None)),
                )?;
            }
            Mutation::Activate => {
                let id = t.incarnation.clone().unwrap();
                j.transition(&id, Lifecycle::Activating, None, None)?;
                j.complete(
                    t,
                    Outcome::Succeeded(json!({})),
                    Some((id, Lifecycle::Running, None)),
                )?;
            }
            Mutation::Exec { .. } => {
                // The external effect, then the result.
                w.marker.lock().unwrap().push(rq);
                j.complete(t, Outcome::Succeeded(json!({})), None)?;
            }
            Mutation::Stop { .. } => {
                let id = t.incarnation.clone().unwrap();
                if j.incarnation(&id).map(|v| v.lifecycle) != Some(Lifecycle::Stopping) {
                    j.transition(&id, Lifecycle::Stopping, None, None)?;
                }
                // Kill exactly the incarnation the ticket names.
                w.kill(&rq, t.incarnation.as_ref().unwrap());
                j.complete(
                    t,
                    Outcome::Succeeded(json!({})),
                    Some((id, Lifecycle::Exited, Some(ExitView::Code(0)))),
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Drive one logical step. An unknown outcome is abandoned with an audit
    /// record. An `exec` is never retried. Any other step retries under a new request ID.
    fn run_step(
        &mut self,
        logical: u64,
        mk: &dyn Fn(u64) -> Option<Envelope>,
    ) -> Result<Option<Operation>, bool> {
        for _ in 0..3 {
            let rid = self.rid(logical);
            let Some(e) = mk(rid) else {
                return Ok(None);
            };
            match self.step(&e)? {
                Some(op) if op.is_unknown() => {
                    let r = self.j().resolve(
                        P,
                        &req(rid),
                        ResolveOutcome::Abandoned,
                        "operator",
                        "checked the host",
                    );
                    match r {
                        Err(JournalError::Crashed) | Err(JournalError::Degraded(_)) => {
                            return Err(true)
                        }
                        _ => {}
                    }
                    self.abandoned.push(rid);
                    if matches!(e.body, Mutation::Exec { .. }) {
                        return Ok(None);
                    }
                    self.alias.insert(logical, rid + 1000);
                }
                other => return Ok(other),
            }
        }
        Ok(None)
    }

    /// One pass over the whole scenario.
    fn pass(&mut self) -> Result<(), bool> {
        self.run_step(1, &|r| {
            Some(env(
                1,
                r,
                "web",
                None,
                None,
                Mutation::Create {
                    spec: spec("/bin/a"),
                },
            ))
        })?;
        self.run_step(2, &|r| {
            Some(env(1, r, "web", Some(1), None, Mutation::Prepare))
        })?;
        let Some(a) = self.inc_of(2) else {
            return Ok(());
        };
        self.run_step(3, &|r| {
            Some(env(
                1,
                r,
                "web",
                Some(1),
                Some(a.as_str()),
                Mutation::Activate,
            ))
        })?;
        self.run_step(4, &|r| {
            Some(env(
                1,
                r,
                "web",
                Some(1),
                Some(a.as_str()),
                Mutation::Exec {
                    command: vec!["marker".into()],
                    limits: Limits::default(),
                },
            ))
        })?;
        self.run_step(5, &|r| {
            Some(env(
                1,
                r,
                "web",
                Some(1),
                None,
                Mutation::Replace {
                    spec: spec("/bin/b"),
                },
            ))
        })?;
        self.run_step(6, &|r| {
            Some(env(1, r, "web", Some(2), None, Mutation::Prepare))
        })?;
        let Some(b) = self.inc_of(6) else {
            return Ok(());
        };
        self.run_step(7, &|r| {
            Some(env(
                1,
                r,
                "web",
                Some(2),
                Some(b.as_str()),
                Mutation::Activate,
            ))
        })?;
        // The stale stop names the replacement but carries the old generation.
        self.run_step(8, &|r| {
            Some(env(
                1,
                r,
                "web",
                Some(1),
                Some(b.as_str()),
                Mutation::Stop { grace_secs: 1 },
            ))
        })?;
        self.run_step(9, &|r| {
            Some(env(
                1,
                r,
                "web",
                Some(1),
                Some(a.as_str()),
                Mutation::Stop { grace_secs: 1 },
            ))
        })?;
        Ok(())
    }

    fn run(&mut self) {
        self.start();
        let mut clean = 0;
        let mut guard = 0;
        // Two clean passes in a row: the first finishes the work, the second only replays.
        while clean < 2 {
            guard += 1;
            assert!(guard < 40, "the scenario did not converge");
            match self.pass() {
                Ok(()) => clean += 1,
                Err(_) => {
                    clean = 0;
                    self.restarts += 1;
                    self.start();
                }
            }
        }
    }
}

trait WithStart {
    fn with_start(self, s: u64) -> Self;
}
impl WithStart for ProcessIdentity {
    fn with_start(mut self, s: u64) -> Self {
        self.start_time = s;
        self
    }
}

/// The logical step number of a request ID the driver issued.
fn logical_of(request: &str) -> Option<u64> {
    let n = u64::from_str_radix(request.rsplit('-').next()?, 16).ok()?;
    Some(n % 1000)
}

/// Safety invariants that must hold after any crash.
fn check_invariants(d: &Driver) {
    // Exec ran at most once, whatever crashed.
    let marker = d.w.marker.lock().unwrap().clone();
    assert!(marker.len() <= 1, "exec duplicated: {marker:?}");
    // The stale stop (request 8) never killed anything.
    let kills = d.w.kills.lock().unwrap().clone();
    assert!(
        !kills.iter().any(|(r, _)| logical_of(r) == Some(8)),
        "the stale stop killed a process: {kills:?}"
    );
    // A kill by a request touched only the incarnation that request named.
    let a = d.inc_of(2);
    for (r, inc) in &kills {
        if logical_of(r) == Some(9) {
            assert_eq!(
                Some(inc.as_str()),
                a.as_ref().map(|x| x.as_str()),
                "stop of A hit another incarnation"
            );
        }
    }
    // The replacement is untouched by any request kill.
    if let Some(b) = d.inc_of(6) {
        assert!(
            !kills
                .iter()
                .any(|(r, i)| i == b.as_str() && r != "cgroup" && r != "pin"),
            "the replacement was killed by a request"
        );
    }
    // The journal verifies and holds at most one live incarnation per generation.
    d.j().verify().expect("the history verifies");
    let live: Vec<_> = d.j().live_incarnations();
    let mut per_gen: BTreeMap<u64, usize> = BTreeMap::new();
    for i in &live {
        *per_gen.entry(i.generation.get()).or_default() += 1;
    }
    assert!(
        per_gen.values().all(|n| *n <= 1),
        "two live incarnations of one generation: {live:?}"
    );
    // No process stays alive for an incarnation the journal says is finished.
    for i in d.j().all_incarnations() {
        if matches!(
            i.lifecycle,
            Lifecycle::Exited | Lifecycle::Failed | Lifecycle::Removed
        ) {
            assert!(
                !d.w.alive_of(i.id.as_str()),
                "finished incarnation {} still has a process",
                i.id
            );
        }
    }
}

#[test]
fn the_clean_scenario_converges_with_one_exec() {
    let d = tmp();
    let mut drv = Driver::new(d.path(), None);
    drv.run();
    check_invariants(&drv);
    assert_eq!(
        drv.w.marker.lock().unwrap().len(),
        1,
        "exec ran exactly once"
    );
    let a = drv.inc_of(2).unwrap();
    let b = drv.inc_of(6).unwrap();
    assert_eq!(
        drv.j().incarnation(&a).unwrap().lifecycle,
        Lifecycle::Exited
    );
    assert_eq!(
        drv.j().incarnation(&b).unwrap().lifecycle,
        Lifecycle::Running
    );
    assert!(drv.w.alive_of(b.as_str()) && !drv.w.alive_of(a.as_str()));
    // The stale stop was refused, not executed.
    assert!(drv.j().operation(P, &req(8)).is_none());
}

#[test]
fn a_crash_or_a_lost_write_at_every_journal_write_point_is_safe() {
    // Record how many hook calls the clean scenario makes, and of what kind.
    let d = tmp();
    let mut base = Driver::new(d.path(), None);
    base.run();
    let total = base.counter.load(Ordering::SeqCst);
    let trace = base.trace.lock().unwrap().clone();
    let kinds: std::collections::BTreeSet<&str> = trace.iter().map(|(k, _)| k.as_str()).collect();
    for want in [
        "intent",
        "result",
        "generation",
        "incarnation",
        "identity",
        "lifecycle",
    ] {
        assert!(
            kinds.contains(want),
            "the scenario never wrote a {want} record"
        );
    }
    assert!(total >= 60, "only {total} fault points");
    let mut fired_total = 0;
    for i in 0..total {
        for fault in [Fault::Crash, Fault::Torn, Fault::NoSpace] {
            let d = tmp();
            let mut drv = Driver::new(d.path(), Some((i, fault)));
            drv.run();
            if drv.fired.load(Ordering::SeqCst) > 0 {
                fired_total += 1;
                if fault != Fault::NoSpace {
                    assert!(
                        drv.restarts >= 1,
                        "a fired {fault:?} at point {i} must restart the daemon"
                    );
                }
            }
            check_invariants(&drv);
            // After the crash the scenario still reached the clean end state.
            let a = drv.inc_of(2);
            let b = drv.inc_of(6);
            if let (Some(a), Some(b)) = (a, b) {
                assert_ne!(
                    drv.j().incarnation(&b).unwrap().lifecycle,
                    Lifecycle::Exited,
                    "point {i} {fault:?}: the replacement must not have been stopped"
                );
                let _ = a;
            }
        }
    }
    assert!(
        fired_total > total,
        "faults fired {fired_total} times over {total} points"
    );
}

// ---- defeat runs ------------------------------------------------------------

/// Defeat run: with durable dedup off, a retry after a lost reply runs `exec`
/// twice. With dedup on, the same sequence runs it once. The first half shows the
/// check is what stops duplication.
#[test]
fn defeat_run_disabling_durable_dedup_duplicates_the_marker_exec() {
    fn lost_reply_then_retry(defeat: Defeat) -> usize {
        let d = tmp();
        let clk = clock();
        let mut o = opts(&clk, BOOT);
        o.defeat = defeat;
        let (j, _) = Journal::open(d.path(), o).unwrap();
        session_open(&j);
        let id = running(&j, "web", 20, 4001);
        let ex = env(
            1,
            30,
            "web",
            Some(1),
            Some(id.as_str()),
            Mutation::Exec {
                command: vec!["marker".into()],
                limits: Limits::default(),
            },
        );
        let mut marker = 0usize;
        // First delivery: the effect runs, the result is journaled, the reply is lost.
        let t = fresh(j.begin(P, &ex).unwrap());
        marker += 1;
        j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
        // The client retries with the same request ID.
        if let Ok(Begin::Fresh(_)) = j.begin(P, &ex) {
            marker += 1;
        }
        marker
    }
    assert_eq!(
        lost_reply_then_retry(Defeat::None),
        1,
        "durable dedup: the exec ran once"
    );
    assert_eq!(
        lost_reply_then_retry(Defeat::DisableDedup),
        2,
        "the defeat run: with dedup off the marker exec is duplicated, so the check is load-bearing"
    );

    // Across a crash: intent durable, result lost. Dedup keeps exec from running again.
    fn crash_then_retry(defeat: Defeat) -> usize {
        let d = tmp();
        let clk = clock();
        let (j, _) = open(d.path(), &clk);
        session_open(&j);
        let id = running(&j, "web", 20, 4001);
        let ex = env(
            1,
            30,
            "web",
            Some(1),
            Some(id.as_str()),
            Mutation::Exec {
                command: vec!["marker".into()],
                limits: Limits::default(),
            },
        );
        let _t = fresh(j.begin(P, &ex).unwrap());
        let mut marker = 1usize; // the effect ran, then the daemon died
        drop(j);
        let mut o = opts(&clk, BOOT);
        o.defeat = defeat;
        let (j, _) = Journal::open(d.path(), o).unwrap();
        if let Ok(Begin::Fresh(_)) = j.begin(P, &ex) {
            marker += 1;
        }
        marker
    }
    assert_eq!(crash_then_retry(Defeat::None), 1);
    assert_eq!(crash_then_retry(Defeat::DisableDedup), 2);
}

/// Defeat run: with the incarnation checks off, a stale stop that names the
/// replacement is accepted. With them on, it is refused.
#[test]
fn defeat_run_disabling_incarnation_checks_lets_a_stale_stop_hit_the_replacement() {
    fn stale_stop(defeat: Defeat) -> bool {
        let d = tmp();
        let clk = clock();
        let mut o = opts(&clk, BOOT);
        o.defeat = defeat;
        let (j, _) = Journal::open(d.path(), o).unwrap();
        session_open(&j);
        running(&j, "web", 20, 4001);
        let r = env(
            1,
            30,
            "web",
            Some(1),
            None,
            Mutation::Replace {
                spec: spec("/bin/b"),
            },
        );
        let t = fresh(j.begin(P, &r).unwrap());
        j.allocate_generation(&t, &spec("/bin/b")).unwrap();
        j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
        let b = prepare_and_activate(&j, "web", 40, 2, 4002);
        let stale = env(
            1,
            50,
            "web",
            Some(1),
            Some(b.as_str()),
            Mutation::Stop { grace_secs: 1 },
        );
        matches!(j.begin(P, &stale), Ok(Begin::Fresh(_)))
    }
    assert!(
        !stale_stop(Defeat::None),
        "the stale stop of the replacement is refused"
    );
    assert!(
        stale_stop(Defeat::DisableIncarnationChecks),
        "the defeat run: with the checks off the stale stop is accepted"
    );
}

// ---- recovery ---------------------------------------------------------------

/// A journal with a running incarnation whose process is in the world.
fn adoptable(d: &Path, clk: &Arc<Clk>, w: &World) -> (IncarnationId, u32) {
    let (j, _) = open(d, clk);
    session_open(&j);
    let t = fresh(
        j.begin(
            P,
            &env(
                1,
                1,
                "web",
                None,
                None,
                Mutation::Create {
                    spec: spec("/bin/a"),
                },
            ),
        )
        .unwrap(),
    );
    j.allocate_generation(&t, &spec("/bin/a")).unwrap();
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    let t = fresh(
        j.begin(P, &env(1, 2, "web", Some(1), None, Mutation::Prepare))
            .unwrap(),
    );
    let id = j.allocate_incarnation(&t).unwrap();
    j.transition(&id, Lifecycle::Preparing, None, None).unwrap();
    let pid = w.spawn(&id);
    j.record_identity(&id, identity(pid, &id)).unwrap();
    j.complete(
        &t,
        Outcome::Succeeded(json!({ "incarnation": id })),
        Some((id.clone(), Lifecycle::Prepared, None)),
    )
    .unwrap();
    (id, pid)
}

fn activate(j: &Journal, id: &IncarnationId) {
    let a = fresh(
        j.begin(
            P,
            &env(1, 3, "web", Some(1), Some(id.as_str()), Mutation::Activate),
        )
        .unwrap(),
    );
    j.transition(id, Lifecycle::Activating, None, None).unwrap();
    j.complete(
        &a,
        Outcome::Succeeded(json!({})),
        Some((id.clone(), Lifecycle::Running, None)),
    )
    .unwrap();
}

#[test]
fn an_activated_process_is_adopted_through_its_pidfd() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let (id, pid) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        activate(&j, &id);
    }
    let (j, _) = open(d.path(), &clk);
    let rep = reconcile(&j, &FakeProbe::new(&w)).unwrap();
    assert_eq!(rep.adopted.len(), 1);
    assert_eq!(rep.adopted[0].incarnation, id);
    assert!(rep.adopted[0].pin.observed().unwrap().is_some());
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Running);
    assert!(
        w.procs.lock().unwrap().contains_key(&pid),
        "adoption signals nothing"
    );
    assert!(w.kills.lock().unwrap().is_empty());
}

/// A job that ends with its server and is still exiting when the next server reconciles is never adopted: it is
/// killed and its end recorded, or, while its cgroup holds a member, it is held uncertain.
#[test]
fn a_job_that_ends_with_its_server_is_never_adopted_while_it_exits() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let (id, _) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        activate(&j, &id);
    }
    let (j, _) = open(d.path(), &clk);
    let rep = reconcile_as(&j, &FakeProbe::new(&w), JobsAtRestart::EndWithTheirServer).unwrap();
    assert!(rep.adopted.is_empty());
    assert_eq!(rep.exited_unobserved, vec![id.clone()]);
    let v = j.incarnation(&id).unwrap();
    assert_eq!(v.lifecycle, Lifecycle::Exited);
    assert_eq!(v.exit, Some(ExitView::Unobserved));
}

#[test]
fn a_job_that_ends_with_its_server_and_outlives_the_kill_is_held_uncertain() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let (id, _) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        activate(&j, &id);
    }
    let probe = Stubborn {
        inner: FakeProbe::new(&w),
        mode: KillMode::Succeeds,
    };
    let (j, _) = open(d.path(), &clk);
    let rep = reconcile_as(&j, &probe, JobsAtRestart::EndWithTheirServer).unwrap();
    assert!(rep.adopted.is_empty());
    assert_eq!(rep.cleanup_pending.len(), 1, "{:?}", rep.cleanup_pending);
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Uncertain);
}

#[test]
fn a_reused_or_foreign_pid_is_never_signalled() {
    // The PID is live and has another start time: the original died, the number was reused.
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let (id, pid) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        activate(&j, &id);
    }
    w.procs.lock().unwrap().insert(
        pid,
        Observed {
            start_time: 99_999,
            cgroup: format!("{CG}/inc-{}", uuid(5)),
        },
    );
    w.cgroups.lock().unwrap().clear();
    let (j, _) = open(d.path(), &clk);
    let rep = reconcile(&j, &FakeProbe::new(&w)).unwrap();
    assert!(rep.adopted.is_empty());
    assert_eq!(rep.foreign_pids_untouched, vec![(id.clone(), pid)]);
    assert!(
        w.procs.lock().unwrap().contains_key(&pid),
        "the foreign process is untouched"
    );
    assert!(w.kills.lock().unwrap().is_empty(), "nothing was signalled");
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Exited);
    assert_eq!(
        j.incarnation(&id).unwrap().exit,
        Some(ExitView::Unobserved),
        "a missed exit is Unobserved"
    );

    // Same start time but another cgroup: still foreign.
    let d = tmp();
    let w = World::default();
    let (id, pid) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        activate(&j, &id);
    }
    w.procs.lock().unwrap().get_mut(&pid).unwrap().cgroup = "/user.slice/elsewhere".into();
    // The kernel lists a process only in the cgroup it lives in.
    w.cgroups.lock().unwrap().clear();
    let (j, _) = open(d.path(), &clk);
    let rep = reconcile(&j, &FakeProbe::new(&w)).unwrap();
    assert_eq!(rep.foreign_pids_untouched.len(), 1);
    assert!(w.procs.lock().unwrap().contains_key(&pid));

    // The race: the PID looked right at observe time and was reused before the pidfd opened.
    let d = tmp();
    let w = World::default();
    let (id, pid) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        activate(&j, &id);
    }
    // The reused number is a process in some other cgroup, so the reserved cgroup is empty.
    w.cgroups.lock().unwrap().clear();
    let (j, _) = open(d.path(), &clk);
    let mut probe = FakeProbe::new(&w);
    probe.swap_at_pin = Some(Observed {
        start_time: 123,
        cgroup: "/other".into(),
    });
    let rep = reconcile(&j, &probe).unwrap();
    assert!(rep.adopted.is_empty());
    assert_eq!(rep.foreign_pids_untouched.len(), 1);
    assert!(w.kills.lock().unwrap().is_empty());
    assert!(w.procs.lock().unwrap().contains_key(&pid));
}

#[test]
fn an_unactivated_proven_process_is_killed_through_its_pidfd_and_not_adopted() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let (id, pid) = adoptable(d.path(), &clk, &w);
    // Mid-prepare: identity durable, the prepare result lost.
    {
        let (j, _) = open(d.path(), &clk);
        drop(j);
    }
    let (j, _) = open(d.path(), &clk);
    // Prepared with a durable identity stays pinned, not killed.
    let rep = reconcile(&j, &FakeProbe::new(&w)).unwrap();
    assert_eq!(rep.adopted.len(), 1);
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Prepared);
    assert!(w.procs.lock().unwrap().contains_key(&pid));
    drop(rep);
    drop(j);

    // A preparing incarnation whose launcher died: killed, failed.
    let d = tmp();
    let w = World::default();
    {
        let (j, _) = open(d.path(), &clk);
        session_open(&j);
        let t = fresh(
            j.begin(
                P,
                &env(
                    1,
                    1,
                    "web",
                    None,
                    None,
                    Mutation::Create {
                        spec: spec("/bin/a"),
                    },
                ),
            )
            .unwrap(),
        );
        j.allocate_generation(&t, &spec("/bin/a")).unwrap();
        j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
        let t = fresh(
            j.begin(P, &env(1, 2, "web", Some(1), None, Mutation::Prepare))
                .unwrap(),
        );
        let id = j.allocate_incarnation(&t).unwrap();
        j.transition(&id, Lifecycle::Preparing, None, None).unwrap();
        let pid = w.spawn(&id);
        j.record_identity(&id, identity(pid, &id)).unwrap();
    }
    let (j, rec) = open(d.path(), &clk);
    assert_eq!(rec.interrupted.len(), 1);
    let rep = reconcile(&j, &FakeProbe::new(&w)).unwrap();
    assert_eq!(rep.killed_unactivated.len(), 1);
    assert!(rep.adopted.is_empty());
    assert!(
        w.procs.lock().unwrap().is_empty(),
        "the unmatched prepared process is dead"
    );
    assert!(j.live_incarnations().is_empty());
    // The interrupted prepare stays unknown. After an audited abandon, a new request
    // gets a fresh incarnation, never the old one.
    let again = env(1, 2, "web", Some(1), None, Mutation::Prepare);
    assert!(matches!(j.begin(P, &again).unwrap(), Begin::Replay(op) if op.is_unknown()));
    j.resolve(
        P,
        &req(2),
        ResolveOutcome::Abandoned,
        "operator",
        "launcher died",
    )
    .unwrap();
    let t = fresh(
        j.begin(P, &env(1, 3, "web", Some(1), None, Mutation::Prepare))
            .unwrap(),
    );
    let new = j.allocate_incarnation(&t).unwrap();
    // The same ticket allocates once.
    assert_eq!(j.allocate_incarnation(&t).unwrap(), new);
    assert_eq!(j.all_incarnations().len(), 2);
    assert_eq!(j.live_incarnations().len(), 1);
}

#[test]
fn a_new_prepare_is_refused_while_the_old_incarnation_is_unreconciled() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    {
        let (j, _) = open(d.path(), &clk);
        session_open(&j);
        let t = fresh(
            j.begin(
                P,
                &env(
                    1,
                    1,
                    "web",
                    None,
                    None,
                    Mutation::Create {
                        spec: spec("/bin/a"),
                    },
                ),
            )
            .unwrap(),
        );
        j.allocate_generation(&t, &spec("/bin/a")).unwrap();
        j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
        let t = fresh(
            j.begin(P, &env(1, 2, "web", Some(1), None, Mutation::Prepare))
                .unwrap(),
        );
        let id = j.allocate_incarnation(&t).unwrap();
        w.spawn(&id);
    }
    let (j, _) = open(d.path(), &clk);
    // The old request is unknown. A second prepare for the generation is refused
    // until recovery has decided the first incarnation.
    j.resolve(P, &req(2), ResolveOutcome::Abandoned, "operator", "x")
        .unwrap();
    let again = env(1, 3, "web", Some(1), None, Mutation::Prepare);
    assert!(matches!(
        j.begin(P, &again),
        Err(JournalError::IncarnationLive)
    ));
    reconcile(&j, &FakeProbe::new(&w)).unwrap();
    assert!(matches!(j.begin(P, &again), Ok(Begin::Fresh(_))));
}

#[test]
fn an_activation_in_flight_is_uncertain_and_left_pinned() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let (id, pid) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        let a = fresh(
            j.begin(
                P,
                &env(1, 3, "web", Some(1), Some(id.as_str()), Mutation::Activate),
            )
            .unwrap(),
        );
        let _ = a;
        j.transition(&id, Lifecycle::Activating, None, None)
            .unwrap();
    }
    let (j, rec) = open(d.path(), &clk);
    assert_eq!(rec.interrupted, vec![req(3)]);
    let rep = reconcile(&j, &FakeProbe::new(&w)).unwrap();
    assert_eq!(rep.uncertain.len(), 1);
    assert_eq!(rep.adopted.len(), 1, "pinned, so an operator can stop it");
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Uncertain);
    assert!(
        w.procs.lock().unwrap().contains_key(&pid),
        "an uncertain process is not killed on a doubt"
    );
    // Uncertain ownership is not removable.
    assert!(matches!(
        j.transition(&id, Lifecycle::Removed, None, None),
        Err(JournalError::IllegalTransition { .. }) | Err(JournalError::IncarnationState(_))
    ));
}

#[test]
fn a_host_reboot_signals_nothing_and_a_missed_exit_is_unobserved() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let (id, pid) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        activate(&j, &id);
    }
    // The host rebooted: a new boot ID. The old PID number now belongs to anything.
    // Cgroups live in a tmpfs, so a reboot empties them. PIDs are reused.
    w.cgroups.lock().unwrap().clear();
    let (j, rec) = Journal::open(d.path(), opts(&clk, "boot-2")).unwrap();
    assert_eq!(rec.previous_boot.as_deref(), Some(BOOT));
    let mut probe = FakeProbe::new(&w);
    probe.boot = "boot-2".into();
    let rep = reconcile(&j, &probe).unwrap();
    assert!(rep.adopted.is_empty());
    assert!(w.kills.lock().unwrap().is_empty());
    assert!(
        w.procs.lock().unwrap().contains_key(&pid),
        "a PID from another boot is never signalled"
    );
    let v = j.incarnation(&id).unwrap();
    assert_eq!(v.lifecycle, Lifecycle::Exited);
    assert_eq!(v.exit, Some(ExitView::Unobserved));
    // A new boot needs a fresh incarnation. The exited one cannot be activated again.
    let again = env(1, 9, "web", Some(1), Some(id.as_str()), Mutation::Activate);
    assert!(j.open_session(P, &sess(1)).is_ok());
    assert!(matches!(
        j.begin(P, &again),
        Err(JournalError::IncarnationState(_)) | Err(JournalError::IdentityNotDurable)
    ));
    // The probe and the journal must agree on the boot.
    let wrong = FakeProbe::new(&w);
    assert!(matches!(
        reconcile(&j, &wrong),
        Err(RecoveryError::BootMismatch { .. })
    ));
}

#[test]
fn leaked_and_orphan_cgroups_are_killed_and_unknown_names_are_left_alone() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let (id, _pid) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        activate(&j, &id);
    }
    // The recorded process died, but a child it forked is still in the incarnation's cgroup.
    let child = 9100;
    w.procs.lock().unwrap().remove(&_pid);
    w.procs.lock().unwrap().insert(
        child,
        Observed {
            start_time: 1,
            cgroup: format!("{CG}/{}", cgroup_name(&id)),
        },
    );
    w.cgroups
        .lock()
        .unwrap()
        .insert(cgroup_name(&id), vec![child]);
    // An orphan cgroup the journal has never heard of, with a member.
    let orphan = format!("inc-{}", uuid(777));
    w.procs.lock().unwrap().insert(
        9200,
        Observed {
            start_time: 2,
            cgroup: format!("{CG}/{orphan}"),
        },
    );
    w.cgroups.lock().unwrap().insert(orphan.clone(), vec![9200]);
    // A name that is not ours.
    w.cgroups
        .lock()
        .unwrap()
        .insert("someone-elses".into(), vec![9300]);
    w.procs.lock().unwrap().insert(
        9300,
        Observed {
            start_time: 3,
            cgroup: "x".into(),
        },
    );
    let (j, _) = open(d.path(), &clk);
    let rep = reconcile(&j, &FakeProbe::new(&w)).unwrap();
    assert!(rep.killed_cgroups.contains(&cgroup_name(&id)));
    assert!(rep.killed_cgroups.contains(&orphan));
    assert_eq!(rep.unrecognized, vec!["someone-elses".to_string()]);
    assert!(!w.procs.lock().unwrap().contains_key(&child));
    assert!(!w.procs.lock().unwrap().contains_key(&9200));
    assert!(
        w.procs.lock().unwrap().contains_key(&9300),
        "a foreign cgroup is untouched"
    );
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Exited);
}

#[test]
fn a_probe_error_leaves_the_incarnation_uncertain_and_signals_nothing() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let (id, pid) = adoptable(d.path(), &clk, &w);
    {
        let (j, _) = open(d.path(), &clk);
        activate(&j, &id);
    }
    let (j, _) = open(d.path(), &clk);
    let mut probe = FakeProbe::new(&w);
    probe.fail_observe = true;
    let rep = reconcile(&j, &probe).unwrap();
    assert_eq!(rep.uncertain.len(), 1);
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Uncertain);
    assert!(w.kills.lock().unwrap().is_empty());
    assert!(w.procs.lock().unwrap().contains_key(&pid));
}

#[test]
fn the_linux_probe_reads_proc_and_only_touches_daemon_owned_cgroups() {
    let probe = LinuxProbe::new(Path::new("/nonexistent-cgroup-fs"), "fastenv");
    let boot = probe.boot_id().unwrap();
    assert_eq!(boot.len(), 36, "a boot ID is a UUID: {boot}");
    // Our own process is observable with a start time and a cgroup.
    let me = std::process::id();
    let o = probe.observe(me).unwrap().expect("this process is live");
    assert!(o.start_time > 0);
    assert!(o.cgroup.starts_with('/'));
    // A pid that does not exist is None.
    assert_eq!(probe.observe(4_194_000).unwrap(), None);
    // A cgroup operation on a name that is not inc-<uuid> is refused before any path is built.
    assert!(probe.kill_cgroup("../../user.slice").is_err());
    assert!(probe.cgroup_pids("system.slice").is_err());
    assert!(probe.list_reserved().unwrap().is_empty());
}

/// A real child process is proven by pidfd and killed only when it is the recorded one.
mod real_process {
    use super::*;
    use std::process::{Child, Command};

    /// The Linux probe for pids, with the cgroup name the test needs to claim.
    struct ClaimedCgroup {
        inner: LinuxProbe,
        claim: String,
    }
    impl ProcessProbe for ClaimedCgroup {
        fn boot_id(&self) -> std::io::Result<String> {
            self.inner.boot_id()
        }
        fn observe(&self, pid: u32) -> std::io::Result<Option<Observed>> {
            Ok(self.inner.observe(pid)?.map(|mut o| {
                o.cgroup = self.claim.clone();
                o
            }))
        }
        fn pin(&self, pid: u32) -> std::io::Result<Option<Box<dyn Pin>>> {
            struct P(Box<dyn Pin>, String);
            impl Pin for P {
                fn observed(&self) -> std::io::Result<Option<Observed>> {
                    Ok(self.0.observed()?.map(|mut o| {
                        o.cgroup = self.1.clone();
                        o
                    }))
                }
                fn kill(&self) -> std::io::Result<()> {
                    self.0.kill()
                }
            }
            Ok(self
                .inner
                .pin(pid)?
                .map(|p| Box::new(P(p, self.claim.clone())) as Box<dyn Pin>))
        }
        fn cgroup_pids(&self, _: &str) -> std::io::Result<Vec<u32>> {
            Ok(vec![])
        }
        fn kill_cgroup(&self, _: &str) -> std::io::Result<()> {
            Ok(())
        }
        fn list_reserved(&self) -> std::io::Result<Vec<String>> {
            Ok(vec![])
        }
    }

    fn sleeper() -> Child {
        Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("sleep exists")
    }

    fn alive(c: &mut Child) -> bool {
        c.try_wait().unwrap().is_none()
    }

    fn setup(
        d: &Path,
        clk: &Arc<Clk>,
        pid: u32,
        start_time: u64,
        activate_it: bool,
    ) -> (IncarnationId, ClaimedCgroup) {
        let boot = LinuxProbe::new(Path::new("/x"), "x").boot_id().unwrap();
        let (j, _) = Journal::open(d, opts(clk, &boot)).unwrap();
        session_open(&j);
        let t = fresh(
            j.begin(
                P,
                &env(
                    1,
                    1,
                    "web",
                    None,
                    None,
                    Mutation::Create {
                        spec: spec("/bin/a"),
                    },
                ),
            )
            .unwrap(),
        );
        j.allocate_generation(&t, &spec("/bin/a")).unwrap();
        j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
        let t = fresh(
            j.begin(P, &env(1, 2, "web", Some(1), None, Mutation::Prepare))
                .unwrap(),
        );
        let id = j.allocate_incarnation(&t).unwrap();
        j.transition(&id, Lifecycle::Preparing, None, None).unwrap();
        let claim = format!("{CG}/{}", cgroup_name(&id));
        j.record_identity(
            &id,
            ProcessIdentity {
                boot_id: boot,
                pid,
                start_time,
                cgroup: claim.clone(),
            },
        )
        .unwrap();
        if activate_it {
            j.complete(
                &t,
                Outcome::Succeeded(json!({})),
                Some((id.clone(), Lifecycle::Prepared, None)),
            )
            .unwrap();
            let a = fresh(
                j.begin(
                    P,
                    &env(1, 3, "web", Some(1), Some(id.as_str()), Mutation::Activate),
                )
                .unwrap(),
            );
            j.transition(&id, Lifecycle::Activating, None, None)
                .unwrap();
            j.complete(
                &a,
                Outcome::Succeeded(json!({})),
                Some((id.clone(), Lifecycle::Running, None)),
            )
            .unwrap();
        }
        (
            id,
            ClaimedCgroup {
                inner: LinuxProbe::new(Path::new("/nonexistent-cgroup-fs"), "fastenv"),
                claim,
            },
        )
    }

    fn start_time_of(pid: u32) -> u64 {
        LinuxProbe::new(Path::new("/x"), "x")
            .observe(pid)
            .unwrap()
            .unwrap()
            .start_time
    }

    fn reopen(d: &Path, clk: &Arc<Clk>) -> Journal {
        let boot = LinuxProbe::new(Path::new("/x"), "x").boot_id().unwrap();
        Journal::open(d, opts(clk, &boot)).unwrap().0
    }

    #[test]
    fn a_real_unactivated_child_is_proven_and_killed_through_its_pidfd() {
        let d = tmp();
        let clk = clock();
        let mut child = sleeper();
        let st = start_time_of(child.id());
        let (id, probe) = setup(d.path(), &clk, child.id(), st, false);
        let j = reopen(d.path(), &clk);
        let rep = reconcile(&j, &probe).unwrap();
        assert_eq!(rep.killed_unactivated, vec![id.clone()]);
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9),
            "killed by SIGKILL through the pidfd"
        );
        assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Failed);
    }

    #[test]
    fn a_real_activated_child_is_adopted_and_left_running() {
        let d = tmp();
        let clk = clock();
        let mut child = sleeper();
        let st = start_time_of(child.id());
        let (id, probe) = setup(d.path(), &clk, child.id(), st, true);
        let j = reopen(d.path(), &clk);
        let rep = reconcile(&j, &probe).unwrap();
        assert_eq!(rep.adopted.len(), 1);
        assert_eq!(rep.adopted[0].incarnation, id);
        assert!(alive(&mut child), "adoption must not touch the process");
        // Through the pin, the daemon can stop it, and only it.
        rep.adopted[0].pin.kill().unwrap();
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9));
    }

    #[test]
    fn a_real_process_with_a_reused_pid_number_is_left_alone() {
        let d = tmp();
        let clk = clock();
        let mut innocent = sleeper();
        // The journal recorded this PID with a different start time: the original died, the number was reused.
        let wrong_start = start_time_of(innocent.id()) + 12_345;
        let (id, probe) = setup(d.path(), &clk, innocent.id(), wrong_start, true);
        let j = reopen(d.path(), &clk);
        let rep = reconcile(&j, &probe).unwrap();
        assert_eq!(
            rep.foreign_pids_untouched,
            vec![(id.clone(), innocent.id())]
        );
        assert!(rep.adopted.is_empty());
        assert!(
            alive(&mut innocent),
            "a foreign process must remain untouched"
        );
        assert_eq!(j.incarnation(&id).unwrap().exit, Some(ExitView::Unobserved));
        innocent.kill().unwrap();
        innocent.wait().unwrap();
    }

    #[test]
    fn a_real_process_in_another_cgroup_is_foreign() {
        let d = tmp();
        let clk = clock();
        let mut innocent = sleeper();
        let st = start_time_of(innocent.id());
        let (id, mut probe) = setup(d.path(), &clk, innocent.id(), st, true);
        // The host says the process lives somewhere else than the reserved cgroup.
        probe.claim = "/user.slice/not-ours".into();
        let j = reopen(d.path(), &clk);
        let rep = reconcile(&j, &probe).unwrap();
        assert_eq!(rep.foreign_pids_untouched.len(), 1);
        assert!(alive(&mut innocent));
        assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Exited);
        innocent.kill().unwrap();
        innocent.wait().unwrap();
    }

    #[test]
    fn an_exited_child_is_gone_and_a_zombie_is_not_live() {
        let d = tmp();
        let clk = clock();
        // Alive long enough to read its start time, then it exits and stays a zombie.
        let mut child = Command::new("sleep").arg("0.4").spawn().unwrap();
        let pid = child.id();
        let st = start_time_of(pid);
        let (id, probe) = setup(d.path(), &clk, pid, st, true);
        // Not yet waited: the process is a zombie. A zombie is not live.
        std::thread::sleep(std::time::Duration::from_millis(1200));
        let j = reopen(d.path(), &clk);
        let rep = reconcile(&j, &probe).unwrap();
        assert!(rep.adopted.is_empty());
        assert_eq!(j.incarnation(&id).unwrap().exit, Some(ExitView::Unobserved));
        child.wait().unwrap();
    }
}

#[allow(dead_code)]
fn _keep(_: &mut dyn Write, _: Value) {}

// ---- PLAT-05: capacity returns only on proven cleanup -------------------------

#[derive(Clone, Copy, PartialEq)]
enum KillMode {
    /// The kill call succeeds and the members stay (an asynchronous kill that has not landed).
    Succeeds,
    /// The kill call itself errors.
    Errors,
    /// The kill works.
    Works,
}

struct Stubborn {
    inner: FakeProbe,
    mode: KillMode,
}

impl ProcessProbe for Stubborn {
    fn boot_id(&self) -> std::io::Result<String> {
        self.inner.boot_id()
    }
    fn observe(&self, pid: u32) -> std::io::Result<Option<Observed>> {
        self.inner.observe(pid)
    }
    fn pin(&self, pid: u32) -> std::io::Result<Option<Box<dyn Pin>>> {
        self.inner.pin(pid)
    }
    fn cgroup_pids(&self, name: &str) -> std::io::Result<Vec<u32>> {
        self.inner.cgroup_pids(name)
    }
    fn kill_cgroup(&self, name: &str) -> std::io::Result<()> {
        match self.mode {
            KillMode::Succeeds => Ok(()),
            KillMode::Errors => Err(std::io::Error::other("cgroup.kill refused")),
            KillMode::Works => self.inner.kill_cgroup(name),
        }
    }
    fn list_reserved(&self) -> std::io::Result<Vec<String>> {
        self.inner.list_reserved()
    }
}

/// A running incarnation whose recorded process is gone while a child is still in its cgroup.
fn gone_with_a_child(d: &Path, clk: &Arc<Clk>, w: &World) -> IncarnationId {
    let (id, pid) = adoptable(d, clk, w);
    {
        let (j, _) = open(d, clk);
        activate(&j, &id);
    }
    let child = 9100;
    w.procs.lock().unwrap().remove(&pid);
    w.procs.lock().unwrap().insert(
        child,
        Observed {
            start_time: 1,
            cgroup: format!("{CG}/{}", cgroup_name(&id)),
        },
    );
    w.cgroups
        .lock()
        .unwrap()
        .insert(cgroup_name(&id), vec![child]);
    id
}

fn unresolved_stays_charged_across_restart(mode: KillMode) {
    use fastenv::reservations::{DurableRecord, JournalRecord, Liveness};
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let id = gone_with_a_child(d.path(), &clk, &w);
    let probe = Stubborn {
        inner: FakeProbe::new(&w),
        mode,
    };
    let (j, _) = open(d.path(), &clk);
    let rep = reconcile(&j, &probe).unwrap();
    assert_eq!(rep.cleanup_pending.len(), 1, "the cleanup is pending");
    assert!(rep.unresolved_cgroups.contains(&cgroup_name(&id)));
    assert!(rep.exited_unobserved.is_empty(), "not reported terminated");
    let v = j.incarnation(&id).unwrap();
    assert_eq!(v.lifecycle, Lifecycle::Uncertain);
    let rec = JournalRecord(Arc::new(j));
    assert_eq!(
        rec.liveness(P, &v.scope, &id),
        Liveness::Unknown,
        "unresolved is never free capacity"
    );
    drop(rec);
    // A daemon restart keeps the state, and a still-stubborn host keeps it too.
    let (j, _) = open(d.path(), &clk);
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Uncertain);
    assert!(j.live_incarnations().iter().any(|i| i.id == id));
    let rep = reconcile(&j, &probe).unwrap();
    assert_eq!(rep.cleanup_pending.len(), 1);
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Uncertain);
    // Positive evidence (the kill lands, the cgroup reads empty) resolves it once.
    let good = Stubborn {
        inner: FakeProbe::new(&w),
        mode: KillMode::Works,
    };
    let rep = reconcile(&j, &good).unwrap();
    assert!(rep.cleanup_pending.is_empty());
    assert_eq!(j.incarnation(&id).unwrap().lifecycle, Lifecycle::Exited);
    assert!(!j.live_incarnations().iter().any(|i| i.id == id));
}

#[test]
fn a_kill_that_succeeds_while_members_remain_leaves_the_charge_and_the_state_unresolved() {
    unresolved_stays_charged_across_restart(KillMode::Succeeds);
}

#[test]
fn a_failing_kill_leaves_the_charge_and_the_state_unresolved() {
    unresolved_stays_charged_across_restart(KillMode::Errors);
}

#[test]
fn confirm_cleanup_is_confirmed_only_for_ok_true_and_an_empty_cgroup() {
    let w = World::default();
    let id = IncarnationId::parse(&uuid(900)).unwrap();
    let name = cgroup_name(&id);
    w.spawn(&id);
    for (mode, want) in [
        (KillMode::Succeeds, false), // Ok(false): a member outlived the grace
        (KillMode::Errors, false),
    ] {
        let p = Stubborn {
            inner: FakeProbe::new(&w),
            mode,
        };
        assert!(matches!(confirm_cleanup(&p, &name), Cleanup::Pending(_)));
        assert_eq!(confirm_cleanup(&p, &name).is_confirmed(), want);
    }
    let p = Stubborn {
        inner: FakeProbe::new(&w),
        mode: KillMode::Works,
    };
    assert!(confirm_cleanup(&p, &name).is_confirmed());
    // A second call is also confirmed: an empty cgroup stays empty evidence.
    assert!(confirm_cleanup(&p, &name).is_confirmed());
}

#[test]
fn an_unresolved_orphan_cgroup_is_reported_so_the_inventory_counts_it() {
    let d = tmp();
    let clk = clock();
    let w = World::default();
    let orphan = format!("inc-{}", uuid(778));
    w.procs.lock().unwrap().insert(
        9201,
        Observed {
            start_time: 2,
            cgroup: format!("{CG}/{orphan}"),
        },
    );
    w.cgroups.lock().unwrap().insert(orphan.clone(), vec![9201]);
    let (j, _) = open(d.path(), &clk);
    let probe = Stubborn {
        inner: FakeProbe::new(&w),
        mode: KillMode::Succeeds,
    };
    let rep = reconcile(&j, &probe).unwrap();
    assert_eq!(rep.unresolved_cgroups, vec![orphan]);
}

// ---- health (feature `fastenv-snapshot-reports-health`) ---------------------

fn health_in_snapshot(j: &Journal, svc: &str) -> HealthState {
    j.snapshot(P)
        .services
        .into_iter()
        .find(|v| v.scope == scope(svc))
        .expect("the service is in the snapshot")
        .health
}

/// The snapshot reports the health a probe measured, only while the incarnation runs, and the
/// change is an event a reader resuming from a cursor sees, across a restart too.
#[test]
fn the_snapshot_reports_measured_health_and_the_change_is_an_event() {
    let d = tmp();
    let clk = clock();
    let (j, _) = open(d.path(), &clk);
    session_open(&j);
    // No probe ran: unobserved, never healthy.
    let id = running(&j, "web", 20, 4001);
    assert_eq!(health_in_snapshot(&j, "web"), HealthState::Unobserved);
    let (_, before) = page(&j, 0);
    // A probe that answered reads healthy, and one that did not reads unhealthy.
    j.record_health(&id, HealthState::Healthy, Some(json!({"ready": true})))
        .unwrap();
    assert_eq!(health_in_snapshot(&j, "web"), HealthState::Healthy);
    let other = running(&j, "db", 40, 4002);
    j.record_health(&other, HealthState::Unhealthy, None)
        .unwrap();
    assert_eq!(health_in_snapshot(&j, "db"), HealthState::Unhealthy);
    drop(j);
    let (j, _) = open(d.path(), &clk);
    assert_eq!(
        health_in_snapshot(&j, "web"),
        HealthState::Healthy,
        "the measured health survives a restart"
    );
    let (after, _) = page(&j, before);
    let health: Vec<_> = after.iter().filter(|e| e.kind == "health").collect();
    assert!(
        health.iter().any(|e| e.incarnation.as_ref() == Some(&id)
            && e.data.get("health") == Some(&json!("healthy"))),
        "a reader resuming from its cursor sees the health change: {after:?}"
    );
    assert!(health.iter().any(|e| e.incarnation.as_ref() == Some(&other)
        && e.data.get("health") == Some(&json!("unhealthy"))));
    // An exited incarnation is not reported healthy: nothing is there to answer.
    j.transition(&id, Lifecycle::Exited, Some(ExitView::Code(0)), None)
        .unwrap();
    assert_eq!(health_in_snapshot(&j, "web"), HealthState::Unobserved);
    // A new incarnation starts unobserved, whatever its predecessor measured.
    j.transition(&other, Lifecycle::Exited, Some(ExitView::Code(1)), None)
        .unwrap();
    let next = prepare_and_activate(&j, "db", 60, 1, 4003);
    assert_ne!(next, other);
    assert_eq!(health_in_snapshot(&j, "db"), HealthState::Unobserved);
}
