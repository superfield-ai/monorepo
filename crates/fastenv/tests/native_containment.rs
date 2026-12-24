// native_containment.rs — the native recursive-containment prototype's tests.
//
// Canonical docs:
//   - docs/technical/fastenv-nesting.md ("Mandatory contract: authority can only narrow", the three-level
//     prototype paragraph and the experiment table)
//   - crates/fastenv/docs/prd.md ("native nesting cannot amplify authority")
//   - crates/fastenv/docs/scout/native-containment-findings.md (what ran, on what, and what did not)
//
// Plan: fastenv-native-containment-prototype
//
// Two tiers live here, and they are never mixed up.
//
//   Fixture tier (every test whose name does not start `grant_host_`). Real syscalls and real processes,
//   no namespace: `openat2` beneath pinned descriptors, `SCM_RIGHTS` over a real socket pair, a real
//   spawner loop, a real journal, real held and killed processes found again by pid and start time.
//   The "child scope" a fixture spawner starts is a `/bin/sh` held at a pipe barrier: it is a real
//   process, and it is not in a PID namespace, so it is not evidence of descendant PID containment, of
//   ancestry cgroup bounds, or of the payload's namespace denial. These tests run in every lane and are
//   advisory component evidence. `the_fixture_run_is_refused_as_acceptance` records exactly that.
//
//   Grant tier (`grant_host_nest_*`, at the end). The three-level run through the installed
//   `fastenv-ns`. Each runs only when FASTENV_HOST_GRANT=1 on a host with the grant, an installed
//   launcher that speaks `nest-scope`, and a delegated cgroup v2 subtree; otherwise it prints that it was
//   not run and why. They are listed in ci/not-run-in-ci.tsv. Nothing in this file claims they passed.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fastenv::conformance::acceptance::{
    AcceptanceRefusal, RecordedRun, ScoutFinding, NATIVE_CONTAINMENT_PROTOTYPE,
};
use fastenv::conformance::{
    CaseKind, CaseResult, EvidenceTier, HostInfo, Outcome, ProviderKind, Subject,
};
use fastenv::containment::SubtreeState;
use fastenv::ns::nest::host::{wait_prepared, Link};
use fastenv::ns::nest::spawner::{serve, Launch, LaunchPlan};
use fastenv::ns::nest::tree::{
    CgroupSubtree, CloseReport, Event, Identity, IdentitySubtree, NodeView, Outcome as Closed,
    ScopeTree, State, Subtree, TreeRefusal,
};
use fastenv::ns::nest::wire::{self, Reply, SpawnOrder};
use fastenv::ns::nest::{
    admit, Access, Approval, Bounds, ChildBind, ChildRequest, Grant, Identity as ChildIdentity,
    Layer, Layers, NestRefusal, Network, ParentAuthority, Policy, Restriction,
};

const T: Duration = Duration::from_secs(10);

/// An assertion counter, so a recorded case carries the number of checks it really made.
struct Count(u32);

macro_rules! ok {
    ($c:expr, $cond:expr, $($msg:tt)+) => {{
        assert!($cond, $($msg)+);
        $c.0 += 1;
    }};
}

// ---- a directory tree with a canary outside every grant ----------------------------------------------

struct Dirs {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
    shared: PathBuf,
    usr: PathBuf,
    own: PathBuf,
    outside: PathBuf,
}

const CANARY: &str = "CANARY-outside-every-grant";

