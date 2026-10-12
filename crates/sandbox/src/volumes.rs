//! Anonymous docker volumes: never created, always disposed
//! (`ci-volumes-disposed-and-deduped`).
//!
//! An image that declares `VOLUME <path>` gets a fresh anonymous volume at
//! that path for every container docker runs from it, unless the caller
//! mounted something there first. The monorepo's CI image declares one for
//! its nested dockerd's data root, and every removal path in this workspace
//! was `docker rm -f` — which, measured on 2026-10-12, leaves that volume
//! behind. About 12,800 of them had accumulated under the docker root
//! before anyone noticed.
//!
//! Two rules, both enforced here so every caller gets the same answer:
//!
//! - **Prevention.** [`declared_volumes`] reads what an image declares and
//!   [`uncovered_volume_paths`] names the paths nothing in the argv covers
//!   yet. Callers mount an ephemeral host directory at each one (the same
//!   `ci.cache` `ephemeral: true` mechanism, under the state root), so no
//!   anonymous volume is created at all. An explicit `ci.cache` entry at
//!   the path wins, because it counts as cover.
//! - **Disposal.** [`container_rm_args`] is the one spelling of container
//!   removal: `rm -f -v`, so a volume that was created anyway goes with the
//!   container. [`sweep_dangling_anonymous_volumes`] catches the ones an
//!   older build already left: dangling, *and* carrying docker's own
//!   `com.docker.volume.anonymous` label — a named volume is somebody's
//!   data and is never touched.

use std::path::Path;
use std::process::Command;

/// The label docker puts on every volume it creates for a `VOLUME`
/// declaration or a bare `-v /path`. The sweep filters on it so a volume a
/// person made on purpose, by name, is never a candidate.
pub const ANONYMOUS_VOLUME_LABEL: &str = "com.docker.volume.anonymous";

/// The `docker` argv that removes a container and its anonymous volumes.
/// `-v` is the whole point: without it docker keeps the volume, by design.
pub fn container_rm_args(container_id: &str) -> Vec<String> {
    vec![
        "rm".to_string(),
        "-f".to_string(),
        "-v".to_string(),
        container_id.to_string(),
    ]
}

/// The paths `image` declares as `VOLUME`s, from `docker image inspect`.
/// Empty when the image cannot be inspected: a missing image fails later,
/// at `docker run`, with docker's own message, and this function has no
/// better one.
pub fn declared_volumes(image: &str) -> Vec<String> {
    let output = Command::new("docker")
        .args([
            "image",
            "inspect",
            "--format",
            "{{json .Config.Volumes}}",
            image,
        ])
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_declared_volumes(&String::from_utf8_lossy(&output.stdout))
}

/// `{{json .Config.Volumes}}` is a map from path to an empty object, or the
/// literal `null` when the image declares nothing.
pub fn parse_declared_volumes(json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json.trim()) else {
        return Vec::new();
    };
    let Some(map) = value.as_object() else {
        return Vec::new();
    };
    let mut paths: Vec<String> = map.keys().cloned().collect();
    paths.sort();
    paths
}

/// The declared paths that neither `docker_args` nor `volumes` already
/// mounts over. A path is covered by a `-v`/`--volume` spec whose
/// destination is the path, a `--mount` whose `dst=`/`destination=`/
/// `target=` is the path, or a `--tmpfs` at the path. Comparison is on the
/// path with any trailing slash removed, both sides.
pub fn uncovered_volume_paths(
    declared: &[String],
    docker_args: &[String],
    volumes: &[String],
) -> Vec<String> {
    let mut covered: Vec<String> = volumes.iter().filter_map(|s| volume_spec_dst(s)).collect();
    let mut args = docker_args.iter().peekable();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if arg.starts_with("--") => (flag, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let value = |args: &mut std::iter::Peekable<std::slice::Iter<String>>| {
            inline.clone().or_else(|| args.next().cloned())
        };
        match flag {
            "-v" | "--volume" => {
                if let Some(dst) = value(&mut args).and_then(|v| volume_spec_dst(&v)) {
                    covered.push(dst);
                }
            }
            "--mount" => {
                if let Some(dst) = value(&mut args).and_then(|v| mount_spec_dst(&v)) {
                    covered.push(dst);
                }
            }
            "--tmpfs" => {
                if let Some(spec) = value(&mut args) {
                    covered.push(normalize(spec.split(':').next().unwrap_or("")));
                }
            }
            _ => {}
        }
    }
    declared
        .iter()
        .map(|p| normalize(p))
        .filter(|p| !p.is_empty() && !covered.contains(p))
        .collect()
}

