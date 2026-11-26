//! Named extra build contexts for a `dockerfile:` image
//! (`forgectl-ci-image-named-build-contexts`).
//!
//! A project names a context in `ci.image_contexts`. The node maps each name
//! to a host directory (the grant). The build passes
//! `--build-context <name>=<dir>`, and the Dockerfile reaches it with
//! `COPY --from=<name> ...`. A name the node does not grant, or a granted
//! directory that is missing, refuses the build by name before docker runs.
//! The image tag covers a digest of every named context's content, so two
//! builds with the same Dockerfile and different context content never share
//! an image. The main build context (the worktree directory) is not
//! digested: it is the source of the run itself.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One named context resolved against the node grant: the directory exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildContext {
    pub name: String,
    pub dir: PathBuf,
}

/// Resolve the names a project asks for against the node `grants`. Refuses
/// by name, before docker runs, a name with no grant or a granted directory
/// that is not an existing directory.
pub fn resolve_build_contexts(
    named: &[String],
    grants: &BTreeMap<String, String>,
) -> Result<Vec<BuildContext>, String> {
    let mut out: Vec<BuildContext> = Vec::new();
    for name in named {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(format!(
                "ci.image_contexts: {name:?} is not a valid context name"
            ));
        }
        if out.iter().any(|c| &c.name == name) {
            continue;
        }
        let Some(dir) = grants.get(name) else {
            return Err(format!(
                "ci.image_contexts: this node does not grant the build context {name}; add it \
                 to the node's build_contexts"
            ));
        };
        let dir = PathBuf::from(dir);
        if !dir.is_dir() {
            return Err(format!(
                "ci.image_contexts: the build context {name} is granted as {}, which is not an \
                 existing directory",
                dir.display()
            ));
        }
        out.push(BuildContext {
            name: name.clone(),
            dir,
        });
    }
    Ok(out)
}

/// The `docker build` arguments for `contexts`, in order.
pub fn build_context_args(contexts: &[BuildContext]) -> Vec<String> {
    let mut args = Vec::new();
    for c in contexts {
        args.push("--build-context".to_string());
        args.push(format!("{}={}", c.name, c.dir.display()));
    }
    args
}

/// A hex SHA-256 over the sorted relative paths, kinds and bytes of every
/// entry under `dir`.
pub fn digest_dir(dir: &Path) -> Result<String, String> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    walk(dir, dir, &mut ctx)?;
    Ok(ring::digest::Context::finish(ctx)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn walk(root: &Path, dir: &Path, ctx: &mut ring::digest::Context) -> Result<(), String> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read build context {}: {e}", dir.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("cannot read build context {}: {e}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        ctx.update(rel.as_bytes());
        ctx.update(&[0]);
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&path)
                .map_err(|e| format!("cannot read link {}: {e}", path.display()))?;
            ctx.update(b"l");
            ctx.update(target.display().to_string().as_bytes());
        } else if meta.is_dir() {
            ctx.update(b"d");
            walk(root, &path, ctx)?;
        } else {
            ctx.update(b"f");
            let bytes =
                std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            ctx.update(&bytes);
        }
        ctx.update(&[0]);
    }
    Ok(())
}

/// The bytes the image tag hashes: the Dockerfile, then each named context's
/// name and content digest. With no contexts it is the Dockerfile alone, so
/// every existing tag is unchanged.
pub fn tag_input(dockerfile: &[u8], contexts: &[BuildContext]) -> Result<Vec<u8>, String> {
    let mut bytes = dockerfile.to_vec();
    for c in contexts {
        bytes.extend_from_slice(format!("\0context {} {}", c.name, digest_dir(&c.dir)?).as_bytes());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bctx-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn grants(name: &str, dir: &Path) -> BTreeMap<String, String> {
        BTreeMap::from([(name.to_string(), dir.display().to_string())])
    }

    #[test]
    fn a_granted_existing_directory_resolves_to_a_build_context_argument() {
        let dir = scratch("ok");
        let got = resolve_build_contexts(&["web".into()], &grants("web", &dir)).unwrap();
        assert_eq!(
            build_context_args(&got),
            vec![
                "--build-context".to_string(),
                format!("web={}", dir.display())
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_context_named_but_not_granted_is_refused_by_name() {
        let err = resolve_build_contexts(&["web".into()], &BTreeMap::new()).unwrap_err();
        assert!(
            err.contains("does not grant the build context web"),
            "{err}"
        );
    }

    #[test]
    fn a_granted_directory_that_is_missing_is_refused_by_name() {
        let dir = scratch("gone");
        let missing = dir.join("nope");
        let err = resolve_build_contexts(&["web".into()], &grants("web", &missing)).unwrap_err();
        assert!(err.contains("build context web"), "{err}");
        assert!(err.contains("not an existing directory"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_context_name_is_refused() {
        let err = resolve_build_contexts(&["a b".into()], &BTreeMap::new()).unwrap_err();
        assert!(err.contains("not a valid context name"), "{err}");
    }

    #[test]
    fn different_context_content_gives_a_different_tag_input() {
        let dir = scratch("tag");
        std::fs::write(dir.join("f"), b"one").unwrap();
        let ctxs = resolve_build_contexts(&["web".into()], &grants("web", &dir)).unwrap();
        let a = tag_input(b"FROM scratch\n", &ctxs).unwrap();
        std::fs::write(dir.join("f"), b"two").unwrap();
        let b = tag_input(b"FROM scratch\n", &ctxs).unwrap();
        assert_ne!(a, b);
        assert_eq!(
            tag_input(b"FROM scratch\n", &[]).unwrap(),
            b"FROM scratch\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
