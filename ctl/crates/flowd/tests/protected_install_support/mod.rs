//! Support for `protected_install_container.rs` (`clean-vm-install-test`):
//! the throwaway protected install inside a root container with an inner
//! docker daemon. Everything here creates state only inside that container
//! — accounts, a scratch prefix, daemons — and tears it down again.
//!
//! The guard is mandatory: without `/.dockerenv`, root, docker and the
//! built `flowd-watchdog`, [`ContainerEnv::require`] prints why and the
//! caller returns, so `sudo cargo test` on a real host never creates a
//! system user or touches `/etc/flowd`.
//!
//! "Tears it down again" includes the `flowd` account itself
//! ([`ServiceIdentity`]). The container is not thrown away between test
//! binaries of one `cargo test --workspace`, so a left-behind service
//! account is the next binary's environment — which is how
//! `contextctl`'s end-to-end test, standing up the same deployment earlier
//! in the same container, turned four later flowd tests red.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// One test at a time: each starts daemons and creates accounts.
pub fn serial() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn repo_root() -> PathBuf {
    // ctl's own root. A crate under ctl/crates reaches it with `../..`. A test of the shared
    // `crates/contextctl` includes this file too (`contextctl-library-for-products`), and there
    // `../..` is the monorepo root, so ctl's root is `../../ctl`.
    let up = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let ctl = up.join("ctl");
    let root = if ctl.join("scripts/install-flowd.sh").exists() {
        ctl
    } else {
        up
    };
    root.canonicalize().unwrap()
}

/// The `flowd` binary `cargo test --workspace` built. Cargo exposes
/// `CARGO_BIN_EXE_flowd` only to flowd's own test targets, so a test target
/// in another crate (`contextctl/tests/continuation_e2e.rs`) falls back to
/// the directory its own executable sits beside — every workspace binary of
/// one `cargo test` lands in the same `target/<profile>` directory.
pub fn flowd_bin() -> PathBuf {
    match option_env!("CARGO_BIN_EXE_flowd") {
        Some(path) => PathBuf::from(path),
        None => target_bin_dir().join("flowd"),
    }
}

/// `target/<profile>`, from this test executable's own path
/// (`target/<profile>/deps/<name>-<hash>`).
fn target_bin_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("the test executable's own path");
    exe.parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `flowd-watchdog` is another crate's binary, so cargo exposes no
/// `CARGO_BIN_EXE_` for it; `cargo test --workspace` builds it beside flowd.
pub fn watchdog_bin() -> Option<PathBuf> {
    let candidate = flowd_bin().with_file_name("flowd-watchdog");
    candidate.is_file().then_some(candidate)
}

/// Why this process may not run the container scenario, or `Ok`.
pub fn guard() -> Result<(), String> {
    if !Path::new("/.dockerenv").exists() {
        return Err(
            "not inside a container (/.dockerenv is absent); this test creates system \
                    users and only ever does so in a throwaway container"
                .to_string(),
        );
    }
    // SAFETY: no arguments, cannot fail.
    let euid = unsafe { libc::geteuid() };
    if euid != 0 {
        return Err(format!(
            "not root (euid {euid}); the protected install needs useradd, chown and setpriv"
        ));
    }
    for tool in [
        "useradd", "groupadd", "setpriv", "openssl", "git", "docker", "python3",
    ] {
        if !program_exists(tool) {
            return Err(format!("{tool} is not on PATH in this container"));
        }
    }
    let info = Command::new("docker")
        .args(["info", "--format", "{{.Driver}}"])
        .output();
    match info {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            return Err(format!(
                "docker info failed (no inner dockerd?): {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ))
        }
        Err(e) => return Err(format!("docker could not run: {e}")),
    }
    if !flowd_bin().is_file() {
        return Err(format!(
            "flowd is not built at {} (cargo test --workspace builds it)",
            flowd_bin().display()
        ));
    }
    if watchdog_bin().is_none() {
        return Err(format!(
            "flowd-watchdog is not built beside {} (cargo build -p flowd-watchdog)",
            flowd_bin().display()
        ));
    }
    Ok(())
}

fn program_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// The step image every confined step in this scenario runs in.
pub const STEP_IMAGE: &str = "alpine:3";

/// The project's CI container preloads `libnss_wrapper` and points
/// `NSS_WRAPPER_PASSWD`/`NSS_WRAPPER_GROUP` at two one-line files, so an
/// account `useradd` just wrote to `/etc/passwd` is invisible to every name
/// lookup — `getent`, `chown flowd:`, `setpriv --init-groups`, flowd's own
/// `uid_of("flowd")`. After each account change, copy the real files'
/// entries into the wrapper's files (by name, never duplicating). A no-op
/// outside such a container.
pub fn sync_nss_wrapper() {
    for (var, real) in [
        ("NSS_WRAPPER_PASSWD", "/etc/passwd"),
        ("NSS_WRAPPER_GROUP", "/etc/group"),
    ] {
        let Ok(wrapper) = std::env::var(var) else {
            continue;
        };
        let wrapper = PathBuf::from(wrapper);
        let merged = merged_name_service(
            &std::fs::read_to_string(&wrapper).unwrap_or_default(),
            &std::fs::read_to_string(real).unwrap_or_default(),
        );
        std::fs::write(&wrapper, merged)
            .unwrap_or_else(|e| panic!("write {}: {e}", wrapper.display()));
        bump_mtime(&wrapper);
    }
}

/// What a wrapper file becomes when the real file is merged into it: the
/// real file wins for every name it has (membership lists change after
/// `useradd --groups`), and the wrapper's own names — the container
/// entrypoint's `root`/`forgectl-ci`, which no real file carries — are
/// kept.
///
/// So a name the real file never had survives here, and that is the point:
/// it is also why a name the real file *lost* has to be forgotten
/// explicitly rather than merged away (`forget_names_the_real_files_lost`).
fn merged_name_service(wrapper: &str, real: &str) -> String {
    let real_names: Vec<&str> = real.lines().filter_map(|l| l.split(':').next()).collect();
    let mut merged = String::new();
    for line in wrapper.lines() {
        let name = line.split(':').next().unwrap_or_default();
        if !real_names.contains(&name) {
            merged.push_str(line);
            merged.push('\n');
        }
    }
    for line in real.lines() {
        if !line.trim().is_empty() {
            merged.push_str(line);
            merged.push('\n');
        }
    }
    merged
}

/// `libnss_wrapper` re-reads a file only when its mtime changed, at one
/// second granularity; several account changes inside one second would
/// otherwise serve the first file. Push the mtime strictly forward each time.
fn bump_mtime(path: &Path) {
    static BUMPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let ahead = BUMPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let when = std::time::SystemTime::now() + Duration::from_secs(ahead);
        let _ = file.set_modified(when);
    }
}

/// Forget `name` in the wrapper's files once `userdel`/`groupdel` ran.
fn forget_nss_wrapper(name: &str) {
    for var in ["NSS_WRAPPER_PASSWD", "NSS_WRAPPER_GROUP"] {
        let Ok(wrapper) = std::env::var(var) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(&wrapper) else {
            continue;
        };
        let kept: String = text
            .lines()
            .filter(|l| l.split(':').next() != Some(name))
            .map(|l| format!("{l}\n"))
            .collect();
        let _ = std::fs::write(&wrapper, kept);
        bump_mtime(Path::new(&wrapper));
    }
}

