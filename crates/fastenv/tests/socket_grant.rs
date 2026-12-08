//! The socket grant (feature `fastenv-socket-grant`): job-scoped signed tokens.
//!
//! Unit and integration tests of `fastenv::socket_grant` and the gated
//! connection in `fastenv::service`. Peers are fakes except where a test says
//! it uses a real unix socket. Those tests run real processes: this test
//! process and forked children, which pass connected descriptors with
//! SCM_RIGHTS and are named per request by SCM_CREDENTIALS and a pidfd. No
//! container and no namespace launcher runs. Evidence is advisory (developer
//! host), not a protected profile.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use fastenv::backend::*;
use fastenv::journal::*;
use fastenv::ns::nest::tighten::{Narrowing, Plane};
use fastenv::socket_grant::*;
use fastenv::tighten_planes::TokenPlane;
use serde_json::{json, Value};

const P: &str = "principal-a";
const BOOT: &str = "boot-1";
const CG: &str = "/fastenv";

struct Clk(AtomicU64);
impl Clock for Clk {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn tmp() -> tempfile::TempDir {
    let base = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
    tempfile::Builder::new()
        .prefix("fastenv-sg-")
        .tempdir_in(base)
        .unwrap()
}

fn spec() -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: format!("sha256:{}", "a".repeat(64)),
        },
        command: vec!["/bin/a".into()],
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

fn env(request: u64, svc: &str, gen: Option<u64>, inc: Option<&str>, body: Mutation) -> Envelope {
    Envelope {
        protocol: 1,
        session: SessionId::parse(&uuid(1)).unwrap(),
        request: RequestId::parse(&uuid(request)).unwrap(),
        scope: Scope {
            deployment_id: DeploymentId::parse("shop").unwrap(),
            service_id: ServiceId::parse(svc).unwrap(),
        },
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.map(|i| IncarnationId::parse(i).unwrap()),
        body,
    }
}

