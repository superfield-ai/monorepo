//! The launcher tiers, and the unprivileged tier: a service as a plain process of the invoking user, with no root,
//! no namespaces, and no admin setup. Design: `docs/design/runtime-unprivileged.md`.
//!
//! `Runtime::open` calls [`choose`] and uses the first tier that works: root, then unprivileged. It never requires
//! root.
//!
//! The unprivileged launch does this for each service:
//!
//! 1. Unpack each digest-verified layer once into the user's cache (`<cache>/layers/<hex>`).
//! 2. [`merge`] the layers into one tree under the container directory. A file is a hard link to the cache, unless
//!    the service may write it (an image volume), which is copied. Hard links share inodes with the cache, so the
//!    tree must never be writable: the Landlock policy ([`policy_for`]) grants the tree read and execute only.
//! 3. Point every program of the tree at the image's own loader and libraries ([`crate::retarget`]): a dynamic
//!    program's copy names the tree's loader in `PT_INTERP` and the tree's library directories in `DT_RPATH`. The
//!    entry binary, and every program it starts, then runs straight from the tree with the image's loader, and
//!    `/proc/self/exe` is the program itself.
//! 4. Between `fork` and `exec`: join a child of the user's delegated cgroup, set `no_new_privs`, apply Landlock
//!    (files and TCP ports), start the path supervisor ([`crate::translate`]), then the seccomp filter that the root
//!    tier installs and the program that stops each path system call for the supervisor. An absolute image path a
//!    program computes while it runs, such as `/usr/lib/git-core/git-http-backend`, then names the tree's file.

use std::fmt;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::cgroup::Cgroup;
use crate::error::{Error, Result};
use crate::health::Probe;
use crate::landlock::{self, Policy};
use crate::launch::{command_line, Container, Network};
use crate::plain;
use crate::seccomp;
use crate::service::ServiceSpec;
use crate::store::{ImageStore, ResolvedImage};
use crate::sys;
use crate::unpack::{ensure_plain_layer, OPAQUE, WHITEOUT};

/// Which launcher runs the services of a [`crate::Runtime`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// Root: namespaces, cgroup, overlayfs, seccomp.
    #[default]
    Root,
    /// A plain process of the invoking user, confined by `no_new_privs`, seccomp, Landlock, and a cgroup.
    Unprivileged,
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Tier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tier::Root => "root",
            Tier::Unprivileged => "unprivileged",
        }
    }

    /// What `melt` prints when this tier runs services. `None` for a tier with namespaces.
    pub fn warning(&self) -> Option<&'static str> {
        match self {
            Tier::Unprivileged => Some(
                "warning: services run on the unprivileged tier. There are no namespaces, so isolation is weak. \
                 Landlock, seccomp, and cgroup limits are a confinement aid, not a security boundary. \
                 Do not run an image you do not trust",
            ),
            _ => None,
        }
    }
}

/// The result of probing the host: the tier to use, and why each better tier was not used.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Chosen {
    pub tier: Tier,
    pub skipped: Vec<String>,
}

/// The environment variable that caps the tier: `root` or `unprivileged`. It only lowers the choice.
/// A test uses it to run the unprivileged tier as root, and an operator uses it to force the weakest tier.
pub const TIER_CAP: &str = "MELT_RUNTIME_TIER";

/// Read [`TIER_CAP`].
pub(crate) fn cap_from_env() -> std::result::Result<Option<Tier>, String> {
    match std::env::var(TIER_CAP) {
        Err(_) => Ok(None),
        Ok(v) => match v.as_str() {
            "" => Ok(None),
            "root" => Ok(Some(Tier::Root)),
            "unprivileged" => Ok(Some(Tier::Unprivileged)),
            "rootless" => Err(format!(
                "{TIER_CAP}=rootless is refused: the rootless tier was removed. Use unprivileged, or for \
                 namespaces as an ordinary user use `provider: fastenv` with `tier: grant`"
            )),
            other => Err(format!(
                "{TIER_CAP} must be root or unprivileged, not {other:?}"
            )),
        },
    }
}

/// Pick the first tier that works: root when the process is root, then unprivileged. The unprivileged probe runs
/// only when root did not work. `cap` skips the tier above it. Fails only when no tier works, naming each reason.
pub(crate) fn choose(
    euid: u32,
    cap: Option<Tier>,
    unprivileged: impl FnOnce() -> std::result::Result<(), String>,
) -> std::result::Result<Chosen, String> {
    let mut skipped = Vec::new();
    if cap != Some(Tier::Unprivileged) {
        if euid == 0 {
            return Ok(Chosen {
                tier: Tier::Root,
                skipped,
            });
        }
        skipped.push("root tier: this process is not root".to_string());
    } else {
        skipped.push(format!("root tier: capped by {TIER_CAP}"));
    }
    match unprivileged() {
        Ok(()) => Ok(Chosen {
            tier: Tier::Unprivileged,
            skipped,
        }),
        Err(why) => {
            skipped.push(format!("unprivileged tier: {why}"));
            Err(skipped.join("; "))
        }
    }
}

/// Whether the host can run the unprivileged tier: Landlock with TCP rules, and a seccomp filter for this CPU.
pub(crate) fn probe_unprivileged() -> std::result::Result<(), String> {
    match landlock::abi() {
        Ok(v) if v >= landlock::MIN_ABI => {}
        Ok(v) => {
            return Err(format!(
                "Landlock ABI {v} has no TCP rules; ABI {} (Linux 6.7) is needed",
                landlock::MIN_ABI
            ))
        }
        Err(e) => return Err(format!("Landlock is not available ({e})")),
    }
    seccomp::default_programs().map_err(|e| e.to_string())?;
    Ok(())
}

/// Where the unprivileged tier keeps unpacked layers.
pub(crate) fn cache_dir() -> std::result::Result<PathBuf, String> {
    plain::base_dir().map(|b| b.join("layers"))
}

