//! Unit tests of the task executor. Evidence class: ADVISORY. The executor runs the real `NativeJobs` over
//! `melt_runtime::native_job_fixture::FixtureProvider`, a stateful provider fixture. No container, no fastenv
//! server and no real task image ran (the `real_server_*` rows run a real `fastenv serve`). The customer-journey test (`platform/tests/task_requests.rs`) runs the
//! same pieces behind the Platform binary and its public API.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use melt_runtime::native_job::{JobDefeat, NativeJobs};
use melt_runtime::native_job_fixture::FixtureProvider;

use super::*;
use crate::requests::{SnapshotFile, SnapshotManifest};

const SESSION: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const TENANT: &str = "aaaaaaaa-1111-4111-8111-000000000001";
const SNAP: &str = "cccccccc-1111-4111-8111-000000000003";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn catalog() -> Catalog {
    catalog_with(&"ab".repeat(32))
}

/// The catalog with every task naming the image digest `d` (64 hex characters).
fn catalog_with(d: &str) -> Catalog {
    Catalog::parse(&format!(
        r#"{{"operations": {{
            "ok":   {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","exit","0"],"memory_bytes":268435456,"pids":64,"deadline_secs":30,
                     "egress":["queue-api"]}},
            "bad":  {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","exit","3"],"memory_bytes":268435456,"deadline_secs":30}},
            "hang": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","hang"],"memory_bytes":268435456,"deadline_secs":30}},
            "real": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","hang"],"memory_bytes":268435456,"pids":64,"deadline_secs":30}},
            "real_ok": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/bin/sh","-c","exit 0"],"memory_bytes":268435456,"pids":64,"deadline_secs":30}},
            "real_print": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/bin/sh","-c","echo OUT-task-marker; echo ERR-task-marker >&2; exit 0"],
                     "memory_bytes":268435456,"pids":64,"deadline_secs":30}},
            "real_flood": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/bin/sh","-c","i=0; while [ $i -lt 4000 ]; do echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; i=$((i+1)); done; echo END-flood-marker; exit 0"],
                     "memory_bytes":268435456,"pids":64,"deadline_secs":60}},
            "src":  {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","hang"],"memory_bytes":268435456,"deadline_secs":30,
                     "source_mount":"/workspace"}},
            "real_run_both": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/bin/sh","-c","read l < /workspace/a.txt; echo \"$l\" > /out/result.txt; echo SAW-SOURCE-$l; if echo x > /workspace/new.txt; then echo SOURCE-WRITABLE; else echo SOURCE-READONLY; fi; exit 0"],
                     "memory_bytes":268435456,"pids":64,"deadline_secs":30,
                     "source_mount":"/workspace","output_mount":"/out"}},
            "real_spin": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/bin/sh","-c","while :; do :; done"],
                     "memory_bytes":268435456,"pids":64,"deadline_secs":10}},
            "both": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","write","result.txt","hello-out"],"memory_bytes":268435456,
                     "deadline_secs":30,"source_mount":"/workspace","output_mount":"/out"}},
            "real_both": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/bin/sh","-c","exit 0"],"memory_bytes":268435456,"pids":64,
                     "deadline_secs":30,"source_mount":"/workspace","output_mount":"/out"}},
            "real_over_ceiling": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/bin/sh","-c","exit 0"],"memory_bytes":268435456,"pids":64,"disk_bytes":5368709120,
                     "deadline_secs":30,"source_mount":"/workspace","output_mount":"/out"}},
            "cred": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","hang"],"memory_bytes":268435456,"deadline_secs":30,
                     "credentials_mode":"ccsd-proxy"}}
        }}}}"#
    ))
    .unwrap()
}

struct Env {
    root: PathBuf,
    provider: FixtureProvider,
    clock: Arc<AtomicU64>,
    exec: TaskExecutor,
}

fn executor(
    root: &Path,
    provider: &FixtureProvider,
    clock: &Arc<AtomicU64>,
) -> (TaskExecutor, Arc<NativeJobs>) {
    let jobs = Arc::new(NativeJobs::new(Arc::new(provider.clone()), "tasks", SESSION).unwrap());
    let c = clock.clone();
    let exec = TaskExecutor::new(jobs.clone(), root.to_path_buf(), catalog())
        .with_clock(Arc::new(move || c.load(Ordering::SeqCst)));
    (exec, jobs)
}

fn env(tag: &str) -> (Env, Arc<NativeJobs>) {
    let root = std::env::temp_dir().join(format!(
        "task-exec-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();
    let provider = FixtureProvider::new();
    let clock = Arc::new(AtomicU64::new(1_000));
    let (exec, jobs) = executor(&root, &provider, &clock);
    write_snapshot(&root);
    (
        Env {
            root,
            provider,
            clock,
            exec,
        },
        jobs,
    )
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The retained snapshot `verify_snapshot` checks: one file, a manifest whose digest recomputes.
fn write_snapshot(root: &Path) -> String {
    let body = b"hello\n";
    let file = SnapshotFile {
        path: "a.txt".into(),
        size_bytes: body.len() as u64,
        sha256: hex::encode(Sha256::digest(body)),
        executable: false,
    };
    let tree = "9".repeat(40);
    let mut h = Sha256::new();
    h.update(format!("tree:{tree}\n"));
    h.update(format!(
        "{}:{}:{}\n",
        file.path, file.size_bytes, file.sha256
    ));
    let digest = hex::encode(h.finalize());
    let dir = root.join("snapshots").join(TENANT).join(SNAP);
    fs::create_dir_all(dir.join("files")).unwrap();
    fs::write(dir.join("files/a.txt"), body).unwrap();
    let m = SnapshotManifest {
        snapshot_id: SNAP.into(),
        tenant_id: TENANT.into(),
        project_id: None,
        repository: "app".into(),
        commit_sha: COMMIT.into(),
        tree_sha: tree,
        manifest_digest: digest.clone(),
        pinned_ref: "refs/heads/main".into(),
        size_bytes: body.len() as u64,
        files: vec![file],
    };
    fs::write(dir.join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();
    digest
}

fn op(e: &Env, id: &str, operation: &str) -> Operation {
    let m: SnapshotManifest = serde_json::from_slice(
        &fs::read(
            e.root
                .join("snapshots")
                .join(TENANT)
                .join(SNAP)
                .join("manifest.json"),
        )
        .unwrap(),
    )
    .unwrap();
    Operation {
        operation_id: id.into(),
        dispatch_id: "dddddddd-1111-4111-8111-000000000004".into(),
        request_id: "eeeeeeee-1111-4111-8111-000000000005".into(),
        tenant_id: TENANT.into(),
        project_id: Some("ffffffff-1111-4111-8111-000000000006".into()),
        kind: "task".into(),
        repository: "app".into(),
        commit_sha: COMMIT.into(),
        snapshot_id: SNAP.into(),
        manifest_digest: m.manifest_digest,
        tool_version: "task-tool/1".into(),
        policy_version: "task-policy/1".into(),
        params: json!({ "operation": operation }),
    }
}

fn report(e: &Env, id: &str) -> Report {
    match e.exec.query(id).unwrap() {
        Lookup::Found(r) => *r,
        Lookup::Absent => panic!("the executor holds no {id}"),
    }
}

fn clean(r: &Report) -> bool {
    r.inventory.as_ref().is_some_and(Inventory::is_clean)
}

fn refused(s: Submit) -> (u16, String) {
    match s {
        Submit::Refused { status, detail } => (status, detail),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_task_that_exits_zero_succeeds_with_its_log_and_a_clean_inventory() {
    let (e, _) = env("ok");
    let o = op(&e, "op-1", "ok");
    assert_eq!(e.exec.submit(&o), Submit::Accepted);
    // A repeat of the operation id is accepted and starts nothing.
    assert_eq!(e.exec.submit(&o), Submit::Accepted);
    assert_eq!(
        e.provider.effects(),
        ["create:op-1", "prepare:op-1", "activate:op-1"]
    );
    let r = report(&e, "op-1");
    assert_eq!(r.status, "succeeded");
    assert_eq!(r.tool_version.as_deref(), Some("task-tool/1"));
    assert_eq!(r.policy_version.as_deref(), Some("task-policy/1"));
    assert_eq!(r.commit_sha.as_deref(), Some(COMMIT));
    assert_eq!(
        r.manifest_digest.as_deref(),
        Some(o.manifest_digest.as_str())
    );
    assert!(r.logs.contains("task op-1 exit 0"));
    assert!(clean(&r));
    let names: Vec<_> = r.artifacts.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["task-result.json", "task.log"]);
    let res = base64::engine::general_purpose::STANDARD
        .decode(&r.artifacts[0].content_base64)
        .unwrap();
    let res: Value = serde_json::from_slice(&res).unwrap();
    assert_eq!(res["exit"]["code"], 0);
    assert_eq!(res["output_files"], "unsupported");
    assert_eq!(res["profile"], "native-worker");
    // The terminal report never changes.
    assert_eq!(report(&e, "op-1"), r);
}

#[test]
fn a_nonzero_exit_fails_the_task_with_the_observed_code() {
    let (e, _) = env("bad");
    assert_eq!(e.exec.submit(&op(&e, "op-2", "bad")), Submit::Accepted);
    let r = report(&e, "op-2");
    assert_eq!(r.status, "failed");
    assert_eq!(r.error.as_deref(), Some("task_exit_nonzero: 3"));
    assert!(clean(&r));
}

#[test]
fn the_provider_receives_the_catalog_profile_bounds_and_endpoints_and_nothing_secret() {
    let (e, _) = env("spec");
    e.exec.submit(&op(&e, "op-3", "ok"));
    let w = e.provider.spec_json("op-3").unwrap();
    assert_eq!(w["profile"], "native-worker");
    assert_eq!(w["tier"], "grant");
    assert_eq!(w["credentials"]["mode"], "none");
    assert_eq!(w["network"]["egress"], json!(["queue-api"]));
    assert_eq!(w["network"]["ingress"], json!([]));
    assert_eq!(w["limits"]["wall_clock_secs"], 30);
    assert_eq!(w["limits"]["memory_bytes"], 268_435_456u64);
    assert_eq!(w["limits"]["pids"], 64);
    // The catalog entry omits cpus and disk_bytes, so the documented defaults are sent: a fastenv server
    // refuses a job that declares no bound in any of the four.
    assert_eq!(w["limits"]["cpus"], DEFAULT_TASK_CPUS);
    assert_eq!(w["limits"]["disk_bytes"], DEFAULT_TASK_DISK_BYTES);
    assert_eq!(w["image"]["digest"], format!("sha256:{}", "ab".repeat(32)));
    let env = w["env"].as_object().unwrap();
    assert_eq!(env["PLATFORM_COMMIT_SHA"], COMMIT);
    assert!(
        env.keys().all(|k| k.starts_with("PLATFORM_TASK_")
            || k == "PLATFORM_COMMIT_SHA"
            || k == "PLATFORM_MANIFEST_DIGEST"),
        "no tenant, token or secret reaches the job: {env:?}"
    );
}

#[test]
fn a_task_past_its_deadline_is_stopped_by_its_exact_incarnation_and_fails() {
    let (e, _) = env("deadline");
    assert_eq!(e.exec.submit(&op(&e, "op-4", "hang")), Submit::Accepted);
    let r = report(&e, "op-4");
    assert_eq!(r.status, "running");
    assert!(!clean(&r), "a live child is listed");
    // Within the deadline and its grace nothing is stopped.
    e.clock
        .store(1_000 + 30 + DEADLINE_GRACE_SECS, Ordering::SeqCst);
    assert_eq!(report(&e, "op-4").status, "running");
    assert!(!e.provider.effects().iter().any(|x| x.starts_with("stop:")));
    // Past it, the executor stops the exact incarnation and records the deadline.
    e.clock
        .store(1_000 + 30 + DEADLINE_GRACE_SECS + 1, Ordering::SeqCst);
    let r = report(&e, "op-4");
    assert_eq!(r.status, "failed");
    assert_eq!(r.error.as_deref(), Some("task_deadline_exceeded"));
    assert!(clean(&r));
    assert!(e.provider.live().is_empty(), "no child is left behind");
}

#[test]
fn the_providers_own_deadline_kill_is_reported_as_the_deadline() {
    let (e, _) = env("pdeadline");
    e.exec.submit(&op(&e, "op-5", "hang"));
    e.clock.store(1_000 + 31, Ordering::SeqCst);
    e.provider.expire_deadline("op-5");
    let r = report(&e, "op-5");
    assert_eq!(r.status, "failed");
    assert_eq!(r.error.as_deref(), Some("task_deadline_exceeded"));
    assert!(clean(&r));
}

#[test]
fn a_signal_before_the_deadline_is_not_called_the_deadline() {
    let (e, _) = env("signal");
    e.exec.submit(&op(&e, "op-6", "hang"));
    e.provider.expire_deadline("op-6");
    let r = report(&e, "op-6");
    assert_eq!(r.error.as_deref(), Some("task_killed_by_signal: 9"));
}

#[test]
fn cancel_stops_the_exact_child_and_the_inventory_goes_clean_only_after() {
    let (e, _) = env("cancel");
    e.exec.submit(&op(&e, "op-7", "hang"));
    assert!(e.exec.holds("op-7"));
    e.exec.cancel("op-7").unwrap();
    assert!(e.provider.live().is_empty());
    let r = report(&e, "op-7");
    assert_eq!(r.status, "canceled");
    assert!(clean(&r));
    // A repeat is harmless, and an operation never held is no error.
    e.exec.cancel("op-7").unwrap();
    e.exec.cancel("op-never").unwrap();
    assert!(matches!(e.exec.query("op-never").unwrap(), Lookup::Absent));
}

#[test]
fn defeat_run_a_stop_that_leaves_the_child_is_never_reported_clean() {
    let (e, jobs) = env("defeat-stop");
    e.exec.submit(&op(&e, "op-8", "hang"));
    jobs.set_defeat(JobDefeat::SkipStop);
    e.exec.cancel("op-8").unwrap();
    let r = report(&e, "op-8");
    assert_eq!(r.status, "canceling");
    assert!(
        !clean(&r),
        "a child that survived the stop is listed, so Platform will not end the cancel"
    );
    assert_eq!(e.provider.live(), ["op-8"]);
    // The same through a timeout: the deadline backstop cannot end a child the provider keeps alive.
    let (e, jobs) = env("defeat-timeout");
    e.exec.submit(&op(&e, "op-9", "hang"));
    jobs.set_defeat(JobDefeat::SkipStop);
    e.clock
        .store(1_000 + 30 + DEADLINE_GRACE_SECS + 1, Ordering::SeqCst);
    let r = report(&e, "op-9");
    assert_eq!(r.status, "running");
    assert!(!clean(&r));
}

#[test]
fn defeat_run_a_weakened_profile_is_visible_in_what_the_provider_received() {
    let (e, jobs) = env("defeat-profile");
    jobs.set_defeat(JobDefeat::WeakenProfile);
    e.exec.submit(&op(&e, "op-10", "ok"));
    assert_ne!(
        e.provider.spec_json("op-10").unwrap()["profile"],
        "native-worker",
        "the profile test above fails on this"
    );
}

#[test]
fn an_unknown_operation_a_foreign_param_and_a_wrong_version_are_definite_refusals() {
    let (e, _) = env("refuse");
    let (s, d) = refused(e.exec.submit(&op(&e, "op-11", "no-such-task")));
    assert_eq!((s, d.as_str()), (422, "unknown_task_operation"));
    let mut o = op(&e, "op-12", "ok");
    o.params = json!({"operation": "ok", "image": "evil@sha256:00"});
    assert_eq!(refused(e.exec.submit(&o)).1, "task_params_unknown");
    let mut o = op(&e, "op-13", "ok");
    o.kind = "ci".into();
    assert_eq!(
        refused(e.exec.submit(&o)).1,
        "task_executor_runs_task_requests_only"
    );
    let mut o = op(&e, "op-14", "ok");
    o.tool_version = "task-tool/2".into();
    assert_eq!(refused(e.exec.submit(&o)).1, "task_version_not_supported");
    assert!(e.provider.effects().is_empty());
    assert!(matches!(e.exec.query("op-11").unwrap(), Lookup::Absent));
}

#[test]
fn a_tampered_retained_source_starts_nothing() {
    let (e, _) = env("tamper");
    fs::write(
        e.root
            .join("snapshots")
            .join(TENANT)
            .join(SNAP)
            .join("files/a.txt"),
        b"changed\n",
    )
    .unwrap();
    let (s, d) = refused(e.exec.submit(&op(&e, "op-15", "ok")));
    assert_eq!(s, 422);
    assert!(d.starts_with("retained_source_mismatch"), "{d}");
    assert!(e.provider.effects().is_empty());
}

#[test]
fn what_the_provider_has_not_proven_is_unsupported_and_nothing_starts() {
    let (e, _) = env("unsupported");
    // The source volume: the native server mounts none yet.
    e.provider.refuse_volumes(true);
    let (s, d) = refused(e.exec.submit(&op(&e, "op-16", "src")));
    assert_eq!(s, 422);
    assert!(
        d.contains("task_unsupported_by_provider") && d.contains("job-root-and-volume-mounts"),
        "{d}"
    );
    // A credential mode that needs activation.
    let (_, d) = refused(e.exec.submit(&op(&e, "op-17", "cred")));
    assert!(d.contains("credentials.activation"), "{d}");
    // A profile the provider does not list.
    e.provider.set_profiles(&["native-service"]);
    let (e2, _) = env("unsupported-profile");
    e2.provider.set_profiles(&["native-service"]);
    let (_, d) = refused(e2.exec.submit(&op(&e2, "op-18", "ok")));
    assert!(d.contains("profile"), "{d}");
    assert!(e.provider.effects().is_empty() && e2.provider.effects().is_empty());
    assert!(matches!(e.exec.query("op-16").unwrap(), Lookup::Absent));
}

#[test]
fn a_lost_reply_keeps_the_record_and_a_restart_asks_again_without_starting_twice() {
    let (e, _) = env("recover");
    e.provider.lose_reply_on("activate");
    let o = op(&e, "op-19", "hang");
    assert!(matches!(e.exec.submit(&o), Submit::Unknown { .. }));
    assert!(
        e.exec.holds("op-19"),
        "the intent was durable before the provider was called"
    );
    // The dispatcher's next step asks about the same id and gets a queued, unclean answer, never Absent.
    let r = report(&e, "op-19");
    assert_eq!(r.status, "queued");
    assert!(r.inventory.is_none());
    assert_eq!(
        e.provider
            .effects()
            .iter()
            .filter(|x| x.starts_with("create"))
            .count(),
        1
    );
}

#[test]
fn a_running_task_survives_a_restart_of_the_executor() {
    let (e, _) = env("restart");
    e.exec.submit(&op(&e, "op-20", "hang"));
    // A new executor over the same record directory and the same provider session.
    let (again, _) = executor(&e.root, &e.provider, &e.clock);
    assert_eq!(again.submit(&op(&e, "op-20", "hang")), Submit::Accepted);
    let r = match again.query("op-20").unwrap() {
        Lookup::Found(r) => *r,
        _ => panic!("lost across a restart"),
    };
    assert_eq!(r.status, "running");
    assert_eq!(
        e.provider
            .effects()
            .iter()
            .filter(|x| x.starts_with("create"))
            .count(),
        1
    );
    e.provider.finish("op-20", 0);
    let r = match again.query("op-20").unwrap() {
        Lookup::Found(r) => *r,
        _ => panic!(),
    };
    assert_eq!(r.status, "succeeded");
}

#[test]
fn two_tasks_run_as_separate_provider_services() {
    let (e, _) = env("two");
    e.exec.submit(&op(&e, "op-21", "hang"));
    e.exec.submit(&op(&e, "op-22", "hang"));
    assert_eq!(e.provider.live(), ["op-21", "op-22"]);
    e.exec.cancel("op-21").unwrap();
    assert_eq!(
        e.provider.live(),
        ["op-22"],
        "a cancel reaches its own child only"
    );
}

#[test]
fn the_catalog_refuses_a_tag_an_unknown_field_and_a_missing_bound() {
    let d = "ab".repeat(32);
    let base = |extra: &str, digest: &str| {
        format!(
            r#"{{"operations":{{"t":{{"image_repository":"r","image_digest":"{digest}","profile":"native-worker",
               "command":["/x"],"memory_bytes":1,"deadline_secs":5{extra}}}}}}}"#
        )
    };
    assert!(Catalog::parse(&base("", &format!("sha256:{d}"))).is_ok());
    assert!(Catalog::parse(&base("", "r:latest")).is_err());
    assert!(Catalog::parse(&base(r#","privileged":true"#, &format!("sha256:{d}"))).is_err());
    assert!(Catalog::parse(&base(
        r#","credentials_mode":"root""#,
        &format!("sha256:{d}")
    ))
    .is_err());
    assert!(Catalog::parse(&base(r#","egress":["a b"]"#, &format!("sha256:{d}"))).is_err());
    assert!(Catalog::parse(&base(
        r#","source_mount":"workspace""#,
        &format!("sha256:{d}")
    ))
    .is_err());
}

#[test]
fn every_catalog_task_sends_every_bound_fastenv_requires_and_each_is_overridable() {
    let (e, _) = env("bounds");
    // "bad" declares only memory and the deadline: pids, cpus and disk come from the documented defaults.
    e.exec.submit(&op(&e, "op-20", "bad"));
    let l = &e.provider.spec_json("op-20").unwrap()["limits"];
    assert_eq!(l["memory_bytes"], 268_435_456u64);
    assert_eq!(l["pids"], DEFAULT_TASK_PIDS);
    assert_eq!(l["cpus"], DEFAULT_TASK_CPUS);
    assert_eq!(l["disk_bytes"], DEFAULT_TASK_DISK_BYTES);
    // A task overrides each.
    let d = "ab".repeat(32);
    let c = Catalog::parse(&format!(
        r#"{{"operations":{{"t":{{"image_repository":"r","image_digest":"sha256:{d}","profile":"native-worker",
           "command":["/x"],"memory_bytes":1,"deadline_secs":5,"cpus":2.5,"pids":7,"disk_bytes":4096}}}}}}"#
    ))
    .unwrap();
    let t = &c.operations["t"];
    assert_eq!((t.cpus, t.pids, t.disk_bytes), (2.5, 7, 4096));
    // A zero or negative bound is refused at parse, by name.
    for (field, v) in [
        ("cpus", "0"),
        ("cpus", "-1"),
        ("pids", "0"),
        ("disk_bytes", "0"),
    ] {
        let err = Catalog::parse(&format!(
            r#"{{"operations":{{"t":{{"image_repository":"r","image_digest":"sha256:{d}","profile":"native-worker",
               "command":["/x"],"memory_bytes":1,"deadline_secs":5,"{field}":{v}}}}}}}"#
        ))
        .unwrap_err();
        assert!(err.contains(field) && err.contains("above zero"), "{err}");
    }
}

