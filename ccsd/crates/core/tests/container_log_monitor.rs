//! The privileged raw-spool leak monitor, driven end to end by real operating
//! system processes (feature `ccsd-container-log-adapter`).
//!
//! Canonical documents:
//!   - `ccsd/docs/adr/0006-monitoring.md` — the source contract, the bounds,
//!     the incident handling and the mandatory-source threshold
//!   - `ccsd/docs/adr/0010-denial-durability-and-fencing.md` — the two denial
//!     outcomes, the latch and the restart rule
//!   - `docs/technical/runtime-architecture/07-credentials-ccsd.md`
//!     ("Audit and log monitoring") and `08-telemetry-anomaly.md`
//!     ("Log capture, detection, and public redaction")
//!
//! What is real here. The workload is a separate operating-system process
//! (`/bin/sh`) that prints planted credential fixtures to a real pipe. The
//! capture that reads that pipe and writes the spool is a second separate
//! process, and the monitor that scans, stores, denies and acknowledges is a
//! third, started from this test binary. Every segment file, the journal, the
//! denial latch and the audit chain are real files written through real
//! `fsync`, and the journal's exclusive lock means only one process holds the
//! store at a time. A monitor told to crash stops dead with `_exit` at a named
//! durable boundary, with nothing flushed and no destructor run, and the next
//! process reconciles from what is on disk.
//!
//! What is a fixture. The capture writer is this file's, because the runtime
//! that writes a real spool is FastEnv's (`fastenv-runtime-log-pipeline`); the
//! adapter reads the layout, it does not write it. The redaction of the public
//! stream is this file's too, for the same reason. The lease is a local session
//! and its "credential" is a synthetic marker string: no provider is involved,
//! so provider revocation stays `Unsupported` here and nothing claims
//! otherwise. This is developer-host (advisory) evidence. It proves no
//! containment, no profile, no wire message and no hardened claim.
//!
//! Defeat runs, at the end of this file:
//!   - `defeat_run_subscribing_to_the_scrubbed_public_stream_loses_the_leak`
//!     points the monitor at the redacted public stream, which is what reusing
//!     an ordinary public log reader would do. Every planted credential is
//!     gone from what it scans, so no incident is stored and the leaking
//!     session is never denied. Undefeated, the source is refused by name.
//!   - `defeat_run_acknowledging_before_durable_incident_storage_loses_the_leak`
//!     acknowledges the cursor before the incidents are durable and then
//!     crashes. The bytes are behind the cursor for good, so the leak is never
//!     found. Undefeated, the same crash keeps the incident and the denial and
//!     re-scans the range.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ccsd_core::log_source::{Defeat, SourceHealth, SpoolSource, PUBLIC_SEGMENT_BASE};
use ccsd_core::monitor::{CrashPoint, Monitor, CRASH_EXIT};
use ccsd_core::policy::{
    Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors, SourceMode,
};
use ccsd_core::runtime::{
    Config as RuntimeConfig, Evidence, LocalState, ProviderStatus, Refusal, Runtime, SessionIds,
    State,
};
use ccsd_scanner::{Detector, Fingerprints};
use zeroize::Zeroizing;

const STORE: [u8; 16] = [9; 16];
/// The planted credential. Every fixture below is this one marker in another
/// shape, so one lease covers them all.
const SECRET: &str = "SYNTHETIC-STATIC-KEY-7f3a91c2d4e6b8a05c1f-do-not-leak";
const FINGERPRINT_KEY: [u8; 32] = [0x5a; 32];
const SOURCE: &str = "workload-log";
const REDACTED: &str = "[redacted]";

const ROLE: &str = "CCSD_TEST_ROLE";
const STORE_DIR: &str = "CCSD_TEST_STORE";
const SPOOL_DIR: &str = "CCSD_TEST_SPOOL";
const LEASE_HEX: &str = "CCSD_TEST_LEASE";
const SEGMENT_BYTES: &str = "CCSD_TEST_SEGMENT_BYTES";
const HELD_LIMIT: &str = "CCSD_TEST_HELD_LIMIT";
const CRASH: &str = "CCSD_TEST_CRASH";
const DEFEAT: &str = "CCSD_TEST_DEFEAT";
const CONFIRM: &str = "CCSD_TEST_CONFIRM";

/// What a child is told to run: the one test that dispatches a role, alone,
/// with its output on the pipe instead of in libtest's capture buffer.
const CHILD_ARGS: [&str; 4] = [
    "--exact",
    "child_role_entry_point",
    "--nocapture",
    "--test-threads=1",
];

