//! Run a test service as a plain process of the invoking user, with no root, no namespaces, and no admin setup.
//!
//! A stock host does not let an ordinary binary make a user namespace, so the launcher cannot run there. The test
//! services (Postgres, Greenmail) need none of it. This module takes the pinned image from the user's cache, unpacks
//! its layers into one directory (`Image`), and runs the service's binaries with the image's own dynamic loader and
//! library path (`ld.so --library-path ...`), so the host's libc is never mixed in. Each service gets a run
//! directory of its own, and its process joins a child of the user's delegated cgroup subtree (`user@<uid>.service`
//! under systemd), where memory and pid limits apply (docs/design/runtime.md, "Test services without root").
//!
//! The cache is `$MELT_TEST_RUNTIME_ROOT`, else `$XDG_CACHE_HOME/melt`, else `$HOME/.cache/melt`.
//! `images/` is a digest-verified OCI store, `rootfs/<digest>/` the flattened image, `run/<pid>-<n>/` one service.

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

use crate::cgroup::Cgroup;
use crate::launch::Limits;
use crate::store::ImageStore;
use crate::{sys, testrt, unpack};

/// Set to `1` to run without cgroup limits on a host where no writable cgroup is delegated to the user.
pub const ALLOW_NO_CGROUP: &str = "MELT_TEST_ALLOW_NO_CGROUP";
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";
const LIMITS: Limits = Limits {
    memory_bytes: Some(4 << 30),
    pids: Some(2048),
    cpu_millis: None,
};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static SEQ: AtomicUsize = AtomicUsize::new(0);

/// Plain mode is for every user but root. Root takes the container path, and Postgres refuses to run as root anyway.
pub(crate) fn applies() -> bool {
    sys::geteuid() != 0
}

/// Services of this process that run now.
pub(crate) fn running() -> usize {
    LIVE.load(Ordering::SeqCst)
}

struct Shared {
    base: PathBuf,
    store: ImageStore,
    /// Where child cgroups go, or why there is none.
    cgroups: std::result::Result<PathBuf, String>,
    /// Services a dead process left behind, removed when the cache was first used.
    swept: usize,
}

static SHARED: OnceLock<std::result::Result<Shared, String>> = OnceLock::new();

fn shared() -> std::result::Result<&'static Shared, String> {
    SHARED.get_or_init(open).as_ref().map_err(|e| e.clone())
}

pub(crate) fn base_dir() -> std::result::Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("MELT_TEST_RUNTIME_ROOT") {
        let p = PathBuf::from(p);
        if !p.is_absolute() {
            return Err(format!(
                "MELT_TEST_RUNTIME_ROOT must be an absolute path, not {}",
                p.display()
            ));
        }
        return Ok(p);
    }
    if let Some(x) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(x).join("melt"));
    }
    match std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        Some(h) => Ok(PathBuf::from(h).join(".cache/melt")),
        None => {
            Err("no cache directory: set XDG_CACHE_HOME, HOME, or MELT_TEST_RUNTIME_ROOT".into())
        }
    }
}

fn open() -> std::result::Result<Shared, String> {
    let base = base_dir()?;
    for d in ["images", "rootfs", "run"] {
        fs::create_dir_all(base.join(d))
            .map_err(|e| format!("create {}: {e}", base.join(d).display()))?;
    }
    let store = ImageStore::open(base.join("images")).map_err(|e| e.to_string())?;
    let cgroups = delegated_root();
    let swept = sweep(&base, cgroups.as_ref().ok());
    Ok(Shared {
        base,
        store,
        cgroups,
        swept,
    })
}

/// Services a dead process left behind that were removed when the cache was first used.
pub(crate) fn swept() -> usize {
    shared().map(|s| s.swept).unwrap_or(0)
}

