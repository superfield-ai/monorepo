//! The isolation installer's checks and plan (feature
//! `ccsd-m5-isolation-install`, ADR 0030, DESIGN.md "Local process isolation").
//!
//! `check` reports every control by name as met or failed, from facts a
//! [`HostFacts`] reads. `plan` prints the commands an operator runs as root. It
//! never runs them and never changes a sysctl. Hardened startup runs `check` and
//! aborts when any control fails (`enforce`). It never continues as development.
//! Tests inject facts. `RealFacts` reads the real host.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Every control, in the order they are reported.
pub const CONTROLS: [&str; 9] = [
    "core-service-uids",
    "store-dir-owner-mode",
    "socket-dir-owner-mode",
    "socket-file-mode",
    "memory-locking",
    "core-dumps-disabled",
    "no-capabilities",
    "restricted-mounts",
    "no-writable-executables",
];
/// The tenth control: the network launcher the child's egress goes through.
pub const EGRESS: &str = "egress-launcher";

/// Locked memory the keys need, at least. Unlimited also passes.
pub const MIN_MEMLOCK: u64 = 1 << 20;

/// What the host says about one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathFacts {
    pub uid: u32,
    pub mode: u32,
    pub is_dir: bool,
}

/// What the check reads. Real on a host, injected in tests.
pub trait HostFacts {
    /// Owner, mode and kind of a path, following symlinks. None if absent.
    fn stat(&self, p: &Path) -> Option<PathFacts>;
    /// The names and facts of the entries directly in a directory.
    fn entries(&self, dir: &Path) -> Option<Vec<(String, PathFacts)>>;
    /// Soft RLIMIT_MEMLOCK, `u64::MAX` for unlimited.
    fn memlock_soft(&self) -> Option<u64>;
    /// Soft RLIMIT_CORE.
    fn core_soft(&self) -> Option<u64>;
    /// PR_GET_DUMPABLE.
    fn dumpable(&self) -> Option<i32>;
    /// The effective capability set of this process.
    fn cap_eff(&self) -> Option<u64>;
    /// Every capability the process holds or can raise: effective, permitted
    /// and ambient. A process with CapEff 0 and a full CapPrm (a root wrapper
    /// that only called `seteuid`) can raise them again.
    fn caps_held(&self) -> Option<u64> {
        self.cap_eff()
    }
    fn euid(&self) -> u32;
    /// Whether any real, effective or saved UID or GID is 0. A saved UID of 0
    /// lets the process `setuid(0)` back.
    fn any_root_id(&self) -> bool {
        self.euid() == 0
    }
    /// Mount options of the mount that holds the path.
    fn mount_options(&self, p: &Path) -> Option<Vec<String>>;
    fn user_exists(&self, uid: u32) -> bool;
    fn exe_path(&self) -> Option<PathBuf>;
    /// The path with every symlink resolved, if it resolves. The checks walk
    /// the directories above both the named path and this one.
    fn real_path(&self, _p: &Path) -> Option<PathBuf> {
        None
    }
    /// Where the `fastenv-ns` launcher is, if it is installed and executable.
    fn egress_launcher(&self) -> Option<PathBuf>;
}

/// What the operator installs and the check verifies.
#[derive(Clone, Debug)]
pub struct Spec {
    pub core_uid: u32,
    pub service_uid: u32,
    pub store_dir: PathBuf,
    pub socket: PathBuf,
    /// Every program the daemon runs besides its own executable: the program of
    /// each child role it starts. Each must belong to root like the daemon
    /// itself. The daemon's own path may be here too, and is inspected once.
    pub programs: Vec<PathBuf>,
}

