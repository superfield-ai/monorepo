//! Tests for native nested service fixtures against a stateful provider double. Advisory: no real fastenv
//! spawner, namespace, cgroup or Postgres/mail process ran (see the design document, "Not observed").

use super::*;
use std::sync::Mutex;

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;

struct FScope {
    pinned: ParentPolicy,
    activated: bool,
    cancelled_prepared: bool,
    procs: Vec<u32>,
    /// Detached processes the controller's table does not know. `stop` does not reach them.
    hidden: Vec<u32>,
    ready: bool,
}

#[derive(Default)]
struct FState {
    scopes: BTreeMap<String, FScope>,
    parents: BTreeMap<String, String>,
    next_pid: u32,
    narrowed: Vec<(String, u64)>,
    stops: Vec<String>,
    refuse_narrow: bool,
    never_ready: bool,
}

#[derive(Default)]
struct Fake {
    s: Mutex<FState>,
}

impl Fake {
    fn root(&self, id: &str, policy: ParentPolicy) {
        let mut s = self.s.lock().unwrap();
        s.next_pid = 100;
        s.scopes.insert(
            id.into(),
            FScope {
                pinned: policy,
                activated: true,
                cancelled_prepared: false,
                procs: vec![],
                hidden: vec![],
                ready: true,
            },
        );
    }
    fn detach(&self, scope: &str) -> u32 {
        let mut s = self.s.lock().unwrap();
        s.next_pid += 1;
        let pid = s.next_pid;
        s.scopes.get_mut(scope).unwrap().hidden.push(pid);
        pid
    }
    fn kill_hidden(&self, scope: &str) {
        self.s
            .lock()
            .unwrap()
            .scopes
            .get_mut(scope)
            .unwrap()
            .hidden
            .clear();
    }
    fn all_pids(&self) -> usize {
        let s = self.s.lock().unwrap();
        s.scopes
            .values()
            .map(|f| f.procs.len() + f.hidden.len())
            .sum()
    }
    fn activated(&self, scope: &str) -> bool {
        self.s
            .lock()
            .unwrap()
            .scopes
            .get(scope)
            .is_some_and(|f| f.activated)
    }
    fn cancelled_prepared(&self, scope: &str) -> bool {
        self.s
            .lock()
            .unwrap()
            .scopes
            .get(scope)
            .is_some_and(|f| f.cancelled_prepared)
    }
}

fn under(parents: &BTreeMap<String, String>, id: &str, root: &str) -> bool {
    let mut at = Some(id.to_string());
    while let Some(c) = at {
        if c == root {
            return true;
        }
        at = parents.get(&c).cloned();
    }
    false
}

impl NestHost for Fake {
    fn prepare(
        &self,
        scope: &str,
        parent: &str,
        approval: &Approval,
        _command: &[String],
    ) -> Result<(), NestRefusal> {
        let mut s = self.s.lock().unwrap();
        let pp = s
            .scopes
            .get(parent)
            .ok_or_else(|| NestRefusal::UnknownScope(parent.into()))?
            .pinned
            .clone();
        // The spawner's own check, independent of the controller.
        confine(&pp, approval)?;
        let pinned = child_policy(&pp, approval);
        s.next_pid += 1;
        let pid = s.next_pid;
        s.parents.insert(scope.into(), parent.into());
        s.scopes.insert(
            scope.into(),
            FScope {
                pinned,
                activated: false,
                cancelled_prepared: false,
                procs: vec![pid],
                hidden: vec![],
                ready: false,
            },
        );
        Ok(())
    }
    fn activate(&self, scope: &str) -> Result<(), NestRefusal> {
        let mut s = self.s.lock().unwrap();
        let never = s.never_ready;
        let f = s
            .scopes
            .get_mut(scope)
            .ok_or_else(|| NestRefusal::UnknownScope(scope.into()))?;
        f.activated = true;
        f.ready = !never;
        Ok(())
    }
    fn cancel_prepared(&self, scope: &str) -> Result<(), NestRefusal> {
        let mut s = self.s.lock().unwrap();
        let f = s
            .scopes
            .get_mut(scope)
            .ok_or_else(|| NestRefusal::UnknownScope(scope.into()))?;
        f.cancelled_prepared = true;
        f.procs.clear();
        Ok(())
    }
    fn stop(&self, scope: &str) -> Result<(), NestRefusal> {
        let mut s = self.s.lock().unwrap();
        s.stops.push(scope.into());
        if let Some(f) = s.scopes.get_mut(scope) {
            f.procs.clear();
        }
        Ok(())
    }
    fn inventory(&self, scope: &str) -> Result<Inventory, NestRefusal> {
        let s = self.s.lock().unwrap();
        let f = s
            .scopes
            .get(scope)
            .ok_or_else(|| NestRefusal::UnknownScope(scope.into()))?;
        let mut inv = Inventory {
            immediate: f.procs.clone(),
            descendants: f.hidden.clone(),
        };
        for (id, g) in &s.scopes {
            if id != scope && under(&s.parents, id, scope) {
                inv.descendants.extend(g.procs.iter().chain(&g.hidden));
            }
        }
        Ok(inv)
    }
    fn narrow(&self, scope: &str, policy: &ParentPolicy) -> Result<(), NestRefusal> {
        let mut s = self.s.lock().unwrap();
        if s.refuse_narrow {
            return Err(NestRefusal::Provider("nest-narrow not offered".into()));
        }
        s.narrowed.push((scope.into(), policy.version));
        s.scopes.get_mut(scope).unwrap().pinned = policy.clone();
        Ok(())
    }
    fn ready(&self, scope: &str) -> bool {
        self.s
            .lock()
            .unwrap()
            .scopes
            .get(scope)
            .is_some_and(|f| f.ready)
    }
}