/// `src:dst[:opts]` → `dst`; a bare `dst` (docker's own anonymous-volume
/// shorthand) → `dst`.
fn volume_spec_dst(spec: &str) -> Option<String> {
    let mut parts = spec.split(':');
    let first = parts.next()?;
    let dst = match parts.next() {
        Some(second) if second.starts_with('/') => second,
        Some(_) | None => first,
    };
    Some(normalize(dst))
}

fn mount_spec_dst(spec: &str) -> Option<String> {
    spec.split(',').find_map(|kv| {
        let (key, value) = kv.split_once('=')?;
        matches!(key.trim(), "dst" | "destination" | "target").then(|| normalize(value))
    })
}

fn normalize(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.len() > 1 {
        trimmed.trim_end_matches('/').to_string()
    } else {
        trimmed.to_string()
    }
}

/// What [`sweep_dangling_anonymous_volumes`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VolumeSweep {
    /// Volumes removed.
    pub removed: usize,
    /// Bytes under their mountpoints that this process could read before
    /// removing them. Docker's root is usually root-owned, so an unprivileged
    /// caller reports 0 here while still removing the volumes.
    pub bytes: u64,
}

/// Remove every volume that is dangling (no container references it) *and*
/// labeled anonymous by docker. Nothing else is a candidate: a named volume,
/// dangling or not, is left alone, and a volume a running container holds
/// is not dangling. Silent when docker is absent.
pub fn sweep_dangling_anonymous_volumes() -> VolumeSweep {
    let listed = Command::new("docker")
        .args([
            "volume",
            "ls",
            "-q",
            "--filter",
            "dangling=true",
            "--filter",
            &format!("label={ANONYMOUS_VOLUME_LABEL}"),
        ])
        .output();
    let Ok(listed) = listed else {
        return VolumeSweep::default();
    };
    if !listed.status.success() {
        return VolumeSweep::default();
    }
    let ids: Vec<String> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    if ids.is_empty() {
        return VolumeSweep::default();
    }
    let mut sweep = VolumeSweep::default();
    // One rm per batch: a 12,000-volume backlog is 12,000 forks otherwise.
    for batch in ids.chunks(200) {
        let bytes: u64 = mountpoints(batch)
            .iter()
            .map(|p| dir_bytes(Path::new(p)))
            .sum();
        let removed = Command::new("docker")
            .arg("volume")
            .arg("rm")
            .args(batch)
            .output();
        if let Ok(removed) = removed {
            // `docker volume rm` prints each id it removed, one per line,
            // and names the ones it refused on stderr.
            let count = String::from_utf8_lossy(&removed.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count();
            sweep.removed += count;
            if count == batch.len() {
                sweep.bytes += bytes;
            }
        }
    }
    sweep
}

fn mountpoints(ids: &[String]) -> Vec<String> {
    let output = Command::new("docker")
        .args(["volume", "inspect", "--format", "{{.Mountpoint}}"])
        .args(ids)
        .output();
    match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn dir_bytes(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let Ok(meta) = entry.metadata() else {
                return 0;
            };
            if meta.is_dir() {
                dir_bytes(&entry.path())
            } else {
                meta.len()
            }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| i.to_string()).collect()
    }

    #[test]
    fn container_removal_always_removes_its_anonymous_volumes() {
        assert_eq!(container_rm_args("abc"), s(&["rm", "-f", "-v", "abc"]));
    }

    #[test]
    fn declared_volumes_parse_docker_inspect_output() {
        assert_eq!(
            parse_declared_volumes(r#"{"/var/lib/forge-dind":{},"/data":{}}"#),
            s(&["/data", "/var/lib/forge-dind"])
        );
        assert!(parse_declared_volumes("null\n").is_empty());
        assert!(parse_declared_volumes("").is_empty());
    }

    #[test]
    fn a_declared_path_nothing_mounts_is_uncovered() {
        let declared = s(&["/var/lib/forge-dind"]);
        assert_eq!(
            uncovered_volume_paths(&declared, &[], &[]),
            s(&["/var/lib/forge-dind"])
        );
    }

    #[test]
    fn every_mount_spelling_covers_its_destination() {
        let declared = s(&["/a", "/b", "/c", "/d", "/e/", "/f"]);
        let args = s(&[
            "-v",
            "/host/a:/a",
            "--volume=/host/b:/b:ro",
            "--mount",
            "type=bind,src=/host/c,dst=/c",
            "--mount=type=tmpfs,target=/d",
            "--tmpfs",
            "/e:size=64m",
        ]);
        let volumes = s(&["/host/f:/f"]);
        assert!(uncovered_volume_paths(&declared, &args, &volumes).is_empty());
    }

    #[test]
    fn a_mount_elsewhere_does_not_cover_the_declared_path() {
        let declared = s(&["/var/lib/forge-dind"]);
        let args = s(&["-v", "/host/cache:/usr/local/cargo/registry"]);
        assert_eq!(
            uncovered_volume_paths(&declared, &args, &[]),
            s(&["/var/lib/forge-dind"])
        );
    }

    #[test]
    fn no_declaration_means_nothing_to_cover() {
        assert!(uncovered_volume_paths(&[], &s(&["-v", "/x:/y"]), &[]).is_empty());
    }

    /// The disposal half against a real daemon: a `VOLUME` image run and
    /// removed through [`container_rm_args`] leaves no volume behind, and
    /// the sweep removes a dangling anonymous volume while leaving a named
    /// one. Skipped where this host has no docker.
    #[test]
    fn real_docker_rm_v_disposes_and_sweep_spares_named_volumes() {
        if !crate::docker_available() {
            eprintln!("skipping: no docker on this host");
            return;
        }
        let tag = format!("forge-sandbox-voltest:{}", std::process::id());
        let dir =
            std::env::temp_dir().join(format!("forge-sandbox-voltest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Dockerfile"), "FROM alpine:3\nVOLUME /data\n").unwrap();
        let built = Command::new("docker")
            .args(["build", "-q", "-t", &tag])
            .arg(&dir)
            .output()
            .unwrap();
        if !built.status.success() {
            eprintln!(
                "skipping: cannot build the scratch image: {}",
                String::from_utf8_lossy(&built.stderr)
            );
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let volume_of = |container: &str| -> String {
            let out = Command::new("docker")
                .args([
                    "inspect",
                    "--format",
                    r#"{{range .Mounts}}{{if eq .Type "volume"}}{{.Name}}{{end}}{{end}}"#,
                    container,
                ])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let volume_exists = |name: &str| -> bool {
            Command::new("docker")
                .args(["volume", "inspect", name])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };

        // Disposal: rm -f -v takes the anonymous volume with the container.
        let created = Command::new("docker")
            .args(["create", &tag, "true"])
            .output()
            .unwrap();
        let id = String::from_utf8_lossy(&created.stdout).trim().to_string();
        let anon = volume_of(&id);
        assert!(
            !anon.is_empty(),
            "the image declares a VOLUME, so docker made one"
        );
        let args = container_rm_args(&id);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        assert!(Command::new("docker")
            .args(&args)
            .status()
            .unwrap()
            .success());
        assert!(
            !volume_exists(&anon),
            "rm -f -v must remove the anonymous volume"
        );

        // Sweep: a dangling anonymous volume goes, a dangling named one stays.
        let created = Command::new("docker")
            .args(["create", &tag, "true"])
            .output()
            .unwrap();
        let id = String::from_utf8_lossy(&created.stdout).trim().to_string();
        let dangling = volume_of(&id);
        assert!(Command::new("docker")
            .args(["rm", "-f", &id])
            .status()
            .unwrap()
            .success());
        assert!(
            volume_exists(&dangling),
            "plain rm -f leaves it — the bug this test guards"
        );
        let named = format!("forge-sandbox-voltest-named-{}", std::process::id());
        assert!(Command::new("docker")
            .args(["volume", "create", &named])
            .status()
            .unwrap()
            .success());

        let sweep = sweep_dangling_anonymous_volumes();

        let dangling_gone = !volume_exists(&dangling);
        let named_kept = volume_exists(&named);
        let _ = Command::new("docker")
            .args(["volume", "rm", &named])
            .status();
        let _ = Command::new("docker").args(["rmi", &tag]).status();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(dangling_gone, "{sweep:?}");
        assert!(named_kept, "a named volume is never swept: {sweep:?}");
        assert!(sweep.removed >= 1, "{sweep:?}");
    }
}