/// The cgroup this user may create children in: the `user@<uid>.service` ancestor of this process's own cgroup, or
/// the cgroup itself when there is no such ancestor.
pub(crate) fn delegated_root() -> std::result::Result<PathBuf, String> {
    let text =
        fs::read_to_string("/proc/self/cgroup").map_err(|e| format!("/proc/self/cgroup: {e}"))?;
    let rel = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or("this host has no cgroup v2 hierarchy for this process")?;
    let own = Path::new(CGROUP_MOUNT).join(rel.trim_start_matches('/'));
    let mut root = own.clone();
    for a in own.ancestors() {
        let n = a
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if n.starts_with("user@") && n.ends_with(".service") {
            root = a.to_path_buf();
            break;
        }
    }
    // Best effort: the controllers are normally delegated already, and this changes nothing then.
    for c in ["memory", "pids", "cpu"] {
        let _ = fs::write(root.join("cgroup.subtree_control"), format!("+{c}"));
    }
    Ok(root)
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Remove run directories and cgroups whose owning test process is gone.
fn sweep(base: &Path, cg_root: Option<&PathBuf>) -> usize {
    let mut n = 0;
    if let Some(root) = cg_root {
        if let Ok(entries) = fs::read_dir(root) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Some(rest) = name.strip_prefix("melt-test-") else {
                    continue;
                };
                if !owner_dead(rest) {
                    continue;
                }
                let cg = Cgroup::existing(e.path());
                cg.kill();
                let _ = cg.remove();
                n += 1;
            }
        }
    }
    // Half-unpacked images of a process that was killed: `.tmp-<pid>-<n>`.
    if let Ok(entries) = fs::read_dir(base.join("rootfs")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(rest) = name.strip_prefix(".tmp-") else {
                continue;
            };
            if owner_dead(rest) {
                let _ = fs::remove_dir_all(e.path());
                n += 1;
            }
        }
    }
    if let Ok(entries) = fs::read_dir(base.join("run")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(pid) = name.split('-').next().and_then(|p| p.parse::<u32>().ok()) else {
                continue;
            };
            if pid_alive(pid) {
                continue;
            }
            // A server whose test process died keeps running. Its postmaster.pid names it.
            if let Ok(t) = fs::read_to_string(e.path().join("data/postmaster.pid")) {
                if let Some(p) = t.lines().next().and_then(|l| l.trim().parse::<i32>().ok()) {
                    // The pid may have been reused by an unrelated process of this user. Kill it only when it
                    // still runs a program from this cache.
                    let ours = fs::read(format!("/proc/{p}/cmdline")).is_ok_and(|c| {
                        String::from_utf8_lossy(&c).contains(&*base.to_string_lossy())
                    });
                    if ours {
                        let _ = sys::kill(p, libc::SIGKILL);
                    }
                }
            }
            let _ = fs::remove_dir_all(e.path());
            n += 1;
        }
    }
    n
}

/// The cgroup name is `melt-test-<pid>-<n>`. `rest` is `<pid>-<n>`.
fn owner_dead(rest: &str) -> bool {
    rest.split('-')
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .is_none_or(|p| !pid_alive(p))
}

/// Make sure the cache is open. Returns how many leftovers of dead processes were removed.
pub(crate) fn sweep_orphans() -> usize {
    swept()
}

/// An image unpacked for a plain process.
#[derive(Debug)]
pub(crate) struct Image {
    pub root: PathBuf,
    loader: PathBuf,
    libs: String,
}