/// The qualifying container, or a printed skip.
pub struct ContainerEnv {
    _private: (),
}

impl ContainerEnv {
    pub fn require(test: &str) -> Option<Self> {
        match guard() {
            Ok(()) => {}
            Err(reason) => {
                forge_test_skip::skipping!("{test}: {reason}");
                return None;
            }
        }
        static PULLED: OnceLock<Result<(), String>> = OnceLock::new();
        let pulled = PULLED.get_or_init(|| {
            let out = Command::new("docker").args(["pull", STEP_IMAGE]).output();
            match out {
                Ok(o) if o.status.success() => Ok(()),
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(e) => Err(e.to_string()),
            }
        });
        if let Err(why) = pulled {
            forge_test_skip::skipping!(
                "{test}: cannot pull {STEP_IMAGE} into the inner dockerd: {why}"
            );
            return None;
        }
        Some(ContainerEnv { _private: () })
    }
}

/// `docs/technical/daemon.md` §3, as the installer lays it out under a
/// prefix: (relative path, owner, group, mode). The one source both the
/// positive layout assertion and the custody probes read from.
pub const SECTION_3_TABLE: &[(&str, &str, &str, u32)] = &[
    ("usr/local/bin/flowd", "root", "root", 0o755),
    ("run/flowd", "flowd", "flowd-clients", 0o750),
    ("run/flowd/runs", "flowd", "flowd", 0o770),
    ("etc/flowd", "flowd", "flowd", 0o700),
    ("etc/flowd/config.yaml", "flowd", "flowd", 0o600),
    ("etc/flowd/policy.yaml", "flowd", "flowd", 0o600),
    ("etc/flowd/secrets", "flowd", "flowd", 0o700),
    ("etc/flowd/push-key", "flowd", "flowd", 0o600),
    ("var/lib/flowd/cache", "flowd", "flowd-clients", 0o2770),
    ("var/lib/flowd/repos", "flowd", "flowd", 0o700),
    ("var/lib/flowd/context", "flowd", "flowd", 0o700),
    ("var/lib/flowd/durable", "flowd", "flowd", 0o700),
    ("var/lib/flowd/watchdog", "flowd", "flowd", 0o700),
    ("var/log/flowd", "flowd", "flowd", 0o750),
    ("var/log/flowd/ci", "flowd", "flowd-clients", 0o750),
    ("var/log/flowd/gate-audit.jsonl", "flowd", "flowd", 0o600),
    ("var/log/flowd/runs.jsonl", "flowd", "flowd", 0o600),
    ("etc/systemd/system/flowd.service", "root", "root", 0o644),
    (
        "etc/systemd/system/flowd-watchdog.service",
        "root",
        "root",
        0o644,
    ),
    ("usr/local/bin/flowd-watchdog", "root", "root", 0o755),
];

/// `getpwnam`, exactly as `flowd`'s own self-check resolves an account, so
/// this module answers the same way the daemon does — through the CI
/// container's wrapped name service included ([`sync_nss_wrapper`]). Done
/// here rather than through `forge_flowd::selfcheck` so a test target in a
/// crate that must not depend on the daemon can include this module.
pub fn lookup_uid(name: &str) -> Option<u32> {
    let c_name = std::ffi::CString::new(name).ok()?;
    // SAFETY: `getpwnam` reads a NUL-terminated C string and returns either
    // null or a pointer into a buffer libc owns; only `pw_uid` is read.
    let entry = unsafe { libc::getpwnam(c_name.as_ptr()) };
    (!entry.is_null()).then(|| unsafe { (*entry).pw_uid })
}

pub fn lookup_gid(name: &str) -> Option<u32> {
    let c_name = std::ffi::CString::new(name).ok()?;
    // SAFETY: as above, for `getgrnam`'s `gr_gid`.
    let entry = unsafe { libc::getgrnam(c_name.as_ptr()) };
    (!entry.is_null()).then(|| unsafe { (*entry).gr_gid })
}

pub fn uid_of(name: &str) -> u32 {
    lookup_uid(name)
        .unwrap_or_else(|| panic!("no such user {name:?} — has scripts/install-flowd.sh run?"))
}

pub fn gid_of(name: &str) -> u32 {
    lookup_gid(name)
        .unwrap_or_else(|| panic!("no such group {name:?} — has scripts/install-flowd.sh run?"))
}

pub fn run(cmd: &mut Command) -> Output {
    cmd.stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("cannot run {cmd:?}: {e}"))
}

pub fn run_ok(cmd: &mut Command) -> String {
    let out = run(cmd);
    assert!(
        out.status.success(),
        "{cmd:?} failed ({:?})\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A command run as `user`, via `setpriv`, with `HOME` set. The primary
/// and supplementary groups are read straight from `/etc/passwd` and
/// `/etc/group` and passed numerically: the CI container's wrapped name
/// service cannot answer `initgroups`, so `--init-groups` would drop the
/// `docker` and `flowd-clients` memberships flowd depends on.
pub fn as_user(user: &str, home: &Path, program: &str) -> Command {
    let (uid, gid) = account_ids(user);
    let groups = supplementary_groups(user);
    let mut cmd = Command::new("setpriv");
    cmd.arg(format!("--reuid={uid}"))
        .arg(format!("--regid={gid}"));
    if groups.is_empty() {
        cmd.arg("--clear-groups");
    } else {
        cmd.arg(format!(
            "--groups={}",
            groups
                .iter()
                .map(|g| g.to_string())
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    cmd.arg("--").arg(program).env("HOME", home);
    cmd
}

/// `(uid, primary gid)` of `user` from `/etc/passwd`.
fn account_ids(user: &str) -> (u32, u32) {
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let line = passwd
        .lines()
        .find(|l| l.split(':').next() == Some(user))
        .unwrap_or_else(|| panic!("no /etc/passwd entry for {user}"));
    let mut fields = line.split(':');
    let uid = fields.nth(2).and_then(|f| f.parse().ok()).expect("uid");
    let gid = fields.next().and_then(|f| f.parse().ok()).expect("gid");
    (uid, gid)
}

/// Every group in `/etc/group` that lists `user` as a member.
fn supplementary_groups(user: &str) -> Vec<u32> {
    std::fs::read_to_string("/etc/group")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let fields: Vec<&str> = l.split(':').collect();
            let members = fields.get(3).copied().unwrap_or_default();
            if members.split(',').any(|m| m == user) {
                fields.get(2).and_then(|g| g.parse().ok())
            } else {
                None
            }
        })
        .collect()
}

/// [`as_user`] running `git` with the same ownership exception as [`git_cmd`].
pub fn as_user_git(user: &str, home: &Path) -> Command {
    let mut cmd = as_user(user, home, "git");
    cmd.args(["-c", "safe.directory=*"]);
    cmd
}

/// `git` for the test's own plumbing, run as root over repositories owned by
/// `flowd` or the worker: git's ownership check is told so by name.
pub fn git_cmd() -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "safe.directory=*"]);
    cmd
}

/// `git fetch`/`clone` reach a repository owned by another account through
/// `git-upload-pack`, which git starts with its `-c` configuration unset;
/// the exception has to travel inside the upload-pack command itself.
pub const UPLOAD_PACK_ANY_OWNER: &str = "git -c safe.directory=* upload-pack";

