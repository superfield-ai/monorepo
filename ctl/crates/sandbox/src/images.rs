//! Superseded sandbox images are removed (`ctl-docker-image-retention`).
//!
//! [`crate::resolve_image_in`] tags every build `forge-sandbox/<fnv of the
//! Dockerfile bytes>`. A Dockerfile edit therefore leaves the old tag behind,
//! about 3.9 GB each, and nothing removed it. The retention policy is one
//! rule: after a build, and under `forgectl ci prune`, every `forge-sandbox/*`
//! tag except the ones the current Dockerfiles resolve to is removed. A tag a
//! container still uses is kept: `docker rmi` refuses it (no `-f` here), and
//! the refusal is read as "keep", never as an error.

use std::path::Path;
use std::process::Command;

/// Repository prefix of every tag [`crate::resolve_image_in`] builds.
pub const SANDBOX_IMAGE_PREFIX: &str = "forge-sandbox/";

/// What a prune did, or with `dry_run` would do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImagePrune {
    /// Superseded tags that were (or would be) removed.
    pub removed: Vec<String>,
    /// Superseded tags docker refused to remove, with its reason (in use).
    pub kept: Vec<(String, String)>,
}

/// The tag a Dockerfile's bytes resolve to.
pub(crate) fn tag_for_bytes(bytes: &[u8]) -> String {
    format!("{SANDBOX_IMAGE_PREFIX}{:016x}", crate::fnv1a(bytes))
}

/// The tag an `image` spec resolves to, without building it. `None` when the
/// spec is not a `dockerfile:` one or its file cannot be read. Paths resolve
/// against `dir` the way [`crate::resolve_image_in`] resolves them.
pub fn current_tag(image: &str, dir: Option<&str>) -> Option<String> {
    let spec = image.strip_prefix(crate::DOCKERFILE_PREFIX)?;
    let path = spec.split_once(':').map_or(spec, |(p, _)| p);
    let path = match dir {
        Some(base) => Path::new(base).join(path),
        None => path.into(),
    };
    std::fs::read(path).ok().map(|b| tag_for_bytes(&b))
}

/// Of the `listed` image references, the sandbox ones not in `keep`.
/// A reference is `repo:tag`; `keep` names repos (`forge-sandbox/<hash>`) or
/// full references, and either spelling protects the image.
pub fn superseded(listed: &[String], keep: &[String]) -> Vec<String> {
    let mut out: Vec<String> = listed
        .iter()
        .filter(|r| r.starts_with(SANDBOX_IMAGE_PREFIX))
        .filter(|r| {
            let repo = r.rsplit_once(':').map_or(r.as_str(), |(repo, _)| repo);
            !keep.iter().any(|k| k == repo || k == *r)
        })
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The policy over an injected docker: `list` names every image reference,
/// `rmi` removes one and returns docker's refusal on failure.
pub fn prune_with(
    keep: &[String],
    dry_run: bool,
    list: &dyn Fn() -> Vec<String>,
    rmi: &dyn Fn(&str) -> Result<(), String>,
) -> ImagePrune {
    let mut report = ImagePrune::default();
    for image in superseded(&list(), keep) {
        if dry_run {
            report.removed.push(image);
            continue;
        }
        match rmi(&image) {
            Ok(()) => report.removed.push(image),
            Err(why) => report.kept.push((image, why)),
        }
    }
    report
}

fn docker_list() -> Vec<String> {
    let out = Command::new("docker")
        .args(["image", "ls", "--format", "{{.Repository}}:{{.Tag}}"])
        .args(["--filter", "reference=forge-sandbox/*"])
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    }
}

fn docker_rmi(image: &str) -> Result<(), String> {
    let out = Command::new("docker")
        .args(["rmi", image])
        .output()
        .map_err(|e| format!("cannot run docker rmi: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Remove every superseded `forge-sandbox/*` image from the local docker,
/// keeping the ones named in `keep`. Never forces, so an image a container
/// uses stays.
pub fn prune_superseded(keep: &[String], dry_run: bool) -> ImagePrune {
    prune_with(keep, dry_run, &docker_list, &docker_rmi)
}
