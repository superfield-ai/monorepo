//! Lag, pause and back-pressure under [`Monitor`]: real temp files for the
//! file source, an in-test writer for the proxy queue, an in-process runtime.
//! The writers are fixtures and every secret is a synthetic marker. Advisory
//! evidence. It does not measure lag or throughput on a real workload, which
//! ADR 0006 still requires before the 30 second threshold ships.

use super::*;
use crate::file_source::FileSource;
use crate::log_source::{Defeat, MAX_LAG_SECS};
use crate::proxy_source::{Offer, ProxyEvent, ProxySource, ProxyStream};

fn append(path: &Path, text: &str) {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(text.as_bytes()).unwrap();
    f.sync_all().unwrap();
}

fn ev(i: u64) -> ProxyEvent {
    ProxyEvent {
        request_id: i,
        session_id: [0xab; 16],
        destination: "api.example.com:443".to_string(),
        status: 200,
        request_bytes: 10,
        response_bytes: 20,
        time_ms: 1_700_000_000_000,
    }
}

fn one() -> usize {
    ev(1).encode().unwrap().len()
}

// ---- lag: the resumable pause ----------------------------------------------

#[test]
fn a_mandatory_source_past_the_lag_threshold_pauses_new_sessions_and_the_pause_lifts() {
    let e = env();
    let rt = stocked(&e);
    let path = e.dir.path().join("agent.log");
    append(&path, "line one\n");
    let mut m = Monitor::new(
        &rt,
        detector(),
        FileSource::new(SOURCE, &path, e.now(), 1 << 20),
        MONITOR,
    );
    m.open().unwrap();
    m.poll(e.now()).unwrap();
    assert_eq!(rt.bind_refusal(&e), None, "caught up: sessions start");
    let live_session = bound(&e, &rt, 3);
    // The writer keeps writing and the monitor stalls past the threshold.
    append(&path, "line two\n");
    e.advance(MAX_LAG_SECS + 1);
    let h = m.report_health(e.now()).unwrap();
    assert!(matches!(h, SourceHealth::Stale { .. }), "{h:?}");
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourcePaused));
    assert_eq!(
        rt.authorize_use(APP, live_session, live(&e, 3)),
        Err(Refusal::SourcePaused),
        "the pause also stops a credential use on an existing session"
    );
    // Catching up lifts the pause by itself: nothing was denied or revoked.
    m.poll(e.now()).unwrap();
    assert_eq!(rt.bind_refusal(&e), None);
    assert!(rt.authorize_use(APP, live_session, live(&e, 3)).is_ok());
    assert!(rt.incident_report(MONITOR).unwrap().is_empty());
}

#[test]
fn a_flood_past_the_held_byte_limit_pauses_before_any_time_passes() {
    let e = env();
    let rt = stocked(&e);
    let stream = ProxyStream::new(1 << 20);
    let mut m = Monitor::new(
        &rt,
        detector(),
        ProxySource::new(SOURCE, stream.clone(), e.now(), 1024),
        MONITOR,
    );
    m.open().unwrap();
    m.poll(e.now()).unwrap();
    assert_eq!(rt.bind_refusal(&e), None);
    // A fast writer and a stalled monitor: the queue holds more than the limit.
    for i in 0..(2048 / one() as u64 + 2) {
        stream.push_event(&ev(i)).unwrap();
    }
    let h = m.report_health(e.now()).unwrap();
    assert!(matches!(h, SourceHealth::Stale { .. }), "{h:?}");
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourcePaused));
    m.poll(e.now()).unwrap();
    assert_eq!(rt.bind_refusal(&e), None);
}

#[test]
fn an_incident_freeze_is_not_the_lag_pause_and_never_lifts() {
    let e = env();
    let rt = stocked(&e);
    let path = e.dir.path().join("agent.log");
    append(&path, "start\n");
    let mut m = Monitor::new(
        &rt,
        guessing_detector(),
        FileSource::new(SOURCE, &path, e.now(), 1 << 20),
        MONITOR,
    );
    m.open().unwrap();
    m.poll(e.now()).unwrap();
    e.advance(MAX_LAG_SECS + 1);
    append(&path, "more\n");
    m.report_health(e.now()).unwrap();
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourcePaused));
    // A guessed secret freezes the source while it is also lagging.
    append(&path, "aws=AKIAIOSFODNN7EXAMPLE\n");
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(pass.frozen, vec![SOURCE.to_string()]);
    assert!(
        pass.health.is_healthy(),
        "the lag is gone, the freeze is not"
    );
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourceFrozen));
    // Neither time, nor a lag and recovery, nor healthy reports lift it.
    e.advance(MAX_LAG_SECS * 3);
    append(&path, "x\n");
    m.report_health(e.now()).unwrap();
    m.poll(e.now()).unwrap();
    m.report_health(e.now()).unwrap();
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourceFrozen));
}

#[test]
fn defeat_run_a_monitor_that_ignores_lag_still_authorizes_new_sessions_on_a_lagging_source() {
    let run = |defeat: Defeat| {
        let e = env();
        let rt = stocked(&e);
        let path = e.dir.path().join("agent.log");
        append(&path, "one\n");
        let mut m = Monitor::new(
            &rt,
            detector(),
            FileSource::new(SOURCE, &path, e.now(), 1 << 20),
            MONITOR,
        );
        m.set_defeat(defeat);
        m.open().unwrap();
        m.poll(e.now()).unwrap();
        append(&path, "two\n");
        e.advance(MAX_LAG_SECS + 1);
        m.report_health(e.now()).unwrap();
        rt.bind_refusal(&e)
    };
    assert_eq!(run(Defeat::None), Some(Refusal::SourcePaused));
    // The lag check off: the lagging mandatory source authorizes a session.
    // The assertion above is what fails without the check.
    assert_eq!(run(Defeat::IgnoreLag), None);
}

