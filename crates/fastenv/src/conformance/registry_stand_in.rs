//! A local authorized registry stand-in for the `Native` conformance harness (feature
//! `fastenv-throwaway-authorized-registry`).
//!
//! What it is. [`RegistryStandIn`] answers the authorized registry descriptor transport
//! (`crate::registry_source`, the wire of `ctl-registry-descriptor-transport`) on a Unix socket of its
//! own, from a content-addressed blob directory of its own. A throwaway server whose
//! `throwaway::Integrations::images` names that socket runs its real image admission
//! (`native_foundation::LiveImageAdmission` over `registry_source::LiveRegistrySource` and the real
//! `layer_cache`) against it. The stand-in decides in the order ctl documents for
//! `handle_describe_connection` (ctl/docs/technical/ci-node-oci-registry.md, "Authorized local
//! descriptors"): protocol and kind, the caller principal against `SO_PEERCRED`, the grant's principal
//! and expiry, the policy revision, the grant's repositories, the digest's shape, reachability, and the
//! bytes against the digest. It then passes one read-only descriptor by `SCM_RIGHTS`.
//!
//! What it is not. It is not ctl's code, and fastenv links no ctl or melt crate
//! (docs/engineering-strategy.md section 3). Its agreement with ctl's evaluator is not proven here. It
//! honours no defeat flag: a request that carries one is refused as a protocol error.
//!
//! Nothing reaches the network. The socket is a path under the directory the caller names, the blobs are
//! files under it, and [`job_root_layer`] builds the one layer it serves from files already on this host.
//! No image is fetched from anywhere.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::registry_source::{
    WireRequest, WireResponse, DESCRIPTOR_KIND_BLOB, MAX_FRAME_BYTES, PROTOCOL,
    REGISTRY_DESCRIBE_KIND,
};

/// The policy revision the stand-in answers under. It never changes: nothing here withdraws access.
pub const POLICY_REVISION: u64 = 1;

/// The media type of every layer the stand-in serves.
const LAYER_MEDIA_TYPE: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

/// One describe the stand-in answered, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    pub repository: String,
    pub digest: String,
    /// `described`, or the refusal's name.
    pub outcome: String,
}

#[derive(Default)]
struct State {
    /// Which digests each repository serves.
    reach: BTreeMap<String, BTreeSet<String>>,
    answered: Vec<Answered>,
}

/// The stand-in: a listener thread on `socket`, serving `blobs`. Dropping it stops the thread and removes
/// the socket.
pub struct RegistryStandIn {
    socket: PathBuf,
    blobs: PathBuf,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// A directory removed whole when the stand-in drops ([`RegistryStandIn::remove_on_drop`]).
    remove: Option<PathBuf>,
}

impl RegistryStandIn {
    /// Remove `dir`, and everything under it, when the stand-in drops. Read-only trees in it, such as a
    /// layer cache's pinned trees, are made writable by their owner first.
    pub fn remove_on_drop(&mut self, dir: PathBuf) {
        self.remove = Some(dir);
    }

