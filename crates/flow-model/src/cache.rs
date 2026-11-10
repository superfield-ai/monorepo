//! The shape check for a step's `cache:` list.
//!
//! [`CacheMount`] is the declaration type and lives in [`crate::types`]. Preparing the mounts for a
//! container (host directories, `-v` flags) is `forge-core`'s `cache` module, which re-exports this
//! check so `forge_core::cache::validate_mounts` keeps resolving.

use crate::types::CacheMount;

/// A `cache:` list is well-formed: every mount has a name, at least one
/// path, no path is blank, and no two mounts on the same step share a name
/// (which would make them the same host directory under two different
/// declarations, silently). This is a parse-time shape check, the same kind
/// `crate::capability_names::validate_names` is for `capabilities:` —
/// callers prefix the returned message with whatever "file"/"step" context
/// they have, because a plan-config caller and a flow-parse caller each name
/// that context differently.
pub fn validate_mounts(mounts: &[CacheMount]) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    for mount in mounts {
        if mount.name.is_empty() {
            return Err("a cache mount has no 'name'".to_string());
        }
        if !seen.insert(mount.name.as_str()) {
            return Err(format!(
                "cache '{}' is declared more than once on the same step",
                mount.name
            ));
        }
        if mount.paths.is_empty() {
            return Err(format!(
                "cache '{}' declares no 'paths' to persist",
                mount.name
            ));
        }
        if mount.paths.iter().any(|p| p.trim().is_empty()) {
            return Err(format!("cache '{}' declares an empty path", mount.name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(name: &str, paths: &[&str]) -> CacheMount {
        CacheMount {
            name: name.to_string(),
            key: "k".to_string(),
            paths: paths.iter().map(|p| p.to_string()).collect(),
            ephemeral: false,
            read_only: false,
        }
    }

    #[test]
    fn refuses_an_empty_name_no_paths_a_blank_path_and_a_duplicate_name() {
        assert!(validate_mounts(&[mount("", &["/x"])])
            .unwrap_err()
            .contains("name"));
        assert!(validate_mounts(&[mount("cargo", &[])])
            .unwrap_err()
            .contains("paths"));
        assert!(validate_mounts(&[mount("cargo", &["  "])])
            .unwrap_err()
            .contains("empty path"));
        let dup = validate_mounts(&[mount("cargo", &["/x"]), mount("cargo", &["/y"])]).unwrap_err();
        assert!(dup.contains("cargo"), "{dup}");
        assert!(validate_mounts(&[mount("cargo", &["/x"])]).is_ok());
    }
}
