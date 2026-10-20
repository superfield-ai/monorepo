//! `rustc-cache-provided-by-forgectl`: `ci.rustc_cache: true` hands a CI run
//! the content-addressed rustc wrapper installed next to forgectl, so a
//! project gets the shared compile store without building or pinning the
//! wrapper itself.
//!
//! The wrapper is a static executable (built by `cargo release-rustc-cache`,
//! installed by `scripts/install-release.sh`), so the one host build runs in
//! any CI image whatever its libc. forgectl:
//! - resolves `forge-rustc-cache` in its own directory and refuses, by name,
//!   before a run starts, when it is missing or dynamically linked;
//! - bind mounts it read-only at [`CONTAINER_WRAPPER`], and a per-run events
//!   directory at [`CONTAINER_EVENTS_DIR`];
//! - sets `RUSTC_WRAPPER`, `FORGE_RUSTC_CACHE_DIR` and
//!   `FORGE_RUSTC_CACHE_EVENTS`;
//! - adds the CI store ([`STORE_MOUNT_NAME`] at [`STORE_PATH`]) as a flowd
//!   cache mount unless the project already declares one: flowd makes it,
//!   hands it to the workspace owner so the unprivileged job uid writes it,
//!   and every entry a CI job writes lands there, never in a store a host
//!   build reads;
//! - `ci-uses-host-compile-store`: bind mounts the user's own host store
//!   (`$XDG_CACHE_HOME/forge-rustc-cache`, the one `forgectl cache enable`
//!   points host builds at) **read-only** at [`HOST_STORE_PATH`] and names it
//!   in `FORGE_RUSTC_CACHE_READ_ONLY_DIR`, so a CI build restores what the
//!   host compiled and can write nothing the host would reuse. It is left out,
//!   with the reason recorded, when the container is privileged (it could
//!   remount the bind writable), when the store is missing, or when this user
//!   does not own it;
//! - after the run, reads the events file into a [`Report`] for the run log.
//!
//! Everything travels as ordinary `docker_args` and `cache` entries, so the
//! local and the flowd path confine it the same way and neither changes.

use forge_core::cache::CacheMount;
use forge_core::SandboxConfig;
use std::path::{Path, PathBuf};

pub const WRAPPER_NAME: &str = "forge-rustc-cache";
/// The `--target` the static wrapper is built for.
pub const STATIC_TARGET: &str = "x86_64-unknown-linux-gnu";
pub const CONTAINER_WRAPPER: &str = "/opt/forge-rustc-cache/bin/forge-rustc-cache";
pub const CONTAINER_EVENTS_DIR: &str = "/opt/forge-rustc-cache/run";
pub const EVENTS_FILE: &str = "events.log";
pub const STORE_PATH: &str = "/var/cache/forge-rustc";
pub const STORE_MOUNT_NAME: &str = "rustc-store";
/// Where the host's store is mounted read-only.
pub const HOST_STORE_PATH: &str = "/var/cache/forge-rustc-host";

/// The installed wrapper: its host path and what its `--version` said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrapper {
    pub path: PathBuf,
    pub version: String,
    pub sha: String,
}

/// What one run's wrapper did, for the run record.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Report {
    pub version: String,
    pub sha: String,
    pub hits: u64,
    /// The hits served from the host's read-only store.
    pub host_hits: u64,
    pub misses: u64,
    /// The host store mounted read-only, or why it was not.
    pub host_store: String,
}

/// What [`provision`] set up for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provisioned {
    pub events_dir: PathBuf,
    /// `mounted <path>`, or `skipped: <reason>`.
    pub host_store: String,
}