    /// Start serving on `dir/registry.sock` from `dir/blobs/sha256`. `dir` must be short: a socket
    /// address holds 107 bytes.
    pub fn start(dir: &Path) -> io::Result<RegistryStandIn> {
        let blobs = dir.join("blobs/sha256");
        fs::create_dir_all(&blobs)?;
        let socket = dir.join("registry.sock");
        if socket.as_os_str().len() > 107 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the registry socket path is too long: {}", socket.display()),
            ));
        }
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket)?;
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let state = Arc::new(Mutex::new(State::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp, bl) = (state.clone(), stop.clone(), blobs.clone());
        let thread = std::thread::Builder::new()
            .name("registry-stand-in".into())
            .spawn(move || {
                while !sp.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            // One bad caller never stops the stand-in.
                            if conn.set_nonblocking(false).is_ok() {
                                let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                                let _ = answer(&conn, &st, &bl);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(RegistryStandIn {
            socket,
            blobs,
            state,
            stop,
            thread: Some(thread),
            remove: None,
        })
    }

    /// The socket the server's `ImagesConfig::registry_socket` names.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Store `bytes` as a blob and make it reachable under `repository`. Returns its digest.
    pub fn serve(&self, repository: &str, bytes: &[u8]) -> io::Result<String> {
        let hex = hex::encode(Sha256::digest(bytes));
        let path = self.blobs.join(&hex);
        fs::write(&path, bytes)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444))?;
        let digest = format!("sha256:{hex}");
        self.lock()
            .reach
            .entry(repository.to_owned())
            .or_default()
            .insert(digest.clone());
        Ok(digest)
    }

    /// Every describe answered so far, in order.
    pub fn answered(&self) -> Vec<Answered> {
        self.lock().answered.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for RegistryStandIn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_file(&self.socket);
        if let Some(dir) = self.remove.take() {
            make_writable(&dir);
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn make_writable(p: &Path) {
    let Ok(m) = fs::symlink_metadata(p) else {
        return;
    };
    if m.is_dir() {
        let _ = fs::set_permissions(
            p,
            fs::Permissions::from_mode(m.permissions().mode() | 0o700),
        );
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                make_writable(&e.path());
            }
        }
    }
}

// ---- the wire -----------------------------------------------------------------------------------

fn send_fd_frame(stream: &UnixStream, payload: &[u8], fd: Option<RawFd>) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?
        .to_be_bytes();
    let mut iov = [
        libc::iovec {
            iov_base: len.as_ptr() as *mut libc::c_void,
            iov_len: len.len(),
        },
        libc::iovec {
            iov_base: payload.as_ptr() as *mut libc::c_void,
            iov_len: payload.len(),
        },
    ];
    let mut cmsg = [0u64; 4];
    // SAFETY: the iovecs and the control buffer live for the call, and their lengths are the real ones.
    let sent = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = iov.as_mut_ptr();
        msg.msg_iovlen = 2;
        if let Some(raw) = fd {
            msg.msg_control = cmsg.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), raw);
        }
        let n = libc::sendmsg(stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        n as usize
    };
    if sent < 4 + payload.len() {
        let mut s = stream;
        if sent < 4 {
            s.write_all(&len[sent..])?;
            s.write_all(payload)?;
        } else {
            s.write_all(&payload[sent - 4..])?;
        }
    }
    Ok(())
}

fn read_frame(stream: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a frame of {n} bytes is over the transport bound"),
        ));
    }
    let mut buf = vec![0u8; n];
    stream.read_exact(&mut buf)?;
    Ok(buf)
}

fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    // SAFETY: `cred` is the size `len` reports and SO_PEERCRED writes one.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        );
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.uid)
    }
}

