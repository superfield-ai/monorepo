// ns/nest/cgroups.rs — the aggregate-and-leaf cgroup layout, and recursive observation.
//
// Canonical docs:
//   - docs/technical/fastenv-nesting.md, "One resource envelope for the whole experiment" and
//     "Cancellation that follows ownership"
//   - crates/fastenv/docs/prd.md RL-5 (only inside the delegated subtree)
//
// cgroup v2 lets a non-root group distribute a domain controller to its children only while it holds no
// processes itself. A scope is therefore two directories:
//
//   <parent aggregate>/<scope>/        the aggregate: holds the scope's ceilings, never a process
//   <parent aggregate>/<scope>/self/   the leaf: the scope's PID 1, spawner and payload live here
//
// and a child scope is a sibling of `self` under the aggregate. A descendant's usable limit is the least
// along its ancestry because the kernel applies limits hierarchically; nothing here sums or reserves.
//
// `RunCgroup::kill_all` ignores the kill write and polls only the immediate `cgroup.procs`; this module
// is the replacement the nesting paper asks for. The kill's error is returned, and emptiness is the
// whole subtree's, read from every directory, with an unreadable directory reported as unknown rather
// than as empty. The writes use the delegated subtree only (RL-5); nothing is created outside it.

use std::fs::File;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::authority::Bounds;
use crate::containment::SubtreeState;
use crate::run_cgroup::Limits;

/// The leaf directory every scope keeps its own processes in.
pub const LEAF: &str = "self";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeCgroup {
    pub aggregate: PathBuf,
    pub leaf: PathBuf,
}

fn ctx(step: &str, path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{step} {}: {e}", path.display()))
}

fn enable_controllers(dir: &Path) -> io::Result<()> {
    let file = dir.join("cgroup.subtree_control");
    let enabled = std::fs::read_to_string(&file).map_err(|e| ctx("read", &file, e))?;
    for c in ["memory", "pids"] {
        if !enabled.split_whitespace().any(|a| a == c) {
            std::fs::write(&file, format!("+{c}"))
                .map_err(|e| ctx("enable a controller at", &file, e))?;
        }
    }
    Ok(())
}

/// Make a scope's aggregate under `parent_aggregate`, write its ceilings, and make its leaf.
pub fn create_scope(
    parent_aggregate: &Path,
    name: &str,
    bounds: &Bounds,
) -> io::Result<ScopeCgroup> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a scope cgroup name is [A-Za-z0-9_-]+",
        ));
    }
    enable_controllers(parent_aggregate)?;
    let aggregate = parent_aggregate.join(name);
    std::fs::create_dir(&aggregate).map_err(|e| ctx("create", &aggregate, e))?;
    let limits = Limits {
        memory: Some(bounds.memory_bytes),
        pids: Some(bounds.pids),
        ..Limits::default()
    };
    for (file, value) in limits.files() {
        let path = aggregate.join(file);
        std::fs::write(&path, &value).map_err(|e| ctx("write the ceiling", &path, e))?;
    }
    enable_controllers(&aggregate)?;
    let leaf = aggregate.join(LEAF);
    std::fs::create_dir(&leaf).map_err(|e| ctx("create", &leaf, e))?;
    Ok(ScopeCgroup { aggregate, leaf })
}

/// Lower (or set) an existing aggregate's ceilings in place. The kernel applies them hierarchically at
/// once. A write below current usage is a request, not a result: read it back with `read_limits` and
/// compare `read_usage` before calling a reduction complete.
pub fn set_limits(aggregate: &Path, bounds: &Bounds) -> io::Result<()> {
    let limits = Limits {
        memory: Some(bounds.memory_bytes),
        pids: Some(bounds.pids),
        ..Limits::default()
    };
    for (file, value) in limits.files() {
        let path = aggregate.join(file);
        std::fs::write(&path, &value).map_err(|e| ctx("write the ceiling", &path, e))?;
    }
    Ok(())
}

fn read_number(path: &Path) -> io::Result<u64> {
    let text = std::fs::read_to_string(path).map_err(|e| ctx("read", path, e))?;
    let t = text.trim();
    if t == "max" {
        return Ok(u64::MAX);
    }
    t.parse::<u64>().map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} holds {t:?}: {e}", path.display()),
        )
    })
}

/// The ceilings an aggregate holds now. `max` reads as `u64::MAX`.
pub fn read_limits(aggregate: &Path) -> io::Result<Bounds> {
    Ok(Bounds {
        memory_bytes: read_number(&aggregate.join("memory.max"))?,
        pids: read_number(&aggregate.join("pids.max"))?,
    })
}