pub fn git(dir: &Path, args: &[&str]) -> String {
    run_ok(
        git_cmd()
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "itest")
            .env("GIT_AUTHOR_EMAIL", "itest@flowd")
            .env("GIT_COMMITTER_NAME", "itest")
            .env("GIT_COMMITTER_EMAIL", "itest@flowd"),
    )
}

pub fn chown_recursive(path: &Path, uid: u32, gid: u32) {
    run_ok(
        Command::new("chown")
            .arg("-R")
            .arg(format!("{uid}:{gid}"))
            .arg(path),
    );
}

pub fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .unwrap_or_else(|e| panic!("chmod {} {mode:o}: {e}", path.display()));
}

/// A free loopback port, found at run time (no fixed ports).
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn fingerprint_via_openssl(cert: &Path) -> String {
    let out = run_ok(
        Command::new("openssl")
            .args(["x509", "-noout", "-fingerprint", "-sha256", "-in"])
            .arg(cert),
    );
    out.split('=')
        .nth(1)
        .expect("fingerprint")
        .replace(':', "")
        .to_lowercase()
}

/// A throwaway CA and a server certificate for `localhost`/`127.0.0.1`.
pub struct Pki {
    pub ca_cert: PathBuf,
    pub ca_key: PathBuf,
    pub server_cert: PathBuf,
    pub server_key: PathBuf,
}

impl Pki {
    pub fn generate(dir: &Path, ca_name: &str) -> Self {
        std::fs::create_dir_all(dir).unwrap();
        let ca_key = dir.join("ca.key");
        let ca_cert = dir.join("ca.crt");
        let server_key = dir.join("server.key");
        let server_csr = dir.join("server.csr");
        let server_cert = dir.join("server.crt");
        let ext = dir.join("server.ext");
        std::fs::write(
            &ext,
            "basicConstraints=CA:FALSE\nsubjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n",
        )
        .unwrap();
        run_ok(
            Command::new("openssl")
                .args([
                    "req",
                    "-x509",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:prime256v1",
                    "-nodes",
                    "-days",
                    "2",
                    "-subj",
                ])
                .arg(format!("/CN={ca_name}"))
                .arg("-keyout")
                .arg(&ca_key)
                .arg("-out")
                .arg(&ca_cert),
        );
        run_ok(
            Command::new("openssl")
                .args([
                    "req",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:prime256v1",
                    "-nodes",
                    "-subj",
                    "/CN=localhost",
                    "-keyout",
                ])
                .arg(&server_key)
                .arg("-out")
                .arg(&server_csr),
        );
        run_ok(
            Command::new("openssl")
                .args(["x509", "-req", "-days", "2", "-CAcreateserial", "-in"])
                .arg(&server_csr)
                .arg("-CA")
                .arg(&ca_cert)
                .arg("-CAkey")
                .arg(&ca_key)
                .arg("-extfile")
                .arg(&ext)
                .arg("-out")
                .arg(&server_cert),
        );
        Pki {
            ca_cert,
            ca_key,
            server_cert,
            server_key,
        }
    }
}

/// The service identity a protected install needs: the `flowd` system
/// account and the groups it belongs to. Created on the way in, removed
/// again on the way out.
///
/// The removal is not tidiness. One `cargo test --workspace` runs every
/// test binary in the same container, so an account left behind is not
/// thrown away with a container — it becomes the next test binary's
/// environment, and two things there read it: `flowd`'s dogfood self-check
/// tests require that no `flowd` account exists at all
/// (`selfcheck::dogfood_mode_end_to_end_pass`), and
/// `scripts/install-flowd.sh --profile developer` chowns to the `flowd`
/// group whenever it finds one, which turns a later install's paths into
/// `0:<flowd gid>` where its self-check expects `0:0`.
///
/// Only names this guard itself created are removed, so a host that really
/// has a `flowd` account — a protected node — keeps it. The existence test
/// reads `/etc/passwd` and `/etc/group` directly rather than through
/// [`lookup_uid`]: in the CI container the wrapped name service can hide an
/// entry the real file already has, and what decides whether this process
/// created an account is the real file `useradd` writes.
pub struct ServiceIdentity {
    created_user: Option<String>,
    created_groups: Vec<String>,
    /// What `NSS_WRAPPER_PASSWD`/`NSS_WRAPPER_GROUP` held before
    /// [`sync_nss_wrapper`] merged the real files into them, put back on
    /// drop: the wrapper files are the CI container's, shared by every test
    /// binary of one `cargo test --workspace`, not this install's.
    wrapper_before: Vec<(PathBuf, String)>,
    /// The inner docker socket's group and mode before
    /// [`open_docker_socket_to_group`] opened it to the `docker` group, put
    /// back on drop for the same reason — and because the group it was
    /// given is one of the groups removed above.
    socket_before: Option<(PathBuf, u32, u32)>,
}

/// (group, `--system`) in creation order: `flowd` last, so `useradd --gid
/// flowd` finds it.
const SERVICE_GROUPS: &[(&str, bool)] =
    &[("docker", false), ("flowd-clients", true), ("flowd", true)];

impl ServiceIdentity {
    fn create() -> ServiceIdentity {
        let wrapper_before = wrapper_files()
            .into_iter()
            .map(|path| {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                (path, text)
            })
            .collect();
        // Before anything asks the name service about a service name, it
        // must not answer for one the real files do not have.
        // `groupadd -f` and `useradd` check existence through `getgrnam`,
        // not through the file, so a stale wrapper entry makes `groupadd
        // -f flowd` exit 0 having created nothing — and then every id this
        // install resolves is the stale one, on paths whose real group is
        // something else.
        forget_names_the_real_files_lost();
        let mut created_groups = Vec::new();
        for (name, system) in SERVICE_GROUPS {
            let existed = named_in("/etc/group", name);
            let mut cmd = Command::new("groupadd");
            cmd.arg("-f");
            if *system {
                cmd.arg("--system");
            }
            let _ = run(cmd.arg(name));
            if !existed && named_in("/etc/group", name) {
                created_groups.push((*name).to_string());
            }
        }
        sync_nss_wrapper();
        let mut created_user = None;
        if !named_in("/etc/passwd", "flowd") {
            run_ok(Command::new("useradd").args([
                "--system",
                "--gid",
                "flowd",
                "--groups",
                "docker,flowd-clients",
                "--home-dir",
                "/nonexistent",
                "--no-create-home",
                "--shell",
                "/usr/sbin/nologin",
                "flowd",
            ]));
            created_user = Some("flowd".to_string());
            sync_nss_wrapper();
        }
        require_consistent_identity();
        ServiceIdentity {
            created_user,
            created_groups,
            wrapper_before,
            socket_before: docker_socket().and_then(|path| {
                std::fs::metadata(&path)
                    .ok()
                    .map(|m| (path, m.gid(), m.mode() & 0o7777))
            }),
        }
    }
}