/// The directory forgectl itself was run from.
pub fn own_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok().or(Some(exe)))
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// Find, check and identify the wrapper in `dir`, or say by name why not.
///
/// A forgectl run from a cargo target directory (`target/release`, the
/// dogfood build) also finds the wrapper where `cargo release-rustc-cache`
/// leaves it, `target/x86_64-unknown-linux-gnu/release`.
pub fn resolve(dir: &Path) -> Result<Wrapper, String> {
    let mut path = dir.join(WRAPPER_NAME);
    if !path.exists() {
        if let (Some(target), Some(profile)) = (dir.parent(), dir.file_name()) {
            let built = target.join(STATIC_TARGET).join(profile).join(WRAPPER_NAME);
            if built.exists() {
                path = built;
            }
        }
    }
    let refuse = |why: String| {
        format!(
            "ci.rustc_cache is set but {why}; install it next to forgectl with \
             `cargo release-rustc-cache && scripts/install-release.sh`, or remove \
             ci.rustc_cache from .forgectl.yaml"
        )
    };
    let bytes = std::fs::read(&path).map_err(|e| {
        refuse(format!(
            "no {WRAPPER_NAME} is installed at {} ({e})",
            path.display()
        ))
    })?;
    match elf_is_static(&bytes) {
        Some(true) => {}
        Some(false) => {
            return Err(refuse(format!(
                "{} is dynamically linked, so it would not run in a CI image whose libc differs",
                path.display()
            )))
        }
        None => {
            return Err(refuse(format!(
                "{} is not an x86-64 ELF executable",
                path.display()
            )))
        }
    }
    let out = std::process::Command::new(&path)
        .arg("--version")
        .output()
        .map_err(|e| refuse(format!("{} could not be run ({e})", path.display())))?;
    let line = String::from_utf8_lossy(&out.stdout);
    let (version, sha) = parse_version(&line).ok_or_else(|| {
        refuse(format!(
            "{} --version printed {:?}",
            path.display(),
            line.trim()
        ))
    })?;
    Ok(Wrapper { path, version, sha })
}

/// `forge-rustc-cache <version> (<sha>)` into its two parts.
pub fn parse_version(line: &str) -> Option<(String, String)> {
    let rest = line.lines().next()?.strip_prefix("forge-rustc-cache ")?;
    let (version, sha) = rest.split_once(" (")?;
    let sha = sha.split_once(')')?.0;
    Some((version.to_string(), sha.to_string()))
}

/// `Some(true)` for a 64-bit little-endian ELF with no `PT_INTERP` program
/// header (no dynamic loader: static or static-pie), `Some(false)` with one,
/// `None` when the bytes are not such an ELF.
pub fn elf_is_static(b: &[u8]) -> Option<bool> {
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return None;
    }
    let u16_at = |o: usize| Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |o: usize| Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?));
    let u64_at = |o: usize| Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?));
    let phoff = usize::try_from(u64_at(0x20)?).ok()?;
    let phentsize = usize::from(u16_at(0x36)?);
    let phnum = usize::from(u16_at(0x38)?);
    const PT_INTERP: u32 = 3;
    for i in 0..phnum {
        if u32_at(phoff + i * phentsize)? == PT_INTERP {
            return Some(false);
        }
    }
    Some(true)
}

/// The user's host store, the one `forgectl cache enable` points host builds
/// at: `$XDG_CACHE_HOME/forge-rustc-cache`, or `$HOME/.cache/forge-rustc-cache`.
pub fn host_store() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .ok_or("ci.rustc_cache needs an absolute HOME to find the compile store")?;
    Ok(forge_rustc_cache::host::default_store(
        &home,
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
    ))
}

/// Whether `store` may be mounted read-only into a CI container: `Err` is
/// the reason it is left out.
///
/// A privileged container can remount a read-only bind writable, so it never
/// gets the host's store. Only a store this user owns is mounted, so no
/// project's CI reads another user's entries.
pub fn host_store_mountable(store: &Path, privileged: bool) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if privileged {
        return Err(
            "the CI container is privileged (nested_containers or --privileged) and could \
             remount a read-only bind writable"
                .into(),
        );
    }
    let meta = std::fs::metadata(store)
        .map_err(|e| format!("{} is not readable: {e}", store.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", store.display()));
    }
    let me = std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .map_err(|e| format!("cannot tell which user this is: {e}"))?;
    if meta.uid() != me {
        return Err(format!(
            "{} is owned by uid {}, not by this user (uid {me})",
            store.display(),
            meta.uid()
        ));
    }
    Ok(())
}

/// True when the CI container will run privileged: the `nested_containers`
/// capability, or `--privileged` in `docker_args`.
pub fn runs_privileged(capabilities: &[String], docker_args: &[String]) -> bool {
    capabilities.iter().any(|c| c == "nested_containers")
        || docker_args
            .iter()
            .any(|a| a == "--privileged" || a == "--privileged=true")
}

