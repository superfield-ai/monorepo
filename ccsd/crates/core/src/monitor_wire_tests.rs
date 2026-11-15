//! The monitor messages against core's real handler with distinct UIDs.
//!
//! The process tests (`tests/monitor_process.rs`) run as one UID. These tests
//! give the handler a monitor, a responder, an administrator and a reader that
//! are four different UIDs, so the fingerprint-hiding and refusal rules are
//! shown against the same code the daemon dispatches to. Every frame is
//! encoded and decoded on the way in and on the way out. The files are real, the
//! credentials are synthetic markers, and no socket is opened.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use ccsd_protocol::monitor_wire::{IncidentViewWire, PROVIDER_UNSUPPORTED};
use ccsd_protocol::{Frame, Message};
use ccsd_scanner::{Detector, Fingerprints};
use zeroize::Zeroizing;

use super::*;
use crate::file_source::FileSource;
use crate::monitor::{Monitor, MonitorError};
use crate::monitor_core::{MonitorCore, MonitorWire};
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, RuleKind};
use crate::runtime::{Config, Evidence, MonitorFault, SessionIds};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const MONITOR: u32 = 4000;
const READER: u32 = 5000;
const SOURCE: &str = "agent-log";
const SECRET: &str = "SYNTHETIC-STATIC-KEY-7f3a91c2d4e6b8a05c1f-do-not-leak";
const KEY: [u8; 32] = [0x5a; 32];

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
    }
}

impl Env {
    fn runtime(&self) -> Arc<Runtime> {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(&self.dir.path().join("store"), STORE);
        fs::create_dir_all(&c.dir).unwrap();
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.monitors = BTreeSet::from([MONITOR]);
        c.mandatory_sources = BTreeSet::from([SOURCE.to_string()]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        let rt = Runtime::bootstrap(c).unwrap();
        let p = policy(vec![rule(
            "app",
            RuleKind::Allow,
            "/app/**",
            Constraints {
                max_local_lifetime_secs: Some(60),
                ..Default::default()
            },
        )]);
        rt.apply_policy(ADMIN, &p.encode()).unwrap();
        Arc::new(rt)
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    fn session(&self, rt: &Runtime) -> [u8; 16] {
        let ids = SessionIds {
            service_id: [3; 16],
            incarnation_id: [103; 16],
            nonce: [53; 16],
            digest: [10; 32],
            job_deadline: None,
        };
        let mut r = request();
        r.destination = None;
        r.upstream_lifetime_secs = None;
        r.local_lifetime_secs = 60;
        let id = rt.prepare_session(APP, ids, r).unwrap();
        rt.report_source_health(MONITOR, SOURCE, true).unwrap();
        rt.bind_session(
            APP,
            id,
            Evidence {
                incarnation_id: [103; 16],
                nonce: [53; 16],
                service_id: [3; 16],
                digest: [10; 32],
                observed_at: self.now(),
            },
        )
        .unwrap();
        id
    }

    fn log(&self, text: &str) -> std::path::PathBuf {
        let p = self.dir.path().join("agent.log");
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&p)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
        p
    }
}

/// Frames in and out, so the wire shapes are what is tested.
fn via_frames(rt: &Runtime, uid: u32, m: Message, defeat: Defeat) -> Result<Message, Refusal> {
    let f = Frame {
        request_id: [1; 16],
        message: m,
    };
    let m = Frame::decode_payload(&f.encode_payload()).unwrap().message;
    let reply = serve_with(rt, uid, m, defeat)?;
    let f = Frame {
        request_id: [1; 16],
        message: reply,
    };
    Ok(Frame::decode_payload(&f.encode_payload()).unwrap().message)
}

fn ask(rt: &Runtime, uid: u32, m: Message) -> Result<Message, Refusal> {
    via_frames(rt, uid, m, Defeat::None)
}

fn report(rt: &Runtime, uid: u32) -> Vec<IncidentViewWire> {
    match ask(rt, uid, Message::IncidentReportRequest).unwrap() {
        Message::IncidentReport { incidents } => incidents,
        other => panic!("{other:?}"),
    }
}

/// A monitor that reaches core only through the wire handler, as the monitor UID.
fn wire_monitor(rt: &Arc<Runtime>) -> MonitorWire {
    let rt = Arc::clone(rt);
    MonitorWire::over(move |m| {
        via_frames(&rt, MONITOR, m, Defeat::None).map_err(|r| MonitorError::Wire(format!("{r:?}")))
    })
}

/// Runs one monitor pass over a log holding `text`, through the wire. `known`
/// registers the secret for that lease, otherwise only patterns can hit.
fn scan(e: &Env, rt: &Arc<Runtime>, text: &str, known: Option<[u8; 16]>) {
    let mut fp = Fingerprints::new(KEY);
    if let Some(lease) = known {
        let mut s = Zeroizing::new(SECRET.as_bytes().to_vec());
        fp.register(lease, &mut s).unwrap();
    }
    let path = e.log(text);
    let wire = wire_monitor(rt);
    let det = Detector::new(fp).with_vendor_patterns();
    let src = FileSource::new(SOURCE, &path, e.now(), 1 << 20);
    let mut m = Monitor::new(&wire, det, src, MONITOR);
    m.open().unwrap();
    m.poll(e.now()).unwrap();
}

#[test]
fn only_a_monitor_or_a_responder_is_shown_the_fingerprint_and_the_rest_see_none() {
    let e = env();
    let rt = e.runtime();
    let lease = e.session(&rt);
    scan(&e, &rt, &format!("one\n{SECRET}\n"), Some(lease));
    let seen = |uid| report(&rt, uid);
    for uid in [MONITOR, RESPONDER] {
        let rows = seen(uid);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].fingerprint.is_some(), "UID {uid} must see it");
    }
    for uid in [ADMIN, APP, READER] {
        let rows = seen(uid);
        assert_eq!(rows.len(), 1, "every local reader gets the report");
        assert_eq!(rows[0].fingerprint, None, "UID {uid} must not see it");
    }
    // Everything else in the row is the same for every reader.
    let mut a = seen(READER);
    let mut b = seen(RESPONDER);
    b[0].fingerprint = None;
    a[0].fingerprint = None;
    assert_eq!(a, b);
    assert_eq!(a[0].lease, Some(lease));
    assert!(a[0].local_denied);
    assert_eq!(a[0].provider, PROVIDER_UNSUPPORTED);
}

