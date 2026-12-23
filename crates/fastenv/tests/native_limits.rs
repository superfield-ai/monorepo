//! The Limits and Recovery inventory case bodies at grant tier (feature
//! `fastenv-native-service-case-bodies-limits-and-inventories`).
//!
//! What runs here. `conformance::native::NativeHarness` starts a throwaway version 1 server launched with
//! the fastenv-ns named by `FASTENV_THROWAWAY_NS` (or built from this workspace), and the catalog runner
//! runs the `native-worker` profile, the one the server advertises, against it. The two cases start real
//! `/bin/sh` services in real run cgroups. Where the host does not allow a throwaway server, each of
//! these tests prints `not run:` with its name and the missing prerequisite, and fails instead under
//! `FASTENV_HOST_GRANT=1` (`support/native_start.rs`). The CI lane never starts them
//! (`ci/not-run-in-ci.tsv`).
//!
//! What each case must show. `limits-oom-cpu-pids-and-observed-disk` verifies a memory group OOM, CPU
//! throttling and a pid refusal, each reported by the server with the exit, and observed-disk overshoot:
//! the server is started with the volumes integration, a job writes four times its declared
//! `limits.disk_bytes` into its writable volume, is not refused, and the snapshot reports its use over the
//! bound with an `observed` bound, never a hard one (feature `fastenv-observed-disk-in-snapshot`). The case
//! passes. `recovery-process-mount-pin-and-credential-
//! inventories` holds the live inventories and is not covered only for the inventories after a restart,
//! which this harness cannot make. Neither is ever a pass, and neither may fail.
//!
//! The defeat runs. The server's limit report is stripped from every snapshot, and the limits case fails
//! because no OOM kill was reported. A job told to stay inside its disk bound writes past it, and the
//! case fails naming the report. A job writes past its bound and never ends, and the case fails at its
//! deadline, naming the host's io pressure. The server's disk report is stripped from every snapshot, and the
//! limits case is not covered, naming the unreported disk use. A real process is planted in an exited
//! incarnation's cgroup after the server cleaned it, and the inventory case fails naming it. A job of the
//! inventory case never ends, and the case fails at its deadline. Both inventory failures name the host's
//! io pressure. A mount table line naming an incarnation is found by the mount inventory. Evidence tier: grant evidence from an unprotected developer host, advisory.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

#[path = "support/launcher.rs"]
mod launcher_rule;
#[path = "support/native_start.rs"]
mod native_start;

use fastenv::backend::*;
use fastenv::conformance::native::{NativeHarness, NativeOptions};
use fastenv::conformance::{
    run_profile, Harness, Outcome, Report, Subject, VolumeControl, Workload,
};
use fastenv::recovery::{cgroup_members, mounts_naming};
use fastenv::throwaway::{Integrations, Launcher, Options};
use fastenv::wire_serve::{HostBind, VolumesConfig};

const PROFILE: &str = "native-worker";
const LIMITS: &str = "limits-oom-cpu-pids-and-observed-disk";
const INVENTORIES: &str = "recovery-process-mount-pin-and-credential-inventories";

fn parent() -> PathBuf {
    match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    }
}

fn launcher() -> Launcher {
    launcher_rule::launcher()
}

/// A fresh volume registry for one server.
fn volumes_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let d = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("native-limits-volumes")
    .join(format!(
        "{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn start() -> Option<NativeHarness> {
    let opts = NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations: Integrations {
                host_binds: ["/usr", "/bin", "/lib", "/lib64"]
                    .iter()
                    .filter(|p| Path::new(p).exists())
                    .map(|p| HostBind {
                        source: PathBuf::from(p),
                        target: PathBuf::from(p),
                    })
                    .collect(),
                volumes: Some(VolumesConfig { dir: volumes_dir() }),
                ..Integrations::default()
            },
        },
        workload: Workload::default(),
        client: None,
        authorized_image: None,
    };
    native_start::started(NativeHarness::start(&opts))
}

fn outcome<'a>(r: &'a Report, id: &str) -> &'a Outcome {
    &r.result(id).expect("required by native-worker").outcome
}