/// Pull `reference` into the user's cache when it is not there, and unpack it once. `prepare` runs once on a fresh
/// unpack, before anyone uses it.
pub(crate) fn image(
    reference: &str,
    prepare: impl FnOnce(&Image) -> std::result::Result<(), String>,
) -> std::result::Result<Image, String> {
    let sh = shared()?;
    let digest = testrt::pull(&sh.store, reference)?;
    let config = sh.store.resolve(&digest).map_err(|e| e.to_string())?;
    let root = sh.base.join("rootfs").join(digest.hex());
    let ready = root.join(".melt-ready");
    let make = |root: PathBuf| -> std::result::Result<Image, String> {
        let loader = find_loader(&root)?;
        let libs = library_path(&root);
        Ok(Image { root, loader, libs })
    };
    if ready.is_file() {
        return make(root);
    }
    // `root` appears only by a rename of a fully unpacked directory, so one that exists without the ready marker was
    // unpacked but not prepared. `prepare` is safe to repeat.
    let tmp = sh.base.join("rootfs").join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let renamed = if root.is_dir() {
        Ok(())
    } else {
        let _ = fs::remove_dir_all(&tmp);
        unpack::flatten(&sh.store, &config.layers, &tmp)
            .map_err(|e| format!("unpack {reference}: {e}"))?;
        fs::rename(&tmp, &root)
    };
    match renamed {
        Ok(()) => {}
        // Another process unpacked it first.
        Err(_) if root.is_dir() => {
            let _ = fs::remove_dir_all(&tmp);
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            return Err(format!("place {}: {e}", root.display()));
        }
    }
    let img = make(root.clone())?;
    prepare(&img)?;
    fs::write(&ready, b"ok").map_err(|e| format!("{}: {e}", ready.display()))?;
    Ok(img)
}

const TRIPLE: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-linux-gnu"
} else {
    "x86_64-linux-gnu"
};

/// Follow `path` (absolute inside the image) through symbolic links that stay inside `root`.
pub(crate) fn resolve_in(root: &Path, path: &str) -> Option<PathBuf> {
    let mut pending: Vec<String> = path
        .split('/')
        .rev()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let mut cur = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        match part.as_str() {
            "." => continue,
            ".." => {
                cur.pop();
                continue;
            }
            _ => {}
        }
        let next = cur.join(&part);
        let real = root.join(&next);
        match fs::symlink_metadata(&real) {
            Ok(m) if m.file_type().is_symlink() => {
                links += 1;
                if links > 40 {
                    return None;
                }
                let target = fs::read_link(&real).ok()?.to_string_lossy().into_owned();
                if target.starts_with('/') {
                    cur = PathBuf::new();
                }
                pending.extend(
                    target
                        .split('/')
                        .rev()
                        .filter(|s| !s.is_empty())
                        .map(String::from),
                );
            }
            Ok(_) => cur = next,
            Err(_) => return None,
        }
    }
    Some(root.join(cur))
}

pub(crate) fn find_loader(root: &Path) -> std::result::Result<PathBuf, String> {
    let names = [
        format!("/lib/{TRIPLE}/ld-linux-x86-64.so.2"),
        format!("/lib/{TRIPLE}/ld-linux-aarch64.so.1"),
        "/lib64/ld-linux-x86-64.so.2".to_string(),
        "/lib/ld-linux-aarch64.so.1".to_string(),
        "/lib/ld-musl-x86_64.so.1".to_string(),
    ];
    names
        .iter()
        .find_map(|n| resolve_in(root, n))
        .ok_or_else(|| {
            format!(
                "the image at {} has no dynamic loader of its own",
                root.display()
            )
        })
}

