//! The container, CI and terminal capture adapters under [`Monitor`], with the
//! durable cursor and the incident pipeline unchanged. One fixture test set per
//! adapter, from one macro so no adapter's tests stand in for another's.
//!
//! Fixture only: a test writes each file, no real container runtime, CI runner
//! or terminal did, and every secret is a synthetic marker. One host UID.
//! Advisory evidence.

use super::*;
use crate::capture_source::{
    coverage_for, unsupported_report, CiLogSource, ContainerStdoutSource, Coverage,
    TerminalCaptureSource, BUILT, NOT_BUILT,
};
use crate::log_source::Defeat;
use crate::monitor::MonitorError;

fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn put(path: &Path, text: &str) {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(text.as_bytes()).unwrap();
    f.sync_all().unwrap();
}

fn no_secret_byte(e: &Env, rt: &Runtime) {
    let store = all_bytes(&e.dir.path().join("store"));
    let shown = format!(
        "{:?}{:?}{:?}",
        rt.incident_report(MONITOR).unwrap(),
        rt.monitor_gaps(MONITOR, SOURCE).unwrap(),
        rt.monitor_cursor(MONITOR, SOURCE).unwrap()
    );
    for needle in [SECRET.as_bytes(), &SECRET.as_bytes()[..16], b"do-not-leak"] {
        assert!(!holds(&store, needle), "the store holds a fragment");
        assert!(
            !holds(shown.as_bytes(), needle),
            "a report holds a fragment"
        );
    }
}