/// Wire `wrapper` into `sandbox` and `cache`, with this run's events in a
/// fresh directory under `events_root`.
///
/// Every entry the job writes goes to the flowd-managed [`STORE_MOUNT_NAME`]
/// cache. The host's `host_store` is mounted read-only at
/// [`HOST_STORE_PATH`] when [`host_store_mountable`] allows it, and never
/// created here. A project cache declared at [`HOST_STORE_PATH`] is refused
/// by name, since docker cannot mount two things at one path.
pub fn provision(
    wrapper: &Wrapper,
    host_store: Option<&Path>,
    privileged: bool,
    events_root: &Path,
    sandbox: &mut SandboxConfig,
    cache: &mut Vec<CacheMount>,
) -> Result<Provisioned, String> {
    if cache
        .iter()
        .any(|m| m.paths.iter().any(|p| p == HOST_STORE_PATH))
    {
        return Err(format!(
            "ci.cache declares a mount at {HOST_STORE_PATH}, which ci.rustc_cache uses for the \
             read-only host compile store; remove that cache entry from .forgectl.yaml"
        ));
    }
    let host = match host_store {
        Some(store) => host_store_mountable(store, privileged).map(|()| store),
        None => Err("this user has no HOME to find the host store in".to_string()),
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let events_dir = events_root.join(format!("{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&events_dir)
        .map_err(|e| format!("cannot create {}: {e}", events_dir.display()))?;
    // The container may drop to another uid (`ci-container-drops-root`).
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&events_dir, std::fs::Permissions::from_mode(0o777));
    let args = &mut sandbox.docker_args;
    args.push("-v".into());
    args.push(format!("{}:{CONTAINER_WRAPPER}:ro", wrapper.path.display()));
    args.push("-v".into());
    args.push(format!("{}:{CONTAINER_EVENTS_DIR}", events_dir.display()));
    let mut env = vec![
        ("RUSTC_WRAPPER", CONTAINER_WRAPPER.to_string()),
        ("FORGE_RUSTC_CACHE_DIR", STORE_PATH.to_string()),
        (
            "FORGE_RUSTC_CACHE_EVENTS",
            format!("{CONTAINER_EVENTS_DIR}/{EVENTS_FILE}"),
        ),
    ];
    let host_store = match host {
        Ok(store) => {
            args.push("-v".into());
            args.push(format!("{}:{HOST_STORE_PATH}:ro", store.display()));
            env.push((
                "FORGE_RUSTC_CACHE_READ_ONLY_DIR",
                HOST_STORE_PATH.to_string(),
            ));
            format!("mounted {}", store.display())
        }
        Err(why) => format!("skipped: {why}"),
    };
    for (k, v) in env {
        args.push("-e".into());
        args.push(format!("{k}={v}"));
    }
    let declared = cache
        .iter()
        .any(|m| m.name == STORE_MOUNT_NAME || m.paths.iter().any(|p| p == STORE_PATH));
    if !declared {
        cache.push(CacheMount {
            name: STORE_MOUNT_NAME.to_string(),
            key: String::new(),
            paths: vec![STORE_PATH.to_string()],
            ephemeral: false,
            read_only: false,
        });
    }
    Ok(Provisioned {
        events_dir,
        host_store,
    })
}

/// Read the run's events (`kind\tdetail\tbytes`, the wrapper's
/// `stats::counts` format) and remove the directory.
pub fn collect(wrapper: &Wrapper, provisioned: &Provisioned) -> Report {
    let events_dir = provisioned.events_dir.as_path();
    let log = std::fs::read_to_string(events_dir.join(EVENTS_FILE)).unwrap_or_default();
    let _ = std::fs::remove_dir_all(events_dir);
    let count = |kind: &str| {
        log.lines()
            .filter(|l| l.split('\t').next() == Some(kind))
            .count() as u64
    };
    Report {
        version: wrapper.version.clone(),
        sha: wrapper.sha.clone(),
        hits: count("hit"),
        host_hits: log
            .lines()
            .filter(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                f[0] == "hit" && f.get(4) == Some(&forge_rustc_cache::run::READ_ONLY_SOURCE)
            })
            .count() as u64,
        misses: count("miss"),
        host_store: provisioned.host_store.clone(),
    }
}

#[cfg(test)]
#[path = "rustc_cache_tests.rs"]
mod tests;