fn own_uid() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    fs::metadata(dir.path()).unwrap().uid()
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn base64_of(s: &str) -> String {
    const SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = s.as_bytes();
    let mut out = String::new();
    for c in b.chunks(3) {
        let mut n = [0u8; 3];
        n[..c.len()].copy_from_slice(c);
        let v = u32::from(n[0]) << 16 | u32::from(n[1]) << 8 | u32::from(n[2]);
        for i in 0..4 {
            if i <= c.len() {
                out.push(SET[((v >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn percent_of(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Every shape of the planted credential a public stream must not hold.
fn every_shape() -> Vec<String> {
    vec![
        SECRET.to_string(),
        base64_of(SECRET),
        hex_of(SECRET.as_bytes()),
        percent_of(SECRET),
        SECRET.replace('-', "\\u002d"),
    ]
}

// ---- the store ---------------------------------------------------------------

fn runtime_config(store: &Path) -> RuntimeConfig {
    let uid = own_uid();
    let mut c = RuntimeConfig::new(store, STORE);
    c.admins = BTreeSet::from([uid]);
    c.responders = BTreeSet::from([uid]);
    c.monitors = BTreeSet::from([uid]);
    c.mandatory_sources = BTreeSet::from([SOURCE.to_string()]);
    c
}

fn policy() -> Policy {
    let uid = own_uid();
    let mut sources = BTreeMap::new();
    sources.insert(SOURCE.to_string(), SourceMode::Mandatory);
    Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([ccsd_core::policy::Action::Authorize]),
                uids: BTreeSet::from([uid]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                ..Default::default()
            },
        }],
        sources,
    }
}

fn session_request() -> ccsd_core::policy::Request {
    ccsd_core::policy::Request {
        action: ccsd_core::policy::Action::Authorize,
        uid: own_uid(),
        path: "/app/key".into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: None,
        scopes: BTreeSet::from(["read".to_string()]),
        destination: None,
        delivery_mode: DeliveryMode::CcsdProxy,
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn detector_for(lease: [u8; 16]) -> Detector {
    let mut fp = Fingerprints::new(FINGERPRINT_KEY);
    let mut secret = Zeroizing::new(SECRET.as_bytes().to_vec());
    fp.register(lease, &mut secret).unwrap();
    Detector::new(fp)
}

/// A single-use activation nonce that no other process or second reuses. The
/// store refuses a repeated one as a replay, and these tests restart the
/// monitor against the same store several times.
fn unique_nonce(n: u8) -> [u8; 16] {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&now_secs().to_le_bytes());
    out[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    out[12] = n;
    out[13..15].copy_from_slice(
        &(COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) as u16).to_le_bytes(),
    );
    out
}

/// Activates a fresh session and returns its refusal, or `None` when it was
/// allowed. Activation is what ADR 0006 gates on monitoring.
fn activation(rt: &Runtime, n: u8) -> Option<Refusal> {
    let uid = own_uid();
    let nonce = unique_nonce(n);
    let ids = SessionIds {
        service_id: [n; 16],
        incarnation_id: [n.wrapping_add(100); 16],
        nonce,
        digest: [n.wrapping_add(7); 32],
        job_deadline: None,
    };
    let id = rt
        .prepare_session(uid, ids, session_request())
        .expect("prepare is not gated: an inactive session grants nothing");
    rt.bind_session(
        uid,
        id,
        Evidence {
            incarnation_id: [n.wrapping_add(100); 16],
            nonce,
            service_id: [n; 16],
            digest: [n.wrapping_add(7); 32],
            observed_at: now_secs(),
        },
    )
    .err()
}

// ---- the child roles ---------------------------------------------------------

/// The capture: reads the workload's real pipe and writes the spool the way
/// chapter 8's capture writes one, rotating at `SEGMENT_BYTES`. A fixture.
fn run_capture() -> ! {
    let dir = PathBuf::from(std::env::var(SPOOL_DIR).unwrap());
    let limit: u64 = std::env::var(SEGMENT_BYTES).unwrap().parse().unwrap();
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let mut segment = 1u64;
    let mut written = 0u64;
    let mut buf = [0u8; 64];
    let mut stdin = std::io::stdin();
    loop {
        let n = stdin.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        let mut at = 0;
        while at < n {
            if written >= limit {
                segment += 1;
                written = 0;
            }
            let room = (limit - written) as usize;
            let take = room.min(n - at);
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(dir.join(format!("s{segment:020}.log")))
                .unwrap();
            f.write_all(&buf[at..at + take]).unwrap();
            f.sync_all().unwrap();
            written += take as u64;
            at += take;
        }
    }
    std::process::exit(0);
}

/// The monitor worker: one separate process over one source.
fn run_monitor() -> ! {
    let store = PathBuf::from(std::env::var(STORE_DIR).unwrap());
    let spool = PathBuf::from(std::env::var(SPOOL_DIR).unwrap());
    let lease: [u8; 16] = unhex(&std::env::var(LEASE_HEX).unwrap())
        .try_into()
        .unwrap();
    let held: u64 = std::env::var(HELD_LIMIT).unwrap().parse().unwrap();
    let defeat = match std::env::var(DEFEAT).unwrap_or_default().as_str() {
        "public" => Defeat::AcceptRedactedStream,
        "ack" => Defeat::AckBeforeDurableIncidents,
        _ => Defeat::None,
    };
    let crash = match std::env::var(CRASH).unwrap_or_default().as_str() {
        "incidents" => Some(CrashPoint::AfterIncidentsBeforeCursor),
        "cursor" => Some(CrashPoint::AfterCursorBeforeSourceAck),
        "sourceack" => Some(CrashPoint::AfterSourceAck),
        _ => None,
    };
    let uid = own_uid();
    let (rt, report) = Runtime::open(runtime_config(&store)).expect("open the store");
    println!("recovered={:?}", report.state);
    if report.state == State::ReconcileRequired && std::env::var(CONFIRM).is_ok() {
        rt.confirm_reconcile(uid).unwrap();
    }
    let source = if defeat == Defeat::None {
        SpoolSource::open_dir(SOURCE, &spool, now_secs(), held)
    } else {
        SpoolSource::open_dir_defeated(SOURCE, &spool, now_secs(), held, defeat)
    };
    let source = match source {
        Ok(s) => s,
        Err(e) => {
            println!("error=source: {e}");
            rt.shutdown_clean().ok();
            std::process::exit(0);
        }
    };
    let mut m = Monitor::new(&rt, detector_for(lease), source, uid);
    if defeat != Defeat::None {
        m.set_defeat(defeat);
    }
    m.set_crash_at(crash);
    if let Err(e) = m.open() {
        println!("error=open: {e}");
        rt.shutdown_clean().ok();
        std::process::exit(0);
    }
    // The health of a spool nobody has drained yet, and what it does to a new
    // activation.
    let first = m.report_health(now_secs()).unwrap();
    println!("health_initial={}", health_name(&first));
    println!("activation_initial={}", refusal_name(activation(&rt, 11)));
    let (mut stored, mut duplicates, mut findings, mut gaps, mut denied, mut frozen) =
        (0, 0, 0, 0, 0, 0);
    let mut last = None;
    for _ in 0..64 {
        match m.poll(now_secs()) {
            Ok(pass) => {
                stored += pass.stored;
                duplicates += pass.duplicates;
                findings += pass.findings;
                gaps += pass.gaps.len();
                denied += pass.denied.len();
                frozen += pass.frozen.len();
                let done = pass.end_of_stream;
                last = Some(pass);
                if done {
                    break;
                }
            }
            Err(e) => {
                println!("error=poll: {e}");
                break;
            }
        }
    }
    println!("stored={stored} duplicates={duplicates} findings={findings} gaps={gaps}");
    println!("denied={denied} frozen={frozen}");
    if let Some(p) = &last {
        println!("held={} end_of_stream={}", p.held_bytes, p.end_of_stream);
        println!("incomplete={}", p.incomplete.len());
    }
    let final_health = m.report_health(now_secs()).unwrap();
    println!("health_final={}", health_name(&final_health));
    println!("activation_final={}", refusal_name(activation(&rt, 12)));
    match rt.monitor_cursor(uid, SOURCE).unwrap() {
        Some(c) => println!("cursor={}:{}", c.at.segment, c.at.offset),
        None => println!("cursor=none"),
    }
    println!("incidents={}", rt.incident_report(uid).unwrap().len());
    m.close();
    rt.shutdown_clean().expect("clean shutdown");
    std::process::exit(0);
}

fn health_name(h: &SourceHealth) -> &'static str {
    match h {
        SourceHealth::Fresh { .. } => "fresh",
        SourceHealth::Gap { .. } => "gap",
        SourceHealth::Stale { .. } => "stale",
        SourceHealth::Unavailable { .. } => "unavailable",
    }
}

fn refusal_name(r: Option<Refusal>) -> String {
    match r {
        None => "ok".to_string(),
        Some(Refusal::SourcePaused) => "SourcePaused".to_string(),
        Some(Refusal::SourceFrozen) => "SourceFrozen".to_string(),
        Some(other) => format!("{other:?}"),
    }
}

/// The entry point a child process is started on: this binary re-execs itself
/// with `--exact child_role_entry_point` and a role in the environment, so the
/// capture and the monitor really are other operating-system processes. With
/// no role set, which is how the suite runs it, it does nothing.
#[test]
fn child_role_entry_point() {
    dispatch_role();
}

fn dispatch_role() {
    match std::env::var(ROLE).unwrap_or_default().as_str() {
        "capture" => run_capture(),
        "monitor" => run_monitor(),
        _ => {}
    }
}

// ---- the harness -------------------------------------------------------------

struct Fixture {
    _dir: tempfile::TempDir,
    store: PathBuf,
    spool: PathBuf,
    public: PathBuf,
    lease: [u8; 16],
}

#[derive(Default)]
struct MonitorOpts {
    spool: Option<PathBuf>,
    held_limit: Option<u64>,
    crash: Option<&'static str>,
    defeat: Option<&'static str>,
    confirm: bool,
}

/// What a monitor child printed.
#[derive(Debug, Default)]
struct Summary {
    exit: Option<i32>,
    fields: BTreeMap<String, String>,
    /// Kept so a failing assertion shows why the child died. Both are read
    /// through the `Debug` an assertion message prints.
    stdout: String,
    #[allow(dead_code)]
    stderr: String,
}

impl Summary {
    fn get(&self, key: &str) -> &str {
        self.fields.get(key).map(String::as_str).unwrap_or("")
    }

    fn num(&self, key: &str) -> u64 {
        self.get(key).parse().unwrap_or(0)
    }
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let spool = dir.path().join("spool");
        let public = dir.path().join("public");
        fs::create_dir_all(&store).unwrap();
        Fixture {
            _dir: dir,
            store,
            spool,
            public,
            lease: [0; 16],
        }
    }

    /// Bootstraps the store, applies the policy and activates the session the
    /// planted credential belongs to. Leases and sessions share one ID space
    /// in this subset, so the session is the lease a fingerprint names.
    fn setup(&mut self) {
        let uid = own_uid();
        let rt = Runtime::bootstrap(runtime_config(&self.store)).unwrap();
        rt.apply_policy(uid, &policy().encode()).unwrap();
        // Activation needs the source healthy, which is the gate under test.
        assert_eq!(
            activation(&rt, 1),
            Some(Refusal::SourcePaused),
            "no monitor has reported, so nothing activates"
        );
        rt.report_source_health(uid, SOURCE, true).unwrap();
        let ids = SessionIds {
            service_id: [2; 16],
            incarnation_id: [102; 16],
            nonce: [52; 16],
            digest: [9; 32],
            job_deadline: None,
        };
        let id = rt.prepare_session(uid, ids, session_request()).unwrap();
        rt.bind_session(
            uid,
            id,
            Evidence {
                incarnation_id: [102; 16],
                nonce: [52; 16],
                service_id: [2; 16],
                digest: [9; 32],
                observed_at: now_secs(),
            },
        )
        .unwrap();
        assert_eq!(
            rt.session_view(uid, id).unwrap().local,
            LocalState::Active,
            "the leaking session starts usable"
        );
        self.lease = id;
        rt.shutdown_clean().unwrap();
    }

    fn open(&self) -> (Runtime, State) {
        let (rt, report) = Runtime::open(runtime_config(&self.store)).unwrap();
        let state = report.state;
        (rt, state)
    }

    /// The workload: a real `/bin/sh` printing the planted credential in every
    /// shape, each shape its own write to a real pipe, piped into the capture
    /// process. `filler` bytes of ordinary output follow, to push rotations.
    fn run_workload(&self, segment_bytes: u64, filler: usize) {
        let script = format!(
            concat!(
                "printf 'starting up\\n';",
                "printf 'key=%s\\n' \"$S\";",
                "printf 'b64=%s\\n' \"$B\";",
                "printf 'hex=%s\\n' \"$H\";",
                "printf 'pct=%s\\n' \"$P\";",
                "printf 'split=%s' \"$HEAD\";",
                "printf '\\n%s trailing\\n' \"$TAIL\";",
                "i=0; while [ $i -lt {lines} ]; do printf 'ordinary line %s {pad}\\n' $i; ",
                "i=$((i+1)); done;",
                "printf 'done\\n'"
            ),
            lines = filler / 40 + 1,
            pad = "x".repeat(20)
        );
        let (head, tail) = SECRET.split_at(21);
        let mut workload = Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .env("S", SECRET)
            .env("B", base64_of(SECRET))
            .env("H", hex_of(SECRET.as_bytes()))
            .env("P", percent_of(SECRET))
            .env("HEAD", head)
            .env("TAIL", tail)
            .stdout(Stdio::piped())
            .spawn()
            .expect("the workload process");
        let pipe = workload.stdout.take().unwrap();
        let mut capture = Command::new(std::env::current_exe().unwrap())
            .args(CHILD_ARGS)
            .env(ROLE, "capture")
            .env(SPOOL_DIR, &self.spool)
            .env(SEGMENT_BYTES, segment_bytes.to_string())
            .stdin(Stdio::from(pipe))
            .stdout(Stdio::null())
            .spawn()
            .expect("the capture process");
        assert!(workload.wait().unwrap().success());
        assert!(capture.wait().unwrap().success());
    }

    /// Publishes a redacted copy of the raw spool into the public stream's own
    /// number space. A fixture: the redactor belongs to whoever formats a
    /// public log, not to CCSD.
    fn publish_redacted(&self) {
        fs::create_dir_all(&self.public).unwrap();
        fs::set_permissions(&self.public, fs::Permissions::from_mode(0o700)).unwrap();
        let mut n = 0u64;
        let mut segments: Vec<PathBuf> = fs::read_dir(&self.spool)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        segments.sort();
        // The raw stream is redacted as one text, so a credential cut by a
        // segment boundary is still replaced.
        let mut raw = String::new();
        for p in &segments {
            raw.push_str(&String::from_utf8_lossy(&fs::read(p).unwrap()));
        }
        let mut text = raw;
        for shape in every_shape() {
            text = text.replace(&shape, REDACTED);
        }
        // Whatever is left of a split credential is replaced piece by piece,
        // which is what a redactor that holds back the match length does.
        let (head, tail) = SECRET.split_at(21);
        text = text.replace(head, REDACTED).replace(tail, REDACTED);
        for chunk in text.as_bytes().chunks(4096) {
            n += 1;
            let path = self
                .public
                .join(format!("p{:020}.log", PUBLIC_SEGMENT_BASE + n));
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(path)
                .unwrap();
            f.write_all(chunk).unwrap();
            f.sync_all().unwrap();
        }
    }

    fn run_monitor(&self, opts: MonitorOpts) -> Summary {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(CHILD_ARGS)
            .env(ROLE, "monitor")
            .env(STORE_DIR, &self.store)
            .env(SPOOL_DIR, opts.spool.as_ref().unwrap_or(&self.spool))
            .env(LEASE_HEX, hex_of(&self.lease))
            .env(HELD_LIMIT, opts.held_limit.unwrap_or(1 << 20).to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(c) = opts.crash {
            cmd.env(CRASH, c);
        }
        if let Some(d) = opts.defeat {
            cmd.env(DEFEAT, d);
        }
        if opts.confirm {
            cmd.env(CONFIRM, "1");
        }
        let out = cmd.output().expect("the monitor process");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let mut fields = BTreeMap::new();
        for token in text.split_whitespace() {
            if let Some((k, v)) = token.split_once('=') {
                fields.insert(k.to_string(), v.to_string());
            }
        }
        Summary {
            exit: out.status.code(),
            fields,
            stdout: text,
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        }
    }

    fn segments(&self) -> usize {
        fs::read_dir(&self.spool).map(|d| d.count()).unwrap_or(0)
    }

    /// Every byte of the store directory, so a test can look for a credential.
    fn store_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut todo = vec![self.store.clone()];
        while let Some(p) = todo.pop() {
            let Ok(rd) = fs::read_dir(&p) else { continue };
            for e in rd.flatten() {
                let path = e.path();
                if path.is_dir() {
                    todo.push(path);
                } else if let Ok(b) = fs::read(&path) {
                    out.extend_from_slice(&b);
                }
            }
        }
        out
    }

    fn public_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for e in fs::read_dir(&self.public).unwrap().flatten() {
            out.extend_from_slice(&fs::read(e.path()).unwrap());
        }
        out
    }
}

fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

// ---- the acceptance case -----------------------------------------------------

#[test]
fn attributable_fixtures_across_chunks_and_rotation_are_detected_and_the_lease_is_denied() {
    let mut fx = Fixture::new();
    fx.setup();
    // Small segments, so the fixtures land across chunk and rotation
    // boundaries rather than inside one file.
    fx.run_workload(96, 400);
    assert!(
        fx.segments() > 3,
        "the capture rotated: {} segments",
        fx.segments()
    );
    let s = fx.run_monitor(MonitorOpts::default());
    assert_eq!(s.exit, Some(0), "{s:?}");
    assert_eq!(s.get("recovered"), "Normal");
    assert_eq!(s.get("error"), "", "{s:?}");
    assert!(
        s.num("stored") >= 5,
        "every planted shape is an incident: {s:?}"
    );
    assert!(s.num("denied") >= 1, "{s:?}");
    assert_eq!(s.num("frozen"), 0, "an attributed hit freezes nothing");
    assert_eq!(s.get("end_of_stream"), "true");
    assert_eq!(s.get("health_final"), "fresh");
    assert_eq!(s.get("activation_final"), "ok", "a pause is not a denial");
    assert_ne!(s.get("cursor"), "none");

    let uid = own_uid();
    let (rt, state) = fx.open();
    assert_eq!(state, State::Normal, "the worker shut the store down clean");
    let report = rt.incident_report(uid).unwrap();
    assert!(report.len() >= 5, "{report:?}");
    for row in &report {
        assert_eq!(row.lease, Some(fx.lease), "every hit names the lease");
        assert!(row.local_denied, "revoked locally");
        assert_eq!(
            row.provider,
            ProviderStatus::Unsupported,
            "no provider was observed, so none is claimed"
        );
        assert!(row.fingerprint.is_some());
        assert_eq!(row.detector_version, ccsd_scanner::DETECTOR_VERSION);
    }
    // The denial is the ADR 0010 pair: local, durable, and separate from the
    // provider.
    let view = rt.session_view(uid, fx.lease).unwrap();
    assert_eq!(view.local, LocalState::Denied);
    assert_eq!(view.provider, ProviderStatus::Unsupported);
    assert_eq!(
        rt.authorize_use(
            uid,
            fx.lease,
            ccsd_core::runtime::Liveness {
                incarnation_id: [102; 16],
                observed_at: now_secs(),
            }
        ),
        Err(Refusal::Denied)
    );
    // The rotation work item is local durable state.
    let work = rt.rotation_work(uid).unwrap();
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].lease, fx.lease);
    assert!(work[0].local_denied);
    assert_eq!(work[0].provider, ProviderStatus::Unsupported);
    assert!(work[0].incidents >= 5);
    // Nothing the monitor wrote holds the credential.
    let store = fx.store_bytes();
    for shape in every_shape() {
        assert!(
            !holds(&store, shape.as_bytes()),
            "the store holds a credential shape"
        );
    }
    assert!(!holds(&store, b"do-not-leak"));
    assert!(rt.verify_audit().unwrap() > 0);
    // The raw spool does hold it, which is exactly why reading it needs
    // privilege.
    let raw = fs::read_dir(&fx.spool)
        .unwrap()
        .flatten()
        .flat_map(|e| fs::read(e.path()).unwrap())
        .collect::<Vec<u8>>();
    assert!(holds(&raw, b"do-not-leak"));
    drop(fx);
}

#[test]
fn a_crash_after_incident_persistence_and_before_the_cursor_keeps_the_incident() {
    let mut fx = Fixture::new();
    fx.setup();
    fx.run_workload(128, 0);
    let uid = own_uid();
    // The worker dies between the incident record and the cursor record.
    let s = fx.run_monitor(MonitorOpts {
        crash: Some("incidents"),
        ..Default::default()
    });
    assert_eq!(s.exit, Some(CRASH_EXIT), "{s:?}");
    {
        // The incident and its denial are durable; the cursor never moved.
        let (rt, state) = fx.open();
        assert_eq!(
            state,
            State::ReconcileRequired,
            "an unclean restart reconciles (ADR 0010)"
        );
        let report = rt.incident_report(uid).unwrap();
        assert!(!report.is_empty(), "the incident survived the crash");
        assert!(report[0].local_denied, "and so did the denial");
        assert_eq!(
            rt.monitor_cursor(uid, SOURCE).unwrap(),
            None,
            "the cursor did not pass the bytes the incident is in"
        );
        rt.confirm_reconcile(uid).unwrap();
        rt.shutdown_clean().unwrap();
    }
    // A fresh worker re-reads the same bytes, finds the same findings, and
    // core deduplicates them: the incident is re-scanned, not lost.
    let s = fx.run_monitor(MonitorOpts::default());
    assert_eq!(s.exit, Some(0), "{s:?}");
    assert!(s.num("duplicates") >= 1, "{s:?}");
    assert_ne!(s.get("cursor"), "none", "now the cursor advances");
    let (rt, state) = fx.open();
    assert_eq!(state, State::Normal);
    assert!(rt
        .incident_report(uid)
        .unwrap()
        .iter()
        .all(|r| r.local_denied));
    assert_eq!(
        rt.session_view(uid, fx.lease).unwrap().local,
        LocalState::Denied
    );
}

#[test]
fn a_full_spool_pauses_activation_and_a_restarted_monitor_drains_it() {
    let mut fx = Fixture::new();
    fx.setup();
    fx.run_workload(4096, 40_000);
    let uid = own_uid();
    // A required-monitor profile whose spool holds far more than its bound:
    // the source is behind, so no new credentialed work starts.
    let s = fx.run_monitor(MonitorOpts {
        held_limit: Some(1024),
        ..Default::default()
    });
    assert_eq!(s.exit, Some(0), "{s:?}");
    assert_eq!(s.get("health_initial"), "stale");
    assert_eq!(
        s.get("activation_initial"),
        "SourcePaused",
        "monitoring loss blocks activation"
    );
    // Draining it lifts the pause by itself: a pause is not a freeze.
    assert_eq!(s.get("health_final"), "fresh");
    assert_eq!(s.get("activation_final"), "ok");
    assert!(s.num("stored") >= 5, "{s:?}");
    assert!(s.num("denied") >= 1);

    // The public stream of the same output carries no credential, and the
    // leaking session is denied either way.
    fx.publish_redacted();
    let public = fx.public_bytes();
    for shape in every_shape() {
        assert!(
            !holds(&public, shape.as_bytes()),
            "a public reader must never receive a raw credential"
        );
    }
    assert!(holds(&public, REDACTED.as_bytes()));
    let (rt, _) = fx.open();
    assert_eq!(
        rt.session_view(uid, fx.lease).unwrap().local,
        LocalState::Denied
    );
    // And a restarted monitor over the drained spool finds nothing new.
    rt.shutdown_clean().unwrap();
    let again = fx.run_monitor(MonitorOpts::default());
    assert_eq!(again.num("stored"), 0, "{again:?}");
    assert_eq!(again.get("end_of_stream"), "true");
}

#[test]
fn the_redacted_public_stream_is_refused_as_a_source_by_name() {
    let mut fx = Fixture::new();
    fx.setup();
    fx.run_workload(4096, 0);
    fx.publish_redacted();
    let s = fx.run_monitor(MonitorOpts {
        spool: Some(fx.public.clone()),
        ..Default::default()
    });
    assert_eq!(s.exit, Some(0), "{s:?}");
    assert!(
        s.stdout.contains("error=source: redacted-stream"),
        "refused by name: {s:?}"
    );
    assert_eq!(s.num("stored"), 0);
    let (rt, _) = fx.open();
    assert_eq!(
        rt.incident_report(own_uid()).unwrap().len(),
        0,
        "nothing was scanned, and nothing is claimed"
    );
}

// ---- defeat runs -------------------------------------------------------------

#[test]
fn defeat_run_subscribing_to_the_scrubbed_public_stream_loses_the_leak() {
    let mut fx = Fixture::new();
    fx.setup();
    fx.run_workload(4096, 0);
    fx.publish_redacted();
    let uid = own_uid();
    // The defeat: the adapter takes the redacted public stream as its source,
    // which is what reusing an ordinary public log reader would do.
    let s = fx.run_monitor(MonitorOpts {
        spool: Some(fx.public.clone()),
        defeat: Some("public"),
        ..Default::default()
    });
    assert_eq!(s.exit, Some(0), "{s:?}");
    assert_eq!(
        s.num("findings"),
        0,
        "every planted credential is already gone from what it scans"
    );
    assert_ne!(
        s.get("cursor"),
        "none",
        "it read and acknowledged the scrubbed bytes: {s:?}"
    );
    // The stream check is the one this run defeats. A raw cursor still
    // refuses a public offset on the next pass, which is a second, independent
    // refusal; it is not what makes the point here.
    assert!(
        s.stdout.contains("foreign-offset-space") || s.get("error").is_empty(),
        "{s:?}"
    );
    assert_eq!(s.num("stored"), 0);
    assert_eq!(s.num("denied"), 0);
    let (rt, _) = fx.open();
    assert_eq!(rt.incident_report(uid).unwrap().len(), 0);
    assert_eq!(rt.rotation_work(uid).unwrap().len(), 0);
    assert_eq!(
        rt.session_view(uid, fx.lease).unwrap().local,
        LocalState::Active,
        "the leak-response acceptance case fails: the leaking session is still usable"
    );
    rt.shutdown_clean().unwrap();
    // The defeated run also left a public cursor in core, and the raw source
    // refuses it by name: the two offset spaces are not interchangeable.
    let poisoned = fx.run_monitor(MonitorOpts::default());
    assert!(
        poisoned
            .stdout
            .contains("error=open: source: foreign-offset-space"),
        "{poisoned:?}"
    );
    // Undefeated from the start, over the raw spool, the same run denies it.
    let mut control = Fixture::new();
    control.setup();
    control.run_workload(4096, 0);
    let s = control.run_monitor(MonitorOpts::default());
    assert!(s.num("stored") >= 5, "{s:?}");
    let (rt, _) = control.open();
    assert_eq!(
        rt.session_view(uid, control.lease).unwrap().local,
        LocalState::Denied
    );
}

#[test]
fn defeat_run_acknowledging_before_durable_incident_storage_loses_the_leak() {
    let mut fx = Fixture::new();
    fx.setup();
    fx.run_workload(4096, 0);
    let uid = own_uid();
    // The defeat: the cursor is acknowledged first and the incidents are
    // stored afterwards. The worker then dies in between, as a worker does.
    let s = fx.run_monitor(MonitorOpts {
        defeat: Some("ack"),
        crash: Some("sourceack"),
        ..Default::default()
    });
    assert_eq!(s.exit, Some(CRASH_EXIT), "{s:?}");
    let (rt, state) = fx.open();
    assert_eq!(state, State::ReconcileRequired);
    assert_eq!(
        rt.incident_report(uid).unwrap().len(),
        0,
        "the incident never reached durable storage"
    );
    let cursor = rt.monitor_cursor(uid, SOURCE).unwrap();
    assert!(
        cursor.is_some(),
        "but the cursor moved past the bytes it was in"
    );
    rt.confirm_reconcile(uid).unwrap();
    rt.shutdown_clean().unwrap();
    // A fresh worker resumes from that cursor, so the leak is gone for good.
    let s = fx.run_monitor(MonitorOpts {
        confirm: true,
        ..Default::default()
    });
    assert_eq!(s.exit, Some(0), "{s:?}");
    assert_eq!(s.num("stored"), 0, "{s:?}");
    assert_eq!(s.num("duplicates"), 0);
    let (rt, _) = fx.open();
    assert_eq!(rt.incident_report(uid).unwrap().len(), 0);
    assert_eq!(rt.rotation_work(uid).unwrap().len(), 0);
    assert_eq!(
        rt.denial_report()
            .unwrap()
            .iter()
            .filter(
                |d| d.session_id == fx.lease && d.reason == ccsd_core::journal::CloseReason::Denied
            )
            .count(),
        0,
        "the leak-response acceptance case fails: nothing denied the lease"
    );
    rt.shutdown_clean().unwrap();
    // Undefeated, the same crash keeps the incident and the denial.
    let mut fx2 = Fixture::new();
    fx2.setup();
    fx2.run_workload(4096, 0);
    let s = fx2.run_monitor(MonitorOpts {
        crash: Some("sourceack"),
        ..Default::default()
    });
    assert_eq!(s.exit, Some(CRASH_EXIT), "{s:?}");
    let (rt, _) = fx2.open();
    assert!(!rt.incident_report(uid).unwrap().is_empty());
    assert!(rt.incident_report(uid).unwrap()[0].local_denied);
}
