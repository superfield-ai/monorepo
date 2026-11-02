//! The per-run proxy server (`docs/technical/ci-docker-proxy.md`, "Design").
//!
//! One unix socket per run, in a directory only flowd's uid can enter (the
//! job runs as that uid in ctl's per-user profile). Each connection is
//! checked with `SO_PEERCRED` and serves one request. Requests are matched
//! against the endpoint allowlist; everything else is refused by name.
//! Creates go through the create policy, binds through the leaf-per-bind
//! binder, references through ownership resolution, and every internal
//! network through `verify_isolated`.

use super::binds::{rewrite_bind_sources, Binder};
use super::create_policy::{check_container_create, check_network_create, check_volume_create};
use super::engine::{encode, Engine};
use super::http::{encode_query, forward_raw, read_request, respond, Request};
use super::ownership::{self, Kind};
use super::run_network::{startup_check, verify_isolated};
use super::{Refusal, RunReport, RunScope, LABEL_RUN};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Most connections the proxy holds open at once. A connection past this is
/// answered 503 and closed without a thread.
pub const MAX_CONNECTIONS: usize = 128;

/// The count of open connections. [`ConnSlots::try_acquire`] takes a slot
/// atomically and refuses once `cap` are held. The slot is returned when the
/// guard drops, panic or not.
#[derive(Clone)]
pub(crate) struct ConnSlots {
    open: Arc<AtomicUsize>,
    cap: usize,
}

pub(crate) struct ConnSlot(Arc<AtomicUsize>);

impl Drop for ConnSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ConnSlots {
    pub(crate) fn new(cap: usize) -> Self {
        ConnSlots {
            open: Arc::new(AtomicUsize::new(0)),
            cap,
        }
    }

    pub(crate) fn try_acquire(&self) -> Option<ConnSlot> {
        let mut cur = self.open.load(Ordering::SeqCst);
        loop {
            if cur >= self.cap {
                return None;
            }
            match self
                .open
                .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Some(ConnSlot(self.open.clone())),
                Err(now) => cur = now,
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

/// The oldest Engine API version a job may speak.
pub const MIN_API: (u32, u32) = (1, 41);

/// Live objects per run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quotas {
    pub containers: usize,
    pub volumes: usize,
    pub networks: usize,
}

impl Default for Quotas {
    fn default() -> Self {
        Quotas {
            containers: 32,
            volumes: 16,
            networks: 8,
        }
    }
}

/// What flowd hands the proxy for one run.
pub struct ProxyConfig {
    /// `<run_root>/<run-id>`: holds the socket directory, `binds/` and the
    /// ledgers.
    pub run_dir: PathBuf,
    pub scope: RunScope,
    /// The job's own uid: the only peer the socket serves.
    pub job_uid: u32,
    /// The job's view of its `TMPDIR` (`/workspace/.forge-tmp`); bind
    /// sources under it are translated to `scope.bind_root`.
    pub job_tmpdir: PathBuf,
    pub quotas: Quotas,
    pub engine: Engine,
    /// `<binds_root>/<run-id>`: where bound directories are moved. It must
    /// be on the same filesystem as the job's workspace, with every ancestor
    /// 0755 or stricter and owned by flowd or root (node config
    /// `docker_api.binds_root`). `None`: every bind is refused by name.
    pub binds_dir: Option<PathBuf>,
    /// The run's egress relay container, when the job holds the `network`
    /// grant ([`super::egress_relay`]). Every network the job creates is
    /// connected to it, so the children on it reach the job's egress proxy
    /// and nothing else.
    pub egress_relay: Option<String>,
    /// Tests only: where the binder's ancestry check stops.
    #[cfg(test)]
    pub ancestry_stop: Option<PathBuf>,
    /// Tests only: drop the isolated gateway option before forwarding a
    /// network create, as a daemon older than docker 28 silently does.
    #[cfg(test)]
    pub strip_isolation: bool,
}

/// The socket's path under a run directory.
pub fn socket_path(run_dir: &Path) -> PathBuf {
    run_dir.join("docker-api").join("docker-api.sock")
}

#[derive(Default)]
struct Counts {
    containers: usize,
    volumes: usize,
    networks: usize,
}

struct Inner {
    scope: RunScope,
    binder: Option<Binder>,
    /// Container id to the bind sources (host paths) it holds.
    container_binds: BTreeMap<String, Vec<PathBuf>>,
    started: BTreeSet<String>,
    counts: Counts,
    report: RunReport,
    /// Set by teardown. Once true, no create reserves a slot and no
    /// mutating request registers.
    closed: bool,
    /// Mutating requests past parsing and not yet answered.
    inflight: usize,
    /// Every accepted connection, so teardown can close them.
    conns: BTreeMap<u64, UnixStream>,
}

struct Shared {
    #[cfg(test)]
    strip_isolation: bool,
    cfg_quotas: Quotas,
    job_uid: u32,
    job_tmpdir: PathBuf,
    egress_relay: Option<String>,
    engine: Engine,
    log: PathBuf,
    max_api: (u32, u32),
    inner: Mutex<Inner>,
    /// Signalled when a handler finishes. Pairs with `inner`.
    drained: Condvar,
    next_conn: AtomicU64,
}

/// Longest teardown waits for handlers to finish before the final scan.
pub const DRAIN_BOUND: Duration = Duration::from_secs(10);

/// A mutating request that is past parsing. Teardown drains these.
struct InFlight<'a>(&'a Shared);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.inflight = inner.inflight.saturating_sub(1);
        drop(inner);
        self.0.drained.notify_all();
    }
}