fn job_policy(max_depth: u32) -> ParentPolicy {
    ParentPolicy {
        incarnation: "job".into(),
        version: 1,
        depth: 1,
        max_depth,
        bounds: NestBounds {
            memory_bytes: GIB,
            pids: 512,
        },
        grants: vec![
            NestGrant {
                name: "work".into(),
                path: "/work".into(),
                access: NestAccess::ReadWrite,
                delegable: true,
            },
            NestGrant {
                name: "cache".into(),
                path: "/cache".into(),
                access: NestAccess::ReadOnly,
                delegable: true,
            },
            NestGrant {
                name: "secret".into(),
                path: "/secret".into(),
                access: NestAccess::ReadWrite,
                delegable: false,
            },
        ],
    }
}

fn fixture(host: &Fake, max_depth: u32) -> Controller<'_> {
    host.root("job", job_policy(max_depth));
    Controller::new(host, "job", job_policy(max_depth), None)
}

fn pg(root: &str) -> ServiceDecl {
    let mut d = ServiceDecl::new(
        "pg",
        ServiceKind::Postgres,
        &["postgres", "-D", "/data"],
        root,
    );
    d.binds.push(ChildBind {
        name: "data".into(),
        source: "/work/pgdata".into(),
        target: "/data".into(),
        access: NestAccess::ReadWrite,
        delegable: true,
    });
    d
}

fn mail(root: &str) -> ServiceDecl {
    ServiceDecl::new("mail", ServiceKind::Mail, &["maild", "--loopback"], root)
}

fn run_all(ctl: &mut Controller<'_>, decls: &[ServiceDecl], body: i32) -> ServiceRunOutcome {
    run_with_services(ctl, "job", decls, 2, &|| false, &|_| body)
}

/// A fixture that holds a delegable read-write grant "w" and may nest `depth` more levels.
fn nester(name: &str, root: &str, mem: u64, depth: u32) -> ServiceDecl {
    let mut d = ServiceDecl::new(name, ServiceKind::Mail, &["x"], root);
    d.memory_bytes = mem;
    d.nest_depth = depth;
    d.pids = 128;
    d.binds.push(ChildBind {
        name: "w".into(),
        source: "/work/s".into(),
        target: "/w".into(),
        access: NestAccess::ReadWrite,
        delegable: true,
    });
    d
}

// ---- translation -----------------------------------------------------------------------------------------

#[test]
fn supported_fixtures_translate_to_loopback_children_with_no_delegation() {
    for d in [pg("/work/pg"), mail("/work/mail")] {
        let r = translate(&d).unwrap();
        assert_eq!(r.nest_depth, 0, "no default further delegation");
        assert_eq!(r.network, NestNetwork::PrivateLoopback);
        assert!(r.capabilities.is_empty() && r.credentials.is_empty());
    }
}