impl Drop for ServiceIdentity {
    fn drop(&mut self) {
        // The user first: `groupdel flowd` refuses while it is some
        // account's primary group. `remove_user` reaps the account's
        // processes before asking, because `userdel` refuses an account a
        // live process still belongs to — which is how this guard left a
        // `flowd` account in the shared container for the next test binary
        // to inherit, with no word said about it.
        if let Some(user) = self.created_user.take() {
            remove_user(&user);
        }
        for group in std::mem::take(&mut self.created_groups).iter().rev() {
            remove_group(group);
        }
        if let Some((path, gid, mode)) = self.socket_before.take() {
            let _ = std::os::unix::fs::chown(&path, None, Some(gid));
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
        }
        // The wrapper files as they were, and then the real files merged
        // back over them. Restoring the snapshot alone would hide a name
        // the real file still has, and the two disagreeing is worse than
        // either state: `scripts/install-flowd.sh` resolves ids through the
        // name service (`getent group flowd`) and chowns to them, so a
        // hidden group becomes an empty `chown 999:` that silently falls
        // back to the stale passwd entry's login group, while every
        // assertion reads the fresh one.
        for (path, text) in std::mem::take(&mut self.wrapper_before) {
            let _ = std::fs::write(&path, text);
            bump_mtime(&path);
        }
        sync_nss_wrapper();
    }
}

/// Remove `user` and say so when it survives.
///
/// Three things in order, because each is a way the plain command fails:
/// every process of the account is reaped first (shadow's `userdel` exits 8
/// — "user X is currently used by process N" — for an account with a live
/// process, and flowd's own children outlive the daemon this test
/// SIGKILLed); `--force` then asks again past that check, which also
/// answers a zombie the container's pid 1 never reaped; and the real
/// `/etc/passwd` is read back, because an exit status of 0 is not evidence
/// the name is gone.
fn remove_user(user: &str) {
    if !named_in("/etc/passwd", user) {
        return;
    }
    if let Some(uid) = uid_in_passwd(user) {
        let alive = reap_uid(uid);
        if !alive.is_empty() {
            teardown_failed(format!(
                "processes of {user} (uid {uid}) survived SIGKILL: {alive:?}"
            ));
        }
    }
    let mut refusals = Vec::new();
    for force in [false, true] {
        if !named_in("/etc/passwd", user) {
            break;
        }
        let mut cmd = Command::new("userdel");
        if force {
            cmd.arg("--force");
        }
        let out = run(cmd.arg(user));
        if !out.status.success() {
            refusals.push(format!(
                "`userdel{} {user}` exited {:?}: {}",
                if force { " --force" } else { "" },
                out.status.code(),
                text(&out).trim()
            ));
        }
    }
    if named_in("/etc/passwd", user) {
        teardown_failed(format!(
            "the {user} account is still in /etc/passwd; {}",
            if refusals.is_empty() {
                "no command refused".to_string()
            } else {
                refusals.join("; ")
            }
        ));
    } else {
        forget_nss_wrapper(user);
    }
}

/// Remove `group` and say so when it survives. `userdel` may already have
/// taken the like-named primary group, so a refusal is only a failure when
/// the name is still in the real `/etc/group`.
fn remove_group(group: &str) {
    if !named_in("/etc/group", group) {
        forget_nss_wrapper(group);
        return;
    }
    let out = run(Command::new("groupdel").arg(group));
    if named_in("/etc/group", group) {
        teardown_failed(format!(
            "the {group} group is still in /etc/group; `groupdel {group}` exited {:?}: {}",
            out.status.code(),
            text(&out).trim()
        ));
    } else {
        forget_nss_wrapper(group);
    }
}

/// `(real uid, state)` of `pid` from `/proc/<pid>/status`, which is where
/// `userdel`'s own busy check looks.
fn proc_uid_state(pid: i32) -> Option<(u32, char)> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let uid = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|l| l.split_whitespace().next())
        .and_then(|f| f.parse::<u32>().ok())?;
    let state = status
        .lines()
        .find_map(|l| l.strip_prefix("State:"))
        .and_then(|l| l.trim().chars().next())
        .unwrap_or('?');
    Some((uid, state))
}

/// Every process whose real uid is `uid`, from `/proc`, zombies included.
fn pids_of_uid(uid: u32) -> Vec<i32> {
    pids_of_uid_where(uid, |_| true)
}

/// The ones that can still run: a zombie has already died and holds
/// nothing but a slot in its parent's table, and `userdel --force` does not
/// stop for one.
fn live_pids_of_uid(uid: u32) -> Vec<i32> {
    pids_of_uid_where(uid, |state| state != 'Z')
}

fn pids_of_uid_where(uid: u32, keep: impl Fn(char) -> bool) -> Vec<i32> {
    // SAFETY: reading this process's own pid.
    let own = unsafe { libc::getpid() };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == own || pid == 1 {
            continue;
        }
        if let Some((real_uid, state)) = proc_uid_state(pid) {
            if real_uid == uid && keep(state) {
                pids.push(pid);
            }
        }
    }
    pids
}

/// SIGTERM, then SIGKILL, every process of `uid`; returns the ones still
/// running afterwards. Never signals this process or pid 1.
///
/// The flowd account's processes outlive the daemon this scenario kills —
/// an orphaned `docker` client waiting on a container that was removed
/// under it, a `git` child of a SIGKILLed parent — and each of them makes
/// `userdel` refuse the account.
fn reap_uid(uid: u32) -> Vec<i32> {
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let pids = live_pids_of_uid(uid);
        if pids.is_empty() {
            return Vec::new();
        }
        signal_pids(&pids, signal);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !live_pids_of_uid(uid).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    live_pids_of_uid(uid)
}

fn signal_pids(pids: &[i32], signal: i32) {
    for pid in pids {
        // SAFETY: signalling a pid read from `/proc` by number; an exited
        // pid answers ESRCH, which is ignored.
        unsafe {
            libc::kill(*pid, signal);
        }
    }
}

/// What a teardown could not undo, in the order it happened. A guard runs
/// in `Drop`, where a panic during an unwind would abort the process and
/// take the case report with it, so a failed removal is printed and
/// recorded here instead — and
/// `continuation_e2e`'s `service-identity-removed-on-teardown` case reads
/// it back, so the run names the command that refused rather than only the
/// account that was left behind.
static TEARDOWN_FAILURES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn teardown_failed(why: String) {
    eprintln!("teardown: {why}");
    if let Ok(mut failures) = TEARDOWN_FAILURES.lock() {
        failures.push(why);
    }
}

pub fn teardown_failures() -> Vec<String> {
    TEARDOWN_FAILURES
        .lock()
        .map(|f| f.clone())
        .unwrap_or_default()
}

/// Drop every service name the wrapped name service still answers for and
/// the real `/etc/passwd`/`/etc/group` no longer carry, then merge the real
/// files back in. A no-op outside such a container, and a no-op whenever
/// the two already agree — which is every run that tore its last install
/// down cleanly.
fn forget_names_the_real_files_lost() {
    if wrapper_files().is_empty() {
        return;
    }
    for (name, _) in SERVICE_GROUPS {
        if !named_in("/etc/group", name) {
            forget_nss_wrapper(name);
        }
    }
    if !named_in("/etc/passwd", "flowd") {
        forget_nss_wrapper("flowd");
    }
    sync_nss_wrapper();
}