impl Spec {
    fn socket_dir(&self) -> &Path {
        self.socket.parent().unwrap_or(Path::new("."))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub name: &'static str,
    /// None is met. Some is the reason it failed.
    pub failed: Option<String>,
}

fn res(name: &'static str, r: Result<(), String>) -> Outcome {
    Outcome {
        name,
        failed: r.err(),
    }
}

fn owned_dir(f: &dyn HostFacts, p: &Path, uid: u32, exact_0700: bool) -> Result<(), String> {
    let s = f
        .stat(p)
        .ok_or_else(|| format!("{} does not exist", p.display()))?;
    if !s.is_dir {
        return Err(format!("{} is not a directory", p.display()));
    }
    if s.uid != uid {
        return Err(format!(
            "{} is owned by uid {}, not {uid}",
            p.display(),
            s.uid
        ));
    }
    let bad = if exact_0700 {
        s.mode & 0o777 != 0o700
    } else {
        s.mode & 0o022 != 0
    };
    if bad {
        return Err(format!(
            "{} has mode {:04o}, wanted {}",
            p.display(),
            s.mode & 0o7777,
            if exact_0700 {
                "0700"
            } else {
                "no group or other write"
            }
        ));
    }
    Ok(())
}

/// The directories above `p`, by its name and by its resolved path, nearest
/// first, each once.
fn ancestors_of(f: &dyn HostFacts, p: &Path) -> Vec<PathBuf> {
    let named = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut out: Vec<PathBuf> = Vec::new();
    for q in [Some(named), f.real_path(p)].into_iter().flatten() {
        for a in q.ancestors().skip(1) {
            if !a.as_os_str().is_empty() && !out.iter().any(|o| o == a) {
                out.push(a.to_path_buf());
            }
        }
    }
    out
}

/// Whether a path is writable by group or other, other than a sticky
/// directory. The sticky exemption applies to directories only (review
/// finding I2).
fn loosely_writable(a: &PathFacts) -> bool {
    a.mode & 0o022 != 0 && !(a.is_dir && a.mode & 0o1000 != 0)
}

/// Review of 11 December 2026, finding I3: a writer of any directory above the
/// store or socket directory can move it aside and put its own in its place.
/// Each one must belong to root or core and be closed to group and other
/// writes, unless it is a sticky directory.
fn parents_ok(f: &dyn HostFacts, p: &Path, core_uid: u32) -> Result<(), String> {
    for a in ancestors_of(f, p) {
        let s = f
            .stat(&a)
            .ok_or_else(|| format!("{} could not be inspected", a.display()))?;
        if s.uid != 0 && s.uid != core_uid {
            return Err(format!(
                "{} above {} is owned by uid {}, not root or core",
                a.display(),
                p.display(),
                s.uid
            ));
        }
        if loosely_writable(&s) {
            return Err(format!(
                "{} above {} is group or other writable (mode {:04o})",
                a.display(),
                p.display(),
                s.mode & 0o7777
            ));
        }
    }
    Ok(())
}

fn uids(f: &dyn HostFacts, s: &Spec) -> Result<(), String> {
    if s.core_uid == 0 || s.service_uid == 0 {
        return Err("a core or service uid is root".into());
    }
    if s.core_uid == s.service_uid {
        return Err(format!(
            "core and service share uid {}: they must be two users",
            s.core_uid
        ));
    }
    for (what, u) in [("core", s.core_uid), ("service", s.service_uid)] {
        if !f.user_exists(u) {
            return Err(format!("the {what} uid {u} is not in the user database"));
        }
    }
    Ok(())
}

fn socket_file(f: &dyn HostFacts, s: &Spec) -> Result<(), String> {
    // A socket that is not there yet is created inside the core-owned
    // directory by `Daemon::bind`, which binds it 0600 whatever the umask.
    match f.stat(&s.socket) {
        None => Ok(()),
        Some(p) if p.uid != s.core_uid => Err(format!(
            "{} is owned by uid {}, not {}",
            s.socket.display(),
            p.uid,
            s.core_uid
        )),
        Some(p) if p.mode & 0o007 != 0 => Err(format!(
            "{} has mode {:04o}: other users can connect",
            s.socket.display(),
            p.mode & 0o7777
        )),
        Some(_) => Ok(()),
    }
}

fn memlock(f: &dyn HostFacts) -> Result<(), String> {
    match f.memlock_soft() {
        None => Err("RLIMIT_MEMLOCK could not be read".into()),
        Some(v) if v < MIN_MEMLOCK => Err(format!(
            "RLIMIT_MEMLOCK is {v} bytes, wanted at least {MIN_MEMLOCK}"
        )),
        Some(_) => Ok(()),
    }
}

fn dumps(f: &dyn HostFacts) -> Result<(), String> {
    match f.core_soft() {
        None => return Err("RLIMIT_CORE could not be read".into()),
        Some(0) => {}
        Some(v) => return Err(format!("RLIMIT_CORE is {v}: core dumps are enabled")),
    }
    match f.dumpable() {
        Some(0) => Ok(()),
        Some(v) => Err(format!("PR_GET_DUMPABLE is {v}: the process is dumpable")),
        None => Err("PR_GET_DUMPABLE could not be read".into()),
    }
}

fn caps(f: &dyn HostFacts) -> Result<(), String> {
    if f.euid() == 0 {
        return Err("the process runs as root".into());
    }
    // Review of 11 December 2026, finding I4: CapEff and the euid alone miss a
    // saved root UID and a permitted or ambient set that can be raised.
    if f.any_root_id() {
        return Err("a real, saved or group id of the process is root".into());
    }
    match f.caps_held() {
        Some(0) => Ok(()),
        Some(c) => Err(format!("the process holds capabilities {c:#x}")),
        None => Err("the capability set could not be read".into()),
    }
}

fn mounts(f: &dyn HostFacts, s: &Spec) -> Result<(), String> {
    for p in [s.store_dir.as_path(), s.socket_dir()] {
        let o = f
            .mount_options(p)
            .ok_or_else(|| format!("the mount of {} could not be read", p.display()))?;
        for need in ["nosuid", "nodev", "noexec"] {
            if !o.iter().any(|x| x == need) {
                return Err(format!("the mount holding {} lacks {need}", p.display()));
            }
        }
    }
    Ok(())
}

fn no_writable_exec(f: &dyn HostFacts, s: &Spec) -> Result<(), String> {
    for d in [s.store_dir.as_path(), s.socket_dir()] {
        for (name, e) in f.entries(d).unwrap_or_default() {
            if !e.is_dir && e.mode & 0o111 != 0 {
                return Err(format!("{}/{name} is an executable file", d.display()));
            }
        }
    }
    let exe = f
        .exe_path()
        .ok_or_else(|| "the executable path could not be read".to_string())?;
    let mut seen: Vec<&PathBuf> = Vec::new();
    for p in std::iter::once(&exe).chain(&s.programs) {
        if !seen.contains(&p) {
            root_program(f, p)?;
            seen.push(p);
        }
    }
    Ok(())
}

/// `no-writable-executables` for one program and nothing else. It needs no
/// store, socket or service user, so it runs on the seal host (ADR 0030).
pub fn check_program(f: &dyn HostFacts, program: &Path) -> Outcome {
    res(CONTROLS[8], root_program(f, program))
}

/// Inspects one more program and adds its failure to the reason of
/// `no-writable-executables`, so each program an operator names is reported
/// even when an earlier one failed.
pub fn also_check_program(o: &mut [Outcome], f: &dyn HostFacts, program: &Path) {
    let one = check_program(f, program);
    let control = o.iter_mut().find(|c| c.name == one.name);
    if let (Some(c), Some(why)) = (control, one.failed) {
        c.failed = Some(match c.failed.take() {
            Some(first) => format!("{first}; {why}"),
            None => why,
        });
    }
}

/// A program the daemon runs: it and every directory above it belong to root,
/// and nobody else writes them. A core-owned program of mode 0555 fails too,
/// because its owner can chmod it writable again (review findings L2 and I2).
/// A sticky directory may be other writable. A sticky file may not.
fn root_program(f: &dyn HostFacts, exe: &Path) -> Result<(), String> {
    let named = std::path::absolute(exe).unwrap_or_else(|_| exe.to_path_buf());
    let mut all = vec![named.clone()];
    all.extend(f.real_path(exe).filter(|r| *r != named));
    all.extend(ancestors_of(f, exe));
    for p in &all {
        let Some(a) = f.stat(p) else {
            return Err(format!("{} could not be inspected", p.display()));
        };
        if loosely_writable(&a) {
            return Err(format!(
                "{} is group or other writable (mode {:04o})",
                p.display(),
                a.mode & 0o7777
            ));
        }
        if a.uid != 0 {
            return Err(format!(
                "{} is owned by uid {}, it must belong to root",
                p.display(),
                a.uid
            ));
        }
    }
    Ok(())
}

/// The egress launcher must be found, owned by root, and not writable by
/// group or other, nor may its directory be (review finding L1).
fn egress_launcher_ok(f: &dyn HostFacts) -> Result<(), String> {
    let p = f.egress_launcher().ok_or_else(|| {
        "fastenv-ns is not installed or not executable (searched PATH and \
/usr/local/libexec/fastenv)"
            .to_string()
    })?;
    for q in [Some(p.as_path()), p.parent()].into_iter().flatten() {
        let a = f
            .stat(q)
            .ok_or_else(|| format!("{} could not be inspected", q.display()))?;
        if a.uid != 0 || a.mode & 0o022 != 0 {
            return Err(format!(
                "{} must be owned by root and not group or other writable (uid {}, mode {:04o})",
                q.display(),
                a.uid,
                a.mode & 0o7777
            ));
        }
    }
    Ok(())
}

/// Every control, by name, from the facts. The defeat feature skips one.
pub fn check(s: &Spec, f: &dyn HostFacts) -> Vec<Outcome> {
    let mut v = vec![
        res(CONTROLS[0], uids(f, s)),
        res(
            CONTROLS[1],
            owned_dir(f, &s.store_dir, s.core_uid, true)
                .and_then(|()| parents_ok(f, &s.store_dir, s.core_uid)),
        ),
        res(
            CONTROLS[2],
            owned_dir(f, s.socket_dir(), s.core_uid, false)
                .and_then(|()| parents_ok(f, s.socket_dir(), s.core_uid)),
        ),
        res(CONTROLS[3], socket_file(f, s)),
        res(CONTROLS[4], memlock(f)),
        res(CONTROLS[5], dumps(f)),
        res(CONTROLS[6], caps(f)),
        res(CONTROLS[7], mounts(f, s)),
        res(CONTROLS[8], no_writable_exec(f, s)),
    ];
    v.push(res(EGRESS, egress_launcher_ok(f)));
    // Test-only. `CCSD_TEST_SKIP_INSTALL_CHECK=<control name>[,<name>...]`
    // skips those controls, and `all` skips every one, to show hardened startup
    // then proceeds (defeat runs of the process tests). Without the feature
    // the variable is not read.
    #[cfg(feature = "test-defeat-skip-install-check")]
    if let Ok(skip) = std::env::var("CCSD_TEST_SKIP_INSTALL_CHECK") {
        let skipped = |name: &str| skip.split(',').any(|n| n == "all" || n == name);
        for c in v.iter_mut().filter(|c| skipped(c.name)) {
            c.failed = None;
        }
    }
    v
}

/// The report: one line per control, `name: met` or `name: FAILED: reason`.
pub fn report(o: &[Outcome]) -> String {
    let mut s = String::new();
    for c in o {
        match &c.failed {
            None => {
                let _ = writeln!(s, "{}: met", c.name);
            }
            Some(r) => {
                let _ = writeln!(s, "{}: FAILED: {r}", c.name);
            }
        }
    }
    s
}

/// Hardened startup. Names every failed control, or Ok. The caller exits.
pub fn enforce(s: &Spec, f: &dyn HostFacts) -> Result<(), String> {
    let o = check(s, f);
    let failed: Vec<String> = o
        .iter()
        .filter_map(|c| c.failed.as_ref().map(|r| format!("{}: {r}", c.name)))
        .collect();
    if failed.is_empty() {
        return Ok(());
    }
    Err(format!(
        "hardened startup aborted, {} control(s) not met (it never falls back to development): {}",
        failed.len(),
        failed.join("; ")
    ))
}

/// The programs a plan names, and the words that start each role in them. They
/// come from flags only: ccsd never detects that it is built into another
/// program, such as `melt` (ADR 0030, amendment of 23 December 2026).
pub struct PlanPrograms<'a> {
    pub ccsd: &'a Path,
    /// Words after `ccsd` in the start line.
    pub ccsd_args: &'a [String],
    /// `None` is `ccsd-audit-shipper` beside `ccsd`.
    pub shipper: Option<&'a Path>,
    /// The control tool in the check lines.
    pub ctl: &'a str,
    /// Words after `ctl` in the check lines.
    pub ctl_args: &'a [String],
}