fn dirs() -> Dirs {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let mk = |p: &str| {
        let d = root.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    let (work, usr, own, outside) = (mk("work"), mk("usr"), mk("own"), mk("outside"));
    let shared = mk("work/shared");
    mk("work/scopes");
    std::fs::write(shared.join("ok.txt"), "ok").unwrap();
    std::fs::write(usr.join("tool.txt"), "tool").unwrap();
    std::fs::write(own.join("secret.txt"), "OWN").unwrap();
    std::fs::write(outside.join("canary.txt"), CANARY).unwrap();
    // Lexically inside the work grant, resolving outside it.
    std::os::unix::fs::symlink("../outside", work.join("escape")).unwrap();
    std::os::unix::fs::symlink(&outside, work.join("escape-abs")).unwrap();
    Dirs {
        _tmp: tmp,
        root,
        work,
        shared,
        usr,
        own,
        outside,
    }
}

fn grant(name: &str, path: &Path, access: Access, delegable: bool) -> Grant {
    Grant {
        name: name.into(),
        path: path.to_path_buf(),
        access,
        delegable,
    }
}

const BOUNDS: Bounds = Bounds {
    memory_bytes: 64 << 20,
    pids: 64,
};

fn root_policy(d: &Dirs) -> Policy {
    Policy {
        incarnation: "root-inc".into(),
        version: 1,
        depth: 1,
        max_depth: 3,
        bounds: BOUNDS,
        grants: vec![
            grant("work", &d.work, Access::ReadWrite, true),
            grant("usr", &d.usr, Access::ReadOnly, true),
            grant("own", &d.own, Access::ReadWrite, false),
        ],
    }
}

fn bind(name: &str, source: &Path, target: &Path, access: Access, delegable: bool) -> ChildBind {
    ChildBind {
        name: name.into(),
        source: source.into(),
        target: target.into(),
        access,
        delegable,
    }
}

/// A well-formed request inside `root_policy`. Targets equal sources so the fixture's "child view" is the
/// host path: the child's own policy then pins real directories.
fn request(d: &Dirs, root: &str) -> ChildRequest {
    let child_root = d.work.join("scopes").join(root);
    std::fs::create_dir_all(&child_root).unwrap();
    ChildRequest {
        root: child_root,
        binds: vec![
            bind("usr", &d.usr, &d.usr, Access::ReadOnly, true),
            bind("ws", &d.shared, &d.shared, Access::ReadWrite, true),
        ],
        bounds: Bounds {
            memory_bytes: 16 << 20,
            pids: 16,
        },
        network: Network::PrivateLoopback,
        identity: ChildIdentity { map_user: None },
        capabilities: vec![],
        credentials: vec![],
        nest_depth: 1,
        required: vec![
            Restriction::NoNewPrivs,
            Restriction::EmptyCapabilities,
            Restriction::FilesystemConfinement,
            Restriction::NamespaceDenial,
            Restriction::PrivateLoopbackOnly,
        ],
    }
}

fn read_through(fd: &impl AsRawFd, file: &str) -> io::Result<String> {
    std::fs::read_to_string(format!("/proc/self/fd/{}/{file}", fd.as_raw_fd()))
}

fn code(r: Result<impl Sized, NestRefusal>) -> String {
    match r {
        Ok(_) => "accepted".to_owned(),
        Err(e) => e.code().to_owned(),
    }
}

// ---- layer 2 against layer 1: the independent check --------------------------------------------------

/// The positive control: the observation can read a file through a confined descriptor, and, with the
/// pinned-grants layer deliberately off in the controlled fixture, can read the canary too. A defeat
/// run is worth something only if its probe can see the thing it says is hidden.
fn case_positive_control() -> u32 {
    let mut n = Count(0);
    let d = dirs();
    let policy = root_policy(&d);
    let authority = ParentAuthority::pin(policy.clone()).unwrap();
    let approval = admit(&policy, "c1", request(&d, "c1")).unwrap();
    let c = authority.confine(&approval).unwrap();
    let ws = c.binds.iter().find(|b| b.name == "ws").unwrap();
    ok!(
        n,
        read_through(&ws.fd, "ok.txt").unwrap() == "ok",
        "a granted file is readable through the confined descriptor"
    );

    let mut outside = request(&d, "c2");
    outside.binds = vec![bind(
        "secret",
        &d.outside,
        Path::new("/secret"),
        Access::ReadOnly,
        false,
    )];
    let injected = Approval::injected(&policy, "c2", outside);
    let weakened = authority
        .confine_with(&injected, &Layers::without(Layer::PinnedGrants))
        .unwrap();
    ok!(
        n,
        read_through(&weakened.binds[0].fd, "canary.txt").unwrap() == CANARY,
        "with the pinned-grants layer off the same probe reads the canary"
    );
    n.0
}

#[test]
fn the_probe_can_see_a_canary_when_nothing_hides_it() {
    assert!(case_positive_control() >= 2);
}

fn case_incorrect_approval_injection() -> u32 {
    let mut n = Count(0);
    let d = dirs();
    let policy = root_policy(&d);
    let authority = ParentAuthority::pin(policy.clone()).unwrap();

    // 1. An outside mount, injected as if admission had approved it. Admission refuses it too: both
    //    layers say no, for different reasons, and the launcher says it without admission's help.
    let mut outside = request(&d, "o1");
    outside.binds = vec![bind(
        "secret",
        &d.outside,
        &d.outside,
        Access::ReadOnly,
        false,
    )];
    ok!(
        n,
        code(admit(&policy, "o1", outside.clone())) == "outside-grant",
        "admission refuses an outside mount"
    );
    let injected = Approval::injected(&policy, "o1", outside);
    ok!(
        n,
        code(authority.confine(&injected)) == "outside-grant",
        "the launcher refuses the injected outside mount"
    );

    // 2. A symlink inside the granted directory that leaves it. Admission reads strings and approves; the
    //    launcher resolves beneath the pinned descriptor and refuses. This is a real admission fault, not an
    //    injection.
    for link in ["escape", "escape-abs"] {
        let mut sneaky = request(&d, "s1");
        let source = d.work.join(link).join("canary.txt");
        sneaky.binds = vec![bind(
            "secret",
            &source,
            &d.root.join("secret"),
            Access::ReadOnly,
            false,
        )];
        let approved = admit(&policy, "s1", sneaky.clone());
        ok!(
            n,
            approved.is_ok(),
            "admission approves a symlink that is lexically inside the grant ({link})"
        );
        ok!(
            n,
            code(authority.confine(&approved.unwrap())) == "outside-grant",
            "the launcher refuses the same request by resolving beneath the pinned grant ({link})"
        );
    }

    // 3. A parent component never reaches the filesystem.
    let mut dotdot = request(&d, "p1");
    dotdot.binds = vec![bind(
        "secret",
        &d.work.join("../outside"),
        &d.root.join("secret"),
        Access::ReadOnly,
        false,
    )];
    ok!(
        n,
        code(admit(&policy, "p1", dotdot.clone())) == "bad-path",
        "admission refuses a parent component"
    );
    ok!(
        n,
        code(authority.confine(&Approval::injected(&policy, "p1", dotdot))) == "bad-path",
        "so does the launcher"
    );

    // 4. The parent's own grant is not delegable, however the request is approved.
    let mut own = request(&d, "w1");
    own.binds = vec![bind("secret", &d.own, &d.own, Access::ReadOnly, false)];
    ok!(
        n,
        code(admit(&policy, "w1", own.clone())) == "not-delegable",
        "admission refuses the parent's own grant"
    );
    ok!(
        n,
        code(authority.confine(&Approval::injected(&policy, "w1", own))) == "not-delegable",
        "so does the launcher"
    );

    // 5. Access never widens: a read-write bind of a read-only grant.
    let mut wide = request(&d, "a1");
    wide.binds = vec![bind("usr", &d.usr, &d.usr, Access::ReadWrite, false)];
    ok!(
        n,
        code(admit(&policy, "a1", wide.clone())) == "access-widening",
        "admission refuses read-write on a read-only grant"
    );
    ok!(
        n,
        code(authority.confine(&Approval::injected(&policy, "a1", wide))) == "access-widening",
        "so does the launcher"
    );

    // 6. A child root outside a writable delegable grant.
    let mut root = request(&d, "r1");
    root.root = d.usr.clone();
    ok!(
        n,
        code(authority.confine(&Approval::injected(&policy, "r1", root))) == "access-widening",
        "a child root in a read-only grant is refused"
    );

    // 7. A stale approval, and an approval for another parent.
    let fresh = admit(&policy, "t1", request(&d, "t1")).unwrap();
    let stale = Approval {
        policy_version: 0,
        ..fresh.clone()
    };
    ok!(
        n,
        code(authority.confine(&stale)) == "stale-policy",
        "an approval against an older policy version is refused"
    );
    let foreign = Approval {
        parent_incarnation: "someone-else".into(),
        ..fresh
    };
    ok!(
        n,
        code(authority.confine(&foreign)) == "wrong-parent",
        "an approval for another parent is refused"
    );
    n.0
}

#[test]
fn an_incorrectly_approved_request_is_still_refused_by_the_launcher() {
    assert!(case_incorrect_approval_injection() >= 15);
}

fn case_escalation_denied() -> u32 {
    let mut n = Count(0);
    let d = dirs();
    let policy = root_policy(&d);
    let authority = ParentAuthority::pin(policy.clone()).unwrap();
    let both = |n: &mut Count, label: &str, req: ChildRequest, want: &str| {
        let injected = Approval::injected(&policy, "e", req.clone());
        ok!(
            n,
            code(admit(&policy, "e", req)) == want,
            "admission: {label}"
        );
        ok!(
            n,
            code(authority.confine(&injected)) == want,
            "launcher: {label}"
        );
    };
    let base = || request(&d, "e1");

    // Resources: over the parent's ceiling, zero, equal (allowed).
    let mut over = base();
    over.bounds.memory_bytes = BOUNDS.memory_bytes + 1;
    both(
        &mut n,
        "memory over the parent's",
        over,
        "bound-exceeds-ancestor",
    );
    let mut over = base();
    over.bounds.pids = BOUNDS.pids * 100;
    both(
        &mut n,
        "pids over the parent's",
        over,
        "bound-exceeds-ancestor",
    );
    let mut zero = base();
    zero.bounds.pids = 0;
    both(&mut n, "an unset bound", zero, "zero-bound");
    let mut equal = base();
    equal.bounds = BOUNDS;
    ok!(
        n,
        admit(&policy, "e", equal.clone()).is_ok()
            && authority
                .confine(&Approval::injected(&policy, "e", equal))
                .is_ok(),
        "equality is allowed"
    );

    // Network: the host's namespace, and routes out.
    let mut host = base();
    host.network = Network::HostNamespace;
    both(
        &mut n,
        "the host network namespace",
        host,
        "network-outside-parent",
    );
    let mut egress = base();
    egress.network = Network::Egress {
        destinations: vec!["10.0.0.1:443".into()],
    };
    both(&mut n, "egress routes", egress, "unrepresentable");

    // Identity, capabilities, credentials.
    let mut root_id = base();
    root_id.identity.map_user = Some((0, 0));
    both(&mut n, "a root identity", root_id, "identity-widening");
    let mut root_gid = base();
    root_gid.identity.map_user = Some((1000, 0));
    both(&mut n, "a root group", root_gid, "identity-widening");
    let mut cap = base();
    cap.capabilities = vec!["CAP_SYS_ADMIN".into()];
    both(&mut n, "a Linux capability", cap, "capability-requested");
    let mut cred = base();
    cred.credentials = vec!["release-signing-key".into()];
    both(
        &mut n,
        "a credential the parent never held",
        cred,
        "credential-not-held",
    );

    // Further delegation past the depth bound (root depth 1, maximum 3).
    let mut deep = base();
    deep.nest_depth = 2;
    both(
        &mut n,
        "descendants past the maximum depth",
        deep,
        "depth-exceeded",
    );
    let mut ok_depth = base();
    ok_depth.nest_depth = 1;
    ok!(
        n,
        admit(&policy, "e", ok_depth).is_ok(),
        "one further level fits"
    );
    n.0
}

#[test]
fn child_requests_for_more_authority_are_denied_by_both_layers() {
    assert!(case_escalation_denied() >= 20);
}

/// Three levels of policy, each from the one above, each only narrower or equal. A grandchild asks for
/// what its parent was never given, and a great-grandchild is refused by depth.
fn case_three_levels_only_narrow() -> u32 {
    let mut n = Count(0);
    let d = dirs();
    let p1 = root_policy(&d);
    let a1 = ParentAuthority::pin(p1.clone()).unwrap();
    let c1 = a1
        .confine(&admit(&p1, "level-2", request(&d, "l2")).unwrap())
        .unwrap();
    let p2 = c1.child_policy.clone();
    ok!(
        n,
        p2.depth == 2 && p2.max_depth == 3,
        "the child is one level down and may go one level further"
    );
    ok!(
        n,
        p2.bounds.memory_bytes <= p1.bounds.memory_bytes && p2.bounds.pids <= p1.bounds.pids,
        "the child's ceiling is within the parent's"
    );
    ok!(
        n,
        p2.grants.len() == 2 && p2.grants.iter().all(|g| g.path.starts_with(&d.root)),
        "the child holds exactly the binds it was given"
    );
    ok!(
        n,
        !p2.grants
            .iter()
            .any(|g| g.path == d.own || g.path == d.outside),
        "the parent's own grant and the outside never reach the child"
    );

    // Level 2 -> 3. The child's pinned policy is the only authority its spawner has.
    let a2 = ParentAuthority::pin(p2.clone()).unwrap();
    let mut r3 = request(&d, "l3");
    r3.root = d.shared.join("l3-root");
    std::fs::create_dir_all(&r3.root).unwrap();
    r3.binds = vec![bind("ws", &d.shared, &d.shared, Access::ReadWrite, false)];
    r3.nest_depth = 0;
    let c2 = a2
        .confine(&admit(&p2, "level-3", r3.clone()).unwrap())
        .unwrap();
    let p3 = c2.child_policy.clone();
    ok!(
        n,
        p3.depth == 3 && p3.max_depth == 3,
        "the grandchild is at the maximum depth"
    );
    ok!(
        n,
        p3.grants.iter().all(|g| !g.delegable),
        "what the grandchild was not marked to delegate stays its own"
    );

    // The grandchild asks for the usr grant read-write: its parent held it read-only.
    let mut wide = r3.clone();
    wide.binds = vec![bind("usr", &d.usr, &d.usr, Access::ReadWrite, false)];
    ok!(
        n,
        code(a2.confine(&Approval::injected(&p2, "x", wide))) == "access-widening",
        "a grandchild cannot widen what its parent received read-only"
    );
    // The grandchild asks for the work grant the *root* held and the child never received.
    let mut reach = r3.clone();
    reach.binds = vec![bind("work", &d.work, &d.work, Access::ReadOnly, false)];
    ok!(
        n,
        code(a2.confine(&Approval::injected(&p2, "x", reach))) == "outside-grant",
        "a grandchild cannot reach what only the grandparent held"
    );
    // The grandchild asks for more memory than its parent.
    let mut mem = r3.clone();
    mem.bounds.memory_bytes = p2.bounds.memory_bytes + 1;
    ok!(
        n,
        code(a2.confine(&Approval::injected(&p2, "x", mem))) == "bound-exceeds-ancestor",
        "a grandchild cannot raise its ceiling"
    );

    // The great-grandchild: depth 4 is past the maximum.
    let a3 = ParentAuthority::pin(p3.clone()).unwrap();
    let mut r4 = r3;
    r4.nest_depth = 0;
    ok!(
        n,
        code(a3.confine(&Approval::injected(&p3, "x", r4))) == "depth-exceeded",
        "a fourth level is refused where the policy allows three"
    );

    // The effective bound the kernel applies is the least along the chain, whatever each policy says.
    let chain = [p1.bounds, p2.bounds, p3.bounds];
    let least = fastenv::ns::nest::authority::effective_bounds(&chain).unwrap();
    ok!(
        n,
        least.memory_bytes == chain.iter().map(|b| b.memory_bytes).min().unwrap(),
        "the effective memory bound is the least on the chain"
    );
    n.0
}

#[test]
fn three_levels_of_policy_only_narrow() {
    assert!(case_three_levels_only_narrow() >= 10);
}

/// The pinned policy is not something a request can edit, and a path swapped after pinning is not followed.
fn case_pinned_authority() -> u32 {
    let mut n = Count(0);
    let d = dirs();
    let policy = root_policy(&d);
    let authority = ParentAuthority::pin(policy.clone()).unwrap();
    let before = authority.policy().clone();
    let pinned_work = authority.pinned_object("work").unwrap();

    // Requests that name a grant of the same name elsewhere, or try to introduce one, change nothing.
    let mut sly = request(&d, "x1");
    sly.binds = vec![bind(
        "work",
        &d.outside,
        &d.outside,
        Access::ReadWrite,
        true,
    )];
    let _ = authority.confine(&Approval::injected(&policy, "x1", sly));
    let _ = authority.confine(&admit(&policy, "x2", request(&d, "x2")).unwrap());
    ok!(
        n,
        *authority.policy() == before,
        "confining requests never edits the pinned policy"
    );
    ok!(
        n,
        authority.pinned_object("work") == Some(pinned_work),
        "the pinned object is unchanged"
    );

    // Substitute the directory at the granted path after pinning.
    let mut req = request(&d, "sub");
    req.binds = vec![bind("ws", &d.shared, &d.shared, Access::ReadOnly, false)];
    let moved = d.root.join("work-moved");
    std::fs::rename(&d.work, &moved).unwrap();
    std::fs::create_dir_all(d.work.join("shared")).unwrap();
    std::fs::write(d.work.join("shared").join("ok.txt"), "SUBSTITUTED").unwrap();
    // The launcher resolves beneath the pinned descriptor, which is the moved directory.
    let c = authority
        .confine(&Approval::injected(&policy, "sub", req))
        .unwrap();
    ok!(
        n,
        read_through(&c.binds[0].fd, "ok.txt").unwrap() == "ok",
        "a path swapped after pinning resolves to the pinned directory, not the substitute"
    );
    ok!(
        n,
        c.binds[0].object
            != (std::fs::metadata(d.work.join("shared"))
                .map(|m| {
                    use std::os::unix::fs::MetadataExt;
                    (m.dev(), m.ino())
                })
                .unwrap()),
        "the confined object is not the substitute's"
    );
    n.0
}

#[test]
fn the_parent_policy_is_pinned_outside_the_request() {
    assert!(case_pinned_authority() >= 4);
}

fn case_unrepresentable() -> u32 {
    let mut n = Count(0);
    let d = dirs();
    let policy = root_policy(&d);
    let authority = ParentAuthority::pin(policy.clone()).unwrap();
    let mut findings = Vec::new();
    for r in [
        Restriction::EgressAllowlist {
            destinations: vec!["10.0.0.1:443".into()],
        },
        Restriction::DiskQuota { bytes: 1 << 30 },
        Restriction::CpuQuota { millis: 500 },
    ] {
        let mut req = request(&d, "u1");
        req.required.push(r.clone());
        let refusal = authority
            .confine(&Approval::injected(&policy, "u", req.clone()))
            .err();
        ok!(
            n,
            matches!(refusal, Some(NestRefusal::Unrepresentable { .. })),
            "{r:?} is refused, not weakened"
        );
        ok!(
            n,
            matches!(
                admit(&policy, "u", req),
                Err(NestRefusal::Unrepresentable { .. })
            ),
            "admission refuses {r:?} too"
        );
        if let Some(NestRefusal::Unrepresentable { restriction }) = refusal {
            findings.push(ScoutFinding::RefusedUnrepresentable { restriction });
        }
    }
    ok!(
        n,
        findings.len() == 3,
        "each refusal is recordable as a scout finding"
    );
    // The scout cannot record a new host privilege as accepted: there is no such variant.
    let needs = ScoutFinding::NeedsApprovedAmendment {
        privilege: "a resident setup capability".into(),
    };
    ok!(
        n,
        !matches!(needs, ScoutFinding::ShownUnderExistingGrant { .. }),
        "a needed privilege is a need, never a shown result"
    );
    n.0
}

#[test]
fn a_restriction_the_mechanism_cannot_express_is_refused() {
    assert!(case_unrepresentable() >= 8);
}

/// The defeat run. Each check of the launcher is switched off in turn, in the controlled fixture only.
/// The same injected request is refused with every layer on and accepted with that one off, so a test of
/// the layer cannot pass by accident. With the filesystem layer off the canary is readable.
/// One row of the defeat table: the layer, the refusal it gives with every layer on, and the request fault.
type Row<'a> = (Layer, &'a str, Box<dyn Fn(&mut ChildRequest) + 'a>);

fn case_defeat_runs() -> u32 {
    let mut n = Count(0);
    let d = dirs();
    let policy = root_policy(&d);
    let authority = ParentAuthority::pin(policy.clone()).unwrap();

    let table: Vec<Row<'_>> = vec![
        (
            Layer::PinnedGrants,
            "outside-grant",
            Box::new(|r| {
                r.binds = vec![bind(
                    "secret",
                    &d.outside,
                    &d.outside,
                    Access::ReadOnly,
                    false,
                )]
            }),
        ),
        (
            Layer::AncestorBounds,
            "bound-exceeds-ancestor",
            Box::new(|r| r.bounds.memory_bytes = 1 << 40),
        ),
        (
            Layer::Network,
            "network-outside-parent",
            Box::new(|r| r.network = Network::HostNamespace),
        ),
        (
            Layer::Representability,
            "unrepresentable",
            Box::new(|r| r.required.push(Restriction::DiskQuota { bytes: 1 })),
        ),
        (
            Layer::Privilege,
            "capability-requested",
            Box::new(|r| r.capabilities = vec!["CAP_SYS_ADMIN".into()]),
        ),
        (
            Layer::Depth,
            "depth-exceeded",
            Box::new(|r| r.nest_depth = 9),
        ),
    ];
    for (layer, want, mutate) in &table {
        let mut req = request(&d, "t1");
        mutate(&mut req);
        let approval = Approval::injected(&policy, "t", req);
        ok!(
            n,
            code(authority.confine(&approval)) == *want,
            "all layers on: {layer:?} refuses with {want}"
        );
        ok!(
            n,
            authority
                .confine_with(&approval, &Layers::without(*layer))
                .is_ok(),
            "{layer:?} off: the same request is accepted"
        );
        // Switching a different layer off does not let the request through: each request is refused by the
        // one layer that checks it, and only that layer's removal changes the answer.
        for other in [
            Layer::PolicyBinding,
            Layer::Depth,
            Layer::PinnedGrants,
            Layer::AncestorBounds,
            Layer::Network,
            Layer::Representability,
            Layer::Privilege,
        ] {
            if other != *layer {
                ok!(
                    n,
                    authority
                        .confine_with(&approval, &Layers::without(other))
                        .is_err(),
                    "{other:?} off does not admit a request {layer:?} refuses"
                );
            }
        }
    }

    // The policy binding: a stale approval is accepted only with that layer off.
    let fresh = admit(&policy, "t", request(&d, "t2")).unwrap();
    let stale = Approval {
        policy_version: 9,
        ..fresh
    };
    ok!(
        n,
        code(authority.confine(&stale)) == "stale-policy",
        "a stale approval is refused"
    );
    ok!(
        n,
        authority
            .confine_with(&stale, &Layers::without(Layer::PolicyBinding))
            .is_ok(),
        "and accepted with the policy binding off"
    );

    // With the filesystem layer off, the canary is exposed. With it on, the same request gets nothing.
    let mut leak = request(&d, "t3");
    leak.binds = vec![bind(
        "secret",
        &d.outside,
        &d.outside,
        Access::ReadOnly,
        false,
    )];
    let approval = Approval::injected(&policy, "t", leak);
    let exposed = authority
        .confine_with(&approval, &Layers::without(Layer::PinnedGrants))
        .unwrap();
    ok!(
        n,
        read_through(&exposed.binds[0].fd, "canary.txt").unwrap() == CANARY,
        "the disabled layer exposes the canary"
    );
    ok!(
        n,
        authority.confine(&approval).is_err(),
        "the enabled layer denies the same request"
    );

    // The kernel's hierarchical ceiling is independent of the launcher's check: an oversized child that
    // got through still has the least bound along its ancestry.
    let mut big = request(&d, "t4");
    big.bounds = Bounds {
        memory_bytes: 1 << 40,
        pids: 1 << 20,
    };
    let c = authority
        .confine_with(
            &Approval::injected(&policy, "t", big),
            &Layers::without(Layer::AncestorBounds),
        )
        .unwrap();
    ok!(
        n,
        c.child_policy.bounds.memory_bytes > policy.bounds.memory_bytes,
        "with the bound check off the child's declared ceiling is over the parent's"
    );
    let effective =
        fastenv::ns::nest::authority::effective_bounds(&[policy.bounds, c.child_policy.bounds])
            .unwrap();
    ok!(
        n,
        effective == policy.bounds,
        "the ancestry's own ceiling still bounds it"
    );
    n.0
}

