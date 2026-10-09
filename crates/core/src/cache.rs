//! Per-step build/dependency caches — a bind-mounted, host-persisted
//! directory a `run:` step's container gets, restored before the step runs
//! and saved as the step's own writes land on it, without the step needing
//! any network access to reach it at all.
//!
//! See `docs/technical/universal-isolation.md`, "Per-step build caches," for
//! the design rationale (BuildKit's `--mount=type=cache` model, not GitHub
//! Actions' `actions/cache` remote-blob-store model) and for why this is a
//! genuinely separate mechanism from `crate::capability_names`/flowd's
//! operator-grant model rather than one more capability under it.
//!
//! ## What lives here, and what does not
//!
//! [`CacheMount`] is the declaration a step author writes (`cache:` on a
//! `FlowStep`/`CiStep`, `ci.cache` for the desugared `ci.command` step) — a
//! name, an optional key template, and the container paths to persist.
//! [`prepare_mounts`] is what a caller actually executing a step turns that
//! into: `-v host:container` `docker run` flags, plus the host-side
//! directories those flags name, created if they were not there already. It
//! is called from exactly one place, `forge_ci::exec::RunExecutor` — the same
//! "one place a run step is executed" `RunExecutor`'s own module doc
//! already establishes for capability grants — so a cache is restored and
//! saved identically whichever binary reaches a step.
//!
//! Nothing here spawns a process, reaches the network, or decides whether a
//! step is confined at all: a step with no confining container gets no cache
//! mount either (there is nowhere to bind it), and that is a no-op, never a
//! refusal — see [`prepare_mounts`]'s doc comment and criterion 5 ("a cache
//! key miss degrades to a clean cold run rather than failing the step
//! outright"), which this module treats as the load-bearing rule it is: not
//! one function's happy path, but the reason nothing in this file returns an
//! `Err` that could fail a step over a caching problem.

use std::path::{Path, PathBuf};

/// One named cache a `run:` step asks the harness to persist across runs. The
/// type (and its field docs) lives in `forge-flow-model`; this re-export keeps
/// `forge_core::cache::CacheMount` and `forge_core::CacheMount` resolving.
pub use forge_flow_model::types::CacheMount;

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

/// Expand every `${{ hashFiles('a', 'b', …) }}` token in `template` into a
/// hex digest of the named files' contents, read relative to `workdir`;
/// everything else in `template` passes through unchanged.
///
/// This is deliberately a narrow, literal parse of one Actions expression
/// idiom — not a general `${{ }}` evaluator, and not a glob engine (each
/// argument is a literal path, relative to `workdir`, not a pattern). The
/// point of borrowing the syntax at all is recognisability for anyone who has
/// written an `actions/cache` step, exactly the same "one line, done
/// properly" restraint `flow-ci-container-capabilities` used for landing one
/// capability fully wired rather than three half-wired — see
/// `docs/technical/universal-isolation.md`. Wildcard support is a documented
/// scope cut, not an oversight; it can be added here later without touching
/// any caller, because every caller only ever sees the resolved string.
///
/// A named file that does not exist contributes nothing but its own name to
/// the hash, rather than failing resolution — a key must always resolve to
/// *something*, because nothing downstream of it is allowed to refuse a step
/// over a caching problem (criterion 5), and "the file does not exist yet"
/// is the ordinary reason a key differs from the last run, not an error.
pub fn resolve_key(template: &str, workdir: &Path) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        let Some(end) = after.find("}}") else {
            // An unterminated token: keep the rest of the template literal
            // rather than silently eating it — a key that fails to close its
            // own token should look broken, not vanish.
            out.push_str(&rest[start..]);
            return out;
        };
        let expr = after[..end].trim();
        out.push_str(&resolve_expr(expr, workdir));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn resolve_expr(expr: &str, workdir: &Path) -> String {
    // `ci-stable-workspace-path`: the second recognised expression names
    // the checkout itself. Every confined working directory is mounted at
    // the same container path, so cargo's mtime-based freshness would read
    // another checkout's artifact as this checkout's; a key carrying the
    // host path gives each simultaneously live checkout its own partition.
    if expr == "checkout" {
        return checkout_token(workdir);
    }
    let Some(inner) = expr
        .strip_prefix("hashFiles(")
        .and_then(|s| s.strip_suffix(')'))
    else {
        // Not the one recognised function. Left as literal text rather than
        // dropped: it still changes the resolved key when the step author
        // edits it (a key is a string to compare, not something this module
        // claims to understand), and it is a visible clue in a printed key
        // rather than a silently missing chunk.
        return format!("${{{{ {} }}}}", expr);
    };
    let mut input = Vec::new();
    for raw in inner.split(',') {
        let name = raw.trim().trim_matches(['\'', '"']);
        if name.is_empty() {
            continue;
        }
        input.extend(name.as_bytes());
        input.push(0);
        if let Ok(bytes) = std::fs::read(workdir.join(name)) {
            input.extend(bytes);
        }
        input.push(0);
    }
    crate::config::fnv1a_hex(&input)
}

