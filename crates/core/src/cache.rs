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

/// `ci-volumes-disposed-and-deduped`: one ephemeral mount per path an image
/// declares as a `VOLUME` and nothing else covers, so docker creates no
/// anonymous volume there. Same mechanism as a step's own `ephemeral: true`
/// cache — a per-run host directory under the state root, removed when the
/// run ends — so the nested dockerd's data root lands on the state disk
/// rather than under the docker root, and is disposed of either way. Names
/// carry a prefix a step author's own `cache:` names will not collide with.
pub fn volume_cover_mounts(uncovered_paths: &[String]) -> Vec<CacheMount> {
    uncovered_paths
        .iter()
        .enumerate()
        .map(|(index, path)| CacheMount {
            name: format!("{VOLUME_COVER_PREFIX}{index}"),
            key: String::new(),
            paths: vec![path.clone()],
            ephemeral: true,
            read_only: false,
        })
        .collect()
}

/// The `name` prefix of a mount [`volume_cover_mounts`] made.
pub const VOLUME_COVER_PREFIX: &str = "declared-volume-";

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
pub fn resolve_key(template: &str, workdir: &Path) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        let Some(end) = after.find("}}") else {
            // `flowd-stale-executor-refused`: an unterminated token used to
            // be kept as literal text, which produced a partition named
            // after the broken key and shared by everyone using it. A key
            // this module cannot read is refused by name instead.
            return Err(format!(
                "cache key '{template}' has an unterminated '${{{{' token; close it with '}}}}'"
            ));
        };
        let expr = after[..end].trim();
        out.push_str(&resolve_expr(expr, workdir, template)?);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn resolve_expr(expr: &str, workdir: &Path, template: &str) -> Result<String, String> {
    // `ci-stable-workspace-path`: the second recognised expression names
    // the checkout itself. Every confined working directory is mounted at
    // the same container path, so cargo's mtime-based freshness would read
    // another checkout's artifact as this checkout's; a key carrying the
    // host path gives each simultaneously live checkout its own partition.
    if expr == "checkout" {
        return Ok(checkout_token(workdir));
    }
    let Some(inner) = expr
        .strip_prefix("hashFiles(")
        .and_then(|s| s.strip_suffix(')'))
    else {
        // `flowd-stale-executor-refused`: not one of the two recognised
        // expressions. This used to pass through as literal text, so a
        // daemon older than the key's author sanitized `${{ checkout }}`
        // into the single partition `per-____checkout___` and every
        // checkout shared one build directory — the exact failure the key
        // existed to prevent, with no diagnostic. A key this build cannot
        // read is a refusal, by name, before any container starts.
        return Err(format!(
            "cache key '{template}' uses '${{{{ {expr} }}}}', which this build of the executor \
             does not recognise (known: 'checkout', 'hashFiles(...)'); if the key is right, the \
             running executor predates it — rebuild and restart it (systemctl --user restart flowd)"
        ));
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
    Ok(crate::config::fnv1a_hex(&input))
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

/// What [`prepare_mounts_in`] decided: the `-v` arguments, the warnings, and
/// one `<name>=<partition>` line per mount naming the host directory (relative
/// to `cache_root`) the mount was served from — recorded in the run's
/// evidence so a verdict can be traced to the build directory it used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedMounts {
    pub docker_args: Vec<String>,
    pub warnings: Vec<String>,
    pub partitions: Vec<String>,
    /// `ci-ephemeral-target-partitions`: the per-run directories created for
    /// `ephemeral` mounts. The caller removes them when the run ends
    /// ([`EphemeralDirs`] does it on drop); a run that dies first leaves them
    /// for [`orphaned_run_dirs`].
    pub ephemeral_dirs: Vec<PathBuf>,
    /// `ci-cache-target-sweep`: holder files written into each persistent
    /// mount directory, so a sweep leaves a target a live run holds. The
    /// caller removes them when the run ends (put them in [`EphemeralDirs`]).
    pub holds: Vec<PathBuf>,
}

/// The file inside a per-run directory naming the process that owns it:
/// `<pid>\n<start ticks>\n<unix secs>\n`. Start ticks (field 22 of
/// `/proc/<pid>/stat`) tell a live owner from an unrelated process that was
/// later given the same pid.
pub const RUN_MARKER: &str = ".forge-run";

/// Durable ownership record for disposable CI storage.  The record lives
/// inside the owned directory, so a sweep can prove both ownership and the
/// exact deletion boundary before touching anything.
pub const STORAGE_RECORD: &str = ".forge-storage-record.json";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct StorageRecord {
    pub run_id: String,
    pub owner: String,
    pub path: PathBuf,
    pub state: String,
    pub attempts: u32,
    pub last_error: Option<String>,
}

/// The managed root used for disposable CI storage.  Callers may configure
/// it explicitly; the default is per-user state, never the global temp root.
pub fn managed_storage_root() -> PathBuf {
    if let Some(root) = std::env::var_os("FORGE_CI_STORAGE_ROOT") {
        return PathBuf::from(root);
    }
    if let Some(root) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(root).join("forgectl/ci-storage");
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(".local/state/forgectl/ci-storage")
}

fn write_storage_record(path: &Path) -> std::io::Result<()> {
    let record = StorageRecord {
        run_id: path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("run")
            .to_string(),
        owner: current_owner_token(),
        path: path.to_path_buf(),
        state: "live".to_string(),
        attempts: 0,
        last_error: None,
    };
    std::fs::write(
        path.join(STORAGE_RECORD),
        serde_json::to_vec_pretty(&record).unwrap(),
    )
}

/// Inventory only positively identified, marker-bearing disposable trees.
/// Symlinks are never followed.
pub fn storage_inventory(root: &Path) -> Vec<StorageRecord> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let record_path = dir.join(STORAGE_RECORD);
        if let Ok(text) = std::fs::read_to_string(&record_path) {
            if let Ok(record) = serde_json::from_str::<StorageRecord>(&text) {
                if record.path == dir {
                    out.push(record);
                }
            }
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && !path.is_symlink() {
                stack.push(path);
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Reclaim dead disposable trees.  A failure remains recorded with its
/// exact path and error, making a later reconciliation retryable.
pub fn reclaim_storage(root: &Path) -> Vec<StorageRecord> {
    let mut pending = Vec::new();
    for mut record in storage_inventory(root) {
        if record.state == "live" && owner_token_alive(&record.owner) {
            continue;
        }
        match std::fs::remove_dir_all(&record.path) {
            Ok(()) => {}
            Err(error) => {
                record.state = "pending".to_string();
                record.attempts = record.attempts.saturating_add(1);
                record.last_error = Some(error.to_string());
                let _ = std::fs::write(
                    record.path.join(STORAGE_RECORD),
                    serde_json::to_vec_pretty(&record).unwrap(),
                );
                pending.push(record);
            }
        }
    }
    pending
}

/// Recover pre-record disposable trees from the former
/// `$TMPDIR/forge-ci-volumes` location.  Only directories carrying the old
/// run marker and owned by a dead process qualify; unmarked temp data is
/// intentionally left untouched.
pub fn reclaim_legacy_run_dirs(root: &Path) -> Vec<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut failures = Vec::new();
    for dir in orphaned_run_dirs(&run_dirs(root, now)) {
        if let Err(error) = remove_run_dir(dir) {
            failures.push(format!("{}: {error}", dir.path.display()));
        }
    }
    failures
}

fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is parenthesised and may contain spaces; fields
    // resume after the last ')'.
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// This process as an owner token, `<pid>.<start ticks>`: what a run
/// records so a later sweep can tell whether its owner is still running.
pub fn current_owner_token() -> String {
    let pid = std::process::id();
    format!("{pid}.{}", process_start_ticks(pid).unwrap_or(0))
}

/// Whether the owner named by a [`current_owner_token`] is still running:
/// same pid, same start time. An unparsable token has no live owner.
pub fn owner_token_alive(token: &str) -> bool {
    let Some((pid, ticks)) = token.trim().split_once('.') else {
        return false;
    };
    let (Ok(pid), Ok(ticks)) = (pid.parse::<u32>(), ticks.parse::<u64>()) else {
        return false;
    };
    pid != 0 && process_start_ticks(pid).is_some_and(|now| ticks == 0 || now == ticks)
}

fn write_run_marker(dir: &Path) -> std::io::Result<()> {
    let pid = std::process::id();
    let ticks = process_start_ticks(pid).unwrap_or(0);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    std::fs::write(dir.join(RUN_MARKER), format!("{pid}\n{ticks}\n{secs}\n"))
}

/// One per-run directory found under a cache root.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RunDir {
    pub path: PathBuf,
    pub relative: String,
    pub owner_pid: u32,
    /// The owning process is still running (same pid, same start time).
    pub owner_alive: bool,
    pub bytes: u64,
    pub age_secs: u64,
}

/// Every per-run directory under `cache_root`, in path order.
pub fn run_dirs(cache_root: &Path, now_secs: u64) -> Vec<RunDir> {
    let mut out = Vec::new();
    let mut stack = vec![cache_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(text) = std::fs::read_to_string(dir.join(RUN_MARKER)) {
            let mut lines = text.lines();
            let pid: u32 = lines.next().and_then(|l| l.parse().ok()).unwrap_or(0);
            let ticks: u64 = lines.next().and_then(|l| l.parse().ok()).unwrap_or(0);
            let started: u64 = lines.next().and_then(|l| l.parse().ok()).unwrap_or(0);
            let owner_alive =
                pid != 0 && process_start_ticks(pid).is_some_and(|now| ticks == 0 || now == ticks);
            out.push(RunDir {
                relative: dir
                    .strip_prefix(cache_root)
                    .unwrap_or(&dir)
                    .display()
                    .to_string(),
                owner_pid: pid,
                owner_alive,
                bytes: dir_bytes(&dir),
                age_secs: now_secs.saturating_sub(started),
                path: dir,
            });
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() && !p.is_symlink() {
                    stack.push(p);
                }
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Whether `dir` carries a [`RUN_MARKER`] whose owner is still running.
pub fn run_marker_live(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join(RUN_MARKER)) else {
        return false;
    };
    let mut lines = text.lines();
    let pid: u32 = lines.next().and_then(|l| l.parse().ok()).unwrap_or(0);
    let ticks: u64 = lines.next().and_then(|l| l.parse().ok()).unwrap_or(0);
    pid != 0 && process_start_ticks(pid).is_some_and(|now| ticks == 0 || now == ticks)
}

/// The per-run directories whose owner is gone: a run that was killed, a
/// flowd that restarted. Safe to remove.
pub fn orphaned_run_dirs(dirs: &[RunDir]) -> Vec<&RunDir> {
    dirs.iter().filter(|d| !d.owner_alive).collect()
}

/// Remove one per-run directory; `Ok(bytes)` is what it held.
pub fn remove_run_dir(dir: &RunDir) -> Result<u64, String> {
    std::fs::remove_dir_all(&dir.path).map_err(|e| {
        format!(
            "could not remove run directory {} ({e}); files a confined run wrote as root need a \
             container to remove",
            dir.path.display()
        )
    })?;
    Ok(dir.bytes)
}

/// Removes per-run directories when dropped: however the run ends — return,
/// error, panic — its ephemeral mounts go with it. A failure to remove is
/// left for the orphan sweep rather than propagated.
#[derive(Debug, Default)]
pub struct EphemeralDirs(pub Vec<PathBuf>);

impl Drop for EphemeralDirs {
    fn drop(&mut self) {
        for d in &self.0 {
            // `ci-cache-target-sweep`: holder files ride here too. Keep a
            // durable record when the directory is blocked; reconciliation
            // can then retry and report the exact path.
            if d.is_dir() {
                if std::fs::remove_dir_all(d).is_err() {
                    let _ = mark_storage_pending(d);
                }
            } else {
                let _ = std::fs::remove_file(d);
            }
        }
    }
}

fn mark_storage_pending(path: &Path) -> std::io::Result<()> {
    let record_path = path.join(STORAGE_RECORD);
    let text = std::fs::read_to_string(&record_path)?;
    let mut record: StorageRecord = serde_json::from_str(&text).map_err(std::io::Error::other)?;
    record.state = "pending".to_string();
    record.attempts = record.attempts.saturating_add(1);
    record.last_error = Some("cleanup failed; retained for reconciliation".to_string());
    std::fs::write(record_path, serde_json::to_vec_pretty(&record).unwrap())
}

/// `ci-cache-partitions-reclaimed`: the file inside a per-checkout partition
/// naming the host checkout it serves (one canonical path, newline). Its
/// mtime is the partition's last use.
pub const CHECKOUT_MARKER: &str = ".forge-checkout";

/// One per-checkout cache partition found under a cache root.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CheckoutPartition {
    /// The partition directory (holds the `p<i>` mount directories).
    pub path: PathBuf,
    /// Relative to the cache root it was listed under.
    pub relative: String,
    /// The checkout the marker names.
    pub checkout: PathBuf,
    /// Whether that checkout still exists on this host.
    pub checkout_exists: bool,
    /// `superfield-build-cleanup`: the checkout exists but its branch is
    /// merged into trunk, so the partition serves finished work and may go
    /// like a dead checkout's. `false` as listed; [`mark_merged`] fills it
    /// from a caller-supplied answer (forge-core spawns no git).
    pub checkout_merged: bool,
    /// Allocated bytes under the partition.
    pub bytes: u64,
    /// Seconds since the marker was last written (the last use).
    pub idle_secs: u64,
}

/// Every partition under `cache_root` that carries a checkout marker, in
/// path order. Directories without a marker (shared caches, pre-marker
/// partitions) are never listed, so nothing downstream can remove them.
pub fn checkout_partitions(cache_root: &Path, now_secs: u64) -> Vec<CheckoutPartition> {
    let mut out = Vec::new();
    let mut stack = vec![cache_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let marker = dir.join(CHECKOUT_MARKER);
        if let Ok(text) = std::fs::read_to_string(&marker) {
            let checkout = PathBuf::from(text.trim());
            let idle_secs = std::fs::metadata(&marker)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| now_secs.saturating_sub(d.as_secs()))
                .unwrap_or(0);
            out.push(CheckoutPartition {
                relative: dir
                    .strip_prefix(cache_root)
                    .unwrap_or(&dir)
                    .display()
                    .to_string(),
                checkout_exists: checkout.exists(),
                checkout_merged: false,
                bytes: dir_bytes(&dir),
                idle_secs,
                checkout,
                path: dir,
            });
            continue; // a partition's p<i> dirs are not partitions
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() && !p.is_symlink() {
                    stack.push(p);
                }
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Whether two checkout paths name the same place, one of which may be gone:
/// a removed worktree cannot be canonicalised, so its parent is.
pub fn same_checkout(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| -> PathBuf {
        std::fs::canonicalize(p).unwrap_or_else(|_| {
            match (
                p.parent().and_then(|d| std::fs::canonicalize(d).ok()),
                p.file_name(),
            ) {
                (Some(dir), Some(name)) => dir.join(name),
                _ => p.to_path_buf(),
            }
        })
    };
    norm(a) == norm(b)
}

/// A per-checkout partition written before the checkout marker existed:
/// a `per-*` or `checkout-*` key directory with `p<i>` mount directories and no marker. Its
/// checkout is unknown, so nothing may remove it automatically; it is only
/// listed so an operator can.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnmarkedPartition {
    pub path: PathBuf,
    pub relative: String,
    pub bytes: u64,
}

pub fn unmarked_partitions(cache_root: &Path) -> Vec<UnmarkedPartition> {
    let mut out = Vec::new();
    let mut stack = vec![(cache_root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if dir.join(CHECKOUT_MARKER).is_file() {
            continue; // a marked partition, listed by `checkout_partitions`
        }
        let per_checkout_key = dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("per-") || n.starts_with("checkout-"));
        if per_checkout_key && dir.join("p0").is_dir() {
            out.push(UnmarkedPartition {
                relative: dir
                    .strip_prefix(cache_root)
                    .unwrap_or(&dir)
                    .display()
                    .to_string(),
                bytes: dir_bytes(&dir),
                path: dir,
            });
            continue;
        }
        if depth < 8 {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() && !p.is_symlink() {
                        stack.push((p, depth + 1));
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Fill [`CheckoutPartition::checkout_merged`] for every partition whose
/// checkout exists, from `merged` (forgectl passes a `forge_git` query).
pub fn mark_merged(
    mut parts: Vec<CheckoutPartition>,
    merged: &dyn Fn(&Path) -> bool,
) -> Vec<CheckoutPartition> {
    for p in &mut parts {
        p.checkout_merged = p.checkout_exists && merged(&p.checkout);
    }
    parts
}

/// Whether the partition serves finished work: its checkout is gone, or its
/// checkout's branch is merged into trunk.
pub fn partition_is_dead(p: &CheckoutPartition) -> bool {
    !p.checkout_exists || p.checkout_merged
}

/// The partitions `forgectl ci prune` may take: the checkout is gone or its
/// branch merged, or the partition has not been used for at least
/// `idle_at_least` seconds.
pub fn reclaimable_partitions(
    parts: &[CheckoutPartition],
    idle_at_least: Option<u64>,
) -> Vec<&CheckoutPartition> {
    parts
        .iter()
        .filter(|p| partition_is_dead(p) || idle_at_least.is_some_and(|idle| p.idle_secs >= idle))
        .collect()
}

/// Remove one partition directory; `Ok(bytes)` is what it held.
pub fn remove_partition(part: &CheckoutPartition) -> Result<u64, String> {
    remove_partition_dir(&part.path)?;
    Ok(part.bytes)
}

/// `cache-reclaim-never-strips-marker`: remove a partition directory with its
/// checkout marker last. `remove_dir_all` used to take the user-owned marker
/// first and then fail on a root-owned tree, which left a partition no
/// listing could see again; on 2026-10-15 that stranded 160 GB of the
/// monorepo's cache. Now a removal that fails stops with the marker in place,
/// and the error names the first file it could not remove and who owns it.
pub fn remove_partition_dir(dir: &Path) -> Result<(), String> {
    let hint = "files written by a confined run as root need `ci-container-drops-root`'s \
                image or a container to remove";
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("could not remove cache partition {}: {e}", dir.display()))?;
    for e in entries.flatten() {
        if e.file_name() == CHECKOUT_MARKER {
            continue;
        }
        remove_entry(&e.path()).map_err(|why| {
            format!(
                "could not remove cache partition {}: {why}; its marker is kept, so it stays \
                 listed; {hint}",
                dir.display()
            )
        })?;
    }
    match std::fs::remove_file(dir.join(CHECKOUT_MARKER)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(blocked(&dir.join(CHECKOUT_MARKER), &e))
        }
        _ => {}
    }
    std::fs::remove_dir(dir).map_err(|e| blocked(dir, &e))
}

fn remove_entry(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| blocked(path, &e))?;
    if meta.is_dir() {
        let entries = std::fs::read_dir(path).map_err(|e| blocked(path, &e))?;
        for e in entries.flatten() {
            remove_entry(&e.path())?;
        }
        std::fs::remove_dir(path).map_err(|e| blocked(path, &e))
    } else {
        std::fs::remove_file(path).map_err(|e| blocked(path, &e))
    }
}

/// `<path> (owner uid N; directory <parent> owner uid M, mode 0o...): <err>`.
fn blocked(path: &Path, err: &std::io::Error) -> String {
    use std::os::unix::fs::MetadataExt;
    let owner = |p: &Path| {
        std::fs::symlink_metadata(p)
            .map(|m| format!("owner uid {}, mode {:o}", m.uid(), m.mode() & 0o7777))
            .unwrap_or_else(|_| "owner unknown".to_string())
    };
    match path.parent() {
        Some(parent) => format!(
            "cannot remove {} ({}; directory {} {}): {err}",
            path.display(),
            owner(path),
            parent.display(),
            owner(parent)
        ),
        None => format!("cannot remove {} ({}): {err}", path.display(), owner(path)),
    }
}

/// The newest modification time anywhere under `dir`, in seconds: an
/// unmarked partition's last use, since it has no marker to say.
pub fn newest_mtime_secs(dir: &Path) -> Option<u64> {
    let mut newest = None;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let secs = std::fs::symlink_metadata(&d)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        newest = newest.max(secs);
        if let Ok(entries) = std::fs::read_dir(&d) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() && !p.is_symlink() {
                    stack.push(p);
                } else {
                    let s = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs());
                    newest = newest.max(s);
                }
            }
        }
    }
    newest
}