/// An accepted connection's entry in the registry. Dropped when its handler
/// ends, panic or not.
struct ConnEntry {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for ConnEntry {
    fn drop(&mut self) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.conns.remove(&self.id);
        drop(inner);
        self.shared.drained.notify_all();
    }
}

/// A quota slot taken under the lock before any Engine call. Dropping it
/// without [`Reservation::commit`] gives the slot back, so every error and
/// non-201 reply releases it.
struct Reservation<'a> {
    shared: &'a Shared,
    kind: Kind,
    committed: bool,
}

impl Reservation<'_> {
    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let c = match self.kind {
            Kind::Container => &mut inner.counts.containers,
            Kind::Volume => &mut inner.counts.volumes,
            Kind::Network => &mut inner.counts.networks,
        };
        *c = c.saturating_sub(1);
    }
}

fn closing() -> Refusal {
    refusal(
        "closing",
        "this request",
        "the run is ending; the proxy admits no new mutating request",
    )
}

impl Shared {
    /// Register a mutating request, unless teardown has closed admission.
    fn enter(&self) -> Result<InFlight<'_>, Refusal> {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return Err(closing());
        }
        inner.inflight += 1;
        Ok(InFlight(self))
    }

    /// Take a quota slot under the same lock that reads the count.
    fn reserve(
        &self,
        kind: Kind,
        what: &'static str,
        cap: usize,
    ) -> Result<(Reservation<'_>, RunScope), Refusal> {
        let mut inner = self.inner.lock().unwrap();
        if inner.closed {
            return Err(closing());
        }
        let used = match kind {
            Kind::Container => inner.counts.containers,
            Kind::Volume => inner.counts.volumes,
            Kind::Network => inner.counts.networks,
        };
        quota(self, what, used, cap)?;
        match kind {
            Kind::Container => inner.counts.containers += 1,
            Kind::Volume => inner.counts.volumes += 1,
            Kind::Network => inner.counts.networks += 1,
        }
        let scope = inner.scope.clone();
        Ok((
            Reservation {
                shared: self,
                kind,
                committed: false,
            },
            scope,
        ))
    }
}

/// A running proxy. [`Proxy::teardown`] ends it.
pub struct Proxy {
    shared: Arc<Shared>,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

/// Hand `path` to the job's uid when flowd runs as root and the job as
/// another uid (a separate-uid install, or ctl's own CI handing the job to
/// the workspace owner). A bind mount relaxes no permission check, so a
/// `0600` path root owns is one the job can never open. Not best effort as
/// root: a job that cannot reach its socket or TMPDIR is refused here, by
/// name, rather than started. Any other flowd cannot change an owner
/// (`CAP_CHOWN`), and the socket's peer check refuses every uid but the job's.
pub(crate) fn give_to_job(path: &Path, job_uid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } != 0
        || std::fs::symlink_metadata(path).is_ok_and(|m| m.uid() == job_uid)
    {
        return Ok(());
    }
    std::os::unix::fs::lchown(path, Some(job_uid), None).map_err(|e| {
        format!(
            "docker proxy refuses to start: cannot give {} to the job's uid {job_uid}: {e}",
            path.display()
        )
    })
}