/// The sockets of the services core uses, for the set-up each one needs (ADR
/// 0030, "The set-up the services need"). A service that is
/// `None` adds nothing to the plan.
#[derive(Clone, Copy, Default)]
pub struct PlanServices<'a> {
    pub seal: Option<&'a Path>,
    pub sink: Option<&'a Path>,
    pub verifier: Option<&'a Path>,
    pub checkpoint: Option<&'a Path>,
    /// Words that start the audit shipper in its program. They need `sink`.
    pub shipper_args: &'a [String],
}

impl PlanServices<'_> {
    /// The words core's start line needs for these services.
    fn start_words(&self, service: &str, shipper: &str) -> String {
        let mut s = String::new();
        if self.verifier.is_some() {
            let _ = write!(s, " --allow-uid <uid of {service}>");
        }
        if self.sink.is_some() {
            let _ = write!(s, " --audit-shipper-bin {shipper}");
            for w in self.shipper_args {
                let _ = write!(s, " --audit-shipper-arg {w}");
            }
            let _ = write!(
                s,
                " --audit-shipper-arg --sink-uid --audit-shipper-arg <uid of {service}>"
            );
        }
        s
    }

    /// The block of commands, and of the comment lines to run after a bind.
    fn block(&self, core: &str, service: &str, socket: &Path) -> String {
        let mut dirs: Vec<&Path> = Vec::new();
        for p in [self.seal, self.sink, self.verifier, self.checkpoint] {
            if let Some(d) = p.and_then(Path::parent).filter(|d| !dirs.contains(d)) {
                dirs.push(d);
            }
        }
        let mut s = String::new();
        if dirs.is_empty() {
            return s;
        }
        let _ = writeln!(
            s,
            "# services: {service} makes its sockets in a directory of its own, and core's group may enter it"
        );
        for d in dirs {
            let _ = writeln!(
                s,
                "install -d -o {service} -g {core} -m 0710 {}",
                d.display()
            );
        }
        if self.seal.or(self.sink).or(self.verifier).is_some() {
            let _ = writeln!(
                s,
                "# This lasts: every process of {service} is in core's group, so keep core's files closed to it\n\
usermod -a -G {core} {service}"
            );
        }
        if let Some(p) = self.checkpoint {
            let _ = writeln!(
                s,
                "# Run as root each time the checkpoint store has bound its socket:\n\
#   chown {service}:{core} {p}\n\
#   chmod 0660 {p}",
                p = p.display()
            );
        }
        if self.verifier.is_some() {
            let _ = writeln!(
                s,
                "# Run as root each time core listens. The verifier reads the audit keys there:\n\
#   chmod 0660 {}\n\
# The --audit-shipper file needs this field:\n\
#   \"verifier_uid\": <uid of {service}>",
                socket.display()
            );
        }
        s.push('\n');
        s
    }
}