/// The real files and the name service must say the same thing before an
/// install resolves ids through either, because the two of them resolve
/// through different ones: `useradd`/`groupadd` write `/etc/passwd` and
/// `/etc/group`, while `scripts/install-flowd.sh` asks `getent` and this
/// module's assertions ask `getpwnam`. A divergence is not a flaky test —
/// it is an account some earlier test binary in this container left half
/// removed, and it fails as the wrong group on a path a hundred lines
/// later, so it is named here instead.
fn require_consistent_identity() {
    for (name, _) in SERVICE_GROUPS {
        if let Some(real) = gid_in_group(name) {
            assert_eq!(
                lookup_gid(name),
                Some(real),
                "the {name} group is {real} in /etc/group and {:?} to the name service; \
                 an earlier test binary left this container's accounts half removed",
                lookup_gid(name)
            );
        }
    }
    if let Some(uid) = uid_in_passwd("flowd") {
        assert_eq!(
            lookup_uid("flowd"),
            Some(uid),
            "the flowd user is {uid} in /etc/passwd and {:?} to the name service",
            lookup_uid("flowd")
        );
        assert_eq!(
            primary_gid_in_passwd("flowd"),
            gid_in_group("flowd"),
            "the flowd user's primary group is {:?} while the flowd group is {:?}; \
             a leftover account with a dangling group is what makes \
             `chown flowd:` and `gid_of(\"flowd\")` disagree",
            primary_gid_in_passwd("flowd"),
            gid_in_group("flowd")
        );
    }
}

/// `gid` of `group` in the real `/etc/group`.
fn gid_in_group(group: &str) -> Option<u32> {
    field_in("/etc/group", group, 2)
}

/// `uid` of `user` in the real `/etc/passwd`, which is the file
/// `useradd`/`userdel` write and the wrapped name service can hide.
fn uid_in_passwd(user: &str) -> Option<u32> {
    field_in("/etc/passwd", user, 2)
}

/// The primary `gid` of `user` in the real `/etc/passwd`. `chown <uid>:`
/// with no group falls back to exactly this.
fn primary_gid_in_passwd(user: &str) -> Option<u32> {
    field_in("/etc/passwd", user, 3)
}

/// Field `index` of the line `path` names `name`, parsed as a number.
fn field_in(path: &str, name: &str, index: usize) -> Option<u32> {
    std::fs::read_to_string(path)
        .ok()?
        .lines()
        .find(|l| l.split(':').next() == Some(name))
        .and_then(|l| l.split(':').nth(index)?.parse().ok())
}

/// The wrapped name service's two files, when this process runs under one.
fn wrapper_files() -> Vec<PathBuf> {
    ["NSS_WRAPPER_PASSWD", "NSS_WRAPPER_GROUP"]
        .into_iter()
        .filter_map(|var| std::env::var_os(var).map(PathBuf::from))
        .collect()
}

/// Which of the protected deployment's service names exist on this host
/// right now, by the real files `useradd`/`groupadd` write. A caller reads
/// it before standing a deployment up and again after dropping it: the
/// container is shared by every later test binary of one
/// `cargo test --workspace`, and a left-behind `flowd` account is that
/// binary's environment, not this one's leftovers.
pub fn service_names_present() -> Vec<String> {
    let mut present = Vec::new();
    if named_in("/etc/passwd", "flowd") {
        present.push("user flowd".to_string());
    }
    for (name, _) in SERVICE_GROUPS {
        if named_in("/etc/group", name) {
            present.push(format!("group {name}"));
        }
    }
    present
}

/// Whether `name` has a line in `path` (`/etc/passwd`, `/etc/group`).
fn named_in(path: &str, name: &str) -> bool {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .any(|line| line.split(':').next() == Some(name))
}

/// Throwaway accounts beside `flowd`: a worker in `flowd-clients` and an
/// intruder in no flowd group. Unique per install so a failed run leaves
/// nothing another run collides with; removed on drop.
pub struct Accounts {
    pub worker: String,
    pub intruder: String,
}

impl Accounts {
    fn create(tag: &str) -> Self {
        let worker = format!("wk{tag}");
        let intruder = format!("in{tag}");
        run_ok(Command::new("useradd").args([
            "--system",
            "--no-create-home",
            "--shell",
            "/usr/sbin/nologin",
            "--groups",
            "flowd-clients",
            &worker,
        ]));
        run_ok(Command::new("useradd").args([
            "--system",
            "--no-create-home",
            "--shell",
            "/usr/sbin/nologin",
            &intruder,
        ]));
        sync_nss_wrapper();
        Accounts { worker, intruder }
    }
}

impl Drop for Accounts {
    fn drop(&mut self) {
        // Through the same guard as the service account: these two also
        // outlive one test binary when a `userdel` refuses, and each one
        // left behind holds a system gid the next install's `groupadd
        // --system` then has to pick around.
        remove_user(&self.worker);
        remove_user(&self.intruder);
        // `useradd --system <name>` with no `--gid` makes a like-named
        // group; `userdel` takes it with the user, and this says so when it
        // did not.
        remove_group(&self.worker);
        remove_group(&self.intruder);
    }
}

/// How a daemon's stderr is watched while it runs.
pub struct Daemon {
    pub name: String,
    child: Child,
    pub stderr: Arc<Mutex<String>>,
}