/// A cgroup this user may create children in, with a note when there is none. Probed by making and removing one.
pub(crate) fn delegated_cgroups() -> (Option<PathBuf>, Option<String>) {
    let root = match plain::delegated_root() {
        Ok(r) => r,
        Err(e) => return (None, Some(format!("no cgroup limits: {e}"))),
    };
    let probe = format!("melt-probe-{}", std::process::id());
    let limits = crate::launch::Limits {
        memory_bytes: Some(1 << 40),
        pids: Some(1 << 20),
        cpu_millis: None,
    };
    match Cgroup::create(&root, &probe, &limits) {
        Ok(cg) => {
            let _ = cg.remove();
            (Some(root), None)
        }
        Err(e) => (
            None,
            Some(format!(
                "no cgroup limits: cannot make a child of {} with memory and pids limits ({e}); \
                 services run without memory, process, or CPU limits",
                root.display()
            )),
        ),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Merging layers
// ---------------------------------------------------------------------------------------------------------------

/// Merge unpacked layers (lowest first) into `dst`. A regular file becomes a hard link to the layer's file, so the
/// cache is not duplicated, unless its path is at or under one of `copy` (paths relative to the root, no leading
/// slash), which are copied because the service may write them. A link that the file system refuses falls back to
/// a copy. Whiteouts and opaque markers apply to the lower layers.
pub(crate) fn merge(layers: &[PathBuf], dst: &Path, copy: &[String]) -> Result<()> {
    fs::create_dir_all(dst)?;
    for layer in layers {
        merge_dir(layer, dst, Path::new(""), copy, true)?;
    }
    for c in copy {
        let dir = dst.join(c);
        if !dir.exists() {
            fs::create_dir_all(&dir)?;
        }
    }
    Ok(())
}

fn under_copy(rel: &Path, copy: &[String]) -> bool {
    copy.iter().any(|c| rel.starts_with(c))
}

fn merge_dir(src: &Path, dst: &Path, rel: &Path, copy: &[String], top: bool) -> Result<()> {
    if src.join(OPAQUE).exists() {
        for e in fs::read_dir(dst)? {
            remove_any(&e?.path())?;
        }
    }
    for e in fs::read_dir(src)? {
        let e = e?;
        let name = e.file_name();
        let text = name.to_string_lossy();
        if text == OPAQUE || (top && text == ".melt-ready") {
            continue;
        }
        if let Some(hidden) = text.strip_prefix(WHITEOUT) {
            remove_any(&dst.join(hidden))?;
            continue;
        }
        let from = e.path();
        let to = dst.join(&name);
        let sub = rel.join(&name);
        let ft = e.file_type()?;
        if ft.is_dir() {
            match fs::symlink_metadata(&to) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => {
                    remove_any(&to)?;
                    fs::create_dir(&to)?;
                }
                Err(_) => fs::create_dir(&to)?,
            }
            // This tree is the service's own, so its owner must be able to remove it again.
            let mode = fs::metadata(&from)?.permissions().mode();
            fs::set_permissions(&to, fs::Permissions::from_mode(mode | 0o700))?;
            merge_dir(&from, &to, &sub, copy, false)?;
        } else if ft.is_symlink() {
            remove_any(&to)?;
            // A link of the image is followed inside the tree: an absolute target is made relative to the link's
            // directory, and `..` never climbs above the root. The link is a new file, so the cache is unchanged.
            let target = fs::read_link(&from)?;
            let target = crate::translate::contained_link(&sub, &target).unwrap_or(target);
            std::os::unix::fs::symlink(target, &to)?;
        } else {
            remove_any(&to)?;
            if under_copy(&sub, copy) || fs::hard_link(&from, &to).is_err() {
                fs::copy(&from, &to)?;
            }
        }
    }
    Ok(())
}

fn remove_any(p: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p),
        Ok(_) => fs::remove_file(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The Landlock policy
// ---------------------------------------------------------------------------------------------------------------

/// Where one service's files are.
pub(crate) struct Layout {
    /// The merged tree: read and execute only.
    pub root: PathBuf,
    /// The service's own writable directories.
    pub data: PathBuf,
    pub tmp: PathBuf,
    /// Image volume paths inside `root`, copied rather than linked, and writable.
    pub volumes: Vec<PathBuf>,
}

/// Build the Landlock policy of a service from its spec, the way the other tiers read the same spec: the files and
/// the ports. The tree is read-only except the service's own directories, its declared volumes, and the mounts the
/// spec asks to be writable. Ports are the health probe's port and `tcp_ports`.
pub(crate) fn policy_for(spec: &ServiceSpec, l: &Layout) -> Policy {
    let mut p = Policy::default();
    p.paths.push((l.root.clone(), landlock::FS_READ));
    for w in [&l.data, &l.tmp].into_iter().chain(&l.volumes) {
        p.paths.push((w.clone(), landlock::FS_ALL));
    }
    for m in &spec.mounts {
        let rights = if m.read_only {
            landlock::FS_READ & !landlock::FS_EXECUTE
        } else {
            landlock::FS_ALL
        };
        p.paths.push((m.source.clone(), rights));
    }
    p.paths.push((
        PathBuf::from("/proc"),
        landlock::FS_READ & !landlock::FS_EXECUTE,
    ));
    for dev in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
        p.optional.push((PathBuf::from(dev), landlock::FS_DEVICE));
    }
    let mut ports: Vec<u16> = spec.tcp_ports.clone();
    match &spec.health.probe {
        Probe::Http { port, .. } | Probe::Tcp { port } | Probe::Postgres { port, .. } => {
            ports.push(*port)
        }
        // The broker probe dials a host socket from the supervisor, not from the workload: no port to open.
        Probe::PostgresBroker { .. } => {}
    }
    ports.sort_unstable();
    ports.dedup();
    p.tcp_bind = ports.clone();
    p.tcp_connect = ports;
    p
}

/// What a spec asks for that this tier cannot give. Each is refused by name unless the caller accepted weak
/// isolation (`ServiceSpec::weak_isolation_ok`). A writable root is refused always: the tree shares inodes with
/// the cache. The user the image or the spec names is not refused: the tier never assumes root, the service runs
/// as the invoking user, and a non-root image user is the normal case (owner decision, 18 October 2026).
pub(crate) fn refusals(spec: &ServiceSpec) -> Vec<String> {
    let mut out = Vec::new();
    if !spec.read_only_root {
        out.push(
            "a writable root: the tree shares files with the layer cache, so the root is always read-only here; \
             write to a volume or the data directory instead"
                .to_string(),
        );
    }
    if !spec.weak_isolation_ok && spec.network == Network::Private {
        out.push("a private network (no network namespace without root)".into());
    }
    if spec.network == Network::Bridge {
        out.push("a bridge network (veth and a bridge need root)".into());
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// Launch
// ---------------------------------------------------------------------------------------------------------------

fn set_env(env: &mut Vec<(String, String)>, k: &str, v: &str) {
    env.retain(|(n, _)| n != k);
    env.push((k.to_string(), v.to_string()));
}

/// An environment variable name for a mount target: `/run/secrets` is `MELT_MOUNT_RUN_SECRETS`. The rule is
/// `melt_core::mount::var`, which a service uses to find the mount again.
fn mount_var(target: &str) -> String {
    melt_core::mount::var(target)
}

pub(crate) struct Launch<'a> {
    pub id: String,
    pub spec: &'a ServiceSpec,
    pub image: &'a ResolvedImage,
    pub store: &'a ImageStore,
    pub containers: &'a Path,
    pub cache: &'a Path,
    pub cgroups: Option<&'a Path>,
    /// Start the path supervisor ([`crate::translate`]). `false` where the host does not allow it.
    pub translate_paths: bool,
}

pub(crate) fn launch(l: Launch<'_>) -> Result<Container> {
    let process = l.image.process();
    let account = own_account(l.spec).map_err(|reason| Error::Refused {
        step: "switch to the service's own account",
        reason,
    })?;
    let refused = refusals(l.spec);
    if !refused.is_empty() {
        return Err(Error::Refused {
            step: "choose the launcher tier",
            reason: format!(
                "the unprivileged tier cannot give {}. Set weak_isolation_ok on the service to accept weak isolation",
                refused.join(", and ")
            ),
        });
    }
    let mut layer_dirs = Vec::new();
    for layer in &l.image.layers {
        layer_dirs.push(ensure_plain_layer(l.store, layer, l.cache)?);
    }
    if layer_dirs.is_empty() {
        return Err(Error::Invalid(format!(
            "image {} has no layers",
            l.image.digest
        )));
    }
    let dir = l.containers.join(&l.id);
    let volumes: Vec<String> = process
        .and_then(|p| p.volumes().clone())
        .unwrap_or_default()
        .iter()
        .map(|v| v.trim_matches('/').to_string())
        .filter(|v| !v.is_empty() && !v.split('/').any(|c| c == ".." || c == "."))
        .collect();
    let layout = Layout {
        root: dir.join("root"),
        data: dir.join("data"),
        tmp: dir.join("tmp"),
        volumes: volumes.iter().map(|v| dir.join("root").join(v)).collect(),
    };
    let outcome = start(&l, &layout, &dir, &layer_dirs, &volumes, account);
    if outcome.is_err() {
        let _ = remove_container_dir(&dir);
    }
    outcome
}

fn start(
    l: &Launch<'_>,
    layout: &Layout,
    dir: &Path,
    layer_dirs: &[PathBuf],
    volumes: &[String],
    account: Option<(u32, u32)>,
) -> Result<Container> {
    let process = l.image.process();
    for d in [&layout.data, &layout.tmp] {
        fs::create_dir_all(d)?;
        fs::set_permissions(d, fs::Permissions::from_mode(0o700))?;
    }
    merge(layer_dirs, &layout.root, volumes)?;
    let root = &layout.root;
    crate::retarget::tree(root).map_err(|e| {
        Error::Invalid(format!(
            "point the programs of image {} at its own loader: {e}",
            l.image.digest
        ))
    })?;

    // The command line: the spec's entrypoint or the image's, then the spec's arguments or the image's command.
    let argv = command_line(
        process,
        l.spec.entrypoint.as_deref(),
        l.spec.args.as_deref(),
    );
    if argv.is_empty() {
        return Err(Error::Invalid(format!(
            "image {} has no entrypoint or cmd, and no arguments were given",
            l.image.digest
        )));
    }

    // The environment: the image's, then the spec's, with the image's own PATH moved into the tree.
    let mut env: Vec<(String, String)> = Vec::new();
    for kv in process.and_then(|p| p.env().clone()).unwrap_or_default() {
        if let Some((k, v)) = kv.split_once('=') {
            set_env(&mut env, k, v);
        }
    }
    for (k, v) in &l.spec.env {
        if k.is_empty() || k.contains('=') {
            return Err(Error::Invalid(format!(
                "environment name {k:?} is not valid"
            )));
        }
        set_env(&mut env, k, v);
    }
    let image_path = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
    let in_tree_path: Vec<String> = image_path
        .split(':')
        .filter(|d| d.starts_with('/'))
        .map(|d| {
            root.join(d.trim_start_matches('/'))
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    set_env(&mut env, "PATH", &in_tree_path.join(":"));
    if !env.iter().any(|(k, _)| k == "HOME") {
        set_env(&mut env, "HOME", &layout.data.to_string_lossy());
    }
    set_env(&mut env, "TMPDIR", &layout.tmp.to_string_lossy());
    set_env(&mut env, "MELT_TIER", Tier::Unprivileged.as_str());
    set_env(&mut env, "MELT_ROOT", &root.to_string_lossy());
    set_env(&mut env, "MELT_DATA", &layout.data.to_string_lossy());
    for m in &l.spec.mounts {
        set_env(&mut env, &mount_var(&m.target), &m.source.to_string_lossy());
    }
    // The service runs as the invoking uid, and its programs read the image's own user database, which seldom names
    // that uid. The image's libnss_wrapper then serves an entry for it, the way `testpg` does (`plain::Image`).
    let image = plain::Image { root: root.clone() };
    let identity = match account {
        Some((uid, gid)) => image.service_identity_for(&layout.data, uid, gid),
        None => image.service_identity(&layout.data),
    };
    if let Some(id) = identity.map_err(Error::Invalid)? {
        for (k, mut v) in id.vars() {
            // A preload the image or the spec names stays, after the wrapper.
            if k == "LD_PRELOAD" {
                if let Some((_, old)) = env.iter().find(|(n, o)| n == k && !o.is_empty()) {
                    v = format!("{v}:{old}");
                }
            }
            set_env(&mut env, k, &v);
        }
    }

    // The entry binary inside the tree.
    let entry = if argv[0].contains('/') {
        plain::resolve_in(root, &argv[0])
    } else {
        in_tree_path
            .iter()
            .find_map(|d| plain::resolve_in(Path::new("/"), &format!("{d}/{}", argv[0])))
            .filter(|p| p.is_file())
    }
    .filter(|p| p.is_file())
    .ok_or_else(|| {
        Error::NotFound(format!(
            "the entry program {} is not in the image {}",
            argv[0], l.image.digest
        ))
    })?;
    // The entry runs straight from the tree: its own headers name the image's loader and libraries. An `argv[0]`
    // with a slash is an image path, which is the entry's path in the tree here. A bare name stays as written.
    let mut cmd = Command::new(&entry);
    if !argv[0].contains('/') {
        cmd.arg0(&argv[0]);
    }
    cmd.args(&argv[1..]);
    cmd.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
    let workdir = process
        .and_then(|p| p.working_dir().clone())
        .filter(|w| w.starts_with('/') && w != "/")
        .and_then(|w| plain::resolve_in(root, &w))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| layout.data.clone());
    // A service of its own account enters its directory once it is that account: the data directory is its own and
    // closed to the invoking account. The C string is made here, so the child only makes the system call.
    let own_workdir = match account {
        Some(_) => Some(
            std::ffi::CString::new(workdir.as_os_str().as_encoded_bytes())
                .map_err(|_| Error::Invalid(format!("{} holds a NUL byte", workdir.display())))?,
        ),
        None => {
            cmd.current_dir(workdir);
            None
        }
    };

    // Everything the child needs is made here, so the code between fork and exec only makes system calls.
    let ruleset = landlock::build(&policy_for(l.spec, layout)).map_err(|e| Error::Refused {
        step: "build the Landlock ruleset",
        reason: e.to_string(),
    })?;
    let programs = seccomp::default_programs()?;
    // The path supervisor's table and filter: everything it reads after the fork is built here.
    let paths = if l.translate_paths {
        let mut pass = vec![
            layout.data.clone(),
            layout.tmp.clone(),
            PathBuf::from("/proc"),
            PathBuf::from("/dev"),
        ];
        let mut binds = vec![(PathBuf::from("/tmp"), layout.tmp.clone())];
        for m in &l.spec.mounts {
            pass.push(m.source.clone());
            binds.push((PathBuf::from(&m.target), m.source.clone()));
        }
        Some((
            crate::translate::Table::new(root, &pass, &binds),
            crate::translate::filter()?,
            crate::translate::supervisor_filter()?,
        ))
    } else {
        None
    };
    let cgroup = match l.cgroups {
        Some(root) => Cgroup::create(root, &l.id, &l.spec.limits).ok(),
        None => None,
    };
    let procs: Option<File> = match &cgroup {
        Some(cg) => Some(
            fs::OpenOptions::new()
                .write(true)
                .open(cg.path().join("cgroup.procs"))?,
        ),
        None => None,
    };
    let log = File::create(dir.join("log"))?;
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0);
    if let Some((uid, gid)) = account {
        // The service's own directories become its account's: its data and temporary directories, and the image's
        // volumes, which are copies. The tree stays the invoking user's and read-only to the service.
        for d in [&layout.data, &layout.tmp] {
            sys::lchown(d, uid, gid)?;
        }
        for v in &layout.volumes {
            chown_tree(v, uid, gid)?;
        }
    }
    let ruleset_fd = ruleset.as_raw_fd();
    let procs_fd = procs.as_ref().map(|f| f.as_raw_fd());
    // SAFETY: the closure makes only system calls on descriptors that stay open until `spawn` returns, and reads
    // data the parent built before the fork. It allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            if let Some(fd) = procs_fd {
                // Writing 0 moves the writer itself, before the program runs, so every child is inside.
                let r = libc::write(fd, b"0".as_ptr().cast(), 1);
                if r != 1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The service's own account, while the invoking account's CAP_SETUID and CAP_SETGID are still held.
            if let Some((uid, gid)) = account {
                become_account(uid, gid)?;
            }
            if let Some(w) = &own_workdir {
                if libc::chdir(w.as_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            // After the cgroup write, and before the supervisor forks, so it holds none either.
            drop_capabilities()?;
            if account.is_some() {
                // The UID change made this process not dumpable, so the path supervisor, of the same account, could
                // not read its memory at the first system call it stops. Exec would set it again; with no capability
                // left there is nothing to guard until then.
                if libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            landlock::restrict(ruleset_fd)?;
            // After Landlock, so the supervisor is inside the service's domain. Before the service's seccomp, so
            // no path call stops before it is attached. The supervisor installs its own filter once attached.
            if let Some((table, _, own)) = &paths {
                crate::translate::start(table, own)?;
            }
            for prog in [&programs.allow, &programs.clone3]
                .into_iter()
                .chain(paths.as_ref().map(|(_, f, _)| f))
            {
                seccompiler::apply_filter(prog)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
            }
            Ok(())
        });
    }
    let child = cmd.spawn();
    drop(procs);
    drop(ruleset);
    let child = match child {
        Ok(c) => c,
        Err(e) => {
            if let Some(cg) = &cgroup {
                cg.kill();
                let _ = cg.remove();
            }
            return Err(Error::Launch {
                step: "start the service",
                errno: e.raw_os_error().unwrap_or(libc::EIO),
            });
        }
    };
    let pid = child.id() as i32;
    // The child is not reaped until a wait, so the number cannot be reused before these calls.
    let identity = sys::pidfd_open(pid).and_then(|fd| Ok((fd, sys::start_time(pid)?)));
    // Dropping a `Child` neither waits nor kills. The container reaps it through its pidfd.
    drop(child);
    let (pidfd, start_time) = match identity {
        Ok(v) => v,
        Err(e) => {
            let _ = sys::kill(-pid, libc::SIGKILL);
            let _ = sys::waitpid(pid, true);
            if let Some(cg) = &cgroup {
                let _ = cg.remove();
            }
            return Err(e.into());
        }
    };
    Ok(Container::from_parts(
        l.id.clone(),
        pid,
        pidfd,
        start_time,
        cgroup,
        Tier::Unprivileged,
        dir.to_path_buf(),
        Network::Host,
    ))
}

/// `struct __user_cap_header_struct` of `capget(2)`.
#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

/// `struct __user_cap_data_struct` of `capget(2)`. Version 3 takes two: capabilities 0 to 31, then 32 to 63.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const CAP_VERSION_3: u32 = 0x2008_0522;
const CAP_SETPCAP: u32 = 8;
const CAP_CHOWN: u32 = 0;
const CAP_KILL: u32 = 5;
const CAP_SETGID: u32 = 6;
const CAP_SETUID: u32 = 7;

/// What running a service as an account of its own takes from the invoking account: `CAP_SETUID` and `CAP_SETGID`
/// to start it as that account, `CAP_CHOWN` to give it its directories, `CAP_KILL` to stop it.
const OWN_ACCOUNT_CAPS: [(u32, &str); 4] = [
    (CAP_SETUID, "CAP_SETUID"),
    (CAP_SETGID, "CAP_SETGID"),
    (CAP_CHOWN, "CAP_CHOWN"),
    (CAP_KILL, "CAP_KILL"),
];

/// `uid` or `uid:gid`, as numbers. A bare `uid` is its own group, as `melt deploy` reads it.
fn numeric_account(user: &str) -> Option<(u32, u32)> {
    match user.split_once(':') {
        Some((u, g)) => Some((u.parse().ok()?, g.parse().ok()?)),
        None => {
            let u = user.parse().ok()?;
            Some((u, u))
        }
    }
}

/// The account a service with `own_account` runs as, given the invoking UID and its effective capability set
/// (capabilities 0 to 31). `None` when the spec does not ask for one. Refuses, by name, a user that is not numeric,
/// root (UID or group 0), the invoking UID, and an invoking account that lacks a capability it takes.
pub(crate) fn account_for(
    spec: &ServiceSpec,
    euid: u32,
    effective: u32,
) -> std::result::Result<Option<(u32, u32)>, String> {
    if !spec.own_account {
        return Ok(None);
    }
    let user = spec.user.as_deref().unwrap_or("");
    let (uid, gid) = numeric_account(user).ok_or_else(|| {
        format!(
            "service {} runs as an account of its own and names no numeric user (uid or uid:gid), got {user:?}",
            spec.name
        )
    })?;
    if uid == 0 || gid == 0 {
        return Err(format!(
            "service {} would run as root ({user}). An account of its own is never root",
            spec.name
        ));
    }
    if uid == euid {
        return Err(format!(
            "service {} would run as UID {uid}, the invoking account. An account of its own is another account",
            spec.name
        ));
    }
    let missing: Vec<&str> = OWN_ACCOUNT_CAPS
        .iter()
        .filter(|(c, _)| effective & (1 << c) == 0)
        .map(|(_, n)| *n)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "service {} runs as UID {uid}, which needs {} on the invoking account (UID {euid}), and it does not hold {}",
            spec.name,
            OWN_ACCOUNT_CAPS.map(|(_, n)| n).join(", "),
            missing.join(", ")
        ));
    }
    Ok(Some((uid, gid)))
}

