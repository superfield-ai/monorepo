//! `ci-build-footprint-budget`, the regression guard on the committed CI
//! configuration: the settings that keep a CI run's persistent footprint
//! bounded cannot be removed without this failing. Not a behaviour test of
//! them (the cache, ephemeral-mount and budget tests are); a guard that the
//! repository still asks for them.

use std::path::Path;

fn ci_config() -> serde_yaml::Value {
    let text =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(".forgectl.yaml"))
            .expect(".forgectl.yaml");
    let doc: serde_yaml::Value = serde_yaml::from_str(&text).expect("valid yaml");
    doc["ci"].clone()
}

#[test]
fn ci_runs_without_incremental_state_in_a_per_run_target_through_the_content_store() {
    let ci = ci_config();
    let args: Vec<String> = ci["docker_args"]
        .as_sequence()
        .expect("ci.docker_args")
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert!(
        args.iter().any(|a| a == "CARGO_INCREMENTAL=0"),
        "CI must build with CARGO_INCREMENTAL=0 (half of every partition was incremental state): {args:?}"
    );
    let cache = ci["cache"].as_sequence().expect("ci.cache");
    let target = cache
        .iter()
        .find(|m| m["name"].as_str() == Some("target"))
        .expect("a target cache mount");
    assert_eq!(
        target["ephemeral"].as_bool(),
        Some(true),
        "the target mount must be per-run: a per-checkout target filled the disk on 2026-10-10"
    );
    // `ctl-ci-uses-provided-rustc-cache`: forgectl supplies the wrapper and the
    // `rustc-store` mount (`ci.rustc_cache`), so the project only asks for them.
    assert_eq!(
        ci["rustc_cache"].as_bool(),
        Some(true),
        "the content-addressed compile store is what makes an ephemeral target affordable"
    );
    assert!(
        !cache
            .iter()
            .any(|m| m["name"].as_str() == Some("rustc-store")),
        "a project-declared rustc-store mount would sit at a path the provided wrapper never writes"
    );
    let command = ci["command"].as_str().expect("ci.command");
    for built_per_run in [
        "forge-rustc-cache",
        "RUSTC_WRAPPER",
        "FORGE_RUSTC_CACHE_DIR",
    ] {
        assert!(
            !command.contains(built_per_run),
            "the wrapper comes from forgectl, not a per-run build ({built_per_run}): {command}"
        );
    }
}

#[test]
fn ci_scratch_directory_is_an_ephemeral_partition_on_the_state_disk() {
    // `ci-tmp-on-state-disk`: without this mount the container's temp dir sits
    // on the runtime's root, which can be the system disk. It was removed once
    // (dea8758) and must not go again silently.
    let ci = ci_config();
    let cache = ci["cache"].as_sequence().expect("ci.cache");
    let scratch = cache
        .iter()
        .find(|m| m["name"].as_str() == Some("scratch"))
        .expect("a scratch cache mount over the container temp dir");
    assert_eq!(
        scratch["ephemeral"].as_bool(),
        Some(true),
        "the scratch mount must be per-run"
    );
    let paths: Vec<&str> = scratch["paths"]
        .as_sequence()
        .expect("scratch.paths")
        .iter()
        .filter_map(|p| p.as_str())
        .collect();
    assert_eq!(
        paths,
        ["/tmp"],
        "the scratch mount must cover the container temp dir"
    );
}
