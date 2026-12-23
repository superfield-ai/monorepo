//! `melt dev check-clean --base DIR`: nothing of a dev run is left.
//!
//! What a dev run must do for this check to find what it leaves: its runtime root is a directory directly under
//! `DIR` that holds the file [`MARKER`], and each cgroup it makes is named [`PREFIX`]`*`. The check reports each
//! such root, each process whose argv names one, each such cgroup under the user's delegated subtree, and each unix
//! socket bound under such a root. A root that is gone is still found by name, when it was `DIR/melt-dev-*`.
//! Anything it cannot read fails the check.
//!
//! Canonical doc: "Dev run checks" in `melt/docs/design/deploy.md`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirEntryExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::dev_leak::{ended, Report};

#[path = "dev_clean_sockets.rs"]
mod sockets;

/// The file that marks a directory as the runtime root of a dev run.
pub const MARKER: &str = ".melt-dev-run";

/// How the name of a dev run's cgroup starts, and of the runtime root it makes when the caller names none.
pub const PREFIX: &str = "melt-dev-";

const USAGE: &str = "usage: melt dev check-clean --base <dir>";

/// True for the name of a cgroup, or of a default runtime root, of a dev run.
pub fn is_run_name(name: &OsStr) -> bool {
    name.as_bytes().starts_with(PREFIX.as_bytes())
}

/// True when `dir` holds the marker of a dev run. `Err` when that cannot be told.
pub fn is_marked(dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(dir.join(MARKER)) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The host the check reads.
#[derive(Debug, Clone)]
pub struct Host {
    /// `/proc`.
    pub proc_dir: PathBuf,
    /// Where the cgroup v2 tree is mounted.
    pub cgroup_mount: PathBuf,
    /// The user whose dev runs are checked.
    pub uid: u32,
    /// This process, whose own argv is not a leftover.
    pub own: u32,
}

impl Host {
    pub fn this() -> Host {
        Host {
            proc_dir: PathBuf::from("/proc"),
            cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
            // SAFETY: geteuid cannot fail.
            uid: unsafe { libc::geteuid() },
            own: std::process::id(),
        }
    }
}

/// True for a byte that may be part of a root's name.
fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"._+~-".contains(&byte) || byte >= 0x80
}

/// The base directory and the roots directly under it.
struct Roots {
    base: PathBuf,
    /// The base as the caller names it and as its real path, which a process may use.
    spellings: Vec<PathBuf>,
    marked: BTreeSet<OsString>,
}

impl Roots {
    /// The run roots `text` names: a path under the base whose first name is a marked root, or is `melt-dev-*` and
    /// is not there any more. A directory that is there with no marker is no run root.
    fn named_in(&self, text: &[u8]) -> BTreeSet<PathBuf> {
        let mut named = BTreeSet::new();
        for spelling in &self.spellings {
            let bytes = spelling.as_os_str().as_bytes();
            let under = [bytes.strip_suffix(b"/").unwrap_or(bytes), b"/"].concat();
            for (at, window) in text.windows(under.len()).enumerate() {
                // The base must start the path here, not end a longer one.
                let inside = at > 0 && (name_byte(text[at - 1]) || text[at - 1] == b'/');
                if window != under || inside {
                    continue;
                }
                let rest = &text[at + under.len()..];
                for root in &self.marked {
                    let name = root.as_bytes();
                    if rest.starts_with(name)
                        && !rest.get(name.len()).is_some_and(|b| name_byte(*b))
                    {
                        named.insert(self.base.join(root));
                    }
                }
                if rest.starts_with(PREFIX.as_bytes()) {
                    let length = rest.iter().take_while(|b| name_byte(**b)).count();
                    let root = self.base.join(OsString::from_vec(rest[..length].to_vec()));
                    let gone = fs::symlink_metadata(&root)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
                    if gone {
                        named.insert(root);
                    }
                }
            }
        }
        named
    }
}

/// The inode number and the path of each bound unix socket a `/proc/net/unix` table lists: the seventh field of a line
/// and what follows it. The path is the one the socket was bound at, wherever its file is now.
fn bound_sockets(table: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    table.split(|b| *b == b'\n').skip(1).filter_map(|line| {
        let (mut rest, mut field) = (line, line);
        for _ in 0..7 {
            let start = rest.iter().position(|b| *b != b' ')?;
            let length = rest[start..].iter().position(|b| *b == b' ')?;
            field = &rest[start..start + length];
            rest = &rest[start + length..];
        }
        let inode = std::str::from_utf8(field).ok()?.parse().ok()?;
        let path = rest.strip_prefix(b" ").filter(|path| !path.is_empty())?;
        Some((inode, path))
    })
}