#[test]
fn defeat_run_a_reader_handed_the_monitors_view_reads_the_fingerprint() {
    // The assertion of the test above is sensitive: with the rule switched off
    // (core reads the report as the monitor, whoever asks) a plain reader is
    // shown the fingerprint, so the test above would fail.
    let e = env();
    let rt = e.runtime();
    let lease = e.session(&rt);
    scan(&e, &rt, &format!("one\n{SECRET}\n"), Some(lease));
    let m = via_frames(
        &rt,
        READER,
        Message::IncidentReportRequest,
        Defeat::ReportAsMonitor(MONITOR),
    )
    .unwrap();
    let Message::IncidentReport { incidents } = m else {
        panic!("{m:?}")
    };
    assert!(
        incidents[0].fingerprint.is_some(),
        "the defeated rule shows the reader the fingerprint"
    );
    // And without the defeat the same reader sees none.
    assert_eq!(report(&rt, READER)[0].fingerprint, None);
}

#[test]
fn rotation_work_is_refused_to_a_reader_and_read_by_a_responder_a_monitor_and_an_admin() {
    let e = env();
    let rt = e.runtime();
    let lease = e.session(&rt);
    scan(&e, &rt, &format!("one\n{SECRET}\n"), Some(lease));
    for uid in [APP, READER] {
        assert_eq!(
            ask(&rt, uid, Message::RotationWorkRequest),
            Err(Refusal::Unauthorized),
            "UID {uid}"
        );
    }
    for uid in [RESPONDER, MONITOR, ADMIN] {
        let Message::RotationWork { items } = ask(&rt, uid, Message::RotationWorkRequest).unwrap()
        else {
            panic!("no rotation work for {uid}");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].lease, lease);
        assert_eq!(items[0].sources, vec![SOURCE.to_string()]);
        assert!(items[0].local_denied);
        assert_eq!(items[0].provider, PROVIDER_UNSUPPORTED);
    }
}

#[test]
fn an_unattributed_hit_freezes_its_source_and_any_reader_may_list_the_frozen_sources() {
    let e = env();
    let rt = e.runtime();
    scan(&e, &rt, &format!("ghp_{}\n", "q".repeat(40)), None);
    for uid in [READER, APP, RESPONDER, MONITOR] {
        let Message::FrozenSources { sources } =
            ask(&rt, uid, Message::FrozenSourcesRequest).unwrap()
        else {
            panic!()
        };
        assert_eq!(sources, vec![SOURCE.to_string()], "UID {uid}");
    }
    // A hit that names no lease has nothing to rotate.
    let Message::RotationWork { items } =
        ask(&rt, RESPONDER, Message::RotationWorkRequest).unwrap()
    else {
        panic!()
    };
    assert!(items.is_empty());
    let rows = report(&rt, READER);
    assert_eq!(rows[0].lease, None);
    assert_eq!(rows[0].fingerprint, None);
}

