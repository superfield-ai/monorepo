//! Full-path efficiency measurement: launch, prepare-to-ready and queue-to-first-useful-work.
//!
//! Canonical docs:
//!   - docs/technical/runtime-architecture/11-testing.md ("Benchmarks")
//!   - crates/fastenv/docs/service-seam.md ("Efficiency benchmark, as implemented")
//!
//! Rules this module keeps:
//! - Every attempt is one record. A failed or censored attempt is never dropped. In a percentile it
//!   counts as slower than every success, so a rank that lands on one reports `Pct::Censored`.
//! - Dropped telemetry flags the record. It never removes it. The coordinator keeps its own clock
//!   for every phase, so the numbers do not depend on the telemetry sink.
//! - A phase without an independent observation is `None`, never zero.
//! - Every published number carries its `Tier`. Energy is `EnergyClaim::Unproven`.
//! - The coordinator owns the clocks (`Instant`, one per stage plus one end to end). A child's
//!   timestamps are never subtracted from them.
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write};
use std::num::NonZeroU64;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

/// What a number was measured on. Never promote a lower tier to a higher one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// In-process fixture stages (credential provider, queue) around real child processes.
    Fixture,
    /// Real child processes started by the developer's own uid with no namespaces.
    Host,
    /// Real jobs started through the installed `fastenv-ns` launcher with `FASTENV_HOST_GRANT=1`.
    /// Developer-host evidence is advisory, never protected.
    GrantHost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Measure {
    Launch,
    PrepareToReady,
    QueueToFirstUsefulWork,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Condition {
    Warm,
    Cold,
    Concurrent { workers: NonZeroU64 },
}

impl Condition {
    pub fn label(&self) -> String {
        match self {
            Condition::Warm => "warm".into(),
            Condition::Cold => "cold".into(),
            Condition::Concurrent { workers } => format!("concurrent{workers}"),
        }
    }
    fn workers(&self) -> usize {
        match self {
            Condition::Concurrent { workers } => workers.get() as usize,
            _ => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum AttemptOutcome {
    Succeeded,
    Failed { reason: String },
    Censored { reason: String },
}

#[derive(Debug, Clone, Serialize)]
pub struct AttemptRecord {
    pub run: u32,
    pub measure: Measure,
    pub tier: Tier,
    pub condition: Condition,
    pub launch_us: Option<u64>,
    pub prepare_to_ready_us: Option<u64>,
    pub queue_to_first_useful_work_us: Option<u64>,
    /// Independent per-stage clocks, in the order they ran.
    pub stages: Vec<(&'static str, u64)>,
    pub telemetry_dropped: bool,
    pub outcome: AttemptOutcome,
}

impl AttemptRecord {
    /// The value of the measure this record belongs to.
    pub fn primary_us(&self) -> Option<u64> {
        match self.measure {
            Measure::Launch => self.launch_us,
            Measure::PrepareToReady => self.prepare_to_ready_us,
            Measure::QueueToFirstUsefulWork => self.queue_to_first_useful_work_us,
        }
    }
    pub fn succeeded(&self) -> bool {
        self.outcome == AttemptOutcome::Succeeded && self.primary_us().is_some()
    }
}

/// No power method is documented for this host, so energy stays a hypothesis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnergyClaim {
    Unproven,
}

// ---------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------

/// A percentile over a denominator that includes failed and censored attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Pct {
    Value(u64),
    /// The rank landed on a failed or censored attempt: the true value is at or above the timeout.
    Censored,
}

impl Pct {
    pub fn within(self, budget_us: u64) -> bool {
        matches!(self, Pct::Value(v) if v <= budget_us)
    }
}

/// Nearest-rank percentile over `sorted` successes plus `unfinished` failed or censored attempts.
pub fn percentile(sorted: &[u64], unfinished: usize, p: f64) -> Option<Pct> {
    let n = sorted.len() + unfinished;
    if n == 0 {
        return None;
    }
    let rank = ((p / 100.0) * n as f64).ceil().max(1.0) as usize;
    Some(match sorted.get(rank - 1) {
        Some(v) => Pct::Value(*v),
        None => Pct::Censored,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    pub run: u32,
    pub attempts: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub censored: usize,
    pub telemetry_dropped: usize,
    pub p50: Option<Pct>,
    pub p99: Option<Pct>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Spread {
    pub mean_us: f64,
    pub stddev_us: f64,
    pub min_us: u64,
    pub max_us: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Interval {
    pub lo: Pct,
    pub hi: Pct,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConditionSummary {
    pub measure: Measure,
    pub tier: Tier,
    pub condition: String,
    pub runs: Vec<RunSummary>,
    pub attempts: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub censored: usize,
    pub telemetry_dropped: usize,
    /// True when every run has at least `SAMPLE_FLOOR` successes.
    pub meets_sample_floor: bool,
    pub pooled_p50: Option<Pct>,
    pub pooled_p99: Option<Pct>,
    /// Across-run spread of the per-run p50 and p99, over runs whose percentile is a value.
    pub p50_across_runs: Option<Spread>,
    pub p99_across_runs: Option<Spread>,
    /// Bootstrap 95% interval of the pooled percentile (200 resamples, fixed seed).
    pub p50_ci95: Option<Interval>,
    pub p99_ci95: Option<Interval>,
    /// CPU consumed by this process and its children per attempt, from getrusage.
    pub cpu_us_per_attempt: Option<f64>,
}

/// Successes required per run and condition.
pub const SAMPLE_FLOOR: usize = 1000;

fn spread(v: &[u64]) -> Option<Spread> {
    if v.is_empty() {
        return None;
    }
    let n = v.len() as f64;
    let mean = v.iter().sum::<u64>() as f64 / n;
    let var = if v.len() > 1 {
        v.iter().map(|x| (*x as f64 - mean).powi(2)).sum::<f64>() / (n - 1.0)
    } else {
        0.0
    };
    Some(Spread {
        mean_us: mean,
        stddev_us: var.sqrt(),
        min_us: *v.iter().min().unwrap(),
        max_us: *v.iter().max().unwrap(),
    })
}

struct Xorshift(u64);
impl Xorshift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn bootstrap(values: &[u64], p: f64, seed: u64) -> Option<Interval> {
    if values.is_empty() {
        return None;
    }
    let mut rng = Xorshift(seed | 1);
    let mut picks = Vec::with_capacity(200);
    let mut buf = vec![0u64; values.len()];
    for _ in 0..200 {
        for slot in buf.iter_mut() {
            *slot = values[(rng.next() % values.len() as u64) as usize];
        }
        buf.sort_unstable();
        let rank = ((p / 100.0) * buf.len() as f64).ceil().max(1.0) as usize;
        picks.push(buf[rank - 1]);
    }
    picks.sort_unstable();
    let to_pct = |v: u64| {
        if v == u64::MAX {
            Pct::Censored
        } else {
            Pct::Value(v)
        }
    };
    Some(Interval {
        lo: to_pct(picks[4]),
        hi: to_pct(picks[194]),
    })
}

/// Summarise the records of one (measure, tier, condition). Every record is in the denominator.
pub fn summarize(
    records: &[AttemptRecord],
    cpu_us_per_attempt: Option<f64>,
) -> Option<ConditionSummary> {
    let first = records.first()?;
    let mut runs: Vec<u32> = records.iter().map(|r| r.run).collect();
    runs.sort_unstable();
    runs.dedup();
    let mut run_summaries = Vec::new();
    let mut pooled_all: Vec<u64> = Vec::new();
    let mut ok_all: Vec<u64> = Vec::new();
    for run in &runs {
        let rs: Vec<&AttemptRecord> = records.iter().filter(|r| r.run == *run).collect();
        let mut ok: Vec<u64> = rs
            .iter()
            .filter(|r| r.succeeded())
            .filter_map(|r| r.primary_us())
            .collect();
        ok.sort_unstable();
        let failed = rs
            .iter()
            .filter(|r| matches!(r.outcome, AttemptOutcome::Failed { .. }))
            .count();
        let censored = rs
            .iter()
            .filter(|r| matches!(r.outcome, AttemptOutcome::Censored { .. }))
            .count();
        let unfinished = rs.len() - ok.len();
        run_summaries.push(RunSummary {
            run: *run,
            attempts: rs.len(),
            succeeded: ok.len(),
            failed,
            censored,
            telemetry_dropped: rs.iter().filter(|r| r.telemetry_dropped).count(),
            p50: percentile(&ok, unfinished, 50.0),
            p99: percentile(&ok, unfinished, 99.0),
        });
        pooled_all.extend(ok.iter().copied());
        pooled_all.extend(std::iter::repeat_n(u64::MAX, unfinished));
        ok_all.extend(ok);
    }
    pooled_all.sort_unstable();
    let unfinished_all = pooled_all.len() - ok_all.len();
    ok_all.sort_unstable();
    let vals = |f: fn(&RunSummary) -> Option<Pct>| -> Vec<u64> {
        run_summaries
            .iter()
            .filter_map(|r| match f(r) {
                Some(Pct::Value(v)) => Some(v),
                _ => None,
            })
            .collect()
    };
    Some(ConditionSummary {
        measure: first.measure,
        tier: first.tier,
        condition: first.condition.label(),
        attempts: run_summaries.iter().map(|r| r.attempts).sum(),
        succeeded: run_summaries.iter().map(|r| r.succeeded).sum(),
        failed: run_summaries.iter().map(|r| r.failed).sum(),
        censored: run_summaries.iter().map(|r| r.censored).sum(),
        telemetry_dropped: run_summaries.iter().map(|r| r.telemetry_dropped).sum(),
        meets_sample_floor: run_summaries.iter().all(|r| r.succeeded >= SAMPLE_FLOOR),
        pooled_p50: percentile(&ok_all, unfinished_all, 50.0),
        pooled_p99: percentile(&ok_all, unfinished_all, 99.0),
        p50_across_runs: spread(&vals(|r| r.p50)),
        p99_across_runs: spread(&vals(|r| r.p99)),
        p50_ci95: bootstrap(&pooled_all, 50.0, 0x5eed_0050),
        p99_ci95: bootstrap(&pooled_all, 99.0, 0x5eed_0099),
        cpu_us_per_attempt,
        runs: run_summaries,
    })
}

/// A latency budget. The numbers are proposals (chapter 1 of the runtime architecture), not owner
/// decisions, and the full-path budgets are this feature's proposal.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Slo {
    pub name: &'static str,
    pub p50_us: u64,
    pub p99_us: u64,
}

/// Launch only: cached clone-to-exec.
pub const LAUNCH_SLO: Slo = Slo {
    name: "launch-only",
    p50_us: 300_000,
    p99_us: 1_000_000,
};
/// Full path: prepare-to-ready and queue-to-first-useful-work. Proposed, owner decision open.
pub const FULL_PATH_SLO: Slo = Slo {
    name: "full-path",
    p50_us: 500_000,
    p99_us: 2_000_000,
};

#[derive(Debug, Clone, Serialize)]
pub struct SloVerdict {
    pub slo: &'static str,
    pub pass: bool,
    pub p50: Option<Pct>,
    pub p99: Option<Pct>,
    pub reasons: Vec<String>,
}

/// Pass only when the pooled and every per-run percentile are within budget. A censored rank fails.
pub fn evaluate(slo: &Slo, s: &ConditionSummary) -> SloVerdict {
    let mut reasons = Vec::new();
    let mut check = |what: String, p: Option<Pct>, budget: u64| match p {
        Some(p) if p.within(budget) => {}
        Some(Pct::Censored) => {
            reasons.push(format!("{what} lands on a failed or censored attempt"))
        }
        Some(Pct::Value(v)) => reasons.push(format!("{what} {v} us exceeds {budget} us")),
        None => reasons.push(format!("{what} has no attempts")),
    };
    check("pooled p50".into(), s.pooled_p50, slo.p50_us);
    check("pooled p99".into(), s.pooled_p99, slo.p99_us);
    for r in &s.runs {
        check(format!("run {} p50", r.run), r.p50, slo.p50_us);
        check(format!("run {} p99", r.run), r.p99, slo.p99_us);
    }
    SloVerdict {
        slo: slo.name,
        pass: reasons.is_empty(),
        p50: s.pooled_p50,
        p99: s.pooled_p99,
        reasons,
    }
}

// ---------------------------------------------------------------------------
// Telemetry with a bounded queue
// ---------------------------------------------------------------------------

/// A bounded telemetry sink. A full queue drops the sample and the sender learns it. The collector
/// pays a small fixed cost per sample so a burst can overrun the queue.
pub struct Telemetry {
    tx: Option<SyncSender<(Measure, u64)>>,
    pub received: Arc<Mutex<u64>>,
}

impl Telemetry {
    pub fn bounded(capacity: usize, per_sample: Duration) -> Telemetry {
        let (tx, rx) = sync_channel::<(Measure, u64)>(capacity.max(1));
        let received = Arc::new(Mutex::new(0u64));
        let r = received.clone();
        std::thread::spawn(move || {
            while rx.recv().is_ok() {
                if !per_sample.is_zero() {
                    std::thread::sleep(per_sample);
                }
                *r.lock().unwrap() += 1;
            }
        });
        Telemetry {
            tx: Some(tx),
            received,
        }
    }
    /// A sink that drops every sample (the collector is down).
    pub fn down() -> Telemetry {
        Telemetry {
            tx: None,
            received: Arc::new(Mutex::new(0)),
        }
    }
    /// True when the sample was dropped.
    pub fn emit(&self, m: Measure, us: u64) -> bool {
        match &self.tx {
            None => true,
            Some(tx) => matches!(
                tx.try_send((m, us)),
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_))
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// Launchers
// ---------------------------------------------------------------------------

/// How a child is started.
pub enum Launcher {
    /// Direct child of the benchmark process.
    Host { scratch: PathBuf },
    /// A job through the installed `fastenv-ns` at the grant path.
    Grant {
        scratch: PathBuf,
        root: PathBuf,
        binds: Vec<crate::ns::Bind>,
    },
}

impl Launcher {
    pub fn host(scratch: &Path) -> Launcher {
        Launcher::Host {
            scratch: scratch.to_path_buf(),
        }
    }

    /// A grant-host launcher. `Err` names why the grant is unavailable.
    pub fn grant(scratch: &Path) -> Result<Launcher, String> {
        if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
            return Err("FASTENV_HOST_GRANT is not 1".into());
        }
        crate::grant::probe().map_err(|e| format!("grant probe refuses: {e}"))?;
        let root = scratch.join("grant-root");
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let ws = scratch.join("grant-ws");
        std::fs::create_dir_all(&ws).map_err(|e| e.to_string())?;
        let mut binds = vec![crate::ns::Bind {
            source: "/usr".into(),
            target: "/usr".into(),
            read_only: true,
        }];
        for top in ["bin", "sbin", "lib", "lib32", "lib64"] {
            let host = Path::new("/").join(top);
            match std::fs::read_link(&host) {
                Ok(to) => {
                    let link = root.join(top);
                    if !link.exists() {
                        std::os::unix::fs::symlink(to, link).map_err(|e| e.to_string())?;
                    }
                }
                Err(_) if host.is_dir() => binds.push(crate::ns::Bind {
                    source: host.clone(),
                    target: host,
                    read_only: true,
                }),
                Err(_) => {}
            }
        }
        binds.push(crate::ns::Bind {
            source: ws,
            target: "/workspace".into(),
            read_only: false,
        });
        Ok(Launcher::Grant {
            scratch: scratch.to_path_buf(),
            root,
            binds,
        })
    }

    pub fn tier(&self) -> Tier {
        match self {
            Launcher::Host { .. } => Tier::Host,
            Launcher::Grant { .. } => Tier::GrantHost,
        }
    }

    /// Where a program copied to `name` lives: (path on the host, path inside the job).
    fn cold_slot(&self, name: &str) -> (PathBuf, PathBuf) {
        match self {
            Launcher::Host { scratch } => {
                let p = scratch.join(name);
                (p.clone(), p)
            }
            Launcher::Grant { scratch, .. } => (
                scratch.join("grant-ws").join(name),
                Path::new("/workspace").join(name),
            ),
        }
    }

    fn command(&self, argv: &[String]) -> Command {
        match self {
            Launcher::Host { .. } => {
                let mut c = Command::new(&argv[0]);
                c.args(&argv[1..]);
                c
            }
            Launcher::Grant { root, binds, .. } => {
                let spec = crate::ns::RunSpec {
                    root: root.clone(),
                    overlay: None,
                    binds: binds.clone(),
                    cgroup: None,
                    cwd: "/workspace".into(),
                    command: argv.to_vec(),
                    map_user: None,
                    barrier: false,
                    relay: None,
                    pinned_root: false,
                };
                let mut c = Command::new(crate::grant::GRANT_PATH);
                c.args(spec.to_args())
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", "/tmp");
                c
            }
        }
    }
}

/// A freshly written executable can be briefly busy (ETXTBSY) when another thread forks while
/// the copy's write fd is open. The retry time stays inside the attempt's clock.
/// Copies hold this exclusively, spawns share it, so no fork runs while a copy's write fd is open.
static COPY_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn retry_busy<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut tries = 0;
    loop {
        let r = {
            let _g = COPY_LOCK.read().unwrap();
            f()
        };
        match r {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            r => return r,
        }
    }
}

fn copy_program(src: &str, dst: &Path) -> io::Result<()> {
    let _g = COPY_LOCK.write().unwrap();
    let _ = std::fs::remove_file(dst);
    std::fs::copy(src, dst)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Child apps with a line protocol
// ---------------------------------------------------------------------------

enum Rt {
    Timeout,
    Io(String),
}

struct App {
    child: Child,
    stdin: Option<ChildStdin>,
    out: OwnedFd,
    cleanup: Option<PathBuf>,
}

impl App {
    fn spawn(l: &Launcher, program: &str) -> io::Result<App> {
        let argv = vec![
            program.to_string(),
            "-c".into(),
            "while read l; do echo \"$l\"; done".into(),
        ];
        let mut child = retry_busy(|| {
            l.command(&argv)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        })?;
        let stdin = child.stdin.take();
        let out: OwnedFd = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no stdout"))?
            .into();
        Ok(App {
            child,
            stdin,
            out,
            cleanup: None,
        })
    }

    fn roundtrip(&mut self, line: &str, deadline: Instant) -> Result<(), Rt> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| Rt::Io("stdin closed".into()))?;
        writeln!(stdin, "{line}").map_err(|e| Rt::Io(e.to_string()))?;
        stdin.flush().map_err(|e| Rt::Io(e.to_string()))?;
        let mut got = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Rt::Timeout);
            }
            let mut pfd = libc::pollfd {
                fd: self.out.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = left.as_millis().min(i32::MAX as u128).max(1) as i32;
            let n = unsafe { libc::poll(&mut pfd, 1, ms) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(Rt::Io(e.to_string()));
            }
            if n == 0 {
                return Err(Rt::Timeout);
            }
            let mut b = [0u8; 1];
            let r = unsafe { libc::read(self.out.as_raw_fd(), b.as_mut_ptr().cast(), 1) };
            if r <= 0 {
                return Err(Rt::Io("app closed its output".into()));
            }
            if b[0] == b'\n' {
                return if got == line.as_bytes() {
                    Ok(())
                } else {
                    Err(Rt::Io("unexpected app output".into()))
                };
            }
            got.push(b[0]);
        }
    }

    fn stop(mut self) {
        self.stdin.take();
        let _ = self.child.wait();
        if let Some(p) = self.cleanup.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

// ---------------------------------------------------------------------------
// The benchmark
// ---------------------------------------------------------------------------

/// Faults that make the full path slow while exec stays fast (the defeat run).
#[derive(Debug, Clone, Default)]
pub struct Faults {
    pub credential_delay: Duration,
    pub readiness_delay: Duration,
    /// Every n-th attempt (by id) is refused a credential. 0 means never.
    pub credential_fail_every: u64,
    /// Every n-th queue notification is lost, so the worker recovers by polling. 0 means never.
    pub notify_loss_every: u64,
}

pub struct Config {
    pub attempts: usize,
    pub runs: u32,
    pub concurrency: NonZeroU64,
    pub timeout: Duration,
    pub poll_interval: Duration,
    pub faults: Faults,
}

impl Config {
    pub fn new(attempts: usize, runs: u32) -> Config {
        Config {
            attempts,
            runs,
            concurrency: NonZeroU64::new(8).unwrap(),
            timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(5),
            faults: Faults::default(),
        }
    }
    pub fn conditions(&self) -> [Condition; 3] {
        [
            Condition::Warm,
            Condition::Cold,
            Condition::Concurrent {
                workers: self.concurrency,
            },
        ]
    }
}

struct Admission {
    cap: usize,
    used: Mutex<usize>,
    cv: Condvar,
}

impl Admission {
    fn acquire(&self, deadline: Instant) -> bool {
        let mut used = self.used.lock().unwrap();
        while *used >= self.cap {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            used = self.cv.wait_timeout(used, left).unwrap().0;
        }
        *used += 1;
        true
    }
    fn release(&self) {
        *self.used.lock().unwrap() -= 1;
        self.cv.notify_one();
    }
}

struct Ctx<'a> {
    launcher: &'a Launcher,
    cfg: &'a Config,
    telemetry: &'a Telemetry,
    admission: Admission,
    credential: PathBuf,
}

struct Bad {
    outcome: AttemptOutcome,
}

fn failed(reason: &str) -> Bad {
    Bad {
        outcome: AttemptOutcome::Failed {
            reason: reason.into(),
        },
    }
}
fn censored(reason: &str) -> Bad {
    Bad {
        outcome: AttemptOutcome::Censored {
            reason: reason.into(),
        },
    }
}

fn us(since: Instant) -> u64 {
    since.elapsed().as_micros() as u64
}

/// Admission, credential activation (fixture), application start, readiness. Pushes one
/// independent clock per stage onto `stages`. Returns the spawn clock (`None` for a warm app).
fn prepare(
    ctx: &Ctx,
    id: u64,
    deadline: Instant,
    stages: &mut Vec<(&'static str, u64)>,
) -> Result<(Option<u64>, App), Bad> {
    let t = Instant::now();
    if !ctx.admission.acquire(deadline) {
        stages.push(("admission", us(t)));
        return Err(censored("capacity reservation timed out"));
    }
    stages.push(("admission", us(t)));

    let t = Instant::now();
    if !ctx.cfg.faults.credential_delay.is_zero() {
        std::thread::sleep(ctx.cfg.faults.credential_delay);
    }
    let refused = ctx.cfg.faults.credential_fail_every != 0
        && id.is_multiple_of(ctx.cfg.faults.credential_fail_every);
    let cred_ok = !refused && std::fs::read(&ctx.credential).is_ok();
    stages.push(("credential", us(t)));
    if !cred_ok {
        ctx.admission.release();
        return Err(failed("credential refused"));
    }

    let t = Instant::now();
    let (host, view) = ctx.launcher.cold_slot(&format!("sh-{id}"));
    if let Err(e) = copy_program("/bin/sh", &host) {
        ctx.admission.release();
        return Err(failed(&format!("program copy: {e}")));
    }
    let spawned = App::spawn(ctx.launcher, view.to_str().unwrap());
    let (spawn_us, mut app) = match spawned {
        Ok(mut a) => {
            // The launcher execs later than spawn returns, so the copy goes away after the app stops.
            a.cleanup = Some(host.clone());
            let s = us(t);
            stages.push(("spawn", s));
            (Some(s), a)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&host);
            ctx.admission.release();
            return Err(failed(&format!("spawn: {e}")));
        }
    };
    let t = Instant::now();
    if !ctx.cfg.faults.readiness_delay.is_zero() {
        std::thread::sleep(ctx.cfg.faults.readiness_delay);
    }
    let r = app.roundtrip("ready", deadline);
    stages.push(("ready", us(t)));
    ctx.admission.release();
    match r {
        Ok(()) => Ok((spawn_us, app)),
        Err(Rt::Timeout) => {
            app.stop();
            Err(censored("readiness deadline"))
        }
        Err(Rt::Io(e)) => {
            app.stop();
            Err(failed(&e))
        }
    }
}

/// The warm variant of `prepare`: the app already runs, so there is no spawn stage.
fn prepare_warm(
    ctx: &Ctx,
    id: u64,
    app: &mut App,
    deadline: Instant,
    stages: &mut Vec<(&'static str, u64)>,
) -> Result<(), Bad> {
    let t = Instant::now();
    if !ctx.admission.acquire(deadline) {
        stages.push(("admission", us(t)));
        return Err(censored("capacity reservation timed out"));
    }
    stages.push(("admission", us(t)));
    let t = Instant::now();
    if !ctx.cfg.faults.credential_delay.is_zero() {
        std::thread::sleep(ctx.cfg.faults.credential_delay);
    }
    let refused = ctx.cfg.faults.credential_fail_every != 0
        && id.is_multiple_of(ctx.cfg.faults.credential_fail_every);
    let cred_ok = !refused && std::fs::read(&ctx.credential).is_ok();
    stages.push(("credential", us(t)));
    if !cred_ok {
        ctx.admission.release();
        return Err(failed("credential refused"));
    }
    let t = Instant::now();
    if !ctx.cfg.faults.readiness_delay.is_zero() {
        std::thread::sleep(ctx.cfg.faults.readiness_delay);
    }
    let r = app.roundtrip("ready", deadline);
    stages.push(("ready", us(t)));
    ctx.admission.release();
    match r {
        Ok(()) => Ok(()),
        Err(Rt::Timeout) => Err(censored("readiness deadline")),
        Err(Rt::Io(e)) => Err(failed(&e)),
    }
}

fn record(ctx: &Ctx, run: u32, measure: Measure, cond: Condition) -> AttemptRecord {
    AttemptRecord {
        run,
        measure,
        tier: ctx.launcher.tier(),
        condition: cond,
        launch_us: None,
        prepare_to_ready_us: None,
        queue_to_first_useful_work_us: None,
        stages: Vec::new(),
        telemetry_dropped: false,
        outcome: AttemptOutcome::Succeeded,
    }
}

fn finish(ctx: &Ctx, mut rec: AttemptRecord) -> AttemptRecord {
    // The record is complete before the sink sees it. A drop only sets the flag.
    if let Some(v) = rec.primary_us() {
        rec.telemetry_dropped = ctx.telemetry.emit(rec.measure, v);
    } else {
        rec.telemetry_dropped = ctx.telemetry.emit(rec.measure, 0);
    }
    rec
}

fn launch_attempt(ctx: &Ctx, run: u32, cond: Condition, id: u64) -> AttemptRecord {
    let mut rec = record(ctx, run, Measure::Launch, cond);
    let prog = if cond == Condition::Cold {
        let (host, view) = ctx.launcher.cold_slot(&format!("true-{id}"));
        if let Err(e) = copy_program("/usr/bin/true", &host) {
            rec.outcome = AttemptOutcome::Failed {
                reason: format!("program copy: {e}"),
            };
            return finish(ctx, rec);
        }
        Some((host, view.to_string_lossy().into_owned()))
    } else {
        None
    };
    let argv = vec![prog
        .as_ref()
        .map(|p| p.1.clone())
        .unwrap_or_else(|| "/usr/bin/true".into())];
    let t = Instant::now();
    let r = retry_busy(|| {
        ctx.launcher
            .command(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    });
    let took = us(t);
    if let Some((host, _)) = prog {
        let _ = std::fs::remove_file(host);
    }
    match r {
        Ok(s) if s.success() => {
            rec.launch_us = Some(took);
            rec.stages.push(("spawn_to_exit", took));
        }
        Ok(s) => {
            rec.outcome = AttemptOutcome::Failed {
                reason: format!("exit {s}"),
            }
        }
        Err(e) => {
            rec.outcome = AttemptOutcome::Failed {
                reason: format!("spawn: {e}"),
            }
        }
    }
    finish(ctx, rec)
}

fn prepare_attempt(
    ctx: &Ctx,
    run: u32,
    cond: Condition,
    id: u64,
    warm: &mut Option<App>,
) -> AttemptRecord {
    let mut rec = record(ctx, run, Measure::PrepareToReady, cond);
    let t0 = Instant::now();
    let deadline = t0 + ctx.cfg.timeout;
    let mut stages = Vec::new();
    let res = match warm.as_mut() {
        Some(app) => prepare_warm(ctx, id, app, deadline, &mut stages).map(|_| None),
        None => prepare(ctx, id, deadline, &mut stages).map(|(s, a)| {
            a.stop();
            s
        }),
    };
    rec.stages = stages;
    match res {
        Ok(spawn) => {
            rec.launch_us = spawn;
            rec.prepare_to_ready_us = Some(us(t0));
        }
        Err(b) => rec.outcome = b.outcome,
    }
    finish(ctx, rec)
}

struct Job {
    id: u64,
    enq: Instant,
}

struct Queue {
    jobs: Mutex<(VecDeque<Job>, bool)>,
    cv: Condvar,
}

fn queue_attempt(
    ctx: &Ctx,
    run: u32,
    cond: Condition,
    job: &Job,
    warm: &mut Option<App>,
) -> AttemptRecord {
    let mut rec = record(ctx, run, Measure::QueueToFirstUsefulWork, cond);
    let deadline = job.enq + ctx.cfg.timeout;
    let mut stages = vec![("queue_wait", us(job.enq))];
    let t_prep = Instant::now();
    let res = match warm.as_mut() {
        Some(app) => prepare_warm(ctx, job.id, app, deadline, &mut stages).and_then(|_| {
            app.roundtrip("work", deadline).map_err(|e| match e {
                Rt::Timeout => censored("first useful work deadline"),
                Rt::Io(e) => failed(&e),
            })?;
            Ok(None)
        }),
        None => prepare(ctx, job.id, deadline, &mut stages).and_then(|(spawn, mut app)| {
            let r = app.roundtrip("work", deadline);
            app.stop();
            r.map_err(|e| match e {
                Rt::Timeout => censored("first useful work deadline"),
                Rt::Io(e) => failed(&e),
            })?;
            Ok(spawn)
        }),
    };
    rec.stages = stages;
    match res {
        Ok(spawn) => {
            rec.launch_us = spawn;
            rec.prepare_to_ready_us = rec
                .stages
                .iter()
                .find(|s| s.0 == "ready")
                .map(|_| us(t_prep));
            rec.queue_to_first_useful_work_us = Some(us(job.enq));
        }
        Err(b) => rec.outcome = b.outcome,
    }
    finish(ctx, rec)
}

/// Process CPU (self plus reaped children) in microseconds.
pub fn cpu_us() -> u64 {
    let mut total = 0u64;
    for who in [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN] {
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(who, &mut ru) } == 0 {
            total += (ru.ru_utime.tv_sec as u64 + ru.ru_stime.tv_sec as u64) * 1_000_000
                + ru.ru_utime.tv_usec as u64
                + ru.ru_stime.tv_usec as u64;
        }
    }
    total
}

/// One run of one condition of one measure. Returns every attempt, failures included.
pub fn run_condition(
    launcher: &Launcher,
    cfg: &Config,
    telemetry: &Telemetry,
    scratch: &Path,
    measure: Measure,
    cond: Condition,
    run: u32,
) -> Vec<AttemptRecord> {
    let workers = cond.workers();
    let credential = scratch.join("credential");
    let _ = std::fs::write(&credential, b"fixture credential");
    let ctx = Ctx {
        launcher,
        cfg,
        telemetry,
        admission: Admission {
            cap: workers,
            used: Mutex::new(0),
            cv: Condvar::new(),
        },
        credential,
    };
    let out: Mutex<Vec<AttemptRecord>> = Mutex::new(Vec::new());
    let base_id = (run as u64) * 10_000_000;

    match measure {
        Measure::Launch | Measure::PrepareToReady => {
            let next = Mutex::new(0usize);
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| {
                        let mut warm =
                            if measure == Measure::PrepareToReady && cond == Condition::Warm {
                                App::spawn(launcher, "/bin/sh").ok()
                            } else {
                                None
                            };
                        loop {
                            let i = {
                                let mut n = next.lock().unwrap();
                                if *n >= cfg.attempts {
                                    break;
                                }
                                *n += 1;
                                *n
                            };
                            let id = base_id + i as u64;
                            let rec = match measure {
                                Measure::Launch => launch_attempt(&ctx, run, cond, id),
                                _ => prepare_attempt(&ctx, run, cond, id, &mut warm),
                            };
                            out.lock().unwrap().push(rec);
                            // A warm app that died is replaced untimed. The failure stays recorded.
                            if cond == Condition::Warm && measure == Measure::PrepareToReady {
                                let dead = out
                                    .lock()
                                    .unwrap()
                                    .last()
                                    .is_some_and(|r| r.outcome != AttemptOutcome::Succeeded);
                                if dead {
                                    if let Some(a) = warm.take() {
                                        a.stop();
                                    }
                                    warm = App::spawn(launcher, "/bin/sh").ok();
                                }
                            }
                        }
                        if let Some(a) = warm {
                            a.stop();
                        }
                    });
                }
            });
        }
        Measure::QueueToFirstUsefulWork => {
            let q = Queue {
                jobs: Mutex::new((VecDeque::new(), false)),
                cv: Condvar::new(),
            };
            let done = (Mutex::new(0usize), Condvar::new());
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| {
                        let mut warm = if cond == Condition::Warm {
                            App::spawn(launcher, "/bin/sh").ok()
                        } else {
                            None
                        };
                        loop {
                            let job = {
                                let mut g = q.jobs.lock().unwrap();
                                loop {
                                    if let Some(j) = g.0.pop_front() {
                                        break Some(j);
                                    }
                                    if g.1 {
                                        break None;
                                    }
                                    // A lost notification is recovered by this poll.
                                    g = q.cv.wait_timeout(g, cfg.poll_interval).unwrap().0;
                                }
                            };
                            let Some(job) = job else { break };
                            let rec = queue_attempt(&ctx, run, cond, &job, &mut warm);
                            let bad = rec.outcome != AttemptOutcome::Succeeded;
                            out.lock().unwrap().push(rec);
                            if bad && cond == Condition::Warm {
                                if let Some(a) = warm.take() {
                                    a.stop();
                                }
                                warm = App::spawn(launcher, "/bin/sh").ok();
                            }
                            *done.0.lock().unwrap() += 1;
                            done.1.notify_all();
                        }
                        if let Some(a) = warm {
                            a.stop();
                        }
                    });
                }
                // The producer submits in rounds of `workers`, so a single worker sees serial
                // arrivals and a concurrent condition sees a burst.
                let mut submitted = 0usize;
                while submitted < cfg.attempts {
                    let batch = workers.min(cfg.attempts - submitted);
                    {
                        let mut g = q.jobs.lock().unwrap();
                        for _ in 0..batch {
                            submitted += 1;
                            let id = base_id + submitted as u64;
                            g.0.push_back(Job {
                                id,
                                enq: Instant::now(),
                            });
                            let lost = cfg.faults.notify_loss_every != 0
                                && id.is_multiple_of(cfg.faults.notify_loss_every);
                            if !lost {
                                q.cv.notify_one();
                            }
                        }
                    }
                    let mut d = done.0.lock().unwrap();
                    while *d < submitted {
                        d = done.1.wait(d).unwrap();
                    }
                }
                q.jobs.lock().unwrap().1 = true;
                q.cv.notify_all();
            });
        }
    }
    out.into_inner().unwrap()
}

