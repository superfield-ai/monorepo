//! The live authorized registry source of the layer cache
//! (feature `fastenv-registry-live-source`).
//!
//! What runs here, exactly.
//!
//! - fastenv's own `registry_source::LiveRegistrySource` and
//!   `UnixDescriptorTransport`: the real client half of
//!   `ctl-registry-descriptor-transport`. A real Unix socket, the real 4-byte
//!   length framing, a real descriptor passed with `SCM_RIGHTS` and
//!   `MSG_CMSG_CLOEXEC`, a real content-addressed blob store on disk.
//! - the real `layer_cache`: bounded safe unpack, pin before use, immutable
//!   verified trees, crash-safe GC. Unchanged by this feature.
//! - the real `socket_grant` gate: a journal, an enrolled workload, a signed
//!   token, and `Conn::admit_sender`. The `AdmittedAuthority` every test maps
//!   to a registry grant comes out of an actual admission, not a literal.
//!
//! What is a stand-in, and why. The transport HOST here is
//! [`StandInHost`], not the installed `flowd`. fastenv links no ctl crate
//! (docs/engineering-strategy.md section 3), and on this host no ctl build is
//! on `PATH` at all, so flowd could not be asked. The stand-in implements the
//! decision order ctl documents for `Registry::describe` and
//! `handle_describe_connection`
//! (ctl/docs/technical/ci-node-oci-registry.md, "Authorized local
//! descriptors", ctl 0.15.0), reads `SO_PEERCRED` for the caller principal and
//! passes the descriptor the same way. It is NOT ctl's code and its agreement
//! with ctl's evaluator is not proven here.
//!
//! `the_installed_registry_transport_serves_a_pull_and_a_launch_or_names_its_skip`
//! is the half that asks the installed transport. It needs
//! `FASTENV_REGISTRY_SOCKET`, `FASTENV_REGISTRY_REPOSITORY` and
//! `FASTENV_REGISTRY_DIGEST`, and records a skip by name without them.
//!
//! Evidence tier: developer-host, advisory. No container, no namespace
//! launcher, no `fastenv serve`, no protected profile, and no installed ctl
//! build ran.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fastenv::backend::*;
use fastenv::conformance::{record_skip, skip_is_declared};
use fastenv::journal::*;
use fastenv::layer_cache::{
    CacheRefusal, Described, DescriptorSource, ExpansionLimits, LayerCache, PinKind, SourceRefusal,
    SourceRequest,
};
use fastenv::registry_source::{
    Defeat as SourceDefeat, DescriptorTransport, LiveRegistrySource, Preparation, PrepareRefusal,
    RegistryAuthority, RegistryEnrollment, RegistryGrant, UnixDescriptorTransport, WireGrant,
    WireRequest, WireResponse, DESCRIPTOR_KIND_BLOB, MAX_FRAME_BYTES as MAX_TRANSPORT_FRAME,
    PROTOCOL, REGISTRY_DESCRIBE_KIND,
};
use fastenv::socket_grant::{
    Admit, AdmittedAuthority, Authority, Enrollment, Grant as TokenGrant, Peer, PeerProof,
};
use serde_json::{json, Value};
use sha2::Digest as _;

/// Unix seconds every test reasons in. The gate's fake clock starts at
/// 1_000_000 ms, so a fresh token expires at 1900 s: a grant derived from it
/// is live at 1000 and dead at 1900.
const NOW: u64 = 1_000;
const REPO: &str = "acme/render";
const OTHER_REPO: &str = "acme/other";
const PRINCIPAL: &str = "worker-1";
const BOOT: &str = "boot-1";
const CG: &str = "/fastenv";

/// Tests that record a skip at run time. `ci/skips.tsv` declares each one with
/// a reason, and `every_test_that_can_skip_is_declared` holds the list to it.
const CAN_SKIP: &[&str] =
    &["the_installed_registry_transport_serves_a_pull_and_a_launch_or_names_its_skip"];

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn tmp(tag: &str) -> tempfile::TempDir {
    let base = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
    tempfile::Builder::new()
        .prefix(&format!("fastenv-lrs-{tag}-"))
        .tempdir_in(base)
        .unwrap()
}

// ---- a layer to serve -------------------------------------------------------

fn tar_entry(b: &mut tar::Builder<Vec<u8>>, name: &str, mode: u32, ty: u8, data: &[u8]) {
    let mut h = tar::Header::new_gnu();
    {
        let o = h.as_old_mut();
        o.name[..name.len()].copy_from_slice(name.as_bytes());
    }
    h.set_size(data.len() as u64);
    h.set_mode(mode);
    h.set_entry_type(tar::EntryType::new(ty));
    h.set_cksum();
    b.append(&h, data).unwrap();
}

/// A small, well-formed layer: one directory and two regular files.
fn layer_bytes(payload: &[u8]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    tar_entry(&mut b, "app/", 0o755, b'5', b"");
    tar_entry(&mut b, "app/run.sh", 0o755, b'0', b"#!/bin/sh\necho hi\n");
    tar_entry(&mut b, "app/data.txt", 0o644, b'0', payload);
    let tar = b.into_inner().unwrap();
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(&tar).unwrap();
    e.finish().unwrap()
}

fn limits() -> ExpansionLimits {
    ExpansionLimits {
        max_bytes: 1 << 20,
        max_files: 1000,
        max_time: Duration::from_secs(20),
    }
}

// ---- framing, as the transport does it --------------------------------------

fn send_fd_frame(stream: &UnixStream, payload: &[u8], fd: Option<RawFd>) -> std::io::Result<()> {
    let len = (payload.len() as u32).to_be_bytes();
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
    // SAFETY: the iovecs and the control buffer live for the call, and their
    // lengths are the real ones.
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
        let n = libc::sendmsg(stream.as_raw_fd(), &msg, 0);
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        n as usize
    };
    let total = 4 + payload.len();
    if sent < total {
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

fn read_frame(stream: &mut UnixStream) -> std::io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    assert!(
        n <= MAX_TRANSPORT_FRAME,
        "a frame of {n} bytes is over the transport bound"
    );
    let mut buf = vec![0u8; n];
    stream.read_exact(&mut buf)?;
    Ok(buf)
}

fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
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
            return Err(std::io::Error::last_os_error());
        }
        Ok(cred.uid)
    }
}

// ---- the stand-in transport host --------------------------------------------

#[derive(Default)]
struct HostState {
    revision: u64,
    /// `Access::reachable`: which digests a repository may serve.
    reach: BTreeMap<String, BTreeSet<String>>,
    /// Grant ids `revoke_grant` has taken. It wins over offline.
    revoked: BTreeSet<String>,
    authority_available: bool,
    now: u64,
    /// digest -> bytes to serve instead of the stored blob (a lying host).
    lie: BTreeMap<String, Vec<u8>>,
    /// Answer `Described` and pass no descriptor.
    omit_fd: bool,
    /// Answer `Described` naming a warm root nobody asked for.
    offer_warm_root: bool,
    /// Answer `Described` for another digest than the one asked.
    wrong_digest: bool,
    /// Every request frame, decoded, for assertions about what went out.
    seen: Vec<Value>,
}