fn fresh(b: Begin) -> Ticket {
    match b {
        Begin::Fresh(t) => t,
        other => panic!("expected a fresh operation, got {other:?}"),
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

/// Create a service and run one incarnation of it. Returns its ID.
fn running(j: &Journal, svc: &str, base: u64, pid: u32) -> IncarnationId {
    let t = fresh(
        j.begin(
            P,
            &env(base, svc, None, None, Mutation::Create { spec: spec() }),
        )
        .unwrap(),
    );
    j.allocate_generation(&t, &spec()).unwrap();
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    let t = fresh(
        j.begin(P, &env(base + 1, svc, Some(1), None, Mutation::Prepare))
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
                base + 2,
                svc,
                Some(1),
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

/// Removes a directory the test kept past its `TempDir`.
struct Cleanup(std::path::PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A peer whose identity the test sets.
#[derive(Clone)]
struct Fake(Arc<Mutex<Option<Peer>>>);
impl Fake {
    fn new(p: Peer) -> Fake {
        Fake(Arc::new(Mutex::new(Some(p))))
    }
}
impl PeerProof for Fake {
    fn now(&self) -> std::io::Result<Option<Peer>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

struct World {
    dir: tempfile::TempDir,
    clk: Arc<Clk>,
    j: Arc<Journal>,
    a: Arc<Authority>,
    /// Workers `worker-1` and `worker-2`: two workloads of one uid.
    w1: (IncarnationId, Peer),
    w2: (IncarnationId, Peer),
}

fn peer_of(j: &Journal, id: &IncarnationId) -> Peer {
    let i = j.incarnation(id).unwrap().identity.unwrap();
    Peer {
        uid: uid(),
        pid: i.pid,
        start_time: i.start_time,
        cgroup: i.cgroup,
    }
}

fn opts(clk: &Arc<Clk>) -> Options {
    let mut o = Options::new(BOOT, CG);
    o.clock = clk.clone();
    o.reserve_bytes = 4096;
    o
}

fn world() -> World {
    world_with(None)
}

fn world_with(fault: Option<FaultHook>) -> World {
    let dir = tmp();
    let clk = Arc::new(Clk(AtomicU64::new(1_000_000)));
    let mut o = opts(&clk);
    o.fault = fault;
    let (j, _) = Journal::open(dir.path(), o).unwrap();
    j.open_session(P, &SessionId::parse(&uuid(1)).unwrap())
        .unwrap();
    let w1 = running(&j, "w1", 10, 100);
    let w2 = running(&j, "w2", 20, 200);
    let j = Arc::new(j);
    let a = Authority::new(j.clone(), clk.clone(), uid()).unwrap();
    for (name, id) in [("worker-1", &w1), ("worker-2", &w2)] {
        let v = j.incarnation(id).unwrap();
        a.enroll(Enrollment::workload(name, &v, uid()).unwrap())
            .unwrap();
    }
    a.mark_recovered();
    let (p1, p2) = (peer_of(&j, &w1), peer_of(&j, &w2));
    World {
        dir,
        clk,
        j,
        a,
        w1: (w1, p1),
        w2: (w2, p2),
    }
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn grant() -> Grant {
    Grant {
        ops: set(&[
            "fork", "exec", "diff", "du", "status", "remove", "stop", "replace",
        ]),
        deployments: set(&["shop"]),
        services: set(&["w1"]),
        replica_families: Default::default(),
        images: set(&["claude"]),
        endpoints: set(&["queue-api"]),
        mounts: set(&["vol-1"]),
        tiers: set(&["grant"]),
        profiles: set(&["native-worker"]),
        ceilings: [
            ("memory_bytes".to_string(), 1 << 30),
            ("cpu_seconds".to_string(), 600),
            ("wall_clock_secs".to_string(), 900),
            ("disk_bytes".to_string(), 1 << 30),
        ]
        .into_iter()
        .collect(),
        mutation_budget: Some(10),
    }
}

fn line(mut v: Value, token: &Token) -> String {
    v["token"] = json!(token.expose());
    v.to_string()
}

fn reason(a: Admit) -> String {
    match a {
        Admit::Reply(v) => {
            assert_eq!(v["ok"], json!(false), "expected a refusal: {v}");
            v["error"]["message"].as_str().unwrap().to_owned()
        }
        Admit::Admitted(_) => "admitted".into(),
    }
}

fn admitted(a: Admit) -> Admission {
    match a {
        Admit::Admitted(x) => x,
        Admit::Reply(v) => panic!("expected admission, got {v}"),
    }
}

fn limits() -> Value {
    json!({"memory_bytes": 1000, "cpu_seconds": 10, "wall_clock_secs": 10, "disk_bytes": 1000})
}

fn conn(w: &World, peer: &Peer) -> (Conn, Fake) {
    let f = Fake::new(peer.clone());
    (w.a.connect(Box::new(f.clone()), None), f)
}

fn exec_line(t: &Token) -> String {
    line(
        json!({"op": "exec", "fork": "f1", "command": ["x"], "limits": limits()}),
        t,
    )
}

fn scope_of(svc: &str) -> Value {
    json!({"deployment_id": "shop", "service_id": svc})
}

// ---- requests ---------------------------------------------------------------

#[test]
fn a_token_works_for_its_own_peer_and_a_fork_belongs_to_its_creator() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let (mut c, _) = conn(&w, &w.w1.1);
    let fork = line(
        json!({"op": "fork", "cli": "claude", "name": "f1"}),
        &t.token,
    );
    let adm = admitted(c.admit(&fork));
    // The token is not part of the request the service sees.
    assert!(adm.request.get("token").is_none());
    adm.commit();
    admitted(c.admit(&exec_line(&t.token)));
    admitted(c.admit(&line(json!({"op": "du", "fork": "f1"}), &t.token)));
    // The same fork name cannot be taken again.
    assert_eq!(reason(c.admit(&fork)), SCOPE_DENIED);
}

#[test]
fn a_fork_that_was_not_created_by_the_caller_is_not_the_callers() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let (mut c, _) = conn(&w, &w.w1.1);
    // "f1" was never created through the gate: a name is not authority.
    assert_eq!(reason(c.admit(&exec_line(&t.token))), SCOPE_DENIED);
    assert_eq!(
        reason(c.admit(&line(json!({"op": "diff", "fork": "f1"}), &t.token))),
        SCOPE_DENIED
    );
}

#[test]
fn a_fork_created_by_one_workload_is_refused_to_another() {
    let w = world();
    let t1 =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let t2 =
        w.a.issue_root("worker-2", "job-2", grant(), None, None)
            .unwrap();
    let (mut c1, _) = conn(&w, &w.w1.1);
    let (mut c2, _) = conn(&w, &w.w2.1);
    admitted(c1.admit(&line(
        json!({"op": "fork", "cli": "claude", "name": "f1"}),
        &t1.token,
    )))
    .commit();
    assert_eq!(reason(c2.admit(&exec_line(&t2.token))), SCOPE_DENIED);
    assert_eq!(
        reason(c2.admit(&line(
            json!({"op": "fork", "cli": "claude", "name": "f1"}),
            &t2.token
        ))),
        SCOPE_DENIED
    );
}

#[test]
fn same_uid_workloads_with_different_grants_get_only_their_own() {
    let w = world();
    let mut g2 = grant();
    g2.ops = set(&["status"]);
    g2.services = set(&["w2"]);
    let t1 =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let t2 = w.a.issue_root("worker-2", "job-2", g2, None, None).unwrap();
    let (mut c1, _) = conn(&w, &w.w1.1);
    let (mut c2, _) = conn(&w, &w.w2.1);
    let status = |svc: &str, t: &Token| line(json!({"op": "status", "scope": scope_of(svc)}), t);
    admitted(c1.admit(&status("w1", &t1.token)));
    admitted(c2.admit(&status("w2", &t2.token)));
    // Neither reaches the other's scope, nor an operation it was not given.
    assert_eq!(reason(c1.admit(&status("w2", &t1.token))), SCOPE_DENIED);
    assert_eq!(reason(c2.admit(&status("w1", &t2.token))), SCOPE_DENIED);
    let stop = line(json!({"op": "stop", "scope": scope_of("w2")}), &t2.token);
    assert_eq!(reason(c2.admit(&stop)), OPERATION_NOT_GRANTED);
}

/// Every verb the version 1 server serves is in the one verb table exactly once, with the kind the
/// server gives it, and no row repeats a name.
#[test]
fn every_served_verb_has_exactly_one_row_in_the_gate_table() {
    use fastenv::{
        agent_volume_wire, agent_wire, attest_wire, nest_wire, reservations, wire_server,
    };
    let rows = |name: &str| VERBS.iter().filter(|r| r.name == name).count();
    let mut seen = BTreeSet::new();
    for r in VERBS {
        assert!(seen.insert(r.name), "{} has two rows", r.name);
        // A mutation is charged and a read is not.
        assert_eq!(
            r.charge == Charge::MutationBudget,
            r.kind == VerbKind::Mutation,
            "{}",
            r.name
        );
    }
    let mutations: Vec<&str> = wire_server::SERVED_MUTATIONS
        .iter()
        .chain(reservations::SERVED_OPERATIONS.iter())
        .chain(nest_wire::NEST_MUTATIONS.iter())
        .chain(
            [
                "agent_volume_create",
                "agent_volume_put",
                "agent_volume_remove",
            ]
            .iter(),
        )
        .copied()
        .collect();
    for v in &mutations {
        assert_eq!(rows(v), 1, "{v}");
        assert_eq!(verb_row(v).unwrap().kind, VerbKind::Mutation, "{v}");
    }
    let reads: Vec<&str> = ["capabilities", "status", "events", "logs", "operation"]
        .iter()
        .chain(nest_wire::NEST_QUERIES.iter())
        .chain(agent_wire::AGENT_QUERIES.iter())
        .chain(attest_wire::ATTEST_QUERIES.iter())
        .chain(["agent_volume_list", "agent_volume_read"].iter())
        .copied()
        .collect();
    for v in &reads {
        assert_eq!(rows(v), 1, "{v}");
        assert_eq!(verb_row(v).unwrap().kind, VerbKind::Read, "{v}");
    }
    // Every agent volume query is covered by the two lists above.
    for q in agent_volume_wire::AGENT_VOLUME_QUERIES {
        assert!(mutations.contains(&q) || reads.contains(&q), "{q}");
    }
    // A verb nobody serves is not in the table. `fork`, `diff` and `du` are the version 0 seam's.
    for gone in [
        "pull",
        "bind_resource",
        "register_mount",
        "signal",
        "gc",
        "list",
        "adopt",
        "delegate_token",
        "revoke_token",
    ] {
        assert_eq!(rows(gone), 0, "{gone}");
    }
}

/// One function names the verb of a line, and a line that names two is refused.
#[test]
fn verb_of_names_one_verb_and_refuses_a_line_that_names_two() {
    let v = verb_of(&json!({"body": {"op": "stop"}})).unwrap();
    assert_eq!((v.op(), v.query()), ("stop", None));
    let v = verb_of(&json!({"query": "snapshot"})).unwrap();
    assert_eq!((v.op(), v.query()), ("status", Some("snapshot")));
    for both in [
        json!({"body": {"op": "capabilities"}, "query": "attest"}),
        json!({"body": {"op": "stop"}, "query": "events"}),
        json!({"op": "stop", "query": "snapshot"}),
        json!({"op": "stop", "body": {"op": "stop"}}),
    ] {
        let r = verb_of(&both).unwrap_err();
        assert_eq!(
            (r.field.as_str(), r.reason.as_str()),
            ("request", TOKEN_INVALID),
            "{both}"
        );
    }
    assert_eq!(verb_of(&json!({"query": "nope"})).unwrap_err().field, "op");
    assert_eq!(verb_of(&json!({"body": {}})).unwrap_err().field, "op");
    assert_eq!(verb_of(&json!({})).unwrap_err().field, "op");
}

/// The gate refuses a line that names both a body op and a query, even for a token that holds both
/// verbs.
#[test]
fn the_gate_refuses_a_line_with_both_a_query_and_a_body_op() {
    let w = world();
    let mut g = grant();
    g.ops = set(&["status", "stop"]);
    let t = w.a.issue_root("worker-1", "job-1", g, None, None).unwrap();
    let (mut c, _) = conn(&w, &w.w1.1);
    let both = line(
        json!({"body": {"op": "stop"}, "query": "snapshot", "scope": scope_of("w1")}),
        &t.token,
    );
    assert_eq!(reason(c.admit(&both)), TOKEN_INVALID);
}

/// The agent volume writes are mutations: they spend the budget. Reads of the volume do not.
#[test]
fn agent_volume_writes_are_charged_and_reads_are_not() {
    for w in [
        "agent_volume_create",
        "agent_volume_put",
        "agent_volume_remove",
    ] {
        assert_eq!(verb_row(w).unwrap().charge, Charge::MutationBudget, "{w}");
    }
    for r in ["agent_volume_list", "agent_volume_read", "attest"] {
        assert_eq!(verb_row(r).unwrap().charge, Charge::None, "{r}");
    }
}

#[test]
fn every_read_and_every_mutation_checks_scope() {
    let w = world();
    let ops = ["status", "remove", "replace", "events", "logs", "stop"];
    let mut g = grant();
    g.ops = set(&ops);
    let t = w.a.issue_root("worker-1", "job-1", g, None, None).unwrap();
    let (mut c, _) = conn(&w, &w.w1.1);
    for op in ops {
        admitted(c.admit(&line(json!({"op": op, "scope": scope_of("w1")}), &t.token)));
        let other = line(json!({"op": op, "scope": scope_of("w2")}), &t.token);
        assert_eq!(reason(c.admit(&other)), SCOPE_DENIED, "{op}");
        let other_dep = line(
            json!({"op": op, "scope": {"deployment_id": "bank", "service_id": "w1"}}),
            &t.token,
        );
        assert_eq!(reason(c.admit(&other_dep)), SCOPE_DENIED, "{op}");
        // A list or event read with no scope would leak other scopes.
        let none = line(json!({"op": op}), &t.token);
        assert_eq!(reason(c.admit(&none)), SCOPE_REQUIRED, "{op}");
    }
}

#[test]
fn host_hooks_host_paths_host_accounts_and_reserved_attributes_are_refused() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let scope = scope_of("w1");
    let cases: Vec<(Value, &str)> = vec![
        (
            json!({"op": "stop", "scope": scope, "post_exit": ["rm", "-rf", "x"]}),
            HOST_HOOK_REFUSED,
        ),
        (
            json!({"op": "stop", "scope": scope, "spec": {"hooks": {"pre_start": "x"}}}),
            HOST_HOOK_REFUSED,
        ),
        (
            json!({"op": "replace", "scope": scope, "mounts": [{"id": "vol-1", "host_path": "/srv/secret"}]}),
            HOST_PATH_REFUSED,
        ),
        (
            json!({"op": "replace", "scope": scope, "mounts": [{"source": "/srv/secret"}]}),
            HOST_PATH_REFUSED,
        ),
        (
            json!({"op": "stop", "scope": scope, "uid": 0}),
            HOST_ACCOUNT_UNAUTHORIZED,
        ),
        (
            json!({"op": "stop", "scope": scope, "spec": {"user": "root"}}),
            HOST_ACCOUNT_UNAUTHORIZED,
        ),
        (
            json!({"op": "stop", "scope": scope, "principal_id": "someone-else"}),
            RESERVED_ATTRIBUTE,
        ),
        (
            json!({"op": "stop", "scope": scope, "labels": {"tenant": "other"}}),
            RESERVED_ATTRIBUTE,
        ),
    ];
    for (req, want) in cases {
        let (mut c, _) = conn(&w, &w.w1.1);
        assert_eq!(reason(c.admit(&line(req.clone(), &t.token))), want, "{req}");
    }
    // None of the refusals spent the budget: only admitted mutations charge it.
    let (mut c, _) = conn(&w, &w.w1.1);
    for _ in 0..10 {
        admitted(c.admit(&line(json!({"op": "stop", "scope": scope}), &t.token)));
    }
    assert_eq!(
        reason(c.admit(&line(json!({"op": "stop", "scope": scope}), &t.token))),
        BUDGET_EXHAUSTED
    );
}

#[test]
fn images_endpoints_mounts_tiers_and_ceilings_must_be_granted() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let scope = scope_of("w1");
    let try_req = |req: Value| {
        let (mut c, _) = conn(&w, &w.w1.1);
        reason(c.admit(&line(req, &t.token)))
    };
    assert_eq!(
        try_req(json!({"op": "fork", "cli": "other", "name": "f9"})),
        NOT_GRANTED
    );
    // Collector egress is never automatic: the grant must name it.
    assert_eq!(
        try_req(json!({"op": "replace", "scope": scope, "network": {"egress": ["collector"]}})),
        NOT_GRANTED
    );
    assert_eq!(
        try_req(json!({"op": "replace", "scope": scope, "mounts": ["vol-2"]})),
        NOT_GRANTED
    );
    assert_eq!(
        try_req(json!({"op": "stop", "scope": scope, "tier": "trusted"})),
        UNSUPPORTED_TIER
    );
    assert_eq!(
        try_req(json!({"op": "stop", "scope": scope, "profile": "ci-isolated"})),
        NOT_GRANTED
    );
    // A trusted tier cannot be put in a grant at all.
    let mut g = grant();
    g.tiers.insert("trusted".into());
    assert_eq!(
        w.a.issue_root("worker-1", "job-9", g, None, None)
            .unwrap_err()
            .reason,
        UNSUPPORTED_TIER
    );
}

#[test]
fn a_limit_above_its_ceiling_or_without_one_is_refused() {
    let w = world();
    let mut g = grant();
    g.ceilings.remove("disk_bytes");
    let t = w.a.issue_root("worker-1", "job-1", g, None, None).unwrap();
    let (mut c, _) = conn(&w, &w.w1.1);
    admitted(c.admit(&line(
        json!({"op": "fork", "cli": "claude", "name": "f1"}),
        &t.token,
    )))
    .commit();
    // No ceiling for disk_bytes.
    assert_eq!(reason(c.admit(&exec_line(&t.token))), NOT_GRANTED);
    let t2 =
        w.a.issue_root("worker-1", "job-2", grant(), None, None)
            .unwrap();
    let mut over = limits();
    over["memory_bytes"] = json!(u64::MAX);
    let r = line(
        json!({"op": "exec", "fork": "f1", "command": ["x"], "limits": over}),
        &t2.token,
    );
    assert_eq!(reason(c.admit(&r)), NOT_GRANTED);
    admitted(c.admit(&exec_line(&t2.token)));
}

// ---- the owner decision's cases ----------------------------------------------

#[test]
fn a_token_replayed_from_another_peer_is_refused() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let req = line(json!({"op": "du", "fork": "f1"}), &t.token);
    // Another enrolled workload of the same uid presents worker-1's token.
    let (mut other, _) = conn(&w, &w.w2.1);
    assert_eq!(reason(other.admit(&req)), TOKEN_AUDIENCE_MISMATCH);
    // An unenrolled same-uid process presents it.
    let stranger = Peer {
        uid: uid(),
        pid: 4242,
        start_time: 1,
        cgroup: "/user.slice/elsewhere".into(),
    };
    let (mut s, _) = conn(&w, &stranger);
    assert_eq!(reason(s.admit(&req)), TOKEN_AUDIENCE_MISMATCH);
    // The right process in the wrong cgroup (moved out of its sandbox).
    let mut moved = w.w1.1.clone();
    moved.cgroup = "/user.slice/elsewhere".into();
    let (mut m, _) = conn(&w, &moved);
    assert_eq!(reason(m.admit(&req)), TOKEN_AUDIENCE_MISMATCH);
    // A peer that has gone away is not verifiable.
    let (mut gone, f) = conn(&w, &w.w1.1);
    *f.0.lock().unwrap() = None;
    assert_eq!(reason(gone.admit(&req)), PEER_UNVERIFIABLE);
    // The owner still reaches its own scope check.
    let (mut own, _) = conn(&w, &w.w1.1);
    assert_eq!(reason(own.admit(&req)), SCOPE_DENIED);
}

#[test]
fn a_token_of_another_service_generation_is_for_another_audience() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let other = Authority::new(w.j.clone(), w.clk.clone(), uid()).unwrap();
    other.mark_recovered();
    let v = w.j.incarnation(&w.w1.0).unwrap();
    other
        .enroll(Enrollment::workload("worker-1", &v, uid()).unwrap())
        .unwrap();
    let mut c = other.connect(Box::new(Fake::new(w.w1.1.clone())), None);
    assert_eq!(
        reason(c.admit(&line(json!({"op": "du", "fork": "f1"}), &t.token))),
        TOKEN_AUDIENCE_MISMATCH
    );
}

#[test]
fn an_expired_token_is_refused_and_there_is_no_silent_renewal() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), Some(60_000), None)
            .unwrap();
    let (mut c, _) = conn(&w, &w.w1.1);
    let req = line(json!({"op": "du", "fork": "f1"}), &t.token);
    assert_eq!(reason(c.admit(&req)), SCOPE_DENIED);
    w.clk.0.fetch_add(59_999, Ordering::SeqCst);
    assert_eq!(reason(c.admit(&req)), SCOPE_DENIED);
    w.clk.0.fetch_add(1, Ordering::SeqCst);
    assert_eq!(reason(c.admit(&req)), GRANT_EXPIRED);
    w.clk.0.fetch_add(10 * 3_600_000, Ordering::SeqCst);
    assert_eq!(reason(c.admit(&req)), GRANT_EXPIRED);
}