// ---- back-pressure ---------------------------------------------------------

#[test]
fn a_pausable_source_tells_the_writer_to_wait_and_loses_nothing() {
    let e = env();
    let rt = stocked(&e);
    let cap = one() * 4;
    let stream = ProxyStream::pausable(cap);
    let mut m = Monitor::new(
        &rt,
        detector(),
        ProxySource::new(SOURCE, stream.clone(), e.now(), 1 << 20),
        MONITOR,
    );
    m.open().unwrap();
    // A fast writer, a stalled monitor: only what fits is taken.
    let mut waiting = Vec::new();
    let mut written = 0usize;
    for i in 0..100 {
        let rec = ev(i).encode().unwrap();
        written += rec.len();
        if stream.offer(&rec) == Offer::Wait {
            waiting.push(rec);
        }
        assert!(stream.held_bytes() <= cap, "memory stays within the bound");
    }
    assert_eq!(waiting.len(), 96);
    assert_eq!(stream.writer_waits(), 96);
    assert!(stream.unacknowledged_drops().is_empty(), "nothing dropped");
    // The monitor drains. The writer retries what it kept and nothing is lost.
    let mut scanned = 0;
    for _ in 0..100 {
        let pass = m.poll(e.now()).unwrap();
        assert!(
            pass.gaps.is_empty(),
            "a pausable source has no coverage gap"
        );
        scanned += pass.bytes as usize;
        waiting.retain(|rec| stream.offer(rec) != Offer::Accepted);
        if waiting.is_empty() && pass.bytes == 0 {
            break;
        }
    }
    assert!(waiting.is_empty(), "the writer delivered every record");
    assert_eq!(scanned, written, "every byte was scanned exactly once");
    assert!(m.source().coverage().complete);
    assert_eq!(m.source().coverage().dropped_bytes, 0);
    assert!(rt.monitor_gaps(MONITOR, SOURCE).unwrap().is_empty());
}

#[test]
fn a_pausable_queue_refuses_a_record_that_can_never_fit_and_keeps_its_bytes() {
    let stream = ProxyStream::pausable(one());
    assert_eq!(stream.offer(&vec![b'x'; one() + 1]), Offer::TooLarge);
    assert_eq!(stream.held_bytes(), 0);
    assert_eq!(stream.writer_waits(), 0);
}

#[test]
fn an_unpausable_flood_is_bounded_counted_and_a_journaled_coverage_gap() {
    let e = env();
    let rt = stocked(&e);
    let cap = one() * 4;
    let stream = ProxyStream::new(cap);
    let mut m = Monitor::new(
        &rt,
        detector(),
        ProxySource::new(SOURCE, stream.clone(), e.now(), 1 << 30),
        MONITOR,
    );
    m.open().unwrap();
    // The writer never waits and the monitor is stalled.
    let flood = 5_000u64;
    let mut written = 0u64;
    for i in 0..flood {
        written += ev(i).encode().unwrap().len() as u64;
        stream.push_event(&ev(i)).unwrap();
        assert!(stream.held_bytes() <= cap, "memory stays within the bound");
    }
    // A record far larger than the queue does not grow it either.
    stream.push(&vec![b'y'; cap * 50]);
    assert!(stream.held_bytes() <= cap);
    // A whole record at the end lets the reader pass the lost range.
    written += ev(flood).encode().unwrap().len() as u64;
    stream.push_event(&ev(flood)).unwrap();
    assert!(stream.held_bytes() <= cap);
    // Before the monitor reads, the loss already holds new sessions back.
    m.report_health(e.now()).unwrap();
    assert_eq!(rt.bind_refusal(&e), Some(Refusal::SourcePaused));
    let total = written + (cap * 50) as u64;
    let pass = m.poll(e.now()).unwrap();
    let lost: u64 = pass.gaps.iter().map(|g| g.bytes_lost).sum();
    assert!(pass.gaps.iter().all(|g| g.kind == GapKind::Overflow));
    assert!(!pass.gaps.is_empty());
    assert_eq!(
        lost + pass.bytes + pass.held_bytes,
        total,
        "every byte is scanned, counted lost, or an unterminated tail held"
    );
    let journaled: u64 = rt
        .monitor_gaps(MONITOR, SOURCE)
        .unwrap()
        .iter()
        .map(|g| g.bytes_lost)
        .sum();
    assert_eq!(
        journaled, lost,
        "the loss is durable before the cursor passes"
    );
    let c = m.source().coverage();
    assert_eq!(c.dropped_bytes, lost);
    assert!(c.dropped_events >= flood - 4);
    assert!(
        !c.complete,
        "complete scanning is never claimed after a loss"
    );
    assert!(pass.acknowledged.is_some());
    // The gap is acknowledged: the pause lifts, the lost coverage stays recorded.
    assert_eq!(rt.bind_refusal(&e), None);
}

#[test]
fn defeat_run_an_unpausable_queue_that_drops_silently_hides_the_loss_from_core() {
    let e = env();
    let rt = stocked(&e);
    let stream = ProxyStream::new(one() * 2);
    let mut m = Monitor::new(
        &rt,
        detector(),
        ProxySource::new(SOURCE, stream.clone(), e.now(), 1 << 30),
        MONITOR,
    );
    m.set_defeat(Defeat::DropSilently);
    m.open().unwrap();
    for i in 0..50 {
        stream.push_event(&ev(i)).unwrap();
    }
    let pass = m.poll(e.now()).unwrap();
    assert!(pass.gaps.is_empty());
    assert!(
        rt.monitor_gaps(MONITOR, SOURCE).unwrap().is_empty(),
        "no gap reaches core: this is the loss the counted drops prevent"
    );
}
