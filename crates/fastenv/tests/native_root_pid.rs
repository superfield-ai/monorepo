//! The snapshot reports the host pid of a running incarnation's root process, against a real
//! throwaway server (feature `fastenv-incarnation-root-pid`).
//!
//! What runs here. A throwaway version 1 server is launched with the fastenv-ns named by
//! `FASTENV_THROWAWAY_NS` (or built from this workspace). One job runs `sh -c 'sleep 300 & wait'`, so it
//! has a child. The snapshot's `root_pid` is read while the job runs, and again after `stop`:
//!
//! - the server declares `incarnation_root_pid` in its capabilities;
//! - while the job runs the reported pid is a live process and the child the job spawned descends
//!   from it, walking `/proc/<pid>/stat` parents;
//! - the reported pid is not the server's own;
//! - once the job is stopped the snapshot reports no pid.
//!
//! The defeat run. A server that reports its own pid for every incarnation
//! (`wire_server::Defeat::RootPidIsServer`) fails the descent check. Where the host does not allow a
//! throwaway server, each test prints `not run:` with the refusal's name. Evidence tier: grant
//! evidence from an unprotected developer host, advisory.
//!
//! Canonical document: "Snapshot" in `crates/fastenv/docs/service-seam.md`.

use std::path::{Path, PathBuf};

use fastenv::backend::{
    Credentials, DeploymentId, Envelope, Generation, IncarnationId, Lifecycle, Mutation,
    NetworkSpec, RequestId, Scope, ServiceId, ServiceSpec, ServiceView, SessionId,
    PROTOCOL_VERSION,
};
use fastenv::conformance::native::{Integrated, NativeHarness, NativeOptions};
use fastenv::conformance::{Harness, Workload};
use fastenv::throwaway::{Integrations, Launcher, Options};
use fastenv::wire_serve::HostBind;
use fastenv::wire_server::Defeat;

fn parent() -> PathBuf {
    match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    }
}

fn launcher() -> Launcher {
    match std::env::var_os("FASTENV_THROWAWAY_NS") {
        Some(p) => Launcher::Named(PathBuf::from(p)),
        None => Launcher::Workspace {
            workspace: Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .to_path_buf(),
            target_dir: Path::new(env!("CARGO_TARGET_TMPDIR")).join("fastenv-ns-build"),
        },
    }
}

fn job_root() -> Integrations {
    Integrations {
        host_binds: ["/usr", "/bin", "/lib", "/lib64"]
            .iter()
            .filter(|p| Path::new(p).exists())
            .map(|p| HostBind {
                source: PathBuf::from(p),
                target: PathBuf::from(p),
            })
            .collect(),
        ..Integrations::default()
    }
}

fn start(defeat: Option<Defeat>) -> Option<NativeHarness> {
    let o = NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations: job_root(),
        },
        workload: Workload::default(),
        client: None,
        authorized_image: None,
    };
    match NativeHarness::start_integrated(
        &o,
        Integrated {
            defeat,
            ..Integrated::default()
        },
    ) {
        Ok(h) => Some(h),
        Err(e) => {
            println!("not run: native root pid: {e}");
            None
        }
    }
}

fn uuid() -> String {
    fastenv::journal::fresh_uuid().expect("uuid")
}

fn envelope(
    s: &SessionId,
    scope: &Scope,
    gen: Option<u64>,
    inc: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: PROTOCOL_VERSION,
        session: s.clone(),
        request: RequestId::parse(&uuid()).unwrap(),
        scope: scope.clone(),
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.cloned(),
        body,
    }
}

fn spec(h: &NativeHarness, command: Vec<String>) -> ServiceSpec {
    let caps = h.backend().capabilities().expect("capabilities");
    let w = h.workload();
    ServiceSpec {
        image: w.image.clone(),
        command,
        env: Default::default(),
        network: NetworkSpec::default(),
        limits: fastenv::backend::Limits {
            disk_bytes: w.limits.disk_bytes.filter(|_| caps.disk.is_some()),
            ..w.limits.clone()
        },
        tier: caps
            .tiers
            .first()
            .cloned()
            .unwrap_or_else(|| "grant".into()),
        profile: caps.profiles.first().cloned().expect("a profile"),
        credentials: Credentials {
            mode: caps
                .credential_modes
                .first()
                .cloned()
                .unwrap_or_else(|| "none".into()),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
    }
}

fn view(h: &NativeHarness, scope: &Scope) -> ServiceView {
    h.backend()
        .snapshot(scope)
        .expect("snapshot")
        .services
        .into_iter()
        .find(|v| &v.scope == scope)
        .expect("the service is in the snapshot")
}

/// The parent of host process `pid`, from `/proc/<pid>/stat` (field 4, after the `comm` in parens).
fn ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Every live host process that is a strict descendant of `root`.
fn descendants(root: u32) -> Vec<u32> {
    let mut out = vec![];
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let mut cur = ppid(pid);
        for _ in 0..64 {
            match cur {
                Some(p) if p == root => {
                    out.push(pid);
                    break;
                }
                Some(p) if p > 1 => cur = ppid(p),
                _ => break,
            }
        }
    }
    out
}