fn not_covered_after(r: &Report, id: &str, held: &str, missing: &str) {
    match outcome(r, id) {
        Outcome::NotCovered { reason, .. } => {
            assert!(reason.contains(held), "{id}: {reason}");
            assert!(reason.contains(missing), "{id}: {reason}");
        }
        other => panic!("{id} must hold its checks and stay not covered, got {other:?}"),
    }
}

#[test]
fn the_limits_and_inventory_cases_hold_against_the_native_server_and_name_what_is_not_observable() {
    let Some(h) = start() else { return };
    let report = run_profile(&h, PROFILE);
    for id in [LIMITS, INVENTORIES] {
        println!("{id}: {:?}", outcome(&report, id));
    }
    assert!(report.validate().is_empty(), "{:?}", report.validate());
    match outcome(&report, LIMITS) {
        Outcome::Asserted { assertions } => assert!(*assertions > 0),
        other => panic!("{LIMITS} must pass with observed disk reported, got {other:?}"),
    }
    not_covered_after(
        &report,
        INVENTORIES,
        "the live inventories held against the server",
        "this harness cannot restart its server",
    );
}

// ---- defeat runs -------------------------------------------------------------------------------

/// A harness over the native one whose backend is `B`.
struct Over<'a, B: Backend> {
    inner: &'a NativeHarness,
    backend: B,
}

impl<B: Backend> Harness for Over<'_, B> {
    fn subject(&self) -> Subject {
        self.inner.subject()
    }
    fn backend(&self) -> &dyn Backend {
        &self.backend
    }
    fn method(&self) -> Vec<String> {
        self.inner.method()
    }
    fn workload(&self) -> Workload {
        self.inner.workload()
    }
    fn volumes(&self) -> Option<&dyn VolumeControl> {
        self.inner.volumes()
    }
}

macro_rules! delegate {
    () => {
        fn capabilities(&self) -> Result<Capabilities, BackendError> {
            self.inner.capabilities()
        }
        fn submit(&self, request: &Envelope) -> Result<Operation, BackendError> {
            self.inner.submit(request)
        }
        fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
            self.inner.operation(s, r)
        }
        fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
            self.inner.events(scope, after)
        }
        fn logs(&self, i: &IncarnationId, from: LogCursor) -> Result<LogStream, BackendError> {
            self.inner.logs(i, from)
        }
    };
}

/// The server answers truly, and every note it wrote is dropped on the way to the case.
struct Unreported<'a> {
    inner: &'a dyn Backend,
}

impl Backend for Unreported<'_> {
    delegate!();
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let mut s = self.inner.snapshot(scope)?;
        for v in &mut s.services {
            v.note = None;
        }
        Ok(s)
    }
}

#[test]
fn defeat_an_oom_kill_the_server_does_not_report_fails_the_limits_case() {
    let Some(h) = start() else { return };
    let defeated = Over {
        inner: &h,
        backend: Unreported { inner: h.backend() },
    };
    let report = run_profile(&defeated, PROFILE);
    match outcome(&report, LIMITS) {
        Outcome::Failed { reason } => {
            assert!(reason.contains("no OOM kill was reported"), "{reason}")
        }
        other => panic!("an unreported OOM kill must fail the case, got {other:?}"),
    }
}

/// The server is asked to run another script for every job whose service id starts with `job`, in
/// place of the one the case wrote: a workload that does not do what the case asked of it.
struct IgnoresItsLimit<'a> {
    inner: &'a dyn Backend,
    job: &'static str,
    script: &'static str,
}

impl Backend for IgnoresItsLimit<'_> {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.inner.capabilities()
    }
    fn submit(&self, request: &Envelope) -> Result<Operation, BackendError> {
        let mut request = request.clone();
        if request.scope.service_id.as_str().starts_with(self.job) {
            if let Mutation::Create { spec } = &mut request.body {
                spec.command = vec!["/bin/sh".into(), "-c".into(), self.script.into()];
            }
        }
        self.inner.submit(&request)
    }
    fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        self.inner.operation(s, r)
    }
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        self.inner.snapshot(scope)
    }
    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        self.inner.events(scope, after)
    }
    fn logs(&self, i: &IncarnationId, from: LogCursor) -> Result<LogStream, BackendError> {
        self.inner.logs(i, from)
    }
}