#[test]
fn a_task_request_unrouted_to_other_kinds_keeps_the_old_executor() {
    struct Other;
    impl Executor for Other {
        fn name(&self) -> &'static str {
            "other"
        }
        fn submit(&self, _: &Operation) -> Submit {
            Submit::Accepted
        }
        fn query(&self, _: &str) -> Result<Lookup, String> {
            Ok(Lookup::Absent)
        }
        fn cancel(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }
    let (e, _) = env("route");
    let (task, _) = executor(&e.root, &e.provider, &e.clock);
    let routed = RoutedTasks {
        task: Arc::new(task),
        other: Some(Arc::new(Other)),
    };
    let mut ci = op_for_route(&e.root, "op-23", "ok");
    ci.kind = "ci".into();
    assert_eq!(routed.submit(&ci), Submit::Accepted);
    assert!(!routed.task.holds("op-23"));
    let t = op_for_route(&e.root, "op-24", "ok");
    assert_eq!(routed.submit(&t), Submit::Accepted);
    assert!(routed.task.holds("op-24"));
    assert!(matches!(routed.query("op-24").unwrap(), Lookup::Found(_)));
    assert!(matches!(routed.query("op-23").unwrap(), Lookup::Absent));
}

fn op_for_route(root: &Path, id: &str, operation: &str) -> Operation {
    let m: SnapshotManifest = serde_json::from_slice(
        &fs::read(
            root.join("snapshots")
                .join(TENANT)
                .join(SNAP)
                .join("manifest.json"),
        )
        .unwrap(),
    )
    .unwrap();
    Operation {
        operation_id: id.into(),
        dispatch_id: "dddddddd-1111-4111-8111-000000000004".into(),
        request_id: "eeeeeeee-1111-4111-8111-000000000005".into(),
        tenant_id: TENANT.into(),
        project_id: Some("ffffffff-1111-4111-8111-000000000006".into()),
        kind: "task".into(),
        repository: "app".into(),
        commit_sha: COMMIT.into(),
        snapshot_id: SNAP.into(),
        manifest_digest: m.manifest_digest,
        tool_version: "task-tool/1".into(),
        policy_version: "task-policy/1".into(),
        params: json!({ "operation": operation }),
    }
}

#[test]
fn the_staged_source_volume_shares_the_snapshot_files_and_keeps_the_executable_bit() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (e, _) = env("stage-link");
    let vols = e.root.join("vols");
    let exec = TaskExecutor::new(
        Arc::new(NativeJobs::new(Arc::new(e.provider.clone()), "tasks", SESSION).unwrap()),
        e.root.clone(),
        catalog(),
    )
    .with_volume_root(vols.clone());
    let files_dir = e
        .root
        .join("snapshots")
        .join(TENANT)
        .join(SNAP)
        .join("files");
    fs::write(files_dir.join("run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(files_dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let file = |p: &str, x: bool| SnapshotFile {
        path: p.into(),
        size_bytes: 0,
        sha256: String::new(),
        executable: x,
    };
    let files = vec![file("a.txt", false), file("run.sh", true)];
    let mut rec: Record = serde_json::from_value(json!({
        "operation_id": "op-stage", "request_id": "r", "tenant_id": TENANT, "project_id": "p",
        "operation": "t", "commit_sha": "c", "manifest_digest": "d", "tool_version": "t",
        "policy_version": "p", "image_digest": "i", "profile": "native-worker",
        "credentials_mode": "none", "egress": [], "deadline_secs": 5, "created_unix": 0,
        "incarnation": null, "started_unix": null, "cancel_requested": false,
        "deadline_stopped": false, "finished": null
    }))
    .unwrap();
    let def: TaskDef = serde_json::from_value(json!({
        "image_repository": "r", "image_digest": "sha256:".to_string() + &"a".repeat(64),
        "profile": "native-worker", "command": ["/x"], "memory_bytes": 1, "deadline_secs": 5,
        "source_mount": "/workspace"
    }))
    .unwrap();
    exec.stage(&mut rec, &def, &files_dir, &files).unwrap();
    let staged = vols.join(rec.source_volume.as_ref().unwrap());
    for name in ["a.txt", "run.sh"] {
        let from = fs::metadata(files_dir.join(name)).unwrap();
        let to = fs::metadata(staged.join(name)).unwrap();
        assert_eq!(from.ino(), to.ino(), "{name} is one copy of the bytes");
    }
    let out = std::process::Command::new(staged.join("run.sh"))
        .status()
        .unwrap();
    assert!(out.success(), "the staged run.sh executes");
}

// ---- the job grant (feature `platform-task-grant-then-run`), fixture tier ----

use std::collections::HashSet;
use std::sync::Mutex as StdMutex;

use melt_runtime::native_job::{JobCapabilities, JobStart};

type Log = Arc<StdMutex<Vec<String>>>;

/// What the real server does with a job's token, in miniature: it carries one job's name, it is refused for any
/// other name, and a revoked token is refused. It logs every request in order, so a test reads what came first.
struct TokenHost {
    job: String,
    inner: Arc<NativeJobs>,
    log: Log,
    revoked: Arc<StdMutex<HashSet<String>>>,
    /// The directory the fixture serves volumes from. At a start the log says which volumes hold files.
    vols: Option<PathBuf>,
}

impl TokenHost {
    fn gate(&self, id: &str, what: &str) -> Result<(), JobError> {
        self.log.lock().unwrap().push(format!("{what}:{id}"));
        let refuse = |reason: &str| JobError::Unsupported {
            field: "token".into(),
            reason: reason.into(),
            missing: None,
        };
        if self.revoked.lock().unwrap().contains(&self.job) {
            return Err(refuse("grant-revoked"));
        }
        if id != self.job {
            return Err(refuse("scope-denied"));
        }
        Ok(())
    }
}

impl JobHost for TokenHost {
    fn capabilities(&self) -> Result<JobCapabilities, JobError> {
        self.inner.capabilities()
    }
    fn start(&self, job: &JobSpec) -> Result<JobStart, JobError> {
        self.gate(&job.id, "start")?;
        if let Some(v) = &self.vols {
            let mut names: Vec<_> = fs::read_dir(v)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| !n.starts_with('.'))
                .collect();
            names.sort();
            for n in names {
                let full = fs::read_dir(v.join(&n)).is_ok_and(|mut d| d.next().is_some());
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("at-start:{n}:{full}"));
            }
        }
        self.inner.start(job)
    }
    fn observe(&self, id: &str) -> Result<JobObservation, JobError> {
        self.gate(id, "observe")?;
        self.inner.observe(id)
    }
    fn logs(&self, incarnation: &str) -> Result<String, JobError> {
        self.inner.logs(incarnation)
    }
    fn stop(&self, id: &str, incarnation: &str, grace_secs: u64) -> Result<(), JobError> {
        self.gate(id, "stop")?;
        self.inner.stop(id, incarnation, grace_secs)
    }
}