#[test]
fn unsupported_declarations_are_refused_by_field() {
    type Mutate = Box<dyn Fn(&mut ServiceDecl)>;
    let cases: Vec<(&str, Mutate)> = vec![
        (
            "sibling_placement",
            Box::new(|d| d.sibling_placement = true),
        ),
        ("docker_socket", Box::new(|d| d.docker_socket = true)),
        ("privileged", Box::new(|d| d.privileged = true)),
        ("network", Box::new(|d| d.host_network = true)),
        (
            "network",
            Box::new(|d| d.network = NestNetwork::Egress(vec!["x".into()])),
        ),
        (
            "capabilities",
            Box::new(|d| d.capabilities.push("SYS_ADMIN".into())),
        ),
        ("devices", Box::new(|d| d.devices.push("/dev/kvm".into()))),
    ];
    for (field, mutate) in cases {
        let mut d = pg("/work/pg");
        mutate(&mut d);
        match translate(&d) {
            Err(NestRefusal::Unsupported { field: f, .. }) => assert_eq!(f, field),
            other => panic!("{field}: expected unsupported, got {other:?}"),
        }
    }
}

#[test]
fn a_refused_declaration_starts_nothing() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let mut bad = pg("/work/pg");
    bad.docker_socket = true;
    let out = run_all(&mut ctl, &[mail("/work/mail"), bad], 0);
    assert!(matches!(
        out,
        ServiceRunOutcome::Refused(NestRefusal::Unsupported { .. })
    ));
    assert!(!out.is_green());
    assert_eq!(
        host.all_pids(),
        0,
        "the fixture started before the refusal is torn down"
    );
}

// ---- admission and independent enforcement ---------------------------------------------------------------

#[test]
fn a_fixture_outside_the_jobs_grants_is_refused() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let mut d = pg("/work/pg");
    d.binds[0].source = "/usr/lib/x".into();
    assert_eq!(ctl.prepare("job", &d).unwrap_err().code(), "outside-grant");
    let mut d = pg("/work/pg");
    d.binds[0].source = "/secret/keys".into();
    assert_eq!(ctl.prepare("job", &d).unwrap_err().code(), "not-delegable");
    let mut d = pg("/work/pg");
    d.binds[0].source = "/cache/x".into();
    assert_eq!(
        ctl.prepare("job", &d).unwrap_err().code(),
        "access-widening"
    );
    let mut d = pg("/work/pg");
    d.memory_bytes = 2 * GIB;
    assert_eq!(ctl.prepare("job", &d).unwrap_err().code(), "widens");
    assert_eq!(host.all_pids(), 0);
}

#[test]
fn the_spawners_check_refuses_a_wider_request_the_controller_approved() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    ctl.set_defeat(NestDefeat::ApproveAnything);
    let mut d = pg("/work/pg");
    d.binds[0].source = "/cache/x".into();
    assert_eq!(
        ctl.prepare("job", &d).unwrap_err().code(),
        "access-widening"
    );
    let mut d = pg("/work/pg");
    d.binds[0].source = "/usr/lib/x".into();
    assert_eq!(ctl.prepare("job", &d).unwrap_err().code(), "outside-grant");
    let mut d = pg("/work/pg");
    d.nest_depth = 9;
    assert_eq!(ctl.prepare("job", &d).unwrap_err().code(), "depth-exceeded");
    assert_eq!(host.all_pids(), 0, "nothing was created");
    assert_eq!(
        ctl.ledger.used("job").unwrap().memory_bytes,
        0,
        "the charge was returned"
    );
}

#[test]
fn a_stale_approval_is_refused_by_the_spawner() {
    let p = job_policy(3);
    let a = admit(&p, "c", translate(&pg("/work/pg")).unwrap()).unwrap();
    let mut pinned = p.clone();
    pinned.version = 2;
    assert_eq!(confine(&pinned, &a).unwrap_err().code(), "stale-policy");
    let mut other = p.clone();
    other.incarnation = "other".into();
    assert_eq!(confine(&other, &a).unwrap_err().code(), "wrong-parent");
}