#[test]
fn the_monitor_calls_are_refused_to_every_uid_that_is_not_a_monitor() {
    let e = env();
    let rt = e.runtime();
    let calls = || {
        let c = ccsd_protocol::monitor_wire::MonitorCursorWire {
            source: SOURCE.into(),
            generation: 1,
            segment: 0,
            offset: 10,
            incidents: 0,
        };
        vec![
            Message::MonitorCursorRequest {
                source: SOURCE.into(),
            },
            Message::MonitorRecordIncidents {
                incidents: vec![ccsd_protocol::monitor_wire::MonitorIncidentWire {
                    source: SOURCE.into(),
                    generation: 1,
                    segment: 0,
                    offset: 1,
                    length: 40,
                    fingerprint: [1; 32],
                    lease: None,
                    detector_version: 1,
                }],
            },
            Message::MonitorRecordGap {
                gap: ccsd_protocol::monitor_wire::MonitorGapWire {
                    source: SOURCE.into(),
                    generation: 1,
                    segment: 0,
                    offset: 1,
                    bytes_lost: 4,
                    kind: 1,
                },
            },
            Message::MonitorAckCursor {
                cursor: c,
                incidents: vec![],
            },
        ]
    };
    for uid in [RESPONDER, ADMIN, APP, READER] {
        for m in calls() {
            assert_eq!(
                ask(&rt, uid, m.clone()),
                Err(Refusal::Unauthorized),
                "UID {uid} {m:?}"
            );
        }
    }
    // Nothing was stored by the refused calls.
    assert!(report(&rt, MONITOR).is_empty());
    assert!(matches!(
        ask(&rt, MONITOR, calls().remove(0)),
        Ok(Message::MonitorCursor { cursor: None })
    ));
    // A source nobody registered is refused even for the monitor.
    assert_eq!(
        ask(
            &rt,
            MONITOR,
            Message::MonitorCursorRequest {
                source: "unregistered".into()
            }
        ),
        Err(Refusal::Monitor(MonitorFault::UnknownSource))
    );
}

#[test]
fn a_gap_kind_this_build_does_not_know_is_named_to_a_monitor_and_hidden_from_the_rest() {
    let e = env();
    let rt = e.runtime();
    let m = || Message::MonitorRecordGap {
        gap: ccsd_protocol::monitor_wire::MonitorGapWire {
            source: SOURCE.into(),
            generation: 1,
            segment: 0,
            offset: 1,
            bytes_lost: 4,
            kind: 250,
        },
    };
    // The monitor learns what was wrong with its request, not that it lacks
    // the right (it has it).
    let named = Err(Refusal::Monitor(MonitorFault::UnknownGapKind));
    assert_eq!(ask(&rt, MONITOR, m()), named);
    assert_eq!(Refusal::Monitor(MonitorFault::UnknownGapKind).code(), 62);
    // Any other UID is refused as before and learns nothing about kinds.
    for uid in [RESPONDER, ADMIN, APP, READER] {
        assert_eq!(ask(&rt, uid, m()), Err(Refusal::Unauthorized), "UID {uid}");
    }
}

#[test]
fn a_monitor_over_cores_wire_resumes_from_cores_cursor_and_stores_the_leak_once() {
    let e = env();
    let rt = e.runtime();
    let lease = e.session(&rt);
    let path = e.log(&format!("one\n{SECRET}\n"));
    let mut fp = Fingerprints::new(KEY);
    let mut s = Zeroizing::new(SECRET.as_bytes().to_vec());
    fp.register(lease, &mut s).unwrap();
    let det = Detector::new(fp).with_vendor_patterns();
    let wire = wire_monitor(&rt);

    // The first process.
    let src = FileSource::new(SOURCE, &path, e.now(), 1 << 20);
    let mut m = Monitor::new(&wire, det.clone(), src, MONITOR);
    assert_eq!(m.open().unwrap().at.offset, 0);
    let pass = m.poll(e.now()).unwrap();
    assert_eq!((pass.stored, pass.duplicates), (1, 0));
    assert_eq!(pass.denied.len(), 1);
    drop(m);

    // A new process owns nothing: its cursor is core's.
    e.log("two\n");
    let src = FileSource::new(SOURCE, &path, e.now(), 1 << 20);
    let mut m = Monitor::new(&wire, det.clone(), src, MONITOR);
    let at = m.open().unwrap().at.offset;
    assert!(at > 0, "the restarted monitor opened at the start");
    assert_eq!(
        wire.monitor_cursor(MONITOR, SOURCE)
            .unwrap()
            .unwrap()
            .at
            .offset,
        at
    );
    let pass = m.poll(e.now()).unwrap();
    // The new bytes hold no leak. The overlap re-scans the old one, which
    // is not stored a second time.
    assert_eq!((pass.stored, pass.duplicates), (0, 0));
    assert_eq!(report(&rt, READER).len(), 1);
}