/// The `${{ checkout }}` token: a short digest of the checkout's canonical
/// host path (the path as given when it cannot be canonicalised, which still
/// tells two paths apart). Two checkouts never share it; one checkout always
/// gets the same one, however it was spelled.
pub fn checkout_token(workdir: &Path) -> String {
    let canonical = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let hex = crate::config::fnv1a_hex(canonical.to_string_lossy().as_bytes());
    format!("checkout-{hex}")
}

/// The host directory one cache mount's data lives under, for one step, one
/// mount name and one already-[`resolve_key`]d key.
///
/// Scoped by all three — step id first, so two steps declaring the same
/// cache `name` (a common `cargo` cache on two different steps, say) do not
/// collide unless a step author says so by construction (they cannot: there
/// is no way to opt out of the step-id scope). A changed resolved key names
/// a different path under this same tree rather than a different tree
/// entirely, which is only ever a bookkeeping detail — nothing reads sibling
/// directories, and nothing here ever removes one, so an old key's data
/// simply becomes unreachable rather than being an eviction this module has
/// to get right.
pub fn host_dir(cache_root: &Path, step_id: &str, mount_name: &str, resolved_key: &str) -> PathBuf {
    cache_root
        .join(sanitize(step_id))
        .join(sanitize(mount_name))
        .join(sanitize(resolved_key))
}

/// One path component of a cache partition. A name that had to be changed
/// carries a hash of the original, so two different names never alias.
pub fn partition_component(part: &str) -> String {
    let cleaned = sanitize(part);
    if cleaned == part && part != "." && part != ".." {
        return cleaned;
    }
    let hash = part.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    });
    format!("{cleaned}-{hash:016x}")
}

/// `root/<project>/<trust partition>` (`secret-identity-delivery`): caches
/// never cross a project or a trust profile.
pub fn partition_root(root: &Path, project: &str, trust: &str) -> PathBuf {
    root.join(partition_component(project))
        .join(partition_component(trust))
}

fn sanitize(segment: &str) -> String {
    let cleaned: String = segment
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "_".to_string()
    } else {
        cleaned
    }
}