/// A stand-in for the installed transport host (flowd's
/// `handle_describe_connection`): the real wire protocol on a real Unix
/// socket, a real blob store, real `SCM_RIGHTS` descriptor passing, and the
/// decision order ctl documents. It is not ctl's code.
struct StandInHost {
    blobs: PathBuf,
    socket: PathBuf,
    state: Arc<Mutex<HostState>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl StandInHost {
    fn start(dir: &Path) -> StandInHost {
        let blobs = dir.join("registry/blobs/sha256");
        fs::create_dir_all(&blobs).unwrap();
        let socket = dir.join("describe.sock");
        let state = Arc::new(Mutex::new(HostState {
            revision: 1,
            authority_available: true,
            now: NOW,
            ..Default::default()
        }));
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp, bl) = (state.clone(), stop.clone(), blobs.clone());
        let thread = std::thread::spawn(move || {
            while !sp.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        conn.set_nonblocking(false).unwrap();
                        let _ = answer(&conn, &st, &bl);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        StandInHost {
            blobs,
            socket,
            state,
            stop,
            thread: Some(thread),
        }
    }

    fn source(&self) -> LiveRegistrySource<UnixDescriptorTransport> {
        LiveRegistrySource::new(UnixDescriptorTransport::at(&self.socket))
    }

    /// A source pointed at a socket nothing listens on.
    fn unreachable_source(&self) -> LiveRegistrySource<UnixDescriptorTransport> {
        LiveRegistrySource::new(UnixDescriptorTransport::at(
            self.socket.with_extension("gone"),
        ))
    }

    fn add_blob(&self, bytes: &[u8]) -> String {
        let hex = hex::encode(sha2::Sha256::digest(bytes));
        fs::write(self.blobs.join(&hex), bytes).unwrap();
        format!("sha256:{hex}")
    }

    /// Store the layer and make it reachable under `repo`.
    fn serve(&self, repo: &str, bytes: &[u8]) -> String {
        let d = self.add_blob(bytes);
        self.with(|s| {
            s.reach
                .entry(repo.to_string())
                .or_default()
                .insert(d.clone());
        });
        d
    }

    fn with<R>(&self, f: impl FnOnce(&mut HostState) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    fn revision(&self) -> u64 {
        self.with(|s| s.revision)
    }

    fn calls(&self) -> usize {
        self.with(|s| s.seen.len())
    }

    /// `set_access`: withdraw a digest from a repository. The revision rises,
    /// so a grant authorized under the old one is stale too.
    fn withdraw(&self, repo: &str, digest: &str) {
        self.with(|s| {
            if let Some(set) = s.reach.get_mut(repo) {
                set.remove(digest);
            }
            s.revision += 1;
        });
    }

    fn revoke_grant(&self, id: &str) {
        self.with(|s| {
            s.revoked.insert(id.to_string());
            s.revision += 1;
        });
    }

    fn set_authority(&self, up: bool) {
        self.with(|s| {
            s.authority_available = up;
            s.revision += 1;
        });
    }
}

impl Drop for StandInHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

fn refused(stream: &UnixStream, name: &str) -> std::io::Result<()> {
    let payload = serde_json::to_vec(&WireResponse::Refused {
        reason: format!("refused: {name}"),
    })
    .unwrap();
    send_fd_frame(stream, &payload, None)
}

fn protocol_error(stream: &UnixStream, message: &str) -> std::io::Result<()> {
    let payload = serde_json::to_vec(&WireResponse::Error {
        error_kind: "protocol".into(),
        message: message.into(),
    })
    .unwrap();
    send_fd_frame(stream, &payload, None)
}

fn digest_ok(d: &str) -> bool {
    d.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// One connection, in the order ctl documents. Every check runs on every call.
fn answer(stream: &UnixStream, state: &Mutex<HostState>, blobs: &Path) -> std::io::Result<()> {
    let mut s = stream.try_clone()?;
    let frame = read_frame(&mut s)?;
    let uid = peer_uid(stream)?;
    let req: WireRequest = match serde_json::from_slice(&frame) {
        Ok(r) => r,
        Err(e) => return protocol_error(stream, &format!("malformed request: {e}")),
    };
    let mut st = state.lock().unwrap();
    st.seen
        .push(serde_json::from_slice(&frame).unwrap_or(Value::Null));

    if req.protocol != PROTOCOL {
        return protocol_error(stream, "unsupported protocol");
    }
    if req.kind != REGISTRY_DESCRIBE_KIND {
        return protocol_error(stream, "unknown kind");
    }
    if req.descriptor_kind != DESCRIPTOR_KIND_BLOB && req.descriptor_kind != "manifest" {
        return protocol_error(stream, "unknown descriptor kind");
    }
    // Principal binding. `SO_PEERCRED` is the authority; a caller-supplied
    // principal may only agree with it.
    let peer_principal = format!("uid:{uid}");
    let effective = if req.defeat_trust_caller_principal {
        req.caller_principal
            .clone()
            .unwrap_or_else(|| peer_principal.clone())
    } else {
        if req
            .caller_principal
            .as_deref()
            .is_some_and(|c| c != peer_principal)
        {
            return refused(stream, "principal-mismatch");
        }
        peer_principal.clone()
    };
    if req
        .grant
        .principal
        .as_deref()
        .is_some_and(|g| g != effective)
    {
        return refused(stream, "principal-mismatch");
    }
    if st.revoked.contains(&req.grant.id) {
        return refused(stream, "grant-revoked");
    }
    let now = st.now;
    if now >= req.grant.expires_at {
        return refused(stream, "grant-expired");
    }
    if !st.authority_available && !req.grant.offline_until.is_some_and(|t| now < t) {
        return refused(stream, "authority-unavailable");
    }
    if req.policy_revision != st.revision {
        return refused(stream, "stale-policy-revision");
    }
    if !req.grant.repositories.contains(&req.repository) {
        return refused(stream, "repository-not-granted");
    }
    if !digest_ok(&req.digest) {
        return refused(stream, "malformed-digest");
    }
    if let Some(root) = &req.warm_root {
        if !req.grant.warm_roots.contains(root) {
            return refused(stream, "unauthorized-warm-root");
        }
    }
    if !req.defeat_bypass_reachability {
        let reachable = st
            .reach
            .get(&req.repository)
            .is_some_and(|set| set.contains(&req.digest));
        if !reachable {
            // Unreachable and absent are one answer, as HTTP answers 404.
            return refused(stream, "not-found");
        }
    }
    // Open and verify the content through the handle that is passed on.
    let hex = req.digest.trim_start_matches("sha256:").to_string();
    let (path, bytes) = match st.lie.get(&req.digest) {
        // A host that serves other bytes under the digest, and skips its own
        // verification. The reader hashes what it reads anyway.
        Some(b) => {
            let p = blobs.join(format!("lie-{hex}"));
            fs::write(&p, b).unwrap();
            (p, b.clone())
        }
        None => {
            let p = blobs.join(&hex);
            match fs::read(&p) {
                Ok(b) => (p, b),
                Err(_) => return refused(stream, "not-found"),
            }
            // The store holds bytes that do not match the digest.
        }
    };
    if !st.lie.contains_key(&req.digest) && hex::encode(sha2::Sha256::digest(&bytes)) != hex {
        return refused(stream, "corrupt");
    }
    let file = File::open(&path)?;
    let answered_digest = if st.wrong_digest {
        format!("sha256:{}", "0".repeat(64))
    } else {
        req.digest.clone()
    };
    let payload = serde_json::to_vec(&WireResponse::Described {
        repository: req.repository.clone(),
        kind: req.descriptor_kind.clone(),
        digest: answered_digest,
        media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
        size: bytes.len() as u64,
        policy_revision: st.revision,
        grant_id: req.grant.id.clone(),
        warm_root: st.offer_warm_root.then(|| blobs.to_path_buf()),
    })
    .unwrap();
    let fd = (!st.omit_fd).then(|| file.as_raw_fd());
    send_fd_frame(stream, &payload, fd)
}

// ---- the gate: a verified admission --------------------------------------------

struct Clk(AtomicU64);
impl Clock for Clk {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Clone)]
struct Sender(Peer);
impl PeerProof for Sender {
    fn now(&self) -> std::io::Result<Option<Peer>> {
        Ok(Some(self.0.clone()))
    }
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn spec(digest: &str) -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: REPO.into(),
            digest: digest.into(),
        },
        command: vec!["/app/run.sh".into()],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits::default(),
        tier: "grant".into(),
        profile: "native-worker".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

/// The gate, a journal and one running, enrolled workload. `authority(op)`
/// returns what the gate verified for a real admitted request.
struct Gate {
    _dir: tempfile::TempDir,
    _journal: Arc<Journal>,
    auth: Arc<Authority>,
    peer: Peer,
    token: fastenv::socket_grant::Token,
}

impl Gate {
    fn new(dir: &Path, digests: &[&str]) -> Gate {
        let keep = tempfile::Builder::new()
            .prefix("journal-")
            .tempdir_in(dir)
            .unwrap();
        let clk = Arc::new(Clk(AtomicU64::new(1_000_000)));
        let mut o = Options::new(BOOT, CG);
        o.clock = clk.clone();
        o.reserve_bytes = 4096;
        let (j, _) = Journal::open(keep.path(), o).unwrap();
        j.open_session(PRINCIPAL, &SessionId::parse(&uuid(1)).unwrap())
            .unwrap();
        let digest = digests.first().copied().unwrap_or("sha256:0");
        let inc = running(&j, digest);
        let j = Arc::new(j);
        let auth = Authority::new(j.clone(), clk.clone(), uid()).unwrap();
        let view = j.incarnation(&inc).unwrap();
        auth.enroll(Enrollment::workload(PRINCIPAL, &view, uid()).unwrap())
            .unwrap();
        auth.mark_recovered();
        let id = view.identity.clone().unwrap();
        let peer = Peer {
            uid: uid(),
            pid: id.pid,
            start_time: id.start_time,
            cgroup: id.cgroup,
        };
        let mut images = set(digests);
        images.insert("claude".into());
        let grant = TokenGrant {
            ops: set(&["prepare", "create", "activate", "status"]),
            deployments: set(&["shop"]),
            services: set(&["w1"]),
            replica_families: Default::default(),
            images,
            endpoints: BTreeSet::new(),
            mounts: BTreeSet::new(),
            tiers: set(&["grant"]),
            profiles: set(&["native-worker"]),
            ceilings: BTreeMap::new(),
            mutation_budget: Some(200),
        };
        let issued = auth
            .issue_root(PRINCIPAL, "job-1", grant, None, None)
            .unwrap();
        Gate {
            _dir: keep,
            _journal: j,
            auth,
            peer,
            token: issued.token,
        }
    }

    // The verb is a served one (`prepare`): `pull` is not in the gate's verb table.
    /// Admit one real request through the gate and return what it verified.
    fn authority(&self, op: &str, image: &ImageRef) -> AdmittedAuthority {
        let mut req = json!({
            "op": op,
            "scope": {"deployment_id": "shop", "service_id": "w1"},
            "token": self.token.expose(),
        });
        if op == "prepare" {
            req["image"] = json!({"repository": image.repository, "digest": image.digest});
        }
        let sender = Sender(self.peer.clone());
        let mut conn = self.auth.connect(Box::new(sender.clone()), None);
        match conn.admit_sender(&req.to_string(), Some(&sender)) {
            Admit::Admitted(a) => a.authority().clone(),
            Admit::Reply(v) => panic!("the gate refused the {op} request: {v}"),
        }
    }
}

/// Create a service and run one incarnation. Returns its id.
fn running(j: &Journal, digest: &str) -> IncarnationId {
    let env =
        |request: u64, gen: Option<u64>, inc: Option<&IncarnationId>, body: Mutation| Envelope {
            protocol: 1,
            session: SessionId::parse(&uuid(1)).unwrap(),
            request: RequestId::parse(&uuid(request)).unwrap(),
            scope: Scope {
                deployment_id: DeploymentId::parse("shop").unwrap(),
                service_id: ServiceId::parse("w1").unwrap(),
            },
            expected_generation: gen.and_then(Generation::new),
            incarnation: inc.cloned(),
            body,
        };
    let fresh = |b: Begin| match b {
        Begin::Fresh(t) => t,
        other => panic!("expected a fresh operation, got {other:?}"),
    };
    let spec = spec(digest);
    let t = fresh(
        j.begin(
            PRINCIPAL,
            &env(10, None, None, Mutation::Create { spec: spec.clone() }),
        )
        .unwrap(),
    );
    j.allocate_generation(&t, &spec).unwrap();
    j.complete(&t, Outcome::Succeeded(json!({})), None).unwrap();
    let t = fresh(
        j.begin(PRINCIPAL, &env(11, Some(1), None, Mutation::Prepare))
            .unwrap(),
    );
    let id = j.allocate_incarnation(&t).unwrap();
    j.transition(&id, Lifecycle::Preparing, None, None).unwrap();
    j.record_identity(
        &id,
        ProcessIdentity {
            boot_id: BOOT.into(),
            pid: std::process::id(),
            start_time: 5000,
            cgroup: format!("{CG}/{}", cgroup_name(&id)),
        },
    )
    .unwrap();
    j.complete(
        &t,
        Outcome::Succeeded(json!({ "incarnation": id })),
        Some((id.clone(), Lifecycle::Prepared, None)),
    )
    .unwrap();
    let a = fresh(
        j.begin(PRINCIPAL, &env(12, Some(1), Some(&id), Mutation::Activate))
            .unwrap(),
    );
    j.transition(&id, Lifecycle::Activating, None, None)
        .unwrap();
    j.complete(
        &a,
        Outcome::Succeeded(json!({})),
        Some((id.clone(), Lifecycle::Running, None)),
    )
    .unwrap();
    id
}

// ---- the world --------------------------------------------------------------

struct World {
    dir: tempfile::TempDir,
    host: StandInHost,
    cache: LayerCache,
    registry: RegistryAuthority,
    gate: Gate,
    image: ImageRef,
    payload: Vec<u8>,
}

impl World {
    /// A stored, reachable layer; an enrolled workload whose token grants its
    /// digest; and a registry enrollment that grants `REPO`.
    fn new(tag: &str) -> World {
        let dir = tmp(tag);
        let host = StandInHost::start(dir.path());
        let payload = format!("payload-{tag}").into_bytes();
        let digest = host.serve(REPO, &layer_bytes(&payload));
        let cache = LayerCache::open(dir.path().join("cache")).unwrap();
        let gate = Gate::new(dir.path(), &[&digest]);
        let registry = RegistryAuthority::new();
        let image = ImageRef {
            repository: REPO.into(),
            digest,
        };
        let authority = gate.authority("prepare", &image);
        registry
            .enroll(RegistryEnrollment::workload(&authority, &[REPO]).unwrap())
            .unwrap();
        World {
            dir,
            host,
            cache,
            registry,
            gate,
            image,
            payload,
        }
    }

    fn prepare<'a, T: DescriptorTransport>(
        &'a self,
        source: &'a LiveRegistrySource<T>,
    ) -> Preparation<'a, LiveRegistrySource<T>> {
        Preparation::new(&self.cache, source, &self.registry)
    }

    fn pull_authority(&self) -> AdmittedAuthority {
        self.gate.authority("prepare", &self.image)
    }

    fn prepare_authority(&self) -> AdmittedAuthority {
        self.gate.authority("prepare", &self.image)
    }

    fn count(&self, sub: &str) -> usize {
        fs::read_dir(self.cache.root().join(sub)).unwrap().count()
    }
}

fn source_refusal(r: &PrepareRefusal) -> SourceRefusal {
    match r {
        PrepareRefusal::Cache(CacheRefusal::Source(s)) => s.clone(),
        other => panic!("expected a source refusal, got {other}"),
    }
}

// ---- the server's admission logs why it refused --------------------------------

#[test]
fn a_refused_image_admission_logs_the_step_and_the_detail_the_name_drops() {
    use fastenv::native_foundation::LiveImageAdmission;
    use fastenv::wire_server::ImageAdmission;

    let w = World::new("log");
    let authority = w.pull_authority();
    let registry = RegistryAuthority::new();
    registry
        .enroll(RegistryEnrollment::workload(&authority, &[REPO]).unwrap())
        .unwrap();
    let admission = LiveImageAdmission::new(
        LayerCache::open(w.dir.path().join("cache-log")).unwrap(),
        w.host.source(),
        registry,
        w.host.revision(),
        limits(),
    );
    admission
        .admit(&authority, &w.image, "inc-log", NOW)
        .expect("admitted");
    // A file added to the sealed tree after the pin.
    let tree = admission.job_root("inc-log", false).unwrap().unwrap();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(tree.join("added"), b"x").unwrap();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o555)).unwrap();

    let log = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || LogWriter(writer.clone()))
        .finish();
    let refused = tracing::subscriber::with_default(subscriber, || admission.recheck("inc-log"));
    assert_eq!(refused, Err("tree-integrity".to_owned()));
    let text = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    for want in [
        "image admission refused",
        r#""step":"recheck""#,
        r#""incarnation":"inc-log""#,
        r#""reason":"tree-integrity""#,
        "entry count differs",
    ] {
        assert!(text.contains(want), "{want} is not in {text:?}");
    }
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ---- the plan: pull and launch preparation over the transport ---------------