/// Allocated bytes below `dir`, not following symlinks.
pub fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if meta.is_dir() {
                stack.push(e.path());
            } else if meta.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    total += meta.blocks() * 512;
                }
                #[cfg(not(unix))]
                {
                    total += meta.len();
                }
            }
        }
    }
    total
}

/// The token a key carries when it already partitions itself per checkout.
const CHECKOUT_TOKEN: &str = "${{ checkout }}";

/// Does this mount live inside the container's working tree? A path under
/// `container_workdir` (`/workspace/target`, say) is the checkout's own
/// build state, which cargo judges fresh by comparing against the checkout's
/// source mtimes. Every checkout is mounted at the same container path, so a
/// shared partition lets one checkout's artifact pass as another's
/// (`ci-target-cache-serves-stale-builds-across-worktrees`: a run linked
/// trunk's crate and failed to compile against its own source; the same
/// mechanism can produce a false green). Such a mount is therefore
/// partitioned per checkout by default. A mount outside the working tree
/// (`/usr/local/cargo/registry`) is content-addressed by its owner and stays
/// shared.
pub fn mount_is_in_workdir(mount: &CacheMount, container_workdir: &str) -> bool {
    let root = container_workdir.trim_end_matches('/');
    !root.is_empty()
        && mount
            .paths
            .iter()
            .any(|p| p == root || p.starts_with(&format!("{root}/")))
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
) -> Result<(Vec<String>, Vec<String>), String> {
    let prepared = prepare_mounts_in(cache_root, step_id, mounts, workdir, "")?;
    Ok((prepared.docker_args, prepared.warnings))
}