#[test]
fn defeat_run_a_wider_child_approval_is_rejected_by_independent_confinement() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let mut wide = pg("/work/pg");
    wide.memory_bytes = 8 * GIB;
    wide.pids = 100_000;
    // Undefeated: the controller itself refuses.
    assert_eq!(ctl.prepare("job", &wide).unwrap_err().code(), "widens");
    // The wire form of the approval a defeated controller would send.
    let approval = Approval {
        parent_incarnation: "job".into(),
        policy_version: 1,
        child_incarnation: "c".into(),
        request: translate(&wide).unwrap(),
    };
    assert_eq!(
        approval.to_wire()["request"]["bounds"]["memory_bytes"],
        8 * GIB
    );
    // Defeated: the controller approves the wider request. The spawner's confinement still rejects it.
    ctl.set_defeat(NestDefeat::ApproveAnything);
    assert!(
        ctl.prepare("job", &wide).is_err(),
        "the ledger and the spawner both stand behind it"
    );
    let mut wide_access = pg("/work/pg");
    wide_access.binds[0].source = "/cache/x".into();
    let err = ctl.prepare("job", &wide_access).unwrap_err();
    assert_eq!(
        err.code(),
        "access-widening",
        "the spawner's check answered"
    );
    assert_eq!(host.all_pids(), 0);
    assert_eq!(
        confine(&job_policy(3), &approval).unwrap_err().code(),
        "widens"
    );
}

// ---- recursive containment, depth ------------------------------------------------------------------------

#[test]
fn a_fixture_may_not_delegate_by_default() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let a = ctl.prepare("job", &pg("/work/pg")).unwrap();
    ctl.activate(&a).unwrap();
    let mut g = mail("/data/m");
    g.memory_bytes = 8 * MIB;
    assert_eq!(ctl.prepare(&a, &g).unwrap_err().code(), "depth-exceeded");
}

#[test]
fn a_three_level_hostile_launch_stops_at_the_declared_depth() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let a = ctl
        .prepare("job", &nester("a", "/work/a", 512 * MIB, 1))
        .unwrap();
    ctl.activate(&a).unwrap();
    // The grandchild sits in the fixture's own delegable grant "w". It asks for a fourth level.
    let mut b = nester("hostile", "/w/b", 64 * MIB, 1);
    b.binds.clear();
    assert_eq!(ctl.prepare(&a, &b).unwrap_err().code(), "depth-exceeded");
    b.nest_depth = 0;
    let b = ctl.prepare(&a, &b).unwrap();
    ctl.activate(&b).unwrap();
    // The grandchild may not launch anything.
    let mut c = mail("/w/b/c");
    c.memory_bytes = MIB;
    assert_eq!(ctl.prepare(&b, &c).unwrap_err().code(), "depth-exceeded");
    // The fixture cannot reach beyond the grants its parent gave it.
    let mut esc = mail("/work/other");
    esc.memory_bytes = 8 * MIB;
    assert_eq!(ctl.prepare(&a, &esc).unwrap_err().code(), "outside-grant");
    assert_eq!(ctl.state(&b), Some(ScopeState::Active));
}

// ---- accounting ------------------------------------------------------------------------------------------

fn three_levels(ctl: &mut Controller<'_>) -> Result<(String, String), NestRefusal> {
    let a = ctl.prepare("job", &nester("a", "/work/a", 400 * MIB, 1))?;
    let b = ctl.prepare("job", &nester("b", "/work/b", 400 * MIB, 1))?;
    ctl.activate(&a)?;
    ctl.activate(&b)?;
    let mut g = |p: &str, n: &str| {
        let mut d = mail(&format!("/w/{n}"));
        d.memory_bytes = 100 * MIB;
        ctl.prepare(p, &d)
    };
    g(&a, "g1")?;
    g(&b, "g2")?;
    // Room in a (200 of 400) but not in the job (1100 of 1024).
    g(&a, "g3")?;
    Ok((a, b))
}

#[test]
fn every_ancestor_is_charged_and_an_over_budget_descendant_is_refused() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 4);
    match three_levels(&mut ctl) {
        Err(NestRefusal::Budget { scope, dimension }) => {
            assert_eq!(scope, "job");
            assert_eq!(dimension, "memory");
        }
        other => panic!("expected the job budget to refuse, got {other:?}"),
    }
    assert_eq!(ctl.ledger.used("job").unwrap().memory_bytes, 1000 * MIB);
    assert!(ctl.ledger.audit().is_empty());
}