pub(crate) fn library_path(root: &Path) -> String {
    let dirs = [
        format!("/lib/{TRIPLE}"),
        format!("/usr/lib/{TRIPLE}"),
        "/lib".to_string(),
        "/usr/lib".to_string(),
    ];
    let mut out: Vec<String> = Vec::new();
    for d in dirs {
        if let Some(p) = resolve_in(root, &d) {
            let s = p.to_string_lossy().into_owned();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out.join(":")
}

impl Image {
    /// A command that runs `binary` (a path inside the image, like `/usr/lib/postgresql/16/bin/initdb`) with the
    /// image's own loader and libraries, and nothing of the host's libc.
    pub fn command(&self, binary: &str) -> std::result::Result<Command, String> {
        self.command_as(binary, None)
    }

    /// Like [`Image::command`], with a passwd and group view that holds the invoking uid when it has none.
    pub fn command_as(
        &self,
        binary: &str,
        identity: Option<&Identity>,
    ) -> std::result::Result<Command, String> {
        let bin = resolve_in(&self.root, binary)
            .ok_or_else(|| format!("{binary} is not in the image at {}", self.root.display()))?;
        let mut c = Command::new(&self.loader);
        c.arg("--library-path").arg(&self.libs);
        if let Some(id) = identity {
            // The loader's own option, so the host's `sh` and libc never see the image's library.
            c.arg("--preload").arg(&id.preload);
        }
        c.arg(bin);
        c.env_clear().env("PATH", "/usr/bin:/bin");
        if let Some(id) = identity {
            id.apply(&mut c);
        }
        Ok(c)
    }

    /// The identity to run under: `None` when the invoking uid has a passwd entry (the old path, unchanged).
    /// Otherwise files in `dir` that name the uid, plus the image's `libnss_wrapper.so` to preload. Fails loud,
    /// naming the missing piece, when the image has no such library.
    pub fn identity(&self, dir: &Path) -> std::result::Result<Option<Identity>, String> {
        self.identity_with(dir, force_identity())
    }

    fn identity_with(
        &self,
        dir: &Path,
        force: bool,
    ) -> std::result::Result<Option<Identity>, String> {
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        if !force && uid_has_entry(uid) {
            return Ok(None);
        }
        let lib = [
            format!("/usr/lib/{TRIPLE}/libnss_wrapper.so"),
            format!("/lib/{TRIPLE}/libnss_wrapper.so"),
            "/usr/lib/libnss_wrapper.so".to_string(),
        ]
        .iter()
        .find_map(|n| resolve_in(&self.root, n))
        .filter(|p| p.is_file())
        .ok_or_else(|| {
            format!(
                "uid {uid} has no passwd entry and the image at {} has no libnss_wrapper.so to supply one",
                self.root.display()
            )
        })?;
        let passwd = dir.join("nss-passwd");
        let group = dir.join("nss-group");
        let home = dir.to_string_lossy();
        fs::write(&passwd, passwd_line(uid, gid, &home))
            .map_err(|e| format!("{}: {e}", passwd.display()))?;
        fs::write(&group, group_line(gid)).map_err(|e| format!("{}: {e}", group.display()))?;
        Ok(Some(Identity {
            preload: lib,
            passwd,
            group,
        }))
    }

    /// The same program as a shell word list, for `exec` through a wrapper.
    fn words(&self, binary: &str) -> std::result::Result<Vec<String>, String> {
        let bin = resolve_in(&self.root, binary)
            .ok_or_else(|| format!("{binary} is not in the image at {}", self.root.display()))?;
        Ok(vec![
            self.loader.to_string_lossy().into_owned(),
            "--library-path".into(),
            self.libs.clone(),
            bin.to_string_lossy().into_owned(),
        ])
    }

    /// Replace `binary` with a script that runs the real file under the image's loader. A program that starts
    /// `binary` itself (as `initdb` starts `postgres`) would otherwise get the host's loader and libc.
    pub fn wrap(&self, binary: &str) -> std::result::Result<(), String> {
        let bin = resolve_in(&self.root, binary)
            .ok_or_else(|| format!("{binary} is not in the image at {}", self.root.display()))?;
        let real = bin.with_file_name(format!(
            "{}.real",
            bin.file_name().unwrap_or_default().to_string_lossy()
        ));
        let mut words = self.words(binary)?;
        let last = words.len() - 1;
        words[last] = real.to_string_lossy().into_owned();
        let quoted: Vec<String> = words
            .iter()
            .map(|w| format!("'{}'", w.replace('\'', r"'\''")))
            .collect();
        // `MELT_PRELOAD` is set only for a uid with no passwd entry (see `Identity`). The loader's `--preload` keeps
        // the library out of the host's `sh`, which runs this script first.
        let head = quoted[..3].join(" ");
        let script = format!(
            "#!/bin/sh\nexec {head} ${{MELT_PRELOAD:+--preload \"$MELT_PRELOAD\"}} {} \"$@\"\n",
            quoted[3]
        );
        // Each step is atomic and the whole is safe to repeat, so a kill between steps leaves a state the next run
        // finishes: `.real` is a hard link made only while `binary` is still the original, and the script is
        // written to a temporary name and renamed over `binary` last.
        let is_script = fs::read(&bin).is_ok_and(|b| b.starts_with(b"#!/bin/sh\n"));
        if !real.exists() {
            if is_script {
                return Err(format!(
                    "{} is a wrapper and {} is missing",
                    bin.display(),
                    real.display()
                ));
            }
            let tmp_real = bin.with_extension("real-tmp");
            let _ = fs::remove_file(&tmp_real);
            fs::hard_link(&bin, &tmp_real).map_err(|e| format!("{}: {e}", bin.display()))?;
            fs::rename(&tmp_real, &real).map_err(|e| format!("{}: {e}", real.display()))?;
        }
        if is_script && fs::read_to_string(&bin).is_ok_and(|t| t == script) {
            return Ok(());
        }
        let tmp_script = bin.with_extension("wrap-tmp");
        fs::write(&tmp_script, script).map_err(|e| e.to_string())?;
        fs::set_permissions(&tmp_script, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        fs::rename(&tmp_script, &bin).map_err(|e| format!("{}: {e}", bin.display()))
    }
}

/// A passwd and group view that holds the invoking uid, for a process whose uid has no passwd entry. `initdb` and
/// `postgres` call `getpwuid(geteuid())` and stop with "could not look up effective user ID" otherwise.
/// The image's `libnss_wrapper.so` serves the files named here.
#[derive(Debug)]
pub(crate) struct Identity {
    preload: PathBuf,
    passwd: PathBuf,
    group: PathBuf,
}

impl Identity {
    /// The variables the wrapper and the `postgres` script read.
    pub fn apply(&self, c: &mut Command) {
        c.env("NSS_WRAPPER_PASSWD", &self.passwd)
            .env("NSS_WRAPPER_GROUP", &self.group)
            .env("MELT_PRELOAD", &self.preload);
    }
}

/// Test hook: `MELT_TEST_FORCE_IDENTITY=1` supplies the identity even for a uid that has an entry, and
/// `MELT_TEST_NO_IDENTITY=1` never supplies one (the defeat run).
fn force_identity() -> bool {
    std::env::var_os("MELT_TEST_FORCE_IDENTITY").is_some_and(|v| v == "1")
}

/// Whether this process's own libc finds a passwd entry for `uid`.
pub(crate) fn uid_has_entry(uid: u32) -> bool {
    if std::env::var_os("MELT_TEST_NO_IDENTITY").is_some_and(|v| v == "1") {
        return true;
    }
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 16 * 1024];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let rc =
        unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut found) };
    rc == 0 && !found.is_null()
}