fn digest_ok(d: &str) -> bool {
    d.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One connection, in the order ctl documents. Every check runs on every call.
fn answer(stream: &UnixStream, state: &Mutex<State>, blobs: &Path) -> io::Result<()> {
    let mut s = stream.try_clone()?;
    let frame = read_frame(&mut s)?;
    let uid = peer_uid(stream)?;
    let protocol_error = |message: &str| {
        let payload = serde_json::to_vec(&WireResponse::Error {
            error_kind: "protocol".into(),
            message: message.into(),
        })
        .map_err(io::Error::other)?;
        send_fd_frame(stream, &payload, None)
    };
    let req: WireRequest = match serde_json::from_slice(&frame) {
        Ok(r) => r,
        Err(e) => return protocol_error(&format!("malformed request: {e}")),
    };
    if req.protocol != PROTOCOL {
        return protocol_error("unsupported protocol");
    }
    if req.kind != REGISTRY_DESCRIBE_KIND {
        return protocol_error("unknown kind");
    }
    if req.descriptor_kind != DESCRIPTOR_KIND_BLOB {
        return protocol_error("unknown descriptor kind");
    }
    if req.defeat_bypass_reachability || req.defeat_trust_caller_principal {
        return protocol_error("a defeat flag is never honoured here");
    }
    let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
    let decided = decide(&req, uid, &st, blobs);
    st.answered.push(Answered {
        repository: req.repository.clone(),
        digest: req.digest.clone(),
        outcome: match &decided {
            Ok(_) => "described".into(),
            Err(name) => (*name).into(),
        },
    });
    drop(st);
    match decided {
        Err(name) => {
            let payload = serde_json::to_vec(&WireResponse::Refused {
                reason: format!("refused: {name}"),
            })
            .map_err(io::Error::other)?;
            send_fd_frame(stream, &payload, None)
        }
        Ok((file, size)) => {
            let payload = serde_json::to_vec(&WireResponse::Described {
                repository: req.repository.clone(),
                kind: req.descriptor_kind.clone(),
                digest: req.digest.clone(),
                media_type: LAYER_MEDIA_TYPE.into(),
                size,
                policy_revision: POLICY_REVISION,
                grant_id: req.grant.id.clone(),
                warm_root: None,
            })
            .map_err(io::Error::other)?;
            send_fd_frame(stream, &payload, Some(file.as_raw_fd()))
        }
    }
}

fn decide(
    req: &WireRequest,
    uid: u32,
    st: &State,
    blobs: &Path,
) -> Result<(File, u64), &'static str> {
    // `SO_PEERCRED` is the authority. A caller-supplied principal may only agree with it.
    let peer = format!("uid:{uid}");
    if req.caller_principal.as_deref().is_some_and(|c| c != peer)
        || req.grant.principal.as_deref().is_some_and(|g| g != peer)
    {
        return Err("principal-mismatch");
    }
    if now_secs() >= req.grant.expires_at {
        return Err("grant-expired");
    }
    if req.policy_revision != POLICY_REVISION {
        return Err("stale-policy-revision");
    }
    if !req.grant.repositories.contains(&req.repository) {
        return Err("repository-not-granted");
    }
    if !digest_ok(&req.digest) {
        return Err("malformed-digest");
    }
    if req.warm_root.is_some() {
        return Err("unauthorized-warm-root");
    }
    // Unreachable and absent are one answer, as HTTP answers 404.
    if !st
        .reach
        .get(&req.repository)
        .is_some_and(|set| set.contains(&req.digest))
    {
        return Err("not-found");
    }
    let hex = req.digest.trim_start_matches("sha256:");
    // Open, then verify through the handle that is passed on.
    let mut file = File::open(blobs.join(hex)).map_err(|_| "not-found")?;
    let mut h = Sha256::new();
    let size = io::copy(&mut file, &mut h).map_err(|_| "corrupt")?;
    if hex::encode(h.finalize()) != hex {
        return Err("corrupt");
    }
    let file = File::open(blobs.join(hex)).map_err(|_| "not-found")?;
    Ok((file, size))
}

// ---- the layer it serves ------------------------------------------------------------------------

/// The mount points the launcher requires in a pinned image tree: it creates none in one.
pub const MOUNT_POINTS: [&str; 3] = ["proc", "dev", "tmp"];

/// Build a gzip'd tar layer, from files already on this host, holding each of `programs` at its own
/// path, every shared object `ldd` names for it at the path `ldd` names, and the empty
/// [`MOUNT_POINTS`] at the root. Each entry is a regular file
/// owned by uid 0 with mtime 0, in path order, so the same host files make the same digest. The digest
/// depends on the host's binaries and is never committed. A program that is not an absolute path to a
/// file on this host is an error.
pub fn job_root_layer(programs: &[&str]) -> io::Result<Vec<u8>> {
    job_root_layer_with(programs, &[])
}

