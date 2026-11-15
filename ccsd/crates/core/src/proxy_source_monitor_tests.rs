//! The proxy event source under [`Monitor`], with the durable cursor and the
//! incident pipeline unchanged: an in-process runtime, an in-test writer, and a
//! synthetic secret. No proxy process emits these events. Advisory evidence
//! only.

use super::*;
use crate::proxy_source::{ProxyEvent, ProxySource, ProxyStream, MAX_RECORD_BYTES};

fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn ev(i: u64, dest: &str) -> ProxyEvent {
    ProxyEvent {
        request_id: i,
        session_id: [0xab; 16],
        destination: dest.to_string(),
        status: 200,
        request_bytes: 10,
        response_bytes: 20,
        time_ms: 1_700_000_000_000,
    }
}

fn assert_secret_free(e: &Env, rt: &Runtime) {
    let store = all_bytes(&e.dir.path().join("store"));
    let shown = format!("{:?}", rt.incident_report(MONITOR).unwrap());
    for needle in [SECRET.as_bytes(), &SECRET.as_bytes()[..16], b"do-not-leak"] {
        assert!(
            !holds(&store, needle),
            "the store holds a credential fragment"
        );
        assert!(
            !holds(shown.as_bytes(), needle),
            "the report holds a fragment"
        );
    }
}

#[test]
fn a_secret_in_a_valid_destination_is_an_incident_that_holds_no_secret_byte() {
    let e = env();
    let rt = stocked(&e);
    let stream = ProxyStream::new(1 << 16);
    stream.push_event(&ev(1, "api.example.com:443")).unwrap();
    stream.push_event(&ev(2, SECRET)).unwrap();
    let src = ProxySource::new(SOURCE, stream, e.now(), 1 << 20);
    let mut m = Monitor::new(&rt, detector(), src, MONITOR);
    m.open().unwrap();
    let pass = m.poll(e.now()).unwrap();
    assert_eq!((pass.findings, pass.stored), (1, 1));
    assert_eq!(pass.denied.len(), 1, "the leaking lease is denied");
    assert!(pass.acknowledged.is_some());
    assert!(pass.gaps.is_empty());
    m.close();
    assert_secret_free(&e, &rt);
}

#[test]
fn a_secret_in_a_header_value_makes_a_malformed_record_gap_and_is_still_found_secret_free() {
    let e = env();
    let rt = stocked(&e);
    let stream = ProxyStream::new(1 << 16);
    stream.push_event(&ev(1, "api.example.com")).unwrap();
    let line = format!(
        "ccsd-proxy-event/1 2 {} h.example 200 1 1 1 Authorization: Bearer {SECRET}\n",
        "ab".repeat(16)
    );
    assert!(line.len() <= MAX_RECORD_BYTES);
    stream.push(line.as_bytes());
    let src = ProxySource::new(SOURCE, stream, e.now(), 1 << 20);
    let mut m = Monitor::new(&rt, detector(), src, MONITOR);
    m.open().unwrap();
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(
        (pass.findings, pass.stored),
        (1, 1),
        "the scanner reads raw bytes"
    );
    assert_eq!(pass.gaps.len(), 1);
    assert_eq!(pass.gaps[0].kind, GapKind::MalformedRecord);
    assert!(pass.health.is_healthy(), "the gap was named by the receipt");
    let journaled = rt.monitor_gaps(MONITOR, SOURCE).unwrap();
    assert_eq!(journaled.len(), 1);
    m.close();
    assert_secret_free(&e, &rt);
}

#[test]
fn an_overflow_is_journaled_as_a_coverage_gap_before_the_cursor_passes_it() {
    let e = env();
    let rt = stocked(&e);
    let one = ev(1, "api.example.com").encode().unwrap().len();
    let stream = ProxyStream::new(one * 3);
    let src = ProxySource::new(SOURCE, stream.clone(), e.now(), 1 << 20);
    let mut m = Monitor::new(&rt, detector(), src, MONITOR);
    m.open().unwrap();
    for i in 1..=9 {
        stream.push_event(&ev(i, "api.example.com")).unwrap();
    }
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(pass.gaps.len(), 1);
    assert_eq!(pass.gaps[0].kind, GapKind::Overflow);
    assert_eq!(pass.gaps[0].bytes_lost as usize, one * 6);
    let journaled = rt.monitor_gaps(MONITOR, SOURCE).unwrap();
    assert_eq!(journaled.len(), 1);
    assert_eq!(journaled[0].bytes_lost as usize, one * 6);
    assert!(pass.acknowledged.is_some());
    let cur = rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap();
    assert_eq!(cur.at, pass.through);
    m.close();
}