#[test]
fn lifetimes_default_to_15_minutes_cap_at_60_and_follow_the_job_deadline() {
    let w = world();
    let now = 1_000_000;
    let d =
        w.a.issue_root("worker-1", "j", grant(), None, None)
            .unwrap();
    assert_eq!(d.expires_ms, now + 15 * 60_000);
    let m =
        w.a.issue_root("worker-1", "j", grant(), Some(60 * 60_000), None)
            .unwrap();
    assert_eq!(m.expires_ms, now + 60 * 60_000);
    for bad in [0, 60 * 60_000 + 1] {
        assert_eq!(
            w.a.issue_root("worker-1", "j", grant(), Some(bad), None)
                .unwrap_err()
                .reason,
            TTL_INVALID
        );
    }
    // The default is clamped to the job deadline. An explicit one is refused.
    let short =
        w.a.issue_root("worker-1", "j", grant(), None, Some(now + 5 * 60_000))
            .unwrap();
    assert_eq!(short.expires_ms, now + 5 * 60_000);
    assert_eq!(
        w.a.issue_root(
            "worker-1",
            "j",
            grant(),
            Some(6 * 60_000),
            Some(now + 5 * 60_000)
        )
        .unwrap_err()
        .reason,
        TTL_INVALID
    );
    // A deadline already past leaves no lifetime.
    assert_eq!(
        w.a.issue_root("worker-1", "j", grant(), None, Some(now))
            .unwrap_err()
            .reason,
        TTL_INVALID
    );
}

#[test]
fn a_revoked_token_is_refused_on_the_old_and_on_a_new_connection() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let req = line(json!({"op": "du", "fork": "f1"}), &t.token);
    let (mut old, _) = conn(&w, &w.w1.1);
    assert_eq!(reason(old.admit(&req)), SCOPE_DENIED);
    w.a.revoke(&t.token_id, "operator").unwrap();
    assert!(w.j.is_revoked(&t.token_id));
    assert_eq!(reason(old.admit(&req)), GRANT_REVOKED);
    let (mut fresh, _) = conn(&w, &w.w1.1);
    assert_eq!(reason(fresh.admit(&req)), GRANT_REVOKED);
}

#[test]
fn revocation_closes_the_open_socket_and_is_durable_across_restart() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    // A real socket pair. The peer is this test process, pinned by SO_PEERCRED.
    let (client, server) = UnixStream::pair().unwrap();
    let me = StreamPeer::of(&server).unwrap().now().unwrap().unwrap();
    assert_eq!(me.uid, uid());
    w.a.enroll(Enrollment::controller("ctl-1", &me, BOOT))
        .unwrap();
    let ctl =
        w.a.issue_root("ctl-1", "job-c", grant(), None, None)
            .unwrap();
    let mut c = w.a.connect_stream(&server).unwrap();
    let req = line(
        json!({"op": "fork", "cli": "claude", "name": "f7"}),
        &ctl.token,
    );
    // The creator of a stream is not proof of who sent a line on it.
    assert_eq!(reason(c.admit(&req)), PEER_UNVERIFIABLE);
    let me = SenderPeer::of(std::process::id(), uid()).unwrap();
    admitted(c.admit_sender(&req, Some(&me)));
    let mut rd = BufReader::new(client.try_clone().unwrap());
    w.a.revoke(&ctl.token_id, "operator").unwrap();
    // The daemon side was shut down: the client reads end of stream.
    let mut buf = String::new();
    assert_eq!(rd.read_line(&mut buf).unwrap(), 0);
    // After a restart the revocation is still in the journal.
    let (ctl_id, t_id, secret) = (
        ctl.token_id.clone(),
        t.token_id.clone(),
        t.token.expose().to_owned(),
    );
    let ctl_secret = ctl.token.expose().to_owned();
    let clk = w.clk.clone();
    let World { dir, a, j, .. } = w;
    drop((c, a, j));
    let dir = dir.keep();
    let _cleanup = Cleanup(dir.clone());
    let (j2, _) = Journal::open(&dir, opts(&clk)).unwrap();
    assert!(j2.is_revoked(&ctl_id));
    assert!(!j2.is_revoked(&t_id));
    assert!(j2.delegation(&t_id).is_some(), "issue is journaled");
    // Only token IDs reached the journal, never a token or its signature.
    let mac_of = |s: &str| s.rsplit('.').next().unwrap().to_owned();
    for e in std::fs::read_dir(&dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_file() {
            let bytes = std::fs::read(&p).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("fgt1."), "{}", p.display());
            assert!(!text.contains(&mac_of(&secret)), "{}", p.display());
            assert!(!text.contains(&mac_of(&ctl_secret)), "{}", p.display());
        }
    }
}

#[test]
fn a_restart_refuses_every_token_until_recovery_completes_and_old_ones_after() {
    let dir = tmp();
    let clk = Arc::new(Clk(AtomicU64::new(1_000_000)));
    let (token, peer) = {
        let (j, _) = Journal::open(dir.path(), opts(&clk)).unwrap();
        j.open_session(P, &SessionId::parse(&uuid(1)).unwrap())
            .unwrap();
        let id = running(&j, "w1", 10, 100);
        let j = Arc::new(j);
        let a = Authority::new(j.clone(), clk.clone(), uid()).unwrap();
        a.enroll(Enrollment::workload("worker-1", &j.incarnation(&id).unwrap(), uid()).unwrap())
            .unwrap();
        a.mark_recovered();
        let t = a
            .issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
        (t.token, peer_of(&j, &id))
    };
    let (j, _) = Journal::open(dir.path(), opts(&clk)).unwrap();
    let j = Arc::new(j);
    let a = Authority::new(j.clone(), clk.clone(), uid()).unwrap();
    let id = j.live_incarnations()[0].id.clone();
    a.enroll(Enrollment::workload("worker-1", &j.incarnation(&id).unwrap(), uid()).unwrap())
        .unwrap();
    let req = line(json!({"op": "du", "fork": "f1"}), &token);
    let mut c = a.connect(Box::new(Fake::new(peer)), None);
    // Recovery has not completed. Every token is refused, and none is issued.
    assert_eq!(reason(c.admit(&req)), RECOVERY_INCOMPLETE);
    assert_eq!(
        a.issue_root("worker-1", "job-2", grant(), None, None)
            .unwrap_err()
            .reason,
        RECOVERY_INCOMPLETE
    );
    a.mark_recovered();
    // The old token belongs to the previous generation.
    assert_eq!(reason(c.admit(&req)), TOKEN_AUDIENCE_MISMATCH);
    let fresh = a
        .issue_root("worker-1", "job-2", grant(), None, None)
        .unwrap();
    assert_eq!(
        reason(c.admit(&line(json!({"op": "du", "fork": "f1"}), &fresh.token))),
        SCOPE_DENIED
    );
}

// ---- delegation ---------------------------------------------------------------

/// A child token goes through the library (`Authority::issue_child`): the wire has no
/// `delegate_token` or `revoke_token` verb.
fn child_of(
    w: &World,
    parent: &Issued,
    to: &str,
    g: &Grant,
    ttl: Option<u64>,
) -> Result<(Token, String), String> {
    w.a.issue_child(&parent.token_id, to, g.clone(), ttl)
        .map(|i| (i.token, i.token_id))
        .map_err(|r| r.reason)
}

#[test]
fn a_child_token_wider_than_its_parent_is_refused() {
    let w = world();
    let mut pg = grant();
    pg.mutation_budget = Some(5);
    let t = w.a.issue_root("worker-1", "job-1", pg, None, None).unwrap();
    let base = || {
        let mut g = grant();
        g.mutation_budget = Some(5);
        g
    };
    let mut widened: Vec<Grant> = vec![];
    let mut g = base();
    g.ops.insert("create".into());
    widened.push(g);
    let mut g = base();
    g.services.insert("w9".into());
    widened.push(g);
    let mut g = base();
    g.deployments.insert("bank".into());
    widened.push(g);
    let mut g = base();
    g.images.insert("other".into());
    widened.push(g);
    let mut g = base();
    g.endpoints.insert("collector".into());
    widened.push(g);
    let mut g = base();
    g.mounts.insert("vol-9".into());
    widened.push(g);
    let mut g = base();
    g.profiles.insert("ci-isolated".into());
    widened.push(g);
    let mut g = base();
    g.ceilings.insert("memory_bytes".into(), 1 << 40);
    widened.push(g);
    let mut g = base();
    g.ceilings.insert("pids".into(), 1);
    widened.push(g);
    let mut g = base();
    g.mutation_budget = Some(6);
    widened.push(g);
    let mut g = base();
    g.mutation_budget = None;
    widened.push(g);
    for g in widened {
        assert_eq!(
            child_of(&w, &t, "worker-2", &g, None).unwrap_err(),
            GRANT_WIDER_THAN_PARENT,
            "{g:?}"
        );
    }
    // A subset is issued.
    let mut ok = base();
    ok.ops = set(&["status"]);
    child_of(&w, &t, "worker-2", &ok, None).unwrap();
}