/// What the aggregate's whole subtree uses now (`memory.current`, `pids.current`).
pub fn read_usage(aggregate: &Path) -> io::Result<Bounds> {
    Ok(Bounds {
        memory_bytes: read_number(&aggregate.join("memory.current"))?,
        pids: read_number(&aggregate.join("pids.current"))?,
    })
}

/// `cgroup.procs` of the leaf, open for writing: the descriptor a child's setup process writes `0` to,
/// which moves that process and nothing else into the leaf.
pub fn open_procs(scope: &ScopeCgroup) -> io::Result<File> {
    let path = scope.leaf.join("cgroup.procs");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .map_err(|e| ctx("open", &path, e))
}

/// Ask the kernel to kill every process in the aggregate and its descendants. The write's error is the
/// caller's; a requested kill is not a completed one.
pub fn kill_subtree(aggregate: &Path) -> io::Result<()> {
    let file = aggregate.join("cgroup.kill");
    std::fs::write(&file, b"1").map_err(|e| ctx("kill", &file, e))
}

fn dirs(of: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(of).map_err(|e| ctx("list", of, e))? {
        let entry = entry.map_err(|e| ctx("list", of, e))?;
        if entry
            .file_type()
            .map_err(|e| ctx("stat", &entry.path(), e))?
            .is_dir()
        {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

fn walk(dir: &Path, live: &mut u64, populated_somewhere: &mut bool) -> io::Result<()> {
    let procs = std::fs::read_to_string(dir.join("cgroup.procs"))
        .map_err(|e| ctx("read", &dir.join("cgroup.procs"), e))?;
    *live += procs.lines().filter(|l| !l.trim().is_empty()).count() as u64;
    let events = std::fs::read_to_string(dir.join("cgroup.events"))
        .map_err(|e| ctx("read", &dir.join("cgroup.events"), e))?;
    let populated = events
        .lines()
        .find_map(|l| l.strip_prefix("populated "))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} has no populated field", dir.display()),
            )
        })?;
    *populated_somewhere |= populated.trim() == "1";
    for child in dirs(dir)? {
        walk(&child, live, populated_somewhere)?;
    }
    Ok(())
}

/// Whether the aggregate and everything below it is empty, from every directory's own files. A
/// directory that cannot be read makes the answer `Unknown`; only a vanished aggregate is `Empty`.
pub fn observe_subtree(aggregate: &Path) -> SubtreeState {
    if !aggregate.exists() {
        return SubtreeState::RecursivelyEmpty;
    }
    let mut live = 0u64;
    let mut populated = false;
    match walk(aggregate, &mut live, &mut populated) {
        Err(e) => SubtreeState::Unknown(e.to_string()),
        // A thread still exiting after its process's first thread keeps a group populated while it lists no
        // process; that is one live member, not none. A zombie alone leaves it unpopulated.
        Ok(()) => match NonZeroU64::new(if live == 0 && populated { 1 } else { live }) {
            Some(processes) => SubtreeState::Live { processes },
            None => SubtreeState::RecursivelyEmpty,
        },
    }
}

/// Poll `observe_subtree` until it is empty or `timeout` passes. Returns the last observation.
pub fn settle(aggregate: &Path, timeout: Duration) -> SubtreeState {
    let until = Instant::now() + timeout;
    loop {
        let state = observe_subtree(aggregate);
        if state == SubtreeState::RecursivelyEmpty || Instant::now() >= until {
            return state;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What is still alive below the aggregate, one entry per process: its pid, the directory it sits in, its
/// kernel state letter and its command name. A zombie is named as one. For a failure message that must
/// say what a settle deadline left standing. A directory that cannot be read is named, never skipped.
pub fn describe_live(aggregate: &Path) -> String {
    fn visit(dir: &Path, out: &mut Vec<String>) {
        match std::fs::read_to_string(dir.join("cgroup.procs")) {
            Ok(procs) => {
                for pid in procs.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    let stat =
                        std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
                    // `pid (comm) S ...`: the name may hold spaces and parentheses, so cut at the last `)`.
                    let (comm, state) = match (stat.find('('), stat.rfind(')')) {
                        (Some(a), Some(b)) if a < b => (
                            stat[a + 1..b].to_owned(),
                            stat[b + 1..].trim_start().chars().next().unwrap_or('?'),
                        ),
                        _ => ("gone".to_owned(), '?'),
                    };
                    out.push(format!(
                        "pid {pid} {comm} state {state} in {}",
                        dir.display()
                    ));
                }
            }
            Err(e) => out.push(format!("{} unreadable: {e}", dir.display())),
        }
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut kids: Vec<PathBuf> = rd
                .flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|e| e.path())
                .collect();
            kids.sort();
            for k in kids {
                visit(&k, out);
            }
        }
    }
    let mut out = Vec::new();
    if aggregate.exists() {
        visit(aggregate, &mut out);
    }
    if out.is_empty() {
        "nothing listed".to_owned()
    } else {
        out.join("; ")
    }
}