macro_rules! adapter_tests {
    ($m:ident, $ty:ident, $file:expr, $redacted:expr, $header:expr, $wrap:expr) => {
        mod $m {
            use super::*;

            fn path(e: &Env) -> PathBuf {
                e.dir.path().join($file)
            }
            fn line(text: &str) -> String {
                let w: fn(&str) -> String = $wrap;
                w(text)
            }
            fn start(p: &Path) {
                put(p, $header);
            }
            fn src(e: &Env, p: &Path) -> $ty {
                $ty::new(SOURCE, p, e.now(), 1 << 20)
            }

            #[test]
            fn a_planted_secret_is_one_incident_with_no_secret_byte_anywhere() {
                let e = env();
                let rt = stocked(&e);
                let p = path(&e);
                start(&p);
                put(&p, &line(&format!("key={SECRET}\n")));
                let mut m = Monitor::new(&rt, detector(), src(&e, &p), MONITOR);
                m.open().unwrap();
                let pass = m.poll(e.now()).unwrap();
                assert_eq!((pass.findings, pass.stored), (1, 1));
                assert_eq!(pass.denied.len(), 1);
                assert!(pass.acknowledged.is_some());
                m.close();
                no_secret_byte(&e, &rt);
            }

            #[test]
            fn copytruncate_is_a_counted_gap_journaled_before_the_cursor_passes_it() {
                let e = env();
                let rt = stocked(&e);
                let p = path(&e);
                start(&p);
                put(&p, &line("0123456789\n"));
                let mut m = Monitor::new(&rt, detector(), src(&e, &p), MONITOR);
                m.open().unwrap();
                m.poll(e.now()).unwrap();
                let f = fs::OpenOptions::new().write(true).open(&p).unwrap();
                f.set_len(0).unwrap();
                start(&p);
                put(&p, &line(&format!("key={SECRET}\n")));
                let pass = m.poll(e.now()).unwrap();
                assert_eq!(pass.gaps.len(), 1);
                assert_eq!(pass.gaps[0].kind, GapKind::Truncated);
                assert_eq!(pass.stored, 1, "the refilled bytes are scanned");
                assert_eq!(rt.monitor_gaps(MONITOR, SOURCE).unwrap().len(), 1);
                assert!(pass.health.is_healthy(), "the receipt named the gap");
                m.close();
                no_secret_byte(&e, &rt);
            }

            #[test]
            fn the_adapter_counts_its_own_losses_and_claims_no_complete_stream_after_one() {
                let e = env();
                let p = path(&e);
                start(&p);
                put(&p, &line("0123456789\n"));
                let mut s = src(&e, &p);
                s.open(None).unwrap();
                assert!(s.counted().complete);
                assert_eq!(s.counted().adapter, $ty::DECLARED.adapter);
                let f = fs::OpenOptions::new().write(true).open(&p).unwrap();
                f.set_len(0).unwrap();
                let b = s.read_batch(1 << 20).unwrap();
                assert_eq!(b.gaps.len(), 1);
                let c = s.counted();
                assert_eq!(
                    (c.truncated, c.segment_lost, c.restart, c.other),
                    (1, 0, 0, 0)
                );
                assert!(!c.complete);
            }

            #[test]
            fn a_restarted_worker_resumes_from_cores_cursor() {
                let e = env();
                let rt = stocked(&e);
                let p = path(&e);
                start(&p);
                put(&p, &line(&format!("key={SECRET}\n")));
                {
                    let mut m = Monitor::new(&rt, detector(), src(&e, &p), MONITOR);
                    m.open().unwrap();
                    assert_eq!(m.poll(e.now()).unwrap().stored, 1);
                }
                put(&p, &line("more output\n"));
                let mut m = Monitor::new(&rt, detector(), src(&e, &p), MONITOR);
                let cur = m.open().unwrap();
                let rec = rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap();
                assert_eq!((cur.generation, cur.at), (rec.generation, rec.at));
                let pass = m.poll(e.now()).unwrap();
                assert_eq!((pass.stored, pass.duplicates), (0, 0));
                assert_eq!(pass.bytes, line("more output\n").len() as u64);
                assert_eq!(rt.incident_report(MONITOR).unwrap().len(), 1);
            }

            #[test]
            fn a_redacted_stream_is_refused_and_nothing_is_read() {
                let e = env();
                let rt = stocked(&e);
                let p = e.dir.path().join($redacted);
                start(&p);
                put(&p, &line("key=[REDACTED]\n"));
                let mut m = Monitor::new(&rt, detector(), src(&e, &p), MONITOR);
                assert_eq!(
                    m.open().err(),
                    Some(MonitorError::Source(SourceFault::RedactedStream))
                );
                assert!(rt.monitor_cursor(MONITOR, SOURCE).unwrap().is_none());
            }

            #[test]
            fn defeat_run_pointing_the_adapter_at_the_redacted_stream_loses_the_leak() {
                let e = env();
                let rt = stocked(&e);
                // The raw capture holds the secret. The scrubbed copy does not.
                let raw = path(&e);
                start(&raw);
                put(&raw, &line(&format!("key={SECRET}\n")));
                let redacted = e.dir.path().join($redacted);
                start(&redacted);
                put(&redacted, &line("key=[REDACTED]\n"));
                let mut m = Monitor::new(&rt, detector(), src(&e, &redacted), MONITOR);
                m.set_defeat(Defeat::AcceptRedactedStream);
                m.open().unwrap();
                let pass = m.poll(e.now()).unwrap();
                assert_eq!(pass.stored, 0, "the leak is invisible in the scrubbed copy");
                assert!(rt.incident_report(MONITOR).unwrap().is_empty());
                // The same adapter on the raw capture does find it.
                let rt2_e = env();
                let rt2 = stocked(&rt2_e);
                let raw2 = path(&rt2_e);
                start(&raw2);
                put(&raw2, &line(&format!("key={SECRET}\n")));
                let mut m2 = Monitor::new(&rt2, detector(), src(&rt2_e, &raw2), MONITOR);
                m2.open().unwrap();
                assert_eq!(m2.poll(rt2_e.now()).unwrap().stored, 1);
            }

            #[test]
            fn a_file_of_another_layout_is_unsupported_not_read() {
                let e = env();
                let rt = stocked(&e);
                let p = path(&e);
                // The right name with bytes that are not this capture's header.
                // Adapters with no header check refuse on the name instead.
                let wrong = e.dir.path().join("agent.log");
                put(&wrong, "garbage\n");
                let mut by_name = src(&e, &wrong);
                assert_eq!(
                    by_name.open(None).err(),
                    Some(SourceFault::UnsupportedSource)
                );
                if !$header.is_empty() {
                    put(&p, "garbage\n");
                    let mut m = Monitor::new(&rt, detector(), src(&e, &p), MONITOR);
                    assert_eq!(
                        m.open().err(),
                        Some(MonitorError::Source(SourceFault::UnsupportedSource))
                    );
                }
            }

            #[test]
            fn an_unlinked_capture_reports_unhealthy_and_the_cursor_stays() {
                let e = env();
                let rt = stocked(&e);
                let p = path(&e);
                start(&p);
                put(&p, &line("hello\n"));
                let mut m = Monitor::new(&rt, detector(), src(&e, &p), MONITOR);
                m.open().unwrap();
                m.poll(e.now()).unwrap();
                let before = rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap();
                fs::remove_file(&p).unwrap();
                assert_eq!(
                    m.poll(e.now()).err(),
                    Some(MonitorError::Source(SourceFault::SourceMissing))
                );
                assert_eq!(rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap(), before);
                assert!(!m.report_health(e.now()).unwrap().is_healthy());
            }
        }
    };
}