/// A program and its words, as one command line.
fn command_line(program: &str, words: &[String]) -> String {
    let mut s = program.to_string();
    for w in words {
        s.push(' ');
        s.push_str(w);
    }
    s
}

/// The commands an operator runs as root. Printed, never run.
pub fn plan(
    core: &str,
    service: &str,
    store: &Path,
    socket: &Path,
    programs: &PlanPrograms,
    services: &PlanServices,
) -> String {
    let sock_dir = socket.parent().unwrap_or(Path::new("."));
    let (st, sd) = (store.display(), sock_dir.display());
    let ccsd = programs.ccsd.display().to_string();
    let shipper = programs
        .shipper
        .map_or_else(
            || programs.ccsd.with_file_name("ccsd-audit-shipper"),
            Path::to_path_buf,
        )
        .display()
        .to_string();
    // Each distinct file is named once.
    let files = if shipper == ccsd {
        ccsd.clone()
    } else {
        format!("{ccsd} {shipper}")
    };
    let start = command_line(&ccsd, programs.ccsd_args);
    let ctl = command_line(programs.ctl, programs.ctl_args);
    let start_words = services.start_words(service, &shipper);
    let service_block = services.block(core, service, socket);
    // `install check` looks beside itself for a shipper it is not given.
    let check_shipper = if programs.shipper.is_some() {
        format!(" --audit-shipper-bin {shipper}")
    } else {
        String::new()
    };
    format!(
        "# ccsd isolation install plan. Run as root. ccsd-ctl never runs these.\n\
# It changes no sysctl. Review each line first.\n\
\n\
# core-service-uids: two separate users, no login\n\
groupadd --system {core}\n\
groupadd --system {service}\n\
useradd --system --no-create-home --shell /usr/sbin/nologin -g {core} {core}\n\
useradd --system --no-create-home --shell /usr/sbin/nologin -g {service} {service}\n\
\n\
# store-dir-owner-mode and socket-dir-owner-mode: core owns both\n\
install -d -o {core} -g {core} -m 0700 {st}\n\
install -d -o {core} -g {core} -m 0755 {sd}\n\
# Every directory above both belongs to root or {core}, and only a sticky one\n\
# may be group or other writable.\n\
\n\
# socket-file-mode: the socket stays in the core-owned directory. If one is\n\
# left over, it must be owned by core with no access for other users:\n\
#   chmod 0660 {sk}\n\
\n\
# restricted-mounts: the store and socket directories sit on a nosuid,nodev,noexec mount.\n\
# Add a line like this to /etc/fstab for a dedicated filesystem or tmpfs, then mount it:\n\
#   tmpfs {sd} tmpfs nosuid,nodev,noexec,mode=0755,uid={core} 0 0\n\
# The store needs a disk filesystem mounted with: nosuid,nodev,noexec\n\
\n\
# no-writable-executables: every program ccsd runs belongs to root, nobody else\n\
# writes it, and every directory above it belongs to root too\n\
chown root:root {files}\n\
chmod 0755 {files}\n\
\n\
# memory-locking, core-dumps-disabled, no-capabilities: systemd unit lines for ccsd\n\
#   [Service]\n\
#   User={core}\n\
#   LimitMEMLOCK=infinity\n\
#   LimitCORE=0\n\
#   CapabilityBoundingSet=\n\
#   AmbientCapabilities=\n\
#   NoNewPrivileges=yes\n\
#   ReadWritePaths={st} {sd}\n\
#   ExecStart={start} --profile hardened --service-uid <uid of {service}> --store {st} --socket {sock}{start_words}\n\
\n\
# egress-launcher: children run under fastenv-ns, already built by this repository.\n\
# Install it as root at /usr/local/libexec/fastenv/fastenv-ns (see crates/fastenv docs).\n\
\n\
{service_block}\
# Then verify as the core user:\n\
#   sudo -u {core} {ctl} install check --service-uid <uid of {service}> --store-dir {st} --socket {sock}{check_shipper}\n\
\n\
# Seal host: the program the seal service runs must pass no-writable-executables too.\n\
# This needs no store, socket or service user. Verify there as the seal service's user:\n\
#   sudo -u <seal service user> {ctl} install check-program\n\
# It checks the program that line runs. If the seal service is another file, add: --program PATH\n",
        sock = socket.display(),
        sk = socket.display(),
    )
}