#[test]
fn a_pull_and_a_launch_preparation_run_over_the_registry_transport() {
    let w = World::new("pull");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let authority = w.pull_authority();

    // The grant is derived, not given: repositories from the operator's
    // registry enrollment, digests and life from the verified token, and the
    // principal from the uid the kernel named for the sender.
    let grant = w.registry.grant_for(&authority, NOW).unwrap();
    assert_eq!(grant.repositories, set(&[REPO]));
    assert_eq!(grant.digests, set(&[&w.image.digest]));
    assert_eq!(grant.principal, format!("uid:{}", uid()));
    assert_eq!(grant.id, authority.token_id);
    assert_eq!(grant.job, "job-1");
    assert!(grant.expires_at > NOW, "{grant:?}");

    let mut pin = prep
        .prepare(
            &authority,
            &w.image,
            "inc-1",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect("the pull and preparation are authorized");

    // The transport was asked, and the expanded tree is the layer's content.
    assert_eq!(src.calls(), 1);
    assert_eq!(w.host.calls(), 1);
    assert_eq!(pin.digest(), w.image.digest);
    assert_eq!(pin.kind(), PinKind::Live);
    assert_eq!(
        fs::read(pin.tree().join("app/data.txt")).unwrap(),
        w.payload
    );
    assert!(fs::read_to_string(pin.tree().join("app/run.sh"))
        .unwrap()
        .contains("echo hi"));

    // Published read-only, with a pin and a manifest outside the tree.
    let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(pin.tree()), 0o555);
    assert_eq!(mode(&pin.tree().join("app/data.txt")), 0o444);
    assert_eq!(w.count("trees"), 1);
    assert_eq!(w.count("manifests"), 1);
    assert_eq!(w.cache.pins_of(&w.image.digest).unwrap().len(), 1);
    assert_eq!(w.count("staging"), 0);

    // The request named no path, and the answer's content arrived as a passed
    // descriptor: nothing fastenv holds is a blob path.
    let seen = w.host.with(|s| s.seen[0].clone());
    assert_eq!(seen["kind"], json!("registry_describe"));
    assert_eq!(seen["descriptor_kind"], json!("blob"));
    assert_eq!(seen["repository"], json!(REPO));
    assert_eq!(seen["caller_principal"], json!(format!("uid:{}", uid())));
    assert_eq!(seen["defeat_bypass_reachability"], json!(false));
    assert!(seen.get("warm_root").is_none(), "{seen}");
    assert!(
        !seen.to_string().contains("blobs/sha256"),
        "the request must never name a blob path: {seen}"
    );
    assert!(
        !pin.tree().starts_with(&w.host.blobs),
        "the tree must not be the blob store: {}",
        pin.tree().display()
    );

    // Launch preparation: promote, then re-check right before exec. The
    // re-check asks the registry again.
    prep.promote(&mut pin, PinKind::Prepared).unwrap();
    assert_eq!(pin.kind(), PinKind::Prepared);
    let before = src.calls();
    prep.recheck(
        &w.prepare_authority(),
        &w.image,
        &pin,
        w.host.revision(),
        NOW,
    )
    .expect("the pin, the tree and the authorization still hold");
    assert_eq!(src.calls(), before + 1, "the recheck must ask again");
    prep.release(&pin).unwrap();
}