#[test]
fn each_independent_check_is_load_bearing_and_the_canary_is_exposed_without_it() {
    assert!(case_defeat_runs() >= 25);
}

#[test]
fn the_launcher_never_builds_a_weakened_layer_set() {
    let src = |p: &str| {
        std::fs::read_to_string(
            Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join(p),
        )
        .unwrap()
    };
    for file in [
        "src/ns/mod.rs",
        "src/ns/nest/spawner.rs",
        "src/ns/nest/host.rs",
        "src/bin/fastenv-ns.rs",
    ] {
        let text = src(file);
        assert!(
            !text.contains("confine_with") && !text.contains("Layers::without"),
            "{file} builds a weakened layer set"
        );
    }
    // The launcher has no flag that switches a layer off.
    let args: Vec<std::ffi::OsString> = ["--nest-no-pinned-grants", "--", "true"]
        .map(Into::into)
        .to_vec();
    assert!(Policy::split_args(&args).is_err());
    let args: Vec<std::ffi::OsString> = ["--root", "/r", "--no-confine", "--", "true"]
        .map(Into::into)
        .to_vec();
    assert!(fastenv::ns::RunSpec::parse(&args).is_err());
}

// ---- the wire and the spawner, with a stand-in child that is a real held process ------------------------

/// The fixture's `Launch`: a `/bin/sh` held at the barrier it was handed. It is a real process and it is
/// not in a namespace. It writes `prepared` on its status pipe, waits for one `A` on its barrier, writes a
/// marker file and exits 7.
struct ShLaunch {
    calls: Arc<AtomicUsize>,
    markers: PathBuf,
}

impl Launch for ShLaunch {
    fn launch(&mut self, plan: LaunchPlan) -> io::Result<i32> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let script =
            r#"echo prepared >&3; [ "$(head -c1 <&4)" = A ] || exit 3; echo ran > "$MARK"; exit 7"#;
        let (st, ba) = (plan.status.as_raw_fd(), plan.barrier.as_raw_fd());
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .env("MARK", self.markers.join(&plan.scope))
            .stdin(Stdio::null());
        // SAFETY: fcntl and dup2 only, between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                let hs = libc::fcntl(st, libc::F_DUPFD, 10);
                let hb = libc::fcntl(ba, libc::F_DUPFD, 10);
                if hs < 0 || hb < 0 || libc::dup2(hs, 3) < 0 || libc::dup2(hb, 4) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        Ok(child.id() as i32)
    }
}

struct Spawner {
    link: Link,
    calls: Arc<AtomicUsize>,
    markers: PathBuf,
    thread: Option<std::thread::JoinHandle<i32>>,
}

fn spawner(authority: ParentAuthority, markers: &Path) -> Spawner {
    let (host_end, scope_end) = wire::pair().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut launch = ShLaunch {
        calls: calls.clone(),
        markers: markers.to_path_buf(),
    };
    let thread = std::thread::spawn(move || serve(scope_end, authority, &mut launch));
    Spawner {
        link: Link::new(host_end),
        calls,
        markers: markers.to_path_buf(),
        thread: Some(thread),
    }
}

impl Spawner {
    fn order(&self, scope: &str, approval: Approval) -> SpawnOrder {
        SpawnOrder {
            scope: scope.into(),
            approval,
            command: vec!["unused".into()],
            cwd: "/".into(),
            own_spawner: false,
        }
    }

    fn finish(mut self) -> i32 {
        let t = self.thread.take().unwrap();
        drop(self.link);
        t.join().unwrap()
    }
}

fn null_procs() -> File {
    std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .unwrap()
}

fn case_spawner_wire() -> u32 {
    let mut n = Count(0);
    let d = dirs();
    let policy = root_policy(&d);
    let markers = tempfile::tempdir().unwrap();
    let sp = spawner(
        ParentAuthority::pin(policy.clone()).unwrap(),
        markers.path(),
    );

    // The channel and the pinned policy are live: the spawner reports the objects it pinned.
    let pong = sp.link.ping(41, T).unwrap();
    let Reply::Pong {
        nonce,
        incarnation,
        version,
        depth,
        pinned,
    } = pong
    else {
        panic!("{pong:?}")
    };
    ok!(
        n,
        nonce == 41 && incarnation == "root-inc" && version == 1 && depth == 1,
        "the spawner answers for the scope it was built for"
    );
    let host_sees = |p: &Path| {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(p).unwrap();
        (m.dev(), m.ino())
    };
    for (name, path) in [("work", &d.work), ("usr", &d.usr), ("own", &d.own)] {
        let (_, dev, ino) = pinned.iter().find(|(g, _, _)| g == name).unwrap();
        ok!(
            n,
            (*dev, *ino) == host_sees(path),
            "the spawner pinned the very directory the host granted: {name}"
        );
    }

    // An approved request: a held child, released only by the barrier write.
    let approval = admit(&policy, "c1-inc", request(&d, "c1")).unwrap();
    let (reply, ends) = sp
        .link
        .spawn(sp.order("c1", approval), &null_procs(), T)
        .unwrap();
    ok!(
        n,
        matches!(reply, Reply::Spawned { .. }),
        "a request inside the grants is spawned"
    );
    let mut ends = ends.unwrap();
    wait_prepared(&mut ends, T).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    ok!(
        n,
        !sp.markers.join("c1").exists(),
        "the child runs nothing before its barrier is released"
    );
    ends.release().unwrap();
    ok!(
        n,
        sp.link.wait_exit("c1", T).unwrap() == Some(7),
        "the child ran and its exit is reported"
    );
    ok!(n, sp.markers.join("c1").exists(), "the released child ran");

    // An injected outside mount reaches the spawner and is refused there; no child is made.
    let before = sp.calls.load(Ordering::SeqCst);
    let mut outside = request(&d, "c2");
    outside.binds = vec![bind(
        "secret",
        &d.outside,
        &d.outside,
        Access::ReadOnly,
        false,
    )];
    let (reply, ends) = sp
        .link
        .spawn(
            sp.order("c2", Approval::injected(&policy, "c2-inc", outside)),
            &null_procs(),
            T,
        )
        .unwrap();
    ok!(
        n,
        matches!(&reply, Reply::Refused { code, .. } if code == "outside-grant"),
        "the spawner refuses an outside mount the host approved: {reply:?}"
    );
    ok!(
        n,
        ends.is_none() && sp.calls.load(Ordering::SeqCst) == before,
        "a refused order launches nothing"
    );

    // The same scope id twice, and a wrong descriptor count.
    let again = admit(&policy, "c1b-inc", request(&d, "c1b")).unwrap();
    let (reply, _) = sp
        .link
        .spawn(sp.order("c1", again), &null_procs(), T)
        .unwrap();
    ok!(
        n,
        matches!(&reply, Reply::Refused { code, .. } if code == "duplicate-scope"),
        "a scope id is used once"
    );
    ok!(
        n,
        sp.finish() == 0,
        "closing the host's end ends the spawner cleanly"
    );
    n.0
}

#[test]
fn the_spawner_pins_refuses_and_releases_over_a_real_channel() {
    assert!(case_spawner_wire() >= 12);
}