/// Remove every directory under the aggregate, deepest first, then the aggregate. The first error is
/// returned and nothing above the failing directory is attempted.
pub fn remove_subtree(aggregate: &Path) -> io::Result<()> {
    for child in dirs(aggregate)? {
        remove_subtree(&child)?;
    }
    std::fs::remove_dir(aggregate).map_err(|e| ctx("remove", aggregate, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory that looks like cgroupfs to these functions. It is a fixture: it has no kernel behind
    /// it, so it can exercise the walk and the refusals, never the kernel's `populated` semantics.
    fn fake(dir: &Path, procs: &str, populated: u8) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("cgroup.procs"), procs).unwrap();
        std::fs::write(
            dir.join("cgroup.events"),
            format!("populated {populated}\nfrozen 0\n"),
        )
        .unwrap();
    }

    #[test]
    fn an_empty_tree_is_recursively_empty_and_a_deep_process_is_live() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        fake(&a, "", 0);
        fake(&a.join("self"), "", 0);
        fake(&a.join("c"), "", 0);
        fake(&a.join("c").join("self"), "", 0);
        assert_eq!(observe_subtree(&a), SubtreeState::RecursivelyEmpty);
        // The grandchild's leaf holds a process the aggregate's own file does not list.
        std::fs::write(a.join("c").join("self").join("cgroup.procs"), "41\n42\n").unwrap();
        assert_eq!(
            observe_subtree(&a),
            SubtreeState::Live {
                processes: NonZeroU64::new(2).unwrap()
            }
        );
    }

    #[test]
    fn a_populated_group_listing_nothing_is_live_not_empty() {
        let root = tempfile::tempdir().unwrap();
        fake(root.path(), "", 1);
        assert_eq!(
            observe_subtree(root.path()),
            SubtreeState::Live {
                processes: NonZeroU64::new(1).unwrap()
            }
        );
    }

    #[test]
    fn an_unreadable_directory_is_unknown_never_empty() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        fake(&a, "", 0);
        std::fs::create_dir_all(a.join("broken")).unwrap();
        assert!(matches!(observe_subtree(&a), SubtreeState::Unknown(_)));
        fake(&a.join("broken"), "", 0);
        std::fs::write(a.join("broken").join("cgroup.events"), "frozen 0\n").unwrap();
        assert!(matches!(observe_subtree(&a), SubtreeState::Unknown(_)));
    }

    #[test]
    fn a_vanished_aggregate_is_empty_and_removal_goes_deepest_first() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        for d in [&a, &a.join("self"), &a.join("c"), &a.join("c").join("self")] {
            std::fs::create_dir_all(d).unwrap();
        }
        // Real cgroupfs refuses to remove a directory that still has children; a plain directory with a
        // file in it does the same, so the order is observable.
        std::fs::write(a.join("c").join("keep"), "x").unwrap();
        let err = remove_subtree(&a).unwrap_err();
        assert!(err.to_string().contains("remove"), "{err}");
        assert!(
            !a.join("c").join("self").exists(),
            "the deepest directory goes first"
        );
        assert!(
            a.join("c").exists() && a.exists(),
            "nothing above the failure is attempted"
        );
        std::fs::remove_file(a.join("c").join("keep")).unwrap();
        remove_subtree(&a).unwrap();
        assert_eq!(observe_subtree(&a), SubtreeState::RecursivelyEmpty);
    }

    #[test]
    fn a_scope_name_cannot_escape_its_parent() {
        let root = tempfile::tempdir().unwrap();
        let b = Bounds {
            memory_bytes: 1 << 20,
            pids: 8,
        };
        for bad in ["", "..", "a/b", "a b", "../x"] {
            assert!(create_scope(root.path(), bad, &b).is_err(), "{bad:?}");
        }
    }
}