pub(crate) fn passwd_line(uid: u32, gid: u32, home: &str) -> String {
    format!("melt-test:x:{uid}:{gid}:melt test user:{home}:/bin/sh\n")
}

pub(crate) fn group_line(gid: u32) -> String {
    format!("melt-test:x:{gid}:\n")
}

/// A directory of one service's own, removed on drop unless it is handed on.
#[derive(Debug)]
pub(crate) struct RunDir(pub PathBuf);

impl RunDir {
    pub fn new() -> std::result::Result<RunDir, String> {
        let sh = shared()?;
        let p = sh.base.join("run").join(format!(
            "{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&p).map_err(|e| format!("create {}: {e}", p.display()))?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        Ok(RunDir(p))
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// How a plain service is held back by cgroup limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confinement {
    /// A child cgroup of its own with memory, pid and cpu limits.
    OwnCgroup,
    /// No cgroup of its own, but the process already runs inside one with a memory or pid limit (a container).
    InheritedLimits,
    /// No limits. Only reached when `MELT_TEST_ALLOW_NO_CGROUP=1` is set.
    None,
}

impl std::fmt::Display for Confinement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Confinement::OwnCgroup => "own cgroup limits",
            Confinement::InheritedLimits => "limits inherited from the enclosing cgroup",
            Confinement::None => "no cgroup limits",
        })
    }
}

