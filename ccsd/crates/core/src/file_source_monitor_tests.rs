//! The file source under [`Monitor`], with the durable cursor and the incident
//! pipeline unchanged: real temp files, real renames and truncations, an
//! in-process runtime. The agent log writer is a fixture and the secret is a
//! synthetic marker. Advisory evidence only.

use super::*;
use crate::file_source::FileSource;
use crate::log_source::Defeat;

struct Agent {
    path: PathBuf,
}

impl Agent {
    fn new(e: &Env) -> Agent {
        Agent {
            path: e.dir.path().join("agent.log"),
        }
    }

    fn append(&self, text: &str) {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
        f.sync_all().unwrap();
    }

    fn source(&self, e: &Env) -> FileSource {
        FileSource::new(SOURCE, &self.path, e.now(), 1 << 20)
    }
}

fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn defeat_run_a_planted_secret_in_the_file_is_an_incident_that_holds_no_secret_byte() {
    let e = env();
    let rt = stocked(&e);
    let a = Agent::new(&e);
    a.append(&format!("starting\nkey={SECRET}\n"));
    let mut m = Monitor::new(&rt, detector(), a.source(&e), MONITOR);
    m.open().unwrap();
    let pass = m.poll(e.now()).unwrap();
    assert_eq!((pass.findings, pass.stored), (1, 1));
    assert_eq!(pass.denied.len(), 1, "the leaking lease is denied");
    assert!(pass.acknowledged.is_some());
    m.close();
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
fn a_secret_split_by_rename_rotation_is_found_once_and_the_cursor_follows() {
    let e = env();
    let rt = stocked(&e);
    let a = Agent::new(&e);
    let (head, tail) = SECRET.split_at(20);
    a.append(&format!("key={head}"));
    let mut m = Monitor::new(&rt, detector(), a.source(&e), MONITOR);
    m.open().unwrap();
    assert_eq!(m.poll(e.now()).unwrap().stored, 0);
    fs::rename(&a.path, e.dir.path().join("agent.log.1")).unwrap();
    a.append(&format!("{tail}\n"));
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(
        pass.stored, 1,
        "the overlap carried the head across the rename"
    );
    assert!(pass.gaps.is_empty());
    let cur = rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap();
    assert_eq!(cur.at, pass.through);
    assert!(pass.health.is_healthy());
}

#[test]
fn copytruncate_is_journaled_as_a_gap_before_the_cursor_passes_it() {
    let e = env();
    let rt = stocked(&e);
    let a = Agent::new(&e);
    a.append("0123456789\n");
    let mut m = Monitor::new(&rt, detector(), a.source(&e), MONITOR);
    m.open().unwrap();
    m.poll(e.now()).unwrap();
    let f = fs::OpenOptions::new().write(true).open(&a.path).unwrap();
    f.set_len(0).unwrap();
    a.append(&format!("key={SECRET}\n"));
    let pass = m.poll(e.now()).unwrap();
    assert_eq!(pass.gaps.len(), 1);
    assert_eq!(pass.gaps[0].kind, GapKind::Truncated);
    assert_eq!(pass.stored, 1, "the refilled bytes are all scanned");
    let journaled = rt.monitor_gaps(MONITOR, SOURCE).unwrap();
    assert_eq!(journaled.len(), 1);
    assert_eq!(journaled[0].at, pass.from);
    assert!(pass.health.is_healthy(), "the gap was named by the receipt");
}

#[test]
fn defeat_run_without_the_gap_check_the_loss_is_never_journaled() {
    let e = env();
    let rt = stocked(&e);
    let a = Agent::new(&e);
    a.append("0123456789\n");
    let mut m = Monitor::new(&rt, detector(), a.source(&e), MONITOR);
    m.open().unwrap();
    m.poll(e.now()).unwrap();
    m.set_defeat(Defeat::SkipFileGapCheck);
    let f = fs::OpenOptions::new().write(true).open(&a.path).unwrap();
    f.set_len(0).unwrap();
    // Refilled past the old cursor, with the secret in the unserved start.
    a.append(&format!("key={SECRET}\n"));
    a.append(&"x".repeat(200));
    let pass = m.poll(e.now()).unwrap();
    assert!(pass.gaps.is_empty());
    assert!(rt.monitor_gaps(MONITOR, SOURCE).unwrap().is_empty());
    assert_eq!(
        pass.stored, 0,
        "the leak is behind the cursor and was never scanned"
    );
}

#[test]
fn an_unlinked_file_reports_unhealthy_and_the_cursor_does_not_move() {
    let e = env();
    let rt = stocked(&e);
    let a = Agent::new(&e);
    a.append("hello\n");
    let mut m = Monitor::new(&rt, detector(), a.source(&e), MONITOR);
    m.open().unwrap();
    m.poll(e.now()).unwrap();
    let before = rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap();
    fs::remove_file(&a.path).unwrap();
    assert_eq!(
        m.poll(e.now()).err(),
        Some(crate::monitor::MonitorError::Source(
            SourceFault::SourceMissing
        ))
    );
    assert_eq!(rt.monitor_cursor(MONITOR, SOURCE).unwrap().unwrap(), before);
    let h = m.report_health(e.now()).unwrap();
    assert!(!h.is_healthy());
}

#[test]
fn a_restarted_worker_resumes_the_file_from_cores_cursor() {
    let e = env();
    let rt = stocked(&e);
    let a = Agent::new(&e);
    a.append(&format!("key={SECRET}\n"));
    {
        let mut m = Monitor::new(&rt, detector(), a.source(&e), MONITOR);
        m.open().unwrap();
        assert_eq!(m.poll(e.now()).unwrap().stored, 1);
    }
    a.append("more output\n");
    let mut m = Monitor::new(&rt, detector(), a.source(&e), MONITOR);
    m.open().unwrap();
    let pass = m.poll(e.now()).unwrap();
    assert_eq!((pass.stored, pass.duplicates), (0, 0));
    assert_eq!(pass.bytes, "more output\n".len() as u64);
    assert_eq!(rt.incident_report(MONITOR).unwrap().len(), 1);
}