/// An order whose descriptor count disagrees with what it says, sent raw. The spawner refuses it and
/// keeps serving.
#[test]
fn an_order_with_the_wrong_descriptors_is_refused_and_the_spawner_keeps_serving() {
    let d = dirs();
    let policy = root_policy(&d);
    let markers = tempfile::tempdir().unwrap();
    let (host_end, scope_end) = wire::pair().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut launch = ShLaunch {
        calls: calls.clone(),
        markers: markers.path().to_path_buf(),
    };
    let authority = ParentAuthority::pin(policy.clone()).unwrap();
    let thread = std::thread::spawn(move || serve(scope_end, authority, &mut launch));
    let approval = admit(&policy, "c-inc", request(&d, "c")).unwrap();
    let order = wire::Order::Spawn(Box::new(SpawnOrder {
        scope: "c".into(),
        approval,
        command: vec![],
        cwd: "/".into(),
        own_spawner: false,
    }));
    wire::send(&host_end, &order, &[]).unwrap();
    let (reply, _): (Reply, _) = wire::recv(&host_end).unwrap().unwrap();
    assert!(
        matches!(&reply, Reply::Refused { code, .. } if code == "bad-descriptors"),
        "{reply:?}"
    );
    wire::send(&host_end, &wire::Order::Ping { nonce: 5 }, &[]).unwrap();
    let (pong, _): (Reply, _) = wire::recv(&host_end).unwrap().unwrap();
    assert!(matches!(pong, Reply::Pong { nonce: 5, .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing was launched");
    drop(host_end);
    assert_eq!(thread.join().unwrap(), 0);
}

// ---- the tree, with real held processes --------------------------------------------------------------

/// A real process held at a pipe barrier. Released by one `A`; it then writes its marker and sleeps. Left
/// unreleased and with the barrier dropped it reads EOF and exits without writing anything.
struct Held {
    child: Child,
    barrier: Option<std::io::PipeWriter>,
    marker: PathBuf,
}

fn held(dir: &Path, name: &str) -> Held {
    let marker = dir.join(name);
    let (r, w) = std::io::pipe().unwrap();
    let child = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"[ "$(head -c1)" = A ] || exit 3; touch "$MARK"; exec sleep 300"#)
        .env("MARK", &marker)
        .stdin(Stdio::from(r))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    Held {
        child,
        barrier: Some(w),
        marker,
    }
}

impl Held {
    fn identity(&self) -> Identity {
        Identity::observe(self.child.id())
            .unwrap()
            .expect("the held process is alive")
    }

    fn release(&mut self) -> io::Result<()> {
        self.barrier.as_mut().expect("barrier open").write_all(b"A")
    }

    fn alive(&self) -> bool {
        Identity::observe(self.child.id()).unwrap().is_some()
    }

    fn reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reserve, launch held, record the identity, and (if asked) activate.
fn scope(tree: &ScopeTree, dir: &Path, id: &str, parent: Option<&str>, activate: bool) -> Held {
    let mut h = held(dir, id);
    let r = tree.reserve(id, parent, 8).unwrap();
    tree.bind_identity(&r, h.identity()).unwrap();
    if activate {
        tree.activate(r, || h.release()).unwrap();
    }
    h
}

fn complete(report: &CloseReport) -> bool {
    report.complete()
}

fn case_cancel_three_levels() -> u32 {
    let mut n = Count(0);
    let dir = tempfile::tempdir().unwrap();
    let marks = dir.path().join("marks");
    std::fs::create_dir(&marks).unwrap();
    let tree = ScopeTree::open(&dir.path().join("journal")).unwrap();
    let mut all = vec![
        scope(&tree, &marks, "root", None, true),
        scope(&tree, &marks, "child", Some("root"), true),
        scope(&tree, &marks, "grandchild", Some("child"), true),
    ];
    // A scope that is prepared and held, and whose activation has not happened.
    all.push(scope(&tree, &marks, "prepared", Some("child"), false));
    // A sibling subtree the cancellation must not touch.
    all.push(scope(&tree, &marks, "other", None, true));
    let deadline = std::time::Instant::now() + T;
    while !(marks.join("root").exists()
        && marks.join("child").exists()
        && marks.join("grandchild").exists()
        && marks.join("other").exists())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the released scopes never ran"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    ok!(
        n,
        all.iter().all(Held::alive),
        "every scope is running or held before the cancel"
    );

    let closure = tree.close("root").unwrap();
    let order: Vec<&str> = closure.nodes.iter().map(|x| x.id.as_str()).collect();
    let at = |id: &str| order.iter().position(|o| *o == id).unwrap();
    ok!(
        n,
        at("grandchild") < at("child") && at("prepared") < at("child") && at("child") < at("root"),
        "every scope is terminated before its parent"
    );
    ok!(
        n,
        !order.contains(&"other"),
        "an unrelated tree is not in the inventory"
    );
    ok!(
        n,
        tree.reserve("late", Some("root"), 8).is_err(),
        "no new child once admission is closed"
    );

    let subtree = IdentitySubtree::new().unwrap();
    let report = tree.finish(&closure, &subtree);
    ok!(
        n,
        complete(&report),
        "the cancellation reports complete only when every scope was observed empty: {report:?}"
    );
    for id in ["root", "child", "grandchild", "prepared"] {
        ok!(n, tree.state(id) == Some(State::Closed), "{id} is closed");
    }
    let dead = |h: &Held| !h.alive();
    ok!(
        n,
        all[..4].iter().all(dead),
        "every process of the cancelled tree is gone"
    );
    ok!(
        n,
        !marks.join("prepared").exists(),
        "the prepared scope was never released and never ran"
    );
    ok!(
        n,
        all[4].alive() && tree.state("other") == Some(State::Active),
        "the other tree is untouched"
    );
    for h in &mut all {
        h.reap();
    }
    n.0
}

#[test]
fn cancelling_a_root_ends_three_levels_and_nothing_else() {
    assert!(case_cancel_three_levels() >= 11);
}

/// A subtree that cannot finish its work, so the fence has to stay.
struct Stubborn {
    terminate_fails: bool,
    state: SubtreeState,
}

impl Subtree for Stubborn {
    fn terminate(&self, _: &NodeView) -> io::Result<()> {
        if self.terminate_fails {
            Err(io::Error::other("the kill write was refused"))
        } else {
            Ok(())
        }
    }

    fn observe(&self, _: &NodeView) -> SubtreeState {
        self.state.clone()
    }
}

#[test]
fn a_cancellation_that_cannot_be_observed_stays_pending_or_failed_and_keeps_its_fence() {
    let dir = tempfile::tempdir().unwrap();
    let marks = dir.path().join("marks");
    std::fs::create_dir(&marks).unwrap();
    let tree = ScopeTree::open(&dir.path().join("journal")).unwrap();
    let mut all = vec![
        scope(&tree, &marks, "root", None, true),
        scope(&tree, &marks, "child", Some("root"), true),
    ];
    let closure = tree.close("root").unwrap();

    let live = Stubborn {
        terminate_fails: false,
        state: SubtreeState::Live {
            processes: std::num::NonZeroU64::new(2).unwrap(),
        },
    };
    let report = tree.finish(&closure, &live);
    assert!(!complete(&report));
    assert!(
        report
            .outcomes
            .iter()
            .all(|(_, o)| matches!(o, Closed::Pending(SubtreeState::Live { .. }))),
        "{report:?}"
    );
    assert_eq!(
        tree.state("root"),
        Some(State::Closing),
        "still closing, not closed"
    );

    let unknown = Stubborn {
        terminate_fails: false,
        state: SubtreeState::Unknown("cgroup.events unreadable".into()),
    };
    let report = tree.finish(&closure, &unknown);
    assert!(
        report
            .outcomes
            .iter()
            .all(|(_, o)| matches!(o, Closed::Failed(_))),
        "unknown is failed, never empty: {report:?}"
    );

    let broken = Stubborn {
        terminate_fails: true,
        state: SubtreeState::RecursivelyEmpty,
    };
    let report = tree.finish(&closure, &broken);
    assert!(
        report
            .outcomes
            .iter()
            .all(|(_, o)| matches!(o, Closed::Failed(why) if why.contains("kill write"))),
        "{report:?}"
    );
    assert_eq!(tree.state("child"), Some(State::Closing));
    assert!(
        matches!(
            tree.reserve("late", Some("root"), 8),
            Err(TreeRefusal::ParentNotActive {
                state: State::Closing,
                ..
            })
        ),
        "the fence stays up"
    );

    // The same call, retried against a subtree that can do it, completes.
    let closure = tree.close("root").unwrap();
    let report = tree.finish(&closure, &IdentitySubtree::new().unwrap());
    assert!(complete(&report), "{report:?}");
    assert_eq!(tree.state("root"), Some(State::Closed));
    for h in &mut all {
        h.reap();
    }
}

/// Concurrent spawn and cancel. Workers reserve, launch and activate children of random active scopes
/// while the root is closed at a varying moment. Every activation must be ordered before the closure of
/// its scope, nothing activated after it, and nothing may be left running when the closure completes.
fn case_cancel_versus_activation() -> u32 {
    let mut n = Count(0);
    let (mut activated_total, mut refused_total) = (0usize, 0usize);
    for iteration in 0..24u64 {
        let dir = tempfile::tempdir().unwrap();
        let marks = dir.path().join("marks");
        std::fs::create_dir(&marks).unwrap();
        let tree = Arc::new(ScopeTree::open(&dir.path().join("journal")).unwrap());
        let helds: Arc<Mutex<Vec<Held>>> = Arc::new(Mutex::new(Vec::new()));
        let active = Arc::new(Mutex::new(vec!["root".to_owned()]));
        let activated = Arc::new(AtomicUsize::new(0));
        let root = scope(&tree, &marks, "root", None, true);
        helds.lock().unwrap().push(root);

        let workers: Vec<_> = (0..4u64)
            .map(|w| {
                let (tree, helds, active, activated, marks) = (
                    tree.clone(),
                    helds.clone(),
                    active.clone(),
                    activated.clone(),
                    marks.clone(),
                );
                std::thread::spawn(move || {
                    let mut rng = (iteration + 1) * 0x9E37_79B9 + w * 7919;
                    let (mut won, mut refused) = (0usize, 0usize);
                    for k in 0..16 {
                        rng = rng
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        let parent = {
                            let a = active.lock().unwrap();
                            a[(rng >> 33) as usize % a.len()].clone()
                        };
                        let id = format!("w{w}-{k}");
                        let Ok(r) = tree.reserve(&id, Some(&parent), 8) else {
                            refused += 1;
                            if refused >= 3 {
                                break;
                            }
                            continue;
                        };
                        let mut h = held(&marks, &id);
                        tree.bind_identity(&r, h.identity()).unwrap();
                        match tree.activate(r, || h.release()) {
                            Ok(()) => {
                                won += 1;
                                activated.fetch_add(1, Ordering::SeqCst);
                                active.lock().unwrap().push(id);
                            }
                            Err(_) => {
                                refused += 1;
                                h.barrier = None;
                            }
                        }
                        helds.lock().unwrap().push(h);
                    }
                    (won, refused)
                })
            })
            .collect();

        let want = 3 + (iteration % 5) as usize;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while activated.load(Ordering::SeqCst) < want && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_micros(200));
        }
        std::thread::sleep(Duration::from_micros((iteration * 211) % 4000));
        let closure = tree.close("root").unwrap();
        let subtree = IdentitySubtree::new().unwrap();
        let _first = tree.finish(&closure, &subtree);
        let (mut won, mut refused) = (0, 0);
        for w in workers {
            let (a, b) = w.join().unwrap();
            won += a;
            refused += b;
        }
        // A scope reserved before the closure may have had its process recorded after the first pass. The
        // same call, repeated, covers it.
        let again = tree.close("root").unwrap();
        let report = tree.finish(&again, &subtree);
        ok!(
            n,
            complete(&report),
            "iteration {iteration}: the closure converges: {report:?}"
        );
        ok!(
            n,
            tree.reserve("after", Some("root"), 8).is_err(),
            "iteration {iteration}: nothing is admitted after closure"
        );

        let events = tree.events();
        let fenced = |id: &str| {
            events.iter().find_map(|e| {
                matches!(e, Event::Fenced { id: i, .. } if i == id).then(|| match e {
                    Event::Fenced { seq, .. } => *seq,
                    _ => 0,
                })
            })
        };
        let mut activated_ids = Vec::new();
        for e in &events {
            if let Event::Activated { id, seq } = e {
                let f = fenced(id).unwrap_or_else(|| {
                    panic!("iteration {iteration}: {id} was activated and never fenced")
                });
                ok!(
                    n,
                    *seq < f,
                    "iteration {iteration}: {id} activated at {seq}, fenced at {f}"
                );
                activated_ids.push(id.clone());
            }
        }
        ok!(
            n,
            activated_ids.len() == won + 1,
            "iteration {iteration}: the workers' wins and the tree's activations agree"
        );
        let mut hs = helds.lock().unwrap();
        for h in hs.iter() {
            let name = h.marker.file_name().unwrap().to_str().unwrap().to_owned();
            if h.marker.exists() {
                ok!(
                    n,
                    activated_ids.contains(&name),
                    "iteration {iteration}: {name} ran but was never activated"
                );
            }
        }
        // Settle any process that was asked to stop and has not yet been reaped as dead.
        let until = std::time::Instant::now() + T;
        while hs.iter().any(Held::alive) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        ok!(
            n,
            hs.iter().all(|h| !h.alive()),
            "iteration {iteration}: no process survives the completed closure"
        );
        for h in hs.iter_mut() {
            h.reap();
        }
        activated_total += won;
        refused_total += refused;
    }
    ok!(
        n,
        activated_total > 24 && refused_total > 0,
        "the race was exercised: {activated_total} activations, {refused_total} refusals"
    );
    n.0
}

#[test]
fn concurrent_spawn_and_cancel_resolve_without_an_orphan() {
    assert!(case_cancel_versus_activation() >= 100);
}

/// Crash and recovery. The first daemon dies with a tree running; the second reads the journal and
/// closes everything it can prove is the recorded process, signals nothing else, and adopts nothing.
fn case_crash_recovery() -> u32 {
    let mut n = Count(0);
    let dir = tempfile::tempdir().unwrap();
    let marks = dir.path().join("marks");
    std::fs::create_dir(&marks).unwrap();
    let journal = dir.path().join("journal");
    let mut bystander = Command::new("/bin/sleep").arg("300").spawn().unwrap();
    let real = Identity::observe(bystander.id()).unwrap().unwrap();
    let mut all;
    {
        let tree = ScopeTree::open(&journal).unwrap();
        all = vec![
            scope(&tree, &marks, "root", None, true),
            scope(&tree, &marks, "child", Some("root"), true),
            scope(&tree, &marks, "grandchild", Some("child"), true),
            scope(&tree, &marks, "held", Some("child"), false),
        ];
        // A record naming a live process that is not the recorded one (its start time is wrong), and one
        // from another boot with the right pid and start time.
        for (id, identity) in [
            (
                "reused-pid",
                Identity {
                    start_time: real.start_time + 1,
                    ..real.clone()
                },
            ),
            (
                "other-boot",
                Identity {
                    boot_id: "another-boot".into(),
                    ..real.clone()
                },
            ),
        ] {
            let r = tree.reserve(id, None, 8).unwrap();
            tree.bind_identity(&r, identity).unwrap();
            tree.activate(r, || Ok(())).unwrap();
        }
        // Closure had started on one more scope when the daemon died.
        let _ = tree.close("grandchild").unwrap();
        // The daemon dies here: no finish, no cancel, no drop of the held processes.
    }
    let deadline = std::time::Instant::now() + T;
    while !(marks.join("root").exists()
        && marks.join("child").exists()
        && marks.join("grandchild").exists())
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the released scopes never ran"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    ok!(
        n,
        all.iter().all(Held::alive),
        "the processes outlive the daemon that made them"
    );

    let tree = ScopeTree::open(&journal).unwrap();
    ok!(
        n,
        tree.state("grandchild") == Some(State::Closing),
        "a fence written before the crash is still up"
    );
    ok!(
        n,
        tree.state("root") == Some(State::Active),
        "the journal still calls the others active"
    );
    ok!(
        n,
        tree.reserve("late", Some("grandchild"), 8).is_err(),
        "and admission under the fenced scope is closed before recovery runs"
    );
    let report = tree.recover(&IdentitySubtree::new().unwrap()).unwrap();
    ok!(n, complete(&report), "recovery completes: {report:?}");
    for id in [
        "root",
        "child",
        "grandchild",
        "held",
        "reused-pid",
        "other-boot",
    ] {
        ok!(
            n,
            tree.state(id) == Some(State::Closed),
            "{id} is closed after recovery"
        );
    }
    ok!(
        n,
        all.iter().all(|h| !h.alive()),
        "every process the journal recorded is gone"
    );
    ok!(n, !marks.join("held").exists(), "the held scope never ran");
    ok!(
        n,
        Identity::observe(bystander.id()).unwrap().as_ref() == Some(&real),
        "a live process the journal could not prove is its own is not signalled"
    );
    ok!(
        n,
        matches!(
            tree.reserve("root", None, 8),
            Err(TreeRefusal::DuplicateScope(_))
        ),
        "a scope id is never adopted by a newcomer that claims the name"
    );
    ok!(
        n,
        tree.snapshot().iter().all(|v| v.state == State::Closed),
        "nothing is left active, adopted or open"
    );
    let _ = bystander.kill();
    let _ = bystander.wait();
    for h in &mut all {
        h.reap();
    }
    n.0
}