/// A running service process, alone in a cgroup of its own when the host delegates one.
#[derive(Debug)]
pub(crate) struct Proc {
    child: Child,
    cgroup: Option<Cgroup>,
    confinement: Confinement,
    log: PathBuf,
    // Last, so the directory goes after the process is gone.
    _dir: RunDir,
}

/// A free loopback port, found by binding port zero. Another process may take it before the service does, so a
/// caller retries when the service says the address is in use.
pub(crate) fn free_port() -> std::result::Result<u16, String> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
    l.local_addr().map(|a| a.port()).map_err(|e| e.to_string())
}

/// Run `cmd` (made by [`Image::command`] or another program) in the run directory's log, inside a new cgroup.
/// Takes ownership of `dir`, which is removed when the process is dropped.
pub(crate) fn spawn(dir: RunDir, cmd: Command) -> std::result::Result<Proc, String> {
    let sh = shared()?;
    let log = dir.0.join("service.log");
    let out = fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut confinement = Confinement::OwnCgroup;
    let cgroup = match &sh.cgroups {
        Ok(root) => {
            let id = format!(
                "melt-test-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::SeqCst)
            );
            match Cgroup::create(root, &id, &LIMITS) {
                Ok(cg) => Some(cg),
                Err(e) => {
                    let (cg, how) = no_cgroup(format!(
                        "cannot create a limited cgroup under {} ({e})",
                        root.display()
                    ))?;
                    confinement = how;
                    cg
                }
            }
        }
        Err(e) => {
            let (cg, how) = no_cgroup(e.clone())?;
            confinement = how;
            cg
        }
    };
    // Join the cgroup from the shell, before the program runs, so every child of the service is inside it.
    let mut run = match &cgroup {
        Some(cg) => {
            let mut c = Command::new("/bin/sh");
            c.arg("-c")
                .arg(r#"echo $$ > "$0" && exec "$@""#)
                .arg(cg.path().join("cgroup.procs"))
                .arg(cmd.get_program());
            c.args(cmd.get_args());
            c.env_clear();
            for (k, v) in cmd.get_envs() {
                if let Some(v) = v {
                    c.env(k, v);
                }
            }
            c
        }
        None => cmd,
    };
    run.stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .current_dir(&dir.0)
        .process_group(0);
    let child = run.spawn().map_err(|e| format!("start the service: {e}"))?;
    LIVE.fetch_add(1, Ordering::SeqCst);
    Ok(Proc {
        child,
        cgroup,
        confinement,
        log,
        _dir: dir,
    })
}

/// What to do when no child cgroup can be made. A process already inside a cgroup with a memory or pid limit (a
/// container whose runtime mounts the cgroup tree read-only) keeps those limits, so it is allowed. Otherwise the
/// explicit opt-out is needed, and without it the failure is loud.
fn no_cgroup(why: String) -> std::result::Result<(Option<Cgroup>, Confinement), String> {
    if enclosing_cgroup_is_limited() {
        return Ok((None, Confinement::InheritedLimits));
    }
    if std::env::var(ALLOW_NO_CGROUP).is_ok_and(|v| v == "1") {
        return Ok((None, Confinement::None));
    }
    Err(format!(
        "{why}. A plain test service runs in a child of the cgroup systemd delegates to the user (user@<uid>.service), \
         or inside a cgroup that already sets memory.max or pids.max. \
         Log in through systemd, or set {ALLOW_NO_CGROUP}=1 to run without memory and pid limits"
    ))
}

/// True when this process's own cgroup sets a memory or pid limit.
fn enclosing_cgroup_is_limited() -> bool {
    let Ok(own) = fs::read_to_string("/proc/self/cgroup") else {
        return false;
    };
    let Some(rel) = own.lines().find_map(|l| l.strip_prefix("0::")) else {
        return false;
    };
    let dir = Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/'));
    let read = |f: &str| fs::read_to_string(dir.join(f)).ok();
    limit_is_set(read("memory.max").as_deref()) || limit_is_set(read("pids.max").as_deref())
}

/// A cgroup limit file holds `max` when unlimited. Anything else that is present is a limit.
fn limit_is_set(content: Option<&str>) -> bool {
    content.is_some_and(|c| !c.trim().is_empty() && c.trim() != "max")
}

impl Proc {
    pub fn confinement(&self) -> Confinement {
        self.confinement
    }

    /// The service's process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    pub fn log_tail(&self, max: usize) -> String {
        let mut text = String::new();
        if let Ok(mut f) = fs::File::open(&self.log) {
            let _ = f.read_to_string(&mut text);
        }
        let start = text.len().saturating_sub(max);
        let start = (start..=text.len())
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(0);
        text[start..].to_string()
    }

    /// The service's data directory root and logs live in the run directory.
    pub fn dir(&self) -> &Path {
        &self._dir.0
    }
}

