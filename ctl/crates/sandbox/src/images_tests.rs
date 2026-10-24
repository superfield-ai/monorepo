//! `ctl-docker-image-retention`: only the current sandbox tag survives a prune.

use crate::images::{current_tag, prune_with, superseded, tag_for_bytes, ImagePrune};
use std::cell::RefCell;
use std::process::Command;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[test]
fn every_sandbox_tag_but_the_current_one_is_superseded() {
    let listed = s(&[
        "forge-sandbox/aaaa:latest",
        "forge-sandbox/bbbb:latest",
        "forge-sandbox-gate:latest",
        "ubuntu:24.04",
    ]);
    let keep = s(&["forge-sandbox/bbbb"]);
    assert_eq!(
        superseded(&listed, &keep),
        s(&["forge-sandbox/aaaa:latest"])
    );
}

#[test]
fn the_tag_a_dockerfile_resolves_to_follows_its_bytes() {
    let dir = std::env::temp_dir().join(format!("img-ret-tag-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Dockerfile"), b"FROM scratch\n").unwrap();
    let base = dir.display().to_string();
    let tag = current_tag("dockerfile:Dockerfile", Some(&base)).unwrap();
    assert_eq!(tag, tag_for_bytes(b"FROM scratch\n"));
    assert_eq!(current_tag("ubuntu:24.04", None), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_image_docker_refuses_to_remove_is_kept_not_an_error() {
    let listed = s(&["forge-sandbox/old1:latest", "forge-sandbox/busy:latest"]);
    let report = prune_with(&[], false, &|| listed.clone(), &|img| {
        if img.contains("busy") {
            Err("image is being used by running container".into())
        } else {
            Ok(())
        }
    });
    assert_eq!(report.removed, s(&["forge-sandbox/old1:latest"]));
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].0, "forge-sandbox/busy:latest");
}

#[test]
fn a_dry_run_removes_nothing() {
    let calls = RefCell::new(0);
    let report = prune_with(
        &s(&["forge-sandbox/cur"]),
        true,
        &|| s(&["forge-sandbox/old:latest", "forge-sandbox/cur:latest"]),
        &|_| {
            *calls.borrow_mut() += 1;
            Ok(())
        },
    );
    assert_eq!(*calls.borrow(), 0);
    assert_eq!(
        report,
        ImagePrune {
            removed: s(&["forge-sandbox/old:latest"]),
            kept: vec![]
        }
    );
}

fn build(tag: &str, dockerfile: &str, dir: &std::path::Path) -> bool {
    let path = dir.join(format!("Dockerfile.{}", tag.replace('/', "_")));
    std::fs::write(&path, dockerfile).unwrap();
    Command::new("docker")
        .args(["build", "-q", "-f"])
        .arg(&path)
        .args(["-t", tag])
        .arg(dir)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Two real builds from two Dockerfile versions, then the real prune. The
/// tags are unique to this test and the listing is narrowed to them, so no
/// image of the host's own is touched. Needs a docker that can build, which
/// the CI lane's proxy may refuse: listed in ci/not-run-in-ci.tsv.
#[test]
fn after_two_dockerfile_versions_only_the_current_tag_remains() {
    if !crate::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let dir = std::env::temp_dir().join(format!("img-ret-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let id = std::process::id();
    let v1 = tag_for_bytes(format!("FROM scratch\nLABEL retention=v1-{id}\n").as_bytes());
    let v2 = tag_for_bytes(format!("FROM scratch\nLABEL retention=v2-{id}\n").as_bytes());
    let ok = build(
        &v1,
        &format!("FROM scratch\nLABEL retention=v1-{id}\n"),
        &dir,
    ) && build(
        &v2,
        &format!("FROM scratch\nLABEL retention=v2-{id}\n"),
        &dir,
    );
    if !ok {
        let _ = std::fs::remove_dir_all(&dir);
        forge_test_skip::skipping!("docker cannot build here");
        return;
    }
    let mine = [format!("{v1}:latest"), format!("{v2}:latest")];
    let present = || -> Vec<String> {
        let out = Command::new("docker")
            .args(["image", "ls", "--format", "{{.Repository}}:{{.Tag}}"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| mine.iter().any(|m| m == l))
            .map(String::from)
            .collect()
    };
    assert_eq!(present().len(), 2);
    let report = prune_with(std::slice::from_ref(&v2), false, &present, &|img| {
        let o = Command::new("docker")
            .args(["rmi", img])
            .output()
            .map_err(|e| e.to_string())?;
        if o.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&o.stderr).into())
        }
    });
    assert_eq!(report.removed, vec![format!("{v1}:latest")]);
    assert_eq!(present(), vec![format!("{v2}:latest")]);
    let _ = Command::new("docker").args(["rmi", &v2]).output();
    let _ = std::fs::remove_dir_all(&dir);
}