#[test]
fn a_child_cannot_outlive_its_parent() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-2", grant(), Some(10 * 60_000), None)
            .unwrap();
    // Longer than the parent is refused.
    assert_eq!(
        child_of(&w, &t, "worker-2", &grant(), Some(11 * 60_000)).unwrap_err(),
        TTL_INVALID
    );
    // The default is the lesser of 15 minutes and the parent's remainder.
    let (_, id) = child_of(&w, &t, "worker-2", &grant(), None).unwrap();
    assert_eq!(w.j.delegation(&id).unwrap().3, t.expires_ms);
    w.clk.0.fetch_add(4 * 60_000, Ordering::SeqCst);
    let (_, id) = child_of(&w, &t, "worker-2", &grant(), None).unwrap();
    assert_eq!(w.j.delegation(&id).unwrap().3, t.expires_ms);
    // An expired parent issues nothing.
    w.clk.0.fetch_add(10 * 60_000, Ordering::SeqCst);
    assert_eq!(
        child_of(&w, &t, "worker-2", &grant(), None).unwrap_err(),
        GRANT_EXPIRED
    );
    // A child goes only to an enrolled principal.
    let t =
        w.a.issue_root("worker-1", "job-3", grant(), None, None)
            .unwrap();
    assert_eq!(
        child_of(&w, &t, "nobody", &grant(), None).unwrap_err(),
        NOT_ENROLLED
    );
}

#[test]
fn the_budget_is_shared_with_every_ancestor_and_revoking_a_parent_revokes_children() {
    let w = world();
    let mut pg = grant();
    pg.mutation_budget = Some(3);
    let t = w.a.issue_root("worker-1", "job-1", pg, None, None).unwrap();
    let (mut c1, _) = conn(&w, &w.w1.1);
    let mut cg = grant();
    cg.mutation_budget = Some(3);
    let (child, child_id) = child_of(&w, &t, "worker-2", &cg, None).unwrap();
    let (mut c2, _) = conn(&w, &w.w2.1);
    let stop = |t: &Token| line(json!({"op": "stop", "scope": scope_of("w1")}), t);
    // The child spends two and the parent one: the ancestry budget is 3.
    admitted(c2.admit(&stop(&child)));
    admitted(c2.admit(&stop(&child)));
    admitted(c1.admit(&stop(&t.token)));
    assert_eq!(reason(c2.admit(&stop(&child))), BUDGET_EXHAUSTED);
    assert_eq!(reason(c1.admit(&stop(&t.token))), BUDGET_EXHAUSTED);
    // The parent revokes itself: the child goes with it, on a fresh connection.
    w.a.revoke(&t.token_id, "revoked on demand").unwrap();
    let (mut fresh, _) = conn(&w, &w.w2.1);
    assert_eq!(reason(fresh.admit(&stop(&child))), GRANT_REVOKED);
    assert!(
        !w.j.is_revoked(&child_id),
        "the child is revoked by ancestry"
    );
}

// ---- revocation on a full disk -------------------------------------------------

/// A world whose disk refuses every revocation record while the switch is on.
fn world_with_full_switch() -> (World, Arc<AtomicBool>) {
    let full = Arc::new(AtomicBool::new(false));
    let seen = full.clone();
    let hook: FaultHook = Arc::new(move |kind, point, _| {
        if seen.load(Ordering::SeqCst) && kind == "revoke" && point == Point::BeforeWrite {
            Fault::NoSpace
        } else {
            Fault::None
        }
    });
    (world_with(Some(hook)), full)
}

/// An open connection that has presented one token. `conn` is held: dropping it would close the
/// stream by itself.
struct Open {
    _conn: Conn,
    client: UnixStream,
}

impl Open {
    fn present(w: &World, peer: &Peer, token: &Token) -> Open {
        let (client, server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let mut c = w.a.connect(Box::new(Fake::new(peer.clone())), Some(server));
        // The token passes the gate's checks. The line is refused only for its fork.
        assert_eq!(
            reason(c.admit(&line(json!({"op": "du", "fork": "f"}), token))),
            SCOPE_DENIED
        );
        let open = Open { _conn: c, client };
        assert!(!open.is_closed());
        open
    }

    fn is_closed(&self) -> bool {
        match std::io::Read::read(&mut (&self.client), &mut [0u8; 1]) {
            Ok(0) => true,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
            other => panic!("unexpected read: {other:?}"),
        }
    }
}

fn root(w: &World, principal: &str, job: &str) -> Issued {
    w.a.issue_root(principal, job, grant(), None, None).unwrap()
}

/// Three tokens of `job-1` on `worker-1`, each presented on its own open connection, a child of the
/// first presented by `worker-2`, and a bystander of another job that no bulk revoke may touch.
struct Held {
    ids: Vec<String>,
    open: Vec<Open>,
    bystander: (String, Open),
}

fn held(w: &World) -> Held {
    let mut ids = vec![];
    let mut open = vec![];
    for _ in 0..3 {
        let t = root(w, "worker-1", "job-1");
        open.push(Open::present(w, &w.w1.1, &t.token));
        ids.push(t.token_id);
    }
    let child = w.a.issue_child(&ids[0], "worker-2", grant(), None).unwrap();
    open.push(Open::present(w, &w.w2.1, &child.token));
    let other = root(w, "worker-2", "job-2");
    let bystander = (other.token_id, Open::present(w, &w.w2.1, &other.token));
    Held {
        ids,
        open,
        bystander,
    }
}

/// `bulk` selects `selected` tokens, the three of `held` among them. With no space for any revocation
/// record it reports the failure, and still every one is revoked here and every connection that
/// presented one of them, or a descendant, is closed.
fn bulk_revoke_on_a_full_disk(selected: usize, bulk: impl Fn(&World) -> Result<usize, Refusal>) {
    let (w, full) = world_with_full_switch();
    let h = held(&w);
    full.store(true, Ordering::SeqCst);
    assert_eq!(bulk(&w).unwrap_err().reason, PERSISTENCE_FAILED);
    for id in &h.ids {
        assert!(w.j.is_revoked(id), "{id} was left unrevoked");
    }
    for (n, o) in h.open.iter().enumerate() {
        assert!(o.is_closed(), "connection {n} was left open");
    }
    assert_eq!(w.j.undurable_count(), selected);
    assert!(!w.j.is_revoked(&h.bystander.0));
    assert!(!h.bystander.1.is_closed());
}

#[test]
fn end_job_of_on_a_full_disk_revokes_and_disconnects_every_token() {
    bulk_revoke_on_a_full_disk(3, |w| w.a.end_job_of("worker-1", "job-1", "job ended"));
}

#[test]
fn end_job_on_a_full_disk_revokes_and_disconnects_every_token() {
    // The child belongs to the job too, whoever holds it.
    bulk_revoke_on_a_full_disk(4, |w| w.a.end_job("job-1", "job ended"));
}

#[test]
fn retire_incarnation_on_a_full_disk_revokes_and_disconnects_every_token() {
    bulk_revoke_on_a_full_disk(3, |w| w.a.retire_incarnation(&w.w1.0, "retired"));
}

#[test]
fn a_bulk_revoke_whose_later_records_are_written_still_reports_the_refused_one() {
    // Only the first record is refused, on its attempt and on the retry from the reserve.
    let refusals = Arc::new(AtomicU64::new(0));
    let seen = refusals.clone();
    let hook: FaultHook = Arc::new(move |kind, point, _| {
        if kind == "revoke"
            && point == Point::BeforeWrite
            && seen.fetch_add(1, Ordering::SeqCst) < 2
        {
            Fault::NoSpace
        } else {
            Fault::None
        }
    });
    let w = world_with(Some(hook));
    let h = held(&w);
    let refused =
        w.a.end_job_of("worker-1", "job-1", "job ended")
            .unwrap_err();
    assert_eq!(refused.reason, PERSISTENCE_FAILED);
    assert_eq!(w.j.undurable_count(), 0, "the later writes flushed it");
    for id in &h.ids {
        assert!(w.j.is_revoked(id), "{id} was left unrevoked");
    }
    assert_eq!(w.a.end_job_of("worker-1", "job-1", "job ended").unwrap(), 3);
}

#[test]
fn a_revocation_held_in_memory_is_not_success_until_it_is_written() {
    let (w, full) = world_with_full_switch();
    let h = held(&w);
    full.store(true, Ordering::SeqCst);
    let end = |w: &World| w.a.end_job_of("worker-1", "job-1", "job ended");
    assert_eq!(end(&w).unwrap_err().reason, PERSISTENCE_FAILED);
    // The disk is still full: neither a bulk nor a single repeat may claim success.
    assert_eq!(end(&w).unwrap_err().reason, PERSISTENCE_FAILED);
    for id in &h.ids {
        let again = w.a.revoke(id, "operator").unwrap_err();
        assert_eq!(again.reason, PERSISTENCE_FAILED);
    }
    assert_eq!(w.j.undurable_count(), 3, "a repeat holds no second copy");
    full.store(false, Ordering::SeqCst);
    assert_eq!(end(&w).unwrap(), 3);
    assert_eq!(w.j.undurable_count(), 0);
    assert!(w.j.degraded().is_none());
    let clk = w.clk.clone();
    let Held {
        ids,
        open,
        bystander,
    } = h;
    let (bystander_id, bystander_open) = bystander;
    drop((open, bystander_open));
    let World { dir, a, j, .. } = w;
    drop((a, j));
    let (j2, _) = Journal::open(dir.path(), opts(&clk)).unwrap();
    for id in &ids {
        assert!(j2.is_revoked(id), "{id} is revoked on disk");
    }
    assert!(!j2.is_revoked(&bystander_id));
}

#[test]
fn the_token_plane_on_a_full_disk_revokes_the_tokens_of_every_job() {
    let (w, full) = world_with_full_switch();
    let tokens: Vec<Issued> = ["job-1", "job-1", "job-2", "job-2"]
        .iter()
        .map(|job| root(&w, "worker-1", job))
        .collect();
    let plane = TokenPlane {
        authority: w.a.clone(),
        jobs: vec![("c1".into(), "job-1".into()), ("c2".into(), "job-2".into())],
    };
    let scopes = vec!["c1".to_string(), "c2".to_string()];
    let n = Narrowing {
        txn: "t1".into(),
        scope: "c1".into(),
        subtree: scopes.clone(),
        revoke_scopes: scopes,
    };
    full.store(true, Ordering::SeqCst);
    let failed = plane.enforce(&n).unwrap_err();
    assert!(
        failed.contains("job job-1") && failed.contains("job job-2"),
        "{failed}"
    );
    for t in &tokens {
        assert!(w.j.is_revoked(&t.token_id), "{} unrevoked", t.token_id);
    }
    // A repeat of the transaction's step must not pass while the records are only in memory.
    plane.enforce(&n).unwrap_err();
    full.store(false, Ordering::SeqCst);
    plane.enforce(&n).unwrap();
}

// ---- lifecycle, forgery, closing ----------------------------------------------

#[test]
fn a_job_end_or_a_retired_incarnation_revokes_its_tokens() {
    let w = world();
    let a =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let b =
        w.a.issue_root("worker-2", "job-2", grant(), None, None)
            .unwrap();
    assert_eq!(w.a.end_job("job-1", "job ended").unwrap(), 1);
    let (mut c1, _) = conn(&w, &w.w1.1);
    assert_eq!(
        reason(c1.admit(&line(json!({"op": "du", "fork": "f"}), &a.token))),
        GRANT_REVOKED
    );
    // Retire worker-2's incarnation in the journal. No one calls revoke.
    w.j.transition(&w.w2.0, Lifecycle::Stopping, None, None)
        .unwrap();
    w.j.transition(&w.w2.0, Lifecycle::Exited, Some(ExitView::Unobserved), None)
        .unwrap();
    let (mut c2, _) = conn(&w, &w.w2.1);
    assert_eq!(
        reason(c2.admit(&line(json!({"op": "du", "fork": "f"}), &b.token))),
        GRANT_REVOKED
    );
    assert!(w.j.is_revoked(&b.token_id), "the refusal is recorded");
}

#[test]
fn retiring_an_incarnation_by_name_revokes_its_tokens_and_closes_nothing_else() {
    let w = world();
    let a =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let b =
        w.a.issue_root("worker-2", "job-2", grant(), None, None)
            .unwrap();
    assert_eq!(w.a.retire_incarnation(&w.w1.0, "retired").unwrap(), 1);
    assert!(w.j.is_revoked(&a.token_id));
    assert!(!w.j.is_revoked(&b.token_id));
}

// ---- a revoke against a racing request and a racing issue -----------------------------------

/// A test hook that parks the first call at one pause point until the test lets it go.
struct Parked {
    reached: std::sync::mpsc::Receiver<()>,
    resume: std::sync::mpsc::Sender<()>,
}

impl Parked {
    fn at(a: &Arc<Authority>, point: Pause) -> Parked {
        let (reached_tx, reached) = std::sync::mpsc::channel();
        let (resume, resume_rx) = std::sync::mpsc::channel::<()>();
        let resume_rx = Mutex::new(resume_rx);
        let once = AtomicBool::new(false);
        a.set_pause_hook(Some(Arc::new(move |at| {
            if at == point && !once.swap(true, Ordering::SeqCst) {
                reached_tx.send(()).unwrap();
                resume_rx.lock().unwrap().recv().unwrap();
            }
        })));
        Parked { reached, resume }
    }