/// Run `cfg.runs` runs of every condition of `measure` and summarise.
pub fn run_matrix(
    launcher: &Launcher,
    cfg: &Config,
    telemetry: &Telemetry,
    scratch: &Path,
    measure: Measure,
    raw: &mut Vec<AttemptRecord>,
) -> Vec<ConditionSummary> {
    let mut out = Vec::new();
    for cond in cfg.conditions() {
        let mut recs = Vec::new();
        let cpu0 = cpu_us();
        for run in 1..=cfg.runs {
            recs.extend(run_condition(
                launcher, cfg, telemetry, scratch, measure, cond, run,
            ));
        }
        let cpu = cpu_us() - cpu0;
        let per = if recs.is_empty() {
            None
        } else {
            Some(cpu as f64 / recs.len() as f64)
        };
        if let Some(s) = summarize(&recs, per) {
            out.push(s);
        }
        raw.extend(recs);
    }
    out
}

// ---------------------------------------------------------------------------
// Idle and storage overhead
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct IdleReport {
    pub tier: Tier,
    pub window_ms: u64,
    pub resident_kb: u64,
    pub threads: u64,
    pub processes: u64,
    pub cpu_us_in_window: u64,
    /// What idles: the process, one warm worker child, a queue poller, a telemetry collector.
    pub components: Vec<&'static str>,
    /// Not measured: relay and monitor costs, API request rates, shared-controller CPU.
    pub not_measured: Vec<&'static str>,
}