/// True when host process `pid` lives in incarnation `inc`'s own cgroup (`inc-<id>`).
fn in_cgroup_of(pid: u32, inc: &IncarnationId) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup")).is_ok_and(|c| {
        c.lines()
            .any(|l| l.trim_end().ends_with(&format!("inc-{inc}")))
    })
}

/// Run one job that spawns a child. Returns the pid the snapshot reported while it ran, the
/// descendants of that pid seen then, whether that pid sat in the job's cgroup, and the view after
/// `stop`.
fn run(h: &NativeHarness) -> (Option<u32>, Vec<u32>, bool, ServiceView) {
    let s = SessionId::parse(&uuid()).unwrap();
    let scope = Scope {
        deployment_id: DeploymentId::parse("conformance").unwrap(),
        service_id: ServiceId::parse(&format!("rootpid-{}", &uuid()[..8])).unwrap(),
    };
    let b = h.backend();
    let ok = |e: &Envelope| {
        let op = b.submit(e).expect("submit");
        assert!(op.is_succeeded(), "{}: {:?}", e.body.op(), op.state);
    };
    ok(&envelope(
        &s,
        &scope,
        None,
        None,
        Mutation::Create {
            spec: spec(
                h,
                vec!["/bin/sh".into(), "-c".into(), "sleep 300 & wait".into()],
            ),
        },
    ));
    ok(&envelope(&s, &scope, Some(1), None, Mutation::Prepare));
    let inc = view(h, &scope).incarnation.expect("an incarnation");
    assert_eq!(view(h, &scope).root_pid, None, "no pid before it runs");
    ok(&envelope(
        &s,
        &scope,
        Some(1),
        Some(&inc),
        Mutation::Activate,
    ));
    let running = view(h, &scope);
    assert_eq!(running.lifecycle, Lifecycle::Running, "{running:?}");
    let mut kids = vec![];
    for _ in 0..50 {
        if let Some(p) = running.root_pid {
            kids = descendants(p);
            if !kids.is_empty() {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let rooted = running.root_pid.is_some_and(|p| in_cgroup_of(p, &inc));
    ok(&envelope(
        &s,
        &scope,
        None,
        Some(&inc),
        Mutation::Stop { grace_secs: 1 },
    ));
    let stopped = view(h, &scope);
    let _ = b.submit(&envelope(&s, &scope, None, Some(&inc), Mutation::Remove));
    (running.root_pid, kids, rooted, stopped)
}

/// The whole check: the reported pid is the job tree's root. Its child descends from it, and it is in
/// the incarnation's own cgroup.
fn root_check(h: &NativeHarness) -> Result<ServiceView, String> {
    let (pid, kids, rooted, stopped) = run(h);
    let pid = pid.ok_or("a running incarnation reported no root pid")?;
    if !rooted {
        return Err(format!("pid {pid} is not in the incarnation's cgroup"));
    }
    if kids.is_empty() {
        return Err(format!("the job's child does not descend from pid {pid}"));
    }
    Ok(stopped)
}

#[test]
fn the_snapshot_reports_the_root_of_the_jobs_process_tree_while_it_runs_and_none_after() {
    let Some(h) = start(None) else {
        return;
    };
    assert!(
        h.backend().capabilities().unwrap().incarnation_root_pid,
        "the server must declare incarnation-root-pid"
    );
    let stopped = root_check(&h).unwrap();
    assert_eq!(stopped.lifecycle, Lifecycle::Exited, "{stopped:?}");
    assert_eq!(
        stopped.root_pid, None,
        "a stopped incarnation reports no pid"
    );
}

/// The defeat run: a server that reports its own pid fails the root check.
#[test]
fn defeat_reporting_the_servers_pid_fails_the_root_check() {
    let Some(h) = start(Some(Defeat::RootPidIsServer)) else {
        return;
    };
    let got = root_check(&h);
    println!("defeat: {:?}", got.as_ref().err());
    assert!(
        got.is_err(),
        "the server's own pid must not pass as the job's root"
    );
}