    fn wait(&self) {
        self.reached
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the paused call was reached");
    }

    fn go(&self) {
        self.resume.send(()).unwrap();
    }
}

/// What a first request on a new connection did when a revoke of its token returned between the
/// request's revocation check and the record of its connection.
struct FirstRequest {
    reply: String,
    closed: bool,
    revoke_ok: bool,
}

fn first_request_races_a_revoke(defeat: Option<fastenv::socket_grant::Defeat>) -> FirstRequest {
    let w = world();
    let t = root(&w, "worker-1", "job-1");
    let (client, server) = UnixStream::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    let mut c =
        w.a.connect(Box::new(Fake::new(w.w1.1.clone())), Some(server));
    if let Some(d) = defeat {
        c.defeat = d;
    }
    let parked = Parked::at(&w.a, Pause::AfterVerify);
    let req = line(json!({"op": "du", "fork": "f"}), &t.token);
    let request = std::thread::spawn(move || {
        let reply = reason(c.admit(&req));
        (c, reply)
    });
    parked.wait();
    // The request passed its revocation check. The revoke now returns before it is recorded.
    let revoke_ok = w.a.revoke(&t.token_id, "operator").is_ok();
    parked.go();
    let (_conn, reply) = request.join().unwrap();
    let open = Open { _conn, client };
    FirstRequest {
        reply,
        closed: open.is_closed(),
        revoke_ok,
    }
}

#[test]
fn a_revoke_that_returns_before_a_first_request_is_recorded_still_closes_its_connection() {
    let r = first_request_races_a_revoke(None);
    assert!(r.revoke_ok);
    assert_eq!(r.reply, GRANT_REVOKED, "the request is not admitted");
    assert!(
        r.closed,
        "the connection is closed once the request resumes"
    );
}

#[test]
fn defeat_run_without_the_second_revocation_read_the_racing_request_is_admitted() {
    let r =
        first_request_races_a_revoke(Some(fastenv::socket_grant::Defeat::SkipRevocationRecheck));
    assert!(r.revoke_ok);
    assert_ne!(r.reply, GRANT_REVOKED, "the old order admits the request");
    assert!(!r.closed, "and leaves its connection open");
}

/// One token issued before a bulk revoke, the bulk revoke paused after it selected, then a root
/// issue for the same job and principal and a child issue under the selected token, both started in
/// the pause. Returns each issue's outcome as the reason a later request with it is refused, or
/// `"not issued"`.
fn issues_race_a_bulk_revoke(
    defeat: bool,
    bulk: impl FnOnce(&World) -> Result<usize, Refusal> + Send + 'static,
) -> (String, String) {
    let w = Arc::new(world());
    w.a.set_defeat_issue_exclusion(defeat);
    let parent = root(&w, "worker-1", "job-1");
    let parked = Parked::at(&w.a, Pause::AfterSelect);
    let ending = {
        let w = w.clone();
        std::thread::spawn(move || bulk(&w))
    };
    parked.wait();
    let late_root = w.a.issue_root("worker-1", "job-1", grant(), None, None);
    let late_child = w.a.issue_child(&parent.token_id, "worker-2", grant(), None);
    parked.go();
    ending.join().unwrap().unwrap();
    let outcome = |issued: Result<Issued, Refusal>, peer: &Peer| match issued {
        Err(_) => "not issued".to_owned(),
        Ok(i) => {
            let (mut c, _) = conn(&w, peer);
            reason(c.admit(&line(json!({"op": "du", "fork": "f"}), &i.token)))
        }
    };
    let root_outcome = outcome(late_root, &w.w1.1);
    let child_outcome = outcome(late_child, &w.w2.1);
    (root_outcome, child_outcome)
}

fn assert_each_issue_is_refused_or_revoked(outcome: (String, String)) {
    for o in [&outcome.0, &outcome.1] {
        assert!(
            o == "not issued" || o == GRANT_REVOKED,
            "an issue racing a bulk revoke left a usable token: {outcome:?}"
        );
    }
}

#[test]
fn an_issue_racing_end_job_is_refused_or_revoked() {
    assert_each_issue_is_refused_or_revoked(issues_race_a_bulk_revoke(false, |w| {
        w.a.end_job("job-1", "job ended")
    }));
}

#[test]
fn an_issue_racing_end_job_of_is_refused_or_revoked() {
    assert_each_issue_is_refused_or_revoked(issues_race_a_bulk_revoke(false, |w| {
        w.a.end_job_of("worker-1", "job-1", "job ended")
    }));
}

#[test]
fn an_issue_racing_retire_incarnation_is_refused_or_revoked() {
    assert_each_issue_is_refused_or_revoked(issues_race_a_bulk_revoke(false, |w| {
        w.a.retire_incarnation(&w.w1.0, "retired")
    }));
}

/// A bulk revoke the defeat run calls on a world.
type BulkRevoke = fn(&World) -> Result<usize, Refusal>;

#[test]
fn defeat_run_without_the_issue_exclusion_a_racing_root_issue_stays_usable() {
    let calls: [(&str, BulkRevoke); 3] = [
        ("end_job", |w| w.a.end_job("job-1", "job ended")),
        ("end_job_of", |w| {
            w.a.end_job_of("worker-1", "job-1", "job ended")
        }),
        ("retire_incarnation", |w| {
            w.a.retire_incarnation(&w.w1.0, "retired")
        }),
    ];
    for (name, bulk) in calls {
        let (root_outcome, _) = issues_race_a_bulk_revoke(true, bulk);
        assert_ne!(
            root_outcome, GRANT_REVOKED,
            "{name}: with the exclusion removed the late root token is not revoked"
        );
        assert_ne!(root_outcome, "not issued", "{name}");
    }
}

#[test]
fn an_issue_after_a_bulk_revoke_returned_succeeds_as_before() {
    let w = world();
    let usable = |t: &Issued, what: &str| {
        let (mut c, _) = conn(&w, &w.w1.1);
        let got = reason(c.admit(&line(json!({"op": "du", "fork": "f"}), &t.token)));
        // The token passes the gate: only the fork is refused.
        assert_eq!(got, SCOPE_DENIED, "{what}");
        assert!(!w.j.is_revoked(&t.token_id), "{what}");
    };
    root(&w, "worker-1", "job-1");
    w.a.end_job("job-1", "job ended").unwrap();
    usable(&root(&w, "worker-1", "job-1"), "after end_job");
    w.a.end_job_of("worker-1", "job-1", "job ended").unwrap();
    usable(&root(&w, "worker-1", "job-1"), "after end_job_of");
    w.a.retire_incarnation(&w.w1.0, "retired").unwrap();
    usable(&root(&w, "worker-1", "job-1"), "after retire_incarnation");
}

#[test]
fn forged_missing_and_malformed_tokens_are_refused() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let (mut c, _) = conn(&w, &w.w1.1);
    let wire = t.token.expose().to_owned();
    let parts: Vec<&str> = wire.split('.').collect();
    let du = |tok: &Token| line(json!({"op": "du", "fork": "f"}), tok);
    // No token at all.
    assert_eq!(
        reason(c.admit(&json!({"op": "du", "fork": "f"}).to_string())),
        TOKEN_MISSING
    );
    // A flipped signature.
    let mut mac = parts[3].to_owned();
    let flip = if mac.starts_with('0') { "1" } else { "0" };
    mac.replace_range(0..1, flip);
    let forged = format!("{}.{}.{}.{mac}", parts[0], parts[1], parts[2]);
    assert_eq!(
        reason(c.admit(&du(&Token::from_wire(&forged)))),
        TOKEN_INVALID
    );
    // Claims widened and the old signature kept.
    let mut claims: Value = serde_json::from_slice(&hex::decode(parts[2]).unwrap()).unwrap();
    claims["grant"]["ops"] = json!(["exec", "fork", "replace", "remove"]);
    let wide = format!(
        "{}.{}.{}.{}",
        parts[0],
        parts[1],
        hex::encode(claims.to_string()),
        parts[3]
    );
    assert_eq!(
        reason(c.admit(&du(&Token::from_wire(&wide)))),
        TOKEN_INVALID
    );
    // The principal changed to another peer's, signature kept.
    let mut claims: Value = serde_json::from_slice(&hex::decode(parts[2]).unwrap()).unwrap();
    claims["aud_principal"] = json!("worker-2");
    let swapped = format!(
        "{}.{}.{}.{}",
        parts[0],
        parts[1],
        hex::encode(claims.to_string()),
        parts[3]
    );
    assert_eq!(
        reason(c.admit(&du(&Token::from_wire(&swapped)))),
        TOKEN_INVALID
    );
    // Garbage in every shape.
    let long = "f".repeat(MAX_TOKEN_BYTES + 1);
    for g in [
        "",
        "x",
        "fgt1...",
        "fgt1.a.b.c",
        long.as_str(),
        "fgt2.a.b.c",
    ] {
        let r = reason(c.admit(&du(&Token::from_wire(g))));
        assert!(r == TOKEN_INVALID || r == TOKEN_AUDIENCE_MISMATCH, "{r}");
    }
    // Not JSON, and a token that is not a string.
    assert_eq!(reason(c.admit("{not json")), TOKEN_INVALID);
    assert_eq!(
        reason(c.admit(&json!({"op": "du", "token": 7}).to_string())),
        TOKEN_INVALID
    );
}