#[test]
fn a_warm_reuse_asks_the_transport_again_and_does_not_re_extract() {
    let w = World::new("warm");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let rev = w.host.revision();

    let first = prep
        .prepare(&w.pull_authority(), &w.image, "inc-1", rev, limits(), NOW)
        .unwrap();
    let published = fs::symlink_metadata(first.tree()).unwrap();
    assert_eq!(src.calls(), 1);

    let second = prep
        .prepare(&w.pull_authority(), &w.image, "inc-2", rev, limits(), NOW)
        .unwrap();
    // The source was asked on the warm hit too.
    assert_eq!(src.calls(), 2, "a warm hit must ask the source again");
    assert_eq!(w.host.calls(), 2);
    assert_eq!(second.tree(), first.tree());
    // The same inode: the tree was verified and reused, not rebuilt.
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        fs::symlink_metadata(second.tree()).unwrap().ino(),
        published.ino()
    );
    assert_eq!(w.count("trees"), 1);
    assert_eq!(w.count("staging"), 0);
    assert_eq!(w.cache.pins_of(&w.image.digest).unwrap().len(), 2);
}

// ---- the plan: revoke repository access with a warm cache -------------------

#[test]
fn withdrawing_the_repositorys_reach_refuses_a_warm_reuse() {
    let w = World::new("withdraw");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let rev = w.host.revision();
    let pin = prep
        .prepare(&w.pull_authority(), &w.image, "inc-1", rev, limits(), NOW)
        .unwrap();
    assert!(pin.tree().is_dir(), "the cache is warm");

    // The registry withdraws the digest from the repository. The revision
    // rises with it, so the caller's old revision is stale as well.
    w.host.withdraw(REPO, &w.image.digest);

    let stale = prep
        .prepare(&w.pull_authority(), &w.image, "inc-2", rev, limits(), NOW)
        .expect_err("a warm tree is not permission");
    assert_eq!(
        source_refusal(&stale).name(),
        "stale-policy-revision",
        "{stale}"
    );

    // Even under the current revision, the digest is no longer reachable.
    let now_rev = w.host.revision();
    let gone = prep
        .prepare(
            &w.pull_authority(),
            &w.image,
            "inc-3",
            now_rev,
            limits(),
            NOW,
        )
        .expect_err("an unreachable digest is not served from a warm cache");
    assert_eq!(source_refusal(&gone).name(), "not-found", "{gone}");

    // The tree is still on disk, and still refused. A cached tree is never
    // permission.
    assert!(pin.tree().is_dir());
    assert_eq!(w.count("trees"), 1);
}

