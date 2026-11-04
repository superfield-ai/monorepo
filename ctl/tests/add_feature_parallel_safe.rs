//! `add-feature --parallel-safe` and the `validate-feature` advisory for a
//! specced feature that declares touchpoints but keeps `parallel_safe=false`.
//!
//! `add-feature` used to store `parallel_safe=false` with no way to say
//! otherwise, so a plan filled by it ran one feature at a time. Real binary,
//! because the subject is what `show-feature` and `validate-feature` print.
//!
//! Run with `cargo test -p forgectl --test binary add_feature_parallel_safe::`.

use std::path::{Path, PathBuf};
use std::process::Output;

use crate::support;

/// A fresh plan store under this test binary's scratch home, which is
/// pid-stamped and owned by `support`.
fn store(name: &str) -> PathBuf {
    let root = support::scratch_home().join(format!("add-feature-parallel-safe-{}", name));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root.join("proj.plan")
}

fn forgectl(store: &Path, args: &[&str]) -> Output {
    support::forgectl()
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn ok(out: &Output) -> String {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        stdout(out),
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(out)
}

/// Add a specced feature: criteria, a test plan and a group, so the only
/// thing `validate-feature` can have to say is about touchpoints and safety.
fn add_specced(store: &Path, id: &str, extra: &[&str]) {
    let branch = format!("feature/{}", id);
    let mut args = vec![
        "add-feature",
        id,
        "a problem worth solving",
        branch.as_str(),
        "--status",
        "specced",
        "--acceptance-criteria",
        "it works",
        "--test-plan",
        "check that it works",
    ];
    args.extend_from_slice(extra);
    ok(&forgectl(store, &args));
    ok(&forgectl(store, &["group-add-feature", "g", id]));
}

#[test]
fn add_feature_stores_the_parallel_safe_flag_and_defaults_to_false() {
    let store = store("flag");

    ok(&forgectl(
        &store,
        &[
            "add-feature",
            "safe",
            "additive work",
            "feature/safe",
            "--parallel-safe",
            "true",
        ],
    ));
    ok(&forgectl(
        &store,
        &["add-feature", "plain", "default work", "feature/plain"],
    ));

    let safe = ok(&forgectl(&store, &["show-feature", "safe"]));
    assert!(safe.contains("Parallel safe: true"), "{}", safe);

    let plain = ok(&forgectl(&store, &["show-feature", "plain"]));
    assert!(plain.contains("Parallel safe: false"), "{}", plain);
}

#[test]
fn validate_feature_advises_only_for_declared_touchpoints_left_unsafe() {
    let store = store("advisory");
    ok(&forgectl(
        &store,
        &["add-group", "g", "--name", "G", "--goal", "a goal"],
    ));

    add_specced(&store, "unsafe", &["--touchpoints", "src/a.rs"]);
    add_specced(
        &store,
        "safe",
        &["--touchpoints", "src/b.rs", "--parallel-safe", "true"],
    );
    add_specced(&store, "blind", &[]);

    let unsafe_out = ok(&forgectl(&store, &["validate-feature", "unsafe"]));
    let advisory: Vec<&str> = unsafe_out
        .lines()
        .filter(|l| l.contains("advisory"))
        .collect();
    assert_eq!(advisory.len(), 1, "one advisory line:\n{}", unsafe_out);
    assert!(advisory[0].contains("set-parallel-safe"), "{}", unsafe_out);
    assert!(
        advisory[0].contains("Expand-Migrate-Contract"),
        "{}",
        unsafe_out
    );
    assert!(
        advisory[0].contains("ctl/docs/architecture.md"),
        "{}",
        unsafe_out
    );
    assert!(
        unsafe_out.contains("validated OK"),
        "advice is not an issue:\n{}",
        unsafe_out
    );

    let safe_out = ok(&forgectl(&store, &["validate-feature", "safe"]));
    assert!(!safe_out.contains("advisory"), "{}", safe_out);

    let blind_out = ok(&forgectl(&store, &["validate-feature", "blind"]));
    assert!(!blind_out.contains("advisory"), "{}", blind_out);
    assert!(
        blind_out.contains("missing expected_touchpoints"),
        "{}",
        blind_out
    );
}