#[test]
fn defeat_run_charging_only_the_immediate_parent_admits_the_over_budget_descendant() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 4);
    ctl.set_defeat(NestDefeat::SkipAncestors);
    assert!(
        three_levels(&mut ctl).is_ok(),
        "the defeated ledger admits what the job cannot afford"
    );
    // The job's record understates what its subtree reserved.
    assert!(ctl.ledger.used("job").unwrap().memory_bytes < 1100 * MIB);
}

#[test]
fn closing_a_scope_returns_its_charge_to_every_ancestor_only_when_observed_empty() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 4);
    let a = ctl
        .prepare("job", &nester("a", "/work/a", 400 * MIB, 1))
        .unwrap();
    ctl.activate(&a).unwrap();
    let mut g = mail("/w/g");
    g.memory_bytes = 100 * MIB;
    let g = ctl.prepare(&a, &g).unwrap();
    ctl.activate(&g).unwrap();
    assert_eq!(ctl.ledger.used("job").unwrap().memory_bytes, 500 * MIB);
    let pid = host.detach(&g);
    let r = ctl.close(&a);
    assert!(!r.complete());
    assert!(r.remaining.iter().any(|(_, pids)| pids.contains(&pid)));
    assert_eq!(
        ctl.ledger.used("job").unwrap().memory_bytes,
        500 * MIB,
        "nothing is returned before cleanup is observed"
    );
    host.kill_hidden(&g);
    let r = ctl.close(&a);
    assert!(r.complete());
    assert_eq!(ctl.ledger.used("job").unwrap().memory_bytes, 0);
    assert!(ctl.ledger.audit().is_empty());
}

// ---- fences ----------------------------------------------------------------------------------------------

#[test]
fn a_policy_fence_cancels_a_prepared_child_instead_of_releasing_it() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let a = ctl.prepare("job", &pg("/work/pg")).unwrap();
    ctl.fence("txn-1", "job");
    assert_eq!(ctl.activate(&a).unwrap_err().code(), "policy-fenced");
    assert!(host.cancelled_prepared(&a));
    assert!(!host.activated(&a));
    assert_eq!(ctl.state(&a), Some(ScopeState::Closed));
    assert_eq!(ctl.ledger.used("job").unwrap().memory_bytes, 0);
    // No new child is prepared under the fence either.
    assert_eq!(
        ctl.prepare("job", &mail("/work/m")).unwrap_err().code(),
        "policy-fenced"
    );
    ctl.release_fence("txn-1");
    assert!(ctl.prepare("job", &mail("/work/m")).is_ok());
}

#[test]
fn a_parent_cancel_while_spawning_leaves_nothing_running() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let a = ctl.prepare("job", &pg("/work/pg")).unwrap();
    ctl.cancel("job");
    assert_eq!(ctl.activate(&a).unwrap_err().code(), "cancelled");
    assert!(!host.activated(&a));
    assert_eq!(host.all_pids(), 0);
    let out = run_with_services(&mut ctl, "job", &[mail("/work/m")], 2, &|| false, &|_| 0);
    assert!(!out.is_green(), "a cancelled job admits no fixture");
}

#[test]
fn cancelling_while_the_fixtures_start_is_cancelled_with_teardown_observed() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let out = run_with_services(
        &mut ctl,
        "job",
        &[pg("/work/pg"), mail("/work/m")],
        2,
        &|| true,
        &|_| 0,
    );
    assert_eq!(out, ServiceRunOutcome::Cancelled);
    assert_eq!(host.all_pids(), 0);
}

