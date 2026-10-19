//! Where a mount is, for a service on a launcher tier with no mount namespace.
//!
//! melt-runtime's unprivileged tier cannot place a mount at its target path. It sets `MELT_MOUNT_<TARGET>` to the
//! host source path instead (`/run/secrets` is `MELT_MOUNT_RUN_SECRETS`). A service resolves an in-container path
//! through [`host_path`], so the same setting works on every tier: where no variable is set, the path is unchanged.
//! See `melt/docs/design/runtime-unprivileged.md`, "What was built".

use std::path::{Path, PathBuf};

/// The environment variable that names a mount target's host path: `/run/secrets` is `MELT_MOUNT_RUN_SECRETS`.
/// Every character that is not an ASCII letter or digit becomes `_`.
pub fn var(target: &str) -> String {
    let body: String = target
        .trim_matches('/')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("MELT_MOUNT_{body}")
}

/// The host path of `path`, as the service sees it. The longest leading directory of an absolute `path` whose
/// variable `get` returns is replaced by that variable's value. A relative path, or one under no mount, is
/// returned unchanged. `get` is the environment lookup, passed in so tests never change the process environment.
pub fn host_path(path: &Path, get: impl Fn(&str) -> Option<String>) -> PathBuf {
    if !path.is_absolute() {
        return path.to_path_buf();
    }
    for target in path.ancestors() {
        if target.parent().is_none() {
            break;
        }
        let Some(source) = get(&var(&target.to_string_lossy())).filter(|v| !v.is_empty()) else {
            continue;
        };
        let rest = path.strip_prefix(target).unwrap_or(Path::new(""));
        return if rest.as_os_str().is_empty() {
            PathBuf::from(source)
        } else {
            Path::new(&source).join(rest)
        };
    }
    path.to_path_buf()
}

/// [`host_path`] with the process environment.
pub fn host_path_env(path: &Path) -> PathBuf {
    host_path(path, |k| std::env::var(k).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn vars<'a>(set: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: BTreeMap<&str, &str> = set.iter().copied().collect();
        move |k| map.get(k).map(|v| v.to_string())
    }

    #[test]
    fn a_target_names_its_variable() {
        assert_eq!(var("/run/secrets"), "MELT_MOUNT_RUN_SECRETS");
        assert_eq!(var("/var/lib/pg-data"), "MELT_MOUNT_VAR_LIB_PG_DATA");
        assert_eq!(var("/data/"), "MELT_MOUNT_DATA");
    }

    #[test]
    fn a_path_under_a_mount_is_moved_to_its_host_source() {
        let set = [
            ("MELT_MOUNT_RUN_SECRETS", "/home/u/c/secrets"),
            ("MELT_MOUNT_DATA", "/home/u/c/volumes/data"),
        ];
        assert_eq!(
            host_path(Path::new("/run/secrets/token"), vars(&set)),
            PathBuf::from("/home/u/c/secrets/token")
        );
        assert_eq!(
            host_path(Path::new("/data"), vars(&set)),
            PathBuf::from("/home/u/c/volumes/data")
        );
        assert_eq!(
            host_path(Path::new("/data/repos/a"), vars(&set)),
            PathBuf::from("/home/u/c/volumes/data/repos/a")
        );
    }

    #[test]
    fn the_longest_mount_wins() {
        let set = [
            ("MELT_MOUNT_RUN", "/h/run"),
            ("MELT_MOUNT_RUN_SECRETS", "/h/secrets"),
        ];
        assert_eq!(
            host_path(Path::new("/run/secrets/token"), vars(&set)),
            PathBuf::from("/h/secrets/token")
        );
        assert_eq!(
            host_path(Path::new("/run/other"), vars(&set)),
            PathBuf::from("/h/run/other")
        );
    }

    #[test]
    fn a_path_under_no_mount_or_a_relative_path_is_unchanged() {
        let set = [("MELT_MOUNT_DATA", "/h/data")];
        assert_eq!(
            host_path(Path::new("/etc/passwd"), vars(&set)),
            PathBuf::from("/etc/passwd")
        );
        assert_eq!(
            host_path(Path::new("data/repos"), vars(&set)),
            PathBuf::from("data/repos")
        );
        assert_eq!(
            host_path(Path::new("/data"), vars(&[("MELT_MOUNT_DATA", "")])),
            PathBuf::from("/data")
        );
    }
}
