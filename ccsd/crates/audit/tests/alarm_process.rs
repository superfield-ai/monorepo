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
//! * `a_restarted_verifier_alarms_for_records_retained_while_it_was_down`
//!   (feature `ccsd-m5-verifier-alarm-persisted-heights`): the frozen heights
//!   are in the verifier's 0700 state directory. The verifier is stopped, the
//!   old stream advances, the verifier restarts, and stderr and the alarm file
//!   carry the alarm once. A second restart raises nothing more.
//! * `defeat_a_verifier_that_resets_its_heights_loses_the_late_alarm`: with
//!   `--test-reset-heights` the same run raises nothing, so the test above
//!   fails against it.
//! * `a_damaged_or_missing_heights_file_refuses_receipts_and_names_the_file`.
//! * `junk_at_a_newer_incarnation_refuses_no_receipt_and_freezes_nothing`
//!   (review finding R1, feature
//!   `ccsd-review-verifier-newer-incarnation-from-authenticated-source`): junk
//!   appended through the sink socket to stream `(store, u64::MAX, 0)` neither
//!   refuses a receipt for the live stream nor changes the frozen heights, and
//!   raises one alarm, not one per record.
//! * `defeat_the_directory_name_rule_refuses_the_live_stream_for_junk`: with
//!   `--test-incarnation-by-name` the same run is refused as `OldIncarnation`.
//!
//! One UID is expected: the two processes are not two accounts.
//!
//! Not proven: two UIDs, two hosts, a pager or operator channel past stderr
//! and the file, a heights file rolled back to an older valid copy.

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
        let mut c = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-audit-sink")
                .unwrap()
                .leak(),
        );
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
        std::fs::set_permissions(vdir.join("seed"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        std::fs::write(vdir.join("key"), hex(&[0; 65])).unwrap();
        private(&vdir.join("state"));
        Rig {
            sink: RemoteSink::new(&sock),
            _sink_proc: sink_proc,
            verifier: None,
            dir: root,
        }
    }

    fn start_verifier(&mut self, skip: bool) {
        self.start_with(skip, &[]);
    }

    fn start_with(&mut self, skip: bool, extra: &[&str]) {
        self.verifier = None;
        let v = self.dir.join("v");
        let mut c = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-audit-verifier")
                .unwrap()
                .leak(),
        );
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
            "--state-dir",
            v.join("state").to_str().unwrap(),
        ]);
        c.args(extra);
        if skip {
            c.arg("--test-skip-scan").arg("1");
        }
        c.stderr(std::fs::File::create(v.join("stderr")).unwrap());
        self.verifier = Some(ready(c));
    }

    /// Pins `c`'s audit key in the verifier's key file, as an operator pins
    /// the key of a restarted core. The receipt path and the alarm thread
    /// both read it.
    fn pin(&self, c: &Chain) {
        std::fs::write(self.dir.join("v/key"), hex(&c.signer.public_key())).unwrap();
    }

    fn alarms(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("v/alarms"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// Waits until the verifier has frozen `old` at height 2 on disk. Its
    /// first scan takes longer than any fixed pause on a loaded host, and a
    /// record appended before that scan is frozen with the rest.
    fn wait_frozen(&self, old: &Chain) {
        let want = format!("{} 1 1 2\n", hex(&old.stream.store_id));
        let file = self.dir.join("v/state/frozen-heights");
        wait_for_file(&file, &want);
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.dir.join("v/stderr")).unwrap_or_default()
    }
}