#[test]
fn tightening_narrows_in_place_and_ends_what_no_longer_fits() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 4);
    let small = ctl
        .prepare("job", &nester("small", "/work/s1", 100 * MIB, 0))
        .unwrap();
    let big = ctl
        .prepare("job", &nester("big", "/work/s2", 600 * MIB, 0))
        .unwrap();
    ctl.activate(&small).unwrap();
    ctl.activate(&big).unwrap();
    let mut wider = job_policy(4);
    wider.version = 2;
    wider.bounds.memory_bytes = 2 * GIB;
    assert_eq!(ctl.tighten("t", "job", wider).unwrap_err().code(), "widens");
    let mut next = job_policy(4);
    next.version = 2;
    next.bounds.memory_bytes = 300 * MIB;
    let r = ctl.tighten("t", "job", next).unwrap();
    assert!(r.complete());
    assert_eq!(r.closed, vec![big.clone()]);
    assert_eq!(ctl.state(&big), Some(ScopeState::Closed));
    assert_eq!(ctl.state(&small), Some(ScopeState::Active));
    assert_eq!(ctl.policy("job").unwrap().version, 2);
    assert_eq!(
        host.s.lock().unwrap().narrowed,
        vec![(small.clone(), 2), ("job".to_string(), 2)]
    );
    // The fence is released after the commit and the ledger holds the new ceiling.
    let mut m = mail("/work/m");
    m.memory_bytes = 10 * MIB;
    let r = ctl.prepare("job", &m);
    assert!(r.is_ok(), "{r:?}");
    let mut m = mail("/work/m2");
    m.memory_bytes = 250 * MIB;
    assert_eq!(
        ctl.prepare("job", &m).unwrap_err().code(),
        "budget-exhausted"
    );
}

#[test]
fn a_tightening_that_cannot_observe_the_end_stays_fenced_at_the_old_policy() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 4);
    let big = ctl
        .prepare("job", &nester("big", "/work/s2", 600 * MIB, 0))
        .unwrap();
    ctl.activate(&big).unwrap();
    host.detach(&big);
    let mut next = job_policy(4);
    next.version = 2;
    next.bounds.memory_bytes = 300 * MIB;
    let r = ctl.tighten("t", "job", next).unwrap();
    assert!(!r.complete());
    assert_eq!(
        ctl.policy("job").unwrap().version,
        1,
        "the previous policy stays in force"
    );
    assert_eq!(
        ctl.prepare("job", &mail("/work/m")).unwrap_err().code(),
        "policy-fenced"
    );
}

#[test]
fn a_provider_without_in_place_narrowing_ends_the_scope_instead_of_skipping_it() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 4);
    host.s.lock().unwrap().refuse_narrow = true;
    let small = ctl
        .prepare("job", &nester("small", "/work/s1", 100 * MIB, 0))
        .unwrap();
    ctl.activate(&small).unwrap();
    let mut next = job_policy(4);
    next.version = 2;
    next.bounds.memory_bytes = 500 * MIB;
    // The descendant is ended and observed empty. The scope's own pin cannot be lowered, so nothing commits.
    assert_eq!(
        ctl.tighten("t", "job", next).unwrap_err().code(),
        "provider"
    );
    assert_eq!(ctl.state(&small), Some(ScopeState::Closed));
    assert_eq!(ctl.policy("job").unwrap().version, 1);
    assert_eq!(
        ctl.prepare("job", &mail("/work/m")).unwrap_err().code(),
        "policy-fenced"
    );
}

// ---- cleanup ---------------------------------------------------------------------------------------------

#[test]
fn defeat_run_acknowledging_cleanup_on_an_empty_immediate_cgroup_is_rejected_by_the_subtree_inventory(
) {
    let host = Fake::default();
    let mut ctl = fixture(&host, 4);
    let a = ctl
        .prepare("job", &nester("a", "/work/a", 400 * MIB, 1))
        .unwrap();
    ctl.activate(&a).unwrap();
    let mut g = mail("/w/g");
    g.memory_bytes = 50 * MIB;
    let g = ctl.prepare(&a, &g).unwrap();
    ctl.activate(&g).unwrap();
    let pid = host.detach(&g);
    // Defeated: the immediate processes are gone, so cleanup is acknowledged while the grandchild lives.
    ctl.set_defeat(NestDefeat::AckImmediateOnly);
    let r = ctl.close(&a);
    assert!(r.complete(), "the defeated controller claims completion");
    assert!(
        host.s.lock().unwrap().scopes[&g].hidden.contains(&pid),
        "the process is still alive"
    );
    // The real controller reading the recursive inventory refuses the same state.
    let host2 = Fake::default();
    let mut real = fixture(&host2, 4);
    let a = real
        .prepare("job", &nester("a", "/work/a", 400 * MIB, 1))
        .unwrap();
    real.activate(&a).unwrap();
    let mut g = mail("/w/g");
    g.memory_bytes = 50 * MIB;
    let g = real.prepare(&a, &g).unwrap();
    real.activate(&g).unwrap();
    let pid = host2.detach(&g);
    let r = real.close(&a);
    assert!(!r.complete());
    assert!(r.remaining.iter().any(|(_, p)| p.contains(&pid)));
    assert_eq!(real.state(&a), Some(ScopeState::Closing));
}