/// The limits case against a server whose disk job `job` runs `script` instead. Returns why it failed.
fn failure_of_a_job_that_ignores_its_limit(
    job: &'static str,
    script: &'static str,
) -> Option<String> {
    let h = start()?;
    let defeated = Over {
        inner: &h,
        backend: IgnoresItsLimit {
            inner: h.backend(),
            job,
            script,
        },
    };
    let report = run_profile(&defeated, PROFILE);
    match outcome(&report, LIMITS) {
        Outcome::Failed { reason } => {
            println!("{LIMITS}: {reason}");
            Some(reason.clone())
        }
        other => panic!("a workload that ignores its disk limit must fail the case, got {other:?}"),
    }
}

#[test]
fn defeat_a_job_that_writes_past_the_bound_it_was_to_stay_inside_fails_the_limits_case() {
    // The case's control job is to write a sixteenth of its 1 MiB bound. It writes four times it.
    let Some(reason) = failure_of_a_job_that_ignores_its_limit(
        "lim-disk-under",
        "head -c 4194304 /dev/zero > /data/fill && sync /data/fill && exit 0",
    ) else {
        return;
    };
    assert!(
        reason.contains("a job inside its observed disk bound was reported"),
        "{reason}"
    );
    assert!(
        reason.contains("host io pressure at the failure"),
        "{reason}"
    );
}

#[test]
fn defeat_a_job_that_writes_past_its_disk_bound_and_never_ends_fails_the_limits_case_in_time() {
    let Some(reason) = failure_of_a_job_that_ignores_its_limit(
        "lim-disk",
        "head -c 4194304 /dev/zero > /data/fill && exec sleep 600",
    ) else {
        return;
    };
    assert!(
        reason.contains("lim-disk-") && reason.contains("did not end within"),
        "{reason}"
    );
    assert!(
        reason.contains("full io pressure") || reason.contains("no io pressure"),
        "{reason}"
    );
    assert!(
        reason.contains("host io pressure at the failure"),
        "{reason}"
    );
}

/// The server answers truly, and every disk report it made is dropped on the way to the case.
struct DiskUnreported<'a> {
    inner: &'a dyn Backend,
}

impl Backend for DiskUnreported<'_> {
    delegate!();
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let mut s = self.inner.snapshot(scope)?;
        for v in &mut s.services {
            v.disk = None;
        }
        Ok(s)
    }
}

#[test]
fn defeat_disk_use_the_server_does_not_report_leaves_the_limits_case_not_covered() {
    let Some(h) = start() else { return };
    let defeated = Over {
        inner: &h,
        backend: DiskUnreported { inner: h.backend() },
    };
    let report = run_profile(&defeated, PROFILE);
    not_covered_after(
        &report,
        LIMITS,
        "memory group OOM, CPU throttling, pid creation refusal verified against the server",
        "the server reports no disk use for incarnation",
    );
}

/// The `disk` field is absent from a snapshot that observed none, so a client built before it reads the
/// same encoding, and a snapshot without it decodes as not observed.
#[test]
fn an_unobserved_disk_use_is_absent_from_the_encoding_and_never_zero() {
    let scope = Scope {
        deployment_id: DeploymentId::parse("d").unwrap(),
        service_id: ServiceId::parse("s").unwrap(),
    };
    let mut v = ServiceView {
        root_pid: None,
        scope,
        generation: None,
        incarnation: None,
        lifecycle: Lifecycle::Exited,
        health: HealthState::Unobserved,
        exit: None,
        note: None,
        disk: None,
    };
    let text = serde_json::to_string(&v).unwrap();
    assert!(!text.contains("disk"), "{text}");
    assert_eq!(serde_json::from_str::<ServiceView>(&text).unwrap(), v);
    v.disk = Some(DiskUsage {
        bound: DiskBound::Observed,
        bytes: 4 << 20,
        inodes: 1,
        limit_bytes: Some(1 << 20),
        over: true,
        final_reading: true,
    });
    let text = serde_json::to_string(&v).unwrap();
    assert!(text.contains(r#""bound":"observed""#), "{text}");
    assert_eq!(serde_json::from_str::<ServiceView>(&text).unwrap(), v);
}

/// After the server reports a leftover-making incarnation ended, a real process is planted in its cgroup:
/// a leftover the server did not reconcile.
struct Leftover<'a> {
    inner: &'a dyn Backend,
    cgroups: PathBuf,
    planted: Mutex<Vec<Child>>,
}

impl Backend for Leftover<'_> {
    delegate!();
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        let s = self.inner.snapshot(scope)?;
        let mut planted = self.planted.lock().unwrap();
        if planted.is_empty() && scope.service_id.as_str().starts_with("inv-left") {
            for v in &s.services {
                let (Some(inc), Lifecycle::Exited) = (&v.incarnation, v.lifecycle) else {
                    continue;
                };
                let dir = self.cgroups.join(format!("inc-{inc}"));
                let _ = std::fs::create_dir(&dir);
                let child = Command::new("sleep")
                    .arg("120")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("spawn the planted process");
                std::fs::write(dir.join("cgroup.procs"), child.id().to_string())
                    .expect("plant the process in the incarnation's cgroup");
                planted.push(child);
            }
        }
        Ok(s)
    }
}