fn proc_status(pid: u32, key: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0)
}

fn proc_cpu_us(pid: u32) -> u64 {
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            let rest = &s[s.rfind(')')? + 2..];
            let f: Vec<&str> = rest.split_whitespace().collect();
            let ut: u64 = f.get(11)?.parse().ok()?;
            let st: u64 = f.get(12)?.parse().ok()?;
            Some((ut + st) * 1_000_000 / tick)
        })
        .unwrap_or(0)
}

/// Measure a running-but-idle set: a warm worker child, a queue poller and a telemetry collector.
pub fn idle_overhead(launcher: &Launcher, window: Duration) -> io::Result<IdleReport> {
    let app = App::spawn(launcher, "/bin/sh")?;
    let child = app.child.id();
    let tele = Telemetry::bounded(256, Duration::ZERO);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s2 = stop.clone();
    let poller = std::thread::spawn(move || {
        while !s2.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let me = std::process::id();
    std::thread::sleep(Duration::from_millis(200));
    let c0 = proc_cpu_us(me) + proc_cpu_us(child);
    std::thread::sleep(window);
    let c1 = proc_cpu_us(me) + proc_cpu_us(child);
    let rep = IdleReport {
        tier: launcher.tier(),
        window_ms: window.as_millis() as u64,
        resident_kb: proc_status(me, "VmRSS:") + proc_status(child, "VmRSS:"),
        threads: proc_status(me, "Threads:") + proc_status(child, "Threads:"),
        processes: 2,
        cpu_us_in_window: c1.saturating_sub(c0),
        components: vec![
            "bench process",
            "warm worker child",
            "5 ms queue poller",
            "telemetry collector",
        ],
        not_measured: vec![
            "relay and monitor costs (no relay or monitor runs in this harness)",
            "API request rate (no API server runs in this harness)",
            "shared-controller CPU (the fastenv controller is not started here)",
        ],
    };
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = poller.join();
    drop(tele);
    app.stop();
    Ok(rep)
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageReport {
    pub services: usize,
    /// Sum of file sizes as each service sees them.
    pub logical_bytes: u64,
    /// Bytes of distinct inodes (shared layers counted once), from allocated blocks.
    pub physical_bytes: u64,
    pub shared_layer_bytes: u64,
    pub writable_layer_bytes: u64,
    pub raw_log_bytes: u64,
    pub redacted_log_bytes: u64,
    pub journal_bytes: u64,
    pub volume_bytes: u64,
    /// Fixture: hard-linked layer files in a scratch directory. No real image, journal or volume
    /// of a running service was measured.
    pub tier: Tier,
}

/// Ten services share one layer by hard link. Each has a writable layer, logs, a journal and a volume.
pub fn storage_overhead(scratch: &Path, services: usize) -> io::Result<StorageReport> {
    use std::os::unix::fs::MetadataExt;
    let root = scratch.join("storage");
    let _ = std::fs::remove_dir_all(&root);
    let shared = root.join("layer");
    std::fs::create_dir_all(&root)?;
    std::fs::write(&shared, vec![7u8; 1 << 20])?;
    let (mut raw, mut red, mut jr, mut vol, mut wr) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for i in 0..services {
        let d = root.join(format!("svc{i}"));
        std::fs::create_dir_all(&d)?;
        std::fs::hard_link(&shared, d.join("layer"))?;
        std::fs::write(d.join("upper"), vec![1u8; 64 << 10])?;
        std::fs::write(d.join("raw.log"), vec![2u8; 16 << 10])?;
        std::fs::write(d.join("redacted.log"), vec![3u8; 16 << 10])?;
        std::fs::write(d.join("journal"), vec![4u8; 4 << 10])?;
        std::fs::write(d.join("volume"), vec![5u8; 128 << 10])?;
        wr += 64 << 10;
        raw += 16 << 10;
        red += 16 << 10;
        jr += 4 << 10;
        vol += 128 << 10;
    }
    let mut seen = std::collections::HashSet::new();
    let (mut logical, mut physical) = (0u64, 0u64);
    for i in 0..services {
        for e in std::fs::read_dir(root.join(format!("svc{i}")))? {
            let m = e?.metadata()?;
            logical += m.len();
            if seen.insert((m.dev(), m.ino())) {
                physical += m.blocks() * 512;
            }
        }
    }
    let _ = std::fs::remove_dir_all(&root);
    Ok(StorageReport {
        services,
        logical_bytes: logical,
        physical_bytes: physical,
        shared_layer_bytes: 1 << 20,
        writable_layer_bytes: wr,
        raw_log_bytes: raw,
        redacted_log_bytes: red,
        journal_bytes: jr,
        volume_bytes: vol,
        tier: Tier::Fixture,
    })
}

/// The defeat run: credentials and readiness are slow while exec stays fast, and the collector is
/// down. Returns (launch-only verdict, full-path verdict, summary) so the caller can assert.
pub fn defeat_run(
    launcher: &Launcher,
    scratch: &Path,
    attempts: usize,
) -> (SloVerdict, SloVerdict, ConditionSummary, ConditionSummary) {
    let mut cfg = Config::new(attempts, 1);
    cfg.faults.credential_delay = Duration::from_millis(400);
    cfg.faults.readiness_delay = Duration::from_millis(300);
    cfg.faults.credential_fail_every = 5;
    let tele = Telemetry::down();
    let cond = Condition::Concurrent {
        workers: cfg.concurrency,
    };
    let launch = run_condition(launcher, &cfg, &tele, scratch, Measure::Launch, cond, 1);
    let full = run_condition(
        launcher,
        &cfg,
        &tele,
        scratch,
        Measure::QueueToFirstUsefulWork,
        cond,
        1,
    );
    let ls = summarize(&launch, None).expect("launch records");
    let fs = summarize(&full, None).expect("full-path records");
    (
        evaluate(&LAUNCH_SLO, &ls),
        evaluate(&FULL_PATH_SLO, &fs),
        ls,
        fs,
    )
}

#[allow(dead_code)]
fn _keep(_: File) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(ok: Option<u64>, outcome: AttemptOutcome, dropped: bool) -> AttemptRecord {
        AttemptRecord {
            run: 1,
            measure: Measure::Launch,
            tier: Tier::Host,
            condition: Condition::Warm,
            launch_us: ok,
            prepare_to_ready_us: None,
            queue_to_first_useful_work_us: None,
            stages: vec![],
            telemetry_dropped: dropped,
            outcome,
        }
    }

    #[test]
    fn percentile_counts_unfinished_attempts_as_slower_than_every_success() {
        let ok = [10, 20, 30, 40];
        assert_eq!(percentile(&ok, 0, 99.0), Some(Pct::Value(40)));
        assert_eq!(percentile(&ok, 1, 99.0), Some(Pct::Censored));
        assert_eq!(percentile(&ok, 1, 50.0), Some(Pct::Value(30)));
        assert_eq!(percentile(&[], 0, 50.0), None);
    }

    #[test]
    fn dropped_telemetry_and_failures_stay_in_the_denominator() {
        let mut v = Vec::new();
        for i in 0..90 {
            v.push(rec(Some(100 + i), AttemptOutcome::Succeeded, i % 2 == 0));
        }
        for _ in 0..10 {
            v.push(rec(
                None,
                AttemptOutcome::Failed { reason: "x".into() },
                true,
            ));
        }
        let s = summarize(&v, None).unwrap();
        assert_eq!(s.attempts, 100);
        assert_eq!(s.succeeded, 90);
        assert_eq!(s.failed, 10);
        assert_eq!(s.telemetry_dropped, 55);
        assert_eq!(s.pooled_p99, Some(Pct::Censored));
        assert!(!s.meets_sample_floor);
        assert!(!evaluate(&LAUNCH_SLO, &s).pass);
    }

    #[test]
    fn a_missing_phase_is_none_not_zero() {
        let r = rec(None, AttemptOutcome::Succeeded, false);
        assert!(!r.succeeded());
        assert_eq!(r.primary_us(), None);
    }

    #[test]
    fn a_full_telemetry_queue_drops_the_sample_and_says_so() {
        let t = Telemetry::down();
        assert!(t.emit(Measure::Launch, 1));
        let t = Telemetry::bounded(1, Duration::from_millis(50));
        let dropped = (0..50).filter(|i| t.emit(Measure::Launch, *i)).count();
        assert!(dropped > 0);
    }

    #[test]
    fn storage_counts_a_shared_layer_once() {
        let d = tempfile::tempdir().unwrap();
        let r = storage_overhead(d.path(), 10).unwrap();
        assert!(r.physical_bytes < r.logical_bytes);
        assert!(r.logical_bytes >= 10 * (1 << 20));
    }

    #[test]
    fn a_small_host_matrix_runs_every_condition_and_keeps_every_attempt() {
        let d = tempfile::tempdir().unwrap();
        let l = Launcher::host(d.path());
        let mut cfg = Config::new(6, 2);
        cfg.concurrency = NonZeroU64::new(2).unwrap();
        let tele = Telemetry::bounded(4, Duration::from_millis(5));
        let mut raw = Vec::new();
        for m in [
            Measure::Launch,
            Measure::PrepareToReady,
            Measure::QueueToFirstUsefulWork,
        ] {
            let sums = run_matrix(&l, &cfg, &tele, d.path(), m, &mut raw);
            assert_eq!(sums.len(), 3);
            for s in sums {
                assert_eq!(s.attempts, 12, "{m:?} {}", s.condition);
                assert_eq!(s.attempts, s.succeeded + s.failed + s.censored);
                assert_eq!(s.succeeded, 12, "{m:?} {} failed", s.condition);
                assert!(!s.meets_sample_floor);
            }
        }
        assert_eq!(raw.len(), 3 * 3 * 12);
    }

    /// Defeat run: exec stays fast, credentials and readiness are slow, the collector is down.
    #[test]
    fn defeat_slow_credentials_fail_the_full_path_slo_while_launch_passes() {
        let d = tempfile::tempdir().unwrap();
        let l = Launcher::host(d.path());
        let (launch, full, ls, fs) = defeat_run(&l, d.path(), 24);
        assert!(launch.pass, "launch-only must pass: {:?}", launch.reasons);
        assert!(!full.pass, "full path must fail");
        // The collector was down for every attempt, and every attempt is still counted.
        assert_eq!(fs.attempts, 24);
        assert_eq!(fs.telemetry_dropped, 24);
        assert_eq!(ls.telemetry_dropped, 24);
        // Refused credentials stay as failed attempts and push p99 to the censored rank.
        assert!(fs.failed >= 4);
        assert_eq!(fs.pooled_p99, Some(Pct::Censored));
    }
}