/// [`job_root_layer`], with each of `mount_dirs` (a name under the root, such as `data`) also made an
/// empty directory, so the launcher can bind a volume onto it in a pinned tree. A file in `programs`
/// that is not a dynamic executable (a script, a Python module) is held as is, with no shared object.
pub fn job_root_layer_with(programs: &[&str], mount_dirs: &[&str]) -> io::Result<Vec<u8>> {
    let mut files: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for p in programs {
        let at = Path::new(p);
        if !at.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{p} is not an absolute path"),
            ));
        }
        let real = fs::canonicalize(at)?;
        for lib in shared_objects(&real)? {
            let lib_real = fs::canonicalize(&lib)?;
            files.insert(lib, lib_real);
        }
        files.insert(at.to_path_buf(), real);
    }
    let mut dirs: BTreeSet<PathBuf> = MOUNT_POINTS
        .iter()
        .chain(mount_dirs.iter())
        .map(|m| Path::new("/").join(m))
        .collect();
    for at in files.keys() {
        let mut d = at.parent();
        while let Some(p) = d {
            if p != Path::new("/") {
                dirs.insert(p.to_path_buf());
            }
            d = p.parent();
        }
    }
    let mut b = tar::Builder::new(Vec::new());
    for d in &dirs {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(0);
        b.append_data(&mut h, rel(d, true), io::empty())?;
    }
    for (at, real) in &files {
        let data = fs::read(real)?;
        let mode = fs::metadata(real)?.permissions().mode() & 0o755;
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_mode(mode);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(data.len() as u64);
        b.append_data(&mut h, rel(at, false), data.as_slice())?;
    }
    let tar = b.into_inner()?;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(&tar)?;
    e.finish()
}

/// The source files of every Python module `python` loads, started as a job starts it (an empty
/// environment, `-I -S`), to import `modules`: what a job root needs beside the interpreter to run a
/// program that imports only those. Read from the host's own interpreter, so nothing is guessed. A
/// builtin or frozen module has no file and needs none.
pub fn python_module_files(python: &str, modules: &[&str]) -> io::Result<Vec<String>> {
    let script = format!(
        "import sys\nimport {}\nfor m in list(sys.modules.values()):\n f=getattr(m,'__file__',None)\n if f: print(f)\n",
        modules.join(",")
    );
    let out = Command::new(python)
        .args(["-I", "-S", "-c", &script])
        .env_clear()
        .stdin(std::process::Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "{python} could not import {}: {}",
            modules.join(","),
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let mut files: BTreeSet<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with('/'))
        .map(str::to_owned)
        .collect();
    // The interpreter finds its prefix by the landmark `os.py` beside the modules.
    if let Some(dir) = files
        .iter()
        .find_map(|f| f.strip_suffix("/codecs.py").map(str::to_owned))
    {
        let os = format!("{dir}/os.py");
        if Path::new(&os).is_file() {
            files.insert(os);
        }
    }
    Ok(files.into_iter().collect())
}

fn rel(p: &Path, dir: bool) -> String {
    let s = p.to_string_lossy();
    let s = s.trim_start_matches('/');
    if dir {
        format!("{s}/")
    } else {
        s.to_owned()
    }
}

/// The shared objects `ldd` names for `program`, by the absolute path it names. A static program names
/// none.
fn shared_objects(program: &Path) -> io::Result<Vec<PathBuf>> {
    let out = Command::new("ldd").arg(program).output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        if text.contains("not a dynamic executable")
            || String::from_utf8_lossy(&out.stderr).contains("not a dynamic executable")
        {
            return Ok(Vec::new());
        }
        return Err(io::Error::other(format!(
            "ldd {}: {}",
            program.display(),
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let mut libs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        // `libc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x...)` or `/lib64/ld-linux-x86-64.so.2 (0x...)`.
        let path = match line.split_once("=>") {
            Some((_, rest)) => rest.trim(),
            None => line,
        };
        let path = path.split_whitespace().next().unwrap_or("");
        if path.starts_with('/') {
            libs.push(PathBuf::from(path));
        } else if line.contains("not found") {
            return Err(io::Error::other(format!(
                "ldd {}: {line}",
                program.display()
            )));
        }
    }
    Ok(libs)
}