/// [`prepare_mounts`], with the container path the working tree is mounted
/// at: a mount under it is served from a per-checkout partition unless its
/// key already carries `${{ checkout }}` (which partitions it the same way,
/// once). Pass `""` to disable the rule (an unconfined caller has no
/// container path).
pub fn prepare_mounts_in(
    cache_root: &Path,
    step_id: &str,
    mounts: &[CacheMount],
    workdir: &Path,
    container_workdir: &str,
) -> Result<PreparedMounts, String> {
    // Every key is read before any directory is made: a refusal leaves no
    // half-prepared partition set behind.
    let mut resolved = Vec::with_capacity(mounts.len());
    for mount in mounts {
        let resolved_key = resolve_key(&mount.key, workdir)
            .map_err(|why| format!("cache '{}': {why}", mount.name))?;
        resolved.push((mount, resolved_key));
    }
    let mut prepared = PreparedMounts::default();
    for (mount, resolved_key) in resolved {
        let mut base = host_dir(cache_root, step_id, &mount.name, &resolved_key);
        let per_checkout = mount.key.contains(CHECKOUT_TOKEN);
        // An ephemeral mount lives for this run only: a unique directory,
        // marked with its owner, removed by the caller when the run ends.
        // Without a container there is nothing to mount it into, so the flag
        // is ignored and the mount is the persistent one it would have been.
        let ephemeral = mount.ephemeral && !container_workdir.is_empty();
        if ephemeral {
            static RUN_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            base = host_dir(cache_root, step_id, &mount.name, "run").join(format!(
                "run-{}-{}-{}",
                std::process::id(),
                RUN_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            if std::fs::create_dir_all(&base).is_ok()
                && write_run_marker(&base).is_ok()
                && write_storage_record(&base).is_ok()
            {
                prepared.ephemeral_dirs.push(base.clone());
            }
        } else if mount_is_in_workdir(mount, container_workdir) && !per_checkout {
            base = base.join(checkout_token(workdir));
        }
        prepared.partitions.push(format!(
            "{}={}",
            mount.name,
            base.strip_prefix(cache_root).unwrap_or(&base).display()
        ));
        if !ephemeral && (per_checkout || mount_is_in_workdir(mount, container_workdir)) {
            // `ci-cache-partitions-reclaimed`: a per-checkout partition says
            // which checkout it is for, so `forgectl ci prune` can give its
            // space back once that checkout is gone. Rewritten on every use,
            // so its mtime is the partition's last use.
            if std::fs::create_dir_all(&base).is_ok() {
                let canonical =
                    std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
                let _ = std::fs::write(
                    base.join(CHECKOUT_MARKER),
                    format!("{}\n", canonical.display()),
                );
            }
        }
        if !ephemeral && !container_workdir.is_empty() && std::fs::create_dir_all(&base).is_ok() {
            // `ci-cache-target-sweep`: custody for the run, and a stamp that
            // says when this run started, for the "last K runs" rule.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if let Ok(h) = crate::target_sweep::hold(&base) {
                prepared.holds.push(h);
            }
            let _ = crate::target_sweep::stamp_run(&base, now);
        }
        for (index, container_path) in mount.paths.iter().enumerate() {
            let host_path = base.join(format!("p{index}"));
            if let Err(e) = std::fs::create_dir_all(&host_path) {
                prepared.warnings.push(format!(
                    "cache '{}' path '{}' could not be prepared ({}): running without it",
                    mount.name, container_path, e
                ));
                continue;
            }
            give_to_workspace_owner(&host_path, workdir);
            make_scratch_world_writable(&host_path, container_path);
            prepared.docker_args.push("-v".to_string());
            prepared.docker_args.push(if mount.read_only {
                format!("{}:{}:ro", host_path.display(), container_path)
            } else {
                format!("{}:{}", host_path.display(), container_path)
            });
        }
    }
    Ok(prepared)
}

/// `flowd-ci-prefetch-step`: a declared-backend job runs as the workspace
/// owner. A cache directory a root process just made would be unwritable to
/// that uid, so it is handed to the workspace owner. Only a root-owned
/// directory under a non-root workspace moves; nothing else changes.
pub(crate) fn give_to_workspace_owner(host_path: &Path, workdir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(dir), Ok(ws)) = (std::fs::metadata(host_path), std::fs::metadata(workdir)) else {
            return;
        };
        if dir.uid() == 0 && ws.uid() != 0 {
            let _ = std::os::unix::fs::chown(host_path, Some(ws.uid()), Some(ws.gid()));
        }
    }
}