/// [`account_for`] for this process.
fn own_account(spec: &ServiceSpec) -> std::result::Result<Option<(u32, u32)>, String> {
    if !spec.own_account {
        return Ok(None);
    }
    // SAFETY: geteuid has no preconditions, and capget writes only the two structs it is given.
    let (euid, caps) = unsafe { (libc::geteuid(), capget()) };
    let caps = caps.map_err(|e| format!("read this process's capabilities: {e}"))?;
    account_for(spec, euid, caps[0].effective)
}

/// Give a directory and everything under it to `uid` and `gid`. Symbolic links are changed, never followed.
fn chown_tree(dir: &Path, uid: u32, gid: u32) -> Result<()> {
    sys::lchown(dir, uid, gid)?;
    if fs::symlink_metadata(dir)?.is_dir() {
        for e in fs::read_dir(dir)? {
            chown_tree(&e?.path(), uid, gid)?;
        }
    }
    Ok(())
}

/// Become `uid` and `gid` with no supplementary group, between `fork` and `exec`. Raw system calls, as the root
/// tier makes them. The capabilities are dropped after it, by [`drop_capabilities`].
///
/// # Safety
///
/// Only between `fork` and `exec`, in the child.
unsafe fn become_account(uid: u32, gid: u32) -> std::io::Result<()> {
    let empty: [libc::gid_t; 0] = [];
    for r in [
        libc::syscall(libc::SYS_setgroups, 0usize, empty.as_ptr()),
        libc::syscall(libc::SYS_setresgid, gid, gid, gid),
        libc::syscall(libc::SYS_setresuid, uid, uid, uid),
    ] {
        if r != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Run `cmd` as the account `uid`/`gid` and nothing more: between `fork` and `exec` the child sets `no_new_privs`,
/// drops every supplementary group, sets its real, effective and saved UID and GID to the account's
/// ([`become_account`]), and drops every capability ([`drop_capabilities`]). `melt deploy` starts the native
/// client of each workload account this way under `accounts: separate` with `fastenv.accounts`, so the controller
/// that dials an account's fastenv server has that server's UID ("Separate accounts" in
/// `melt/docs/design/deploy.md`). The invoking account needs `CAP_SETUID` and `CAP_SETGID` unless it already is
/// the account.
///
/// One case is let through: a process that already runs as exactly `uid` and `gid` (real, effective and saved)
/// and may not call `setgroups` keeps the supplementary groups it was started with. Without `CAP_SETGID` it holds
/// nothing it could give up there. This is the one-account CI host, where the tests take the accounts as UIDs of
/// one process (`melt/docs/decisions.md`). The deploy never asks for it on a real host: the deploying UID is
/// refused as a workload account.
pub fn as_account(cmd: &mut Command, uid: u32, gid: u32) {
    // SAFETY: the closure makes only raw system calls and allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            match become_account(uid, gid) {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(libc::EPERM) && already(uid, gid) => {}
                Err(e) => return Err(e),
            }
            // `become_account` stops at the first failing call, so after a let-through `setgroups` the ids are
            // set again here. Each is a no-op for a process that already holds them.
            for r in [
                libc::syscall(libc::SYS_setresgid, gid, gid, gid),
                libc::syscall(libc::SYS_setresuid, uid, uid, uid),
            ] {
                if r != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            drop_capabilities()
        });
    }
}

