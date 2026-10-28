//! Processes a test starts that must not outlive it.
//!
//! A test that runs `melt deploy`, or starts a plain test service, leaves processes that are not its children:
//! `melt deploy` rolls a release out and exits, and its services keep running by design (`docs/design/deploy.md`).
//! A test stops them when it unwinds. A test process that is killed (a CI timeout, `SIGKILL`, a cancelled run)
//! never unwinds, so they would run on. This module ties them to the test process's life instead.
//!
//! A test keeps each run in a directory `<runs>/<pid>-<tag>`, where `<pid>` is the test process. Every process of a
//! run names that directory on its command line: `melt` is given the run's spec, and a service's program is a path
//! in the run's image tree. That is how a process is known to belong to a run, and the only way: nothing else on the
//! host is touched.
//!
//! - [`guard`] starts a watchdog for `runs`, once per test process. It is a `sh` in a process group of its own, so
//!   a signal to the test's group does not reach it. It looks at the test process once a second, by pid and start
//!   time. Once the test process is gone, by any means, it kills every process whose command line names
//!   `<runs>/<pid>-`, with its process group when it leads one, and removes those run directories. Then it exits.
//! - [`reap`] does the same killing now, for one pattern, and waits until none is left.
//! - [`sweep`] is for a test process that starts: every run directory of a process that is gone is stopped, its
//!   processes are reaped, and the directory is removed.
//! - [`processes`] lists the processes whose command line holds a pattern. A test uses it to see what is left.
//!
//! `MELT_TEST_NO_REAPER=1` keeps [`guard`] from starting any watchdog, and `MELT_TEST_NO_REAPER=<runs>` from
//! starting the one for that runs directory. A test sets it in a child process to leave orphans on purpose, and a
//! defeat run sets it to show what the watchdog prevents.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// Set to `1` and [`guard`] starts no watchdog. Set to a runs directory and it starts none for that directory.
pub const NO_REAPER: &str = "MELT_TEST_NO_REAPER";