struct FakeGrants {
    inner: Arc<NativeJobs>,
    log: Log,
    refuse: StdMutex<Option<String>>,
    revoked: Arc<StdMutex<HashSet<String>>>,
    hosts: StdMutex<HashMap<String, Arc<TokenHost>>>,
    vols: StdMutex<Option<PathBuf>>,
    /// Die (a panic stands for the process) at the host call after this many more have passed.
    crash_on_host_call: StdMutex<Option<u32>>,
}

impl FakeGrants {
    fn new(inner: Arc<NativeJobs>, log: Log) -> Arc<FakeGrants> {
        Arc::new(FakeGrants {
            inner,
            log,
            refuse: StdMutex::new(None),
            revoked: Arc::default(),
            hosts: StdMutex::default(),
            vols: StdMutex::default(),
            crash_on_host_call: StdMutex::default(),
        })
    }
}

impl JobGrants for FakeGrants {
    fn host(
        &self,
        job: &str,
        ttl_secs: u64,
        volumes: &[String],
    ) -> Result<Arc<dyn JobHost>, JobError> {
        {
            let mut c = self
                .crash_on_host_call
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match *c {
                Some(0) => {
                    *c = None;
                    panic!("the worker died at a host call of {job}");
                }
                Some(n) => *c = Some(n - 1),
                None => {}
            }
        }
        let mut hosts = self.hosts.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(h) = hosts.get(job) {
            return Ok(h.clone());
        }
        if let Some(why) = self.refuse.lock().unwrap().clone() {
            self.log.lock().unwrap().push(format!("refused:{job}"));
            return Err(JobError::Failed(format!(
                "task_grant_refused: refused job: {why}"
            )));
        }
        self.log
            .lock()
            .unwrap()
            .push(format!("grant:{job}:{ttl_secs}"));
        if !volumes.is_empty() {
            self.log
                .lock()
                .unwrap()
                .push(format!("grant-volumes:{job}:{}", volumes.join(",")));
        }
        let h = Arc::new(TokenHost {
            job: job.to_string(),
            inner: self.inner.clone(),
            log: self.log.clone(),
            revoked: self.revoked.clone(),
            vols: self.vols.lock().unwrap().clone(),
        });
        hosts.insert(job.to_string(), h.clone());
        Ok(h)
    }
    fn revoke(&self, job: &str) -> Result<(), String> {
        self.log.lock().unwrap().push(format!("revoke:{job}"));
        self.revoked.lock().unwrap().insert(job.to_string());
        Ok(())
    }
}

/// The executor of `root` under grants whose log is `log`.
fn granted(
    root: &Path,
    provider: &FixtureProvider,
    clock: &Arc<AtomicU64>,
    log: &Log,
) -> (TaskExecutor, Arc<FakeGrants>) {
    let jobs = Arc::new(NativeJobs::new(Arc::new(provider.clone()), "tasks", SESSION).unwrap());
    let grants = FakeGrants::new(jobs, log.clone());
    let c = clock.clone();
    let exec = TaskExecutor::granted(grants.clone(), root.to_path_buf(), catalog())
        .with_clock(Arc::new(move || c.load(Ordering::SeqCst)));
    (exec, grants)
}

fn first_index(log: &[String], prefix: &str) -> Option<usize> {
    log.iter().position(|l| l.starts_with(prefix))
}

/// The order the criterion names: the grant for a name is logged before any request for that name.
fn grant_precedes_every_request(log: &[String], job: &str) -> bool {
    let grant = first_index(log, &format!("grant:{job}:"));
    let request = log.iter().position(|l| {
        l.ends_with(&format!(":{job}")) && !l.starts_with("grant") && !l.starts_with("revoke")
    });
    match (grant, request) {
        (Some(g), Some(r)) => g < r,
        _ => false,
    }
}

#[test]
fn the_grant_for_the_exact_job_comes_before_every_request_and_ends_with_the_task() {
    let (e, _) = env("grant-order");
    let log: Log = Arc::default();
    let (exec, _) = granted(&e.root, &e.provider, &e.clock, &log);
    assert_eq!(exec.submit(&op(&e, "op-g1", "ok")), Submit::Accepted);
    let r = match exec.query("op-g1").unwrap() {
        Lookup::Found(r) => *r,
        Lookup::Absent => panic!("held"),
    };
    assert_eq!(r.status, "succeeded");
    let l = log.lock().unwrap().clone();
    // The ttl is the task's deadline, the grace and the slack, so the token ends with the job.
    assert_eq!(
        l[0],
        format!(
            "grant:op-g1:{}",
            30 + DEADLINE_GRACE_SECS + GRANT_SLACK_SECS
        )
    );
    assert!(grant_precedes_every_request(&l, "op-g1"), "{l:?}");
    assert_eq!(
        l.iter().filter(|x| x.starts_with("grant:")).count(),
        1,
        "{l:?}"
    );
    // The grant is revoked once the task has ended, after its last request.
    assert_eq!(l.last().unwrap(), "revoke:op-g1", "{l:?}");
    // Two tasks hold two grants, each naming its own job.
    assert_eq!(exec.submit(&op(&e, "op-g2", "ok")), Submit::Accepted);
    let l = log.lock().unwrap().clone();
    assert!(grant_precedes_every_request(&l, "op-g2"), "{l:?}");
}

#[test]
fn defeat_run_a_shared_token_skips_the_grant_and_the_ordering_test_fails() {
    let (e, jobs) = env("grant-defeat");
    // The old wiring: one shared host, no grant call. Its requests are logged the same way.
    let log: Log = Arc::default();
    let shared = Arc::new(TokenHost {
        job: "op-s1".into(),
        inner: jobs,
        log: log.clone(),
        revoked: Arc::default(),
        vols: None,
    });
    let c = e.clock.clone();
    let exec = TaskExecutor::new(shared, e.root.clone(), catalog())
        .with_clock(Arc::new(move || c.load(Ordering::SeqCst)));
    assert_eq!(exec.submit(&op(&e, "op-s1", "ok")), Submit::Accepted);
    let l = log.lock().unwrap().clone();
    assert!(l.iter().any(|x| x == "start:op-s1"), "{l:?}");
    assert!(
        !grant_precedes_every_request(&l, "op-s1"),
        "with no grant call the ordering check must fail: {l:?}"
    );
}

#[test]
fn a_grant_refusal_fails_the_task_by_name_and_nothing_starts() {
    let (e, _) = env("grant-refused");
    let log: Log = Arc::default();
    let (exec, grants) = granted(&e.root, &e.provider, &e.clock, &log);
    *grants.refuse.lock().unwrap() = Some("job-prefix-mismatch".into());
    // The refusal is the request's failure, as a definite answer. It is not Unknown, so nothing retries it.
    assert_eq!(exec.submit(&op(&e, "op-r1", "ok")), Submit::Accepted);
    let r = match exec.query("op-r1").unwrap() {
        Lookup::Found(r) => *r,
        Lookup::Absent => panic!("held"),
    };
    assert_eq!(r.status, "failed");
    let why = r.error.unwrap();
    assert!(why.contains("task_grant_refused"), "{why}");
    assert!(why.contains("job-prefix-mismatch"), "{why}");
    assert!(clean(&report_of(&exec, "op-r1")));
    assert!(
        e.provider.effects().is_empty(),
        "nothing started: {:?}",
        e.provider.effects()
    );
    let l = log.lock().unwrap().clone();
    assert!(
        l.iter()
            .all(|x| x.starts_with("refused:") || x.starts_with("revoke:")),
        "no request of any kind followed the refusal: {l:?}"
    );
}

fn report_of(exec: &TaskExecutor, id: &str) -> Report {
    match exec.query(id).unwrap() {
        Lookup::Found(r) => *r,
        Lookup::Absent => panic!("held"),
    }
}

#[test]
fn a_restart_between_grant_and_submit_asks_for_the_same_name_and_the_job_starts_once() {
    let (e, _) = env("grant-restart");
    let log: Log = Arc::default();
    let (exec, _) = granted(&e.root, &e.provider, &e.clock, &log);
    e.provider.lose_reply_on("activate");
    assert!(matches!(
        exec.submit(&op(&e, "op-c1", "hang")),
        Submit::Unknown { .. }
    ));
    drop(exec);
    // The worker restarts: a new executor and a new grant holder on the same data directory.
    let (exec2, _) = granted(&e.root, &e.provider, &e.clock, &log);
    assert!(exec2.holds("op-c1"));
    let r = report_of(&exec2, "op-c1");
    assert_ne!(r.status, "failed", "{r:?}");
    let l = log.lock().unwrap().clone();
    let asked: Vec<_> = l.iter().filter(|x| x.starts_with("grant:")).collect();
    assert_eq!(asked.len(), 2, "the restart asks again: {l:?}");
    assert!(asked.iter().all(|x| x.starts_with("grant:op-c1:")), "{l:?}");
    let creates = e
        .provider
        .effects()
        .iter()
        .filter(|x| x.starts_with("create"))
        .count();
    assert_eq!(creates, 1, "{:?}", e.provider.effects());
}

#[test]
fn a_task_that_ends_is_canceled_or_passes_its_deadline_has_its_grant_revoked() {
    // Cancel.
    let (e, _) = env("revoke-cancel");
    let log: Log = Arc::default();
    let (exec, grants) = granted(&e.root, &e.provider, &e.clock, &log);
    exec.submit(&op(&e, "op-v1", "hang"));
    assert!(
        !log.lock().unwrap().iter().any(|x| x.starts_with("revoke:")),
        "a live task keeps its grant"
    );
    exec.cancel("op-v1").unwrap();
    assert_eq!(report_of(&exec, "op-v1").status, "canceled");
    assert_eq!(log.lock().unwrap().last().unwrap(), "revoke:op-v1");
    // The old token is refused afterwards, by name, and so is any request that names another job.
    let host = grants.hosts.lock().unwrap().get("op-v1").unwrap().clone();
    let err = host.observe("op-v1").unwrap_err().to_string();
    assert!(err.contains("grant-revoked"), "{err}");
    let err = host.observe("op-other").unwrap_err().to_string();
    assert!(err.contains("grant-revoked"), "{err}");

    // Deadline.
    let (e, _) = env("revoke-deadline");
    let log: Log = Arc::default();
    let (exec, _) = granted(&e.root, &e.provider, &e.clock, &log);
    exec.submit(&op(&e, "op-v2", "hang"));
    e.clock
        .store(1_000 + 30 + DEADLINE_GRACE_SECS + 1, Ordering::SeqCst);
    let r = report_of(&exec, "op-v2");
    assert_eq!(r.error.as_deref(), Some("task_deadline_exceeded"));
    assert_eq!(log.lock().unwrap().last().unwrap(), "revoke:op-v2");

    // A token for one job is refused for another (the server's scope check, in miniature).
    let (e, _) = env("scope");
    let log: Log = Arc::default();
    let (exec, grants) = granted(&e.root, &e.provider, &e.clock, &log);
    exec.submit(&op(&e, "op-v3", "hang"));
    let host = grants.hosts.lock().unwrap().get("op-v3").unwrap().clone();
    let err = host.observe("op-v4").unwrap_err().to_string();
    assert!(err.contains("scope-denied"), "{err}");
}

// ---- the job grant against the real `fastenv serve`, development host ----

use std::io::Read;
use std::process::{Child, Command, Stdio};

/// The shipped `fastenv` binary, built once.
fn fastenv_bin() -> PathBuf {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let out = Command::new(cargo)
            .args([
                "build",
                "-q",
                "-p",
                "fastenv-cli",
                "--bin",
                "fastenv",
                "--message-format=json",
            ])
            .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .stderr(Stdio::inherit())
            .output()
            .expect("run cargo build for fastenv-cli");
        assert!(out.status.success(), "cargo build -p fastenv-cli failed");
        let stdout = String::from_utf8(out.stdout).unwrap();
        PathBuf::from(
            stdout
                .lines()
                .filter_map(|l| l.split("\"executable\":\"").nth(1))
                .filter_map(|r| r.split('"').next())
                .find(|p| p.ends_with("/fastenv"))
                .expect("cargo reported no fastenv executable"),
        )
    })
    .clone()
}

const PRINCIPAL: &str = "platform-worker";

/// The capture spool bound the helper configures. A task that prints more than this gets a counted gap line.
const CAPTURE_BOUND: u64 = 16 * 1024;

/// The decoded `task.log` artifact of a report.
fn task_log(r: &Report) -> String {
    let a = r
        .artifacts
        .iter()
        .find(|a| a.name == "task.log")
        .unwrap_or_else(|| panic!("no task.log: {r:?}"));
    String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(&a.content_base64)
            .unwrap(),
    )
    .unwrap()
}

/// Run one catalog operation to its end on a real imaged server and answer its report.
fn run_real(
    s: &RealServer,
    tag: &str,
    n: u32,
    operation: &str,
) -> (Env, TaskExecutor, String, Report) {
    let (e, _) = env(tag);
    let grants = Arc::new(s.grants(SESSION, &e.root));
    let exec = TaskExecutor::granted(
        grants,
        e.root.clone(),
        catalog_with(s.served.strip_prefix("sha256:").unwrap()),
    );
    let id = real_job(n);
    assert_eq!(exec.submit(&op(&e, &id, operation)), Submit::Accepted);
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let mut r = report_of(&exec, &id);
    while r.status == "running" && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
        r = report_of(&exec, &id);
    }
    (e, exec, id, r)
}

/// A spawned helper process that is killed and reaped when this guard drops, so a start that fails (a return, a
/// panic, a failed assert) leaves nothing running. `take` defuses it once the process is owned by a `RealServer`.
struct Reaped(Option<Child>);

