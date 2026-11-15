//! AR-06: a running verifier raises the old-incarnation alarm (ADR 0010, ADR
//! 0023, ADR 0024, feature `ccsd-m5-verifier-alarm-process`).
//!
//! Tier: advisory, local two-process, ONE UID. The real `ccsd-audit-sink` and
//! the real `ccsd-audit-verifier --serve --alarm-file` run as separate
//! processes of the test's own UID. They are separated by process, 0700
//! directory, socket and key only. Two streams of one store: incarnation 1 and
//! incarnation 2. The old stream advances after the newer one appeared.
//!
//! * `a_running_verifier_alarms_when_an_old_incarnation_advances`: stderr and
//!   the 0600 alarm file carry one line, once per height.
//! * `defeat_a_verifier_that_never_scans_raises_nothing`: with
//!   `--test-skip-scan` the same run raises nothing, so the first test fails
//!   against it.
//! * `a_restarted_verifier_does_not_keep_frozen_heights`: states the documented
//!   limit: the frozen heights are in memory.
//!
//! Not proven: two UIDs, two hosts, a pager or operator channel past stderr
//! and the file, a persisted frozen height.

mod common;
use common::*;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ccsd_audit::sink::{hex, AuditSink, RemoteSink};

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn private(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn ready(mut c: Command) -> Proc {
    let mut child = c.stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    Proc(child)
}

struct Rig {
    sink: RemoteSink,
    _sink_proc: Proc,
    verifier: Option<Proc>,
    dir: PathBuf,
}

impl Rig {
    fn new(name: &str) -> Self {
        let root = scratch(name);
        let sdir = root.join("s");
        private(&sdir);
        let sock = root.join("sink.sock");
        let mut c = Command::new(env!("CARGO_BIN_EXE_ccsd-audit-sink"));
        c.args([
            "--dir",
            sdir.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
        ]);
        let sink_proc = ready(c);
        let vdir = root.join("v");
        private(&vdir);
        std::fs::write(vdir.join("seed"), hex(&[5; 32])).unwrap();
        Rig {
            sink: RemoteSink::new(&sock),
            _sink_proc: sink_proc,
            verifier: None,
            dir: root,
        }
    }

    fn start_verifier(&mut self, skip: bool) {
        self.verifier = None;
        let v = self.dir.join("v");
        let mut c = Command::new(env!("CARGO_BIN_EXE_ccsd-audit-verifier"));
        c.args([
            "--serve",
            self.dir.join("v.sock").to_str().unwrap(),
            "--sink",
            self.dir.join("sink.sock").to_str().unwrap(),
            "--seed-file",
            v.join("seed").to_str().unwrap(),
            "--key-id",
            &hex(&[4; 16]),
            "--audit-key-file",
            v.join("key").to_str().unwrap(),
            "--alarm-file",
            v.join("alarms").to_str().unwrap(),
            "--scan-interval-ms",
            "100",
        ]);
        if skip {
            c.arg("--test-skip-scan").arg("1");
        }
        c.stderr(std::fs::File::create(v.join("stderr")).unwrap());
        self.verifier = Some(ready(c));
    }

    fn alarms(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("v/alarms"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.dir.join("v/stderr")).unwrap_or_default()
    }
}

fn pause() {
    std::thread::sleep(Duration::from_millis(1200));
}

/// Old stream of two records, new stream of one. The verifier starts and
/// freezes the old stream. Then the old stream advances to a third record.
fn advance_old(rig: &mut Rig, skip: bool) -> Chain {
    let mut old = Chain::new(1, 2);
    let new = Chain::new(2, 1);
    for s in 1..=2 {
        rig.sink.append(old.stream, s, &old.object(s)).unwrap();
    }
    rig.sink.append(new.stream, 1, &new.object(1)).unwrap();
    rig.start_verifier(skip);
    pause();
    assert!(rig.alarms().is_empty(), "alarm before any advance");
    old.push();
    rig.sink.append(old.stream, 3, &old.object(3)).unwrap();
    old
}

fn wait_alarms(rig: &Rig, n: usize, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if rig.alarms().len() >= n {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn a_running_verifier_alarms_when_an_old_incarnation_advances() {
    let mut rig = Rig::new("alarm");
    let mut old = advance_old(&mut rig, false);
    assert!(wait_alarms(&rig, 1, 20), "no alarm raised by the process");
    pause();
    let want = format!(
        "ALARM OldIncarnationAdvanced store={} incarnation=1 epoch=1 sequence=3",
        hex(&old.stream.store_id)
    );
    assert_eq!(rig.alarms(), vec![want.clone()], "once per height");
    assert_eq!(rig.stderr().matches(&want).count(), 1);
    let mode = std::fs::metadata(rig.dir.join("v/alarms"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    // A new height raises a new alarm.
    old.push();
    rig.sink.append(old.stream, 4, &old.object(4)).unwrap();
    assert!(wait_alarms(&rig, 2, 20));
    assert!(rig.alarms()[1].ends_with("sequence=4"));
}

#[test]
fn defeat_a_verifier_that_never_scans_raises_nothing() {
    let mut rig = Rig::new("defeat");
    advance_old(&mut rig, true);
    assert!(
        !wait_alarms(&rig, 1, 4),
        "a verifier that never scans alarmed"
    );
    assert!(!rig.stderr().contains("ALARM"));
}

#[test]
fn a_restarted_verifier_does_not_keep_frozen_heights() {
    let mut rig = Rig::new("restart");
    let mut old = advance_old(&mut rig, false);
    assert!(wait_alarms(&rig, 1, 20));
    // Restart: the old stream, at height 3, is frozen anew at 3.
    std::fs::remove_file(rig.dir.join("v/alarms")).unwrap();
    rig.start_verifier(false);
    pause();
    assert!(
        rig.alarms().is_empty(),
        "documented limit: heights are not kept"
    );
    old.push();
    rig.sink.append(old.stream, 4, &old.object(4)).unwrap();
    assert!(
        wait_alarms(&rig, 1, 20),
        "a new height after restart alarms"
    );
}