/// The killing and the watchdog, in `sh`, so the watchdog runs no code of the test binary.
///
/// `MELT_REAP_PATTERN` is the text a process's command line holds. It is passed in the environment, never as an
/// argument, so no `sh` or `grep` of this script holds it on its own command line for long: `grep` names itself
/// while it runs, and it has exited before its list is read.
const SCRIPT: &str = r#"
trap '' HUP INT
pattern=$MELT_REAP_PATTERN
case $pattern in
/*/*) ;;
*) echo "melt test reaper: refusing the pattern '$pattern'" >&2; exit 2 ;;
esac
reap() {
    rounds=0
    while [ "$rounds" -lt 200 ]; do
        hit=
        for f in $(grep -alF -e "$pattern" /proc/[0-9]*/cmdline 2>/dev/null); do
            d=${f%/cmdline}
            p=${d#/proc/}
            [ "$p" = "$$" ] && continue
            { read -r s <"$d/stat"; } 2>/dev/null || continue
            set -- ${s##*") "}
            [ "$1" = Z ] && continue
            if [ "$3" = "$p" ]; then
                kill -s KILL -- "-$p" 2>/dev/null
            else
                kill -s KILL "$p" 2>/dev/null
            fi
            hit=1
        done
        [ -n "$hit" ] || return 0
        rounds=$((rounds + 1))
        sleep 0.1
    done
    echo "melt test reaper: processes naming $pattern are still running" >&2
    return 1
}
if [ "$MELT_REAP_MODE" = watch ]; then
    while { read -r s <"/proc/$MELT_REAP_OWNER/stat"; } 2>/dev/null; do
        set -- ${s##*") "}
        [ "$1" = Z ] && break
        [ "${20}" = "$MELT_REAP_START" ] || break
        sleep 1
    done
    reap
    for d in "$pattern"*; do
        [ -e "$d" ] || continue
        chmod -R u+rwx "$d" 2>/dev/null
        rm -rf "$d"
    done
    exit 0
fi
reap
"#;

/// The run directories this process guards.
static GUARDED: Mutex<BTreeSet<std::path::PathBuf>> = Mutex::new(BTreeSet::new());

/// Kill every process whose command line names a run directory of this process under `runs` when this process
/// ends, by any means, and remove those directories. Once per `runs` per process; a later call does nothing.
/// A relative `runs` is taken from the current directory. Nothing is started when [`NO_REAPER`] is `1` or names
/// `runs`.
pub fn guard(runs: &Path) {
    let runs = &std::path::absolute(runs)
        .unwrap_or_else(|e| panic!("testreap: no absolute path for {}: {e}", runs.display()));
    if std::env::var_os(NO_REAPER).is_some_and(|v| v == "1" || Path::new(&v) == runs.as_path()) {
        return;
    }
    let mut guarded = GUARDED.lock().unwrap_or_else(|e| e.into_inner());
    if guarded.contains(runs) {
        return;
    }
    let me = std::process::id();
    let start = crate::sys::start_time(me as i32)
        .unwrap_or_else(|e| panic!("testreap: cannot read this process's start time: {e}"));
    let pattern = format!("{}/{me}-", runs.display());
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(SCRIPT)
        .arg("melt-test-reaper")
        .env("MELT_REAP_MODE", "watch")
        .env("MELT_REAP_PATTERN", pattern)
        .env("MELT_REAP_OWNER", me.to_string())
        .env("MELT_REAP_START", start.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    // The watchdog outlives this process: it exits only once this process is gone, so it never becomes a zombie
    // of this one. Dropping the `Child` neither waits nor kills it.
    #[allow(clippy::zombie_processes)]
    cmd.spawn().unwrap_or_else(|e| {
        panic!(
            "testreap: cannot start the watchdog for {}: {e}",
            runs.display()
        )
    });
    guarded.insert(runs.to_path_buf());
}

/// Kill every process whose command line holds `pattern`, with its process group when it leads one, until none is
/// left. `pattern` must be an absolute path with at least two parts, such as a run directory with a trailing `/`.
/// Returns what `sh` said when some were still running after 20 seconds.
pub fn reap(pattern: &str) -> Result<(), String> {
    let out = Command::new("/bin/sh")
        .arg("-c")
        .arg(SCRIPT)
        .arg("melt-test-reaper")
        .env("MELT_REAP_MODE", "now")
        .env("MELT_REAP_PATTERN", pattern)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("start sh: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// The live processes, other than this one, whose command line holds `pattern`: `(pid, command line)` with the
/// arguments joined by spaces. A zombie has no command line, so it is not listed. A process a listed one has just
/// forked holds its parent's command line until it execs, so it is listed too: it runs the run's code until then,
/// and [`reap`] kills it like any other.
pub fn processes(pattern: &str) -> Vec<(i32, String)> {
    let me = std::process::id() as i32;
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(raw) = fs::read(e.path().join("cmdline")) else {
            continue;
        };
        let line = String::from_utf8_lossy(&raw).replace('\0', " ");
        if line.contains(pattern) {
            found.push((pid, line.trim_end().to_string()));
        }
    }
    found
}

/// The pid that owns a run directory named `<pid>-<tag>`.
pub fn owner(run: &Path) -> Option<i32> {
    run.file_name()?.to_str()?.split_once('-')?.0.parse().ok()
}

fn alive(pid: i32) -> bool {
    // A zombie is gone for this purpose: it runs nothing and holds nothing.
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(s) => s
            .rsplit_once(')')
            .and_then(|(_, r)| r.split_whitespace().next())
            .is_some_and(|state| state != "Z"),
        Err(_) => false,
    }
}

/// Remove what test processes that are gone left under `runs`: for each run directory `<pid>-<tag>` whose process
/// is gone, `stop` runs first (to stop what the run deployed the way it was started), then every process that names
/// the directory is reaped, and the directory is removed. Returns the directories removed.
pub fn sweep(runs: &Path, mut stop: impl FnMut(&Path)) -> Vec<std::path::PathBuf> {
    let mut removed = Vec::new();
    let Ok(entries) = fs::read_dir(runs) else {
        return removed;
    };
    for e in entries.flatten() {
        let run = e.path();
        let Some(pid) = owner(&run) else {
            continue;
        };
        if pid == std::process::id() as i32 || alive(pid) {
            continue;
        }
        stop(&run);
        if let Err(e) = reap(&format!("{}/", run.display())) {
            eprintln!("testreap: {e}");
        }
        remove_tree(&run);
        removed.push(run);
    }
    removed
}

/// Delete a directory tree. `melt deploy` makes each service's secrets directory read-only (0500), so every
/// directory is made writable first, or its files could not be removed. Never panics: it runs while a failed test
/// unwinds, and the next sweep tries again.
pub fn remove_tree(dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    fn open_up(d: &Path) {
        let _ = fs::set_permissions(d, fs::Permissions::from_mode(0o700));
        if let Ok(entries) = fs::read_dir(d) {
            for e in entries.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    open_up(&e.path());
                }
            }
        }
    }
    if dir.is_dir() {
        open_up(dir);
        if let Err(e) = fs::remove_dir_all(dir) {
            eprintln!("testreap: cannot remove {}: {e}", dir.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_is_the_number_before_the_first_dash() {
        assert_eq!(owner(Path::new("/x/runs/123-0")), Some(123));
        assert_eq!(owner(Path::new("/x/runs/123-dep-idem")), Some(123));
        assert_eq!(owner(Path::new("/x/runs/probe")), None);
        assert_eq!(owner(Path::new("/x/runs/abc-1")), None);
    }

    #[test]
    fn a_pattern_that_is_not_an_absolute_path_is_refused() {
        let err = reap("melt").unwrap_err();
        assert!(err.contains("refusing the pattern"), "{err}");
        assert!(reap("/").is_err());
    }
}
