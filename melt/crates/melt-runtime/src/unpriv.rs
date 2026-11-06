//! The launcher tiers, and the unprivileged tier: a service as a plain process of the invoking user, with no root,
//! no namespaces, and no admin setup. Design: `docs/design/runtime-unprivileged.md`.
//!
//! `Runtime::open` calls [`choose`] and uses the first tier that works: root, then rootless (only if the host already
//! allows it), then unprivileged. It never requires the first two.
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
    /// Namespaces inside a user namespace. Used only when the host already allows them.
    Rootless,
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
            Tier::Rootless => "rootless",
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

/// The environment variable that caps the tier: `root`, `rootless`, or `unprivileged`. It only lowers the choice.
/// A test uses it to run the unprivileged tier as root, and an operator uses it to force the weakest tier.
pub const TIER_CAP: &str = "MELT_RUNTIME_TIER";

/// Read [`TIER_CAP`].
pub(crate) fn cap_from_env() -> std::result::Result<Option<Tier>, String> {
    match std::env::var(TIER_CAP) {
        Err(_) => Ok(None),
        Ok(v) => match v.as_str() {
            "" => Ok(None),
            "root" => Ok(Some(Tier::Root)),
            "rootless" => Ok(Some(Tier::Rootless)),
            "unprivileged" => Ok(Some(Tier::Unprivileged)),
            other => Err(format!(
                "{TIER_CAP} must be root, rootless, or unprivileged, not {other:?}"
            )),
        },
    }
}

/// Pick the first tier that works: root when the process is root, then rootless, then unprivileged. The probes of
/// the lower tiers run only when the tier above did not work. `cap` skips the tiers above it. Fails only when no
/// tier works, naming each reason.
pub(crate) fn choose(
    euid: u32,
    cap: Option<Tier>,
    rootless: impl FnOnce() -> std::result::Result<(), String>,
    unprivileged: impl FnOnce() -> std::result::Result<(), String>,
) -> std::result::Result<Chosen, String> {
    let rank = |t: Tier| match t {
        Tier::Root => 0,
        Tier::Rootless => 1,
        Tier::Unprivileged => 2,
    };
    let allowed = |t: Tier| cap.is_none_or(|c| rank(t) >= rank(c));
    let mut skipped = Vec::new();
    if allowed(Tier::Root) {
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
    if allowed(Tier::Rootless) {
        match rootless() {
            Ok(()) => {
                return Ok(Chosen {
                    tier: Tier::Rootless,
                    skipped,
                })
            }
            Err(why) => skipped.push(format!("rootless tier: {why}")),
        }
    } else {
        skipped.push(format!("rootless tier: capped by {TIER_CAP}"));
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

/// The rootless tier's message when a prerequisite is missing: every missing one, by name.
pub(crate) fn rootless_problems(facts: &crate::rootless::HostFacts) -> String {
    let problems = facts.problems();
    format!(
        "{} rootless prerequisite(s) missing: {}",
        problems.len().max(1),
        problems.join("; ")
    )
}

/// Whether the host can run the rootless tier: `newuidmap` and `newgidmap`, a subordinate id range, a user
/// namespace the process may use, overlayfs inside one, and a delegated cgroup subtree. Each missing one is named.
pub(crate) fn probe_rootless() -> std::result::Result<(), String> {
    let facts = crate::rootless::HostFacts::probe();
    if facts.problems().is_empty() && facts.id_map().is_some() && facts.cgroup.is_ok() {
        Ok(())
    } else {
        Err(rootless_problems(&facts))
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
    let outcome = start(&l, &layout, &dir, &layer_dirs, &volumes);
    if outcome.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    outcome
}

fn start(
    l: &Launch<'_>,
    layout: &Layout,
    dir: &Path,
    layer_dirs: &[PathBuf],
    volumes: &[String],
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
    if let Some(id) = image
        .service_identity(&layout.data)
        .map_err(Error::Invalid)?
    {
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
    cmd.current_dir(workdir);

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
            // After the cgroup write, and before the supervisor forks, so it holds none either.
            drop_capabilities()?;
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
        let c = choose(
            0,
            None,
            || panic!("rootless probed"),
            || panic!("unprivileged probed"),
        )
        .unwrap();
        assert_eq!(c.tier, Tier::Root);
        assert!(c.skipped.is_empty());
    }

    #[test]
    fn rootless_is_used_only_when_the_host_allows_it() {
        let c = choose(1003, None, ok, || panic!("unprivileged probed")).unwrap();
        assert_eq!(c.tier, Tier::Rootless);
        assert_eq!(c.skipped, vec!["root tier: this process is not root"]);
    }

    #[test]
    fn a_stock_host_falls_back_to_unprivileged() {
        let c = choose(1003, None, no("user namespaces are restricted"), ok).unwrap();
        assert_eq!(c.tier, Tier::Unprivileged);
        assert_eq!(c.skipped.len(), 2);
        assert!(c.skipped[1].contains("user namespaces are restricted"));
    }

    #[test]
    fn when_no_tier_works_every_reason_is_named() {
        let e = choose(
            1003,
            None,
            no("no newuidmap"),
            no("Landlock is not available"),
        )
        .unwrap_err();
        for needle in ["root tier", "no newuidmap", "unprivileged tier", "Landlock"] {
            assert!(e.contains(needle), "{needle} missing from {e}");
        }
    }

    #[test]
    fn a_cap_lowers_the_tier_and_never_raises_it() {
        // Root, but capped to the weakest tier: the better probes do not run.
        let c = choose(
            0,
            Some(Tier::Unprivileged),
            || panic!("rootless probed"),
            ok,
        )
        .unwrap();
        assert_eq!(c.tier, Tier::Unprivileged);
        assert!(c.skipped[0].contains("capped"));
        // A cap of root changes nothing for a user who is not root.
        let c = choose(1003, Some(Tier::Root), no("x"), ok).unwrap();
        assert_eq!(c.tier, Tier::Unprivileged);
        // A cap does not make a missing capability appear.
        assert!(choose(1003, Some(Tier::Unprivileged), ok, no("no landlock")).is_err());
    }

    #[test]
    fn the_tier_names_are_stable() {
        assert_eq!(Tier::Root.as_str(), "root");
        assert_eq!(Tier::Rootless.to_string(), "rootless");
        assert_eq!(Tier::Unprivileged.as_str(), "unprivileged");
        assert!(Tier::Root.warning().is_none());
        let w = Tier::Unprivileged.warning().unwrap();
        assert!(w.contains("isolation is weak") && w.contains("not a security boundary"));
    }

    fn spec() -> ServiceSpec {
        let d = Digest::parse(&format!("sha256:{}", "a".repeat(64))).unwrap();
        ServiceSpec::new("svc", d, HealthCheck::http(8080, "/healthz"))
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