fn wait_for_file(file: &Path, want: &str) {
    let end = Instant::now() + Duration::from_secs(60);
    while !std::fs::read_to_string(file)
        .unwrap_or_default()
        .contains(want)
    {
        assert!(
            Instant::now() < end,
            "{} never held {want:?}",
            file.display()
        );
        std::thread::sleep(Duration::from_millis(50));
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
    rig.pin(&new);
    rig.start_with(skip, &["--init-frozen-heights", "1"]);
    // A verifier that never scans freezes nothing to wait for.
    if skip {
        pause();
    } else {
        rig.wait_frozen(&old);
    }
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

/// Old stream of two records, new stream of one. The first verifier freezes
/// the old stream at 2, then is stopped. The old stream gets records 3 and 4
/// while no verifier runs. The second verifier starts with `extra`.
fn restart_after_gap(rig: &mut Rig, extra: &[&str]) -> Chain {
    let mut old = Chain::new(1, 2);
    let new = Chain::new(2, 1);
    for s in 1..=2 {
        rig.sink.append(old.stream, s, &old.object(s)).unwrap();
    }
    rig.sink.append(new.stream, 1, &new.object(1)).unwrap();
    rig.pin(&new);
    rig.start_with(false, &["--init-frozen-heights", "1"]);
    rig.wait_frozen(&old);
    rig.verifier = None;
    for s in 3..=4 {
        old.push();
        rig.sink.append(old.stream, s, &old.object(s)).unwrap();
    }
    rig.start_with(false, extra);
    old
}

#[test]
fn a_restarted_verifier_alarms_for_records_retained_while_it_was_down() {
    let mut rig = Rig::new("restart");
    let old = restart_after_gap(&mut rig, &[]);
    assert!(wait_alarms(&rig, 1, 20), "the late record raised no alarm");
    pause();
    let want = format!(
        "ALARM OldIncarnationAdvanced store={} incarnation=1 epoch=1 sequence=4",
        hex(&old.stream.store_id)
    );
    assert_eq!(rig.alarms(), vec![want.clone()], "once per height");
    assert_eq!(rig.stderr().matches(&want).count(), 1);
    let mode = std::fs::metadata(rig.dir.join("v/state/frozen-heights"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    // Another restart does not raise the same height again.
    rig.start_verifier(false);
    pause();
    assert_eq!(rig.alarms(), vec![want], "a restart repeated an alarm");
}

#[test]
fn defeat_a_verifier_that_resets_its_heights_loses_the_late_alarm() {
    let mut rig = Rig::new("reset");
    restart_after_gap(&mut rig, &["--test-reset-heights", "1"]);
    assert!(
        !wait_alarms(&rig, 1, 4),
        "a verifier that reset its heights alarmed"
    );
}

#[test]
fn a_damaged_or_missing_heights_file_refuses_receipts_and_names_the_file() {
    let mut rig = Rig::new("damaged");
    let old = Chain::new(1, 2);
    let new = Chain::new(2, 1);
    for s in 1..=2 {
        rig.sink.append(old.stream, s, &old.object(s)).unwrap();
    }
    rig.sink.append(new.stream, 1, &new.object(1)).unwrap();
    rig.pin(&new);
    rig.start_with(false, &["--init-frozen-heights", "1"]);
    // The damage below edits the old stream's height, so it must be on disk.
    rig.wait_frozen(&old);
    let remote = ccsd_audit::verifier_server::RemoteVerifier::new(&rig.dir.join("v.sock"));
    let ask = || remote.request(new.stream, 1, [0; 32]).unwrap_err();
    let file = rig.dir.join("v/state/frozen-heights");
    let named = file.to_str().unwrap().to_string();
    // Control: with an intact file the refusal is about the claimed hash.
    assert!(!ask().contains("FrozenHeights"), "{}", ask());
    let good = std::fs::read(&file).unwrap();
    assert!(!good.is_empty());
    // Damaged: a height is changed and the checksum no longer matches.
    let text = String::from_utf8(good.clone()).unwrap();
    std::fs::write(&file, text.replacen(" 2\n", " 9\n", 1)).unwrap();
    let e = ask();
    assert!(e.contains("FrozenHeights") && e.contains(&named), "{e}");
    // Truncated.
    std::fs::write(&file, b"").unwrap();
    let e = ask();
    assert!(e.contains("FrozenHeights") && e.contains(&named), "{e}");
    // Missing.
    std::fs::remove_file(&file).unwrap();
    let e = ask();
    assert!(e.contains("FrozenHeights") && e.contains(&named), "{e}");
    // The file is not silently recreated.
    assert!(!file.exists());
    // Restored: the refusal is about the hash again.
    std::fs::write(&file, good).unwrap();
    assert!(!ask().contains("FrozenHeights"));
}

fn junk() -> ccsd_audit::sink::StreamId {
    ccsd_audit::sink::StreamId {
        store_id: STORE,
        incarnation: u64::MAX,
        epoch: 0,
    }
}

/// A live stream of two records under the pinned key, a running verifier,
/// then junk appended to `(store, u64::MAX, 0)` through the sink socket.
/// Returns the live chain and the frozen heights file as it was before the junk.
fn live_then_junk(rig: &mut Rig, extra: &[&str]) -> (Chain, Vec<u8>) {
    let live = Chain::new(1, 2);
    for s in 1..=2 {
        rig.sink.append(live.stream, s, &live.object(s)).unwrap();
    }
    rig.pin(&live);
    let mut args = vec!["--init-frozen-heights", "1"];
    args.extend_from_slice(extra);
    rig.start_with(false, &args);
    pause();
    let heights = std::fs::read(rig.dir.join("v/state/frozen-heights")).unwrap();
    rig.sink.append(junk(), 1, b"junk record one").unwrap();
    (live, heights)
}

#[test]
fn junk_at_a_newer_incarnation_refuses_no_receipt_and_freezes_nothing() {
    let mut rig = Rig::new("junk");
    let (mut live, heights) = live_then_junk(&mut rig, &[]);
    let remote = ccsd_audit::verifier_server::RemoteVerifier::new(&rig.dir.join("v.sock"));
    let r = remote.request(live.stream, 2, live.hash(2));
    assert!(r.is_ok(), "the live stream is refused: {r:?}");
    let file = rig.dir.join("v/state/frozen-heights");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        heights,
        "frozen heights moved"
    );
    // The live stream and the junk stream both advance.
    for s in 3..=4 {
        live.push();
        rig.sink.append(live.stream, s, &live.object(s)).unwrap();
    }
    rig.sink.append(junk(), 2, b"junk record two").unwrap();
    rig.sink.append(junk(), 3, b"junk record three").unwrap();
    assert!(wait_alarms(&rig, 1, 20), "the junk stream raised no alarm");
    pause();
    pause();
    let want = format!(
        "ALARM UnverifiedStream store={} incarnation={} epoch=0",
        hex(&STORE),
        u64::MAX
    );
    assert_eq!(
        rig.alarms(),
        vec![want.clone()],
        "one alarm, not one per record"
    );
    assert_eq!(rig.stderr().matches(&want).count(), 1);
    assert!(!rig.stderr().contains("OldIncarnationAdvanced"));
    let r = remote.request(live.stream, 4, live.hash(4));
    assert!(r.is_ok(), "the live stream is refused: {r:?}");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        heights,
        "frozen heights moved"
    );
    // A restart does not raise the junk stream again.
    rig.start_verifier(false);
    pause();
    assert_eq!(rig.alarms(), vec![want]);
}

#[test]
fn defeat_the_directory_name_rule_refuses_the_live_stream_for_junk() {
    let mut rig = Rig::new("junk-defeat");
    let (live, heights) = live_then_junk(&mut rig, &["--test-incarnation-by-name", "1"]);
    let remote = ccsd_audit::verifier_server::RemoteVerifier::new(&rig.dir.join("v.sock"));
    // The test above would fail: the live stream is refused for good, and
    // the junk freezes it.
    let e = remote.request(live.stream, 2, live.hash(2)).unwrap_err();
    assert!(e.contains("OldIncarnation"), "{e}");
    let file = rig.dir.join("v/state/frozen-heights");
    let end = Instant::now() + Duration::from_secs(20);
    while std::fs::read(&file).unwrap() == heights && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(
        std::fs::read(&file).unwrap(),
        heights,
        "the live stream is frozen"
    );
}