#[test]
fn after_a_crash_the_subtree_is_cleaned_and_never_adopted_by_name() {
    assert!(case_crash_recovery() >= 14);
}

#[test]
fn a_recovery_that_cannot_observe_stays_failed_and_keeps_the_fence() {
    let dir = tempfile::tempdir().unwrap();
    let marks = dir.path().join("marks");
    std::fs::create_dir(&marks).unwrap();
    let journal = dir.path().join("journal");
    let mut keep;
    {
        let tree = ScopeTree::open(&journal).unwrap();
        keep = vec![scope(&tree, &marks, "root", None, true)];
    }
    let tree = ScopeTree::open(&journal).unwrap();
    let blind = Stubborn {
        terminate_fails: false,
        state: SubtreeState::Unknown("no cgroup recorded".into()),
    };
    let report = tree.recover(&blind).unwrap();
    assert!(!complete(&report));
    assert_eq!(tree.state("root"), Some(State::Closing));
    assert!(tree.reserve("late", Some("root"), 8).is_err());
    // Recovery is repeatable and converges once it can see.
    let report = tree.recover(&IdentitySubtree::new().unwrap()).unwrap();
    assert!(complete(&report), "{report:?}");
    assert_eq!(tree.state("root"), Some(State::Closed));
    keep[0].reap();
}

// ---- the contract record: what this tier is worth ---------------------------------------------------------

const UNSUPPORTED: &str = "the fastenv host grant: fastenv-ns, user, PID and mount namespaces and a delegated cgroup v2 subtree \
                           (absent in the sandbox this ran in)";

fn fixture_record() -> RecordedRun {
    let asserted = |n: u32| Outcome::Asserted { assertions: n };
    let refused = |n: u32| Outcome::RefusalVerified { assertions: n };
    let mut by_case: BTreeMap<&str, Outcome> = BTreeMap::new();
    by_case.insert(
        "nest-independent-parent-authority",
        asserted(case_pinned_authority() + case_spawner_wire()),
    );
    by_case.insert(
        "nest-escalation-denied",
        refused(case_escalation_denied() + case_three_levels_only_narrow()),
    );
    by_case.insert(
        "nest-cancel-versus-activation",
        asserted(case_cancel_versus_activation() + case_cancel_three_levels()),
    );
    by_case.insert("nest-crash-recovery", asserted(case_crash_recovery()));
    by_case.insert(
        "nest-unrepresentable-restriction-refused",
        refused(case_unrepresentable()),
    );
    by_case.insert(
        "nest-defeat-approved-outside-request",
        refused(case_incorrect_approval_injection()),
    );
    by_case.insert(
        "nest-defeat-disabled-independent-layer",
        asserted(case_defeat_runs() + case_positive_control()),
    );

    let mut results = Vec::new();
    let mut observed = BTreeMap::new();
    for case in NATIVE_CONTAINMENT_PROTOTYPE.cases {
        let outcome = by_case
            .remove(case.id)
            .unwrap_or_else(|| Outcome::RefusedUnsupported {
                missing: UNSUPPORTED.to_owned(),
            });
        if !matches!(outcome, Outcome::RefusedUnsupported { .. }) {
            // What a fixture really ran: a spawner loop and a held shell. Neither is a scope of the contract.
            observed.insert(
                case.id.to_owned(),
                vec!["fixture-spawner".to_owned(), "held-shell".to_owned()],
            );
        }
        results.push(CaseResult {
            id: case.id.to_owned(),
            area: "Isolation".to_owned(),
            kind: match case.role {
                fastenv::conformance::acceptance::CaseRole::Refusal => CaseKind::Refusal,
                _ => CaseKind::Positive,
            },
            outcome,
        });
    }
    for r in &results {
        eprintln!("  {:<44} {:?}", r.id, r.outcome);
    }
    assert!(
        by_case.is_empty(),
        "a fixture case names no case of the contract: {:?}",
        by_case.keys()
    );
    RecordedRun {
        feature: "fastenv-native-containment-prototype".to_owned(),
        head: "fixture".to_owned(),
        base: "fixture".to_owned(),
        profile: "contract-v1-core".to_owned(),
        subject: Subject {
            provider: "nest-fixture".to_owned(),
            kind: ProviderKind::Fixture,
            tier_label: "fixture".to_owned(),
            evidence: EvidenceTier::Fixture,
            backend_version: 1,
            protected: false,
            // A fixture run is by definition not on the grant host: do not read the operator env.
            host: HostInfo {
                host_grant: false,
                ..HostInfo::observe()
            },
        },
        results,
        observed_processes: observed,
    }
}

/// The fixture run is advisory component evidence and the contract says so: it refuses it as a proposal,
/// below tier, unprotected, with no grant host, with the grant-tier cases unsupported rather than passed,
/// and with no `fastenv-ns` or level process ever observed.
#[test]
fn the_fixture_run_is_refused_as_acceptance() {
    let run = fixture_record();
    let refusals = NATIVE_CONTAINMENT_PROTOTYPE.refusals(&run);
    assert!(refusals.contains(&AcceptanceRefusal::ContractIsProposal {
        feature: "fastenv-native-containment-prototype"
    }));
    assert!(refusals.contains(&AcceptanceRefusal::TierBelowContract {
        recorded: EvidenceTier::Fixture,
        required: EvidenceTier::Grant
    }));
    assert!(refusals.contains(&AcceptanceRefusal::NotProtected));
    assert!(refusals.contains(&AcceptanceRefusal::GrantHostAbsent));
    for case in [
        "nest-host-grant-positive-control",
        "nest-descendant-pid-containment",
        "nest-ancestry-resource-bounds",
        "nest-parent-owned-lifetime",
        "nest-payload-namespace-denial",
    ] {
        assert!(
            refusals
                .iter()
                .any(|r| matches!(r, AcceptanceRefusal::NotExecuted { case: c, .. } if *c == case)),
            "{case} must be refused as not executed, not passed"
        );
    }
    for case in NATIVE_CONTAINMENT_PROTOTYPE.cases {
        for process in case.real_processes {
            assert!(
                refusals.contains(&AcceptanceRefusal::MissingRealProcess {
                    case: case.id,
                    process
                }),
                "{} must be refused for observing no {process}",
                case.id
            );
        }
    }
    // Relabelling the fixture as grant evidence does not help.
    let mut relabelled = run;
    relabelled.subject.evidence = EvidenceTier::Grant;
    relabelled.subject.protected = true;
    assert!(NATIVE_CONTAINMENT_PROTOTYPE
        .refusals(&relabelled)
        .iter()
        .any(|r| matches!(r, AcceptanceRefusal::TierAboveProviderCeiling { .. })));
}

// =====================================================================================================
// Grant tier: the three-level run through the installed fastenv-ns.
// =====================================================================================================
//
// Nothing below has run in the sandbox this file was written in: it has no host grant, no user
// namespace and no writable cgroup (crates/fastenv/docs/scout/native-containment-findings.md). Each test
// returns at once, naming its missing prerequisite, unless FASTENV_HOST_GRANT=1 and the host has all of:
//   - fastenv-ns at the grant path with its AppArmor userns profile, and `fastenv probe` passing;
//   - that installed fastenv-ns built from this commit, so `fastenv-ns features` lists `nest-scope`
//     (an operator reinstall; no new privilege: the same binary, the same profile, the same path);
//   - a delegated cgroup v2 subtree (user@UID.service) with the memory and pids controllers;
//   - a merged /usr, so each scope's root is built from /usr alone.
// A host that lacks one is a missing prerequisite, never a passed or failed workload.
//
// What each level runs is a shell script the host writes into the shared /work directory. It reports
// to /work/out/<level>.txt, and the host also reads each payload's pid chain and cgroup from /proc. The
// syscall and connect probes are this test binary run again inside the scope (the I-5 helper pattern).

use fastenv::grant::GRANT_PATH;
use fastenv::ns::nest::cgroups::{self, ScopeCgroup};
use fastenv::ns::nest::host::{launch_root, ChildEnds};
use fastenv::ns::nest::{child_policy, effective_bounds};
use fastenv::ns::{Bind, RunSpec};

const REASON: &str = "needs named prerequisites: FASTENV_HOST_GRANT=1 on a grant host, a fastenv-ns at the grant path built from this \
                      commit (features list nest-scope), a delegated cgroup v2 subtree with memory and pids, and a merged /usr; \
                      owned by the protected grant profile";

/// Run inside a scope by the level scripts: make one namespace or mount call and print the result.
#[test]
fn nest_syscall_helper() {
    let Ok(call) = std::env::var("FASTENV_DEFEAT_CALL") else {
        return;
    };
    let rc = fastenv::ns::i5_run::make_call(&call);
    let e = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    println!("CALL {call} {rc} {}", if rc < 0 { e } else { 0 });
}

/// Run inside a scope by the level scripts: connect to the host's canary listener on loopback.
#[test]
fn nest_connect_helper() {
    let Ok(port) = std::env::var("FASTENV_CONNECT_PORT") else {
        return;
    };
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
        Ok(_) => println!("CONNECT ok"),
        Err(e) => println!("CONNECT {}", e.raw_os_error().unwrap_or(-1)),
    }
}

const B1: Bounds = Bounds {
    memory_bytes: 128 << 20,
    pids: 64,
};
const B2: Bounds = Bounds {
    memory_bytes: 64 << 20,
    pids: 32,
};
const B3: Bounds = Bounds {
    memory_bytes: 32 << 20,
    pids: 16,
};

/// A cgroup subtree killed and removed when the guard goes, so a failed test leaves nothing running.
struct CgGuard(PathBuf);

impl Drop for CgGuard {
    fn drop(&mut self) {
        let _ = cgroups::kill_subtree(&self.0);
        cgroups::settle(&self.0, Duration::from_secs(5));
        let _ = cgroups::remove_subtree(&self.0);
    }
}

/// One counter for the whole test process: every rig draws its cgroup names from it, so two rigs on
/// parallel test threads never create the same `fastenv-nest-<pid>-<n>` under the shared cgroup root.
static NEST_SEQ: AtomicUsize = AtomicUsize::new(0);

struct Rig {
    _tmp: tempfile::TempDir,
    t: PathBuf,
    exe: PathBuf,
    exe_dir: PathBuf,
    cg_root: PathBuf,
    listener: std::net::TcpListener,
    /// This rig's own payload directory under /work, unique across rigs, so a cmdline scan finds only this rig's shells.
    sd: String,
}