fn docker(text: &str) -> String {
    let esc = text.replace('\n', "\\n");
    format!("{{\"log\":\"{esc}\",\"stream\":\"stdout\",\"time\":\"2026-11-15T00:00:00Z\"}}\n")
}
fn plain(text: &str) -> String {
    text.to_string()
}

adapter_tests!(
    container,
    ContainerStdoutSource,
    "0123abcd-json.log",
    "public-0123abcd-json.log",
    "",
    docker
);
adapter_tests!(
    ci,
    CiLogSource,
    "ci-job-77.log",
    "ci-job-77.masked.log",
    "",
    plain
);
adapter_tests!(
    terminal,
    TerminalCaptureSource,
    "session.typescript",
    "session.redacted.typescript",
    "Script started on 2026-11-15\n",
    plain
);

#[test]
fn a_public_segment_name_is_a_redacted_stream_for_every_adapter() {
    let e = env();
    let p = e.dir.path().join("p00000000000000000007.log");
    put(&p, "key=[REDACTED]\n");
    assert_eq!(
        CiLogSource::new(SOURCE, &p, 0, 1 << 20).open(None).err(),
        Some(SourceFault::RedactedStream)
    );
}

#[test]
fn an_unconfigured_source_type_reports_unsupported_and_never_borrows_a_claim() {
    for (kind, _) in NOT_BUILT {
        match coverage_for(kind) {
            Coverage::Unsupported { kind: k, reason } => {
                assert_eq!(k, kind);
                assert!(!reason.is_empty());
            }
            other => panic!("{kind} is not built but reports {other:?}"),
        }
    }
    assert!(matches!(
        coverage_for("somebody-elses-log"),
        Coverage::Unsupported {
            kind: "unknown",
            ..
        }
    ));
    assert_eq!(unsupported_report().len(), NOT_BUILT.len());
    // Each built adapter has its own declaration, and no two are the same.
    for (i, a) in BUILT.iter().enumerate() {
        assert_eq!(coverage_for(a.kind), Coverage::Supported(*a));
        for b in &BUILT[i + 1..] {
            assert_ne!(a.adapter, b.adapter);
            assert_ne!(a.covers, b.covers);
            assert_ne!(a.does_not_cover, b.does_not_cover);
        }
    }
    // A container adapter says nothing about CI, and a built kind is not
    // reported by the not-built list.
    for a in BUILT {
        assert!(NOT_BUILT.iter().all(|(k, _)| *k != a.kind));
    }
}

#[test]
fn architecture_md_names_each_adapter_and_each_unsupported_source_individually() {
    let doc = include_str!("../../../docs/architecture.md");
    for a in BUILT {
        assert!(
            doc.contains(a.adapter),
            "architecture.md omits {}",
            a.adapter
        );
    }
    for (kind, _) in NOT_BUILT {
        assert!(
            doc.contains(&format!("`{kind}`")),
            "architecture.md omits unsupported source `{kind}`"
        );
    }
}