impl Daemon {
    fn spawn(name: &str, mut cmd: Command) -> Self {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("cannot spawn {name}: {e}"));
        let stderr = Arc::new(Mutex::new(String::new()));
        for stream in [
            child
                .stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            child
                .stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let sink = Arc::clone(&stderr);
            let mut stream = stream;
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => sink
                            .lock()
                            .unwrap()
                            .push_str(&String::from_utf8_lossy(&buf[..n])),
                    }
                }
            });
        }
        Daemon {
            name: name.to_string(),
            child,
            stderr,
        }
    }

    pub fn output(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Wait until `predicate` holds over the captured output, or panic
    /// with everything the daemon said.
    pub fn wait_for(&mut self, what: &str, timeout: Duration, predicate: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate(&self.output()) {
                return;
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "{} exited ({status}) before {what}; output:\n{}",
                    self.name,
                    self.output()
                );
            }
            assert!(
                Instant::now() < deadline,
                "{} did not reach {what} within {timeout:?}; output:\n{}",
                self.name,
                self.output()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait for the process to exit on its own.
    pub fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "{} still running after {timeout:?}; output:\n{}",
                self.name,
                self.output()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// SIGKILL: the crash a restart must recover from.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// SIGTERM, then SIGKILL after a grace period.
    pub fn stop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        // SAFETY: signalling our own child by pid.
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.kill();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The protected install under a scratch prefix: every §3 path, the
/// throwaway PKI, the accounts, and the ports.
pub struct Install {
    pub prefix: PathBuf,
    pub tag: String,
    pub installation: String,
    pub port: u16,
    pub pki: Pki,
    pub accounts: Accounts,
    /// Where the worker's files live (0755, readable by flowd).
    pub worker_home: PathBuf,
    pub intruder_home: PathBuf,
    daemons: Vec<Daemon>,
    /// Last field on purpose: fields drop in declaration order, so the
    /// `flowd` account outlives the daemons, the prefix and the client
    /// accounts that belong to its groups.
    _identity: ServiceIdentity,
}

/// A registered project as the policy file needs it.
pub struct ProjectSpec {
    pub project_id: String,
    pub repository: PathBuf,
    /// The gate flow file the project pins, by path and digest. The file
    /// itself is committed to the repository's trunk by the scenario.
    pub gate_flow: forge_flowd_protocol::GateFlowPin,
    pub trusted_executor: Option<(String, String)>,
}

impl Install {
    pub fn config_path(&self) -> PathBuf {
        self.prefix.join("etc/flowd/config.yaml")
    }
    pub fn policy_path(&self) -> PathBuf {
        self.prefix.join("etc/flowd/policy.yaml")
    }
    pub fn socket(&self) -> PathBuf {
        self.prefix.join("run/flowd/flowd.sock")
    }
    pub fn durable_root(&self) -> PathBuf {
        self.prefix.join("var/lib/flowd/durable")
    }
    pub fn log_root(&self) -> PathBuf {
        self.prefix.join("var/log/flowd")
    }
    pub fn installed_flowd(&self) -> PathBuf {
        self.prefix.join("usr/local/bin/flowd")
    }
    pub fn flowd_home(&self) -> PathBuf {
        self.prefix.join("var/lib/flowd")
    }
    pub fn endpoint(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }

    /// Run `scripts/install-flowd.sh --profile protected --prefix <scratch>`
    /// as root, then write the scenario's config. Creates the accounts.
    pub fn protected(name: &str) -> Self {
        let tag = format!(
            "{}{}",
            std::process::id() % 100_000,
            &name[..name.len().min(4)]
        );
        // Under the test home, never a fixed root path
        // (`ctl-unprivileged-by-default`); kept short for the socket paths.
        let prefix = forge_core::test_home::scratch_home().join(format!("fp-{tag}"));
        let _ = std::fs::remove_dir_all(&prefix);
        std::fs::create_dir_all(&prefix).unwrap();
        chmod(&prefix, 0o755);
        // `useradd flowd --groups docker` needs the docker group; the inner
        // dockerd's socket must be reachable by that group. The installer
        // creates these itself; creating them first, one visible step at a
        // time, is what the wrapped name service needs (`sync_nss_wrapper`).
        // The installer then finds them and only ensures membership. The
        // guard removes again exactly what it created, when this install
        // drops — see [`ServiceIdentity`].
        let identity = ServiceIdentity::create();
        open_docker_socket_to_group();
        let output = run(Command::new("bash")
            .arg(repo_root().join("scripts/install-flowd.sh"))
            .args(["--profile", "protected", "--reason", "itest", "--prefix"])
            .arg(&prefix)
            .arg("--binary")
            .arg(flowd_bin()));
        assert!(
            output.status.success(),
            "protected install failed:\n{}",
            text(&output)
        );
        // The installer creates an account itself when it finds none, and
        // knows nothing about the wrapped name service, so anything it
        // added is in the real file and invisible until this runs. Then the
        // two must still agree — see [`require_consistent_identity`].
        sync_nss_wrapper();
        require_consistent_identity();
        let accounts = Accounts::create(&tag);
        let worker_home = prefix.join("home").join(&accounts.worker);
        let intruder_home = prefix.join("home").join(&accounts.intruder);
        for (home, user) in [
            (&worker_home, &accounts.worker),
            (&intruder_home, &accounts.intruder),
        ] {
            std::fs::create_dir_all(home).unwrap();
            chmod(home, 0o755);
            chown_recursive(home, uid_of(user), gid_of(user));
        }
        chmod(&prefix.join("home"), 0o755);
        let pki = Pki::generate(&prefix.join("etc/flowd/tls"), &format!("itest-ca-{tag}"));
        let flowd_uid = uid_of("flowd");
        let flowd_gid = gid_of("flowd");
        chown_recursive(&prefix.join("etc/flowd/tls"), flowd_uid, flowd_gid);
        chmod(&prefix.join("etc/flowd/tls"), 0o700);
        for f in [&pki.server_key, &pki.server_cert, &pki.ca_key, &pki.ca_cert] {
            chmod(f, 0o600);
        }
        let port = free_port();
        let install = Install {
            prefix,
            tag: tag.clone(),
            installation: format!("ctl-protected-{tag}"),
            port,
            pki,
            accounts,
            worker_home,
            intruder_home,
            daemons: Vec::new(),
            _identity: identity,
        };
        install.write_config(&[]);
        install.write_policy(&[]);
        install
    }

    /// `control_plane.control_rpc_deadline_secs` for the scenario daemon and
    /// its clients alike. It bounds a wedged daemon, not a speed: on a loaded
    /// 16-cpu host (load 17-22) a child-session create overran the 5 s default
    /// (`flowd-cancel-rpc-times-out-under-load`), and nothing in the scenario
    /// asserts how fast a control call answers.
    pub const CONTROL_RPC_DEADLINE_SECS: u64 = 60;

    /// `config.yaml` for the scenario; rewritten whenever the profile list
    /// changes. Owned `flowd:flowd 0600` as §3 demands.
    pub fn write_config(&self, extra: &[&str]) {
        let p = &self.prefix;
        let mut text = format!(
            "profile: protected\nsocket: {s}\ncache_root: {p}/var/lib/flowd/cache\nrun_root: {p}/run/flowd/runs\nlog_root: {p}/var/log/flowd\nrepos_root: {p}/var/lib/flowd/repos\ncontext_root: {p}/var/lib/flowd/context\ndurable_root: {d}\nreceipt_key: {p}/etc/flowd/receipt.key\ninstallation: {inst}\nendpoint: {ep}\ntls_cert: {cert}\ntls_key: {key}\nuid_authority: retired\nidle_timeout_secs: 0\ncapability_grants: []\npush:\n  remote: origin\n  key: {p}/etc/flowd/push-key\n  git_identity: \"flowd <flowd@itest>\"\nexecution_profiles:\n  - name: ci-dev-noquota\n    cpu_cores: 1.0\n    memory_bytes: 536870912\n    pids_max: 256\n    workspace_bytes: 0\n    attempt_deadline: 1800\n    output_retained_bytes: 1048576\ncontrol_plane:\n  control_rpc_deadline_secs: {deadline}\n",
            s = self.socket().display(),
            p = p.display(),
            d = self.durable_root().display(),
            inst = self.installation,
            ep = self.endpoint(),
            cert = self.pki.server_cert.display(),
            key = self.pki.server_key.display(),
            deadline = Self::CONTROL_RPC_DEADLINE_SECS,
        );
        for line in extra {
            text.push_str(line);
            text.push('\n');
        }
        write_owned(
            &self.config_path(),
            &text,
            uid_of("flowd"),
            gid_of("flowd"),
            0o600,
        );
    }

    // SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) TEST: once the v2 gate uses the session's uid, the `- uid: 0` entry
    // below must name the operator session's uid (and the doc comment must stop saying uid 0), or the
    // op_client.perform_gate calls in protected_install_container.rs are refused.
    /// `policy.yaml`: root (uid 0, what the v2 gate resolves as) may run
    /// every gate command on every project, plus the registered projects.
    pub fn write_policy(&self, projects: &[ProjectSpec]) {
        let mut text = String::from(
            "gate:\n  - uid: 0\n    project: \"*\"\n    commands: [merge-feature, set-ci, set-default-branch, import]\n",
        );
        if projects.is_empty() {
            text.push_str("projects: []\n");
        } else {
            text.push_str("projects:\n");
            for project in projects {
                text.push_str(&format!(
                    "  - project_id: {id}\n    repository: {repo}\n    protected_destination: refs/heads/main\n    allowed_staging_refs: [\"refs/heads/staging/*\"]\n    gate_flow:\n      name: {name}\n      path: {path}\n      digest: \"{digest}\"\n",
                    id = project.project_id,
                    repo = project.repository.display(),
                    name = project.gate_flow.name,
                    path = project.gate_flow.path,
                    digest = project.gate_flow.digest,
                ));
                text.push_str(&format!(
                    "    execution_profile: ci-dev-noquota\n    image: {STEP_IMAGE}\n    builder_image: {STEP_IMAGE}\n    policy_version: \"1\"\n"
                ));
                if let Some((key_id, public_key)) = &project.trusted_executor {
                    text.push_str(&format!(
                        "    trusted_executors:\n      - key_id: {key_id}\n        public_key: {public_key}\n"
                    ));
                }
            }
        }
        write_owned(
            &self.policy_path(),
            &text,
            uid_of("flowd"),
            gid_of("flowd"),
            0o600,
        );
    }

    /// The real `flowd bootstrap operator`, as root.
    pub fn bootstrap(&self, out: Option<&Path>, recover: bool) -> Output {
        let mut cmd = Command::new(self.installed_flowd());
        cmd.args(["bootstrap", "operator", "--config"])
            .arg(self.config_path())
            .arg("--privileged");
        if let Some(out) = out {
            cmd.arg("--out").arg(out);
        }
        if recover {
            cmd.arg("--recover");
        }
        run(&mut cmd)
    }

    /// Bootstrap into a file and return the credential.
    pub fn bootstrap_token(&self) -> String {
        let out = self.prefix.join(format!("operator-{}.token", unix_nanos()));
        let output = self.bootstrap(Some(&out), false);
        assert!(
            output.status.success(),
            "bootstrap failed:\n{}",
            text(&output)
        );
        let token = std::fs::read_to_string(&out).unwrap().trim().to_string();
        let _ = std::fs::remove_file(&out);
        token
    }

    /// Start `flowd-watchdog` as the flowd account, beside the socket.
    pub fn start_watchdog(&mut self) {
        let run_dir = self.prefix.join("run/flowd");
        let mut cmd = as_user(
            "flowd",
            &self.flowd_home(),
            self.prefix
                .join("usr/local/bin/flowd-watchdog")
                .to_str()
                .unwrap(),
        );
        cmd.arg("--socket")
            .arg(run_dir.join("flowd-watchdog.sock"))
            .arg("--token")
            .arg(run_dir.join("flowd-watchdog.token"))
            .arg("--registry")
            .arg(self.prefix.join("var/lib/flowd/watchdog/registry.json"));
        let mut daemon = Daemon::spawn("flowd-watchdog", cmd);
        daemon.wait_for("listening", Duration::from_secs(20), |out| {
            out.contains("listening on")
        });
        self.daemons.push(daemon);
    }

    /// Start the installed `flowd` as the flowd account (no systemd) and
    /// wait until it serves, or return the exited daemon for a refusal.
    pub fn start_flowd(&mut self) -> Daemon {
        let mut cmd = as_user(
            "flowd",
            &self.flowd_home(),
            self.installed_flowd().to_str().unwrap(),
        );
        cmd.arg("--config").arg(self.config_path());
        Daemon::spawn("flowd", cmd)
    }

    pub fn start_flowd_ready(&mut self) -> Daemon {
        let mut daemon = self.start_flowd();
        daemon.wait_for("the TLS endpoint", Duration::from_secs(60), |out| {
            out.contains("v2 authority listening on")
        });
        let socket = self.socket();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            socket.exists(),
            "socket never appeared; output:\n{}",
            daemon.output()
        );
        // The TLS listener binds inside its own runtime after the banner;
        // wait for the port to accept rather than racing it.
        let addr = format!("127.0.0.1:{}", self.port);
        let deadline = Instant::now() + Duration::from_secs(30);
        while std::net::TcpStream::connect(&addr).is_err() {
            assert!(
                Instant::now() < deadline,
                "the TLS endpoint {addr} never accepted; output:\n{}",
                daemon.output()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon
    }

    pub fn ca_pem(&self) -> Vec<u8> {
        std::fs::read(&self.pki.ca_cert).unwrap()
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        for daemon in self.daemons.iter_mut() {
            daemon.stop();
        }
        let _ = run(Command::new("sh").arg("-c").arg(
            "docker ps -aq --filter label=flowd.execution | xargs -r docker rm -f; \
             docker ps -aq --filter label=flowd.run | xargs -r docker rm -f",
        ));
        let _ = std::fs::remove_dir_all(&self.prefix);
    }
}

fn unix_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

pub fn write_owned(path: &Path, content: &str, uid: u32, gid: u32, mode: u32) {
    std::fs::write(path, content).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    std::os::unix::fs::chown(path, Some(uid), Some(gid)).unwrap();
    chmod(path, mode);
}

/// The inner dockerd's socket must admit the `docker` group (flowd is a
/// member; the worker is not).
fn open_docker_socket_to_group() {
    if let Some(path) = docker_socket() {
        let _ = std::os::unix::fs::chown(&path, None, Some(gid_of("docker")));
        chmod(&path, 0o660);
    }
}

/// The inner dockerd's unix socket, when it has one that exists.
fn docker_socket() -> Option<PathBuf> {
    let host =
        std::env::var("DOCKER_HOST").unwrap_or_else(|_| "unix:///var/run/docker.sock".into());
    let path = PathBuf::from(host.strip_prefix("unix://")?);
    path.exists().then_some(path)
}

/// Owner, group and mode of `path` as (uid, gid, mode & 0o7777).
pub fn stat(path: &Path) -> (u32, u32, u32) {
    let m =
        std::fs::symlink_metadata(path).unwrap_or_else(|e| panic!("stat {}: {e}", path.display()));
    (m.uid(), m.gid(), m.mode() & 0o7777)
}

/// A unix-socket exchange in `docs/technical/daemon.md` §4 framing, run as
/// `user` through python3 so the peer credential flowd sees is that uid.
/// Returns the response frame, or the probe's failure text.
pub fn unix_request_as(
    user: &str,
    home: &Path,
    socket: &Path,
    request_json: &str,
) -> Result<String, String> {
    let probe = home.join(format!("probe-{}.py", unix_nanos()));
    let request = home.join(format!("request-{}.json", unix_nanos()));
    std::fs::write(
        &probe,
        r#"import socket, struct, sys
sock_path, req_path = sys.argv[1], sys.argv[2]
payload = open(req_path, 'rb').read()
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(600)
s.connect(sock_path)
s.sendall(struct.pack('>I', len(payload)) + payload)
def read_exact(n):
    buf = b''
    while len(buf) < n:
        chunk = s.recv(n - len(buf))
        if not chunk:
            raise SystemExit('connection closed after %d of %d bytes' % (len(buf), n))
        buf += chunk
    return buf
n = struct.unpack('>I', read_exact(4))[0]
sys.stdout.write(read_exact(n).decode())
"#,
    )
    .unwrap();
    std::fs::write(&request, request_json).unwrap();
    let (uid, gid) = (uid_of(user), gid_of(user));
    for f in [&probe, &request] {
        std::os::unix::fs::chown(f, Some(uid), Some(gid)).unwrap();
        chmod(f, 0o600);
    }
    let mut cmd = as_user(user, home, "python3");
    cmd.arg("-I").arg(&probe).arg(socket).arg(&request);
    let out = run(&mut cmd);
    let _ = std::fs::remove_file(&probe);
    let _ = std::fs::remove_file(&request);
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        Err(text(&out))
    }
}

/// Containers carrying `label` in the (inner) docker daemon.
pub fn containers_with_label(label: &str) -> Vec<String> {
    let out = run_ok(
        Command::new("docker")
            .args(["ps", "-aq", "--filter"])
            .arg(format!("label={label}")),
    );
    out.lines()
        .map(str::to_string)
        .filter(|l| !l.is_empty())
        .collect()
}

/// Wait until `predicate` holds, polling.
pub fn wait_until(what: &str, timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Lines of a JSONL file as values.
pub fn jsonl(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

pub fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(content.as_bytes()).unwrap();
}

/// What [`ServiceIdentity`] decides from needs no root, so it is proven
/// everywhere the suite runs — including the host gate, where the rest of
/// this module skips.
#[cfg(test)]
mod tests {
    use super::{
        field_in, gid_in_group, live_pids_of_uid, merged_name_service, named_in, pids_of_uid,
        primary_gid_in_passwd, signal_pids, uid_in_passwd, unix_nanos,
    };
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn own_uid() -> u32 {
        // SAFETY: reading this process's own real uid.
        unsafe { libc::getuid() }
    }

    /// A temporary file under the scratch home, with `content`.
    fn fixture(name: &str, content: &str) -> std::path::PathBuf {
        let path = forge_core::test_home::scratch_home().join(format!(
            "protected-install-support-{name}-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        std::fs::write(&path, content).unwrap();
        path
    }

    /// The reaper looks where `userdel`'s own busy check looks, so a
    /// process of the account must be found while it runs and gone once it
    /// is killed. Without this the guard would report an account clean
    /// while the very process that makes `userdel` refuse is still there.
    #[test]
    fn a_running_process_of_an_account_is_found_and_a_killed_one_is_not() {
        let mut child = Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("spawn a process of this account");
        let pid = child.id() as i32;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pids_of_uid(own_uid()).contains(&pid) {
            assert!(
                Instant::now() < deadline,
                "a running process of uid {} was never found",
                own_uid()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(live_pids_of_uid(own_uid()).contains(&pid));
        signal_pids(&[pid], libc::SIGKILL);
        // This process is the parent, so it is the one that must reap it;
        // an orphan is pid 1's to reap and `userdel --force` steps over
        // whatever is left.
        let _ = child.wait();
        assert!(
            !pids_of_uid(own_uid()).contains(&pid),
            "pid {pid} is still an account's process after it was killed and reaped"
        );
    }

    /// A zombie is not something to wait for: it cannot run, nothing it
    /// held is still held, and `userdel --force` removes the account
    /// anyway. Counting one as live would make every teardown spend its
    /// whole grace period and then report a failure that is not one.
    #[test]
    fn a_zombie_is_not_a_live_process() {
        let mut child = Command::new("true").spawn().expect("spawn");
        let pid = child.id() as i32;
        let deadline = Instant::now() + Duration::from_secs(10);
        while pids_of_uid(own_uid()).contains(&pid) && live_pids_of_uid(own_uid()).contains(&pid) {
            assert!(Instant::now() < deadline, "pid {pid} never exited");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !live_pids_of_uid(own_uid()).contains(&pid),
            "an exited process still counts as live"
        );
        let _ = child.wait();
    }

    #[test]
    fn an_account_with_no_processes_has_none_found() {
        // A uid nothing in this container runs as.
        assert!(pids_of_uid(4_294_967_000).is_empty());
    }

    /// The field reads that decide whether a leftover account is
    /// consistent: a user whose primary gid no longer names any group is
    /// exactly what makes `chown <uid>:` and a group lookup disagree, and
    /// that is the divergence the install must refuse to run against.
    #[test]
    fn a_user_whose_primary_group_is_gone_reads_as_a_dangling_gid() {
        let passwd = fixture(
            "passwd",
            "root:x:0:0:root:/root:/bin/sh\nflowd:x:999:998::/nonexistent:/usr/sbin/nologin\n",
        );
        let group = fixture("group", "root:x:0:\nflowd:x:996:\n");
        let passwd = passwd.to_str().unwrap();
        let group = group.to_str().unwrap();
        assert_eq!(field_in(passwd, "flowd", 2), Some(999));
        assert_eq!(field_in(passwd, "flowd", 3), Some(998));
        assert_eq!(field_in(group, "flowd", 2), Some(996));
        assert_ne!(
            field_in(passwd, "flowd", 3),
            field_in(group, "flowd", 2),
            "998 and 996 is the divergence that chowned a path to the wrong group"
        );
        assert_eq!(field_in(passwd, "nobody", 2), None);
        std::fs::remove_file(passwd).unwrap();
        std::fs::remove_file(group).unwrap();
    }

    /// The merge is what decides whether the name service and the real
    /// files agree, and it answers three different ways. Two of them are
    /// why a removal has to forget a name on purpose: a name the real file
    /// lost is *kept* here, and `groupadd -f` asks the name service, so it
    /// would exit 0 having created nothing and leave the install chowning
    /// to a group that does not exist.
    #[test]
    fn the_merge_takes_the_real_file_keeps_wrapper_only_names_and_cannot_drop_a_lost_one() {
        let merged = merged_name_service(
            "root:x:0:\nforgectl-ci:x:1003:\nflowd:x:998:\n",
            "root:x:0:\nflowd:x:996:member\n",
        );
        assert!(
            merged.contains("flowd:x:996:member") && !merged.contains("flowd:x:998"),
            "the real file must win for a name it has: {merged}"
        );
        assert!(
            merged.contains("forgectl-ci:x:1003:"),
            "the container's own wrapper-only name must survive: {merged}"
        );
        assert_eq!(merged.matches("root:x:0:").count(), 1, "{merged}");
        let lost = merged_name_service("root:x:0:\nflowd:x:998:\n", "root:x:0:\n");
        assert!(
            lost.contains("flowd:x:998:"),
            "a name the real file lost is kept, which is why a removal forgets it by name: {lost}"
        );
    }

    /// The same three reads against the real files, which must agree with
    /// each other on every host the suite runs on: `root` is uid 0 with
    /// primary group 0, and the `root` group is 0.
    #[test]
    fn the_real_files_agree_about_root() {
        assert_eq!(uid_in_passwd("root"), Some(0));
        assert_eq!(primary_gid_in_passwd("root"), Some(0));
        assert_eq!(gid_in_group("root"), Some(0));
    }

    /// The whole-field match is what keeps the guard honest both ways: a
    /// prefix match would read `flowd-clients` as `flowd` already existing,
    /// so the guard would neither create nor remove the account, and a
    /// substring match would read a membership list as an account.
    #[test]
    fn an_account_is_named_by_its_whole_first_field_or_not_at_all() {
        // Under the scratch home every test in this workspace writes to
        // (`workctl-flowd-tests-never-touch-real-home`), never a fixed path.
        let file = forge_core::test_home::scratch_home().join(format!(
            "protected-install-support-group-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        std::fs::write(
            &file,
            "flowd-clients:x:998:wk1\ndocker:x:997:flowd\n# flowd:x:0:\n",
        )
        .unwrap();
        let path = file.to_str().unwrap();
        assert!(named_in(path, "flowd-clients"));
        assert!(named_in(path, "docker"));
        assert!(
            !named_in(path, "flowd"),
            "a group named only as a prefix or a member must not read as present"
        );
        assert!(!named_in(path, "wk1"), "a member is not a group");
        assert!(!named_in(path, ""));
        std::fs::remove_file(&file).unwrap();
    }

    /// A missing file names nothing, so the guard on a host with no
    /// `/etc/group` creates and then removes, rather than panicking.
    #[test]
    fn a_file_that_is_not_there_names_nothing() {
        assert!(!named_in("/nonexistent/etc/group", "flowd"));
    }
}