/// The real host.
pub struct RealFacts;

fn facts_of(m: &std::fs::Metadata) -> PathFacts {
    use std::os::unix::fs::MetadataExt;
    PathFacts {
        uid: m.uid(),
        mode: m.mode(),
        is_dir: m.is_dir(),
    }
}

/// The union of the named capability sets in a `/proc/<pid>/status` text.
/// None if any of them is missing or does not parse.
fn status_caps(status: &str, names: &[&str]) -> Option<u64> {
    let mut all = 0u64;
    for n in names {
        let l = status.lines().find_map(|l| l.strip_prefix(n))?;
        all |= u64::from_str_radix(l.trim(), 16).ok()?;
    }
    Some(all)
}

impl HostFacts for RealFacts {
    fn stat(&self, p: &Path) -> Option<PathFacts> {
        std::fs::metadata(p).ok().map(|m| facts_of(&m))
    }
    fn entries(&self, dir: &Path) -> Option<Vec<(String, PathFacts)>> {
        let mut v = Vec::new();
        for e in std::fs::read_dir(dir).ok()? {
            let e = e.ok()?;
            let m = std::fs::symlink_metadata(e.path()).ok()?;
            v.push((e.file_name().to_string_lossy().into_owned(), facts_of(&m)));
        }
        Some(v)
    }
    fn memlock_soft(&self) -> Option<u64> {
        rlimit(libc::RLIMIT_MEMLOCK as _)
    }
    fn core_soft(&self) -> Option<u64> {
        rlimit(libc::RLIMIT_CORE as _)
    }
    fn dumpable(&self) -> Option<i32> {
        // SAFETY: PR_GET_DUMPABLE takes no pointer and only reads process state.
        let r = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) };
        (r >= 0).then_some(r)
    }
    fn cap_eff(&self) -> Option<u64> {
        let s = std::fs::read_to_string("/proc/self/status").ok()?;
        status_caps(&s, &["CapEff:"])
    }
    fn caps_held(&self) -> Option<u64> {
        let s = std::fs::read_to_string("/proc/self/status").ok()?;
        status_caps(&s, &["CapEff:", "CapPrm:", "CapAmb:"])
    }
    fn euid(&self) -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }
    fn any_root_id(&self) -> bool {
        let (mut r, mut e, mut s) = (0, 0, 0);
        // SAFETY: the three pointers are valid for writes of one id each.
        let u = unsafe { libc::getresuid(&mut r, &mut e, &mut s) };
        let (mut gr, mut ge, mut gs) = (0, 0, 0);
        // SAFETY: as above.
        let g = unsafe { libc::getresgid(&mut gr, &mut ge, &mut gs) };
        // A failed read counts as root: fail closed.
        u != 0 || g != 0 || [r, e, s, gr, ge, gs].contains(&0)
    }
    fn mount_options(&self, p: &Path) -> Option<Vec<String>> {
        let real = std::fs::canonicalize(p).ok()?;
        let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        let mut best: Option<(usize, Vec<String>)> = None;
        for l in info.lines() {
            let f: Vec<&str> = l.split(' ').collect();
            let (Some(mp), Some(opts)) = (f.get(4), f.get(5)) else {
                continue;
            };
            let mp = mp.replace("\\040", " ");
            if real.starts_with(&mp) && best.as_ref().is_none_or(|(n, _)| mp.len() >= *n) {
                best = Some((mp.len(), opts.split(',').map(String::from).collect()));
            }
        }
        best.map(|(_, o)| o)
    }
    fn user_exists(&self, uid: u32) -> bool {
        std::fs::read_to_string("/etc/passwd")
            .map(|s| {
                s.lines()
                    .any(|l| l.split(':').nth(2).and_then(|u| u.parse::<u32>().ok()) == Some(uid))
            })
            .unwrap_or(false)
    }
    fn exe_path(&self) -> Option<PathBuf> {
        std::env::current_exe().ok()
    }
    fn real_path(&self, p: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(p).ok()
    }
    fn egress_launcher(&self) -> Option<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        dirs.push("/usr/local/libexec/fastenv".into());
        dirs.into_iter().map(|d| d.join("fastenv-ns")).find(|p| {
            self.stat(p)
                .is_some_and(|s| !s.is_dir && s.mode & 0o111 != 0)
        })
    }
}

fn rlimit(res: libc::__rlimit_resource_t) -> Option<u64> {
    let mut r = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: r is a valid out pointer for the call.
    (unsafe { libc::getrlimit(res, &mut r) } == 0).then_some(r.rlim_cur)
}

/// Hardened startup makes the process non-dumpable before it checks, so the
/// check reads a fact the daemon itself set. A failure here is a failed control.
pub fn make_non_dumpable() {
    // SAFETY: PR_SET_DUMPABLE with 0 takes no pointer.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