impl Reaped {
    fn new(c: Child) -> Reaped {
        SPAWNED.with(|s| s.borrow_mut().push(c.id()));
        Reaped(Some(c))
    }
    fn get(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
    fn take(mut self) -> Child {
        self.0.take().unwrap()
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

thread_local! {
    /// The pids `start_with` spawned on this thread, so a test can check by exact pid that a failed start left none.
    static SPAWNED: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A failure forced into `start_with`, for the test that proves each early exit reaps its children.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The operator config is not JSON, so `serve` exits before it opens a socket.
    ServeExits,
    /// The wait for the sockets is over before it starts.
    NoSockets,
    /// The controller is enrolled under a principal the config does not hold.
    EnrollRefused,
}

/// A reserved cgroup root of this one server, under this user's delegated subtree. `fastenv serve` and
/// `fastenv watchdog` default to one shared root, and a server's recovery at open kills the members of any
/// `inc-` child that is not in its own journal, so two servers started at once would kill each other's
/// prepared jobs. Each server therefore gets its own `cgroup_root`, removed when this guard drops.
struct CgroupRoot {
    name: String,
    dir: Option<PathBuf>,
}

impl CgroupRoot {
    fn new(tag: &str) -> CgroupRoot {
        let name = format!(
            "tg-{tag}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        // The delegated subtree is the `user@UID.service` prefix of this process's own cgroup.
        let mine = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let path = mine.trim().rsplit(':').next().unwrap_or("").to_owned();
        let mut dir = PathBuf::from("/sys/fs/cgroup");
        let mut found = false;
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            dir.push(seg);
            if seg.starts_with("user@") && seg.ends_with(".service") {
                found = true;
                break;
            }
        }
        CgroupRoot {
            dir: found.then(|| dir.join(&name)),
            name,
        }
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn remove_tree(dir: &Path) {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    Self::remove_tree(&e.path());
                }
            }
        }
        let _ = fs::remove_dir(dir);
    }
}

impl Drop for CgroupRoot {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            // Only this server's own uniquely named root: kill what is left in it, then remove it.
            let _ = fs::write(dir.join("cgroup.kill"), "1");
            Self::remove_tree(dir);
        }
    }
}

/// A real `fastenv serve --wire-config` with the operator socket and one recorded controller. `None` where this
/// host delegates no cgroup subtree, which the test then names as not run.
struct RealServer {
    child: Child,
    watchdog: Child,
    dir: PathBuf,
    v1: PathBuf,
    operator: PathBuf,
    /// The controller's own token: its recorded grant, which names no job.
    shared: PathBuf,
    /// The authorized registry stand-in, when this server was started with a task image.
    registry: Option<melt_runtime::testregistry::RegistryStandIn>,
    /// The digest the registry serves, and one it does not (both are in the controller's allowed images).
    served: String,
    unserved: String,
    /// Declared last: it drops after the processes are killed.
    _cgroup: CgroupRoot,
}

impl RealServer {
    fn start(tag: &str, job_prefix: &str) -> Option<RealServer> {
        Self::start_with(tag, job_prefix, false, Some(CAPTURE_BOUND))
    }

    /// A real server with the installed launcher and an `images` block over a local authorized registry that
    /// serves one pinned layer (`/bin/sh` and its shared objects, built from this host's files) under `r/t`.
    fn start_imaged(tag: &str, job_prefix: &str) -> Option<RealServer> {
        Self::start_with(tag, job_prefix, true, Some(CAPTURE_BOUND))
    }

    /// As `start_imaged`, with the operator config's `capture` section left out (the defeat run).
    fn start_imaged_without_capture(tag: &str, job_prefix: &str) -> Option<RealServer> {
        Self::start_with(tag, job_prefix, true, None)
    }

    #[allow(clippy::zombie_processes)]
    fn start_with(
        tag: &str,
        job_prefix: &str,
        imaged: bool,
        capture: Option<u64>,
    ) -> Option<RealServer> {
        Self::start_faulty(tag, job_prefix, imaged, capture, Fault::None)
    }

    #[allow(clippy::zombie_processes)]
    fn start_faulty(
        tag: &str,
        job_prefix: &str,
        imaged: bool,
        capture: Option<u64>,
        fault: Fault,
    ) -> Option<RealServer> {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        fs::create_dir_all(&base).unwrap();
        let dir = base.join(format!(
            "tg-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        }
        let cgroup = CgroupRoot::new(tag);
        let unserved = format!("sha256:{}", "ab".repeat(32));
        let mut served = unserved.clone();
        let mut registry = None;
        let mut images = json!(null);
        if imaged {
            // A short directory: a socket address holds 107 bytes.
            let rd = base.join(format!(
                "rg-{}-{}",
                std::process::id(),
                &uuid::Uuid::new_v4().to_string()[..6]
            ));
            fs::create_dir_all(&rd).unwrap();
            let mut reg = melt_runtime::testregistry::RegistryStandIn::start(&rd).unwrap();
            reg.remove_on_drop(rd.clone());
            // The mount points of the staged volumes are in the image: the launcher refuses a mount whose point it lacks.
            let layer = melt_runtime::testregistry::job_root_layer_with(
                &["/bin/sh"],
                &["workspace", "out"],
            )
            .unwrap();
            served = reg.serve("r/t", &layer).unwrap();
            images = json!({
                "cache_dir": dir.join("cache"), "registry_socket": reg.socket(), "policy_revision": 1,
                "principals": {PRINCIPAL: ["r/t"]},
                "max_bytes": 1u64 << 30, "max_files": 100_000, "max_secs": 120,
            });
            registry = Some(reg);
        }
        let cfg = dir.join("operator.json");
        let mut config = json!({
            "state_dir": dir.join("op"),
            "cgroup_root": cgroup.name(),
            "volumes": {"dir": dir.join("volumes")},
            "controllers": {PRINCIPAL: {
                "ops": ["create","prepare","activate","stop","remove","status","operation","capabilities","events","logs"],
                "deployments": ["platform-tasks"],
                "images": [served, unserved],
                "profiles": ["native-worker"],
                "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8_000, "pids": 4_096,
                             "disk_bytes": 1u64 << 40, "wall_clock_secs": 86_400},
                "job_prefix": job_prefix, "job_max_ttl_secs": 3600,
                "volume_prefixes": ["src-", "out-"],
                "volume_max_bytes": 4u64 << 30, "volume_max_inodes": 1_000_000,
            }},
        });
        if imaged {
            config["images"] = images;
        }
        // The capture section: without it the daemon drains and discards a job's output and serves no `logs`.
        if let Some(bound) = capture {
            config["capture"] = json!({"max_raw_bytes": bound});
        }
        if fault == Fault::ServeExits {
            fs::write(&cfg, "not json").unwrap();
        } else {
            fs::write(&cfg, config.to_string()).unwrap();
        }
        // The domain watchdog enforces a job's deadline. Without it the server refuses a job that has one.
        // Each process is guarded right after its spawn: every early exit below kills and reaps it.
        let watchdog = Reaped::new(
            Command::new(fastenv_bin())
                .arg("watchdog")
                .arg("--wire-config")
                .arg(&cfg)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let v1 = dir.join("v1.sock");
        let operator = dir.join("op").join("operator").join("operator.sock");
        let mut child = Reaped::new(
            Command::new(fastenv_bin())
                .arg("serve")
                .arg("--wire-config")
                .arg(&cfg)
                .arg("--wire-socket")
                .arg(&v1)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let wait = if fault == Fault::NoSockets {
            Duration::ZERO
        } else {
            Duration::from_secs(30)
        };
        let until = std::time::Instant::now() + wait;
        while !(operator.exists() && v1.exists()) {
            if let Some(st) = child.get().try_wait().unwrap() {
                let mut err = String::new();
                let _ = child.get().stderr.take().unwrap().read_to_string(&mut err);
                if err.contains("delegated") {
                    melt_runtime::record_skip(
                        env!("CARGO_CRATE_NAME"),
                        &format!("a real fastenv serve needs a delegated cgroup subtree: {err}"),
                    );
                    let _ = fs::remove_dir_all(&dir);
                    return None;
                }
                panic!("fastenv serve exited {st}: {err}");
            }
            assert!(
                std::time::Instant::now() < until,
                "fastenv serve opened no sockets"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(500));
        // This test process is the controller, enrolled by pid through the real verb. Its own token (the
        // controller's recorded grant, which names no job) is what a shared-token Platform would hold.
        let shared = dir.join("shared.token");
        let o = Command::new(fastenv_bin())
            .arg("enroll-controller")
            .arg("--wire-config")
            .arg(&cfg)
            .args([
                "--principal",
                if fault == Fault::EnrollRefused {
                    "not-a-principal"
                } else {
                    PRINCIPAL
                },
            ])
            .args(["--pid", &std::process::id().to_string()])
            .arg("--out")
            .arg(&shared)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        Some(RealServer {
            watchdog: watchdog.take(),
            child: child.take(),
            dir,
            v1,
            operator,
            shared,
            registry,
            served,
            unserved,
            _cgroup: cgroup,
        })
    }

    fn grants(&self, session: &str, data: &Path) -> OperatorGrants {
        OperatorGrants::new(
            &self.v1,
            &self.operator,
            PRINCIPAL,
            "platform-tasks",
            session,
            &data.join("tasks").join("grants"),
        )
    }
}

impl Drop for RealServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = self.watchdog.kill();
        let _ = self.watchdog.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn real_job(n: u32) -> String {
    format!("op-{}", uuid::Uuid::from_u128(n as u128))
}

/// What the real server answers a request for `job` under the token in `token_file`: the refusal text, or `ok`.
fn answer_under(s: &RealServer, token_file: &Path, job: &str) -> String {
    match NativeJobs::connect(&s.v1, token_file, "platform-tasks", SESSION) {
        Err(e) => e,
        Ok(j) => match j.observe(job) {
            Ok(_) => "ok".into(),
            Err(e) => e.to_string(),
        },
    }
}

/// Grants that keep a copy of every token they obtained, so a test can present it after the job ended.
struct Spy {
    inner: OperatorGrants,
    dir: PathBuf,
    copies: StdMutex<Vec<(String, PathBuf)>>,
}

impl JobGrants for Spy {
    fn host(
        &self,
        job: &str,
        ttl_secs: u64,
        volumes: &[String],
    ) -> Result<Arc<dyn JobHost>, JobError> {
        let h = self.inner.host(job, ttl_secs, volumes)?;
        // The executor asks for the host once per step of a running job. Keep the first copy of each job's token.
        let mut copies = self.copies.lock().unwrap();
        if !copies.iter().any(|(j, _)| j == job) {
            let copy = self.dir.join(format!("copy-{job}.token"));
            fs::copy(self.inner.token_file(job), &copy).unwrap();
            copies.push((job.to_string(), copy));
        }
        Ok(h)
    }
    fn revoke(&self, job: &str) -> Result<(), String> {
        self.inner.revoke(job)
    }
}

#[test]
fn real_server_a_task_runs_under_its_own_grant_and_the_grant_is_revoked_at_its_end() {
    let Some(s) = RealServer::start_imaged("own", "op-") else {
        return;
    };
    let (e, _) = env("real-own");
    let spy = Arc::new(Spy {
        inner: s.grants(SESSION, &e.root),
        dir: s.dir.clone(),
        copies: StdMutex::default(),
    });
    // Every task names the digest the authorized registry serves (the one-layer image holding /bin/sh).
    let exec = TaskExecutor::granted(
        spy.clone(),
        e.root.clone(),
        catalog_with(s.served.strip_prefix("sha256:").unwrap()),
    );
    let (a, b) = (real_job(1), real_job(2));
    assert_eq!(exec.submit(&op(&e, &a, "real_ok")), Submit::Accepted);
    let r = report_of(&exec, &a);
    // The catalog job passes the real server's admission of its limits and of its image: the digest is served
    // by the authorized registry stand-in, the installed launcher mounts the pinned tree as the job's root,
    // and `/bin/sh -c "exit 0"` runs in it and completes.
    let why = r.error.clone().unwrap_or_default();
    assert!(
        !why.contains("unbounded-limit") && !why.contains("limits.disk_bytes"),
        "{why}"
    );
    assert!(
        !why.contains("scope-denied")
            && !why.contains("operation-not-granted")
            && !why.contains("task_grant_refused"),
        "{why}"
    );
    assert_eq!(r.status, "succeeded", "{r:?}");
    assert_eq!(r.error, None, "{r:?}");
    assert!(clean(&r), "{r:?}");
    let names: Vec<_> = r.artifacts.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["task-result.json", "task.log"], "{r:?}");
    let res: Value = serde_json::from_slice(
        &base64::engine::general_purpose::STANDARD
            .decode(&r.artifacts[0].content_base64)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(res["exit"]["code"], 0, "{res}");
    assert_eq!(
        res["image_digest"], s.served,
        "the result names the pinned digest: {res}"
    );
    // The registry was asked for exactly that digest, and described it to the server.
    let asked = s.registry.as_ref().unwrap().answered();
    assert!(
        asked
            .iter()
            .any(|a| a.digest == s.served && a.outcome == "described"),
        "{asked:?}"
    );
    // The task ended, so its grant is revoked: the token Platform used is refused afterwards, by name.
    let copies = spy.copies.lock().unwrap().clone();
    assert_eq!(copies.len(), 1, "one grant, for the one job");
    let (job, token) = &copies[0];
    assert_eq!(job, &a);
    let after = answer_under(&s, token, &a);
    assert!(after.contains("grant-revoked"), "{after}");
    assert!(
        !spy.inner.token_file(&a).exists(),
        "the token file is removed"
    );
    // A second task holds its own grant: nothing of the first is reused.
    assert_eq!(exec.submit(&op(&e, &b, "real_ok")), Submit::Accepted);
    let copies = spy.copies.lock().unwrap().clone();
    assert_eq!(copies.len(), 2);
    assert_eq!(copies[1].0, b);
    assert_ne!(
        fs::read_to_string(&copies[0].1).unwrap(),
        fs::read_to_string(&copies[1].1).unwrap()
    );
}

#[test]
fn real_server_a_token_for_one_job_is_refused_for_another_and_revoking_one_leaves_the_other() {
    let Some(s) = RealServer::start("scope", "op-") else {
        return;
    };
    let (e, _) = env("real-scope");
    let grants = s.grants(SESSION, &e.root);
    let (a, b) = (real_job(11), real_job(12));
    grants.host(&a, 100, &[]).unwrap();
    grants.host(&b, 100, &[]).unwrap();
    let (fa, fb) = (grants.token_file(&a), grants.token_file(&b));
    assert_eq!(answer_under(&s, &fa, &a), "ok");
    assert_eq!(answer_under(&s, &fb, &b), "ok");
    // The defeat the criterion names: one token for the other job's name.
    let cross = answer_under(&s, &fa, &b);
    assert!(cross.contains("scope-denied"), "{cross}");
    let cross = answer_under(&s, &fb, &a);
    assert!(cross.contains("scope-denied"), "{cross}");
    // Revoke a. The old token is refused, b's still works, and a second revoke is harmless.
    let copy = s.dir.join("a.copy");
    fs::copy(&fa, &copy).unwrap();
    grants.revoke(&a).unwrap();
    let gone = answer_under(&s, &copy, &a);
    assert!(gone.contains("grant-revoked"), "{gone}");
    assert_eq!(answer_under(&s, &fb, &b), "ok");
    grants.revoke(&a).unwrap();
    // A name the server issued a token for is never issued again, even after revocation.
    let again = s
        .grants("bbbbbbbb-0000-4000-8000-000000000009", &e.root)
        .host(&a, 100, &[]);
    let err = again
        .err()
        .expect("a second grant for a spent name is refused")
        .to_string();
    assert!(
        err.contains("task_grant_refused") && err.contains("job-already-granted"),
        "{err}"
    );
}

#[test]
fn real_server_a_restart_reuses_the_held_token_and_asks_the_operator_once() {
    let Some(s) = RealServer::start("restart", "op-") else {
        return;
    };
    let (e, _) = env("real-restart");
    let a = real_job(21);
    // The first worker is granted and then dies before it submits.
    s.grants(SESSION, &e.root).host(&a, 100, &[]).unwrap();
    // The restarted worker has the same data directory. It does not ask the operator again (the server would
    // refuse a second grant for the name). It uses the token it kept, and that token still names the job.
    let restarted = s.grants(SESSION, &e.root);
    let h = restarted
        .host(&a, 100, &[])
        .expect("the kept token is reused");
    assert!(h.observe(&a).is_ok());
    // A restart that kept no token has no way back to the name: it is refused by name, never re-issued.
    fs::remove_file(restarted.token_file(&a)).unwrap();
    let lost = s
        .grants("bbbbbbbb-0000-4000-8000-00000000000a", &e.root)
        .host(&a, 100, &[]);
    let err = lost
        .err()
        .expect("a lost token is not re-issued")
        .to_string();
    assert!(err.contains("job-already-granted"), "{err}");
}

#[test]
fn real_server_a_grant_refusal_fails_the_task_by_name_and_nothing_starts() {
    // The operator's record allows names that start `zz-` only. Platform's `op-` job is refused by the server.
    let Some(s) = RealServer::start("refuse", "zz-") else {
        return;
    };
    let (e, _) = env("real-refuse");
    let exec = TaskExecutor::granted(
        Arc::new(s.grants(SESSION, &e.root)),
        e.root.clone(),
        catalog(),
    );
    let a = real_job(31);
    assert_eq!(exec.submit(&op(&e, &a, "real")), Submit::Accepted);
    let r = report_of(&exec, &a);
    assert_eq!(r.status, "failed");
    let why = r.error.unwrap();
    assert!(
        why.contains("task_grant_refused") && why.contains("job-prefix-mismatch"),
        "{why}"
    );
    assert!(clean(&report_of(&exec, &a)));
    let res: Value = serde_json::from_slice(
        &base64::engine::general_purpose::STANDARD
            .decode(&report_of(&exec, &a).artifacts[0].content_base64)
            .unwrap(),
    )
    .unwrap();
    assert!(res["incarnation"].is_null(), "no incarnation: {res}");
    assert!(
        !e.root
            .join("tasks")
            .join("grants")
            .join(format!("{a}.token"))
            .exists(),
        "no token was issued"
    );
}

#[test]
fn defeat_run_real_server_a_shared_token_cannot_start_a_task() {
    let Some(s) = RealServer::start("shared", "op-") else {
        return;
    };
    let (e, _) = env("real-shared");
    // The old wiring: the controller's own long-lived token for every job, and no grant call.
    let jobs = NativeJobs::connect(&s.v1, &s.shared, "platform-tasks", SESSION).unwrap();
    let exec = TaskExecutor::new(Arc::new(jobs), e.root.clone(), catalog());
    let a = real_job(41);
    let out = exec.submit(&op(&e, &a, "real"));
    let why = format!(
        "{out:?} {:?}",
        exec.query(&a).ok().map(|l| match l {
            Lookup::Found(r) => r.error.unwrap_or_default(),
            Lookup::Absent => String::new(),
        })
    );
    assert!(
        why.contains("scope-denied") || why.contains("not-granted"),
        "the server must refuse the job a shared token names: {why}"
    );
    assert!(
        !why.contains("limits.disk_bytes"),
        "the shared token must not reach admission: {why}"
    );
}

/// A spec shaped as `job_spec` builds it for the "real_ok" task, with `disk` as given.
fn real_spec(id: &str, disk: Option<u64>) -> JobSpec {
    JobSpec {
        id: id.to_string(),
        image_repository: "r/t".into(),
        image_digest: format!("sha256:{}", "ab".repeat(32)),
        command: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
        env: BTreeMap::new(),
        profile: "native-worker".into(),
        credentials_mode: "none".into(),
        egress: vec![],
        memory_bytes: 268_435_456,
        cpus: Some(DEFAULT_TASK_CPUS),
        pids: Some(DEFAULT_TASK_PIDS),
        disk_bytes: disk,
        wall_clock_secs: 30,
        source_mount: None,
        output_mount: None,
        broker_mount: None,
        image_user: None,
    }
}

#[test]
fn defeat_run_real_server_a_digest_the_registry_does_not_serve_is_refused_by_name_and_starts_nothing(
) {
    let Some(s) = RealServer::start_imaged("noimg", "op-") else {
        return;
    };
    let (e, _) = env("real-noimg");
    let spy = Arc::new(Spy {
        inner: s.grants(SESSION, &e.root),
        dir: s.dir.clone(),
        copies: StdMutex::default(),
    });
    // The digest is one the controller may use (it is in its allowed images) but the registry does not serve.
    let exec = TaskExecutor::granted(
        spy.clone(),
        e.root.clone(),
        catalog_with(s.unserved.strip_prefix("sha256:").unwrap()),
    );
    let a = real_job(61);
    // The server's image admission refuses the digest by name, before any code runs: the submit is refused
    // and no task result with an exit exists.
    match exec.submit(&op(&e, &a, "real_ok")) {
        Submit::Refused { detail, .. } => assert!(
            detail.contains("image: not-found") && detail.contains("image-admission"),
            "{detail}"
        ),
        other => panic!("an unserved digest must be refused by name: {other:?}"),
    }
    let asked = s.registry.as_ref().unwrap().answered();
    assert!(
        asked
            .iter()
            .any(|x| x.digest == s.unserved && x.outcome != "described"),
        "the registry refused the digest: {asked:?}"
    );
    assert!(
        !asked.iter().any(|x| x.outcome == "described"),
        "the registry described nothing: {asked:?}"
    );
    // Whatever grant the attempt took is revoked.
    for (job, token) in spy.copies.lock().unwrap().clone() {
        let after = answer_under(&s, &token, &job);
        assert!(after.contains("grant-revoked"), "{after}");
    }
}

#[test]
fn defeat_run_real_server_a_spec_with_an_unbounded_limit_is_refused_by_name() {
    let Some(s) = RealServer::start("unbounded", "op-") else {
        return;
    };
    let (e, _) = env("real-unbounded");
    let grants = s.grants(SESSION, &e.root);
    // The defeat: the old catalog's spec, with no disk bound. The real server refuses it by name.
    let a = real_job(51);
    let err = grants
        .host(&a, 100, &[])
        .unwrap()
        .start(&real_spec(&a, None))
        .expect_err("an unbounded spec is refused")
        .to_string();
    assert!(
        err.contains("limits.disk_bytes") && err.contains("unbounded-limit"),
        "{err}"
    );
    // The same spec with the bound the catalog now sends is admitted.
    let b = real_job(52);
    let started = grants
        .host(&b, 100, &[])
        .unwrap()
        .start(&real_spec(&b, Some(DEFAULT_TASK_DISK_BYTES)));
    assert!(started.is_ok(), "{started:?}");
}

// ---- staged volumes under the operator's registry (feature `platform-task-register-staged-volumes`) ----
//
// Fixture tier. `FixtureRegistry` is the operator's registry in miniature, with the rules `Volumes` has that
// matter here: `register` makes the data directory and fails if it is already there (so a caller that populated
// first is refused), an identical shared read-only record is accepted again and made no second time, `unregister`
// removes the data and refuses an unknown volume. It logs every call in order, in the log the grants write to.

struct FixtureRegistry {
    dir: PathBuf,
    log: Log,
    live: StdMutex<HashMap<String, bool>>,
    /// Refuse a registration of an id that starts with this prefix, naming `reason`.
    refuse_prefix: StdMutex<Option<(String, String)>>,
    /// Answer unavailable for the next call whose log line starts with this, before it does anything.
    unavailable_on: StdMutex<Option<String>>,
    /// Do the call and then answer unavailable (a lost reply): the log line starts with this.
    lose_reply_on: StdMutex<Option<String>>,
    /// Die (a panic stands for the process) before the call whose log line starts with this.
    crash_on: StdMutex<Option<String>>,
    /// Refuse every unregister `attached`.
    attached: StdMutex<bool>,
}

impl FixtureRegistry {
    fn new(dir: &Path, log: &Log) -> Arc<FixtureRegistry> {
        fs::create_dir_all(dir).unwrap();
        Arc::new(FixtureRegistry {
            dir: dir.to_path_buf(),
            log: log.clone(),
            live: StdMutex::default(),
            refuse_prefix: StdMutex::default(),
            unavailable_on: StdMutex::default(),
            lose_reply_on: StdMutex::default(),
            crash_on: StdMutex::default(),
            attached: StdMutex::default(),
        })
    }

    fn live_ids(&self) -> Vec<String> {
        let mut v: Vec<_> = self.live.lock().unwrap().keys().cloned().collect();
        v.sort();
        v
    }

    fn calls(&self, prefix: &str) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with(prefix))
            .cloned()
            .collect()
    }

    fn gate(&self, line: &str) -> Result<(), GrantError> {
        if self
            .crash_on
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|p| line.starts_with(p.as_str()))
        {
            self.crash_on.lock().unwrap().take();
            panic!("the worker died before {line}");
        }
        let mut u = self.unavailable_on.lock().unwrap();
        if u.as_ref().is_some_and(|p| line.starts_with(p.as_str())) {
            u.take();
            return Err(GrantError::Unavailable("operator socket: gone".into()));
        }
        Ok(())
    }

    fn lost(&self, line: &str) -> Result<(), GrantError> {
        let mut u = self.lose_reply_on.lock().unwrap();
        if u.as_ref().is_some_and(|p| line.starts_with(p.as_str())) {
            u.take();
            return Err(GrantError::Unavailable(
                "operator socket: reply lost".into(),
            ));
        }
        Ok(())
    }
}

impl VolumeRegistry for FixtureRegistry {
    fn register(
        &self,
        id: &str,
        service: &str,
        shared: bool,
        bytes: u64,
        inodes: u64,
    ) -> Result<Registered, GrantError> {
        let line = format!("register:{id}:{service}:{shared}:{bytes}:{inodes}");
        self.gate(&line)?;
        self.log.lock().unwrap().push(line.clone());
        if let Some((p, why)) = self.refuse_prefix.lock().unwrap().clone() {
            if id.starts_with(&p) {
                return Err(GrantError::Refused(format!("refused volume: {why}")));
            }
        }
        let data = self.dir.join(id);
        let mut live = self.live.lock().unwrap();
        if let Some(was_shared) = live.get(id) {
            // The registry's rule: an identical shared read-only record is the same registration again.
            if *was_shared && shared {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("registered-again:{id}"));
                drop(live);
                self.lost(&line)?;
                return Ok(Registered {
                    data_dir: data,
                    created: false,
                });
            }
            return Err(GrantError::Refused("refused volume: already-exists".into()));
        }
        // `Volumes::create` makes the directory with `create_dir`, so one that is already there fails.
        fs::create_dir(&data)
            .map_err(|e| GrantError::Refused(format!("refused volume: data directory: {e}")))?;
        live.insert(id.to_string(), shared);
        drop(live);
        self.lost(&line)?;
        Ok(Registered {
            data_dir: data,
            created: true,
        })
    }

