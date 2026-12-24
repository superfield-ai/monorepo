//! The design of the launch's initial task is recorded where the plan says, and the names and bounds the crates
//! share cannot drift apart (feature `melt-initial-task-payload-at-launch`).
//!
//! `melt-cli` is the one crate that links `melt-queue`, `melt-runtime`, `melt-worker` and `fastenv`, so it is where a
//! constant each of them holds is compared with the others and with the documents.

use std::path::Path;

fn doc(rel: &str) -> String {
    let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"))
}

/// The dated decision entry, up to the next one.
fn entry(decisions: &str) -> &str {
    let head = "## 2026-11-15: a launch may carry the worker's first task in `MELT_INITIAL_TASK`";
    let start = decisions.find(head).expect("the decision entry exists");
    let rest = &decisions[start + head.len()..];
    &decisions[start..start + head.len() + rest.find("\n## ").unwrap_or(rest.len())]
}

#[test]
fn the_decision_entry_names_the_bound_the_channel_the_owner_and_the_two_rules() {
    let d = doc("docs/decisions.md");
    let e = entry(&d);
    for needle in [
        "INITIAL_PAYLOAD_INLINE_MAX",
        "MELT_INITIAL_TASK",
        "TQ-P-002",
        "WORKER-P-001",
        "launch_env",
        "InitialTaskSource",
        "pre-claim",
        "65536",
    ] {
        assert!(
            e.contains(needle),
            "the decision entry does not name {needle}"
        );
    }
    // The entry sits above the entry it was written after, so the newest decision is first.
    assert!(
        d.find("## 2026-11-15: a launch may carry").unwrap()
            < d.find("## 2026-11-14: melt-http's multipart parser")
                .unwrap()
    );
}

#[test]
fn the_scheduler_design_has_the_section_and_the_measurement() {
    let s = doc("docs/design/scheduler.md");
    assert!(s.contains("## Initial task payload at launch"));
    for needle in [
        "INITIAL_PAYLOAD_INLINE_MAX",
        "MELT_INITIAL_TASK",
        "preclaim_for_launch",
        "hash_mismatch",
        "over_bound",
        "no_source",
        "no_task",
        "advisory",
        "paired runs",
    ] {
        assert!(s.contains(needle), "scheduler.md does not name {needle}");
    }
}

#[test]
fn the_bound_and_the_names_agree_across_the_crates() {
    assert_eq!(melt_queue::api::INITIAL_PAYLOAD_INLINE_MAX, 65_536);
    assert_eq!(
        melt_queue::api::INITIAL_PAYLOAD_INLINE_MAX,
        melt_worker::INITIAL_PAYLOAD_INLINE_MAX
    );
    // A bundle the API server builds is one the provider admits.
    assert_eq!(
        melt_queue::api::LAUNCH_BUNDLE_MAX,
        fastenv::backend::LAUNCH_ENV_VALUE_MAX
    );
    // The worker reads the variable the launcher writes.
    assert_eq!(
        melt_runtime::scheduler_launcher::ENV_INITIAL_TASK,
        melt_worker::ENV_INITIAL_TASK
    );
    assert_eq!(melt_worker::ENV_INITIAL_TASK, "MELT_INITIAL_TASK");
    // A 64 KiB payload is about 87 KiB after base64, and fits one environment string.
    assert!(melt_queue::api::INITIAL_PAYLOAD_INLINE_MAX.div_ceil(3) * 4 + 1024 < 128 * 1024);
}

/// A launch refusal the API server names is the one the launcher records, name for name.
#[test]
fn the_refusal_names_are_the_same_in_the_queue_and_the_launcher() {
    use melt_queue::api::LaunchRefusal as Q;
    use melt_runtime::scheduler_launcher::InitialRefusal as R;
    for (q, r) in [
        (Q::HashMismatch, R::HashMismatch),
        (Q::OverBound, R::OverBound),
        (Q::NoSource, R::NoSource),
        (Q::NoTask, R::NoTask),
    ] {
        assert_eq!(q.name(), r.name());
    }
}

// ---- the manifest key (feature `melt-deploy-manifest-initial-task-key`) ----------------------------------------

#[test]
fn the_manifest_key_is_built_and_recorded_in_the_three_documents() {
    let s = doc("docs/design/scheduler.md");
    assert!(
        !s.contains("Not built: a key in the deploy manifest"),
        "scheduler.md still says the key is not built"
    );
    assert!(
        !s.contains("can use it today"),
        "scheduler.md still says only an embedding process can use the option"
    );
    for needle in [
        "scale.initial_task",
        "scheduler.preclaim",
        "QuicInitialTasks",
        "WireConfig::initial_task",
        "ScaleDeps::initial_task_source",
        "cannot supply an initial task source",
        "initial task carried to",
        "initial task refused for",
        "What is not proven",
    ] {
        assert!(s.contains(needle), "scheduler.md does not name {needle}");
    }

    let d = doc("docs/design/deploy.md");
    let row = d
        .lines()
        .find(|l| l.starts_with("| `scale.initial_task`"))
        .expect("the scale field table has a scale.initial_task row");
    assert!(row.contains("InitialTaskOption"), "{row}");
    let idle = d.find("| `scale.idle_after_secs`").expect("idle row");
    let init = d.find("| `scale.initial_task`").unwrap();
    assert!(
        idle < init && init - idle < 400,
        "the row sits beside scale.idle_after_secs"
    );
    for needle in [
        "services.<name>.scale.initial_task",
        "[a-z0-9][a-z0-9_.-]{0,63}",
        "5 to 3600",
        "unknown sub-key",
        "no `scale`",
        "InitialTaskOption::check",
        "scheduler.preclaim",
        "register-then-claim",
    ] {
        assert!(d.contains(needle), "deploy.md does not name {needle}");
    }

    let dec = doc("docs/decisions.md");
    let head =
        "## 2026-11-15: the deploy manifest turns the initial task on with `scale.initial_task`";
    let start = dec
        .find(head)
        .expect("the manifest key decision entry exists");
    let rest = &dec[start + head.len()..];
    let e = &dec[start..start + head.len() + rest.find("\n## ").unwrap_or(rest.len())];
    for needle in [
        "scheduler.preclaim",
        "OP_PRECLAIM",
        "QuicInitialTasks",
        "WorkerApiHandler",
        "preclaim_for_launch",
        "Alternatives",
        "Not proven",
        "controller",
    ] {
        assert!(
            e.contains(needle),
            "the manifest key entry does not name {needle}"
        );
    }
    assert!(start < dec.find("## 2026-11-15: a launch may carry").unwrap());
}

/// The op name the scheduler calls is the one the API server serves, and the API server counts it as a controller
/// op and a built-in, so an app op cannot shadow it.
#[test]
fn the_preclaim_op_name_agrees_between_the_server_and_the_client() {
    assert_eq!(melt_queue::api::OP_PRECLAIM, "scheduler.preclaim");
    assert_eq!(
        melt_queue::api::OP_PRECLAIM,
        melt_worker::transport::OP_PRECLAIM
    );
    assert!(melt_queue::api::BUILT_IN_OPS.contains(&melt_queue::api::OP_PRECLAIM));
}
