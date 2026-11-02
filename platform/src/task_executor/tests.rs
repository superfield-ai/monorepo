//! Unit tests of the task executor. Evidence class: ADVISORY. The executor runs the real `NativeJobs` over
//! `melt_runtime::native_job_fixture::FixtureProvider`, a stateful provider fixture. No container, no fastenv
//! server and no real task image ran. The customer-journey test (`platform/tests/task_requests.rs`) runs the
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
    let d = "ab".repeat(32);
    Catalog::parse(&format!(
        r#"{{"operations": {{
            "ok":   {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","exit","0"],"memory_bytes":268435456,"pids":64,"deadline_secs":30,
                     "egress":["queue-api"]}},
            "bad":  {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","exit","3"],"memory_bytes":268435456,"deadline_secs":30}},
            "hang": {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","hang"],"memory_bytes":268435456,"deadline_secs":30}},
            "src":  {{"image_repository":"r/t","image_digest":"sha256:{d}","profile":"native-worker",
                     "command":["/task","hang"],"memory_bytes":268435456,"deadline_secs":30,
                     "source_mount":"/workspace"}},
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