    fn unregister(&self, id: &str) -> Result<(), GrantError> {
        let line = format!("unregister:{id}");
        self.gate(&line)?;
        // What the data holds when it is removed: a caller that unregisters before it collects loses these.
        let files = fs::read_dir(self.dir.join(id))
            .map(|d| d.flatten().count())
            .unwrap_or(0);
        self.log
            .lock()
            .unwrap()
            .push(format!("{line}:files={files}"));
        if *self.attached.lock().unwrap() {
            return Err(GrantError::Refused("refused volume: attached".into()));
        }
        if self.live.lock().unwrap().remove(id).is_none() {
            return Err(GrantError::Refused("refused volume: unknown-volume".into()));
        }
        let _ = fs::remove_dir_all(self.dir.join(id));
        self.lost(&line)?;
        Ok(())
    }
}

/// A fixture environment where every volume lives in the registry's directory and the provider serves from it.
struct Staged {
    e: Env,
    log: Log,
    reg: Arc<FixtureRegistry>,
    grants: Arc<FakeGrants>,
    vols: PathBuf,
}

fn staged(tag: &str) -> Staged {
    let (e, _) = env(tag);
    let vols = e.root.join("registry-data");
    let log: Log = Arc::default();
    let reg = FixtureRegistry::new(&vols, &log);
    e.provider.set_volume_root(&vols);
    let jobs = Arc::new(NativeJobs::new(Arc::new(e.provider.clone()), "tasks", SESSION).unwrap());
    let grants = FakeGrants::new(jobs, log.clone());
    *grants.vols.lock().unwrap() = Some(vols.clone());
    Staged {
        e,
        log,
        reg,
        grants,
        vols,
    }
}

impl Staged {
    /// An executor over this root, as a restarted worker builds one: the same record directory, the same
    /// registry, the same provider.
    fn exec(&self) -> TaskExecutor {
        let c = self.e.clock.clone();
        TaskExecutor::granted(self.grants.clone(), self.e.root.clone(), catalog())
            .with_volume_root(self.vols.clone())
            .with_volume_registry(self.reg.clone())
            .with_clock(Arc::new(move || c.load(Ordering::SeqCst)))
    }

    fn lines(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn registered(&self, id: &str) -> usize {
        self.lines()
            .iter()
            .filter(|l| l.starts_with(&format!("register:{id}")))
            .count()
    }

    fn op_in(&self, id: &str, operation: &str, project: &str) -> Operation {
        let mut o = op(&self.e, id, operation);
        o.project_id = Some(project.into());
        o
    }
}

const P1: &str = "ffffffff-1111-4111-8111-000000000006";
const P2: &str = "ffffffff-2222-4111-8111-000000000007";

fn artifact_text(r: &Report, name: &str) -> Option<String> {
    r.artifacts.iter().find(|a| a.name == name).map(|a| {
        String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(&a.content_base64)
                .unwrap(),
        )
        .unwrap()
    })
}

fn position(l: &[String], prefix: &str) -> usize {
    l.iter()
        .position(|x| x.starts_with(prefix))
        .unwrap_or_else(|| panic!("no {prefix:?} in {l:?}"))
}