/// This process's real, effective and saved UID and GID are all `uid` and `gid`. Raw system calls only.
///
/// # Safety
///
/// Callable between `fork` and `exec`.
unsafe fn already(uid: u32, gid: u32) -> bool {
    let (mut r, mut e, mut s) = (0, 0, 0);
    let (mut rg, mut eg, mut sg) = (0, 0, 0);
    libc::getresuid(&mut r, &mut e, &mut s) == 0
        && libc::getresgid(&mut rg, &mut eg, &mut sg) == 0
        && [r, e, s] == [uid; 3]
        && [rg, eg, sg] == [gid; 3]
}

/// Remove a container directory. When a service ran as an account of its own, the directories it owns hold its
/// files, which the invoking account cannot remove: `rm` runs as their owner first to empty them, and the invoking
/// account then removes the rest. The common case, every directory the invoking account's, is one removal.
pub(crate) fn remove_container_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    if fs::symlink_metadata(dir.join("data")).is_ok_and(|m| m.uid() != me) {
        let mut foreign = Vec::new();
        foreign_dirs(dir, me, &mut foreign);
        let rm = ["/usr/bin/rm", "/bin/rm"]
            .into_iter()
            .find(|p| Path::new(p).is_file());
        for (path, uid, gid) in foreign {
            let Some(rm) = rm else { break };
            let mut cmd = Command::new(rm);
            cmd.args(["-rf", "--one-file-system", "--"])
                .arg(&path)
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // SAFETY: the closure makes only raw system calls.
            unsafe {
                cmd.pre_exec(move || become_account(uid, gid));
            }
            // It cannot unlink the directory itself, whose parent is not its own. The invoking account takes the
            // emptied directory back (CAP_CHOWN), so the removal below can list it and unlink it.
            let _ = cmd.status();
            // SAFETY: getegid has no preconditions.
            let _ = sys::lchown(&path, me, unsafe { libc::getegid() });
        }
    }
    crate::unpack::remove_tree(dir)
}