#[test]
fn revoking_the_repository_from_the_enrollment_refuses_before_the_socket() {
    let w = World::new("revoke-repo");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let rev = w.host.revision();
    prep.prepare(&w.pull_authority(), &w.image, "inc-1", rev, limits(), NOW)
        .unwrap();
    let asked = w.host.calls();

    w.registry.revoke_repository(PRINCIPAL, REPO);
    let r = prep
        .prepare(&w.pull_authority(), &w.image, "inc-2", rev, limits(), NOW)
        .expect_err("the repository is no longer granted");
    assert_eq!(r.name(), "repository-not-granted", "{r}");
    assert_eq!(
        w.host.calls(),
        asked,
        "a request outside the grant never reaches the transport"
    );

    // Unenrolling the principal entirely is a refusal too.
    w.registry.unenroll(PRINCIPAL);
    let r = prep
        .prepare(&w.pull_authority(), &w.image, "inc-3", rev, limits(), NOW)
        .expect_err("an unenrolled principal holds no registry grant");
    assert_eq!(r.name(), "registry-not-enrolled", "{r}");
}

#[test]
fn revoking_the_grant_at_the_registry_refuses_a_warm_reuse() {
    let w = World::new("revoke-grant");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let rev = w.host.revision();
    let authority = w.pull_authority();
    prep.prepare(&authority, &w.image, "inc-1", rev, limits(), NOW)
        .unwrap();

    w.host.revoke_grant(&authority.token_id);
    let r = prep
        .prepare(
            &authority,
            &w.image,
            "inc-2",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("a revoked grant serves nothing, warm or cold");
    assert_eq!(source_refusal(&r).name(), "grant-revoked", "{r}");
}

#[test]
fn a_request_for_a_repository_the_enrollment_never_granted_is_refused() {
    let w = World::new("other-repo");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let foreign = ImageRef {
        repository: OTHER_REPO.into(),
        digest: w.image.digest.clone(),
    };
    let r = prep
        .prepare(
            &w.pull_authority(),
            &foreign,
            "inc-1",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("the same digest under another repository is not granted");
    assert_eq!(r.name(), "repository-not-granted", "{r}");
    assert_eq!(w.count("trees"), 0);
}

#[test]
fn a_digest_outside_the_verified_tokens_grant_is_refused() {
    let w = World::new("other-digest");
    let src = w.host.source();
    let prep = w.prepare(&src);
    // Stored and reachable, but the token grants another digest.
    let other = w.host.serve(REPO, &layer_bytes(b"not-granted"));
    let image = ImageRef {
        repository: REPO.into(),
        digest: other,
    };
    let r = prep
        .prepare(
            &w.pull_authority(),
            &image,
            "inc-1",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("a reachable digest the token does not name is not served");
    assert_eq!(r.name(), "not-found", "{r}");
    assert_eq!(w.count("trees"), 0);
}

// ---- the plan: the authorizer is unavailable --------------------------------

#[test]
fn an_unreachable_transport_is_authority_unavailable_and_not_permission() {
    let w = World::new("unreachable");
    let live = w.host.source();
    let rev = w.host.revision();
    w.prepare(&live)
        .prepare(&w.pull_authority(), &w.image, "inc-1", rev, limits(), NOW)
        .unwrap();
    assert_eq!(w.count("trees"), 1, "the cache is warm");

    let gone = w.host.unreachable_source();
    let r = w
        .prepare(&gone)
        .prepare(&w.pull_authority(), &w.image, "inc-2", rev, limits(), NOW)
        .expect_err("an authorizer that cannot be reached is not permission");
    assert_eq!(source_refusal(&r).name(), "authority-unavailable", "{r}");
    assert_eq!(gone.calls(), 1, "the source did ask");
}

#[test]
fn an_unavailable_authority_refuses_unless_the_grant_is_authorized_offline() {
    let w = World::new("offline");
    let src = w.host.source();
    let prep = w.prepare(&src);
    prep.prepare(
        &w.pull_authority(),
        &w.image,
        "inc-1",
        w.host.revision(),
        limits(),
        NOW,
    )
    .unwrap();

    w.host.set_authority(false);
    let r = prep
        .prepare(
            &w.pull_authority(),
            &w.image,
            "inc-2",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("a warm cache gets no offline exception by default");
    assert_eq!(source_refusal(&r).name(), "authority-unavailable", "{r}");

    // An explicit, unexpired offline authorization works.
    w.registry.set_offline_until(PRINCIPAL, Some(NOW + 100));
    prep.prepare(
        &w.pull_authority(),
        &w.image,
        "inc-3",
        w.host.revision(),
        limits(),
        NOW,
    )
    .expect("an explicit offline authorization is honored");

    // An expired one does not.
    w.registry.set_offline_until(PRINCIPAL, Some(NOW - 1));
    let r = prep
        .prepare(
            &w.pull_authority(),
            &w.image,
            "inc-4",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("an expired offline authorization is not permission");
    assert_eq!(source_refusal(&r).name(), "authority-unavailable", "{r}");
}

#[test]
fn the_registry_grant_dies_with_the_verified_token() {
    let w = World::new("expiry");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let authority = w.pull_authority();
    let grant = w.registry.grant_for(&authority, NOW).unwrap();

    // One second past the token's expiry no grant can be derived at all.
    let dead = grant.expires_at;
    let r = w.registry.grant_for(&authority, dead).unwrap_err();
    assert_eq!(r.name(), "grant-expired");
    let r = prep
        .prepare(
            &authority,
            &w.image,
            "inc-1",
            w.host.revision(),
            limits(),
            dead,
        )
        .expect_err("a dead token authorizes nothing");
    assert_eq!(r.name(), "grant-expired", "{r}");
    assert_eq!(w.host.calls(), 0, "a dead grant asks the transport nothing");
}

#[test]
fn a_token_for_another_incarnation_than_the_enrolled_one_is_refused() {
    let w = World::new("incarnation");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let mut forged = w.pull_authority();
    forged.incarnation = Some(uuid(999));
    let r = prep
        .prepare(&forged, &w.image, "inc-1", w.host.revision(), limits(), NOW)
        .expect_err("the registry enrollment binds one incarnation");
    assert_eq!(r.name(), "registry-incarnation-mismatch", "{r}");

    // A controller enrollment does not admit a workload token either.
    w.registry.unenroll(PRINCIPAL);
    w.registry
        .enroll(RegistryEnrollment::controller(PRINCIPAL, &[REPO]))
        .unwrap();
    let r = prep
        .prepare(
            &w.pull_authority(),
            &w.image,
            "inc-2",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("a workload token is not a controller");
    assert_eq!(r.name(), "registry-incarnation-mismatch", "{r}");
    assert_eq!(w.host.calls(), 0);
}

// ---- the plan: race GC -----------------------------------------------------

#[test]
fn gc_racing_a_preparation_keeps_the_pinned_layer_and_collects_it_after_release() {
    let w = World::new("gc-race");
    let src = Arc::new(w.host.source());
    let rev = w.host.revision();

    // A pin held across many GC sweeps.
    let held = w
        .prepare(&src)
        .prepare(&w.pull_authority(), &w.image, "held", rev, limits(), NOW)
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let collector = {
        let (root, stop) = (w.cache.root().to_path_buf(), stop.clone());
        std::thread::spawn(move || {
            let cache = LayerCache::open(&root).unwrap();
            let mut sweeps = 0u64;
            while !stop.load(Ordering::SeqCst) {
                let report = cache.gc().expect("gc must not fail under a live pin");
                assert!(
                    report.removed.is_empty(),
                    "gc removed a pinned layer: {report:?}"
                );
                sweeps += 1;
            }
            sweeps
        })
    };

    // Meanwhile, prepare and release the same layer repeatedly.
    for i in 0..25 {
        let pin = w
            .prepare(&src)
            .prepare(
                &w.pull_authority(),
                &w.image,
                &format!("inc-{i}"),
                rev,
                limits(),
                NOW,
            )
            .unwrap_or_else(|e| panic!("preparation {i} refused under a GC race: {e}"));
        assert_eq!(
            fs::read(pin.tree().join("app/data.txt")).unwrap(),
            w.payload,
            "the tree raced with GC must still be the layer's content"
        );
        w.cache.recheck(&pin).expect("the pin and the tree hold");
        w.cache.release(&pin).unwrap();
    }
    stop.store(true, Ordering::SeqCst);
    let sweeps = collector.join().unwrap();
    assert!(sweeps > 0, "the collector must have swept at least once");

    // The held pin kept it. Released, it is collected.
    assert!(held.tree().is_dir());
    w.cache.release(&held).unwrap();
    let report = w.cache.gc().unwrap();
    let layer = held.digest().trim_start_matches("sha256:").to_string();
    assert_eq!(report.removed, vec![layer]);
    assert!(!held.tree().exists());
    assert_eq!(w.count("trees"), 0);
    assert_eq!(w.count("manifests"), 0);

    // And a preparation after the sweep pulls it again, through the transport.
    let before = src.calls();
    let again = w
        .prepare(&src)
        .prepare(
            &w.pull_authority(),
            &w.image,
            "inc-last",
            rev,
            limits(),
            NOW,
        )
        .expect("a collected layer is pulled again");
    assert_eq!(src.calls(), before + 1);
    assert_eq!(
        fs::read(again.tree().join("app/data.txt")).unwrap(),
        w.payload
    );
}

// ---- the plan: tamper with expanded content ---------------------------------

#[test]
fn tampering_with_the_expanded_content_refuses_the_next_reuse() {
    let w = World::new("tamper");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let rev = w.host.revision();
    let pin = prep
        .prepare(&w.pull_authority(), &w.image, "inc-1", rev, limits(), NOW)
        .unwrap();

    // The tree is sealed read-only, so tampering needs the mode changed first.
    // That is the same-uid host inside the trust boundary (chapter 9); what is
    // proven here is that the cache notices.
    let tree = pin.tree().to_path_buf();
    let file = tree.join("app/data.txt");
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(tree.join("app"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, b"tampered").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(tree.join("app"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o555)).unwrap();

    let r = prep
        .prepare(&w.pull_authority(), &w.image, "inc-2", rev, limits(), NOW)
        .expect_err("a tampered tree is never reused");
    assert_eq!(r.name(), "tree-integrity", "{r}");

    // The pre-exec re-check refuses the same tree, authorization and all.
    let r = prep
        .recheck(&w.prepare_authority(), &w.image, &pin, rev, NOW)
        .expect_err("the re-check compares the tree with its manifest");
    assert_eq!(r.name(), "tree-integrity", "{r}");
}

#[test]
fn an_extra_file_in_a_published_tree_refuses_the_next_reuse() {
    let w = World::new("extra");
    let src = w.host.source();
    let prep = w.prepare(&src);
    let rev = w.host.revision();
    let pin = prep
        .prepare(&w.pull_authority(), &w.image, "inc-1", rev, limits(), NOW)
        .unwrap();
    let tree = pin.tree().to_path_buf();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(tree.join("smuggled"), b"x").unwrap();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o555)).unwrap();

    let r = prep
        .prepare(&w.pull_authority(), &w.image, "inc-2", rev, limits(), NOW)
        .expect_err("an entry the manifest does not list is refused");
    assert_eq!(r.name(), "tree-integrity", "{r}");
}

// ---- a lying or silent transport is refused ---------------------------------

#[test]
fn a_malformed_digest_never_reaches_the_transport() {
    let w = World::new("malformed");
    let src = w.host.source();
    for bad in [
        "sha256:nothex",
        "blobs/sha256/aaaa",
        &format!("sha256:{}", "A".repeat(64)),
        &format!("../{}", w.image.digest),
    ] {
        let image = ImageRef {
            repository: REPO.into(),
            digest: bad.to_string(),
        };
        let r = w
            .prepare(&src)
            .prepare(
                &w.pull_authority(),
                &image,
                "inc-1",
                w.host.revision(),
                limits(),
                NOW,
            )
            .expect_err("a malformed digest is refused by name");
        assert_eq!(r.name(), "malformed-digest", "{bad}: {r}");
    }
    assert_eq!(
        w.host.calls(),
        0,
        "no malformed digest may reach the socket"
    );
    assert_eq!(w.count("trees"), 0);
}

#[test]
fn a_descriptor_for_another_digest_is_refused_and_nothing_is_published() {
    let w = World::new("lying-digest");
    let src = w.host.source();
    w.host.with(|s| s.wrong_digest = true);
    let r = w
        .prepare(&src)
        .prepare(
            &w.pull_authority(),
            &w.image,
            "inc-1",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("an answer for another digest is not an answer");
    assert_eq!(source_refusal(&r).name(), "source-error", "{r}");
    assert_eq!(
        source_refusal(&r),
        SourceRefusal::Other("descriptor-digest-mismatch".into())
    );
    assert_eq!(w.count("trees"), 0);
    assert_eq!(w.count("pins"), 0);
    assert_eq!(w.count("staging"), 0);
}

#[test]
fn content_that_does_not_hash_to_the_digest_is_refused() {
    let w = World::new("lying-bytes");
    let src = w.host.source();
    // The host serves another layer's bytes under the granted digest, and
    // skips its own verification. The cache hashes what it reads.
    w.host.with(|s| {
        s.lie
            .insert(w.image.digest.clone(), layer_bytes(b"substituted"));
    });
    let r = w
        .prepare(&src)
        .prepare(
            &w.pull_authority(),
            &w.image,
            "inc-1",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("bytes that do not hash to the digest are refused");
    assert_eq!(r.name(), "blob-digest-mismatch", "{r}");
    assert_eq!(w.count("trees"), 0);
    assert_eq!(w.count("staging"), 0);
}

#[test]
fn a_described_answer_without_a_passed_descriptor_is_refused() {
    let w = World::new("no-fd");
    let src = w.host.source();
    w.host.with(|s| s.omit_fd = true);
    let r = w
        .prepare(&src)
        .prepare(
            &w.pull_authority(),
            &w.image,
            "inc-1",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("an answer with no descriptor is not permission");
    assert_eq!(
        source_refusal(&r),
        SourceRefusal::Other("no-descriptor-passed".into()),
        "{r}"
    );
    assert_eq!(w.count("trees"), 0);
}

#[test]
fn an_answer_naming_a_path_fastenv_did_not_ask_for_is_refused() {
    let w = World::new("warm-root");
    let src = w.host.source();
    w.host.with(|s| s.offer_warm_root = true);
    let r = w
        .prepare(&src)
        .prepare(
            &w.pull_authority(),
            &w.image,
            "inc-1",
            w.host.revision(),
            limits(),
            NOW,
        )
        .expect_err("fastenv asked for no warm root, so an answer naming one is refused");
    assert_eq!(
        source_refusal(&r),
        SourceRefusal::Other("unsolicited-warm-root".into()),
        "{r}"
    );
    assert_eq!(w.count("trees"), 0);
}

#[test]
fn a_caller_principal_the_kernel_does_not_confirm_is_refused_by_the_host() {
    let w = World::new("principal");
    // A hand-built request that claims another uid than this process's. The
    // honest path never sends one; this is the positive control that the
    // host's SO_PEERCRED binding is load-bearing.
    let authority = w.pull_authority();
    let grant = w.registry.grant_for(&authority, NOW).unwrap();
    let mut req = serde_json::to_value(WireRequest {
        protocol: PROTOCOL,
        kind: REGISTRY_DESCRIBE_KIND.into(),
        repository: REPO.into(),
        descriptor_kind: DESCRIPTOR_KIND_BLOB.into(),
        digest: w.image.digest.clone(),
        policy_revision: w.host.revision(),
        warm_root: None,
        grant: WireGrant {
            id: grant.id.clone(),
            repositories: grant.repositories.clone(),
            expires_at: grant.expires_at,
            offline_until: None,
            warm_roots: BTreeSet::new(),
            principal: Some(grant.principal.clone()),
        },
        caller_principal: Some(grant.principal.clone()),
        defeat_bypass_reachability: false,
        defeat_trust_caller_principal: false,
    })
    .unwrap();
    req["caller_principal"] = json!(format!("uid:{}", uid().wrapping_add(1)));

    let mut stream =
        fastenv::registry_source::connect(&w.dir.path().join("describe.sock")).unwrap();
    fastenv::registry_source::send_frame(&stream, &serde_json::to_vec(&req).unwrap()).unwrap();
    let (bytes, file) = fastenv::registry_source::recv_frame(&mut stream).unwrap();
    assert!(file.is_none(), "a refusal passes no descriptor");
    let answer: WireResponse = serde_json::from_slice(&bytes).unwrap();
    match answer {
        WireResponse::Refused { reason } => assert!(
            reason.contains("principal"),
            "expected a principal refusal, got {reason}"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// ---- bounded extraction, over the live transport ----------------------------

#[test]
fn a_layer_over_a_bound_is_refused_and_nothing_is_published() {
    let w = World::new("bounds");
    let src = w.host.source();
    let big = layer_bytes(&vec![b'x'; 64 * 1024]);
    let digest = w.host.serve(REPO, &big);
    let image = ImageRef {
        repository: REPO.into(),
        digest: digest.clone(),
    };
    // The token must grant the digest, so the refusal below is the bound and
    // not the grant.
    let gate = Gate::new(w.dir.path(), &[&digest]);
    let authority = gate.authority("prepare", &image);
    let registry = RegistryAuthority::new();
    registry
        .enroll(RegistryEnrollment::workload(&authority, &[REPO]).unwrap())
        .unwrap();
    let prep = Preparation::new(&w.cache, &src, &registry);

    for (tag, lim) in [
        (
            "bytes",
            ExpansionLimits {
                max_bytes: 1024,
                ..limits()
            },
        ),
        (
            "files",
            ExpansionLimits {
                max_files: 1,
                ..limits()
            },
        ),
        (
            "time",
            ExpansionLimits {
                max_time: Duration::ZERO,
                ..limits()
            },
        ),
    ] {
        let r = prep
            .prepare(&authority, &image, "inc-1", w.host.revision(), lim, NOW)
            .unwrap_err();
        assert_eq!(r.name(), "expansion-exceeded", "the {tag} bound: {r}");
        assert_eq!(w.count("trees"), 0, "the {tag} bound published a tree");
        assert_eq!(w.count("staging"), 0, "the {tag} bound left a staging dir");
        assert_eq!(w.count("pins"), 0, "the {tag} bound left a pin");
    }
}

// ---- defeat runs ------------------------------------------------------------

/// What the cache's source used to be: a fixture that answers from its own
/// state and never re-checks the registry. It stands in for the pre-feature
/// `FixtureSource` so the defeat run below can show what it admits.
struct FixtureSource {
    blobs: PathBuf,
    calls: AtomicU64,
}

impl DescriptorSource for FixtureSource {
    type Grant = RegistryGrant;
    fn describe(
        &self,
        _grant: &RegistryGrant,
        req: &SourceRequest<'_>,
        _now: u64,
    ) -> Result<Described, SourceRefusal> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let hex = req.digest.trim_start_matches("sha256:");
        let path = self.blobs.join(hex);
        let bytes = fs::read(&path).map_err(|_| SourceRefusal::NotFound)?;
        Ok(Described {
            digest: req.digest.to_string(),
            size: bytes.len() as u64,
            file: File::open(&path).unwrap(),
        })
    }
}

#[test]
fn defeat_run_a_fixture_source_serves_a_warm_layer_the_live_source_refuses() {
    let w = World::new("defeat-fixture");
    let live = w.host.source();
    let prep = w.prepare(&live);
    let rev = w.host.revision();
    let authority = w.pull_authority();
    let pin = prep
        .prepare(&authority, &w.image, "inc-1", rev, limits(), NOW)
        .unwrap();
    assert!(pin.tree().is_dir(), "the cache is warm");

    // The registry withdraws the repository's reach.
    w.host.withdraw(REPO, &w.image.digest);
    let current = w.host.revision();
    let grant = w.registry.grant_for(&authority, NOW).unwrap();

    // Defeated: the fixture source answers from its own store, so the warm
    // layer is launched again with no current authorization at all.
    let fixture = FixtureSource {
        blobs: w.host.blobs.clone(),
        calls: AtomicU64::new(0),
    };
    let admitted = w
        .cache
        .launch(
            &fixture,
            &grant,
            &fastenv::layer_cache::LaunchRequest {
                principal: PRINCIPAL,
                holder: "defeated",
                repository: REPO,
                digest: &w.image.digest,
                policy_revision: current,
                limits: limits(),
            },
            NOW,
        )
        .expect("the defeat run: a fixture source admits the unauthorized warm reuse");
    assert_eq!(admitted.tree(), pin.tree());
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
    w.cache.release(&admitted).unwrap();

    // Undefeated: the live source asks the registry and the same warm reuse
    // is refused. The live unauthorized-cache case fails.
    let r = prep
        .prepare(&authority, &w.image, "inc-2", current, limits(), NOW)
        .expect_err("the live source refuses the unauthorized warm reuse");
    assert_eq!(source_refusal(&r).name(), "not-found", "{r}");
}

#[test]
fn defeat_run_bypassing_current_authorization_admits_a_withdrawn_repository() {
    let w = World::new("defeat-bypass");
    let honest = w.host.source();
    let rev = w.host.revision();
    let authority = w.pull_authority();
    let pin = w
        .prepare(&honest)
        .prepare(&authority, &w.image, "inc-1", rev, limits(), NOW)
        .unwrap();
    w.cache.release(&pin).unwrap();

    // The registry withdraws the repository's reach for this digest.
    w.host.withdraw(REPO, &w.image.digest);
    let current = w.host.revision();

    // Undefeated: refused by the registry, warm tree and all.
    let r = w
        .prepare(&honest)
        .prepare(&authority, &w.image, "inc-2", current, limits(), NOW)
        .expect_err("the current policy refuses the warm reuse");
    assert_eq!(source_refusal(&r).name(), "not-found", "{r}");

    // Defeated: with the per-call repository, digest and policy checks off and
    // the host's reachability check bypassed, the warm layer is served again.
    let mut defeated = w.host.source();
    defeated.defeat = SourceDefeat::BypassCurrentAuthorization;
    let served = w
        .prepare(&defeated)
        .prepare(&authority, &w.image, "inc-3", current, limits(), NOW)
        .expect("the defeat run: bypassing current authorization admits it");
    assert_eq!(served.tree(), pin.tree());
    let seen = w.host.with(|s| s.seen.last().cloned().unwrap());
    assert_eq!(seen["defeat_bypass_reachability"], json!(true));
    w.cache.release(&served).unwrap();
}

// ---- the installed transport ------------------------------------------------

#[test]
fn the_installed_registry_transport_serves_a_pull_and_a_launch_or_names_its_skip() {
    let socket = std::env::var_os("FASTENV_REGISTRY_SOCKET").map(PathBuf::from);
    let repository = std::env::var("FASTENV_REGISTRY_REPOSITORY").ok();
    let digest = std::env::var("FASTENV_REGISTRY_DIGEST").ok();
    let (Some(socket), Some(repository), Some(digest)) = (socket, repository, digest) else {
        record_skip(
            "registry_live_source",
            "the installed authorized registry transport was not named: set \
             FASTENV_REGISTRY_SOCKET to a local daemon that answers \
             registry_describe (ctl 0.15.0 flowd with an oci_registry: section), \
             FASTENV_REGISTRY_REPOSITORY and FASTENV_REGISTRY_DIGEST to a layer \
             it serves",
        );
        return;
    };
    assert!(
        socket.exists(),
        "FASTENV_REGISTRY_SOCKET names {} and nothing is there",
        socket.display()
    );
    let dir = tmp("installed");
    let cache = LayerCache::open(dir.path().join("cache")).unwrap();
    let image = ImageRef {
        repository: repository.clone(),
        digest: digest.clone(),
    };
    assert!(
        image.digest_is_valid(),
        "FASTENV_REGISTRY_DIGEST must be sha256:<64 hex>, got {digest}"
    );
    let gate = Gate::new(dir.path(), &[&digest]);
    let authority = gate.authority("prepare", &image);
    let registry = RegistryAuthority::new();
    registry
        .enroll(RegistryEnrollment::workload(&authority, &[&repository]).unwrap())
        .unwrap();
    let source = LiveRegistrySource::new(UnixDescriptorTransport::at(&socket));
    let prep = Preparation::new(&cache, &source, &registry);
    let revision: u64 = std::env::var("FASTENV_REGISTRY_POLICY_REVISION")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // The gate's grant is derived from its own fake clock, so point the
    // registry grant at real time for the installed daemon.
    let mut real = authority.clone();
    real.expires_ms = (now + 600) * 1000;
    let pin = prep
        .prepare(&real, &image, "installed-1", revision, limits(), now)
        .unwrap_or_else(|e| {
            panic!("the installed transport refused the pull: {e}; a refusal of a required capability is not a pass")
        });
    assert_eq!(pin.digest(), digest);
    assert!(pin.tree().is_dir());
    // The warm hit asks the installed transport again.
    let before = source.calls();
    prep.recheck(&real, &image, &pin, revision, now)
        .expect("the installed transport authorizes the re-check");
    assert_eq!(source.calls(), before + 1);
    prep.release(&pin).unwrap();
}

#[test]
fn every_test_that_can_skip_is_declared() {
    let tsv = std::fs::read_to_string(
        &*format!(
            "{}{}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap(),
            "/../../ci/skips.tsv"
        )
        .leak(),
    )
    .expect("ci/skips.tsv is in the checkout");
    for t in CAN_SKIP {
        assert!(
            skip_is_declared(&tsv, &format!("registry_live_source::{t}")),
            "{t} can skip and ci/skips.tsv does not declare it with a reason"
        );
    }
    let source = std::fs::read_to_string(
        &*format!(
            "{}{}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap(),
            "/tests/registry_live_source.rs"
        )
        .leak(),
    )
    .expect("this file is in the checkout");
    for t in CAN_SKIP {
        assert!(
            source.contains(&format!("fn {t}()")),
            "{t} is declared as able to skip and is not a test of this file"
        );
    }
}