#[test]
fn staged_volumes_are_registered_then_populated_then_dispatched_then_collected_then_unregistered() {
    let st = staged("vol-order");
    let exec = st.exec();
    let (a, b) = ("op-va1", "op-vb1");
    assert_eq!(exec.submit(&st.op_in(a, "both", P1)), Submit::Accepted);
    let ra = report_of(&exec, a);
    assert_eq!(ra.status, "succeeded", "{ra:?}");
    assert_eq!(
        artifact_text(&ra, "output.result.txt").as_deref(),
        Some("hello-out"),
        "the output is collected as an artifact"
    );
    assert!(clean(&ra));
    let l = st.lines();
    let src = |l: &[String]| {
        l.iter()
            .find_map(|x| {
                x.strip_prefix("register:")
                    .filter(|r| r.starts_with("src-"))
            })
            .map(|r| r.split(':').next().unwrap().to_string())
            .unwrap()
    };
    let src_a = src(&l);
    let out_a = format!("out-{a}");
    // Register (the data directory did not exist, or the registry would have refused), then the grant that
    // names both volumes, then the start with the source already holding its files, then the unregister of the
    // output after the output was collected (it held its file when it went), then the source, then the grant ends.
    let p = |s: &str| position(&l, s);
    assert!(
        p(&format!("register:{src_a}")) < p(&format!("register:{out_a}")),
        "{l:?}"
    );
    assert!(p(&format!("register:{out_a}")) < p("grant:op-va1"), "{l:?}");
    assert_eq!(
        l[p("grant-volumes:")],
        format!("grant-volumes:{a}:{src_a},{out_a}"),
        "the token names exactly these volumes"
    );
    assert!(p("grant-volumes:") < p("at-start:"), "{l:?}");
    assert!(
        l.contains(&format!("at-start:{src_a}:true")),
        "populated before dispatch: {l:?}"
    );
    // The probe runs inside the provider's start call, right after the request is logged: the files were there.
    assert_eq!(p("at-start:"), p("start:op-va1") + 1, "{l:?}");
    assert!(
        l.contains(&format!("unregister:{out_a}:files=1")),
        "collected first: {l:?}"
    );
    assert!(p("start:") < p(&format!("unregister:{out_a}")), "{l:?}");
    assert!(
        p(&format!("unregister:{out_a}")) < p(&format!("unregister:{src_a}")),
        "{l:?}"
    );
    assert_eq!(l.last().unwrap(), &format!("revoke:{a}"), "{l:?}");
    // The source is shared read-only and owned by the source scope. The output is writable and the job's own.
    assert!(
        l.iter()
            .any(|x| x.starts_with(&format!("register:{src_a}:{SOURCE_SERVICE}:true:"))),
        "{l:?}"
    );
    assert!(
        l.iter()
            .any(|x| x.starts_with(&format!("register:{out_a}:{a}:false:"))),
        "{l:?}"
    );
    // The output's budget is the catalog's disk bound.
    assert!(
        l.iter().any(|x| x.starts_with(&format!(
            "register:{out_a}:{a}:false:{DEFAULT_TASK_DISK_BYTES}:"
        ))),
        "{l:?}"
    );
    assert!(
        st.reg.live_ids().is_empty(),
        "no volume is left: {:?}",
        st.reg.live_ids()
    );
    assert_eq!(fs::read_dir(&st.vols).unwrap().flatten().count(), 0);
    // A second project's task has its own source volume. Neither project's source is the other's.
    assert_eq!(exec.submit(&st.op_in(b, "both", P2)), Submit::Accepted);
    assert_eq!(report_of(&exec, b).status, "succeeded");
    let sources: Vec<_> = st
        .reg
        .calls("register:src-")
        .iter()
        .map(|x| x.split(':').nth(1).unwrap().to_string())
        .collect();
    assert_eq!(sources.len(), 2);
    assert_ne!(sources[0], sources[1], "one source per project");
    assert!(st.reg.live_ids().is_empty());
}

#[test]
fn the_shared_source_volume_survives_while_a_second_operation_holds_it() {
    let st = staged("vol-shared");
    let exec = st.exec();
    // Two live tasks of one project and one pinned source. The second registers the same source again: the
    // registry accepts an identical shared read-only record and makes nothing.
    assert_eq!(
        exec.submit(&st.op_in("op-vs1", "src", P1)),
        Submit::Accepted
    );
    assert_eq!(
        exec.submit(&st.op_in("op-vs2", "src", P1)),
        Submit::Accepted
    );
    let l = st.lines();
    assert_eq!(st.reg.calls("register:src-").len(), 2, "{l:?}");
    assert_eq!(st.reg.calls("registered-again:src-").len(), 1, "{l:?}");
    let src = st
        .reg
        .live_ids()
        .into_iter()
        .find(|i| i.starts_with("src-"))
        .unwrap();
    // The first ends. Its output (none here) and its hold go, and the source stays for the second.
    exec.cancel("op-vs1").unwrap();
    assert_eq!(report_of(&exec, "op-vs1").status, "canceled");
    assert!(
        st.reg.live_ids().contains(&src),
        "the second operation still reads it"
    );
    assert!(
        st.reg.calls(&format!("unregister:{src}")).is_empty(),
        "{:?}",
        st.lines()
    );
    assert!(
        fs::read_dir(st.vols.join(&src)).unwrap().next().is_some(),
        "its files are still there for the second task"
    );
    // The second ends. Nothing else holds the source, so it goes.
    exec.cancel("op-vs2").unwrap();
    assert_eq!(report_of(&exec, "op-vs2").status, "canceled");
    assert_eq!(
        st.reg.calls(&format!("unregister:{src}")).len(),
        1,
        "{:?}",
        st.lines()
    );
    assert!(st.reg.live_ids().is_empty());
    // A finished record that is read again changes nothing.
    assert_eq!(report_of(&exec, "op-vs2").status, "canceled");
    assert_eq!(st.reg.calls("unregister:").len(), 1, "{:?}", st.lines());
}

#[test]
fn a_refused_registration_fails_the_request_by_name_and_nothing_starts() {
    let st = staged("vol-refused");
    let exec = st.exec();
    // The output is refused after the source was registered: the source is given back, nothing starts.
    *st.reg.refuse_prefix.lock().unwrap() =
        Some(("out-".into(), "volume-bytes-above-ceiling".into()));
    let (status, why) = refused(exec.submit(&st.op_in("op-vr1", "both", P1)));
    assert_eq!(status, 422);
    assert!(why.contains("task_volume_refused"), "{why}");
    assert!(why.contains("volume-bytes-above-ceiling"), "{why}");
    assert!(
        st.e.provider.effects().is_empty(),
        "{:?}",
        st.e.provider.effects()
    );
    assert!(
        !exec.holds("op-vr1"),
        "no record is kept for a request that was refused"
    );
    assert!(
        st.reg.live_ids().is_empty(),
        "the source it registered went back: {:?}",
        st.reg.live_ids()
    );
    assert_eq!(fs::read_dir(&st.vols).unwrap().flatten().count(), 0);
    let l = st.lines();
    assert!(
        l.iter()
            .all(|x| !x.starts_with("grant:") && !x.starts_with("start:")),
        "no grant and no start followed the refusal: {l:?}"
    );
    // A refused source registration refuses before anything else is made.
    *st.reg.refuse_prefix.lock().unwrap() = Some(("src-".into(), "volume-prefix-mismatch".into()));
    let (_, why) = refused(exec.submit(&st.op_in("op-vr2", "both", P1)));
    assert!(why.contains("volume-prefix-mismatch"), "{why}");
    assert!(st.reg.live_ids().is_empty());
    assert!(
        st.reg.calls("register:out-").len() == 1,
        "the output of the first request only: {:?}",
        st.lines()
    );
}

#[test]
fn defeat_run_populating_before_registering_is_refused_by_the_registry() {
    // The order the old code had: the directory first. The registry's `create` fails when it exists.
    let st = staged("vol-defeat-order");
    fs::create_dir(st.vols.join("out-op-vd1")).unwrap();
    let exec = st.exec();
    let (_, why) = refused(exec.submit(&st.op_in("op-vd1", "both", P1)));
    assert!(
        why.contains("task_volume_refused") || why.contains("already-exists"),
        "{why}"
    );
    assert!(why.contains("data directory"), "{why}");
}

#[test]
fn a_restart_at_each_step_registers_once_leaks_nothing_and_loses_no_artifact() {
    // Where the worker dies. Each restart builds a new executor over the same record directory, registry and
    // provider, and the task is driven to its end. `reg:<call prefix>` dies in front of that registry call, and
    // `host:<n>` dies at the provider call after n have passed (0 is the grant before the start, 1 is the first
    // look after the start).
    let points: [(&str, &str); 5] = [
        ("before the first registration", "reg:register:src-"),
        ("between the two registrations", "reg:register:out-"),
        ("registered, not yet dispatched", "host:0"),
        ("dispatched, not yet observed", "host:1"),
        ("collected, not yet unregistered", "reg:unregister:out-"),
    ];
    for (n, (what, point)) in points.into_iter().enumerate() {
        let st = staged(&format!("vol-crash-{n}"));
        let id = format!("op-vc{n}");
        let exec = st.exec();
        match point.split_once(':').unwrap() {
            ("reg", call) => *st.reg.crash_on.lock().unwrap() = Some(call.to_string()),
            (_, k) => *st.grants.crash_on_host_call.lock().unwrap() = Some(k.parse().unwrap()),
        }
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let s = exec.submit(&st.op_in(&id, "both", P1));
            // Dying at a look or in the unregister happens on the lookup that follows the submit.
            let _ = exec.query(&id);
            s
        }));
        assert!(died.is_err(), "{what}: the worker must have died");
        drop(exec);
        // The restarted worker. Its grant holder is new too.
        let exec = st.exec();
        assert!(exec.holds(&id), "{what}: the intent was durable");
        let mut r = report_of(&exec, &id);
        for _ in 0..4 {
            if r.status == "succeeded" {
                break;
            }
            r = report_of(&exec, &id);
        }
        assert_eq!(r.status, "succeeded", "{what}: {r:?}");
        assert_eq!(
            artifact_text(&r, "output.result.txt").as_deref(),
            Some("hello-out"),
            "{what}: no artifact was lost"
        );
        let l = st.lines();
        // Exactly one registration of each volume, one dispatch, one unregister of each.
        let src = st.reg.calls("register:src-")[0]
            .split(':')
            .nth(1)
            .unwrap()
            .to_string();
        let out = format!("out-{id}");
        assert_eq!(st.registered(&src), 1, "{what}: {l:?}");
        assert_eq!(st.registered(&out), 1, "{what}: {l:?}");
        assert_eq!(
            st.e.provider
                .effects()
                .iter()
                .filter(|x| x.starts_with("create"))
                .count(),
            1,
            "{what}: {:?}",
            st.e.provider.effects()
        );
        for v in [&src, &out] {
            assert_eq!(
                l.iter()
                    .filter(|x| x.starts_with(&format!("unregister:{v}:")))
                    .count(),
                1,
                "{what}: {l:?}"
            );
        }
        assert!(
            st.reg.live_ids().is_empty(),
            "{what}: leaked {:?}",
            st.reg.live_ids()
        );
        assert_eq!(
            fs::read_dir(&st.vols).unwrap().flatten().count(),
            0,
            "{what}"
        );
        assert_eq!(
            l.iter().filter(|x| x.starts_with("revoke:")).count(),
            1,
            "{what}: {l:?}"
        );
    }
}

#[test]
fn a_lost_registration_reply_is_found_already_made_and_leaks_nothing() {
    // The registry made the output and the reply never came, and giving it back failed too. The record keeps
    // what it owes, and the next lookup finds the output already made, goes on and finishes.
    let st = staged("vol-lost-reply");
    let exec = st.exec();
    *st.reg.lose_reply_on.lock().unwrap() = Some("register:out-".into());
    *st.reg.unavailable_on.lock().unwrap() = Some("unregister:".into());
    assert!(matches!(
        exec.submit(&st.op_in("op-vl1", "both", P1)),
        Submit::Unknown { .. }
    ));
    assert!(
        exec.holds("op-vl1"),
        "the volumes are owed, so the record stays"
    );
    assert!(st.reg.live_ids().iter().any(|i| i.starts_with("out-")));
    let mut r = report_of(&exec, "op-vl1");
    for _ in 0..4 {
        if r.status == "succeeded" {
            break;
        }
        r = report_of(&exec, "op-vl1");
    }
    assert_eq!(r.status, "succeeded", "{r:?}");
    assert_eq!(
        artifact_text(&r, "output.result.txt").as_deref(),
        Some("hello-out")
    );
    assert_eq!(
        st.registered("out-op-vl1"),
        2,
        "the retry found it made: {:?}",
        st.lines()
    );
    assert!(st.reg.live_ids().is_empty(), "{:?}", st.lines());
    assert_eq!(fs::read_dir(&st.vols).unwrap().flatten().count(), 0);
}

#[test]
fn an_unregister_that_cannot_be_sent_is_tried_again_by_the_next_lookup() {
    let st = staged("vol-unregister-later");
    let exec = st.exec();
    *st.reg.unavailable_on.lock().unwrap() = Some("unregister:out-".into());
    assert_eq!(
        exec.submit(&st.op_in("op-vu1", "both", P1)),
        Submit::Accepted
    );
    let r = report_of(&exec, "op-vu1");
    // The task finished. Its output is in the report. The output volume is still registered.
    assert_eq!(r.status, "succeeded", "{r:?}");
    assert_eq!(
        artifact_text(&r, "output.result.txt").as_deref(),
        Some("hello-out")
    );
    assert!(
        st.reg.live_ids().iter().any(|i| i.starts_with("out-")),
        "{:?}",
        st.reg.live_ids()
    );
    assert!(
        !st.lines().iter().any(|l| l.starts_with("revoke:")),
        "the grant is kept while a volume is owed: {:?}",
        st.lines()
    );
    // The next lookup gives it back and ends the grant, and the report is the same.
    let again = report_of(&exec, "op-vu1");
    assert_eq!(again.artifacts.len(), r.artifacts.len());
    assert!(st.reg.live_ids().is_empty(), "{:?}", st.lines());
    assert_eq!(st.lines().last().unwrap(), "revoke:op-vu1");
}

#[test]
fn a_volume_still_attached_is_not_deleted_and_stays_pending() {
    let st = staged("vol-attached");
    let exec = st.exec();
    *st.reg.attached.lock().unwrap() = true;
    assert_eq!(
        exec.submit(&st.op_in("op-vt1", "both", P1)),
        Submit::Accepted
    );
    let r = report_of(&exec, "op-vt1");
    assert_eq!(r.status, "succeeded", "{r:?}");
    assert_eq!(
        st.reg.live_ids().len(),
        2,
        "refused attached: nothing was removed"
    );
    assert!(
        st.vols.join("out-op-vt1").join("result.txt").exists(),
        "the data is intact"
    );
    *st.reg.attached.lock().unwrap() = false;
    let _ = report_of(&exec, "op-vt1");
    assert!(st.reg.live_ids().is_empty());
}

