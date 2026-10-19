//! Cross-run and cross-project visibility (`ci-docker-test-lane` order (c)).
//!
//! The unit tests prove each layer alone (filter injection, response
//! filtering). The docker-gated tests prove the whole: three real containers
//! (this run's, another run's in the same project, and another project's),
//! and run A's list, inspect, kill and remove see and touch only its own.
//! Every container carries `forge.test.vis=<pid>` and is removed by it.

use super::create_policy_tests::scope;
use super::engine::Engine;
use super::ownership::{
    act, filter_list_response, inspect, list, resolve_owned, scoped_filters, ActError, Kind,
};
use super::{RunScope, LABEL_PROJECT, LABEL_RUN};
use serde_json::{json, Value};
use std::process::Command;

#[test]
fn list_filters_carry_the_run_label() {
    let f: Value = serde_json::from_str(&scoped_filters(None, "run-a").unwrap()).unwrap();
    assert_eq!(f, json!({"label": ["forge.ci.run=run-a"]}));
    let f: Value = serde_json::from_str(
        &scoped_filters(
            Some(r#"{"label":["forge.ci.run=run-b"],"name":["x"]}"#),
            "run-a",
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        f["label"],
        json!(["forge.ci.run=run-b", "forge.ci.run=run-a"])
    );
    assert_eq!(f["name"], json!(["x"]));
    let legacy = scoped_filters(Some(r#"{"label":{"a=b":true,"c=d":false}}"#), "run-a").unwrap();
    let f: Value = serde_json::from_str(&legacy).unwrap();
    assert_eq!(f["label"], json!(["a=b", "forge.ci.run=run-a"]));
    assert!(scoped_filters(Some("not json"), "run-a").is_err());
    assert!(scoped_filters(Some(r#"{"label":[1]}"#), "run-a").is_err());
}

#[test]
fn list_responses_drop_foreign_entries() {
    let own = json!({"Id": "a", "Labels": {LABEL_RUN: "run-a"}});
    let other = json!({"Id": "b", "Labels": {LABEL_RUN: "run-b"}});
    let bare = json!({"Id": "c", "Labels": {}});
    let out = filter_list_response(
        Kind::Container,
        json!([own.clone(), other.clone(), bare.clone()]),
        "run-a",
    );
    assert_eq!(out, json!([own.clone()]));
    let out = filter_list_response(
        Kind::Volume,
        json!({"Volumes": [own.clone(), other]}),
        "run-a",
    );
    assert_eq!(out["Volumes"], json!([own]));
}

// ---- against the real daemon ----

fn docker_ready() -> bool {
    let ok = forge_sandbox::docker_available()
        && Command::new("docker")
            .args(["image", "inspect", "alpine:3"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    if !ok {
        forge_test_skip::skipping!("no docker, or no alpine:3, on this host");
    }
    ok
}

/// Per test, not per process: the two docker tests here run in parallel in
/// CI, and one's cleanup must never remove the other's containers (it did,
/// in the first CI run of this series). libtest names each test's thread
/// after the test.
fn test_label() -> String {
    let test = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .replace(':', "_");
    format!("forge.test.vis={}-{test}", std::process::id())
}

struct Cleanup;
impl Drop for Cleanup {
    fn drop(&mut self) {
        let label = format!("label={}", test_label());
        for (ls, rm) in [
            (
                vec!["ps", "-aq", "--filter", &label],
                vec!["rm", "-f", "-v"],
            ),
            (
                vec!["volume", "ls", "-q", "--filter", &label],
                vec!["volume", "rm", "-f"],
            ),
            (
                vec!["network", "ls", "-q", "--filter", &label],
                vec!["network", "rm"],
            ),
        ] {
            if let Ok(out) = Command::new("docker").args(&ls).output() {
                for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                    let _ = Command::new("docker").args(&rm).arg(id).output();
                }
            }
        }
    }
}

fn run_id(tag: &str) -> String {
    format!("vis-{}-{tag}", std::process::id())
}

fn scope_for(tag: &str) -> RunScope {
    let mut s = scope();
    s.run_id = run_id(tag);
    s
}

/// A sleeping container stamped for `run`/`project`. Returns its full id.
fn container(run: &str, project: &str, name: &str) -> String {
    let out = Command::new("docker")
        .args(["run", "-d", "--user", "65534:65534", "--network", "none"])
        .args(["--name", name, "--label", &test_label()])
        .args(["--label", &format!("{LABEL_RUN}={run}")])
        .args(["--label", &format!("{LABEL_PROJECT}={project}")])
        .args(["alpine:3", "sleep", "300"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn running(id: &str) -> bool {
    Command::new("docker")
        .args(["inspect", "--format", "{{.State.Running}}", id])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
        .unwrap_or(false)
}

fn ids(list: &Value) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("Id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

#[test]
fn a_run_sees_and_touches_only_its_own_containers() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    let engine = Engine::from_env();
    let pid = std::process::id();
    let own = container(&run_id("a"), "ctl", &format!("vis-own-{pid}"));
    let other_run = container(&run_id("b"), "ctl", &format!("vis-run-{pid}"));
    let other_project = container(&run_id("c"), "elsewhere", &format!("vis-proj-{pid}"));
    let a = scope_for("a");

    // List: only its own, whatever filters the job sends.
    for filters in [
        None,
        Some(format!(r#"{{"label":["{LABEL_RUN}={}"]}}"#, run_id("b"))),
        Some(format!(r#"{{"name":["vis-run-{pid}"]}}"#)),
        Some(format!(r#"{{"label":["{}"]}}"#, test_label())),
    ] {
        let seen = ids(&list(&engine, Kind::Container, &a, filters.as_deref(), true).unwrap());
        assert!(seen.iter().all(|id| id == &own), "{filters:?} saw {seen:?}");
    }
    assert_eq!(
        ids(&list(&engine, Kind::Container, &a, None, true).unwrap()),
        vec![own.clone()]
    );

    for (foreign, what) in [
        (&other_run, "another run"),
        (&other_project, "another project"),
    ] {
        let name = if foreign == &other_run {
            format!("vis-run-{pid}")
        } else {
            format!("vis-proj-{pid}")
        };
        for reference in [foreign.as_str(), &foreign[..12], name.as_str()] {
            // Inspect: answered as missing.
            let err = inspect(&engine, Kind::Container, reference, &a).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("No such container: {reference}"),
                "{what}"
            );
            // Kill and remove: refused, and the container is untouched.
            for (method, action, query) in [("POST", "/kill", ""), ("DELETE", "", "force=1&v=1")] {
                match act(
                    &engine,
                    method,
                    Kind::Container,
                    reference,
                    action,
                    query,
                    &a,
                ) {
                    Err(ActError::NotFound(_)) => {}
                    other => panic!("{what} {method}{action} was not refused: {other:?}"),
                }
            }
            assert!(running(foreign), "{what}'s container must still run");
        }
    }

    // Its own: visible, killable, removable.
    assert_eq!(
        resolve_owned(&engine, Kind::Container, &format!("vis-own-{pid}"), &a).unwrap(),
        own
    );
    assert!(inspect(&engine, Kind::Container, &own[..12], &a).is_ok());
    let killed = act(&engine, "POST", Kind::Container, &own, "/kill", "", &a).unwrap();
    assert_eq!(killed.status, 204);
    let removed = act(
        &engine,
        "DELETE",
        Kind::Container,
        &own,
        "",
        "force=1&v=1",
        &a,
    )
    .unwrap();
    assert_eq!(removed.status, 204);
    assert!(running(&other_run) && running(&other_project));
}

#[test]
fn a_run_sees_only_its_own_volumes_and_networks() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    let engine = Engine::from_env();
    let pid = std::process::id();
    for (run, tag) in [(run_id("a"), "a"), (run_id("b"), "b")] {
        let vol = format!("vis-vol-{tag}-{pid}");
        let net = format!("vis-net-{tag}-{pid}");
        for args in [
            vec!["volume", "create", vol.as_str()],
            vec!["network", "create", "--internal", net.as_str()],
        ] {
            let mut cmd = Command::new("docker");
            cmd.args(&args[..2])
                .args([
                    "--label",
                    &test_label(),
                    "--label",
                    &format!("{LABEL_RUN}={run}"),
                ])
                .args(&args[2..]);
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    let a = scope_for("a");
    let vols = list(&engine, Kind::Volume, &a, None, false).unwrap();
    let names: Vec<&str> = vols["Volumes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["Name"].as_str())
        .collect();
    assert_eq!(names, vec![format!("vis-vol-a-{pid}")]);
    let nets = list(&engine, Kind::Network, &a, None, false).unwrap();
    let names: Vec<&str> = nets
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["Name"].as_str())
        .collect();
    assert_eq!(names, vec![format!("vis-net-a-{pid}")]);
    let other_vol = format!("vis-vol-b-{pid}");
    let other_net = format!("vis-net-b-{pid}");
    assert!(inspect(&engine, Kind::Volume, &other_vol, &a).is_err());
    assert!(inspect(&engine, Kind::Network, &other_net, &a).is_err());
    assert!(matches!(
        act(&engine, "DELETE", Kind::Volume, &other_vol, "", "", &a),
        Err(ActError::NotFound(_))
    ));
    assert!(matches!(
        act(&engine, "DELETE", Kind::Network, &other_net, "", "", &a),
        Err(ActError::NotFound(_))
    ));
    assert!(inspect(&engine, Kind::Volume, &format!("vis-vol-a-{pid}"), &a).is_ok());
    assert!(inspect(&engine, Kind::Network, &format!("vis-net-a-{pid}"), &a).is_ok());
    let exists = |kind: &str, name: &str| {
        Command::new("docker")
            .args([kind, "inspect", name])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    };
    assert!(exists("volume", &other_vol) && exists("network", &other_net));
}