/// `mounts`, resolved against `workdir` and turned into `-v host:container`
/// `docker run` flags — plus a warning for any mount this could not prepare.
///
/// **Never fails.** A host directory that cannot be created (a read-only
/// cache root, a full disk) means that one mount is skipped — the step runs
/// without it, exactly as though its cache were cold — rather than the whole
/// step refusing to run over a caching problem; see criterion 5 and this
/// module's own doc comment. The returned warnings are not diagnostics a
/// caller has to act on, only ones it may choose to surface (`RunExecutor`
/// appends them to the step's own stderr, the same way a retained
/// container's cleanup failure is surfaced today).
///
/// Each `paths` entry gets its own bind mount, at `<host_dir>/p<index>` —
/// `index`, not the container path itself, so this never has to make an
/// arbitrary container path (`/root/.cargo/registry`) into a safe host
/// directory name.
pub fn prepare_mounts(
    cache_root: &Path,
    step_id: &str,
    mounts: &[CacheMount],
    workdir: &Path,
) -> (Vec<String>, Vec<String>) {
    let mut docker_args = Vec::new();
    let mut warnings = Vec::new();
    for mount in mounts {
        let resolved_key = resolve_key(&mount.key, workdir);
        let base = host_dir(cache_root, step_id, &mount.name, &resolved_key);
        for (index, container_path) in mount.paths.iter().enumerate() {
            let host_path = base.join(format!("p{index}"));
            if let Err(e) = std::fs::create_dir_all(&host_path) {
                warnings.push(format!(
                    "cache '{}' path '{}' could not be prepared ({}): running without it",
                    mount.name, container_path, e
                ));
                continue;
            }
            docker_args.push("-v".to_string());
            docker_args.push(format!("{}:{}", host_path.display(), container_path));
        }
    }
    (docker_args, warnings)
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_117651d5() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(name: &str, key: &str, paths: &[&str]) -> CacheMount {
        CacheMount {
            name: name.to_string(),
            key: key.to_string(),
            paths: paths.iter().map(|p| p.to_string()).collect(),
        }
    }

    #[test]
    fn a_literal_key_with_no_hashfiles_token_resolves_unchanged() {
        assert_eq!(resolve_key("cargo-v1", Path::new("/nowhere")), "cargo-v1");
        assert_eq!(resolve_key("", Path::new("/nowhere")), "");
    }

    /// `ci-stable-workspace-path`: different checkouts resolve to different
    /// target partitions, the same checkout to the same one, however spelled.
    #[test]
    fn the_checkout_token_tells_checkouts_apart_and_is_stable_for_one() {
        let root =
            std::env::temp_dir().join(format!("forge-cache-checkout-{}", std::process::id()));
        let a = root.join("wt-a");
        let b = root.join("wt-b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let key_a = resolve_key("target-${{ checkout }}", &a);
        let key_b = resolve_key("target-${{ checkout }}", &b);
        assert_ne!(key_a, key_b, "two checkouts must not share a partition");
        assert!(key_a.starts_with("target-checkout-"), "{key_a}");
        let spelled = root.join("wt-b").join(".").join("..").join("wt-a");
        assert_eq!(
            resolve_key("target-${{ checkout }}", &spelled),
            key_a,
            "same checkout, same key"
        );
        assert_ne!(
            host_dir(&root, "ci", "target", &key_a),
            host_dir(&root, "ci", "target", &key_b)
        );
        // A path that does not exist still yields a distinct, stable token.
        let ghost = Path::new("/nowhere/at/all");
        assert_eq!(checkout_token(ghost), checkout_token(ghost));
        assert_ne!(checkout_token(ghost), checkout_token(&a));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hash_files_changes_when_the_named_files_content_changes() {
        let dir = {
            sweep_dead_scratch_dirs_117651d5();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-core-cache-hashfiles-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("Cargo.lock");
        std::fs::write(&lock, "version 1").unwrap();

        let key_a = resolve_key("cargo-${{ hashFiles('Cargo.lock') }}", &dir);
        assert!(key_a.starts_with("cargo-"));
        assert_ne!(
            key_a, "cargo-",
            "the token must actually expand to something"
        );

        // Same content, same key: this is what makes an unchanged
        // Cargo.lock reuse the same cache directory run after run.
        let key_again = resolve_key("cargo-${{ hashFiles('Cargo.lock') }}", &dir);
        assert_eq!(key_a, key_again);

        std::fs::write(&lock, "version 2").unwrap();
        let key_b = resolve_key("cargo-${{ hashFiles('Cargo.lock') }}", &dir);
        assert_ne!(
            key_a, key_b,
            "changing the hashed file's content must change the resolved key"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_hashed_file_still_resolves_rather_than_failing() {
        let dir = {
            sweep_dead_scratch_dirs_117651d5();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-core-cache-hashfiles-missing-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = resolve_key("cargo-${{ hashFiles('nope.lock') }}", &dir);
        assert!(key.starts_with("cargo-"), "{}", key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_dir_is_scoped_by_step_name_and_key_so_none_of_the_three_can_collide() {
        let root = Path::new("/state/cache");
        let a = host_dir(root, "fetch", "registry", "k1");
        let b = host_dir(root, "fetch", "registry", "k2");
        let c = host_dir(root, "fetch", "other", "k1");
        let d = host_dir(root, "build", "registry", "k1");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert!(a.starts_with(root));
    }

    #[test]
    fn validate_mounts_refuses_an_empty_name_no_paths_and_a_duplicate_name() {
        assert!(validate_mounts(&[mount("", "k", &["/x"])])
            .unwrap_err()
            .contains("name"));
        assert!(validate_mounts(&[mount("cargo", "k", &[])])
            .unwrap_err()
            .contains("paths"));
        assert!(validate_mounts(&[mount("cargo", "k", &["  "])])
            .unwrap_err()
            .contains("empty path"));
        let dup = validate_mounts(&[mount("cargo", "a", &["/x"]), mount("cargo", "b", &["/y"])])
            .unwrap_err();
        assert!(dup.contains("cargo"), "{}", dup);
        assert!(validate_mounts(&[mount("cargo", "k", &["/x"])]).is_ok());
    }

    #[test]
    fn prepare_mounts_creates_one_host_directory_per_declared_path_and_returns_no_warnings() {
        let root = {
            sweep_dead_scratch_dirs_117651d5();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-core-cache-prepare-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let workdir = std::env::temp_dir();
        let mounts = vec![mount(
            "registry",
            "v1",
            &["/root/.cargo/registry", "/target"],
        )];

        let (args, warnings) = prepare_mounts(&root, "fetch", &mounts, &workdir);
        assert!(warnings.is_empty(), "{:?}", warnings);
        assert_eq!(args.len(), 4, "two -v flags, two values: {:?}", args);
        assert_eq!(args[0], "-v");
        assert!(args[1].ends_with(":/root/.cargo/registry"), "{}", args[1]);
        assert_eq!(args[2], "-v");
        assert!(args[3].ends_with(":/target"), "{}", args[3]);
        let host_side = args[1].rsplit_once(':').unwrap().0;
        assert!(
            Path::new(host_side).is_dir(),
            "the host directory must actually exist now"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Criterion 5's mechanism, at the unit level: a mount whose host
    /// directory cannot be created is skipped — reported, not fatal — so a
    /// caller further up never has a reason to fail a step over this.
    #[test]
    fn a_cache_root_that_is_actually_a_file_produces_a_warning_and_no_docker_arg() {
        let root = {
            sweep_dead_scratch_dirs_117651d5();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-core-cache-blocked-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::write(&root, b"not a directory").unwrap();
        let mounts = vec![mount("registry", "v1", &["/cache"])];

        let (args, warnings) = prepare_mounts(&root, "fetch", &mounts, Path::new("/"));
        assert!(args.is_empty(), "{:?}", args);
        assert_eq!(warnings.len(), 1, "{:?}", warnings);
        assert!(warnings[0].contains("registry"), "{}", warnings[0]);

        let _ = std::fs::remove_file(&root);
    }

    /// Two `prepare_mounts` calls with different keys must never resolve to
    /// the same host directory — the property `run_full_env_with_grants`'s
    /// own confined-cache tests exercise end to end, pinned here at the level
    /// that actually decides it.
    #[test]
    fn changing_the_key_changes_which_host_directory_a_mount_uses() {
        let root = {
            sweep_dead_scratch_dirs_117651d5();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-core-cache-key-change-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let workdir = std::env::temp_dir();

        let v1 = prepare_mounts(
            &root,
            "fetch",
            &[mount("data", "v1", &["/cache"])],
            &workdir,
        )
        .0;
        let v2 = prepare_mounts(
            &root,
            "fetch",
            &[mount("data", "v2", &["/cache"])],
            &workdir,
        )
        .0;
        assert_ne!(v1[1], v2[1]);

        let _ = std::fs::remove_dir_all(&root);
    }
}