#[test]
fn three_refusals_close_the_connection() {
    let w = world();
    let (mut c, _) = conn(&w, &w.w1.1);
    assert!(!c.should_close());
    for _ in 0..3 {
        assert_eq!(
            reason(c.admit(&json!({"op": "du"}).to_string())),
            TOKEN_MISSING
        );
    }
    assert!(c.should_close());
}

#[test]
fn a_foreign_host_account_or_stale_identity_cannot_be_enrolled() {
    let w = world();
    let v = w.j.incarnation(&w.w1.0).unwrap();
    let mut e = Enrollment::workload("worker-9", &v, uid()).unwrap();
    e.host_uid = uid() + 1;
    assert_eq!(w.a.enroll(e).unwrap_err().reason, HOST_ACCOUNT_UNAUTHORIZED);
    let mut e = Enrollment::workload("worker-9", &v, uid()).unwrap();
    e.start_time += 1;
    assert_eq!(w.a.enroll(e).unwrap_err().reason, NOT_ENROLLED);
    let mut e = Enrollment::workload("worker-9", &v, uid()).unwrap();
    e.boot_id = "boot-2".into();
    assert_eq!(w.a.enroll(e).unwrap_err().reason, NOT_ENROLLED);
    // The same process cannot be a second principal.
    let e = Enrollment::workload("worker-9", &v, uid()).unwrap();
    assert_eq!(w.a.enroll(e).unwrap_err().reason, NOT_ENROLLED);
    // A principal that is not enrolled gets no token.
    assert_eq!(
        w.a.issue_root("nobody", "j", grant(), None, None)
            .unwrap_err()
            .reason,
        NOT_ENROLLED
    );
}

#[test]
fn token_material_never_appears_in_debug_output_or_refusals() {
    let w = world();
    let t =
        w.a.issue_root("worker-1", "job-1", grant(), None, None)
            .unwrap();
    let secret = t.token.expose().to_owned();
    for s in [
        format!("{:?}", t.token),
        format!("{}", t.token),
        format!("{t:?}"),
        format!("{:?}", w.a),
    ] {
        assert!(!s.contains(&secret) && !s.contains("fgt1."), "{s}");
    }
    let (mut c, _) = conn(&w, &w.w2.1);
    let a = c.admit(&line(json!({"op": "du", "fork": "f"}), &t.token));
    let Admit::Reply(v) = a else { panic!() };
    assert!(!v.to_string().contains(&secret));
}

// ---- the gated connection of the service, over a real socket -------------------
//
// `serve_gated_connection` serves version 0 requests (service::v0), so these tests need the
// `redesign-pending` feature (crates/fastenv/docs/architecture.md, "The redesign-pending feature").
#[cfg(feature = "redesign-pending")]
mod gated_v0_connection {
    use super::*;
    use fastenv::recovery::ProcessProbe;
    use fastenv::socket_grant::Defeat as GrantDefeat;
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::path::Path;

    /// Serve `server` on a thread. SO_PASSCRED goes on first, as `serve_gated`
    /// does for its listener, so no byte a peer writes lacks its sender.
    fn serve_in_thread(
        auth: &Arc<Authority>,
        root: &Path,
        server: UnixStream,
    ) -> std::thread::JoinHandle<anyhow::Result<()>> {
        enable_passcred(&server).unwrap();
        let (auth, rp) = (auth.clone(), root.to_path_buf());
        std::thread::spawn(move || {
            fastenv::service::serve_gated_connection(
                &rp,
                &fastenv::telemetry::Telemetry::disabled(),
                &auth,
                server,
            )
        })
    }

    #[test]
    fn the_gated_service_connection_checks_every_line_over_a_real_socket() {
        let w = world();
        let (client, server) = UnixStream::pair().unwrap();
        let me = StreamPeer::of(&server).unwrap().now().unwrap().unwrap();
        w.a.enroll(Enrollment::controller("ctl-1", &me, BOOT))
            .unwrap();
        let t =
            w.a.issue_root("ctl-1", "job-c", grant(), None, None)
                .unwrap();
        let root = tmp();
        let h = serve_in_thread(&w.a, root.path(), server);
        let mut wr = client.try_clone().unwrap();
        let mut rd = BufReader::new(client);
        let mut ask = |l: String| -> Value {
            wr.write_all(l.as_bytes()).unwrap();
            wr.write_all(b"\n").unwrap();
            let mut s = String::new();
            rd.read_line(&mut s).unwrap();
            serde_json::from_str(&s).unwrap()
        };
        // No token: refused before any operation.
        assert_eq!(
            ask(json!({"op": "du", "fork": "f1"}).to_string())["error"]["message"],
            TOKEN_MISSING
        );
        // An ungranted image passes no gate.
        let r = ask(line(
            json!({"op": "fork", "cli": "nope", "name": "f1"}),
            &t.token,
        ));
        assert_eq!(r["error"]["message"], NOT_GRANTED);
        // A granted image passes the gate and reaches the service, which refuses
        // it for its own reason: the operator listed no such agent CLI.
        let r = ask(line(
            json!({"op": "fork", "cli": "claude", "name": "f1"}),
            &t.token,
        ));
        assert_eq!(r["error"]["kind"], "refused");
        assert!(
            r["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not supported"),
            "{r}"
        );
        // The fork did not succeed, so the caller owns nothing.
        assert_eq!(
            ask(line(json!({"op": "du", "fork": "f1"}), &t.token))["error"]["message"],
            SCOPE_DENIED
        );
        // Revocation closes this very connection.
        w.a.revoke(&t.token_id, "operator").unwrap();
        let mut s = String::new();
        assert_eq!(rd.read_line(&mut s).unwrap(), 0);
        h.join().unwrap().unwrap();
    }

    // ---- real process sender verification & descriptor transfer tests -------------

    fn send_fd(sock: &UnixStream, fd: RawFd) -> std::io::Result<()> {
        send_fd_with(sock, b"x", fd)
    }

