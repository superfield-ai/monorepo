//! Load and backlog tests of the audit receipt deadline (ADR 0006, ADR 0024,
//! feature `ccsd-lag-threshold-load-tests`).
//!
//! Tier: local two-process, one UID, one host. It measures local I/O only: no
//! network between core, shipper, sink and verifier, and no real object store.
//! The real `ccsd` starts the real `ccsd-audit-shipper`. The real
//! `ccsd-audit-sink` and `ccsd-audit-verifier` run beside it.
//!
//! * `a_load_of_records_ships_with_receipt_lag_under_the_threshold`: producers
//!   make records at core's socket. The threshold is the 60 s receipt deadline:
//!   no operation is refused with code 22 and core never reports denial. The
//!   longest gap between receipts, the age of the oldest unacknowledged record
//!   and the backlog are printed. The record age is not bounded by the
//!   deadline: it grows whenever records are made faster than they ship.
//! * `a_large_backlog_after_a_restart_is_denied_and_recovers`: the sink is down
//!   while the records are made, core restarts, the new core is denied, and the
//!   sink returning lifts the denial. The recovery time is printed.
//! * `a_stalled_verifier_denies_and_the_next_receipt_lifts_it`: the defeat run.
//!   A verifier stopped for 70 s fails the load test's own verdict.
//!
//! The record counts are `CCSD_LOAD_RECORDS` and `CCSD_LOAD_BACKLOG`. The
//! offered rate is `CCSD_LOAD_RATE` in records a second, 0 for as fast as
//! `CCSD_LOAD_PRODUCERS` clients can go. With 500 a second or more offered,
//! the load test also requires core to make at least 380 a second at normal
//! host load (features `ccsd-core-journal-group-commit` and
//! `ccsd-load-test-grades-by-host-load`). Normal is a 1 minute load under 15 and
//! a full I/O stall under 20 percent, the highest of each sampled during the
//! run. Over either bound the test prints `not graded: load X, io Y` with the
//! measured rate and checks only code 22 and the receipt gap. Every test prints
//! one `load:` line per measurement: run with `--nocapture` to read them.

mod common;
#[path = "common/harness.rs"]
mod harness;

use std::collections::VecDeque;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ccsd_audit::sink::{AuditSink, RemoteSink};
use ccsd_core::receipt::DENY_AFTER_SECS;
use ccsd_protocol::audit_wire::{HEALTH_DENY, HEALTH_OK};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use harness::{stack, start_sink, wait_for, Stack};

/// Records of the ordinary test run. The 100 000 record run sets the variable.
const DEFAULT_RECORDS: u64 = 2_000;
const DEFAULT_BACKLOG: u64 = 2_000;
/// With at least this many records a second offered, core must make
/// [`MADE_FLOOR`] a second.
const FLOOR_APPLIES_AT: u64 = 500;
const MADE_FLOOR: f64 = 380.0;
/// Normal host load: the 1 minute load stays under this ...
const NORMAL_LOAD: f64 = 15.0;
/// ... and the full I/O stall (percent over 10 s) stays under this.
const NORMAL_IO: f64 = 20.0;
const SAMPLE: Duration = Duration::from_millis(100);

fn knob(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(v) => v
            .parse()
            .unwrap_or_else(|_| panic!("{name} is not a number")),
        Err(_) => default,
    }
}

/// The 1, 5 and 15 minute load of the host, recorded beside every measurement.
fn host_load() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .map(|t| t.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|_| "unknown".into())
}

fn exchange(c: &mut UnixStream, message: Message) -> Message {
    write_frame(
        c,
        &Frame {
            request_id: [2; 16],
            message,
        },
    )
    .unwrap();
    read_frame(c).unwrap().message
}

fn connect(sock: &Path) -> UnixStream {
    let c = UnixStream::connect(sock).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    c
}

fn prepare_message() -> Message {
    Message::SessionPrepare {
        service_id: [1; 16],
        incarnation_id: [2; 16],
        nonce: [3; 16],
        digest: [4; 32],
        job_deadline: None,
        path: "/app/db".into(),
        tier: 1,
        assurance: 0,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: None,
        scopes: vec!["connect".into()],
        destination: None,
        delivery_mode: 0,
    }
}