/// The cgroup v2 subtrees delegated to the user, each with whether it must be there: the `user@<uid>.service` this
/// process runs in, which `self_cgroup` names, and the one systemd makes while the user's manager runs.
fn delegated(self_cgroup: &str, mount: &Path, uid: u32) -> Vec<(PathBuf, bool)> {
    let own = fastenv::run_cgroup::delegation_root(self_cgroup, mount);
    let users = mount.join(format!("user.slice/user-{uid}.slice/user@{uid}.service"));
    let mut subtrees = Vec::new();
    if own.as_ref() != Some(&users) {
        subtrees.push((users, false));
    }
    subtrees.extend(own.map(|subtree| (subtree, true)));
    subtrees.sort();
    subtrees
}

/// What one check found.
#[derive(Default)]
struct Findings {
    lines: Vec<String>,
    left: usize,
    unchecked: usize,
}

/// A path as printed, with no control character.
fn shown(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_control() {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

impl Findings {
    fn line(&mut self, text: String) {
        self.lines.push(format!("melt dev check-clean: {text}"));
    }

    fn left(&mut self, text: String) {
        self.left += 1;
        self.line(text);
    }

    fn unchecked(&mut self, what: &str, path: &Path, error: &io::Error) {
        self.unchecked += 1;
        self.line(format!("{what} {} cannot be checked: {error}", shown(path)));
    }
}

/// Report each marked directory under the base, the base itself when it is one, and each socket named as a run's.
fn check_roots(roots: &mut Roots, findings: &mut Findings) {
    let base = roots.base.clone();
    // Each directory to look into, after its inode number, and its name when it is under the base.
    let mut dirs = vec![(0, base.clone(), None)];
    match fs::read_dir(&base).and_then(|entries| entries.collect::<io::Result<Vec<_>>>()) {
        Err(e) => findings.unchecked("the directory", &base, &e),
        Ok(entries) => {
            for entry in entries {
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => {
                        dirs.push((entry.ino(), entry.path(), Some(entry.file_name())));
                    }
                    Ok(kind) if kind.is_socket() && is_run_name(&entry.file_name()) => {
                        findings.left(format!("leftover socket {}", shown(&entry.path())));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => findings.unchecked("the path", &entry.path(), &e),
                }
            }
        }
    }
    // In inode order, which reads a base with very many directories with far fewer seeks.
    dirs.sort();
    let mut marked = Vec::new();
    for (_, dir, name) in dirs {
        match is_marked(&dir) {
            Ok(true) => marked.push((dir, name)),
            Ok(false) => {}
            Err(e) => findings.unchecked("the directory", &dir, &e),
        }
    }
    marked.sort();
    for (dir, name) in marked {
        findings.left(format!("leftover runtime root {}", shown(&dir)));
        roots.marked.extend(name);
    }
}

/// Report each process whose argv names a run root. A process of the user whose argv cannot be read fails the check.
fn check_processes(host: &Host, roots: &Roots, findings: &mut Findings) {
    let listed =
        fs::read_dir(&host.proc_dir).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
    let entries = match listed {
        Ok(entries) => entries,
        Err(e) => {
            findings.unchecked("the processes in", &host.proc_dir, &e);
            return;
        }
    };
    let mut pids: Vec<(u32, PathBuf)> = entries
        .iter()
        .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path())))
        .collect();
    pids.sort();
    let mut own_read = false;
    for (pid, dir) in pids {
        let argv = match fs::read(dir.join("cmdline")) {
            Ok(argv) => argv,
            Err(e) if ended(&dir, &e) => continue,
            Err(e) => {
                // Another user's process that hides its argv is no run of this user.
                if fs::metadata(&dir).map_or(true, |owner| owner.uid() == host.uid) {
                    findings.unchecked("the argv of the process in", &dir, &e);
                }
                continue;
            }
        };
        if pid == host.own {
            own_read = true;
            continue;
        }
        let named: BTreeSet<PathBuf> = argv
            .split(|b| *b == 0)
            .flat_map(|argument| roots.named_in(argument))
            .collect();
        for root in named {
            findings.left(format!("process {pid} names the run root {}", shown(&root)));
        }
    }
    if !own_read {
        let missing = io::Error::other("this process is not read among them");
        findings.unchecked("the processes in", &host.proc_dir, &missing);
    }
}