/// `ci-scratch-mount-world-writable`: a mount over a system temp directory
/// replaces its `1777` mode with the host directory's, so a process that has
/// dropped to another uid could no longer write there. Give the mounted
/// directory back the sticky world-writable mode a temp directory has.
pub(crate) fn make_scratch_world_writable(host_path: &Path, container_path: &str) {
    if !matches!(container_path.trim_end_matches('/'), "/tmp" | "/var/tmp") {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(host_path, std::fs::Permissions::from_mode(0o1777));
    }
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
            ephemeral: false,
            read_only: false,
        }
    }

    #[test]
    fn storage_inventory_reclaims_only_marked_dead_runs() {
        let root = std::env::temp_dir().join(format!(
            "forge-storage-records-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dead = root.join("dead");
        let live = root.join("live");
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::create_dir_all(&live).unwrap();
        let record = |path: &Path, owner: &str| {
            let value = StorageRecord {
                run_id: path.file_name().unwrap().to_string_lossy().into_owned(),
                owner: owner.to_string(),
                path: path.to_path_buf(),
                state: "live".to_string(),
                attempts: 0,
                last_error: None,
            };
            std::fs::write(
                path.join(STORAGE_RECORD),
                serde_json::to_vec(&value).unwrap(),
            )
            .unwrap();
        };
        record(&dead, "0.0");
        record(&live, &current_owner_token());
        std::fs::write(root.join("unmarked"), b"keep").unwrap();
        assert_eq!(storage_inventory(&root).len(), 2);
        let pending = reclaim_storage(&root);
        assert!(pending.is_empty());
        assert!(!dead.exists());
        assert!(live.exists());
        assert!(root.join("unmarked").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_literal_key_with_no_hashfiles_token_resolves_unchanged() {
        assert_eq!(
            resolve_key("cargo-v1", Path::new("/nowhere")).unwrap(),
            "cargo-v1"
        );
        assert_eq!(resolve_key("", Path::new("/nowhere")).unwrap(), "");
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
        let key_a = resolve_key("target-${{ checkout }}", &a).unwrap();
        let key_b = resolve_key("target-${{ checkout }}", &b).unwrap();
        assert_ne!(key_a, key_b, "two checkouts must not share a partition");
        assert!(key_a.starts_with("target-checkout-"), "{key_a}");
        let spelled = root.join("wt-b").join(".").join("..").join("wt-a");
        assert_eq!(
            resolve_key("target-${{ checkout }}", &spelled).unwrap(),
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

        let key_a = resolve_key("cargo-${{ hashFiles('Cargo.lock') }}", &dir).unwrap();
        assert!(key_a.starts_with("cargo-"));
        assert_ne!(
            key_a, "cargo-",
            "the token must actually expand to something"
        );

        // Same content, same key: this is what makes an unchanged
        // Cargo.lock reuse the same cache directory run after run.
        let key_again = resolve_key("cargo-${{ hashFiles('Cargo.lock') }}", &dir).unwrap();
        assert_eq!(key_a, key_again);

        std::fs::write(&lock, "version 2").unwrap();
        let key_b = resolve_key("cargo-${{ hashFiles('Cargo.lock') }}", &dir).unwrap();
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
        let key = resolve_key("cargo-${{ hashFiles('nope.lock') }}", &dir).unwrap();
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

        let (args, warnings) = prepare_mounts(&root, "fetch", &mounts, &workdir).unwrap();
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

        let (args, warnings) = prepare_mounts(&root, "fetch", &mounts, Path::new("/")).unwrap();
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
        .unwrap()
        .0;
        let v2 = prepare_mounts(
            &root,
            "fetch",
            &[mount("data", "v2", &["/cache"])],
            &workdir,
        )
        .unwrap()
        .0;
        assert_ne!(v1[1], v2[1]);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `flowd-stale-executor-refused`: a key this build cannot read is a
    /// refusal naming the expression, never literal text that becomes a
    /// shared partition.
    #[test]
    fn an_unknown_expression_is_refused_by_name_rather_than_kept_as_text() {
        let err = resolve_key("per-${{ checkoutt }}", Path::new("/nowhere")).unwrap_err();
        assert!(err.contains("checkoutt"), "{err}");
        assert!(err.contains("does not recognise"), "{err}");
        assert!(err.contains("restart flowd"), "{err}");
        let err = resolve_key("per-${{ checkout ", Path::new("/nowhere")).unwrap_err();
        assert!(err.contains("unterminated"), "{err}");
        // The two recognised expressions still resolve.
        assert!(resolve_key("a-${{ checkout }}", Path::new("/nowhere")).is_ok());
        assert!(resolve_key("b-${{ hashFiles('x') }}", Path::new("/nowhere")).is_ok());
    }

    #[test]
    fn prepare_mounts_refuses_the_step_when_a_key_cannot_be_read_and_names_the_mount() {
        let root = std::env::temp_dir().join(format!(
            "forge-cache-refuse-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mounts = vec![
            mount("registry", "", &["/root/.cargo/registry"]),
            mount("target", "per-${{ nope }}", &["/workspace/target"]),
        ];
        let err = prepare_mounts(&root, "ci", &mounts, Path::new("/")).unwrap_err();
        assert!(err.starts_with("cache 'target': "), "{err}");
        assert!(err.contains("nope"), "{err}");
        assert!(
            !root.exists(),
            "a refused mount set must not leave partitions behind: {}",
            root.display()
        );
    }

    /// `ci-target-cache-serves-stale-builds-across-worktrees`: a mount under
    /// the container working tree is partitioned per checkout by default; a
    /// mount outside it is shared; a key that already carries the checkout
    /// token is not partitioned twice.
    #[test]
    fn a_mount_inside_the_workdir_is_per_checkout_by_default_and_one_outside_is_shared() {
        let root = std::env::temp_dir().join(format!(
            "forge-cache-workdir-rule-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let a = root.join("checkout-a");
        let b = root.join("checkout-b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let cache_root = root.join("cache");
        let mounts = vec![
            mount("target", "", &["/workspace/target"]),
            mount("registry", "", &["/usr/local/cargo/registry"]),
            mount("keyed", "per-${{ checkout }}", &["/workspace/keyed"]),
        ];
        let from_a = prepare_mounts_in(&cache_root, "ci", &mounts, &a, "/workspace").unwrap();
        let from_b = prepare_mounts_in(&cache_root, "ci", &mounts, &b, "/workspace").unwrap();
        let part = |p: &PreparedMounts, name: &str| {
            p.partitions
                .iter()
                .find(|l| l.starts_with(&format!("{name}=")))
                .cloned()
                .unwrap()
        };
        assert_ne!(
            part(&from_a, "target"),
            part(&from_b, "target"),
            "{from_a:?}"
        );
        assert!(part(&from_a, "target").contains("checkout-"), "{from_a:?}");
        assert_eq!(
            part(&from_a, "registry"),
            part(&from_b, "registry"),
            "{from_a:?}"
        );
        assert_ne!(part(&from_a, "keyed"), part(&from_b, "keyed"));
        assert_eq!(
            part(&from_a, "keyed").matches("checkout-").count(),
            1,
            "a keyed mount is partitioned once, not twice: {}",
            part(&from_a, "keyed")
        );
        assert_eq!(from_a.partitions.len(), 3);
        for line in &from_a.partitions {
            let rel = line.split_once('=').unwrap().1;
            assert!(cache_root.join(rel).is_dir(), "{line}");
        }
        // Disabled rule (unconfined caller): nothing is partitioned by checkout.
        let plain = prepare_mounts_in(&cache_root, "ci", &mounts[..1], &a, "").unwrap();
        assert!(!part(&plain, "target").contains("checkout-"), "{plain:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `ci-cache-partitions-reclaimed`: a per-checkout partition names its
    /// checkout; once that checkout is gone prune may take it, a shared
    /// partition is never listed, and a live checkout's partition is kept.
    #[test]
    fn partitions_name_their_checkout_and_only_a_dead_checkouts_partition_is_reclaimable() {
        let root = std::env::temp_dir().join(format!(
            "forge-cache-reclaim-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let a = root.join("checkout-a");
        let b = root.join("checkout-b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let cache_root = root.join("cache");
        let mounts = vec![
            mount("target", "", &["/workspace/target"]),
            mount("registry", "", &["/usr/local/cargo/registry"]),
            mount("keyed", "per-${{ checkout }}", &["/workspace/keyed"]),
        ];
        prepare_mounts_in(&cache_root, "ci", &mounts, &a, "/workspace").unwrap();
        prepare_mounts_in(&cache_root, "ci", &mounts, &b, "/workspace").unwrap();
        let parts = checkout_partitions(&cache_root, 1_000);
        // Two checkouts, two per-checkout mounts each; the registry is shared
        // and carries no marker.
        assert_eq!(parts.len(), 4, "{parts:?}");
        assert!(parts.iter().all(|p| p.checkout_exists), "{parts:?}");
        assert!(
            parts.iter().all(|p| !p.relative.contains("registry")),
            "{parts:?}"
        );
        assert!(reclaimable_partitions(&parts, None).is_empty());

        std::fs::remove_dir_all(&b).unwrap();
        let parts = checkout_partitions(&cache_root, 1_000);
        let gone: Vec<_> = reclaimable_partitions(&parts, None);
        assert_eq!(gone.len(), 2, "{parts:?}");
        assert!(
            gone.iter()
                .all(|p| p.checkout == std::fs::canonicalize(&root).unwrap().join("checkout-b")),
            "{gone:?}"
        );
        for p in &gone {
            remove_partition(p).unwrap();
            assert!(!p.path.exists());
        }
        let parts = checkout_partitions(&cache_root, 1_000);
        assert_eq!(parts.len(), 2, "a's partitions survive: {parts:?}");
        // Idle reclamation: everything is at most ~0 s idle against now=1000
        // only if the clock says so; with a huge `now` both count as idle.
        assert_eq!(
            reclaimable_partitions(&checkout_partitions(&cache_root, u64::MAX / 2), Some(1)).len(),
            2
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn eph(name: &str, paths: &[&str]) -> CacheMount {
        CacheMount {
            ephemeral: true,
            read_only: false,
            ..mount(name, "", paths)
        }
    }

    /// `ci-volumes-disposed-and-deduped`: a declared `VOLUME` path becomes
    /// an ephemeral mount at exactly that container path, served from a
    /// per-run directory the guard removes — so docker has nothing left to
    /// make an anonymous volume for, and nothing persists afterwards.
    #[test]
    fn a_declared_volume_is_covered_by_an_ephemeral_mount_at_its_path() {
        let root = std::env::temp_dir().join(format!(
            "forge-cache-volume-cover-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("wt");
        std::fs::create_dir_all(&work).unwrap();
        let mounts = volume_cover_mounts(&["/var/lib/forge-dind".to_string()]);
        assert_eq!(mounts.len(), 1);
        assert!(mounts[0].ephemeral);
        assert!(mounts[0].name.starts_with(VOLUME_COVER_PREFIX));
        let prepared =
            prepare_mounts_in(&root.join("cache"), "ci", &mounts, &work, "/workspace").unwrap();
        let v_at = prepared.docker_args.iter().position(|a| a == "-v").unwrap();
        assert!(
            prepared.docker_args[v_at + 1].ends_with(":/var/lib/forge-dind"),
            "{:?}",
            prepared.docker_args
        );
        assert_eq!(prepared.ephemeral_dirs.len(), 1);
        let dir = prepared.ephemeral_dirs[0].clone();
        assert!(dir.join("p0").is_dir());
        drop(EphemeralDirs(prepared.ephemeral_dirs));
        assert!(
            !dir.exists(),
            "the cover directory is disposed with the run"
        );
        assert!(volume_cover_mounts(&[]).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `ci-ephemeral-target-partitions`: an ephemeral mount gets a directory
    /// of its own per run, marked with its owner, and the guard removes it;
    /// persistent mounts are unaffected; and without a container the flag is
    /// ignored.
    #[test]
    fn an_ephemeral_mount_is_a_per_run_directory_that_the_guard_removes() {
        let root = std::env::temp_dir().join(format!(
            "forge-cache-ephemeral-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("wt");
        std::fs::create_dir_all(&work).unwrap();
        let cache_root = root.join("cache");
        let mounts = vec![
            eph("target", &["/workspace/target"]),
            mount("registry", "", &["/usr/local/cargo/registry"]),
        ];
        let a = prepare_mounts_in(&cache_root, "ci", &mounts, &work, "/workspace").unwrap();
        let b = prepare_mounts_in(&cache_root, "ci", &mounts, &work, "/workspace").unwrap();
        assert_eq!(a.ephemeral_dirs.len(), 1);
        assert_ne!(
            a.ephemeral_dirs, b.ephemeral_dirs,
            "two runs must not share a directory"
        );
        assert!(a.ephemeral_dirs[0].join("p0").is_dir());
        assert!(a.ephemeral_dirs[0].join(RUN_MARKER).is_file());
        // The persistent mount is the same directory for both runs.
        let reg = |p: &PreparedMounts| {
            p.partitions
                .iter()
                .find(|l| l.starts_with("registry="))
                .cloned()
        };
        assert_eq!(reg(&a), reg(&b));
        // Both runs' directories are listed, owned by this live process.
        let dirs = run_dirs(&cache_root, u64::MAX / 4);
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        assert!(dirs
            .iter()
            .all(|d| d.owner_alive && d.owner_pid == std::process::id()));
        assert!(orphaned_run_dirs(&dirs).is_empty());
        // The guard removes exactly its own run's directory.
        let guard = EphemeralDirs(a.ephemeral_dirs.clone());
        drop(guard);
        assert!(!a.ephemeral_dirs[0].exists());
        assert!(b.ephemeral_dirs[0].exists());
        // Without a container the flag is ignored: a persistent partition.
        let plain = prepare_mounts_in(&cache_root, "ci", &mounts[..1], &work, "").unwrap();
        assert!(plain.ephemeral_dirs.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `ci-registry-src-shared-rm-race`: two concurrent runs share the
    /// registry partition but each unpacks into its own `src` directory,
    /// mounted after (over) the shared one, so neither can delete the
    /// other's sources.
    #[test]
    fn concurrent_runs_share_the_registry_but_not_its_unpacked_sources() {
        let root = std::env::temp_dir().join(format!(
            "forge-cache-registry-src-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("wt");
        std::fs::create_dir_all(&work).unwrap();
        let cache_root = root.join("cache");
        let mounts = vec![
            mount("cargo-registry", "", &["/usr/local/cargo/registry"]),
            eph("cargo-registry-src", &["/usr/local/cargo/registry/src"]),
        ];
        let a = prepare_mounts_in(&cache_root, "ci", &mounts, &work, "/workspace").unwrap();
        let b = prepare_mounts_in(&cache_root, "ci", &mounts, &work, "/workspace").unwrap();
        let host_for = |p: &PreparedMounts, container: &str| -> String {
            p.docker_args
                .iter()
                .find(|arg| arg.ends_with(&format!(":{container}")))
                .unwrap_or_else(|| panic!("no mount for {container}: {:?}", p.docker_args))
                .clone()
        };
        let registry = "/usr/local/cargo/registry";
        let src = "/usr/local/cargo/registry/src";
        assert_eq!(host_for(&a, registry), host_for(&b, registry));
        assert_ne!(host_for(&a, src), host_for(&b, src));
        let at = |p: &PreparedMounts, container: &str| {
            p.docker_args
                .iter()
                .position(|arg| arg.ends_with(&format!(":{container}")))
                .unwrap()
        };
        assert!(at(&a, registry) < at(&a, src), "{:?}", a.docker_args);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `ci-scratch-mount-world-writable`: a mount over `/tmp` keeps the sticky
    /// world-writable mode of a temp directory, so a process that dropped to
    /// another uid can still write there; other mounts keep their own mode.
    #[cfg(unix)]
    #[test]
    fn a_mount_over_tmp_is_sticky_and_world_writable() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "forge-cache-scratch-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("wt");
        std::fs::create_dir_all(&work).unwrap();
        let cache_root = root.join("cache");
        let mounts = vec![
            eph("scratch", &["/tmp"]),
            eph("target", &["/workspace/target"]),
        ];
        let p = prepare_mounts_in(&cache_root, "ci", &mounts, &work, "/workspace").unwrap();
        let mode = |name: &str| {
            let dir = p
                .ephemeral_dirs
                .iter()
                .find(|d| d.to_string_lossy().contains(&format!("/{name}/")))
                .unwrap_or_else(|| panic!("no ephemeral dir for {name}: {:?}", p.ephemeral_dirs));
            std::fs::metadata(dir.join("p0"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("scratch"), 0o1777);
        assert_ne!(mode("target"), 0o1777);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_run_directory_whose_owner_is_gone_is_an_orphan_and_one_with_a_reused_pid_is_too() {
        let root = std::env::temp_dir().join(format!(
            "forge-cache-orphan-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dead = root.join("dead");
        let reused = root.join("reused");
        let live = root.join("live");
        for d in [&dead, &reused, &live] {
            std::fs::create_dir_all(d).unwrap();
        }
        // A pid that cannot exist.
        std::fs::write(dead.join(RUN_MARKER), "4194300\n123\n1\n").unwrap();
        // This process's pid but a start time it never had: pid reuse.
        let ticks = process_start_ticks(std::process::id()).unwrap_or(1);
        std::fs::write(
            reused.join(RUN_MARKER),
            format!("{}\n{}\n1\n", std::process::id(), ticks + 99),
        )
        .unwrap();
        write_run_marker(&live).unwrap();
        let dirs = run_dirs(&root, 100);
        let orphans: Vec<_> = orphaned_run_dirs(&dirs)
            .iter()
            .map(|d| d.relative.clone())
            .collect();
        assert_eq!(
            orphans,
            vec!["dead".to_string(), "reused".to_string()],
            "{dirs:?}"
        );
        for o in orphaned_run_dirs(&dirs) {
            remove_run_dir(o).unwrap();
        }
        assert!(!dead.exists() && !reused.exists() && live.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