fn parse_api(v: &str) -> Option<(u32, u32)> {
    let (a, b) = v.split_once('.')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

impl Proxy {
    /// Check the daemon, make the socket, start serving.
    pub fn start(cfg: ProxyConfig) -> Result<Proxy, String> {
        startup_check(&cfg.engine)?;
        let max_api = cfg
            .engine
            .request("GET", "/version", None)
            .and_then(|r| r.json())
            .ok()
            .and_then(|v| parse_api(v["ApiVersion"].as_str()?))
            .ok_or("docker proxy refuses to start: cannot read the daemon's API version")?;
        let dir = cfg.run_dir.join("docker-api");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let socket = socket_path(&cfg.run_dir);
        let _ = std::fs::remove_file(&socket);
        let listener = forge_uds::bind(&socket)
            .map_err(|e| format!("cannot bind {}: {e}", socket.display()))?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
        give_to_job(&socket, cfg.job_uid)?;
        let tmpdir_root = cfg.scope.bind_root.clone();
        let binder = match &cfg.binds_dir {
            None => None,
            Some(dir) => {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| e.to_string())?;
                #[cfg(test)]
                let b = match &cfg.ancestry_stop {
                    Some(stop) => Binder::open_until(dir, &tmpdir_root, cfg.job_uid, stop),
                    None => Binder::open(dir, &tmpdir_root, cfg.job_uid),
                }?;
                #[cfg(not(test))]
                let b = Binder::open(dir, &tmpdir_root, cfg.job_uid)?;
                Some(b)
            }
        };
        let shared = Arc::new(Shared {
            #[cfg(test)]
            strip_isolation: cfg.strip_isolation,
            cfg_quotas: cfg.quotas,
            job_uid: cfg.job_uid,
            job_tmpdir: cfg.job_tmpdir,
            egress_relay: cfg.egress_relay,
            engine: cfg.engine,
            log: cfg.run_dir.join("docker-api.log"),
            max_api,
            inner: Mutex::new(Inner {
                scope: cfg.scope,
                binder,
                container_binds: BTreeMap::new(),
                started: BTreeSet::new(),
                counts: Counts::default(),
                report: RunReport::default(),
                closed: false,
                inflight: 0,
                conns: BTreeMap::new(),
            }),
            drained: Condvar::new(),
            next_conn: AtomicU64::new(0),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let shared = shared.clone();
            let stop = stop.clone();
            let slots = ConnSlots::new(MAX_CONNECTIONS);
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut conn) = conn else { continue };
                    let Some(slot) = slots.try_acquire() else {
                        log_refusal(
                            &shared,
                            &format!(
                                "docker proxy refused a connection: {MAX_CONNECTIONS} are already open"
                            ),
                        );
                        let _ = conn.set_write_timeout(Some(std::time::Duration::from_secs(1)));
                        respond(
                            &mut conn,
                            503,
                            &json!({ "message": "too many open connections" }),
                        );
                        continue;
                    };
                    let shared = shared.clone();
                    // Registered before the thread starts, so teardown, which
                    // joins this loop first, sees every handler.
                    let id = shared.next_conn.fetch_add(1, Ordering::SeqCst);
                    let Ok(copy) = conn.try_clone() else {
                        continue;
                    };
                    shared.inner.lock().unwrap().conns.insert(id, copy);
                    let entry = ConnEntry {
                        shared: shared.clone(),
                        id,
                    };
                    std::thread::spawn(move || {
                        let _slot = slot;
                        let _entry = entry;
                        serve(&shared, conn)
                    });
                }
            })
        };
        Ok(Proxy {
            shared,
            socket,
            stop,
            accept: Some(accept),
        })
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// A snapshot of the run's report so far.
    pub fn report(&self) -> RunReport {
        self.shared.inner.lock().unwrap().report.clone()
    }

    /// Stop serving and remove everything the run created: containers,
    /// then networks, then volumes, by the run label; then return every
    /// bound directory. What survives is named in the report.
    pub fn teardown(self) -> RunReport {
        self.teardown_within(DRAIN_BOUND)
    }

    /// [`Proxy::teardown`] with an explicit bound on the handler drain.
    /// Order: stop accepting, close admission, close accepted connections,
    /// drain handlers (at most `bound`), then the final object scan. A
    /// handler still running after `bound` is named in the report.
    pub fn teardown_within(mut self, bound: Duration) -> RunReport {
        self.stop.store(true, Ordering::SeqCst);
        let _ = forge_uds::connect(&self.socket);
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.socket);
        let shared = self.shared.clone();
        let mut inner = shared.inner.lock().unwrap();
        inner.closed = true;
        for conn in inner.conns.values() {
            let _ = conn.shutdown(std::net::Shutdown::Both);
        }
        let deadline = Instant::now() + bound;
        while inner.inflight > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            inner = shared
                .drained
                .wait_timeout(inner, deadline - now)
                .unwrap()
                .0;
        }
        if inner.inflight > 0 {
            let line = format!(
                "handlers still running after {} ms: {} mutating; objects they create later are not removed",
                bound.as_millis(),
                inner.inflight
            );
            inner.report.leaked.push(line);
        }
        let run = inner.scope.run_id.clone();
        let leaked = remove_run_objects(&shared.engine, &format!("{LABEL_RUN}={run}"));
        inner.report.leaked.extend(leaked);
        let sources: Vec<PathBuf> = inner.container_binds.values().flatten().cloned().collect();
        inner.container_binds.clear();
        for src in sources {
            let result = match inner.binder.as_mut() {
                Some(b) => release_all(b, &src),
                None => Ok(()),
            };
            if let Err(e) = result {
                inner.report.bind_problems.push(e);
            }
        }
        inner.report.clone()
    }
}