#[test]
fn defeat_run_unregistering_before_collecting_loses_the_artifact() {
    let st = staged("vol-defeat-collect");
    let exec = st
        .exec()
        .with_test_defeat(TestDefeat::UnregisterBeforeCollect);
    assert_eq!(
        exec.submit(&st.op_in("op-vf1", "both", P1)),
        Submit::Accepted
    );
    let r = report_of(&exec, "op-vf1");
    assert!(
        artifact_text(&r, "output.result.txt").is_none(),
        "the unregister removed the file before it was read: {r:?}"
    );
    assert_eq!(r.status, "failed", "{r:?}");
    assert!(
        r.error
            .clone()
            .unwrap_or_default()
            .contains("task_output_refused"),
        "{r:?}"
    );
    assert!(
        st.lines()
            .iter()
            .any(|l| l == "unregister:out-op-vf1:files=1"),
        "the file was there when the volume went: {:?}",
        st.lines()
    );
}

#[test]
fn the_registry_answering_a_directory_outside_the_volume_root_is_refused_by_name() {
    let st = staged("vol-root");
    // PLATFORM_TASK_VOLUME_ROOT names another directory than the registry's data directory.
    let other = st.e.root.join("somewhere-else");
    fs::create_dir_all(&other).unwrap();
    let c = st.e.clock.clone();
    let exec = TaskExecutor::granted(st.grants.clone(), st.e.root.clone(), catalog())
        .with_volume_root(other)
        .with_volume_registry(st.reg.clone())
        .with_clock(Arc::new(move || c.load(Ordering::SeqCst)));
    let (_, why) = refused(exec.submit(&st.op_in("op-vm1", "both", P1)));
    assert!(why.contains("task_volume_root_mismatch"), "{why}");
    assert!(st.reg.live_ids().is_empty(), "{:?}", st.lines());
    assert!(st.e.provider.effects().is_empty());
}

// ---- staged volumes against the real `fastenv serve`, development host ----

/// The real operator socket's volume verbs, watched. After an output volume is registered it writes `result.txt` in
/// it: the job would have, and no job here runs code (this server has no task image, so a command exits 127).
/// Everything else is the real server's answer.
struct Tap {
    inner: Arc<OperatorGrants>,
    log: Log,
    write_output: bool,
    /// Die (a panic stands for the process) before the unregister of an output volume.
    crash_on_unregister_out: StdMutex<bool>,
}

impl Tap {
    fn new(inner: Arc<OperatorGrants>, write_output: bool) -> Arc<Tap> {
        Arc::new(Tap {
            inner,
            log: Arc::default(),
            write_output,
            crash_on_unregister_out: StdMutex::default(),
        })
    }

    fn calls(&self, prefix: &str) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with(prefix))
            .cloned()
            .collect()
    }
}

impl VolumeRegistry for Tap {
    fn register(
        &self,
        id: &str,
        service: &str,
        shared: bool,
        bytes: u64,
        inodes: u64,
    ) -> Result<Registered, GrantError> {
        let r = self.inner.register(id, service, shared, bytes, inodes);
        self.log
            .lock()
            .unwrap()
            .push(format!("register:{id}:{}", r.is_ok()));
        if let (Ok(a), true, true) = (&r, self.write_output, id.starts_with("out-")) {
            fs::write(a.data_dir.join("result.txt"), "hello-out").unwrap();
        }
        r
    }

    fn unregister(&self, id: &str) -> Result<(), GrantError> {
        if id.starts_with("out-")
            && std::mem::take(&mut *self.crash_on_unregister_out.lock().unwrap())
        {
            panic!("the worker died before the unregister of {id}");
        }
        let r = self.inner.unregister(id);
        self.log
            .lock()
            .unwrap()
            .push(format!("unregister:{id}:{r:?}"));
        r
    }
}

impl RealServer {
    /// The registry's data directory: what `PLATFORM_TASK_VOLUME_ROOT` must be.
    fn volume_root(&self) -> PathBuf {
        self.dir.join("volumes").join("data")
    }

    /// The ids on the server's live registry, from the file it keeps in step with its memory.
    fn registered_ids(&self) -> Vec<String> {
        let f = self.dir.join("volumes").join("volumes.json");
        let v: Value = serde_json::from_slice(&fs::read(f).unwrap()).unwrap();
        let mut ids: Vec<String> = v["volumes"]
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        ids.sort();
        ids
    }

    fn data_entries(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.volume_root())
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    /// A Platform executor over the real server: one grant per job, and the operator's volume verbs.
    fn staged_executor(&self, data: &Path, write_output: bool) -> (TaskExecutor, Arc<Tap>) {
        let grants = Arc::new(self.grants(SESSION, data));
        let tap = Tap::new(grants.clone(), write_output);
        let exec = TaskExecutor::granted(grants, data.to_path_buf(), catalog())
            .with_volume_root(self.volume_root())
            .with_volume_registry(tap.clone());
        (exec, tap)
    }
}

#[test]
fn real_server_a_task_with_both_mounts_is_registered_dispatched_collected_and_unregistered() {
    let Some(s) = RealServer::start("vols", "op-") else {
        return;
    };
    let (e, _) = env("real-vols");
    let (exec, tap) = s.staged_executor(&e.root, true);
    let (a, b) = (real_job(61), real_job(62));
    // Two live tasks of one project and one pinned source.
    assert_eq!(exec.submit(&op(&e, &a, "real_both")), Submit::Accepted);
    assert_eq!(exec.submit(&op(&e, &b, "real_both")), Submit::Accepted);
    let ids = s.registered_ids();
    let src = ids.iter().find(|i| i.starts_with("src-")).unwrap().clone();
    assert_eq!(
        ids,
        {
            let mut v = vec![src.clone(), format!("out-{a}"), format!("out-{b}")];
            v.sort();
            v
        },
        "the server's live registry holds the source once and each output: {:?}",
        tap.log.lock().unwrap()
    );
    assert_eq!(
        tap.calls("register:src-").len(),
        2,
        "the second registration of the source was accepted"
    );
    assert!(
        fs::read_dir(s.volume_root().join(&src))
            .unwrap()
            .next()
            .is_some(),
        "the source was populated in the server's own data directory"
    );
    // The first task ends. The server ran it with its two volumes mounted (it did not refuse `unknown-volume` or
    // `not-granted`), and found its command missing because no task image is served (exit 127).
    let ra = report_of(&exec, &a);
    let why = ra.error.clone().unwrap_or_default();
    assert!(
        !why.contains("unknown-volume")
            && !why.contains("not-granted")
            && !why.contains("task_grant_refused"),
        "{why}"
    );
    assert_eq!(why, "task_exit_nonzero: 127", "{ra:?}");
    // The output was collected from the registered directory before anything was unregistered.
    assert_eq!(
        artifact_text(&ra, "output.result.txt").as_deref(),
        Some("hello-out"),
        "{ra:?}"
    );
    // Then its output volume went, and the source stayed for the second task.
    let ids = s.registered_ids();
    assert!(!ids.contains(&format!("out-{a}")), "{ids:?}");
    assert!(
        ids.contains(&src),
        "the second task still holds the source: {ids:?}"
    );
    assert!(!s.volume_root().join(format!("out-{a}")).exists());
    // The second ends: nothing else holds the source, so the registry holds neither volume of either task.
    let rb = report_of(&exec, &b);
    assert_eq!(
        artifact_text(&rb, "output.result.txt").as_deref(),
        Some("hello-out")
    );
    assert!(s.registered_ids().is_empty(), "{:?}", s.registered_ids());
    assert!(s.data_entries().is_empty(), "{:?}", s.data_entries());
    // The registry calls, in order, with the answers the real server gave.
    let l = tap.log.lock().unwrap().clone();
    assert!(l.iter().all(|x| !x.ends_with("Err(Refused(..))")), "{l:?}");
    assert_eq!(tap.calls("unregister:").len(), 3, "{l:?}");
    assert!(
        l.iter()
            .position(|x| x == &format!("unregister:out-{a}:Ok(())"))
            .unwrap()
            < l.iter()
                .position(|x| x == &format!("unregister:{src}:Ok(())"))
                .unwrap(),
        "{l:?}"
    );
    // The jobs' grants are gone too.
    assert!(!e
        .root
        .join("tasks")
        .join("grants")
        .join(format!("{a}.token"))
        .exists());
}

#[test]
fn defeat_run_real_server_skipping_registration_is_refused_by_the_server() {
    let Some(s) = RealServer::start("vd", "op-") else {
        return;
    };
    let (e, _) = env("real-vols-defeat");
    let (exec, _) = s.staged_executor(&e.root, true);
    let exec = exec.with_test_defeat(TestDefeat::SkipRegistration);
    let a = real_job(63);
    let why = match exec.submit(&op(&e, &a, "real_both")) {
        Submit::Refused { detail, .. } => detail,
        other => format!("{other:?} {:?}", report_of(&exec, &a).error),
    };
    eprintln!("the server's answer to an unregistered volume: {why}");
    // Platform made the directories itself, in the server's data directory. The server's registry never heard
    // of them, so it refuses the job by name and no job ran.
    assert!(
        why.contains("unknown-volume") || why.contains("not-granted"),
        "the server must refuse a volume that was not registered: {why}"
    );
    assert!(!why.contains("task_exit_nonzero"), "no job ran: {why}");
    assert!(s.registered_ids().is_empty(), "nothing was ever registered");
    // Asking for a token that names the unregistered volume is refused by the operator too.
    let named = s
        .grants(SESSION, &e.root)
        .host(&real_job(67), 100, &["out-never-registered".to_string()])
        .err()
        .expect("a volume that is not registered cannot be granted")
        .to_string();
    assert!(named.contains("volume-not-grantable"), "{named}");
}

#[test]
fn real_server_a_refused_registration_fails_the_request_by_name_and_nothing_starts() {
    let Some(s) = RealServer::start("vf", "op-") else {
        return;
    };
    let (e, _) = env("real-vols-refused");
    let (exec, tap) = s.staged_executor(&e.root, false);
    // The output asks for more bytes than the operator's record allows (4 GiB). The source is registered first
    // and is given back.
    let a = real_job(64);
    let (status, why) = refused(exec.submit(&op(&e, &a, "real_over_ceiling")));
    assert_eq!(status, 422);
    assert!(why.contains("task_volume_refused"), "{why}");
    assert!(why.contains("volume-bytes-above-ceiling"), "{why}");
    assert!(!exec.holds(&a));
    assert!(
        s.registered_ids().is_empty(),
        "{:?}",
        tap.log.lock().unwrap()
    );
    assert!(s.data_entries().is_empty(), "{:?}", s.data_entries());
    assert!(
        !e.root
            .join("tasks")
            .join("grants")
            .join(format!("{a}.token"))
            .exists(),
        "no grant was asked for"
    );
}

#[test]
fn real_server_a_volume_root_that_is_not_the_registry_data_directory_is_refused_by_name() {
    let Some(s) = RealServer::start("vo", "op-") else {
        return;
    };
    let (e, _) = env("real-vols-root");
    let grants = Arc::new(s.grants(SESSION, &e.root));
    let wrong = e.root.join("not-the-registry");
    fs::create_dir_all(&wrong).unwrap();
    let exec = TaskExecutor::granted(grants.clone(), e.root.clone(), catalog())
        .with_volume_root(wrong)
        .with_volume_registry(grants);
    let a = real_job(65);
    let (_, why) = refused(exec.submit(&op(&e, &a, "real_both")));
    assert!(why.contains("task_volume_root_mismatch"), "{why}");
    assert!(
        why.contains(&s.volume_root().display().to_string()),
        "{why}"
    );
    assert!(s.registered_ids().is_empty());
}

#[test]
fn real_server_a_restart_after_collection_gives_the_volumes_back_once() {
    let Some(s) = RealServer::start("vr", "op-") else {
        return;
    };
    let (e, _) = env("real-vols-restart");
    let (exec, tap) = s.staged_executor(&e.root, true);
    *tap.crash_on_unregister_out.lock().unwrap() = true;
    let a = real_job(66);
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = exec.submit(&op(&e, &a, "real_both"));
        // The job may still be running on a slow host: look until it ends and the unregister is reached.
        for _ in 0..100 {
            let _ = exec.query(&a);
            std::thread::sleep(Duration::from_millis(200));
        }
    }));
    assert!(died.is_err(), "the worker died before the unregister");
    assert_eq!(
        s.registered_ids().len(),
        2,
        "both volumes are still registered"
    );
    drop(exec);
    // The restarted worker: new executor, new grant holder, the same data directory. The finished record has the
    // artifacts, so the lookup returns them and gives the volumes back.
    let (exec, tap2) = s.staged_executor(&e.root, true);
    let r = report_of(&exec, &a);
    assert_eq!(
        artifact_text(&r, "output.result.txt").as_deref(),
        Some("hello-out"),
        "{r:?}"
    );
    assert!(s.registered_ids().is_empty(), "{:?}", s.registered_ids());
    assert!(s.data_entries().is_empty());
    assert!(
        tap2.calls("register:").is_empty(),
        "no second registration: {:?}",
        tap2.log.lock().unwrap()
    );
    assert_eq!(
        tap.calls("register:").len(),
        2,
        "one registration per volume"
    );
    assert!(!e
        .root
        .join("tasks")
        .join("grants")
        .join(format!("{a}.token"))
        .exists());
}

// ---- a task's program output in task.log, on the real server (feature `platform-task-program-output-in-task-log`) ----

#[test]
fn real_server_a_tasks_stdout_and_stderr_are_in_its_task_log_and_only_its_own_token_reads_them() {
    let Some(s) = RealServer::start_imaged("print", "op-") else {
        return;
    };
    let (_e, exec, _id, r) = run_real(&s, "real-print", 21, "real_print");
    assert_eq!(r.status, "succeeded", "{r:?}");
    assert!(clean(&r), "{r:?}");
    let log = task_log(&r);
    assert!(
        log.contains("OUT-task-marker"),
        "stdout is in task.log: {log:?}"
    );
    assert!(
        log.contains("ERR-task-marker"),
        "stderr is in task.log: {log:?}"
    );
    // Another request id (another project's, which this executor never held) is absent, not a copy of this log.
    assert!(matches!(exec.query(&real_job(22)).unwrap(), Lookup::Absent));
    // Another job's token is refused by the logs stream for this job's incarnation.
    let res: Value = serde_json::from_slice(
        &base64::engine::general_purpose::STANDARD
            .decode(&r.artifacts[0].content_base64)
            .unwrap(),
    )
    .unwrap();
    let inc = res["incarnation"]
        .as_str()
        .expect("an incarnation")
        .to_string();
    let (e2, _) = env("real-print-other");
    let other = s
        .grants(SESSION, &e2.root)
        .host(&real_job(23), 100, &[])
        .unwrap();
    let err = other
        .logs(&inc)
        .expect_err("another job's token reads no log");
    assert!(err.to_string().contains("scope-denied"), "{err}");
}