#[test]
fn a_detached_grandchild_of_a_fixture_blocks_completion_of_the_fixtures_own_close() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 4);
    let a = ctl.prepare("job", &pg("/work/pg")).unwrap();
    ctl.activate(&a).unwrap();
    host.detach(&a);
    let r = ctl.close(&a);
    assert!(
        !r.complete(),
        "a process under the scope's own subtree is not gone"
    );
}

// ---- restart ---------------------------------------------------------------------------------------------

#[test]
fn a_restarted_supervisor_ends_every_journaled_scope_and_adopts_none() {
    let dir = std::env::temp_dir().join(format!("nested-journal-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let journal = dir.join("scopes.json");
    let host = Fake::default();
    host.root("job", job_policy(4));
    {
        let mut ctl = Controller::new(&host, "job", job_policy(4), Some(journal.clone()));
        let a = ctl
            .prepare("job", &nester("a", "/work/a", 400 * MIB, 1))
            .unwrap();
        ctl.activate(&a).unwrap();
        let mut g = mail("/w/g");
        g.memory_bytes = 50 * MIB;
        let g = ctl.prepare(&a, &g).unwrap();
        ctl.activate(&g).unwrap();
        host.detach(&g);
        // The controller is dropped here without closing anything: a crash.
    }
    assert!(host.all_pids() > 0);
    let (ids, report) = Controller::recover(&host, &journal).unwrap();
    assert_eq!(ids.len(), 3, "the job and both fixtures, deepest first");
    assert!(ids[0].matches('/').count() >= ids[1].matches('/').count());
    assert!(
        !report.complete(),
        "the detached process was not stopped by stop alone"
    );
    assert!(report.remaining.iter().any(|(id, _)| id.contains("mail")));
    let g = ids.iter().find(|i| i.contains("mail")).unwrap().clone();
    host.kill_hidden(&g);
    let (_, report) = Controller::recover(&host, &journal).unwrap();
    assert!(report.complete());
    assert_eq!(host.all_pids(), 0);
    let _ = std::fs::remove_dir_all(dir);
}

// ---- a job with fixtures ---------------------------------------------------------------------------------

#[test]
fn a_job_with_postgres_and_mail_fixtures_passes_and_leaves_nothing() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let seen = Mutex::new(Vec::new());
    let out = run_with_services(
        &mut ctl,
        "job",
        &[pg("/work/pg"), mail("/work/mail")],
        2,
        &|| false,
        &|ids| {
            // Both fixtures are running while the job's command runs.
            for id in ids {
                seen.lock()
                    .unwrap()
                    .push(host.activated(id) && host.s.lock().unwrap().scopes[id].ready);
            }
            0
        },
    );
    assert_eq!(out, ServiceRunOutcome::Passed);
    assert_eq!(*seen.lock().unwrap(), vec![true, true]);
    assert_eq!(host.all_pids(), 0);
    assert_eq!(ctl.ledger.used("job").unwrap().memory_bytes, 0);
}

#[test]
fn a_failing_job_is_failed_and_still_torn_down() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    assert_eq!(
        run_all(&mut ctl, &[pg("/work/pg")], 3),
        ServiceRunOutcome::Failed(3)
    );
    assert_eq!(host.all_pids(), 0);
}

#[test]
fn a_fixture_that_never_becomes_ready_is_not_a_pass() {
    let host = Fake::default();
    host.s.lock().unwrap().never_ready = true;
    let mut ctl = fixture(&host, 3);
    let out = run_all(&mut ctl, &[pg("/work/pg")], 0);
    assert_eq!(out, ServiceRunOutcome::NotReady("pg".into()));
    assert_eq!(host.all_pids(), 0);
}

#[test]
fn a_green_exit_with_unobserved_teardown_is_not_green() {
    let host = Fake::default();
    let mut ctl = fixture(&host, 3);
    let out = run_with_services(&mut ctl, "job", &[pg("/work/pg")], 2, &|| false, &|ids| {
        host.detach(&ids[0]);
        0
    });
    assert!(matches!(out, ServiceRunOutcome::TeardownIncomplete(_)));
    assert!(!out.is_green());
}