/// Release every user of `src`.
fn release_all(binder: &mut Binder, src: &Path) -> Result<(), String> {
    binder.release(src)
}

/// Remove every container, network and volume carrying `label` (`k=v`).
/// Returns what could not be removed.
pub fn remove_run_objects(engine: &Engine, label: &str) -> Vec<String> {
    let filters = encode(&json!({ "label": [label] }).to_string());
    let mut leaked = Vec::new();
    let list = |path: String| -> Vec<Value> {
        engine
            .request("GET", &path, None)
            .ok()
            .filter(|r| r.status == 200)
            .and_then(|r| r.json().ok())
            .map(|v| match v {
                Value::Array(a) => a,
                Value::Object(mut o) => match o.remove("Volumes") {
                    Some(Value::Array(a)) => a,
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            })
            .unwrap_or_default()
    };
    for c in list(format!("/containers/json?all=1&filters={filters}")) {
        let id = c["Id"].as_str().unwrap_or_default();
        // 409 is a removal already in progress (an auto-removed child, or
        // a concurrent teardown): wait for it rather than call it leaked.
        let mut ok = false;
        for _ in 0..25 {
            let status = engine
                .request(
                    "DELETE",
                    &format!("/containers/{}?force=1&v=1", encode(id)),
                    None,
                )
                .map(|r| r.status)
                .unwrap_or(0);
            if status == 204 || status == 404 {
                ok = true;
                break;
            }
            if status != 409 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if !ok {
            leaked.push(format!("container {id}"));
        }
    }
    for n in list(format!("/networks?filters={filters}")) {
        let id = n["Id"].as_str().unwrap_or_default();
        let ok = engine
            .request("DELETE", &format!("/networks/{}", encode(id)), None)
            .is_ok_and(|r| r.status == 204 || r.status == 404);
        if !ok {
            leaked.push(format!("network {id}"));
        }
    }
    for v in list(format!("/volumes?filters={filters}")) {
        let name = v["Name"].as_str().unwrap_or_default();
        let ok = engine
            .request(
                "DELETE",
                &format!("/volumes/{}?force=1", encode(name)),
                None,
            )
            .is_ok_and(|r| r.status == 204 || r.status == 404);
        if !ok {
            leaked.push(format!("volume {name}"));
        }
    }
    leaked
}

/// flowd reconcile: remove every proxy object of this flowd instance whose
/// run is not live. A fresh flowd runs nothing, so it removes them all.
/// Another flowd's objects are never touched.
pub fn sweep_orphans(
    engine: &Engine,
    flowd_instance: &str,
    live_runs: &BTreeSet<String>,
) -> Vec<String> {
    let filters = encode(
        &json!({ "label": ["forge.owned=1", format!("{}={flowd_instance}", super::LABEL_FLOWD)] })
            .to_string(),
    );
    let mut runs = BTreeSet::new();
    for path in [
        format!("/containers/json?all=1&filters={filters}"),
        format!("/networks?filters={filters}"),
        format!("/volumes?filters={filters}"),
    ] {
        let Some(v) = engine
            .request("GET", &path, None)
            .ok()
            .filter(|r| r.status == 200)
            .and_then(|r| r.json().ok())
        else {
            continue;
        };
        let items = match v {
            Value::Array(a) => a,
            Value::Object(o) => o
                .get("Volumes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        for item in items {
            if let Some(run) = item
                .pointer(&format!("/Labels/{LABEL_RUN}"))
                .and_then(Value::as_str)
            {
                if !live_runs.contains(run) {
                    runs.insert(run.to_string());
                }
            }
        }
    }
    runs.iter()
        .flat_map(|run| remove_run_objects(engine, &format!("{LABEL_RUN}={run}")))
        .collect()
}

fn log_refusal(shared: &Shared, line: &str) {
    eprintln!("{line}");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&shared.log)
    {
        let _ = writeln!(f, "{line}");
    }
}

fn refuse(shared: &Shared, conn: &mut UnixStream, req: &Request, r: &Refusal) {
    let run = shared.inner.lock().unwrap().scope.run_id.clone();
    log_refusal(
        shared,
        &format!(
            "docker proxy refused {} {}: {} ({}) (run {run})",
            req.method, req.path, r.why, r.rule
        ),
    );
    shared.inner.lock().unwrap().report.refused += 1;
    respond(conn, 403, &json!({ "message": r.to_string() }));
}

fn refusal(rule: &'static str, what: impl Into<String>, why: impl Into<String>) -> Refusal {
    Refusal {
        rule,
        what: what.into(),
        why: why.into(),
    }
}

fn not_found(conn: &mut UnixStream, kind: &str, reference: &str) {
    respond(
        conn,
        404,
        &json!({ "message": format!("No such {kind}: {reference}") }),
    );
}

/// Serve one connection.
fn serve(shared: &Shared, mut conn: UnixStream) {
    let peer = crate::peercred::peer_cred(&conn);
    if peer.as_ref().map(|p| p.uid).ok() != Some(shared.job_uid) {
        log_refusal(
            shared,
            &format!(
                "docker proxy refused a connection from uid {:?}: only uid {} is served",
                peer.map(|p| p.uid).ok(),
                shared.job_uid
            ),
        );
        return;
    }
    let req = match read_request(&mut conn) {
        Ok(r) => r,
        Err(why) => {
            let r = refusal("http", "the request", why);
            log_refusal(
                shared,
                &format!("docker proxy refused a request: {}", r.why),
            );
            respond(&mut conn, 400, &json!({ "message": r.to_string() }));
            return;
        }
    };
    // The read deadline covered the request only. A hijacked attach stream
    // that follows is as long-lived as the container's output. The option is
    // shared with the clone the stream copy uses.
    let _ = conn.set_read_timeout(None);
    shared.inner.lock().unwrap().report.requests += 1;
    // A wait or an attach lasts as long as its container, which teardown
    // itself ends by removing it, so teardown cannot drain them first. Every
    // other mutating request is quick and is drained.
    let long_lived = req.path.ends_with("/wait") || req.path.ends_with("/attach");
    let _inflight = if matches!(req.method.as_str(), "GET" | "HEAD") || long_lived {
        None
    } else {
        match shared.enter() {
            Ok(g) => Some(g),
            Err(r) => {
                refuse(shared, &mut conn, &req, &r);
                return;
            }
        }
    };
    if let Err(r) = route(shared, &mut conn, &req) {
        refuse(shared, &mut conn, &req, &r);
    }
}

/// Split the version prefix off and check it.
fn split_version(shared: &Shared, path: &str) -> Result<(String, String), Refusal> {
    let Some(rest) = path.strip_prefix("/v") else {
        return Ok((String::new(), path.to_string()));
    };
    let (ver, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let Some(v) = parse_api(ver) else {
        return Ok((String::new(), path.to_string()));
    };
    if v < MIN_API || v > shared.max_api {
        return Err(refusal(
            "api-version",
            format!("API version {ver}"),
            format!(
                "it is outside {}.{} to {}.{}",
                MIN_API.0, MIN_API.1, shared.max_api.0, shared.max_api.1
            ),
        ));
    }
    Ok((format!("/v{ver}"), format!("/{tail}")))
}

fn check_query(req: &Request, allowed: &[&str]) -> Result<(), Refusal> {
    for (k, _) in &req.query {
        if !allowed.contains(&k.as_str()) {
            return Err(refusal(
                "query",
                format!("query key '{k}' on {} {}", req.method, req.path),
                "it is not on this endpoint's allowlist",
            ));
        }
    }
    Ok(())
}

fn body_json(req: &Request) -> Result<Value, Refusal> {
    if req.body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&req.body)
        .map_err(|e| refusal("body", "the request body", format!("it is not JSON: {e}")))
}

fn translate_sources(body: &mut Value, job_tmpdir: &Path, host_tmpdir: &Path) {
    let map = |src: &str| -> Option<String> {
        let rest = Path::new(src).strip_prefix(job_tmpdir).ok()?;
        Some(host_tmpdir.join(rest).display().to_string())
    };
    let host = &mut body["HostConfig"];
    if let Some(binds) = host.get_mut("Binds").and_then(Value::as_array_mut) {
        for b in binds.iter_mut() {
            let Some(spec) = b.as_str() else { continue };
            let (src, rest) = spec.split_once(':').unwrap_or((spec, ""));
            if let Some(h) = map(src) {
                *b = Value::String(format!("{h}:{rest}"));
            }
        }
    }
    if let Some(mounts) = host.get_mut("Mounts").and_then(Value::as_array_mut) {
        for m in mounts.iter_mut() {
            if m["Type"] == "bind" {
                if let Some(h) = m["Source"].as_str().and_then(map) {
                    m["Source"] = Value::String(h);
                }
            }
        }
    }
}

fn route(shared: &Shared, conn: &mut UnixStream, req: &Request) -> Result<(), Refusal> {
    let (prefix, path) = split_version(shared, &req.path)?;
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let m = req.method.as_str();
    let sock = shared.engine.socket.clone();
    let raw =
        |conn: &mut UnixStream, method: &str, p: String, body: Option<&[u8]>, hijack: bool| {
            let _ = forward_raw(&sock, conn, method, &format!("{prefix}{p}"), body, hijack);
        };
    match (m, segs.as_slice()) {
        ("GET" | "HEAD", ["_ping"]) => {
            raw(conn, m, "/_ping".into(), None, false);
            Ok(())
        }
        ("GET", ["version"]) => {
            raw(conn, m, "/version".into(), None, false);
            Ok(())
        }
        ("GET", ["info"]) => {
            let v = shared
                .engine
                .request("GET", "/version", None)
                .and_then(|r| r.json())
                .unwrap_or_default();
            respond(
                conn,
                200,
                &json!({
                    "ServerVersion": v["Version"],
                    "OperatingSystem": v["Os"],
                    "OSType": v["Os"],
                    "Architecture": v["Arch"],
                }),
            );
            Ok(())
        }
        ("GET", ["images", name @ .., "json"]) if !name.is_empty() => {
            check_query(req, &[])?;
            let name = name.join("/");
            let scope = shared.inner.lock().unwrap().scope.clone();
            let pinned = scope
                .images
                .get(&name)
                .cloned()
                .or_else(|| scope.images.values().find(|p| **p == name).cloned())
                .ok_or_else(|| {
                    refusal(
                        "unlisted-image",
                        format!("image '{name}'"),
                        "it is not on the node's docker_api image allowlist",
                    )
                })?;
            raw(
                conn,
                m,
                format!("/images/{}/json", encode(&pinned)),
                None,
                false,
            );
            Ok(())
        }
        ("POST", ["containers", "create"]) => create_container(shared, conn, req, &prefix),
        ("GET", ["containers", "json"]) => {
            check_query(req, &["all", "filters", "limit", "size"])?;
            list(shared, conn, req, Kind::Container)
        }
        ("GET", ["volumes"]) => {
            check_query(req, &["filters"])?;
            list(shared, conn, req, Kind::Volume)
        }
        ("GET", ["networks"]) => {
            check_query(req, &["filters"])?;
            list(shared, conn, req, Kind::Network)
        }
        ("POST", ["volumes", "create"]) => create_volume(shared, conn, req),
        ("POST", ["networks", "create"]) => create_network(shared, conn, req),
        ("GET", ["containers", id, "json"]) => {
            check_query(req, &["size"])?;
            by_ref(
                shared,
                conn,
                req,
                Kind::Container,
                id,
                "GET",
                "/json",
                &prefix,
            )
        }
        ("GET", ["containers", id, "logs"]) => {
            check_query(
                req,
                &[
                    "follow",
                    "stdout",
                    "stderr",
                    "since",
                    "until",
                    "timestamps",
                    "tail",
                ],
            )?;
            by_ref(
                shared,
                conn,
                req,
                Kind::Container,
                id,
                "GET",
                "/logs",
                &prefix,
            )
        }
        ("POST", ["containers", id, action @ ("start" | "kill" | "stop" | "attach" | "wait")]) => {
            let allowed: &[&str] = match *action {
                "start" => &["detachKeys"],
                "kill" => &["signal"],
                "stop" => &["t", "signal"],
                "attach" => &["stream", "stdin", "stdout", "stderr", "logs", "detachKeys"],
                _ => &["condition"],
            };
            check_query(req, allowed)?;
            by_ref(
                shared,
                conn,
                req,
                Kind::Container,
                id,
                "POST",
                &format!("/{action}"),
                &prefix,
            )
        }
        ("DELETE", ["containers", id]) => {
            check_query(req, &["force", "v"])?;
            by_ref(
                shared,
                conn,
                req,
                Kind::Container,
                id,
                "DELETE",
                "",
                &prefix,
            )
        }
        ("GET", ["volumes", name]) => {
            by_ref(shared, conn, req, Kind::Volume, name, "GET", "", &prefix)
        }
        ("DELETE", ["volumes", name]) => {
            check_query(req, &["force"])?;
            by_ref(shared, conn, req, Kind::Volume, name, "DELETE", "", &prefix)
        }
        ("GET", ["networks", id]) => {
            check_query(req, &["verbose", "scope"])?;
            by_ref(shared, conn, req, Kind::Network, id, "GET", "", &prefix)
        }
        ("DELETE", ["networks", id]) => {
            by_ref(shared, conn, req, Kind::Network, id, "DELETE", "", &prefix)
        }
        _ => Err(refusal(
            "endpoint",
            format!("{m} {path}"),
            "it is not on the CI allowlist",
        )),
    }
}

fn list(shared: &Shared, conn: &mut UnixStream, req: &Request, kind: Kind) -> Result<(), Refusal> {
    let scope = shared.inner.lock().unwrap().scope.clone();
    let all = matches!(req.query("all"), Some("1" | "true"));
    match ownership::list(&shared.engine, kind, &scope, req.query("filters"), all) {
        Ok(v) => {
            respond(conn, 200, &v);
            Ok(())
        }
        Err(e) => Err(refusal("filters", "the list filters", e)),
    }
}

#[allow(clippy::too_many_arguments)]
fn by_ref(
    shared: &Shared,
    conn: &mut UnixStream,
    req: &Request,
    kind: Kind,
    reference: &str,
    method: &str,
    action: &str,
    prefix: &str,
) -> Result<(), Refusal> {
    let scope = shared.inner.lock().unwrap().scope.clone();
    let noun = match kind {
        Kind::Container => "container",
        Kind::Volume => "volume",
        Kind::Network => "network",
    };
    let Ok(id) = ownership::resolve_owned(&shared.engine, kind, reference, &scope) else {
        not_found(conn, noun, reference);
        return Ok(());
    };
    let collection = match kind {
        Kind::Container => "containers",
        Kind::Volume => "volumes",
        Kind::Network => "networks",
    };
    let path = format!(
        "{prefix}/{collection}/{}{action}{}",
        encode(&id),
        encode_query(&req.query)
    );
    if kind == Kind::Container && action == "/start" {
        let mut inner = shared.inner.lock().unwrap();
        if inner.started.contains(&id) && inner.container_binds.contains_key(&id) {
            drop(inner);
            return Err(refusal(
                "restart-with-binds",
                format!("start of container {reference}"),
                "a container with binds starts once; its binds return to the job when it exits",
            ));
        }
        inner.started.insert(id.clone());
    }
    let sync = (kind == Kind::Container && (action == "/wait" || method == "DELETE"))
        || (kind != Kind::Container && method == "DELETE");
    if sync {
        // Parsed: the bind return (on wait or remove) must happen before
        // the job sees the answer, so it never reads a source still in a
        // leaf. A wait's headers go out at once, because the docker CLI
        // waits for them before it starts the container; its body follows
        // the bind return.
        let is_wait = action == "/wait";
        if let (Kind::Network, "DELETE", Some(relay)) = (kind, method, &shared.egress_relay) {
            super::egress_relay::disconnect(&shared.engine, relay, &id);
        }
        if is_wait {
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
            );
            let _ = conn.flush();
        }
        let r = shared
            .engine
            .request(method, &path, None)
            .map_err(|e| refusal("engine", path.clone(), e))?;
        if r.status < 300 {
            let mut inner = shared.inner.lock().unwrap();
            if kind == Kind::Container {
                let sources = inner.container_binds.remove(&id).unwrap_or_default();
                for src in sources {
                    let result = match inner.binder.as_mut() {
                        Some(b) => b.release(&src),
                        None => Ok(()),
                    };
                    if let Err(e) = result {
                        inner.report.bind_problems.push(e);
                    }
                }
            }
            if method == "DELETE" {
                match kind {
                    Kind::Container => {
                        inner.counts.containers = inner.counts.containers.saturating_sub(1)
                    }
                    Kind::Volume => inner.counts.volumes = inner.counts.volumes.saturating_sub(1),
                    Kind::Network => {
                        inner.counts.networks = inner.counts.networks.saturating_sub(1)
                    }
                }
            }
        }
        if is_wait {
            let _ = conn.write_all(&r.body);
            let _ = conn.shutdown(std::net::Shutdown::Both);
        } else {
            write_engine_response(conn, r.status, &r.body);
        }
        return Ok(());
    }
    let hijack = action == "/attach";
    let _ = forward_raw(&shared.engine.socket, conn, method, &path, None, hijack);
    Ok(())
}

fn write_engine_response(conn: &mut UnixStream, status: u16, body: &[u8]) {
    let _ = write!(
        conn,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = conn.write_all(body);
}

fn quota(shared: &Shared, what: &'static str, used: usize, cap: usize) -> Result<(), Refusal> {
    if used >= cap {
        let _ = shared;
        return Err(refusal(
            what,
            format!("one more {}", what.trim_start_matches("quota-")),
            format!("this run already has {used}, the per-run quota"),
        ));
    }
    Ok(())
}

fn create_container(
    shared: &Shared,
    conn: &mut UnixStream,
    req: &Request,
    prefix: &str,
) -> Result<(), Refusal> {
    check_query(req, &["name", "platform"])?;
    let mut body = body_json(req)?;
    let (mut slot, scope) = shared.reserve(
        Kind::Container,
        "quota-containers",
        shared.cfg_quotas.containers,
    )?;
    translate_sources(&mut body, &shared.job_tmpdir, &scope.bind_root);
    let mut plan = check_container_create(&body, &scope)?;
    let mut leaves = BTreeMap::new();
    let mut bound = Vec::new();
    {
        let mut inner = shared.inner.lock().unwrap();
        if !plan.binds.is_empty() && inner.binder.is_none() {
            return Err(refusal(
                "binds-unconfigured",
                "a bind mount",
                "this node sets no docker_api.binds_root, so no directory can be bound",
            ));
        }
        for b in &plan.binds {
            match inner
                .binder
                .as_mut()
                .expect("checked above")
                .bind(&b.source)
            {
                Ok(leaf) => {
                    leaves.insert(b.source.clone(), leaf);
                    bound.push(b.source.clone());
                }
                Err(r) => {
                    for src in &bound {
                        if let Some(b) = inner.binder.as_mut() {
                            let _ = b.release(src);
                        }
                    }
                    return Err(r);
                }
            }
        }
    }
    rewrite_bind_sources(&mut plan.body, &leaves);
    let path = format!("{prefix}/containers/create{}", encode_query(&req.query));
    let r = shared
        .engine
        .request("POST", &path, Some(&plan.body))
        .map_err(|e| refusal("engine", "create", e))?;
    let mut inner = shared.inner.lock().unwrap();
    if r.status == 201 {
        // The object exists whether or not the id parses: the slot stays.
        slot.commit();
        if let Some(id) = r
            .json()
            .ok()
            .and_then(|v| v["Id"].as_str().map(str::to_string))
        {
            inner.scope.containers.insert(id.clone());
            if let Some(name) = req.query("name") {
                inner.scope.containers.insert(name.to_string());
            }
            inner.container_binds.insert(id, bound);
            inner.report.peak_containers =
                inner.report.peak_containers.max(inner.counts.containers);
        }
    } else {
        for src in &bound {
            if let Some(b) = inner.binder.as_mut() {
                let _ = b.release(src);
            }
        }
    }
    drop(inner);
    write_engine_response(conn, r.status, &r.body);
    Ok(())
}

fn create_volume(shared: &Shared, conn: &mut UnixStream, req: &Request) -> Result<(), Refusal> {
    check_query(req, &[])?;
    let body = body_json(req)?;
    let (mut slot, scope) =
        shared.reserve(Kind::Volume, "quota-volumes", shared.cfg_quotas.volumes)?;
    let checked = check_volume_create(&body, &scope)?;
    let r = shared
        .engine
        .request("POST", "/volumes/create", Some(&checked))
        .map_err(|e| refusal("engine", "volume create", e))?;
    if r.status == 201 {
        let mut inner = shared.inner.lock().unwrap();
        if let Some(name) = r
            .json()
            .ok()
            .and_then(|v| v["Name"].as_str().map(str::to_string))
        {
            inner.scope.volumes.insert(name);
        }
        slot.commit();
        inner.report.peak_volumes = inner.report.peak_volumes.max(inner.counts.volumes);
    }
    write_engine_response(conn, r.status, &r.body);
    Ok(())
}

fn create_network(shared: &Shared, conn: &mut UnixStream, req: &Request) -> Result<(), Refusal> {
    check_query(req, &[])?;
    let body = body_json(req)?;
    let (mut slot, scope) =
        shared.reserve(Kind::Network, "quota-networks", shared.cfg_quotas.networks)?;
    #[allow(unused_mut)]
    let mut checked = check_network_create(&body, &scope)?;
    #[cfg(test)]
    if shared.strip_isolation {
        checked.as_object_mut().map(|o| o.remove("Options"));
    }
    let name = checked["Name"].as_str().unwrap_or_default().to_string();
    let r = shared
        .engine
        .request("POST", "/networks/create", Some(&checked))
        .map_err(|e| refusal("engine", "network create", e))?;
    if r.status == 201 {
        verify_isolated(&shared.engine, &name)
            .map_err(|e| refusal("network-not-isolated", format!("network '{name}'"), e))?;
        if let Some(relay) = &shared.egress_relay {
            if let Err(e) = super::egress_relay::connect(&shared.engine, relay, &name) {
                let _ =
                    shared
                        .engine
                        .request("DELETE", &format!("/networks/{}", encode(&name)), None);
                return Err(refusal("egress-relay", format!("network '{name}'"), e));
            }
        }
        let mut inner = shared.inner.lock().unwrap();
        if let Some(id) = r
            .json()
            .ok()
            .and_then(|v| v["Id"].as_str().map(str::to_string))
        {
            inner.scope.networks.insert(id);
        }
        inner.scope.networks.insert(name.clone());
        slot.commit();
        inner.report.peak_networks = inner.report.peak_networks.max(inner.counts.networks);
    }
    write_engine_response(conn, r.status, &r.body);
    Ok(())
}