/// The directories under `dir` that another account owns, not descending into them.
fn foreign_dirs(dir: &Path, me: u32, out: &mut Vec<(PathBuf, u32, u32)>) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(m) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        if !m.is_dir() {
            continue;
        }
        if m.uid() != me && m.uid() != 0 {
            out.push((e.path(), m.uid(), m.gid()));
        } else {
            foreign_dirs(&e.path(), me, out);
        }
    }
}

/// The calling process's effective, permitted, and inheritable sets.
unsafe fn capget() -> std::io::Result<[CapData; 2]> {
    let mut h = CapHeader {
        version: CAP_VERSION_3,
        pid: 0,
    };
    let mut d = [CapData::default(); 2];
    if libc::syscall(libc::SYS_capget, &mut h as *mut CapHeader, d.as_mut_ptr()) != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(d)
}

/// Drop every capability the calling process holds, between `fork` and `exec`, and check that none is left. The
/// tier never runs with capabilities: root with the tier capped by `MELT_RUNTIME_TIER` would otherwise keep all of
/// them, and `CAP_SYS_PTRACE` alone would let the service attach to its supervisor.
///
/// As root (or with `CAP_SETPCAP`): the bounding set is emptied, `SECBIT_NOROOT` and `SECBIT_NO_CAP_AMBIENT_RAISE`
/// are set and locked, so no later `exec` gives root its capabilities back. Then, for every caller that holds one,
/// the ambient set is cleared and the effective, permitted, and inheritable sets are set to empty. An ordinary user
/// holds none, and its bounding set cannot be changed without `CAP_SETPCAP`; `no_new_privs` keeps it from gaining
/// any at `exec`. Allocates nothing.
///
/// # Safety
///
/// Only between `fork` and `exec`, in the child.
unsafe fn drop_capabilities() -> std::io::Result<()> {
    let err = std::io::Error::last_os_error;
    let held = capget()?;
    let root = libc::geteuid() == 0;
    let any = held
        .iter()
        .any(|d| d.effective | d.permitted | d.inheritable != 0);
    if !root && !any {
        return Ok(());
    }
    let bounding = root || held[0].effective & (1 << CAP_SETPCAP) != 0;
    if bounding {
        let bits = libc::SECBIT_NOROOT
            | libc::SECBIT_NOROOT_LOCKED
            | libc::SECBIT_NO_CAP_AMBIENT_RAISE
            | libc::SECBIT_NO_CAP_AMBIENT_RAISE_LOCKED;
        if libc::prctl(libc::PR_SET_SECUREBITS, bits as libc::c_ulong, 0, 0, 0) != 0 {
            return Err(err());
        }
        for cap in 0..64 {
            if libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) != 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
                    // Past the last capability this kernel knows.
                    break;
                }
                return Err(err());
            }
        }
    }
    if libc::prctl(
        libc::PR_CAP_AMBIENT,
        libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
        0,
        0,
        0,
    ) != 0
    {
        return Err(err());
    }
    let mut h = CapHeader {
        version: CAP_VERSION_3,
        pid: 0,
    };
    let none = [CapData::default(); 2];
    if libc::syscall(libc::SYS_capset, &mut h as *mut CapHeader, none.as_ptr()) != 0 {
        return Err(err());
    }
    // Check, rather than trust: nothing in any set.
    let left = capget()?;
    let mut clean = left
        .iter()
        .all(|d| d.effective | d.permitted | d.inheritable == 0);
    if bounding {
        for cap in 0..64 {
            match libc::prctl(libc::PR_CAPBSET_READ, cap as libc::c_ulong, 0, 0, 0) {
                0 => {}
                1 => clean = false,
                _ => break,
            }
        }
    }
    if !clean {
        return Err(std::io::Error::from_raw_os_error(libc::EPERM));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::HealthCheck;
    use crate::launch::Mount;
    use crate::reference::Digest;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn an_entrypoint_override_drops_the_image_command() {
        let config: oci_spec::image::Config =
            serde_json::from_str(r#"{"Entrypoint":["docker-entrypoint.sh"],"Cmd":["postgres"]}"#)
                .unwrap();
        let c = Some(&config);
        let e = vec!["/bin/initdb".to_string()];
        let a = vec!["-D".to_string(), "/d".to_string()];
        // The image's own command line, and the spec's arguments in place of its Cmd.
        assert_eq!(
            command_line(c, None, None),
            ["docker-entrypoint.sh", "postgres"]
        );
        assert_eq!(
            command_line(c, None, Some(&a)),
            ["docker-entrypoint.sh", "-D", "/d"]
        );
        // An entrypoint override drops the image's Cmd, which was written for the image's entrypoint.
        assert_eq!(command_line(c, Some(&e), None), ["/bin/initdb"]);
        assert_eq!(
            command_line(c, Some(&e), Some(&a)),
            ["/bin/initdb", "-D", "/d"]
        );
    }

    fn ok() -> std::result::Result<(), String> {
        Ok(())
    }
    fn no(why: &str) -> impl FnOnce() -> std::result::Result<(), String> + '_ {
        move || Err(why.to_string())
    }

    #[test]
    fn root_is_chosen_first_and_nothing_below_is_probed() {
        let c = choose(0, None, || panic!("unprivileged probed")).unwrap();
        assert_eq!(c.tier, Tier::Root);
        assert!(c.skipped.is_empty());
    }

    #[test]
    fn a_stock_host_falls_back_to_unprivileged() {
        let c = choose(1003, None, ok).unwrap();
        assert_eq!(c.tier, Tier::Unprivileged);
        assert_eq!(c.skipped, vec!["root tier: this process is not root"]);
        assert!(!c.skipped.iter().any(|n| n.contains("rootless")));
    }

    #[test]
    fn when_no_tier_works_every_reason_is_named() {
        let e = choose(1003, None, no("Landlock is not available")).unwrap_err();
        for needle in ["root tier", "unprivileged tier", "Landlock"] {
            assert!(e.contains(needle), "{needle} missing from {e}");
        }
    }

    #[test]
    fn a_cap_lowers_the_tier_and_never_raises_it() {
        // Root, but capped to the weakest tier.
        let c = choose(0, Some(Tier::Unprivileged), ok).unwrap();
        assert_eq!(c.tier, Tier::Unprivileged);
        assert!(c.skipped[0].contains("capped"));
        // A cap of root changes nothing for a user who is not root.
        let c = choose(1003, Some(Tier::Root), ok).unwrap();
        assert_eq!(c.tier, Tier::Unprivileged);
        // A cap does not make a missing capability appear.
        assert!(choose(1003, Some(Tier::Unprivileged), no("no landlock")).is_err());
    }

    #[test]
    fn the_rootless_tier_name_is_refused_by_name() {
        if !crate::testchild::in_child(|c| {
            c.env(TIER_CAP, "rootless");
        }) {
            return;
        }
        let t = scratch("tier-name");
        let e = crate::Runtime::open(crate::RuntimeConfig {
            root: t.join("runtime"),
            cgroup_root: "/sys/fs/cgroup/melt".into(),
        })
        .map(|rt| rt.tier())
        .expect_err("the removed tier name must be refused")
        .to_string();
        assert!(
            e.contains("rootless tier was removed") && e.contains("unprivileged"),
            "{e}"
        );
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn the_tier_names_are_stable() {
        assert_eq!(Tier::Root.as_str(), "root");
        assert_eq!(Tier::Unprivileged.to_string(), "unprivileged");
        assert!(Tier::Root.warning().is_none());
        let w = Tier::Unprivileged.warning().unwrap();
        assert!(w.contains("isolation is weak") && w.contains("not a security boundary"));
    }

    fn spec() -> ServiceSpec {
        let d = Digest::parse(&format!("sha256:{}", "a".repeat(64))).unwrap();
        ServiceSpec::new("svc", d, HealthCheck::http(8080, "/healthz"))
    }

    /// `own_account` (separate accounts): the unprivileged tier runs the service as its numeric user only when the
    /// invoking account may, and refuses by name every other case. The one-UID CI host checks the rules; a hand run
    /// on a host with separate accounts checks the kernel (`melt-cli/tests/separate_accounts_deploy_hand_run.rs`).
    #[test]
    fn an_own_account_service_runs_as_its_numeric_user_only_with_the_four_capabilities() {
        let all = (1 << CAP_SETUID) | (1 << CAP_SETGID) | (1 << CAP_CHOWN) | (1 << CAP_KILL);
        let mut s = spec();
        s.user = Some("5003:5004".into());
        // Without the flag nothing switches, as before: the invoking user runs it, whatever it names.
        assert_eq!(account_for(&s, 1000, 0), Ok(None));
        s.own_account = true;
        assert_eq!(account_for(&s, 1000, all), Ok(Some((5003, 5004))));
        s.user = Some("5003".into());
        assert_eq!(account_for(&s, 1000, all), Ok(Some((5003, 5003))));
        let refused = |user: Option<&str>, euid: u32, caps: u32, want: &str| {
            let mut s = spec();
            s.own_account = true;
            s.user = user.map(Into::into);
            let e = account_for(&s, euid, caps).unwrap_err();
            assert!(e.contains(want), "{user:?}: {e}");
        };
        refused(None, 1000, all, "names no numeric user");
        refused(Some("app"), 1000, all, "names no numeric user");
        refused(Some("0"), 1000, all, "root");
        refused(Some("5003:0"), 1000, all, "root");
        refused(Some("1000"), 1000, all, "the invoking account");
        // Each of the four is named when it is missing, and only the missing ones are.
        for (cap, name) in OWN_ACCOUNT_CAPS {
            let mut s = spec();
            s.own_account = true;
            s.user = Some("5003".into());
            let e = account_for(&s, 1000, all & !(1 << cap)).unwrap_err();
            assert!(e.ends_with(&format!("does not hold {name}")), "{e}");
        }
        refused(
            Some("5003"),
            1000,
            0,
            "does not hold CAP_SETUID, CAP_SETGID, CAP_CHOWN, CAP_KILL",
        );
    }

    /// This process's own check: a CI process holds none of the four, so an own-account service is refused before
    /// anything is made, naming them.
    #[test]
    fn this_process_without_the_capabilities_is_refused_before_any_launch() {
        // SAFETY: capget writes only its two structs.
        let held = unsafe { capget() }.unwrap()[0].effective;
        let mut s = spec();
        s.own_account = true;
        s.user = Some("54321".into());
        let r = own_account(&s);
        if OWN_ACCOUNT_CAPS.iter().all(|(c, _)| held & (1 << c) != 0) {
            assert_eq!(r, Ok(Some((54321, 54321))));
        } else {
            assert!(r.unwrap_err().contains("does not hold"));
        }
    }

    /// The removal of a container directory that only the invoking account owns is the plain removal.
    #[test]
    fn a_container_directory_of_the_invoking_account_is_removed_whole() {
        let dir = std::env::temp_dir().join(format!("melt-unpriv-rm-{}", std::process::id()));
        fs::create_dir_all(dir.join("data/sub")).unwrap();
        fs::create_dir_all(dir.join("tmp")).unwrap();
        fs::write(dir.join("data/sub/f"), b"x").unwrap();
        remove_container_dir(&dir).unwrap();
        assert!(!dir.exists());
        // A directory that is already gone is not an error.
        remove_container_dir(&dir).unwrap();
    }

    fn layout() -> Layout {
        Layout {
            root: "/c/root".into(),
            data: "/c/data".into(),
            tmp: "/c/tmp".into(),
            volumes: vec!["/c/root/var/lib/app".into()],
        }
    }

    #[test]
    fn the_merged_root_is_read_only_and_only_the_services_own_directories_are_writable() {
        let mut s = spec();
        s.mounts.push(Mount {
            source: "/host/vol".into(),
            target: "/vol".into(),
            read_only: false,
        });
        s.mounts.push(Mount {
            source: "/host/secrets".into(),
            target: "/run/secrets".into(),
            read_only: true,
        });
        let p = policy_for(&s, &layout());
        let write = landlock::FS_WRITE_FILE
            | landlock::FS_TRUNCATE
            | (1 << 4)  // remove dir
            | (1 << 5)  // remove file
            | (1 << 8)  // make regular file
            | (1 << 12) // make symlink
            | (1 << 13); // refer (hard link or rename in)
        for f in ["/c/root/etc/passwd", "/c/root/bin/hello", "/c/root"] {
            let r = p.rights_at(Path::new(f));
            assert_eq!(r & write, 0, "{f} must not be writable: {r:b}");
            assert_ne!(r & landlock::FS_READ_FILE, 0, "{f} must be readable");
        }
        for f in [
            "/c/data/x",
            "/c/tmp/x",
            "/c/root/var/lib/app/db",
            "/host/vol/f",
        ] {
            let r = p.rights_at(Path::new(f));
            assert_eq!(r & write, write, "{f} must be writable: {r:b}");
        }
        assert_eq!(p.rights_at(Path::new("/host/secrets/k")) & write, 0);
        assert_eq!(p.rights_at(Path::new("/home/user/.ssh/id")), 0);
        assert_eq!(p.rights_at(Path::new("/etc/passwd")), 0);
    }

    #[test]
    fn ports_come_from_the_probe_and_the_spec() {
        let mut s = spec();
        s.tcp_ports = vec![5555, 8080, 0];
        let p = policy_for(&s, &layout());
        assert_eq!(p.tcp_bind, vec![0, 5555, 8080]);
        assert_eq!(p.tcp_connect, p.tcp_bind);
        let p = policy_for(&spec(), &layout());
        assert_eq!(p.tcp_bind, vec![8080], "no other port is declared");
    }

    #[test]
    fn what_the_tier_cannot_give_is_refused_by_name_unless_accepted() {
        let s = spec();
        let r = refusals(&s);
        assert_eq!(r.len(), 1);
        assert!(r[0].contains("private network"));
        // A user is never refused: the service runs as the invoking user, and a non-root user is the normal case.
        let mut s = spec();
        s.network = Network::Host;
        s.user = Some("postgres".into());
        assert!(refusals(&s).is_empty(), "{:?}", refusals(&s));
        s.network = Network::Private;
        s.weak_isolation_ok = true;
        assert!(refusals(&s).is_empty());
        s.read_only_root = false;
        assert!(
            refusals(&s)[0].contains("writable root"),
            "refused even when weak isolation is accepted"
        );
    }

    #[test]
    fn mount_variables() {
        assert_eq!(mount_var("/run/secrets"), "MELT_MOUNT_RUN_SECRETS");
        assert_eq!(mount_var("/var/lib/pg-data"), "MELT_MOUNT_VAR_LIB_PG_DATA");
    }

    fn scratch(tag: &str) -> PathBuf {
        let home = std::env::var_os("HOME").expect("HOME");
        let d = PathBuf::from(home)
            .join("tmp")
            .join(format!("unpriv-unit-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn merge_applies_whiteouts_and_opaque_markers_and_links_files() {
        let t = scratch("merge");
        let (a, b, out) = (t.join("a"), t.join("b"), t.join("out"));
        for d in [&a, &b] {
            fs::create_dir_all(d.join("etc")).unwrap();
            fs::create_dir_all(d.join("data")).unwrap();
        }
        fs::write(a.join("etc/kept"), b"kept").unwrap();
        fs::write(a.join("etc/gone"), b"gone").unwrap();
        fs::write(a.join("data/old"), b"old").unwrap();
        fs::write(a.join("var-file"), b"v").unwrap();
        fs::create_dir_all(a.join("vol")).unwrap();
        fs::write(a.join("vol/f"), b"vol").unwrap();
        std::os::unix::fs::symlink("etc/kept", a.join("link")).unwrap();
        fs::write(b.join("etc/.wh.gone"), b"").unwrap();
        fs::write(b.join("data/.wh..wh..opq"), b"").unwrap();
        fs::write(b.join("data/new"), b"new").unwrap();
        merge(&[a.clone(), b.clone()], &out, &["vol".to_string()]).unwrap();
        assert_eq!(fs::read(out.join("etc/kept")).unwrap(), b"kept");
        assert!(!out.join("etc/gone").exists(), "whiteout");
        assert!(!out.join("data/old").exists(), "opaque");
        assert!(out.join("data/new").exists());
        assert_eq!(
            fs::read_link(out.join("link")).unwrap(),
            Path::new("etc/kept")
        );
        // Linked, so the cache and the tree share an inode.
        let (m1, m2) = (
            fs::metadata(a.join("etc/kept")).unwrap(),
            fs::metadata(out.join("etc/kept")).unwrap(),
        );
        assert_eq!(m1.ino(), m2.ino());
        assert!(m1.nlink() >= 2);
        // A file the service may write is copied, never linked.
        let (v1, v2) = (
            fs::metadata(a.join("vol/f")).unwrap(),
            fs::metadata(out.join("vol/f")).unwrap(),
        );
        assert_ne!(
            v1.ino(),
            v2.ino(),
            "a writable file must not share an inode with the cache"
        );
        let _ = fs::remove_dir_all(&t);
    }
}