    /// Send `data` with `fd` attached as SCM_RIGHTS.
    fn send_fd_with(sock: &UnixStream, data: &[u8], fd: RawFd) -> std::io::Result<()> {
        let mut iov = libc::iovec {
            iov_base: data.as_ptr() as *mut libc::c_void,
            iov_len: data.len(),
        };
        let mut cmsg_buf =
            [0u8; unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize }];
        let msg = libc::msghdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: cmsg_buf.as_mut_ptr() as *mut libc::c_void,
            msg_controllen: cmsg_buf.len() as _,
            msg_flags: 0,
        };
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
            std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut RawFd, fd);
        }
        let rc = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, 0) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn recv_fd(sock: &UnixStream) -> std::io::Result<RawFd> {
        let dummy = [0u8; 1];
        let mut iov = libc::iovec {
            iov_base: dummy.as_ptr() as *mut libc::c_void,
            iov_len: 1,
        };
        let mut cmsg_buf =
            [0u8; unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize }];
        let mut msg = libc::msghdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: &mut iov,
            msg_iovlen: 1,
            msg_control: cmsg_buf.as_mut_ptr() as *mut libc::c_void,
            msg_controllen: cmsg_buf.len() as _,
            msg_flags: 0,
        };
        let rc = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, 0) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut received_fd = None;
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_ptr = libc::CMSG_DATA(cmsg) as *const RawFd;
                    received_fd = Some(std::ptr::read_unaligned(data_ptr));
                    break;
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        received_fd.ok_or_else(|| std::io::Error::other("no fd in ancillary data"))
    }

    fn run_worker_child(ipc: UnixStream) -> ! {
        // The fork copied every descriptor this multi-threaded test process held,
        // including sockets of other tests. Keeping them open would hold a closed
        // connection open, so drop all but the control channel.
        let keep = ipc.as_raw_fd();
        for fd in 3..4096 {
            if fd != keep {
                // SAFETY: closing a descriptor number has no memory effect, and
                // this child only ever runs this function and then exits.
                unsafe { libc::close(fd) };
            }
        }
        let mut reader = BufReader::new(ipc.try_clone().unwrap());
        let mut writer = ipc;
        let mut held_fd: Option<UnixStream> = None;

        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                unsafe { libc::_exit(0) };
            }
            let line = line.trim();
            let parts: Vec<&str> = line.splitn(2, ' ').collect();
            match parts[0] {
                "PING" => {
                    writer.write_all(b"PONG\n").unwrap();
                }
                "SET_FD" => {
                    writer.write_all(b"READY\n").unwrap();
                    let fd = recv_fd(reader.get_ref()).unwrap();
                    held_fd = Some(unsafe { UnixStream::from_raw_fd(fd) });
                    writer.write_all(b"OK\n").unwrap();
                }
                "ASK" => {
                    let req = parts[1];
                    let s = held_fd.as_mut().expect("no held fd");
                    let mut req_bytes = req.as_bytes().to_vec();
                    req_bytes.push(b'\n');
                    if s.write_all(&req_bytes).is_err() {
                        writer
                            .write_all(b"{\"error\": \"write_failed\"}\n")
                            .unwrap();
                        continue;
                    }
                    let mut s_reader = BufReader::new(s.try_clone().unwrap());
                    let mut reply = String::new();
                    if s_reader.read_line(&mut reply).unwrap_or(0) == 0 {
                        writer.write_all(b"{\"eof\": true}\n").unwrap();
                    } else {
                        writer.write_all(reply.as_bytes()).unwrap();
                    }
                }
                "SEND" | "SENDLN" => {
                    // Write without waiting for a reply. `SEND` adds no newline.
                    let s = held_fd.as_mut().expect("no held fd");
                    let mut bytes = parts.get(1).copied().unwrap_or("").as_bytes().to_vec();
                    if parts[0] == "SENDLN" {
                        bytes.push(b'\n');
                    }
                    s.write_all(&bytes).unwrap();
                    writer.write_all(b"SENT\n").unwrap();
                }
                "EXIT" => {
                    unsafe { libc::_exit(0) };
                }
                _ => panic!("unknown command: {line}"),
            }
        }
    }

    struct RealWorker {
        pid: libc::pid_t,
        ipc: UnixStream,
    }

    impl RealWorker {
        fn spawn() -> RealWorker {
            let (p_ipc, c_ipc) = UnixStream::pair().unwrap();
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                panic!("fork failed");
            }
            if pid == 0 {
                drop(p_ipc);
                run_worker_child(c_ipc);
            }
            drop(c_ipc);
            let mut w = RealWorker { pid, ipc: p_ipc };
            w.ping();
            w
        }

        fn ping(&mut self) {
            self.ipc.write_all(b"PING\n").unwrap();
            let mut rd = BufReader::new(&self.ipc);
            let mut s = String::new();
            rd.read_line(&mut s).unwrap();
            assert_eq!(s.trim(), "PONG");
        }

        fn set_fd(&mut self, stream: UnixStream) {
            self.ipc.write_all(b"SET_FD\n").unwrap();
            let mut rd = BufReader::new(&self.ipc);
            let mut s = String::new();
            rd.read_line(&mut s).unwrap();
            assert_eq!(s.trim(), "READY");

            send_fd(&self.ipc, stream.as_raw_fd()).unwrap();
            let mut s2 = String::new();
            rd.read_line(&mut s2).unwrap();
            assert_eq!(s2.trim(), "OK");
        }

        fn ask(&mut self, req: &str) -> Value {
            let msg = format!("ASK {req}\n");
            self.ipc.write_all(msg.as_bytes()).unwrap();
            let mut rd = BufReader::new(&self.ipc);
            let mut s = String::new();
            rd.read_line(&mut s).unwrap();
            serde_json::from_str(s.trim()).expect("valid json reply")
        }

        /// Write raw text on the held descriptor and return without a reply.
        fn send(&mut self, verb: &str, text: &str) {
            self.ipc
                .write_all(format!("{verb} {text}\n").as_bytes())
                .unwrap();
            let mut rd = BufReader::new(&self.ipc);
            let mut s = String::new();
            rd.read_line(&mut s).unwrap();
            assert_eq!(s.trim(), "SENT");
        }

        fn exit(mut self) {
            let _ = self.ipc.write_all(b"EXIT\n");
            let mut status = 0;
            unsafe { libc::waitpid(self.pid, &mut status, 0) };
        }
    }

    impl Drop for RealWorker {
        fn drop(&mut self) {
            let _ = self.ipc.write_all(b"EXIT\n");
            let mut status = 0;
            unsafe { libc::waitpid(self.pid, &mut status, 0) };
        }
    }

    fn enroll_worker(w: &World, name: &str, pid: libc::pid_t) {
        let probe = fastenv::recovery::LinuxProbe::new(Path::new("/sys/fs/cgroup"), "");
        let obs = probe
            .pin(pid as u32)
            .unwrap()
            .unwrap()
            .observed()
            .unwrap()
            .unwrap();
        let peer = Peer {
            uid: uid(),
            pid: pid as u32,
            start_time: obs.start_time,
            cgroup: obs.cgroup,
        };
        w.a.enroll(Enrollment::controller(name, &peer, BOOT))
            .unwrap();
    }

    /// Write one request line on `s` and read the gate's reply.
    fn ask_on(s: &UnixStream, l: &str) -> Value {
        (&*s).write_all(format!("{l}\n").as_bytes()).unwrap();
        let mut r = String::new();
        BufReader::new(s).read_line(&mut r).unwrap();
        serde_json::from_str(&r).unwrap()
    }

    /// The service ran the request: the gate let it through, and the service
    /// refused it for its own reason, since the operator listed no agent CLI.
    fn reached_the_service(r: &Value) -> bool {
        r["error"]["kind"] == "refused"
            && r["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("not supported"))
    }

    #[test]
    fn real_processes_direct_token_and_transferred_descriptor_with_defeat() {
        let w = world();
        let root = tmp();

        // Process A, the creator, is this test process. Process B is a forked
        // child. Both are enrolled, under different principals.
        let (client_a, server_a) = UnixStream::pair().unwrap();
        let me = StreamPeer::of(&server_a).unwrap().now().unwrap().unwrap();
        w.a.enroll(Enrollment::controller("creator-a", &me, BOOT))
            .unwrap();
        let mut worker_b = RealWorker::spawn();
        enroll_worker(&w, "worker-b", worker_b.pid);
        let token_a =
            w.a.issue_root("creator-a", "job-a", grant(), None, None)
                .unwrap();
        let token_b =
            w.a.issue_root("worker-b", "job-b", grant(), None, None)
                .unwrap();
        let h_a = serve_in_thread(&w.a, root.path(), server_a);
        let fork = |t: &Token| line(json!({"op": "fork", "cli": "claude", "name": "fork-a"}), t);

        // Direct token: A sends its own token and the request reaches the service.
        let r = ask_on(&client_a, &fork(&token_a.token));
        assert!(reached_the_service(&r), "{r}");

        // Transferred descriptor plus token: A passes the connected descriptor
        // and its token to B and stays alive, keeping its own copy of the
        // descriptor. B's request is B's, not A's.
        worker_b.set_fd(client_a.try_clone().unwrap());
        let r = worker_b.ask(&fork(&token_a.token));
        assert_eq!(r["error"]["message"], TOKEN_AUDIENCE_MISMATCH, "{r}");
        // B's own token on the same descriptor is checked against B.
        let r = worker_b.ask(&fork(&token_b.token));
        assert!(reached_the_service(&r), "{r}");
        // A, still alive, still holds the descriptor and is still itself.
        let r = ask_on(&client_a, &fork(&token_a.token));
        assert!(reached_the_service(&r), "{r}");

        // Revoking A's token closes the connection under both holders.
        w.a.revoke(&token_a.token_id, "test-revocation").unwrap();
        let r = worker_b.ask(&fork(&token_a.token));
        assert!(r.get("eof").is_some() || r.get("error").is_some(), "{r}");
        let _ = h_a.join();

        // Defeat run: the same transfer, with the gate checking the connection
        // creator in place of the sender. B's identical request with A's token
        // now reaches the service, so the transferred case above is what the
        // per-request sender check refuses.
        let token_a2 =
            w.a.issue_root("creator-a", "job-a2", grant(), None, None)
                .unwrap();
        let (client_d, server_d) = UnixStream::pair().unwrap();
        enable_passcred(&server_d).unwrap();
        let (auth, rp) = (w.a.clone(), root.path().to_path_buf());
        let h_d = std::thread::spawn(move || {
            fastenv::service::serve_gated_connection_with_defeat(
                &rp,
                &fastenv::telemetry::Telemetry::disabled(),
                &auth,
                server_d,
                GrantDefeat::SubstituteConnectionPeer,
            )
        });
        worker_b.set_fd(client_d);
        let r = worker_b.ask(&fork(&token_a2.token));
        assert!(
            reached_the_service(&r),
            "with the sender check defeated, B acts with A's token: {r}"
        );

        w.a.revoke(&token_a2.token_id, "clean up defeat").unwrap();
        let _ = h_d.join();
        worker_b.exit();
    }

    #[test]
    fn stale_peer_and_revoked_old_connection_cases() {
        let w = world();
        let root = tmp();

        let mut worker = RealWorker::spawn();
        enroll_worker(&w, "stale-holder", worker.pid);
        let token =
            w.a.issue_root("stale-holder", "job-s", grant(), None, None)
                .unwrap();

        let (client, server) = UnixStream::pair().unwrap();
        let h = serve_in_thread(&w.a, root.path(), server);

        // We clone the client descriptor so we can write to it after worker terminates
        let client_dup = client.try_clone().unwrap();
        worker.set_fd(client);

        // The enrolled holder is not the creator of the connection, and its own
        // request on it reaches the service.
        let r1 = worker.ask(&line(
            json!({"op": "fork", "cli": "claude", "name": "f1"}),
            &token.token,
        ));
        assert!(reached_the_service(&r1), "{r1}");

        // Stale-peer case: worker terminates!
        worker.exit();

        // Now send a request on client_dup after the sender process has terminated:
        let mut wr = client_dup.try_clone().unwrap();
        let mut rd = BufReader::new(client_dup);

        let req = line(json!({"op": "du", "fork": "f1"}), &token.token);
        let mut req_bytes = req.as_bytes().to_vec();
        req_bytes.push(b'\n');
        let _ = wr.write_all(&req_bytes);

        let mut reply = String::new();
        // The writer is now this test process, which is not the enrolled holder.
        // The old holder is gone and the connection creator is alive, so only a
        // per-request sender check can name the mismatch.
        assert!(
            rd.read_line(&mut reply).unwrap() > 0,
            "the gate must answer a request from a stale connection"
        );
        let v: Value = serde_json::from_str(reply.trim()).unwrap();
        assert_eq!(v["error"]["message"], TOKEN_AUDIENCE_MISMATCH, "{v}");

        // Revoked-old-connection case:
        w.a.revoke(&token.token_id, "revoke-stale").unwrap();
        let _ = wr.write_all(&req_bytes);
        let mut reply2 = String::new();
        let n = rd.read_line(&mut reply2).unwrap_or(0);
        // Connection was closed by revocation
        assert_eq!(n, 0);
        let _ = h.join();
    }

    #[test]
    fn bounded_framing_refuses_oversized_lines() {
        let w = world();
        let root = tmp();

        let (client, server) = UnixStream::pair().unwrap();
        let me = StreamPeer::of(&server).unwrap().now().unwrap().unwrap();
        w.a.enroll(Enrollment::controller("ctl-bound", &me, BOOT))
            .unwrap();
        let _t =
            w.a.issue_root("ctl-bound", "job-b", grant(), None, None)
                .unwrap();
        let h = serve_in_thread(&w.a, root.path(), server);

        let mut wr = client.try_clone().unwrap();
        let mut rd = BufReader::new(client);

        // Send line longer than MAX_LINE_BYTES (1MB): send 1.5MB of padding without newline
        let big = vec![b'a'; 1_500_000];
        let _ = wr.write_all(&big);
        let _ = wr.write_all(b"\n");

        let mut reply = String::new();
        rd.read_line(&mut reply).unwrap();
        let v: Value = serde_json::from_str(reply.trim()).unwrap();
        assert_eq!(v["error"]["message"], TOKEN_INVALID);

        // Connection should be closed after framing error
        let mut reply2 = String::new();
        assert_eq!(rd.read_line(&mut reply2).unwrap_or(0), 0);
        let _ = h.join();
    }

    #[test]
    fn a_line_of_the_full_bound_pipelined_behind_another_is_admitted() {
        let w = world();
        let root = tmp();
        let (client, server) = UnixStream::pair().unwrap();
        let me = StreamPeer::of(&server).unwrap().now().unwrap().unwrap();
        w.a.enroll(Enrollment::controller("ctl-pipe", &me, BOOT))
            .unwrap();
        let t =
            w.a.issue_root("ctl-pipe", "job-p", grant(), None, None)
                .unwrap();
        let h = serve_in_thread(&w.a, root.path(), server);

        // A short line, then one of exactly `MAX_LINE_BYTES`, padded with JSON
        // whitespace, sent in one write. Reads that end at the bound, or carry
        // the end of the long line and the start of what follows, must not be
        // taken for an oversized line.
        let short = line(json!({"op": "du", "fork": "f1"}), &t.token);
        let body = line(json!({"op": "du", "fork": "f1"}), &t.token);
        let pad = MAX_LINE_BYTES - body.len();
        let long = format!("{}{}{}", &body[..1], " ".repeat(pad), &body[1..]);
        assert_eq!(long.len(), MAX_LINE_BYTES);
        let mut wr = client.try_clone().unwrap();
        let writer = std::thread::spawn(move || {
            wr.write_all(format!("{short}\n{long}\n").as_bytes())
                .unwrap();
        });
        let mut rd = BufReader::new(client);
        for _ in 0..2 {
            let mut reply = String::new();
            assert!(rd.read_line(&mut reply).unwrap() > 0);
            let v: Value = serde_json::from_str(reply.trim()).unwrap();
            assert_eq!(v["error"]["message"], SCOPE_DENIED, "{v}");
        }
        writer.join().unwrap();
        drop(rd);
        let _ = h.join();
    }

    /// How many descriptors this process holds on the pipe `inode`.
    fn open_pipe_ends(inode: u64) -> usize {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
            .filter(|l| l.to_string_lossy() == format!("pipe:[{inode}]"))
            .count()
    }

    #[test]
    fn a_request_that_carries_descriptors_is_refused_and_the_gate_keeps_none() {
        use std::os::unix::fs::MetadataExt;
        let w = world();
        let root = tmp();
        let (client, server) = UnixStream::pair().unwrap();
        let me = StreamPeer::of(&server).unwrap().now().unwrap().unwrap();
        w.a.enroll(Enrollment::controller("ctl-fds", &me, BOOT))
            .unwrap();
        let t =
            w.a.issue_root("ctl-fds", "job-f", grant(), None, None)
                .unwrap();
        let h = serve_in_thread(&w.a, root.path(), server);

        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` has room for the two descriptors pipe2 writes.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: pipe2 just opened both descriptors, and nothing else owns them.
        let (rx, tx) = unsafe {
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        };
        let inode = rx.metadata().unwrap().ino();
        let req = format!("{}\n", line(json!({"op": "du", "fork": "f1"}), &t.token));
        send_fd_with(&client, req.as_bytes(), tx.as_raw_fd()).unwrap();
        drop(tx);

        let mut rd = BufReader::new(client);
        let mut reply = String::new();
        assert!(rd.read_line(&mut reply).unwrap() > 0);
        let v: Value = serde_json::from_str(reply.trim()).unwrap();
        assert_eq!(v["error"]["message"], TOKEN_INVALID, "{v}");
        let mut rest = String::new();
        assert_eq!(
            rd.read_line(&mut rest).unwrap(),
            0,
            "the gate closes the connection"
        );
        let _ = h.join();
        // Only this test's read end is left: the gate closed the write end it was sent.
        assert_eq!(open_pipe_ends(inode), 1);
    }

    #[test]
    fn a_request_from_a_sender_that_exited_before_the_gate_read_it_is_refused() {
        let w = world();
        let root = tmp();
        let mut worker = RealWorker::spawn();
        enroll_worker(&w, "gone-sender", worker.pid);
        let token =
            w.a.issue_root("gone-sender", "job-g", grant(), None, None)
                .unwrap();

        let (client, server) = UnixStream::pair().unwrap();
        // The kernel attaches sender credentials at write time only for a socket
        // that asks for them, so ask before the worker writes.
        enable_passcred(&server).unwrap();
        worker.set_fd(client.try_clone().unwrap());
        // The enrolled holder writes a complete request and is reaped before the
        // gate has read a byte. Its pid can no longer be pinned.
        worker.send(
            "SENDLN",
            &line(json!({"op": "du", "fork": "f1"}), &token.token),
        );
        worker.exit();

        let h = serve_in_thread(&w.a, root.path(), server);
        let mut rd = BufReader::new(client);
        let mut reply = String::new();
        assert!(rd.read_line(&mut reply).unwrap() > 0);
        let v: Value = serde_json::from_str(reply.trim()).unwrap();
        assert_eq!(v["error"]["message"], PEER_UNVERIFIABLE, "{v}");
        drop(rd);
        let _ = h.join();
    }

    #[test]
    fn a_line_whose_sender_changes_midway_is_refused_and_closes_the_connection() {
        let w = world();
        let root = tmp();
        let (client, server) = UnixStream::pair().unwrap();
        let me = StreamPeer::of(&server).unwrap().now().unwrap().unwrap();
        w.a.enroll(Enrollment::controller("half-a", &me, BOOT))
            .unwrap();
        let h = serve_in_thread(&w.a, root.path(), server);

        let mut worker = RealWorker::spawn();
        worker.set_fd(client.try_clone().unwrap());
        // The creator writes the first half of a line. Another live process then
        // finishes it on the same descriptor.
        let mut wr = client.try_clone().unwrap();
        wr.write_all(br#"{"op":"du","#).unwrap();
        wr.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        worker.send("SENDLN", r#""fork":"f1"}"#);

        let mut rd = BufReader::new(client);
        let mut reply = String::new();
        assert!(rd.read_line(&mut reply).unwrap() > 0);
        let v: Value = serde_json::from_str(reply.trim()).unwrap();
        assert_eq!(v["error"]["message"], TOKEN_INVALID, "{v}");
        let mut rest = String::new();
        assert_eq!(
            rd.read_line(&mut rest).unwrap(),
            0,
            "the gate closes the connection"
        );
        let _ = h.join();
    }

    #[test]
    fn expiry_and_descendant_revocation_hold_for_a_real_holder_on_the_sender_path() {
        let w = world();
        let root = tmp();
        // The creator process is a controller.
        let (client_a, server_a) = UnixStream::pair().unwrap();
        let me = StreamPeer::of(&server_a).unwrap().now().unwrap().unwrap();
        w.a.enroll(Enrollment::controller("ctl-del", &me, BOOT))
            .unwrap();
        let parent =
            w.a.issue_root("ctl-del", "job-del", grant(), None, None)
                .unwrap();
        let mut worker = RealWorker::spawn();
        enroll_worker(&w, "holder-b", worker.pid);
        let h_a = serve_in_thread(&w.a, root.path(), server_a);

        // The creator hands a child token to the real worker process.
        let (child, _) = child_of(&w, &parent, "holder-b", &grant(), None).unwrap();

        // The legitimate holder reaches the scope check through its own connection.
        let open_conn = |worker: &mut RealWorker| {
            let (c, s) = UnixStream::pair().unwrap();
            let h = serve_in_thread(&w.a, root.path(), s);
            worker.set_fd(c);
            h
        };
        let req = line(json!({"op": "du", "fork": "f1"}), &child);
        let h_b = open_conn(&mut worker);
        assert_eq!(worker.ask(&req)["error"]["message"], SCOPE_DENIED);

        // Revoking the parent revokes the descendant, on the old connection or a new one.
        w.a.revoke(&parent.token_id, "descendant test").unwrap();
        let h_b2 = open_conn(&mut worker);
        assert_eq!(worker.ask(&req)["error"]["message"], GRANT_REVOKED);

        // Expiry holds for a holder on a fresh token.
        let short =
            w.a.issue_root("holder-b", "job-exp", grant(), Some(60_000), None)
                .unwrap();
        let h_b3 = open_conn(&mut worker);
        let req2 = line(json!({"op": "du", "fork": "f1"}), &short.token);
        assert_eq!(worker.ask(&req2)["error"]["message"], SCOPE_DENIED);
        w.clk.0.fetch_add(60_000, Ordering::SeqCst);
        assert_eq!(worker.ask(&req2)["error"]["message"], GRANT_EXPIRED);

        worker.exit();
        // The creator's connection carried no request, so no revocation closes
        // it. Hang up, or its server thread never ends.
        drop(client_a);
        for h in [h_a, h_b, h_b2, h_b3] {
            let _ = h.join();
        }
    }
}

#[test]
fn a_setup_job_volume_hand_over_needs_the_target_service_in_the_grant() {
    let w = world();
    let mut g = grant();
    g.ops = set(&["create"]);
    let t = w.a.issue_root("worker-1", "job-1", g, None, None).unwrap();
    let (mut c, _) = conn(&w, &w.w1.1);
    let create = |target: &str| {
        line(
            json!({"scope": scope_of("w1"), "body": {"op": "create", "spec": {"volumes": [
                {"name": "vol-1", "path": "/d", "before_service": target}]}}}),
            &t.token,
        )
    };
    admitted(c.admit(&create("w1")));
    assert_eq!(reason(c.admit(&create("w2"))), SCOPE_DENIED);
}