/// How long a service gets to shut down after `SIGINT` before it is killed.
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

impl Drop for Proc {
    fn drop(&mut self) {
        // Ask first. `SIGINT` is Postgres's fast shutdown: it ends the sessions, flushes, and removes its System V
        // shared memory segment. A `SIGKILL` leaves that segment behind, and about a hundred test runs fill the
        // host's limit (4096) so that `initdb` fails. Greenmail's JVM runs its shutdown hooks on `SIGINT` too.
        let _ = sys::kill(self.child.id() as i32, libc::SIGINT);
        let deadline = std::time::Instant::now() + STOP_GRACE;
        while std::time::Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if let Some(cg) = &self.cgroup {
            if !cg.kill() {
                let _ = sys::kill(self.child.id() as i32, libc::SIGKILL);
            }
        } else {
            let _ = sys::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(cg) = &self.cgroup {
            let _ = cg.remove();
        }
        LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let home = std::env::var_os("HOME").expect("HOME");
        let d = PathBuf::from(home).join("tmp").join(format!(
            "plain-unit-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn fake_image(root: &Path) -> Image {
        Image {
            root: root.to_path_buf(),
            loader: root.join("ld.so"),
            libs: String::new(),
        }
    }

    #[test]
    fn wrap_finishes_after_an_interrupted_run() {
        let root = scratch("wrap");
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        let bin = root.join("usr/bin/prog");
        fs::write(&bin, b"\x7fELFpayload").unwrap();
        // The state a kill leaves after `.real` exists and before the script replaced the program.
        fs::hard_link(&bin, root.join("usr/bin/prog.real")).unwrap();
        let img = fake_image(&root);
        img.wrap("/usr/bin/prog").unwrap();
        assert!(fs::read(&bin).unwrap().starts_with(b"#!/bin/sh\n"));
        assert_eq!(
            fs::read(root.join("usr/bin/prog.real")).unwrap(),
            b"\x7fELFpayload"
        );
        // Repeating is harmless.
        img.wrap("/usr/bin/prog").unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_a_uid_with_no_passwd_entry() {
        assert!(uid_has_entry(0), "root has an entry on every host");
        assert!(!uid_has_entry(3_999_999_999));
    }

    #[test]
    fn generated_files_name_the_uid_and_gid() {
        assert_eq!(
            passwd_line(4242, 4243, "/home/x"),
            "melt-test:x:4242:4243:melt test user:/home/x:/bin/sh\n"
        );
        assert_eq!(group_line(4243), "melt-test:x:4243:\n");
    }

    #[test]
    fn the_command_preloads_only_with_an_identity() {
        let root = scratch("identity");
        let dir = scratch("identity-run");
        let img = fake_image(&root);
        let lib_dir = root.join(format!("usr/lib/{TRIPLE}"));
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(lib_dir.join("libnss_wrapper.so"), b"x").unwrap();
        fs::write(root.join("prog"), b"x").unwrap();
        // A mapped uid (this test's own, on a normal host) takes the old path: no identity at all.
        if uid_has_entry(unsafe { libc::geteuid() }) {
            assert!(img.identity_with(&dir, false).unwrap().is_none());
        }
        let id = Identity {
            preload: lib_dir.join("libnss_wrapper.so"),
            passwd: dir.join("p"),
            group: dir.join("g"),
        };
        let cmd = img.command_as("/prog", Some(&id)).unwrap();
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[2], "--preload");
        let envs: Vec<_> = cmd
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for k in ["NSS_WRAPPER_PASSWD", "NSS_WRAPPER_GROUP", "MELT_PRELOAD"] {
            assert!(envs.contains(&k.to_string()), "{k} missing");
        }
        let old = img.command_as("/prog", None).unwrap();
        assert!(old.get_args().all(|a| a != "--preload"));
        assert!(old.get_envs().all(|(k, _)| k != "NSS_WRAPPER_PASSWD"));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_without_the_library_fails_loud_for_an_unmapped_uid() {
        let root = scratch("nolib");
        let dir = scratch("nolib-run");
        let r = fake_image(&root).identity_with(&dir, true);
        assert!(r.unwrap_err().contains("libnss_wrapper.so"));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_wrapper_script_preloads_only_when_asked() {
        let root = scratch("script");
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        fs::write(root.join("usr/bin/prog"), b"\x7fELFpayload").unwrap();
        fake_image(&root).wrap("/usr/bin/prog").unwrap();
        let t = fs::read_to_string(root.join("usr/bin/prog")).unwrap();
        assert!(
            t.contains("${MELT_PRELOAD:+--preload \"$MELT_PRELOAD\"}"),
            "{t}"
        );
        assert!(t.contains("prog.real"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_removes_dead_unpacks_and_spares_a_reused_pid() {
        let base = scratch("sweep");
        fs::create_dir_all(base.join("rootfs/.tmp-4000000-0/x")).unwrap();
        fs::create_dir_all(base.join(format!("rootfs/.tmp-{}-0", std::process::id()))).unwrap();
        // A dead run whose postmaster.pid names an unrelated live process of this user.
        let mut bystander = Command::new("sleep").arg("30").spawn().unwrap();
        let run = base.join("run/4000000-0/data");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("postmaster.pid"), format!("{}\n", bystander.id())).unwrap();
        sweep(&base, None);
        assert!(
            !base.join("rootfs/.tmp-4000000-0").exists(),
            "dead unpack kept"
        );
        assert!(
            base.join(format!("rootfs/.tmp-{}-0", std::process::id()))
                .exists(),
            "a live process's unpack was removed"
        );
        assert!(!base.join("run/4000000-0").exists());
        assert!(
            bystander.try_wait().unwrap().is_none(),
            "an unrelated process was killed"
        );
        let _ = bystander.kill();
        let _ = bystander.wait();
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod confinement_tests {
    use super::limit_is_set;

    #[test]
    fn only_a_present_non_max_value_is_a_limit() {
        assert!(limit_is_set(Some("8589934592\n")));
        assert!(limit_is_set(Some("512")));
        assert!(!limit_is_set(Some("max\n")));
        assert!(!limit_is_set(Some("")));
        assert!(!limit_is_set(None));
    }
}