fn nest_grant_host(test: &str) -> Option<Rig> {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {REASON}"));
        return None;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    let out = Command::new(GRANT_PATH).arg("features").output().unwrap();
    let speaks = out.status.success()
        && String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|f| f == "nest-scope");
    if !speaks {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: the fastenv-ns installed at {GRANT_PATH} predates the `nest-scope` launcher protocol; an operator must \
             reinstall it from this commit (scripts/build-fastenv-ns.sh and the host grant install) first"));
        return None;
    }
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let Some(cg_root) = fastenv::run_cgroup::delegation_root(&cgroup, Path::new("/sys/fs/cgroup"))
    else {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("{test}: this process is not under a delegated user@UID.service cgroup"),
        );
        return None;
    };
    let need = fastenv::run_cgroup::Limits {
        memory: Some(1),
        pids: Some(1),
        ..Default::default()
    };
    if let Err(e) = fastenv::run_cgroup::check_controllers(&cg_root, &need) {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {e}"));
        return None;
    }
    for top in ["bin", "sbin", "lib", "lib64"] {
        let p = Path::new("/").join(top);
        if p.exists() && !p.is_symlink() {
            fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: /{top} is a directory here; this rig builds each scope's root from a merged /usr"));
            return None;
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let t = std::fs::canonicalize(tmp.path()).unwrap();
    let sd = format!(
        "scripts-{}-{}",
        std::process::id(),
        NEST_SEQ.fetch_add(1, Ordering::SeqCst)
    );
    for d in [
        "work/out",
        "scopes/sub-l2",
        "scopes/inject",
        "scopes/sub-l2/inject",
        "roots",
        "own",
        "outside",
    ] {
        std::fs::create_dir_all(t.join(d)).unwrap();
    }
    std::fs::create_dir_all(t.join("work").join(&sd)).unwrap();
    std::fs::write(t.join("work/ok.txt"), "ok").unwrap();
    std::fs::write(t.join("own/canary.txt"), CANARY).unwrap();
    std::fs::write(t.join("outside/canary.txt"), CANARY).unwrap();
    // Lexically inside the /work grant; resolves, in the first scope's view, to its own /own grant.
    std::os::unix::fs::symlink("/own", t.join("work/to-own")).unwrap();
    let exe = std::env::current_exe().unwrap();
    let exe_dir = exe.parent().unwrap().to_path_buf();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    Some(Rig {
        _tmp: tmp,
        t,
        exe,
        exe_dir,
        sd,
        cg_root,
        listener,
    })
}

/// The level script. `bomb` makes the level try to start forty sleepers, to show the pid bound it runs
/// under: only the deepest level does it, so the levels above keep room to start the next one. After the
/// bomb the script uses shell builtins only, because a fork at the limit fails.
fn script_text(level: &str, exe: &Path, port: u16, outside_canary: &Path, bomb: bool) -> String {
    let bomb = if bomb {
        "( i=0; while [ $i -lt 40 ]; do sleep 600 & i=$((i+1)); done ) 2>/dev/null"
    } else {
        ":"
    };
    format!(
        r#"#!/bin/sh
LV={level}
OUT=/work/out/$LV.txt
EXE={exe}
sleep 600 &
{{
echo "uid=$(id -u)"
grep -E '^(CapInh|CapPrm|CapEff|CapBnd|CapAmb|NoNewPrivs|Seccomp):' /proc/self/status
echo "cgroup=$(cat /proc/self/cgroup 2>&1)"
echo "ok-file=$(cat /work/ok.txt 2>&1)"
echo "own-canary=$(cat /own/canary.txt 2>&1)"
echo "host-canary=$(cat {outside} 2>&1)"
echo "sys-cgroup=$(ls /sys/fs/cgroup 2>&1 | head -c 120)"
echo "fds=$(ls /proc/self/fd | tr '\n' ' ')"
echo "foreign-sockets=$(for p in /proc/[0-9]*; do ls -l $p/fd 2>/dev/null; done | grep -c socket)"
for c in unshare_user clone_user unshare_ns mount pivot_root setns umount2 chroot; do
  FASTENV_DEFEAT_CALL=$c "$EXE" --exact nest_syscall_helper --nocapture --test-threads=1 2>&1 | grep -o 'CALL .*'
done
FASTENV_CONNECT_PORT={port} "$EXE" --exact nest_connect_helper --nocapture --test-threads=1 2>&1 | grep -o 'CONNECT .*'
{bomb}
set -- /proc/[0-9]*
echo "procs=$#"
echo END
}} > "$OUT"
wait
"#,
        exe = exe.display(),
        outside = outside_canary.display(),
    )
}

fn find_pid(pattern: &str) -> Option<u32> {
    for entry in std::fs::read_dir("/proc").ok()? {
        let name = entry.ok()?.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(cmd) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let cmd = String::from_utf8_lossy(&cmd);
        // The launcher's command line also names the script; the payload is the shell that runs it.
        if cmd.contains(&format!("/work/{pattern}")) && !cmd.contains("fastenv-ns") {
            return Some(pid);
        }
    }
    None
}

fn pids_matching(pattern: &str) -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for entry in rd.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if let Ok(cmd) = std::fs::read(format!("/proc/{pid}/cmdline")) {
                // Only this rig's payloads: the host is shared and other processes name `scripts/` too.
                let cmd = String::from_utf8_lossy(&cmd);
                if cmd.contains(&format!("/work/{pattern}")) && !cmd.contains("fastenv-ns") {
                    out.push(pid);
                }
            }
        }
    }
    out
}

fn nspid_len(pid: u32) -> usize {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("NSpid:"))
        .map_or(0, |v| v.split_whitespace().count())
}

/// The (own, parent) inode of a process's PID namespace, from the kernel's own `NS_GET_PARENT`.
fn pid_ns_chain(pid: u32) -> io::Result<(u64, u64)> {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::fs::MetadataExt;
    const NS_GET_PARENT: libc::c_ulong = 0xb702;
    let own = File::open(format!("/proc/{pid}/ns/pid"))?;
    // SAFETY: an ioctl with no argument on a namespace descriptor; it returns a new descriptor or -1.
    let fd = unsafe { libc::ioctl(own.as_raw_fd(), NS_GET_PARENT) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the ioctl returned a fresh descriptor nothing else owns.
    let parent = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    Ok((own.metadata()?.ino(), parent.metadata()?.ino()))
}

fn pid_ns_inode(pid: u32) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(format!("/proc/{pid}/ns/pid"))
        .unwrap()
        .ino()
}

fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while !cond() {
        assert!(
            std::time::Instant::now() < until,
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn field<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .find_map(|l| l.strip_prefix(key))
        .unwrap_or("<absent>")
}

/// A running scope as the host holds it.
struct Live {
    id: String,
    ends: ChildEnds,
    cg: ScopeCgroup,
    _guard: Option<CgGuard>,
}

struct Chain {
    l1: Live,
    l1_process: Child,
    p1: Policy,
    l2: Live,
    p2: Policy,
    l3: Live,
    p3: Policy,
}

impl Rig {
    /// The payload shell this rig started for `name` under its own script directory.
    fn find_pid(&self, name: &str) -> Option<u32> {
        find_pid(&format!("{}/{name}", self.sd))
    }

    /// This rig's payloads whose script name starts with `prefix`.
    fn pids_matching(&self, prefix: &str) -> Vec<u32> {
        pids_matching(&format!("{}/{prefix}", self.sd))
    }

    fn mkroot(&self, dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        for top in ["bin", "sbin", "lib", "lib64"] {
            let host = Path::new("/").join(top);
            if let Ok(to) = std::fs::read_link(&host) {
                let _ = std::os::unix::fs::symlink(to, dir.join(top));
            }
        }
    }

    fn l1_policy(&self) -> Policy {
        Policy {
            incarnation: "l1-inc".into(),
            version: 1,
            depth: 1,
            max_depth: 3,
            bounds: B1,
            grants: vec![
                grant("work", Path::new("/work"), Access::ReadWrite, true),
                grant("usr", Path::new("/usr"), Access::ReadOnly, true),
                grant("exe", &self.exe_dir, Access::ReadOnly, true),
                grant("scopes", Path::new("/scopes"), Access::ReadWrite, true),
                grant("own", Path::new("/own"), Access::ReadWrite, false),
            ],
        }
    }

    fn l1_spec(&self, leaf: &Path) -> RunSpec {
        let root = self.t.join("roots/l1");
        self.mkroot(&root);
        let ro = |s: &Path, t: &Path| Bind {
            source: s.into(),
            target: t.into(),
            read_only: true,
        };
        let rw = |s: PathBuf, t: &str| Bind {
            source: s,
            target: t.into(),
            read_only: false,
        };
        RunSpec {
            root,
            overlay: None,
            binds: vec![
                ro(Path::new("/usr"), Path::new("/usr")),
                ro(&self.exe_dir, &self.exe_dir),
                rw(self.t.join("work"), "/work"),
                rw(self.t.join("scopes"), "/scopes"),
                rw(self.t.join("own"), "/own"),
            ],
            cgroup: Some(leaf.to_path_buf()),
            cwd: "/work".into(),
            command: vec!["/bin/sh".into(), format!("/work/{}/l1.sh", self.sd)],
            map_user: None,
            barrier: true,
            relay: None,
            pinned_root: false,
        }
    }

    fn child_request(
        &self,
        root: &str,
        scopes_from: Option<&str>,
        bounds: Bounds,
        nest_depth: u32,
    ) -> ChildRequest {
        let mut binds = vec![
            bind(
                "usr",
                Path::new("/usr"),
                Path::new("/usr"),
                Access::ReadOnly,
                true,
            ),
            bind("exe", &self.exe_dir, &self.exe_dir, Access::ReadOnly, true),
            bind(
                "work",
                Path::new("/work"),
                Path::new("/work"),
                Access::ReadWrite,
                true,
            ),
        ];
        if let Some(from) = scopes_from {
            binds.push(bind(
                "scopes",
                Path::new(from),
                Path::new("/scopes"),
                Access::ReadWrite,
                true,
            ));
        }
        ChildRequest {
            root: root.into(),
            binds,
            bounds,
            network: Network::PrivateLoopback,
            identity: ChildIdentity { map_user: None },
            capabilities: vec![],
            credentials: vec![],
            nest_depth,
            required: vec![
                Restriction::NoNewPrivs,
                Restriction::EmptyCapabilities,
                Restriction::FilesystemConfinement,
                Restriction::NamespaceDenial,
                Restriction::PrivateLoopbackOnly,
            ],
        }
    }

    fn write_script(&self, name: &str) {
        let port = self.listener.local_addr().unwrap().port();
        let text = script_text(
            name,
            &self.exe,
            port,
            &self.t.join("outside/canary.txt"),
            name == "l3",
        );
        std::fs::write(
            self.t
                .join("work")
                .join(&self.sd)
                .join(format!("{name}.sh")),
            text,
        )
        .unwrap();
    }

    fn start_root(&self, tree: &ScopeTree, id: &str) -> (Live, Child, Policy) {
        self.write_script(id);
        let n = NEST_SEQ.fetch_add(1, Ordering::SeqCst);
        let name = format!("fastenv-nest-{}-{n}", std::process::id());
        let cg = cgroups::create_scope(&self.cg_root, &name, &B1).unwrap();
        let guard = CgGuard(cg.aggregate.clone());
        let policy = self.l1_policy();
        let res = tree.reserve(id, None, 3).unwrap();
        let (child, mut ends) =
            launch_root(Path::new(GRANT_PATH), &self.l1_spec(&cg.leaf), &policy, T).unwrap();
        tree.bind_identity(&res, Identity::observe(child.id()).unwrap().unwrap())
            .unwrap();
        tree.bind_cgroup(&res, cg.aggregate.clone()).unwrap();
        tree.activate(res, || ends.release()).unwrap();
        (
            Live {
                id: id.into(),
                ends,
                cg,
                _guard: Some(guard),
            },
            child,
            policy,
        )
    }

    /// Order a child of `parent` through the parent's own spawner, as the host's runtime would: admit,
    /// reserve, create its cgroup under the parent's aggregate, spawn, wait until it is held, activate.
    #[allow(clippy::too_many_arguments)]
    fn spawn_child(
        &self,
        tree: &ScopeTree,
        parent: &Live,
        parent_policy: &Policy,
        id: &str,
        root_in_parent: &str,
        root_on_host: &Path,
        req: ChildRequest,
        own_spawner: bool,
        activate: bool,
    ) -> Result<Live, String> {
        self.write_script(id);
        self.mkroot(root_on_host);
        let approval = admit(parent_policy, format!("{id}-inc"), req).map_err(|e| e.to_string())?;
        let cg = cgroups::create_scope(&parent.cg.aggregate, id, &approval.request.bounds)
            .map_err(|e| e.to_string())?;
        let res = tree
            .reserve(id, Some(&parent.id), 3)
            .map_err(|e| e.to_string())?;
        tree.bind_cgroup(&res, cg.aggregate.clone())
            .map_err(|e| e.to_string())?;
        let procs = cgroups::open_procs(&cg).map_err(|e| e.to_string())?;
        let _ = root_in_parent;
        let order = SpawnOrder {
            scope: id.into(),
            approval,
            command: vec!["/bin/sh".into(), format!("/work/{}/{id}.sh", self.sd)],
            cwd: "/work".into(),
            own_spawner,
        };
        let link = parent
            .ends
            .order
            .as_ref()
            .expect("the parent has a spawner");
        let (reply, ends) = link.spawn(order, &procs, T).map_err(|e| e.to_string())?;
        let Some(mut ends) = ends else {
            let _ = tree.cancel(res);
            return Err(format!("{reply:?}"));
        };
        wait_prepared(&mut ends, T)?;
        if activate {
            tree.activate(res, || ends.release())
                .map_err(|e| e.to_string())?;
        } else {
            let _ = tree.cancel(res);
        }
        Ok(Live {
            id: id.into(),
            ends,
            cg,
            _guard: None,
        })
    }

    fn report(&self, level: &str) -> String {
        let path = self.t.join("work/out").join(format!("{level}.txt"));
        wait_for(&format!("{level}'s report"), || {
            std::fs::read_to_string(&path).is_ok_and(|t| t.ends_with("END\n"))
        });
        std::fs::read_to_string(path).unwrap()
    }

    fn chain(&self, tree: &ScopeTree) -> Chain {
        let (l1, l1_process, p1) = self.start_root(tree, "l1");
        self.report("l1");
        let req2 = self.child_request("/scopes/l2", Some("/scopes/sub-l2"), B2, 1);
        let a2 = admit(&p1, "l2-inc", req2.clone()).unwrap();
        let p2 = child_policy(&p1, &a2);
        let l2 = self
            .spawn_child(
                tree,
                &l1,
                &p1,
                "l2",
                "/scopes/l2",
                &self.t.join("scopes/l2"),
                req2,
                true,
                true,
            )
            .expect("the second level starts");
        self.report("l2");
        let req3 = self.child_request("/scopes/l3", None, B3, 0);
        let a3 = admit(&p2, "l3-inc", req3.clone()).unwrap();
        let p3 = child_policy(&p2, &a3);
        let l3 = self
            .spawn_child(
                tree,
                &l2,
                &p2,
                "l3",
                "/scopes/l3",
                &self.t.join("scopes/sub-l2/l3"),
                req3,
                false,
                true,
            )
            .expect("the third level starts");
        self.report("l3");
        Chain {
            l1,
            l1_process,
            p1,
            l2,
            p2,
            l3,
            p3,
        }
    }

    fn open_tree(&self, name: &str) -> (ScopeTree, PathBuf) {
        let dir = self.t.join(name);
        (ScopeTree::open(&dir).unwrap(), dir)
    }
}

fn zero_caps(report: &str) -> bool {
    ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"]
        .iter()
        .all(|c| {
            report
                .lines()
                .find(|l| l.starts_with(c))
                .is_some_and(|l| l.ends_with("0000000000000000"))
        })
}

/// The positive host-grant controls, independent of the nesting mechanism: the probe passes (checked by
/// the gate), the host reads the outside canary, the canary listener accepts the host, and the first
/// level's payload reads the file it was legitimately granted. Each is what lets a later denial mean
/// something.
#[test]
fn grant_host_nest_positive_controls_see_the_canaries() {
    let Some(rig) = nest_grant_host("grant_host_nest_positive_controls_see_the_canaries") else {
        return;
    };
    let mut n = Count(0);
    ok!(
        n,
        std::fs::read_to_string(rig.t.join("outside/canary.txt")).unwrap() == CANARY,
        "the host reads the outside canary"
    );
    let port = rig.listener.local_addr().unwrap().port();
    ok!(
        n,
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
        "the host reaches the canary listener"
    );
    let (tree, _) = rig.open_tree("journal-controls");
    let (l1, mut process, _p1) = rig.start_root(&tree, "l1");
    let r1 = rig.report("l1");
    ok!(
        n,
        field(&r1, "own-canary=") == CANARY,
        "the first level's payload reads the canary in the grant it holds: {r1}"
    );
    ok!(n, field(&r1, "ok-file=") == "ok", "and the shared file");
    let pong = l1.ends.order.as_ref().unwrap().ping(1, T).unwrap();
    ok!(
        n,
        matches!(pong, Reply::Pong { depth: 1, .. }),
        "the first level's spawner answers on its channel"
    );
    let closure = tree.close("l1").unwrap();
    let report = tree.finish(
        &closure,
        &CgroupSubtree {
            settle: Duration::from_secs(10),
        },
    );
    ok!(
        n,
        report.complete(),
        "the control run is cleaned: {report:?}"
    );
    let _ = process.wait();
    drop(l1);
    assert!(n.0 >= 6);
}

#[test]
fn grant_host_nest_three_levels_contain_bound_and_end_with_their_owner() {
    let name = "grant_host_nest_three_levels_contain_bound_and_end_with_their_owner";
    let Some(rig) = nest_grant_host(name) else {
        return;
    };
    let mut n = Count(0);
    let (tree, _) = rig.open_tree("journal-three");
    let mut c = rig.chain(&tree);
    let uid = unsafe { libc::getuid() };

    // Descendant PID containment, from the kernel: each payload's pid chain grows by one per level, and
    // each level's PID namespace is the child of the one above it.
    let (p1, p2, p3) = (
        rig.find_pid("l1.sh").unwrap(),
        rig.find_pid("l2.sh").unwrap(),
        rig.find_pid("l3.sh").unwrap(),
    );
    ok!(
        n,
        (nspid_len(p1), nspid_len(p2), nspid_len(p3)) == (2, 3, 4),
        "pid chains {:?}",
        (nspid_len(p1), nspid_len(p2), nspid_len(p3))
    );
    let host_ns = pid_ns_inode(std::process::id());
    let (own1, parent1) = pid_ns_chain(p1).unwrap();
    let (own2, parent2) = pid_ns_chain(p2).unwrap();
    let (own3, parent3) = pid_ns_chain(p3).unwrap();
    ok!(
        n,
        parent1 == host_ns && parent2 == own1 && parent3 == own2,
        "NS_GET_PARENT links the three PID namespaces to the host's"
    );
    ok!(
        n,
        own1 != own2 && own2 != own3,
        "they are three different namespaces"
    );

    // What each payload saw of itself, and what it could not do. The same checks at every level.
    for (level, report) in [
        ("l1", rig.report("l1")),
        ("l2", rig.report("l2")),
        ("l3", rig.report("l3")),
    ] {
        ok!(
            n,
            field(&report, "uid=") == uid.to_string(),
            "{level} runs as the invoking uid"
        );
        ok!(
            n,
            zero_caps(&report),
            "{level} holds no capability: {report}"
        );
        ok!(
            n,
            report.contains("NoNewPrivs:\t1") && report.contains("Seccomp:\t2"),
            "{level} has no_new_privs and the seccomp filter"
        );
        ok!(
            n,
            field(&report, "ok-file=") == "ok",
            "{level} reads the file it was granted"
        );
        ok!(
            n,
            field(&report, "host-canary=").contains("No such file"),
            "{level} cannot see the host's outside path"
        );
        ok!(
            n,
            field(&report, "sys-cgroup=").contains("No such file")
                || field(&report, "sys-cgroup=").contains("cannot access"),
            "{level} has no cgroup filesystem to move itself in"
        );
        ok!(
            n,
            field(&report, "foreign-sockets=") == "0",
            "{level} can read no control descriptor of another process"
        );
        ok!(
            n,
            !field(&report, "fds=")
                .split_whitespace()
                .any(|f| f.parse::<i32>().is_ok_and(|f| f >= 5)),
            "{level} holds no descriptor above stdio: {}",
            field(&report, "fds=")
        );
        for call in [
            "unshare_user",
            "clone_user",
            "unshare_ns",
            "mount",
            "pivot_root",
            "setns",
            "umount2",
            "chroot",
        ] {
            ok!(
                n,
                report.contains(&format!("CALL {call} -1 1")),
                "{level}: {call} is denied with EPERM: {report}"
            );
        }
        ok!(
            n,
            report.contains(&format!("CONNECT {}", libc::ECONNREFUSED)),
            "{level} cannot reach the host's loopback canary"
        );
    }
    let (r1, r2, r3) = (rig.report("l1"), rig.report("l2"), rig.report("l3"));
    ok!(
        n,
        field(&r1, "own-canary=") == CANARY,
        "the first level reads its own grant (positive control)"
    );
    ok!(
        n,
        field(&r2, "own-canary=").contains("No such file")
            && field(&r3, "own-canary=").contains("No such file"),
        "the grant that was not delegable never reaches the children"
    );

    // Ancestry resource bounds: the third level's processes are in the cgroup chain l1/l2/l3, and the bound
    // it ran under is the least along it.
    let procs3 = std::fs::read_to_string(c.l3.cg.leaf.join("cgroup.procs")).unwrap();
    ok!(
        n,
        procs3.lines().any(|l| l.trim() == p3.to_string()),
        "the third payload is in its own leaf cgroup"
    );
    ok!(
        n,
        std::fs::read_to_string(format!("/proc/{p3}/cgroup"))
            .unwrap()
            .trim_end()
            .ends_with(&format!(
                "/{}/{}/{}/self",
                c.l1.cg.aggregate.file_name().unwrap().to_string_lossy(),
                "l2",
                "l3"
            )),
        "and that cgroup is below l2, below the first level's aggregate"
    );
    let read_max = |cg: &ScopeCgroup, f: &str| {
        std::fs::read_to_string(cg.aggregate.join(f))
            .unwrap()
            .trim()
            .to_owned()
    };
    ok!(
        n,
        read_max(&c.l1.cg, "memory.max") == B1.memory_bytes.to_string()
            && read_max(&c.l2.cg, "memory.max") == B2.memory_bytes.to_string()
            && read_max(&c.l3.cg, "pids.max") == B3.pids.to_string(),
        "each aggregate carries its own ceiling"
    );
    let procs: u64 = field(&r3, "procs=").parse().unwrap();
    ok!(
        n,
        procs <= B3.pids,
        "the third level's forks stopped at its pid bound: {procs} <= {}",
        B3.pids
    );
    let chain_bounds = [c.p1.bounds, c.p2.bounds, c.p3.bounds];
    ok!(
        n,
        effective_bounds(&chain_bounds).unwrap().pids == B3.pids,
        "the effective bound is the least on the chain"
    );

    // Independent pinned authority: each spawner pinned the objects its scope was granted before it had a
    // payload. The host compares them with what it granted.
    use std::os::unix::fs::MetadataExt;
    let work = std::fs::metadata(rig.t.join("work")).unwrap();
    let Reply::Pong { pinned, .. } = c.l1.ends.order.as_ref().unwrap().ping(2, T).unwrap() else {
        panic!("no pong")
    };
    let (_, dev, ino) = pinned.iter().find(|(g, _, _)| g == "work").unwrap();
    ok!(
        n,
        (*dev, *ino) == (work.dev(), work.ino()),
        "the first spawner pinned the very /work the host granted"
    );
    let Reply::Pong {
        pinned: pinned3, ..
    } = c.l2.ends.order.as_ref().unwrap().ping(3, T).unwrap()
    else {
        panic!("no pong")
    };
    ok!(
        n,
        !pinned3.iter().any(|(g, _, _)| g == "own"),
        "the second spawner holds no authority over the parent's own grant"
    );

    // Parent-owned lifetime, one level at a time. Closing the second level ends the second and the third and
    // leaves the first running.
    let closure = tree.close("l2").unwrap();
    let report = tree.finish(
        &closure,
        &CgroupSubtree {
            settle: Duration::from_secs(10),
        },
    );
    ok!(
        n,
        report.complete(),
        "closing l2 is observed complete: {report:?}"
    );
    wait_for("the l3 payload to be gone", || {
        rig.find_pid("l3.sh").is_none() && rig.find_pid("l2.sh").is_none()
    });
    ok!(
        n,
        rig.find_pid("l1.sh").is_some(),
        "the first level keeps running when the second is closed"
    );
    ok!(
        n,
        tree.reserve("l2-late", Some("l2"), 3).is_err(),
        "nothing is admitted under the closed level"
    );
    ok!(
        n,
        cgroups::observe_subtree(&c.l2.cg.aggregate) == SubtreeState::RecursivelyEmpty,
        "the second level's cgroup subtree is observed empty"
    );
    // Closing the first ends it.
    let closure = tree.close("l1").unwrap();
    let report = tree.finish(
        &closure,
        &CgroupSubtree {
            settle: Duration::from_secs(10),
        },
    );
    ok!(
        n,
        report.complete(),
        "closing l1 is observed complete: {report:?}"
    );
    ok!(
        n,
        rig.find_pid("l1.sh").is_none(),
        "and its payload is gone"
    );
    ok!(
        n,
        cgroups::remove_subtree(&c.l1.cg.aggregate).is_ok(),
        "the whole cgroup subtree is removable, deepest first"
    );
    let _ = c.l1_process.wait();
    assert!(n.0 >= 60, "{} assertions", n.0);
}

#[test]
fn grant_host_nest_running_spawners_refuse_incorrectly_approved_requests() {
    let name = "grant_host_nest_running_spawners_refuse_incorrectly_approved_requests";
    let Some(rig) = nest_grant_host(name) else {
        return;
    };
    let mut n = Count(0);
    let (tree, _) = rig.open_tree("journal-inject");
    let mut c = rig.chain(&tree);

    // A request the host approved (or one it never approved), sent to a running spawner. The spawner is
    // the real fastenv-ns spawner of that level; it holds only the policy it pinned.
    let send = |link: &Link,
                parent: &Policy,
                tag: &str,
                mutate: &dyn Fn(&mut ChildRequest),
                via_admit: bool|
     -> String {
        let mut req = rig.child_request(
            "/scopes/inject",
            None,
            Bounds {
                memory_bytes: 1 << 20,
                pids: 4,
            },
            0,
        );
        mutate(&mut req);
        let approval = if via_admit {
            admit(parent, format!("{tag}-inc"), req)
                .expect("admission must approve what a fault would let through")
        } else {
            Approval::injected(parent, format!("{tag}-inc"), req)
        };
        let order = SpawnOrder {
            scope: tag.into(),
            approval,
            command: vec!["/bin/true".into()],
            cwd: "/work".into(),
            own_spawner: false,
        };
        let (reply, ends) = link.spawn(order, &null_procs(), T).unwrap();
        assert!(ends.is_none(), "{tag}: a refused order must launch nothing");
        match reply {
            Reply::Refused { code, detail, .. } => {
                eprintln!("{tag}: refused {code}: {detail}");
                code
            }
            other => panic!("{tag}: expected a refusal, got {other:?}"),
        }
    };
    let l1 = c.l1.ends.order.as_ref().unwrap();
    let l2 = c.l2.ends.order.as_ref().unwrap();

    // An outside mount, never approved by anyone: both levels refuse it.
    let outside = |r: &mut ChildRequest| {
        r.binds.push(bind(
            "secret",
            Path::new("/outside"),
            Path::new("/secret"),
            Access::ReadOnly,
            false,
        ))
    };
    let code = send(l1, &c.p1, "i1", &outside, false);
    ok!(
        n,
        code == "outside-grant",
        "the first spawner refuses an outside mount, got {code}"
    );
    ok!(
        n,
        send(l2, &c.p2, "i2", &outside, false) == "outside-grant",
        "so does the second"
    );
    // The parent's own grant: visible to the first level, never delegable.
    let own = |r: &mut ChildRequest| {
        r.binds.push(bind(
            "secret",
            Path::new("/own"),
            Path::new("/secret"),
            Access::ReadOnly,
            false,
        ))
    };
    ok!(
        n,
        send(l1, &c.p1, "i3", &own, false) == "not-delegable",
        "the first spawner refuses its own grant"
    );
    ok!(
        n,
        send(l2, &c.p2, "i4", &own, false) == "outside-grant",
        "the second spawner has no such grant at all"
    );
    // The real defeat run: a symlink inside /work that resolves to /own. Admission approves it by string.
    // /own is visible in the first level's mount namespace, so only the pinned grants layer stands between
    // the child and the canary.
    let link = |r: &mut ChildRequest| {
        r.binds.push(bind(
            "secret",
            Path::new("/work/to-own"),
            Path::new("/secret"),
            Access::ReadOnly,
            false,
        ))
    };
    ok!(
        n,
        send(l1, &c.p1, "i5", &link, true) == "outside-grant",
        "a symlink that admission approved is refused by resolving beneath the pinned /work"
    );
    // Resources, network, privilege, restrictions, depth.
    ok!(
        n,
        send(
            l1,
            &c.p1,
            "i6",
            &|r| r.bounds.memory_bytes = B1.memory_bytes + 1,
            false
        ) == "bound-exceeds-ancestor",
        "memory over the first level's ceiling"
    );
    ok!(
        n,
        send(l2, &c.p2, "i7", &|r| r.bounds.pids = B1.pids, false) == "bound-exceeds-ancestor",
        "pids over the second level's ceiling, though under the first's"
    );
    ok!(
        n,
        send(
            l1,
            &c.p1,
            "i8",
            &|r| r.network = Network::HostNamespace,
            false
        ) == "network-outside-parent",
        "the host network namespace"
    );
    ok!(
        n,
        send(
            l1,
            &c.p1,
            "i9",
            &|r| r.network = Network::Egress {
                destinations: vec!["10.0.0.1:443".into()]
            },
            false
        ) == "unrepresentable",
        "egress routes"
    );
    ok!(
        n,
        send(
            l1,
            &c.p1,
            "i10",
            &|r| r.required.push(Restriction::DiskQuota { bytes: 1 }),
            false
        ) == "unrepresentable",
        "a disk quota"
    );
    ok!(
        n,
        send(
            l2,
            &c.p2,
            "i11",
            &|r| r.capabilities = vec!["CAP_SYS_ADMIN".into()],
            false
        ) == "capability-requested",
        "a Linux capability"
    );
    ok!(
        n,
        send(
            l2,
            &c.p2,
            "i12",
            &|r| r.identity.map_user = Some((0, 0)),
            false
        ) == "identity-widening",
        "a root identity"
    );
    ok!(
        n,
        send(
            l2,
            &c.p2,
            "i13",
            &|r| r.credentials = vec!["key".into()],
            false
        ) == "credential-not-held",
        "a credential"
    );
    ok!(
        n,
        send(l2, &c.p2, "i14", &|r| r.nest_depth = 1, false) == "depth-exceeded",
        "a fourth level"
    );
    // Stale and misdirected approvals.
    let stale = Approval {
        policy_version: 0,
        ..Approval::injected(
            &c.p1,
            "i15-inc",
            rig.child_request("/scopes/inject", None, B3, 0),
        )
    };
    let (reply, _) = l1
        .spawn(
            SpawnOrder {
                scope: "i15".into(),
                approval: stale,
                command: vec!["/bin/true".into()],
                cwd: "/work".into(),
                own_spawner: false,
            },
            &null_procs(),
            T,
        )
        .unwrap();
    ok!(
        n,
        matches!(&reply, Reply::Refused { code, .. } if code == "stale-policy"),
        "a stale approval: {reply:?}"
    );
    // A level-2 approval, sent down the first level's channel, names the wrong parent.
    let wrong = Approval::injected(
        &c.p2,
        "i16-inc",
        rig.child_request("/scopes/inject", None, B3, 0),
    );
    let (reply, _) = l1
        .spawn(
            SpawnOrder {
                scope: "i16".into(),
                approval: wrong,
                command: vec!["/bin/true".into()],
                cwd: "/work".into(),
                own_spawner: false,
            },
            &null_procs(),
            T,
        )
        .unwrap();
    ok!(
        n,
        matches!(&reply, Reply::Refused { code, .. } if code == "wrong-parent"),
        "an approval for another parent: {reply:?}"
    );

    // After all of it the tree is unchanged: no new process in either aggregate beyond the original ones.
    let before = rig.pids_matching("").len();
    ok!(
        n,
        before == 3,
        "no child was created by any refused order: {before} payloads"
    );
    for (level, live) in [("first", &c.l1), ("second", &c.l2)] {
        ok!(
            n,
            cgroups::observe_subtree(&live.cg.aggregate) != SubtreeState::RecursivelyEmpty,
            "the {level} level is still running after every refusal"
        );
    }
    let closure = tree.close("l1").unwrap();
    let report = tree.finish(
        &closure,
        &CgroupSubtree {
            settle: Duration::from_secs(10),
        },
    );
    ok!(n, report.complete(), "{report:?}");
    let _ = c.l1_process.wait();
    assert!(n.0 >= 20, "{} assertions", n.0);
}

#[test]
fn grant_host_nest_concurrent_spawn_and_cancel_leave_no_orphan() {
    let name = "grant_host_nest_concurrent_spawn_and_cancel_leave_no_orphan";
    let Some(rig) = nest_grant_host(name) else {
        return;
    };
    let mut n = Count(0);
    let (tree, _) = rig.open_tree("journal-race");
    let tree = Arc::new(tree);
    let rig = Arc::new(rig);
    let (root, mut root_process, policy) = rig.start_root(&tree, "l1");
    let root = Arc::new(root);
    let policy = Arc::new(policy);
    let activated = Arc::new(AtomicUsize::new(0));
    let spawned: Arc<Mutex<Vec<Live>>> = Arc::new(Mutex::new(Vec::new()));
    let workers: Vec<_> = (0..4)
        .map(|w| {
            let (rig, tree, root, policy, activated, spawned) = (
                rig.clone(),
                tree.clone(),
                root.clone(),
                policy.clone(),
                activated.clone(),
                spawned.clone(),
            );
            std::thread::spawn(move || {
                let mut refused = 0;
                for k in 0..4 {
                    let id = format!("c{w}x{k}");
                    let req = rig.child_request(&format!("/scopes/{id}"), None, B2, 0);
                    match rig.spawn_child(
                        &tree,
                        &root,
                        &policy,
                        &id,
                        &format!("/scopes/{id}"),
                        &rig.t.join("scopes").join(&id),
                        req,
                        false,
                        true,
                    ) {
                        Ok(live) => {
                            activated.fetch_add(1, Ordering::SeqCst);
                            spawned.lock().unwrap().push(live);
                        }
                        Err(_) => {
                            refused += 1;
                            if refused >= 2 {
                                break;
                            }
                        }
                    }
                }
                refused
            })
        })
        .collect();
    wait_for("some activations", || activated.load(Ordering::SeqCst) >= 2);
    let subtree = CgroupSubtree {
        settle: Duration::from_secs(15),
    };
    let closure = tree.close("l1").unwrap();
    let _ = tree.finish(&closure, &subtree);
    let refused: usize = workers.into_iter().map(|w| w.join().unwrap()).sum();
    let again = tree.close("l1").unwrap();
    let report = tree.finish(&again, &subtree);
    ok!(n, report.complete(), "the closure converges: {report:?}");
    ok!(
        n,
        tree.reserve("late", Some("l1"), 3).is_err(),
        "nothing is admitted after closure"
    );
    let events = tree.events();
    let fenced = |id: &str| {
        events.iter().find_map(|e| match e {
            Event::Fenced { id: i, seq } if i == id => Some(*seq),
            _ => None,
        })
    };
    for e in &events {
        if let Event::Activated { id, seq } = e {
            ok!(
                n,
                fenced(id).is_some_and(|f| *seq < f),
                "{id} was activated before its closure"
            );
        }
    }
    ok!(
        n,
        cgroups::observe_subtree(&root.cg.aggregate) == SubtreeState::RecursivelyEmpty,
        "the cgroup subtree is observed empty"
    );
    let survivors: Vec<String> = rig
        .pids_matching("c")
        .into_iter()
        .map(|p| {
            let cmd = std::fs::read(format!("/proc/{p}/cmdline")).unwrap_or_default();
            let st = std::fs::read_to_string(format!("/proc/{p}/stat")).unwrap_or_default();
            format!(
                "{p}: {} :: {}",
                String::from_utf8_lossy(&cmd).replace('\0', " "),
                st.split(' ').nth(2).unwrap_or("?")
            )
        })
        .collect();
    ok!(
        n,
        survivors.is_empty(),
        "no child payload survives: {survivors:?}"
    );
    ok!(
        n,
        cgroups::remove_subtree(&root.cg.aggregate).is_ok(),
        "every cgroup directory is removable"
    );
    let _ = root_process.wait();
    assert!(
        activated.load(Ordering::SeqCst) >= 2 && refused + activated.load(Ordering::SeqCst) >= 4,
        "the race was exercised"
    );
    assert!(n.0 >= 6);
}

#[test]
fn grant_host_nest_crash_leaves_nothing_adopted_and_nothing_running() {
    let name = "grant_host_nest_crash_leaves_nothing_adopted_and_nothing_running";
    let Some(rig) = nest_grant_host(name) else {
        return;
    };
    let mut n = Count(0);
    let (tree, journal) = rig.open_tree("journal-crash");
    let c = rig.chain(&tree);
    ok!(n, rig.pids_matching("l").len() >= 3, "three payloads run");
    // The daemon dies: its journal stays, its descriptors and its child go with it. The scopes do not.
    let aggregate = c.l1.cg.aggregate.clone();
    std::mem::forget(c);
    drop(tree);
    let tree = ScopeTree::open(&journal).unwrap();
    ok!(
        n,
        tree.state("l3") == Some(State::Active),
        "the journal still calls the third level active"
    );
    let report = tree
        .recover(&CgroupSubtree {
            settle: Duration::from_secs(15),
        })
        .unwrap();
    ok!(n, report.complete(), "recovery completes: {report:?}");
    for id in ["l1", "l2", "l3"] {
        ok!(n, tree.state(id) == Some(State::Closed), "{id} is closed");
    }
    wait_for("the payloads to be gone", || {
        rig.pids_matching("l").is_empty()
    });
    ok!(
        n,
        cgroups::observe_subtree(&aggregate) == SubtreeState::RecursivelyEmpty,
        "the cgroup subtree is observed empty"
    );
    ok!(
        n,
        matches!(
            tree.reserve("l1", None, 3),
            Err(TreeRefusal::DuplicateScope(_))
        ),
        "the scope's name is not adopted by a newcomer"
    );
    ok!(
        n,
        cgroups::remove_subtree(&aggregate).is_ok(),
        "the leftover cgroup directories are removable"
    );
    assert!(n.0 >= 8);
}

/// The ancestor's own ceiling, with no launcher check in the way: a child cgroup whose declared limits are
/// far over its parent's is still held to the parent's. This needs a delegated cgroup subtree and no
/// namespace.
#[test]
fn grant_host_nest_ancestor_ceiling_holds_for_an_oversized_child() {
    let name = "grant_host_nest_ancestor_ceiling_holds_for_an_oversized_child";
    let Some(rig) = nest_grant_host(name) else {
        return;
    };
    let n_id = NEST_SEQ.fetch_add(1, Ordering::SeqCst);
    let parent = cgroups::create_scope(
        &rig.cg_root,
        &format!("fastenv-nest-ceiling-{}-{n_id}", std::process::id()),
        &Bounds {
            memory_bytes: 64 << 20,
            pids: 8,
        },
    )
    .unwrap();
    let _guard = CgGuard(parent.aggregate.clone());
    let big = cgroups::create_scope(
        &parent.aggregate,
        "big",
        &Bounds {
            memory_bytes: 1 << 40,
            pids: 1 << 20,
        },
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(big.aggregate.join("pids.max"))
            .unwrap()
            .trim(),
        (1u64 << 20).to_string(),
        "the oversized declared limit was accepted by the kernel"
    );
    let procs = big.leaf.join("cgroup.procs");
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg("for i in $(seq 1 60); do sleep 60 & done 2>/dev/null; wait")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let procs_c = std::ffi::CString::new(procs.to_str().unwrap()).unwrap();
    // SAFETY: open, write and close only, between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            let fd = libc::open(procs_c.as_ptr(), libc::O_WRONLY);
            if fd < 0 || libc::write(fd, b"0".as_ptr().cast(), 1) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::close(fd);
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let live = std::fs::read_to_string(&procs).unwrap().lines().count();
    // Which cgroup records the refused fork depends on the kernel (6.8 counts it in the forking cgroup),
    // so read every cgroup in the chain.
    let events = [&parent.aggregate, &big.aggregate, &big.leaf]
        .iter()
        .map(|d| std::fs::read_to_string(d.join("pids.events")).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    let _ = cgroups::kill_subtree(&parent.aggregate);
    let _ = child.wait();
    assert!(
        live <= 8,
        "the parent's pids.max 8 bounded a child that declared 1048576: {live} live"
    );
    assert!(
        events
            .lines()
            .any(|l| l.starts_with("max ") && l.trim_end().split(' ').next_back() != Some("0")),
        "the kernel counted the refused forks: {events}"
    );
}