#[test]
fn defeat_a_leftover_process_the_server_did_not_reconcile_fails_the_inventory_case() {
    let Some(h) = start() else { return };
    let defeated = Over {
        inner: &h,
        backend: Leftover {
            inner: h.backend(),
            cgroups: h.server().cgroup().to_path_buf(),
            planted: Mutex::new(Vec::new()),
        },
    };
    let report = run_profile(&defeated, PROFILE);
    let mut planted = std::mem::take(&mut *defeated.backend.planted.lock().unwrap());
    assert_eq!(planted.len(), 1, "one process was planted");
    let pid = planted[0].id();
    for c in &mut planted {
        let _ = c.kill();
        let _ = c.wait();
    }
    match outcome(&report, INVENTORIES) {
        Outcome::Failed { reason } => {
            assert!(
                reason.contains("a leftover process is not reconciled")
                    && reason.contains(&pid.to_string()),
                "{reason}"
            );
            assert!(
                reason.contains("host io pressure at the failure"),
                "{reason}"
            );
        }
        other => panic!("an unreconciled leftover must fail the case, got {other:?}"),
    }
}

#[test]
fn defeat_an_inventory_job_that_never_ends_fails_the_inventory_case_in_time() {
    let Some(h) = start() else { return };
    // The case's second job is to leave a process behind and exit. It never exits.
    let defeated = Over {
        inner: &h,
        backend: IgnoresItsLimit {
            inner: h.backend(),
            job: "inv-left",
            script: "exec sleep 600",
        },
    };
    let report = run_profile(&defeated, PROFILE);
    match outcome(&report, INVENTORIES) {
        Outcome::Failed { reason } => {
            println!("{INVENTORIES}: {reason}");
            assert!(
                reason.contains("inv-left-") && reason.contains("did not end within"),
                "{reason}"
            );
            assert!(
                reason.contains("full io pressure") || reason.contains("no io pressure"),
                "{reason}"
            );
            assert!(
                reason.contains("host io pressure at the failure"),
                "{reason}"
            );
        }
        other => panic!("an inventory job that never ends must fail the case, got {other:?}"),
    }
}

#[test]
fn defeat_a_retained_mount_or_member_is_found_by_the_inventory_readers() {
    let inc = "7f0c3c1e-9a4b-4d2e-8f61-0123456789ab";
    // A host mount table with one line naming the incarnation, in its mount point and in its source.
    let table = format!(
        "22 1 0:21 / /proc rw,nosuid shared:5 - proc proc rw\n\
         901 29 0:77 / /home/u/tmp/ft/fe-1-0/state/{inc}/root rw shared:1 - overlay overlay rw\n\
         902 29 0:78 / /mnt/x rw shared:1 - tmpfs /srv/{inc} rw\n"
    );
    let found = mounts_naming(&table, inc);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(mounts_naming("22 1 0:21 / /proc rw - proc proc rw\n", inc).is_empty());
    assert!(mounts_naming(&table, "").is_empty());

    // A cgroup directory that is gone has no members; one with a member lists it.
    let dir = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!("members-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(cgroup_members(&dir).unwrap(), None);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cgroup.procs"), "41\n42\n").unwrap();
    assert_eq!(cgroup_members(&dir).unwrap(), Some(vec![41, 42]));
    std::fs::remove_dir_all(&dir).unwrap();
}
