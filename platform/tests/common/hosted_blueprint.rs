//! The Platform deployment that runs Blueprint audits on the host target, shared by `hosted_blueprint_audit.rs` and
//! `hosted_owner_repos_dataset.rs`: the release cut from this checkout, the image that carries it with bun, the edge
//! that pins it by manifest hash, and a claimed customer that talks to the target over TLS.

// Each test file compiles this module on its own and uses part of it.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::deployed::*;
use crate::host_target::*;
use crate::support::*;
use melt_runtime::Digest;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

pub const PROFILE: &str = "blueprint-deterministic";
pub const PRICES_JSON: &str = r#"{"version":1,"currency":"USD","prices":[{"service":"audit","unit":"run","unit_price_minor":5}]}"#;
pub const RELEASE_AT: &str = "opt/blueprint-release";

pub fn repo_root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .unwrap()
        .to_path_buf()
}

pub fn head_of(repo: &Path) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Where the release cut finds the `yaml` package: this checkout's `blueprint/node_modules`, then `NODE_PATH`.
pub fn node_path() -> String {
    let mut paths = vec![repo_root().join("blueprint/node_modules")];
    if let Some(p) = std::env::var_os("NODE_PATH") {
        paths.extend(std::env::split_paths(&p));
    }
    std::env::join_paths(paths)
        .unwrap()
        .to_string_lossy()
        .to_string()
}

/// Cut a release of this checkout's commit with the real command. Answers the manifest digest to pin.
pub fn cut_release(out: &Path) -> String {
    let res = Command::new(
        &*std::env::var("CARGO_BIN_EXE_superfield-platform")
            .unwrap()
            .leak(),
    )
    .env("NODE_PATH", node_path())
    .args(["blueprint-release", "--repo"])
    .arg(repo_root())
    .args(["--rev", &head_of(&repo_root()), "--out"])
    .arg(out)
    .output()
    .unwrap();
    assert!(
        res.status.success(),
        "{}",
        String::from_utf8_lossy(&res.stderr)
    );
    hex::encode(Sha256::digest(
        fs::read(out.join("blueprint-release.json")).unwrap(),
    ))
}

pub fn path_of(e: &Entry) -> &str {
    match e {
        Entry::Dir(p) | Entry::Whiteout(p) | Entry::Opaque(p) | Entry::Symlink(p, _) => p,
        Entry::File(p, _, _) => p,
    }
}

/// The Platform image with the Blueprint release in a layer of its own, and bun with its libraries when
/// `with_bun`. The libraries the Platform layer already holds are not added twice.
pub fn image_with_release(release: &Path, with_bun: bool) -> Image {
    let mut image = platform_image("blueprint-1");
    let have: BTreeSet<String> = image
        .layers
        .iter()
        .flatten()
        .map(|e| path_of(e).to_string())
        .collect();
    let mut seen = have.clone();
    let mut layer: Vec<Entry> = Vec::new();
    let mut dir = |layer: &mut Vec<Entry>, at: &str| {
        if seen.insert(at.to_string()) {
            layer.push(Entry::Dir(leak(at.to_string())));
        }
    };
    dir(&mut layer, "opt");
    dir(&mut layer, RELEASE_AT);
    let mut names: Vec<_> = fs::read_dir(release)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for n in names {
        layer.push(file(
            &format!("{RELEASE_AT}/{n}"),
            &fs::read(release.join(&n)).unwrap(),
            0o644,
        ));
    }
    if with_bun {
        let bun = fs::canonicalize(which("bun")).unwrap();
        let mut files: Vec<(PathBuf, String)> = vec![(bun.clone(), "usr/bin/bun".into())];
        let mut links: Vec<(String, String)> = Vec::new();
        for (printed, real) in libraries(&bun) {
            let real_at = real
                .strip_prefix("/")
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if !have.contains(&real_at) && !files.iter().any(|(_, at)| *at == real_at) {
                files.push((real.clone(), real_at.clone()));
            }
            let by_name = through_top_link(&printed);
            let by_name_at = by_name
                .strip_prefix("/")
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if by_name_at != real_at && !have.contains(&by_name_at) {
                links.push((by_name_at.clone(), relative_link(&by_name_at, &real_at)));
            }
        }
        for (_, at) in &files {
            let mut parent = Path::new(at).parent();
            while let Some(p) = parent.filter(|p| !p.as_os_str().is_empty()) {
                dir(&mut layer, &p.to_string_lossy());
                parent = p.parent();
            }
        }
        for (host, at) in &files {
            layer.push(file(at, &fs::read(host).unwrap(), 0o755));
        }
        let mut done = BTreeSet::new();
        for (at, target) in links {
            if done.insert(at.clone()) {
                layer.push(Entry::Symlink(leak(at), leak(target)));
            }
        }
    }
    image.layers.push(layer);
    image
}

/// The edge on the host target with the release pinned by manifest hash. The release directory is in the image.
pub fn blueprint_edge(
    h: &Host,
    t: &HostTarget,
    digest: &Digest,
    token: &Path,
    pin: &str,
) -> String {
    edge(
        h,
        t,
        digest,
        token,
        &format!(
            "      PLATFORM_BLUEPRINT_RELEASE_DIR: /{RELEASE_AT}\n      PLATFORM_BLUEPRINT_RELEASE_DIGEST: {pin}\n      PLATFORM_BLUEPRINT_TIMEOUT_SECS: '60'\n      PLATFORM_DISPATCH_CLAIM_TTL_SECS: '120'\n"
        ),
    )
}

pub fn ok(r: Result<(u16, String), String>) -> (u16, Value) {
    let (s, b) = r.unwrap_or_else(|e| panic!("{e}"));
    (s, serde_json::from_str(&b).unwrap_or(Value::String(b)))
}

/// A customer on the target: a paired browser, a claimed agent, and its tenant.
pub struct Customer {
    pub token: String,
    pub tenant: String,
}

pub fn claim(t: &HostTarget) -> Customer {
    let browser = crate::common::browser::Browser::new();
    let (s, paired) = ok(t.curl(
        &t.ca,
        "POST",
        "/v1/pairings",
        "",
        &json!({ "public_key": browser.public_b64() }).to_string(),
    ));
    assert_eq!(s, 201, "pair: {paired}");
    let address = paired["address"].as_str().unwrap().to_string();
    let token = crate::common::recovery::claim_with(&address, |path, body| {
        t.curl(&t.ca, "POST", path, "", &body.to_string())
            .unwrap_or_else(|e| panic!("{e}"))
    })
    .token;
    let (s, me) = ok(t.curl(&t.ca, "GET", "/v1/me", &token, ""));
    assert_eq!(s, 200, "{me}");
    Customer {
        token,
        tenant: me["tenant_id"].as_str().unwrap().to_string(),
    }
}

pub fn post(t: &HostTarget, c: &Customer, path: &str, body: Value) -> (u16, Value) {
    ok(t.curl(&t.ca, "POST", path, &c.token, &body.to_string()))
}

pub fn get(t: &HostTarget, c: &Customer, path: &str) -> (u16, Value) {
    ok(t.curl(&t.ca, "GET", path, &c.token, ""))
}

pub fn deploy_ok(h: &Host, spec: &str) {
    let run = h.deploy(spec);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(run.text.contains("is running"), "{}", run.text);
}