/// Makes `records` audit records at core's socket (one refused prepare each)
/// from `CCSD_LOAD_PRODUCERS` clients, at `rate` a second or, with 0, as fast
/// as they can. Returns how many were refused for the deadline, and the time.
fn produce(sock: &Path, records: u64, rate: u64) -> (u64, Duration) {
    let producers = knob("CCSD_LOAD_PRODUCERS", 4).max(1);
    let next = AtomicU64::new(0);
    let denied = AtomicU64::new(0);
    let start = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..producers {
            s.spawn(|| {
                let mut c = connect(sock);
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= records {
                        break;
                    }
                    if rate > 0 {
                        let due = start + Duration::from_secs_f64(i as f64 / rate as f64);
                        std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    }
                    match exchange(&mut c, prepare_message()) {
                        Message::RuntimeRefused { code: 3, .. } => {}
                        Message::RuntimeRefused { code: 22, .. } => {
                            denied.fetch_add(1, Ordering::Relaxed);
                        }
                        other => panic!("prepare: {other:?}"),
                    }
                }
            });
        }
    });
    (denied.load(Ordering::Relaxed), start.elapsed())
}

/// The share of the last 10 s in which every task waited for I/O (Linux
/// pressure stall information).
fn host_io_stall() -> String {
    std::fs::read_to_string("/proc/pressure/io")
        .ok()
        .and_then(|t| {
            let full = t.lines().find(|l| l.starts_with("full "))?;
            full.split_whitespace().nth(1).map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".into())
}

/// The 1 minute load, as a number.
fn load1() -> Option<f64> {
    std::fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The full I/O stall of the last 10 s, in percent, as a number.
fn io_full() -> Option<f64> {
    parse_io_full(&host_io_stall())
}

/// The percent in the `avg10=` field of a pressure line.
fn parse_io_full(field: &str) -> Option<f64> {
    field.strip_prefix("avg10=")?.parse().ok()
}

/// How the made-rate check was graded.
#[derive(Debug, PartialEq)]
enum Grade {
    /// Normal host load: the floor is required.
    Required,
    /// Over the bounds, or not measurable: the rate is printed only.
    NotGraded(String),
}

/// Grades the made rate by the highest load and I/O stall sampled in the run.
/// A host that could not be read is not graded: a rate check never passes
/// without a host to grade it against.
fn grade(load: Option<f64>, io: Option<f64>) -> Grade {
    match (load, io) {
        (Some(l), Some(i)) if l < NORMAL_LOAD && i < NORMAL_IO => Grade::Required,
        _ => {
            let show = |v: Option<f64>| v.map_or("unknown".to_string(), |v| format!("{v:.1}"));
            Grade::NotGraded(format!("load {}, io {}", show(load), show(io)))
        }
    }
}

/// What a client of `AuditStatus` saw, sampled every 100 ms.
#[derive(Debug, Default)]
struct Lag {
    samples: u64,
    /// The longest time the oldest unacknowledged record had been seen.
    record_lag: Duration,
    /// The longest time without an advance while records were unacknowledged.
    receipt_gap: Duration,
    /// When the longest gap was at its longest, and the host at that moment.
    worst_gap_at: String,
    /// The most unacknowledged records.
    backlog: u64,
    alerted: bool,
    denied: bool,
    /// The highest 1 minute load and full I/O stall sampled (percent).
    max_load: Option<f64>,
    max_io: Option<f64>,
    /// A sample could not be read: the run cannot be graded.
    host_unreadable: bool,
}

impl Lag {
    /// Reads the host and keeps the highest values.
    fn sample_host(&mut self) {
        match (load1(), io_full()) {
            (Some(l), Some(i)) => {
                self.max_load = Some(self.max_load.map_or(l, |m| m.max(l)));
                self.max_io = Some(self.max_io.map_or(i, |m| m.max(i)));
            }
            _ => self.host_unreadable = true,
        }
    }

    fn grade(&self) -> Grade {
        if self.host_unreadable {
            return grade(None, None);
        }
        grade(self.max_load, self.max_io)
    }
}

impl Lag {
    /// The load test's pass rule: the receipt lag stays under the deadline at
    /// which core refuses. The 10 s alert and the age of the oldest record are
    /// measured and printed, not asserted.
    fn verdict(&self) -> Result<(), String> {
        if self.denied || self.receipt_gap >= Duration::from_secs(DENY_AFTER_SECS) {
            return Err(format!(
                "core denied: no receipt for {DENY_AFTER_SECS} s ({self:?})"
            ));
        }
        Ok(())
    }
}

/// Samples core until `stop`.
fn watch(sock: &Path, stop: &AtomicBool) -> Lag {
    let mut c = connect(sock);
    let mut lag = Lag::default();
    // (when this head was first seen, the head)
    let mut heads: VecDeque<(Instant, u64)> = VecDeque::new();
    let mut waiting_since: Option<(Instant, u64)> = None;
    let start = Instant::now();
    let mut host_at = start;
    lag.sample_host();
    while !stop.load(Ordering::Relaxed) {
        if host_at.elapsed() >= Duration::from_secs(1) {
            lag.sample_host();
            host_at = Instant::now();
        }
        let Message::AuditStatus { status } = exchange(&mut c, Message::AuditStatusRequest) else {
            panic!("no audit status");
        };
        let now = Instant::now();
        let (ack, head) = (status.acknowledged, status.head);
        lag.samples += 1;
        lag.alerted |= status.health != HEALTH_OK;
        lag.denied |= status.health == HEALTH_DENY;
        lag.backlog = lag.backlog.max(head.saturating_sub(ack));
        if heads.back().is_none_or(|(_, h)| head > *h) {
            heads.push_back((now, head));
        }
        while heads.front().is_some_and(|(_, h)| *h <= ack) {
            heads.pop_front();
        }
        if let Some((seen, _)) = heads.front() {
            lag.record_lag = lag.record_lag.max(now - *seen);
        }
        if ack >= head {
            waiting_since = None;
        } else {
            match waiting_since {
                Some((since, at)) if at == ack => {
                    if now - since > lag.receipt_gap {
                        lag.receipt_gap = now - since;
                        // Read the host only for a gap worth explaining.
                        if lag.receipt_gap >= Duration::from_secs(5) {
                            lag.worst_gap_at = format!(
                                "{:.0}s into the run, acknowledged {ack}, load [{}], io full {}",
                                (now - start).as_secs_f64(),
                                host_load(),
                                host_io_stall()
                            );
                        }
                    }
                }
                _ => waiting_since = Some((now, ack)),
            }
        }
        std::thread::sleep(SAMPLE);
    }
    lag.sample_host();
    lag
}

/// Runs `body` while a watcher samples core.
fn watched<T>(s: &Stack, body: impl FnOnce() -> T) -> (T, Lag) {
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let w = scope.spawn(|| watch(&s.sock, &stop));
        // Stop the watcher even if `body` panics, or the scope never ends.
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
        stop.store(true, Ordering::Relaxed);
        let lag = w.join().expect("the watcher");
        match out {
            Ok(v) => (v, lag),
            Err(e) => std::panic::resume_unwind(e),
        }
    })
}

/// Waits until core has acknowledged its head. A long backlog needs more than
/// the short harness wait.
fn drained(s: &Stack, secs: u64) -> (u64, u64) {
    wait_for("acknowledged == head", secs, || {
        let (a, h, ..) = s.status();
        (h > 0 && a == h).then_some((a, h))
    })
}

/// The longest a catch-up may go without one more record acknowledged.
const STUCK: Duration = Duration::from_secs(180);

/// Waits until core has acknowledged its head, however long the backlog takes
/// on a loaded host. It fails only if no further record is acknowledged for
/// [`STUCK`].
fn drained_while_advancing(s: &Stack) -> (u64, u64) {
    let (mut best, mut since) = (0, Instant::now());
    loop {
        let (ack, head, ..) = s.status();
        if head > 0 && ack == head {
            return (ack, head);
        }
        if ack > best {
            (best, since) = (ack, Instant::now());
        }
        assert!(
            since.elapsed() < STUCK,
            "the catch-up stuck at acknowledged {ack} of head {head}"
        );
        std::thread::sleep(SAMPLE);
    }
}

#[test]
fn a_load_of_records_ships_with_receipt_lag_under_the_threshold() {
    let records = knob("CCSD_LOAD_RECORDS", DEFAULT_RECORDS);
    let rate = knob("CCSD_LOAD_RATE", 0);
    let s = stack("load1", false, true, true);
    s.prepare();
    s.caught_up();
    let load_before = host_load();
    let started = Instant::now();
    let ((denied, made_in, ack, head), lag) = watched(&s, || {
        let (denied, made_in) = produce(&s.sock, records, rate);
        let (ack, head) = drained(&s, 120 + records / 100);
        (denied, made_in, ack, head)
    });
    let total = started.elapsed();
    println!(
        "load: records={records} offered_rate={rate} made_in={:.1}s made_rate={:.0}/s \
         drained_in={:.1}s shipped_rate={:.0}/s max_record_lag={:.2}s max_receipt_gap={:.2}s \
         alerted={} max_backlog={} denied={denied} head={head} host_load_before=[{load_before}] \
         host_load_after=[{}] worst_gap_at=[{}]",
        made_in.as_secs_f64(),
        records as f64 / made_in.as_secs_f64(),
        total.as_secs_f64(),
        records as f64 / total.as_secs_f64(),
        lag.record_lag.as_secs_f64(),
        lag.receipt_gap.as_secs_f64(),
        lag.alerted,
        lag.backlog,
        host_load(),
        lag.worst_gap_at,
    );
    // What the shipper said, once per distinct failure.
    for line in s
        .log()
        .lines()
        .filter(|l| l.contains("ccsd-audit-shipper:"))
    {
        println!("load: {line}");
    }
    assert_eq!(denied, 0, "an operation was refused for the deadline");
    lag.verdict().unwrap();
    if rate >= FLOOR_APPLIES_AT {
        let made = records as f64 / made_in.as_secs_f64();
        match lag.grade() {
            Grade::Required => assert!(
                made >= MADE_FLOOR,
                "core made {made:.0} records a second of {rate} offered, under {MADE_FLOOR} \
                 at normal host load (max load {:.1}, max io {:.1})",
                lag.max_load.unwrap_or(f64::NAN),
                lag.max_io.unwrap_or(f64::NAN)
            ),
            Grade::NotGraded(host) => {
                println!("load: not graded: {host}, made {made:.0}/s of {rate} offered")
            }
        }
    }
    assert!(head > records);
    assert_eq!(ack, head);
    // Retention, as the sink itself lists it.
    assert_eq!(
        RemoteSink::new(&s.sink_sock).sequences(s.stream()).unwrap(),
        (1..=ack).collect::<Vec<_>>()
    );
    assert!(!s.log().contains("panicked"));
}

#[test]
fn a_large_backlog_after_a_restart_is_denied_and_recovers() {
    let records = knob("CCSD_LOAD_BACKLOG", DEFAULT_BACKLOG);
    // The verifier runs. The sink does not: nothing is retained.
    let mut s = stack("load2", false, true, false);
    let load_before = host_load();
    let (_, made_in) = produce(&s.sock, records, 0);
    let first = s.stream();
    let restart = Instant::now();
    s.restart_core();
    let restarted_in = restart.elapsed();
    // The new epoch's own records wait for a receipt, and none can come.
    assert_eq!(s.prepare(), 3, "a restarted core grants until the deadline");
    wait_for("the denial", 90, || {
        (s.status().2 == HEALTH_DENY).then_some(())
    });
    let denied_after = restart.elapsed();
    assert!(denied_after >= Duration::from_secs(DENY_AFTER_SECS - 1));
    assert_eq!(s.prepare(), 22, "a new grant is refused over the backlog");
    // The sink returns. Core stays denied until the whole earlier epoch is
    // retained and verified, then the first receipt lifts the denial.
    let back = Instant::now();
    s.sink = Some(start_sink(&s.root, &s.sink_sock));
    let limit = 180 + records / 50;
    wait_for("the first receipt after the backlog", limit, || {
        let (ack, _, health, _) = s.status();
        (ack > 0 && health != HEALTH_DENY).then_some(())
    });
    let lifted_after = back.elapsed();
    assert_eq!(s.prepare(), 3, "granting resumes after a valid receipt");
    let (ack, head) = drained(&s, limit);
    let drained_after = back.elapsed();
    let sink = RemoteSink::new(&s.sink_sock);
    let earlier = sink.sequences(first).unwrap();
    println!(
        "load: backlog={} made_in={:.1}s restart={:.2}s denied_after_restart={:.1}s \
         denial_lifted_after_sink={:.1}s caught_up_after_sink={:.1}s recovery_rate={:.0}/s \
         head={head} ack={ack} host_load_before=[{load_before}] host_load_after=[{}]",
        earlier.len(),
        made_in.as_secs_f64(),
        restarted_in.as_secs_f64(),
        denied_after.as_secs_f64(),
        lifted_after.as_secs_f64(),
        drained_after.as_secs_f64(),
        earlier.len() as f64 / lifted_after.as_secs_f64(),
        host_load(),
    );
    assert!(earlier.len() as u64 >= records);
    assert_eq!(
        earlier,
        (1..=earlier.len() as u64).collect::<Vec<_>>(),
        "the earlier epoch is retained with no gap"
    );
    assert!(!s.log().contains("panicked"));
}

#[test]
fn a_stalled_verifier_denies_and_the_next_receipt_lifts_it() {
    let stall = Duration::from_secs(70);
    let s = stack("load3", false, true, true);
    s.prepare();
    s.caught_up();
    let pid = s.verifier.pid();
    // SAFETY: SIGSTOP and SIGCONT to the exact pid of the child this test
    // started. A dropped stack kills it, stopped or not.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    let stopped = Instant::now();
    // The same load and the same watcher as the load test, at 20 a second.
    let ((denied, _), lag) = watched(&s, || produce(&s.sock, 20 * stall.as_secs(), 20));
    assert!(stopped.elapsed() >= stall - Duration::from_secs(1));
    let verdict = lag
        .verdict()
        .expect_err("a stalled verifier must fail the load test");
    println!("load: stalled verifier, refused={denied} verdict: {verdict}");
    assert!(verdict.contains("core denied"), "{verdict}");
    assert!(denied > 0, "operations were refused with code 22");
    assert_eq!(s.prepare(), 22);
    let (before, ..) = s.status();
    // SAFETY: as above.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    let resumed = Instant::now();
    wait_for("the next receipt", 600, || {
        let (ack, _, health, _) = s.status();
        (ack > before && health != HEALTH_DENY).then_some(())
    });
    println!(
        "load: stalled verifier resumed, denial lifted after {:.2}s, host_load=[{}]",
        resumed.elapsed().as_secs_f64(),
        host_load()
    );
    assert_eq!(s.prepare(), 3, "granting resumes on the next receipt");
    // The whole stall's backlog is behind: more than the short harness wait.
    let (ack, head) = drained_while_advancing(&s);
    println!(
        "load: stalled verifier caught up {:.2}s after resume, ack={ack} head={head} \
         host_load=[{}]",
        resumed.elapsed().as_secs_f64(),
        host_load()
    );
    assert!(!s.log().contains("panicked"));
}

/// The host grading itself: the defeat of the floor is a busy host that must
/// not be graded, and a normal host that must.
#[test]
fn the_made_rate_is_graded_only_at_normal_host_load() {
    assert_eq!(parse_io_full("avg10=10.26"), Some(10.26));
    assert_eq!(parse_io_full("unknown"), None);
    assert_eq!(grade(Some(7.0), Some(8.0)), Grade::Required);
    assert_eq!(grade(Some(14.9), Some(19.9)), Grade::Required);
    assert_eq!(
        grade(Some(15.0), Some(8.0)),
        Grade::NotGraded("load 15.0, io 8.0".into())
    );
    assert_eq!(
        grade(Some(7.0), Some(20.0)),
        Grade::NotGraded("load 7.0, io 20.0".into())
    );
    assert_eq!(
        grade(Some(88.0), Some(78.0)),
        Grade::NotGraded("load 88.0, io 78.0".into())
    );
    // An unreadable host is never graded.
    assert_eq!(
        grade(None, Some(1.0)),
        Grade::NotGraded("load unknown, io 1.0".into())
    );
    let mut lag = Lag {
        max_load: Some(7.0),
        max_io: Some(3.0),
        ..Lag::default()
    };
    assert_eq!(lag.grade(), Grade::Required);
    lag.host_unreadable = true;
    assert!(matches!(lag.grade(), Grade::NotGraded(_)));
}