/// Report each unix socket bound under a run root, by the path its file has now. When that is not found, the line has
/// the path it was bound at and says so.
fn check_sockets(host: &Host, roots: &Roots, findings: &mut Findings) {
    let table = host.proc_dir.join("net/unix");
    let bytes = match fs::read(&table) {
        Ok(bytes) => bytes,
        Err(e) => {
            findings.unchecked("the unix sockets in", &table, &e);
            return;
        }
    };
    let left: Vec<(u64, &Path, BTreeSet<PathBuf>)> = bound_sockets(&bytes)
        .map(|(inode, path)| (inode, path, roots.named_in(path)))
        .filter(|(_, _, named)| !named.is_empty())
        .map(|(inode, path, named)| (inode, Path::new(OsStr::from_bytes(path)), named))
        .collect();
    if left.is_empty() {
        return;
    }
    // Without the kernel's answer a renamed socket is reported by the path it was bound at.
    let files = sockets::files().unwrap_or_default();
    let mut lines = BTreeSet::new();
    let (mut moved, mut wanted, mut search) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    for (inode, bound, named) in left {
        let file = files.get(&inode).copied();
        if sockets::is_at(bound, file) {
            lines.insert(format!("leftover socket {}", shown(bound)));
            continue;
        }
        moved.push((bound, file));
        if let Some(file) = file {
            wanted.insert(file);
            search.extend(named);
        }
    }
    let found = sockets::find(search, &wanted);
    for (bound, file) in moved {
        lines.insert(match file.and_then(|file| found.get(&file)) {
            Some(now) => format!("leftover socket {}", shown(now)),
            None => format!(
                "leftover socket {} (its file was moved or removed)",
                shown(bound)
            ),
        });
    }
    for line in lines {
        findings.left(line);
    }
}

/// Report each cgroup named as a run's under the user's delegated subtree, at any depth.
fn check_cgroups(host: &Host, findings: &mut Findings) {
    let own = host.proc_dir.join("self/cgroup");
    let self_cgroup = match fs::read_to_string(&own) {
        Ok(text) => text,
        Err(e) => {
            findings.unchecked("the cgroups, because", &own, &e);
            return;
        }
    };
    let mut searched = false;
    for (subtree, must_exist) in delegated(&self_cgroup, &host.cgroup_mount, host.uid) {
        let mut groups = vec![subtree.clone()];
        while let Some(group) = groups.pop() {
            let listed =
                fs::read_dir(&group).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
            let mut entries = match listed {
                Ok(entries) => entries,
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound && (group != subtree || !must_exist) =>
                {
                    continue
                }
                Err(e) => {
                    searched = true;
                    findings.unchecked("the cgroup", &group, &e);
                    continue;
                }
            };
            searched = true;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => {
                        if is_run_name(&entry.file_name()) {
                            findings.left(format!("leftover cgroup {}", shown(&entry.path())));
                        } else {
                            groups.push(entry.path());
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => findings.unchecked("the cgroup", &entry.path(), &e),
                }
            }
        }
    }
    // A run needs a delegated subtree for its cgroups, so with none there is none left. Say so.
    if !searched {
        findings.line(format!(
            "no cgroup v2 subtree is delegated to uid {} here, so no cgroup of a run is under one",
            host.uid
        ));
    }
}

/// `melt dev check-clean`. `Err` is a refusal: nothing was checked.
pub fn check_clean(base: &Path, host: &Host) -> Result<Report, String> {
    let real = fs::canonicalize(base).map_err(|e| format!("--base: {e}"))?;
    if !real.is_dir() {
        return Err("--base: not a directory".into());
    }
    // Absolute and with no trailing slash, as a run names its root.
    let base: PathBuf = std::path::absolute(base)
        .map_err(|e| format!("--base: {e}"))?
        .components()
        .collect();
    let mut spellings = vec![base.clone()];
    if real != base {
        spellings.push(real);
    }
    let mut roots = Roots {
        base,
        spellings,
        marked: BTreeSet::new(),
    };
    let mut findings = Findings::default();
    check_roots(&mut roots, &mut findings);
    check_processes(host, &roots, &mut findings);
    check_sockets(host, &roots, &mut findings);
    check_cgroups(host, &mut findings);
    let passed = findings.left == 0 && findings.unchecked == 0;
    findings.line(if passed {
        format!(
            "no runtime root, process, cgroup or socket of a run is left under {}",
            shown(&roots.base)
        )
    } else {
        format!("{} left, {} not checked", findings.left, findings.unchecked)
    });
    Ok(Report {
        lines: findings.lines,
        passed,
    })
}

/// `melt dev check-clean ...`, given the words after `check-clean`. It prints to stderr. Exit 0: nothing is left.
/// Exit 1: something is left or could not be checked. Exit 2: the arguments were refused and nothing was checked.
pub fn cli(args: &[String]) -> ExitCode {
    let mut stderr = io::stderr();
    let report = match args {
        [flag, base] if flag == "--base" => check_clean(Path::new(base), &Host::this()),
        _ => {
            let _ = writeln!(stderr, "{USAGE}");
            return ExitCode::from(2);
        }
    };
    match report {
        Ok(report) => {
            for line in &report.lines {
                let _ = writeln!(stderr, "{line}");
            }
            if report.passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(refusal) => {
            let _ = writeln!(stderr, "error: {refusal}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
#[path = "dev_clean_tests.rs"]
mod tests;