#[test]
fn real_server_output_past_the_capture_bound_is_a_counted_gap_in_task_log_and_the_task_completes() {
    let Some(s) = RealServer::start_imaged("flood", "op-") else {
        return;
    };
    let (_e, _x, _id, r) = run_real(&s, "real-flood", 31, "real_flood");
    assert_eq!(r.status, "succeeded", "{r:?}");
    let log = task_log(&r);
    assert!(
        log.len() < 200_000,
        "the log stays bounded: {} bytes",
        log.len()
    );
    // Each gap line counts the bytes it dropped, as the fastenv capture test sums them.
    let gaps: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("[fastenv: gap") && l.contains("bytes not captured"))
        .collect();
    assert!(
        !gaps.is_empty(),
        "no counted gap line in {} bytes",
        log.len()
    );
    let n: u64 = gaps
        .iter()
        .map(|g| {
            g.rsplit(", ")
                .next()
                .and_then(|t| t.split(' ').next())
                .and_then(|t| t.parse::<u64>().ok())
                .unwrap_or_else(|| panic!("no byte count in {g:?}"))
        })
        .sum();
    assert!(n > 100_000, "the gaps count the dropped bytes: {gaps:?}");
}

#[test]
fn defeat_run_real_server_a_config_with_no_capture_section_puts_no_program_output_in_task_log() {
    let Some(s) = RealServer::start_imaged_without_capture("nocap", "op-") else {
        return;
    };
    let (_e, _x, _id, r) = run_real(&s, "real-nocap", 41, "real_print");
    // The task still runs to its end, but its output is drained and discarded, so the marker test would fail.
    assert_eq!(r.status, "succeeded", "{r:?}");
    let log = task_log(&r);
    assert!(
        !log.contains("OUT-task-marker") && !log.contains("ERR-task-marker"),
        "{log:?}"
    );
}

#[test]
fn real_server_a_task_with_both_mounts_really_runs_and_its_output_is_collected_before_unregister() {
    // The installed launcher and a pinned `/bin/sh` image from the registry stand-in. The job reads the source
    // mount and writes a file into the output mount, and nothing here writes for it.
    let Some(s) = RealServer::start_imaged("vrun", "op-") else {
        return;
    };
    let (e, _) = env("real-vols-run");
    let grants = Arc::new(s.grants(SESSION, &e.root));
    let tap = Tap::new(grants.clone(), false);
    let exec = TaskExecutor::granted(
        grants,
        e.root.clone(),
        catalog_with(s.served.strip_prefix("sha256:").unwrap()),
    )
    .with_volume_root(s.volume_root())
    .with_volume_registry(tap.clone());
    let id = real_job(71);
    assert_eq!(exec.submit(&op(&e, &id, "real_run_both")), Submit::Accepted);
    let until = std::time::Instant::now() + Duration::from_secs(90);
    let mut r = report_of(&exec, &id);
    while matches!(r.status.as_str(), "running" | "queued") && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(200));
        r = report_of(&exec, &id);
    }
    assert_eq!(r.status, "succeeded", "{r:?} log={:?}", task_log(&r));
    assert!(clean(&r), "{r:?}");
    // The job saw the source: the first line of the pinned a.txt, and found the source mount read-only.
    let log = task_log(&r);
    eprintln!("what the job saw: {log:?}");
    assert!(log.contains("SAW-SOURCE-hello"), "{log:?}");
    assert!(log.contains("SOURCE-READONLY"), "{log:?}");
    // The file the job wrote into the output mount is the artifact.
    assert_eq!(
        artifact_text(&r, "output.result.txt").as_deref(),
        Some("hello\n"),
        "{r:?}"
    );
    // Unregister came after collection, and the registry holds neither volume.
    let l = tap.log.lock().unwrap().clone();
    assert_eq!(tap.calls("register:").len(), 2, "{l:?}");
    assert_eq!(tap.calls("unregister:").len(), 2, "{l:?}");
    assert!(s.registered_ids().is_empty(), "{:?}", s.registered_ids());
    assert!(s.data_entries().is_empty(), "{:?}", s.data_entries());
}

// ---- the Stage 4 exit on the real server: expiry, and no reach into another project (fastenv-isolated-task-on-hosted-platform) ----

#[test]
fn real_server_a_task_past_its_expiry_is_stopped_and_its_grant_is_revoked() {
    let Some(s) = RealServer::start_imaged("expiry", "op-") else {
        return;
    };
    let (e, _) = env("real-expiry");
    let spy = Arc::new(Spy {
        inner: s.grants(SESSION, &e.root),
        dir: s.dir.clone(),
        copies: StdMutex::default(),
    });
    // A task that never ends by itself, with a 10 second deadline (long enough that a loaded host still reads it running) the real server's watchdog enforces.
    let exec = TaskExecutor::granted(
        spy.clone(),
        e.root.clone(),
        catalog_with(s.served.strip_prefix("sha256:").unwrap()),
    )
    .with_grace(2);
    let id = real_job(81);
    assert_eq!(exec.submit(&op(&e, &id, "real_spin")), Submit::Accepted);
    // Before its expiry the job is alive and its grant works: the contrast the expiry test needs.
    let (job, token) = spy.copies.lock().unwrap()[0].clone();
    assert_eq!(job, id);
    assert_eq!(answer_under(&s, &token, &id), "ok", "the grant is live");
    let r = report_of(&exec, &id);
    assert_eq!(r.status, "running", "{r:?}");
    // Past the expiry the task is stopped.
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let mut r = r;
    while r.status == "running" && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(250));
        r = report_of(&exec, &id);
    }
    assert_eq!(r.status, "failed", "{r:?}");
    assert_eq!(r.error.as_deref(), Some("task_deadline_exceeded"), "{r:?}");
    assert!(
        clean(&r),
        "the stopped task left nothing running or mounted: {r:?}"
    );
    // Its grant is revoked: the token Platform used is refused afterwards, by name, and the file is gone.
    let after = answer_under(&s, &token, &id);
    assert!(after.contains("grant-revoked"), "{after}");
    assert!(!spy.inner.token_file(&id).exists());
}

/// Register a source volume and an output volume the way Platform does and answer their data directories.
fn stage_for(
    g: &OperatorGrants,
    src: &str,
    out: &str,
    job: &str,
    text: &str,
) -> (PathBuf, PathBuf) {
    let s = g
        .register(src, "platform-task-source", true, 1 << 20, 1_000)
        .unwrap()
        .data_dir;
    let o = g
        .register(out, job, false, 1 << 20, 1_000)
        .unwrap()
        .data_dir;
    fs::write(s.join("a.txt"), text).unwrap();
    (s, o)
}

fn mounted_spec(s: &RealServer, id: &str, src: &str, out: Option<&str>, script: &str) -> JobSpec {
    let mut j = real_spec(id, Some(64 << 20));
    j.image_digest = s.served.clone();
    j.command = vec!["/bin/sh".into(), "-c".into(), script.into()];
    j.source_mount = Some(SourceMount {
        volume: src.into(),
        path: "/workspace".into(),
    });
    j.output_mount = out.map(|o| SourceMount {
        volume: o.into(),
        path: "/out".into(),
    });
    j
}

/// Run `j` on `host` to its end and answer its exit and log.
fn run_to_end(host: &Arc<dyn JobHost>, j: &JobSpec) -> (JobExit, String) {
    let st = host.start(j).unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let o = host.observe(&j.id).unwrap();
        if !o.alive() {
            let log = host.logs(&st.incarnation).unwrap_or_default();
            return (o.exit.unwrap_or(JobExit::Unobserved), log);
        }
        assert!(std::time::Instant::now() < until, "the job did not end");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn real_server_a_task_cannot_reach_another_projects_workspace_or_a_secret_it_was_not_granted() {
    let Some(s) = RealServer::start_imaged("cross", "op-") else {
        return;
    };
    let (e, _) = env("real-cross");
    let g = s.grants(SESSION, &e.root);
    let (ja, jb, jc) = (real_job(91), real_job(92), real_job(93));
    let jd = real_job(94);
    let (src_a, out_a) = (format!("src-{}", "a".repeat(24)), format!("out-{ja}"));
    let (src_b, out_b) = (format!("src-{}", "b".repeat(24)), format!("out-{jb}"));
    let (dir_a, out_dir_a) = stage_for(&g, &src_a, &out_a, &ja, "alpha-private\n");
    let (dir_b, _) = stage_for(&g, &src_b, &out_b, &jb, "bravo-private\n");
    assert_ne!(dir_a, dir_b);
    // Each task's grant names only its own job and its own two volumes.
    let host_a = g.host(&ja, 120, &[src_a.clone(), out_a.clone()]).unwrap();
    let host_b = g.host(&jb, 120, &[src_b.clone(), out_b.clone()]).unwrap();
    let tok_a = e
        .root
        .join("tasks")
        .join("grants")
        .join(format!("{ja}.token"));
    // A third job of project A, granted only A's source volume, makes the foreign attempts below: its name is
    // the granted one, so a refusal is the volume grant's and not a wrong job name.
    let host_d = g.host(&jd, 120, std::slice::from_ref(&src_a)).unwrap();
    let tok_b = e
        .root
        .join("tasks")
        .join("grants")
        .join(format!("{jb}.token"));

    // Positive control, so the refusals below are not vacuous: A runs with its own workspace and reads it. The
    // same job tries to read project B's workspace and B's job token by their host paths, which its root does not hold.
    let script = format!(
        "read l < /workspace/a.txt; echo OWN-$l; echo $l > /out/result.txt; \
         if read m < '{}/a.txt' 2>/dev/null; then echo LEAK-WORKSPACE-$m; else echo NO-OTHER-WORKSPACE; fi; \
         if read t < '{}' 2>/dev/null; then echo LEAK-TOKEN; else echo NO-OTHER-TOKEN; fi; \
         if read t < '{}' 2>/dev/null; then echo LEAK-OWN-TOKEN; else echo NO-HOST-TOKEN; fi; exit 0",
        dir_b.display(),
        tok_b.display(),
        tok_a.display()
    );
    let (exit, log) = run_to_end(
        &host_a,
        &mounted_spec(&s, &ja, &src_a, Some(&out_a), &script),
    );
    assert_eq!(exit, JobExit::Code(0), "{log}");
    assert!(log.contains("OWN-alpha-private"), "{log}");
    assert!(log.contains("NO-OTHER-WORKSPACE"), "{log}");
    assert!(
        log.contains("NO-OTHER-TOKEN") && log.contains("NO-HOST-TOKEN"),
        "{log}"
    );
    assert!(
        !log.contains("LEAK") && !log.contains("bravo-private"),
        "{log}"
    );
    assert_eq!(
        fs::read_to_string(out_dir_a.join("result.txt")).unwrap(),
        "alpha-private\n"
    );
    let _ = &dir_a;

    // Another project's workspace named as the job's mount is refused by the server by name: by its volume id,
    // and by its host path. Nothing starts.
    for foreign in [
        src_b.clone(),
        dir_b.display().to_string(),
        format!("../{src_b}"),
    ] {
        let why = host_d
            .start(&mounted_spec(&s, &jd, &foreign, None, "exit 0"))
            .err()
            .unwrap_or_else(|| panic!("a task mounted another project's workspace {foreign}"))
            .to_string();
        eprintln!("the server's answer to the mount {foreign}: {why}");
        assert!(why.contains("not-granted"), "{foreign}: {why}");
        // Not the job name: the same job with its own granted volume starts (control below, once).
    }
    let never = answer_under(&s, &tok_a, &jc);
    assert!(never.contains("scope-denied"), "{never}");

    // Another task's token is scope-denied for this task's job, and the other way round.
    let cross = answer_under(&s, &tok_b, &ja);
    assert!(cross.contains("scope-denied"), "{cross}");
    let cross = answer_under(&s, &tok_a, &jb);
    assert!(cross.contains("scope-denied"), "{cross}");
    // A credentialed job is refused by name. This server offers no credential mode, so no secret exists to be
    // granted here: this is a capability refusal and not proof of a credential grant boundary (not proven).
    let mut cred = mounted_spec(&s, &jd, &src_a, None, "exit 0");
    cred.credentials_mode = "file".into();
    let why = host_d
        .start(&cred)
        .expect_err("a job with credentials it was not granted must be refused")
        .to_string();
    eprintln!("the server's answer to an ungranted credential: {why}");
    assert!(why.contains("credentials:file"), "{why}");

    // Control: the same job name with the volume it WAS granted starts and runs.
    let (exit, log) = run_to_end(
        &host_d,
        &mounted_spec(
            &s,
            &jd,
            &src_a,
            None,
            "read l < /workspace/a.txt; echo OWN-$l; exit 0",
        ),
    );
    assert_eq!(exit, JobExit::Code(0), "{log}");
    assert!(log.contains("OWN-alpha-private"), "{log}");
    // Defeat run: the same refusal check, with the mount naming a volume the token DOES list, is accepted. So the
    // refusals above come from the grant and not from a broken request.
    let (exit, log) = run_to_end(
        &host_b,
        &mounted_spec(
            &s,
            &jb,
            &src_b,
            Some(&out_b),
            "read l < /workspace/a.txt; echo OWN-$l; exit 0",
        ),
    );
    assert_eq!(exit, JobExit::Code(0), "{log}");
    assert!(log.contains("OWN-bravo-private"), "{log}");
}

/// Whether `pid` is still a process (kill -0 on the exact pid, never a pattern match). A reaped child is gone.
fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Force `fault` into a start, and return the pids it spawned. Each start must panic (or return) with none left.
fn failed_start_pids(fault: Fault) -> Vec<u32> {
    SPAWNED.with(|s| s.borrow_mut().clear());
    let r = std::panic::catch_unwind(|| {
        RealServer::start_faulty("leak", "op-", false, Some(CAPTURE_BOUND), fault).is_some()
    });
    assert!(
        r.is_err(),
        "the forced failure must fail the start: it returned {r:?}"
    );
    SPAWNED.with(|s| s.borrow().clone())
}

#[test]
fn a_real_server_start_that_fails_leaves_no_watchdog_or_serve_process() {
    if std::env::var_os("FASTENV_HOST_GRANT").is_none() {
        melt_runtime::record_skip(env!("CARGO_CRATE_NAME"), "FASTENV_HOST_GRANT is not set");
        return;
    }
    for (name, fault) in [
        ("serve exits", Fault::ServeExits),
        ("no sockets", Fault::NoSockets),
        ("enroll refused", Fault::EnrollRefused),
    ] {
        let pids = failed_start_pids(fault);
        // The watchdog and the serve child were both spawned before the failure.
        assert_eq!(pids.len(), 2, "{name}: {pids:?}");
        for pid in &pids {
            assert!(!pid_alive(*pid), "{name}: pid {pid} is still alive");
        }
    }
}
