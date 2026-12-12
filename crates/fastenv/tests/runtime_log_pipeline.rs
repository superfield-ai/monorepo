// runtime_log_pipeline.rs — the capture spool, the privileged monitor
// subscription and the redacted public stream, driven end to end by real
// operating-system processes (feature `fastenv-runtime-log-pipeline`).
//
// Canonical docs:
//   - docs/technical/runtime-architecture/08-telemetry-anomaly.md ("Log capture,
//     detection, and public redaction")
//   - ccsd/docs/adr/0006-monitoring.md
//   - crates/fastenv/docs/service-seam.md ("The log pipeline, as implemented")
//
// What is real here. The workload is a separate operating-system process
// (`/bin/sh`) that prints planted credential fixtures to a real pipe, and the
// capture reads that pipe. The worker that captures, scans, acknowledges and
// publishes is itself a separate operating-system process, started from this
// test binary. Every raw segment, every public segment, the pipeline's state
// file and the monitor's own incident store are fsynced to real files; the
// pipeline's state file and the admission ledger each take their own flock, so
// only one process holds the spool at a time. A worker that is told to crash
// stops dead with `_exit` at a named durable boundary, with nothing flushed and
// no destructor run, and the next worker reconciles from what is on disk.
//
// What is a fixture. The leak detector's fingerprint set, which CCSD owns in
// the real system (`ccsd-container-log-adapter`), is registered here by the
// test; and the monitor loop is this file's, because CCSD's adapter does not
// exist. The run therefore proves the capture, the subscription, the
// acknowledgment, the redaction, the bounds, the durability and the refusals.
// It proves no containment, no profile and no CCSD incident handling, and it is
// developer-host (advisory) evidence, never grant-tier proof.
//
// Defeat runs, at the end of this file:
//   - `defeat_run_feeding_the_monitor_only_redacted_output_loses_the_incident`
//     serves the monitor the public stream, which is what reusing the ordinary
//     `logs` API would do. Every planted credential is gone from what it
//     scans, so the incident is lost; undefeated it finds all of them.
//   - `defeat_run_interchanging_raw_and_public_offsets_replays_the_wrong_bytes`
//     lets one cursor address either stream. A replay from a raw offset then
//     returns the public stream's bytes at that number; undefeated it is
//     refused by name.

use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use fastenv::backend::{IncarnationId, LogCursor};
use fastenv::journal::SystemClock;
use fastenv::log_pipeline::detect::{Fingerprints, Redactor};
use fastenv::log_pipeline::{
    CaptureGap, CaptureOutcome, CrashPoint, Defeat, GapRecord, Incident, MonitorEnrollment,
    MonitorHealth, MonitorPolicy, Monitoring, Pipeline, PublicLogCursor, RawMonitorCursor, Receipt,
    Restored, Settings, CRASH_EXIT,
};
use fastenv::quota::admission::{DomainConfig, Ledger, Resources, DOMAIN};
use serde_json::{json, Value};

/// The planted credential. Every fixture below is this one secret in another
/// shape, so one lease covers them all.
const SECRET: &str = "sk-live-7f3a9c21d4e6b8a05c1f2e3d4b5a6978";
const LEASE: &str = "lease-planted-1";
const KEY: [u8; 32] = [0x5au8; 32];
const NODE: &str = "grant-root";
const AUTH: &str = "operator-configured-monitor-enrollment";
const DETECTOR: &str = "fastenv-detect-1";

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn base64_of(s: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(s)
}

fn hex_of(s: &str) -> String {
    hex::encode(s)
}

// ---- what the workload prints -----------------------------------------------

/// The shell the workload really is. Each fixture is the same secret in another
/// shape, and `split` puts a newline in the middle of it so no single write and
/// no single line holds it whole.
fn workload_script() -> String {
    let b64 = base64_of(SECRET);
    let hexed = hex_of(SECRET);
    format!(
        concat!(
            "printf 'build start\\n';",
            "printf 'plain={}\\n';",
            "printf 'b64={}\\n';",
            "printf 'hex={}\\n';",
            "printf 'split={}';",
            "printf '\\n{} tail\\n';",
            "printf 'build done\\n';"
        ),
        SECRET,
        b64,
        hexed,
        &SECRET[..9],
        &SECRET[9..]
    )
}

/// Output with no credential in it at all, repeated until the spool cannot
/// hold it.
fn flood_script(lines: usize) -> String {
    format!(
        "i=0; while [ $i -lt {lines} ]; do printf 'line %s {}\\n' $i; i=$((i+1)); done; printf 'build done\\n';",
        "f".repeat(100)
    )
}

// ---- the fixture -------------------------------------------------------------

struct Fx {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
}

impl Fx {
    fn new(tag: &str) -> Fx {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix(&format!("fe-logp-{tag}-"))
            .tempdir_in(&base)
            .unwrap();
        Fx {
            dir: tmp.path().to_path_buf(),
            _tmp: tmp,
        }
    }

    fn report_path(&self, n: u64) -> PathBuf {
        self.dir.join(format!("report-{n}.json"))
    }

    /// Run one worker as its own operating-system process and return what it
    /// reported, plus its exit status.
    fn worker(&self, n: u64, env: &[(&str, &str)]) -> (Option<Value>, i32) {
        let report = self.report_path(n);
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "runtime_log_pipeline_worker_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_LP_WORKER", "1")
        .env("FASTENV_LP_DIR", &self.dir)
        .env("FASTENV_LP_REPORT", &report)
        .env("FASTENV_LP_INC", uuid(1))
        .stdin(Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let status = cmd.status().expect("run the worker");
        let code = status.code().unwrap_or(-1);
        let value = std::fs::read_to_string(&report)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        (value, code)
    }

    /// Open the pipeline in this test process, after every worker is gone. The
    /// flock the worker held is released with it, so this is the ordinary
    /// restart path.
    fn inspect(&self) -> (Pipeline, Restored) {
        open_pipeline(&self.dir, &settings_from_env_or_default())
    }
}

fn settings_from_env_or_default() -> Settings {
    let mut s = Settings::new(NODE);
    s.max_segment_bytes = env_u64("FASTENV_LP_SEGMENT", 128);
    s.max_raw_bytes = env_u64("FASTENV_LP_MAX_RAW", 8192);
    s.max_public_bytes = env_u64("FASTENV_LP_MAX_PUBLIC", 16384);
    s.overlap_bytes = env_u64("FASTENV_LP_OVERLAP", 96);
    s.max_record_bytes = env_u64("FASTENV_LP_MAX_RECORD", 512);
    s.monitor_lag_ms = env_u64("FASTENV_LP_LAG_MS", 30_000);
    s.monitor_authorization = AUTH.to_owned();
    s
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn fingerprints() -> Fingerprints {
    let mut f = Fingerprints::new(KEY);
    f.register(LEASE, SECRET.as_bytes())
        .expect("the planted lease");
    f
}

fn capacity() -> Resources {
    Resources {
        memory_bytes: 8 << 30,
        cpu_millis: 8_000,
        pids: 4_096,
        containers: 32,
        pulls: 4,
        expanded_bytes: 1 << 34,
        writable_bytes: 1 << 34,
        log_bytes: 1 << 22,
        records: 1 << 16,
        streams: 16,
        connections: 64,
        network_buffer_bytes: 1 << 24,
    }
}

fn reserve() -> Resources {
    Resources {
        memory_bytes: 1 << 28,
        cpu_millis: 500,
        pids: 64,
        containers: 1,
        pulls: 1,
        expanded_bytes: 1 << 28,
        writable_bytes: 1 << 28,
        log_bytes: 1 << 16,
        records: 256,
        streams: 2,
        connections: 4,
        network_buffer_bytes: 1 << 16,
    }
}

fn open_pipeline(dir: &Path, settings: &Settings) -> (Pipeline, Restored) {
    let (p, restored, _) = open_pipeline_and_ledger(dir, settings);
    (p, restored)
}

fn open_pipeline_and_ledger(dir: &Path, settings: &Settings) -> (Pipeline, Restored, Arc<Ledger>) {
    let config = DomainConfig {
        capacity: capacity(),
        control_plane: reserve(),
        headroom: reserve(),
    };
    let ledger = Ledger::open(&dir.join("admission"), config).expect("open the ledger");
    if ledger.usage(NODE).is_none() {
        ledger
            .add_grant(DOMAIN, NODE, config.work_budget().expect("a work budget"))
            .expect("the grant");
    }
    let ledger = Arc::new(ledger);
    let (p, restored) = Pipeline::open(
        &dir.join("logs"),
        Arc::clone(&ledger),
        Arc::new(SystemClock),
        Redactor::new(fingerprints()),
        settings.clone(),
    )
    .expect("open the pipeline");
    (p, restored, ledger)
}

fn enroll(p: &Pipeline) -> MonitorEnrollment {
    p.enroll_monitor(&MonitorPolicy {
        monitor_id: "ccsd-monitor".to_owned(),
        policy_epoch: std::num::NonZeroU64::new(1).unwrap(),
        authorization: AUTH.to_owned(),
    })
    .expect("enrol the monitor")
}

/// Where the monitor keeps its own durable incident store. ADR 0006: a worker
/// recovers authoritative cursors from the source, and owns no irreplaceable
/// durable state of its own; this is the "incidents durable before the
/// acknowledgment" half it does own.
fn incident_store(dir: &Path) -> PathBuf {
    dir.join("monitor-incidents.json")
}

fn load_incidents(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(incident_store(dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn store_incidents(dir: &Path, all: &[Value]) {
    let path = incident_store(dir);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string(all).unwrap()).unwrap();
    std::fs::File::open(&tmp).unwrap().sync_all().unwrap();
    std::fs::rename(&tmp, &path).unwrap();
    std::fs::File::open(dir).unwrap().sync_all().unwrap();
}

fn public_text(p: &Pipeline, id: &IncarnationId) -> String {
    let from = p.public_start(id).expect("a public cursor");
    let mut out = String::new();
    let mut at = from.position;
    loop {
        let batch = p
            .read_public(
                &PublicLogCursor {
                    incarnation: id.clone(),
                    position: at,
                    redaction_version: from.redaction_version.clone(),
                },
                1 << 20,
            )
            .expect("read the public stream");
        if batch.through == at {
            return out;
        }
        out.push_str(&batch.text);
        at = batch.through;
    }
}

/// Every fixture form of the planted secret, as it appears in output.
fn fixture_forms() -> Vec<(&'static str, String)> {
    vec![
        ("plain", SECRET.to_owned()),
        ("base64", base64_of(SECRET)),
        ("hex", hex_of(SECRET)),
        ("split-first-half", SECRET[..9].to_owned()),
        ("split-second-half", SECRET[9..].to_owned()),
    ]
}

fn assert_public_is_clean(text: &str) {
    for (what, form) in fixture_forms() {
        assert!(
            !text.contains(&form),
            "the {what} fixture survived into the public stream: {text:?}"
        );
    }
    assert!(text.contains("build start"), "{text:?}");
    assert!(text.contains("[redacted]"), "{text:?}");
}

// ---- the tests ---------------------------------------------------------------

#[test]
fn one_real_workload_is_captured_scanned_published_and_leaves_no_credential_in_public() {
    let fx = Fx::new("whole");
    let (report, code) = fx.worker(1, &[("FASTENV_LP_MODE", "required")]);
    assert_eq!(code, 0, "the worker finished");
    let r = report.expect("a report");
    assert!(
        r["eof"].as_bool().unwrap(),
        "the workload's pipe reached EOF"
    );
    assert!(
        r["raw_segments"].as_u64().unwrap() >= 3,
        "the capture rotated: {r}"
    );
    assert!(
        r["straddling_fixtures"].as_u64().unwrap() >= 1,
        "at least one fixture crosses a segment boundary: {r}"
    );
    assert!(
        r["incidents"].as_u64().unwrap() >= 4,
        "every planted form is an incident: {r}"
    );
    assert_eq!(r["dropped_bytes"], json!(0));

    let (p, restored) = fx.inspect();
    let id = IncarnationId::parse(&uuid(1)).unwrap();
    assert!(restored.gaps.is_empty(), "nothing was lost: {restored:?}");
    assert!(
        restored.lost_capture.is_empty(),
        "the worker closed its capture: {restored:?}"
    );
    let text = public_text(&p, &id);
    assert_public_is_clean(&text);
    assert!(text.contains("build done"), "{text:?}");
    // The monitor's own store and the source's record agree on the incidents.
    let stored = load_incidents(&fx.dir);
    assert_eq!(stored.len(), p.incidents(&id).len());
    assert!(p
        .incidents(&id)
        .iter()
        .all(|i| i.lease.as_deref() == Some(LEASE)));
    // No incident, and nothing the source records, carries an excerpt.
    let recorded = serde_json::to_string(&p.incidents(&id)).unwrap();
    assert!(!recorded.contains(&SECRET[..12]), "{recorded}");
    // Coverage is complete and the whole raw stream was acknowledged.
    let c = p.coverage(&id);
    assert!(c.complete, "{c:?}");
    assert_eq!(c.dropped_bytes, 0);
}

#[test]
fn a_crash_between_the_scan_and_the_acknowledgment_loses_no_incident() {
    let fx = Fx::new("scan");
    // The worker captures the whole workload, scans it, stores its incidents
    // durably, and dies before it acknowledges anything.
    let (report, code) = fx.worker(
        1,
        &[
            ("FASTENV_LP_MODE", "required"),
            ("FASTENV_LP_STOP_AFTER", "incidents"),
        ],
    );
    assert_eq!(code, 0);
    let r = report.expect("a report");
    assert!(r["incidents"].as_u64().unwrap() >= 4, "{r}");
    assert_eq!(
        r["acknowledged_offset"],
        json!(0),
        "nothing was acknowledged: {r}"
    );
    let found_before = load_incidents(&fx.dir).len();
    assert!(found_before >= 4);
    // The protected spool holds the credential in the clear, under a mode only
    // its owner has. That is what redaction has to remove: the public stream
    // is empty here only because nothing is acknowledged yet, not because the
    // workload never printed a secret.
    let id = IncarnationId::parse(&uuid(1)).unwrap();
    let raw = String::from_utf8_lossy(&raw_spool_bytes(&fx.dir, &id)).into_owned();
    for (what, form) in fixture_forms() {
        assert!(
            raw.contains(&form),
            "the {what} fixture is not in the protected spool"
        );
    }

    // The successor resumes from the durable cursor, which is still the start,
    // re-scans, and acknowledges. Replay is at least once and the incidents
    // deduplicate, so the count does not grow.
    let (report, code) = fx.worker(2, &[("FASTENV_LP_MODE", "required")]);
    assert_eq!(code, 0);
    let r2 = report.expect("a report");
    assert!(r2["acknowledged_offset"].as_u64().unwrap() > 0, "{r2}");

    let (p, _) = fx.inspect();
    let positions: BTreeSet<(u64, u64)> = p
        .incidents(&id)
        .iter()
        .map(|i| (i.at.segment, i.at.offset))
        .collect();
    assert_eq!(
        positions.len(),
        p.incidents(&id).len(),
        "one record per position, after the replay"
    );
    assert!(positions.len() >= 4, "no incident was lost: {positions:?}");
    assert_public_is_clean(&public_text(&p, &id));
}

#[test]
fn a_crash_between_the_acknowledgment_and_the_publication_republishes_the_same_bytes() {
    let fx = Fx::new("ack");
    // Capture everything, acknowledge the first batch durably, then stop dead
    // inside the pipeline right after the acknowledgment record.
    let (_, code) = fx.worker(
        1,
        &[
            ("FASTENV_LP_MODE", "required"),
            ("FASTENV_LP_SCAN_AT_EOF", "1"),
            ("FASTENV_LP_CRASH_AT", "after-ack"),
        ],
    );
    assert_eq!(code, CRASH_EXIT, "the worker stopped dead at the boundary");
    {
        let (p, _) = fx.inspect();
        let id = IncarnationId::parse(&uuid(1)).unwrap();
        assert!(
            p.acknowledged(&id).unwrap().position.offset > 0
                || p.acknowledged(&id).unwrap().position.segment > 1,
            "the acknowledgment was durable before the crash"
        );
        assert_eq!(
            public_text(&p, &id),
            "",
            "and nothing had been published from it"
        );
    }
    // The successor publishes what was already acknowledged, and finishes.
    let (report, code) = fx.worker(2, &[("FASTENV_LP_MODE", "required")]);
    assert_eq!(code, 0);
    let first = report.expect("a report")["public_text"]
        .as_str()
        .unwrap()
        .to_owned();
    let (p, _) = fx.inspect();
    let id = IncarnationId::parse(&uuid(1)).unwrap();
    let text = public_text(&p, &id);
    assert_eq!(text, first);
    assert_public_is_clean(&text);
}

#[test]
fn a_crash_between_the_public_write_and_its_cursor_cuts_the_file_back_and_republishes() {
    let fx = Fx::new("pub");
    let (_, code) = fx.worker(
        1,
        &[
            ("FASTENV_LP_MODE", "required"),
            ("FASTENV_LP_SCAN_AT_EOF", "1"),
            ("FASTENV_LP_CRASH_AT", "after-public-write"),
        ],
    );
    assert_eq!(code, CRASH_EXIT);
    let id = IncarnationId::parse(&uuid(1)).unwrap();
    let orphan = {
        // The bytes are on disk and no cursor names them.
        let dir = fx.dir.join("logs").join("public").join(uuid(1));
        let mut total = 0u64;
        for e in std::fs::read_dir(&dir).expect("the public directory") {
            total += e.unwrap().metadata().unwrap().len();
        }
        total
    };
    assert!(orphan > 0, "the publication reached the file");
    {
        let (p, restored) = fx.inspect();
        assert!(
            restored.truncated.contains(&uuid(1)),
            "the file was cut back to its durable length: {restored:?}"
        );
        assert_eq!(public_text(&p, &id), "", "no cursor named those bytes");
    }
    let (report, code) = fx.worker(2, &[("FASTENV_LP_MODE", "required")]);
    assert_eq!(code, 0);
    let text = report.expect("a report")["public_text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_public_is_clean(&text);
    // Republication is deterministic: a third worker changes nothing.
    let (report, code) = fx.worker(3, &[("FASTENV_LP_MODE", "required")]);
    assert_eq!(code, 0);
    assert_eq!(
        report.expect("a report")["public_text"].as_str().unwrap(),
        text
    );
}

#[test]
fn a_slow_monitor_fills_the_spool_and_the_required_profile_refuses_instead_of_discarding() {
    let fx = Fx::new("slow");
    let (report, code) = fx.worker(
        1,
        &[
            ("FASTENV_LP_MODE", "required"),
            ("FASTENV_LP_SLOW_MONITOR", "1"),
            // More than the 2 KiB spool and the 64 KiB pipe buffer together,
            // so the writer cannot finish into the pipe and really is blocked
            // on its own write when capture stops reading.
            ("FASTENV_LP_FLOOD", "2000"),
            ("FASTENV_LP_MAX_RAW", "2048"),
            ("FASTENV_LP_LAG_MS", "0"),
        ],
    );
    assert_eq!(code, 0);
    let r = report.expect("a report");
    assert!(
        r["backpressured"].as_bool().unwrap(),
        "capture refused rather than discarded: {r}"
    );
    assert_eq!(r["dropped_bytes"], json!(0), "nothing was lost: {r}");
    assert!(
        r["workload_still_running"].as_bool().unwrap(),
        "the writer is blocked on its pipe, not killed: {r}"
    );
    assert_eq!(
        r["activation_refusal"].as_str().unwrap_or(""),
        "source-paused",
        "a required source that is behind takes no new credentialed work: {r}"
    );
    assert!(
        r["cleanup_ok"].as_bool().unwrap(),
        "cleanup is still possible with the spool full: {r}"
    );
    assert_eq!(r["pump_gaps"], json!(0), "no loss was recorded: {r}");
    assert!(
        r["pumped_bytes"].as_u64().unwrap() > 0 && r["pumped_bytes"].as_u64().unwrap() <= 2048,
        "it stored what the bound allows and stopped: {r}"
    );

    let (p, _) = fx.inspect();
    let id = IncarnationId::parse(&uuid(1)).unwrap();
    let c = p.coverage(&id);
    assert_eq!(c.dropped_bytes, 0);
    assert_eq!(c.gaps, 0, "a refusal is not a loss");
    assert_eq!(
        public_text(&p, &id),
        "",
        "nothing the monitor never saw was published"
    );
}

#[test]
fn a_declared_gap_profile_drops_with_an_explicit_marker_and_never_claims_coverage() {
    let fx = Fx::new("declared");
    let (report, code) = fx.worker(
        1,
        &[
            ("FASTENV_LP_MODE", "declared"),
            ("FASTENV_LP_FLOOD", "200"),
            ("FASTENV_LP_MAX_RAW", "2048"),
            // The raw bound is what this fixture exhausts. The public bound is
            // left wide so the gap marker cannot be retained out of the public
            // stream before the assertion reads it.
            ("FASTENV_LP_MAX_PUBLIC", "1048576"),
        ],
    );
    assert_eq!(code, 0);
    let r = report.expect("a report");
    assert!(r["dropped_bytes"].as_u64().unwrap() > 0, "{r}");
    assert!(!r["coverage_complete"].as_bool().unwrap(), "{r}");

    let (p, _) = fx.inspect();
    let id = IncarnationId::parse(&uuid(1)).unwrap();
    let gaps: Vec<GapRecord> = p.gaps(&id);
    assert!(
        gaps.iter().any(|g| g.kind == CaptureGap::SpoolFull),
        "{gaps:?}"
    );
    let text = public_text(&p, &id);
    assert!(
        text.contains("[fastenv: gap spool-full at segment"),
        "the loss is a marker in the public stream: {text:?}"
    );
    // The lines that were captured are published: this output carries no
    // credential, and withholding it would be the other failure. What was
    // dropped is not published, and the count is how that is visible -- the
    // workload printed 200 lines and the public stream holds fewer.
    let published = text.matches("line ").count();
    assert!(
        published > 0,
        "the output that was captured reached the public stream: {text:?}"
    );
    assert!(
        published < 200,
        "the dropped lines are not in the public stream: {published} of 200"
    );
    // And the marker stands where the loss is, with no dropped byte beside it.
    let marker = text
        .find("[fastenv: gap spool-full at segment")
        .expect("the marker");
    let line = &text[marker
        ..text[marker..]
            .find('\n')
            .map(|i| marker + i)
            .unwrap_or(text.len())];
    assert!(
        !line.contains(&"f".repeat(10)),
        "the marker names the loss and carries none of it: {line:?}"
    );
    // And a declared-gap profile takes no credentialed work.
    let e = p
        .admit_activation(&id, true)
        .expect_err("it declares the gap");
    assert!(
        e.refusal()
            .reason
            .starts_with("unmonitored-output-declared"),
        "{e}"
    );
}

#[test]
fn the_capture_that_did_not_survive_a_restart_fails_closed_for_credentialed_work() {
    let fx = Fx::new("lost");
    // The worker captures some output and is killed with its capture open.
    let (_, code) = fx.worker(
        1,
        &[
            ("FASTENV_LP_MODE", "required"),
            ("FASTENV_LP_CRASH_AT", "after-ack"),
        ],
    );
    assert_eq!(code, CRASH_EXIT);
    let (p, restored) = fx.inspect();
    let id = IncarnationId::parse(&uuid(1)).unwrap();
    assert!(restored.lost_capture.contains(&uuid(1)), "{restored:?}");
    assert!(restored
        .gaps
        .iter()
        .any(|(i, g)| i == &uuid(1) && g.kind == CaptureGap::Restart));
    let who = enroll(&p);
    match p.monitor_health(&id) {
        MonitorHealth::Lost { reason } => {
            assert!(reason.starts_with("capture-restart"), "{reason}")
        }
        other => panic!("expected monitoring loss, got {other:?}"),
    }
    let e = p
        .admit_activation(&id, true)
        .expect_err("a required source with lost capture takes no credentialed work");
    assert!(e.refusal().reason.starts_with("capture-restart"), "{e}");
    assert_eq!(
        e.refusal().missing_capability.as_deref(),
        Some("monitored-capture")
    );
    // Non-credentialed work is not stopped by this, and the durable bytes are
    // still scannable, publishable and removable.
    p.admit_activation(&id, false).expect("not credentialed");
    let from = p.acknowledged(&id).unwrap();
    let batch = p.subscribe(&who, &from);
    assert!(!batch.bytes.is_empty(), "the durable bytes are still there");
    assert!(!p.coverage(&id).complete);
    p.release_capture(&id).expect("cleanup is never blocked");
}

#[test]
fn a_restart_over_closed_captures_charges_only_what_their_spools_hold() {
    // A host that ran jobs for weeks before this fix: every ended job's capture
    // is closed and still charged its whole spool bound, because only a remove
    // gave it back. The restart must not carry those bounds forward.
    let fx = Fx::new("closed");
    let settings = settings_from_env_or_default();
    let bound = settings.max_raw_bytes + settings.max_public_bytes;
    let ids: Vec<IncarnationId> = (1..=5)
        .map(|n| IncarnationId::parse(&uuid(n)).unwrap())
        .collect();
    {
        let (p, _, ledger) = open_pipeline_and_ledger(&fx.dir, &settings);
        p.set_defeat(Defeat::ClosedCaptureKeepsItsBound);
        for (n, id) in ids.iter().enumerate() {
            p.open_capture(id, Monitoring::Declared).expect("open");
            // A real process writes the job's output into a real pipe.
            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(flood_script(3 * (n + 1)))
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn the workload");
            let mut out = child.stdout.take().unwrap();
            p.pump(id, &mut out).expect("pump to the end");
            child.wait().unwrap();
            assert!(p.capture(id).unwrap().closed, "pump closed it at EOF");
        }
        p.publish(&ids[0]).expect("publish");
        let usage = ledger.usage(NODE).unwrap().log_bytes;
        assert_eq!(usage, 5 * bound, "every ended job holds its whole bound");
    }
    let (p, _, ledger) = open_pipeline_and_ledger(&fx.dir, &settings);
    let usage = || ledger.usage(NODE).unwrap().log_bytes;
    let mut sum = 0;
    for id in &ids {
        let v = p.capture(id).expect("still readable");
        let held = v.retained_raw_bytes + v.retained_public_bytes;
        assert!(held > 0 && held < bound, "{id}: {held}");
        sum += held;
    }
    assert_eq!(usage(), sum, "charged only what the spools hold");
    assert_eq!(
        ledger.cleanup_usage().records,
        5,
        "plus one cleanup record each"
    );
    // The capacity freed admits a new job's spool at once.
    let next = IncarnationId::parse(&uuid(6)).unwrap();
    p.open_capture(&next, Monitoring::Declared)
        .expect("a new capture fits");
    assert_eq!(usage(), sum + bound);
}

// ---- defeat runs -------------------------------------------------------------

#[test]
fn defeat_run_feeding_the_monitor_only_redacted_output_loses_the_incident() {
    let fx = Fx::new("defeat-pub");
    // The setup: a profile that declares the gap publishes without waiting for
    // an acknowledgment, so after this worker the public stream is full of
    // redacted output and the whole raw stream is still unacknowledged. That is
    // the state in which the two monitors below can be compared on the same
    // range.
    let (_, code) = fx.worker(
        1,
        &[
            ("FASTENV_LP_MODE", "declared"),
            ("FASTENV_LP_STOP_AFTER", "publish"),
        ],
    );
    assert_eq!(code, 0);
    {
        let (p, _) = fx.inspect();
        let id = IncarnationId::parse(&uuid(1)).unwrap();
        assert_public_is_clean(&public_text(&p, &id));
        assert_eq!(
            p.acknowledged(&id).unwrap().position.offset,
            0,
            "nothing is acknowledged, so both monitors scan the same range"
        );
    }

    // The same bytes, with the subscription serving the redacted public stream
    // instead: what reusing the ordinary `logs` API would give the monitor.
    let (report, code) = fx.worker(
        2,
        &[
            ("FASTENV_LP_MODE", "declared"),
            ("FASTENV_LP_DEFEAT", "monitor-reads-public"),
            ("FASTENV_LP_RESCAN_ONLY", "1"),
        ],
    );
    assert_eq!(code, 0);
    let r = report.expect("a report");
    assert_eq!(
        r["rescan_matches"],
        json!(0),
        "the defeated monitor scans output the credential has been removed from: {r}"
    );
    assert!(
        r["rescan_saw_redaction_marker"].as_bool().unwrap(),
        "it really is the public output: {r}"
    );
    assert_eq!(
        r["rescan_ack"].as_str().unwrap_or(""),
        "scan-not-of-raw-bytes",
        "and its receipt is refused, so the cursor never moves past unscanned raw: {r}"
    );
    // Undefeated, over the same range, the monitor reads the protected spool:
    // every planted form is there and its receipt is accepted.
    let (report, code) = fx.worker(
        3,
        &[
            ("FASTENV_LP_MODE", "declared"),
            ("FASTENV_LP_RESCAN_ONLY", "1"),
        ],
    );
    assert_eq!(code, 0);
    let r = report.expect("a report");
    assert!(
        r["rescan_matches"].as_u64().unwrap() >= 4,
        "undefeated the raw stream still has them: {r}"
    );
    assert!(
        !r["rescan_saw_redaction_marker"].as_bool().unwrap(),
        "and what it scanned is the raw spool, not the published output: {r}"
    );
    assert_eq!(
        r["rescan_ack"].as_str().unwrap_or(""),
        "accepted",
        "a receipt over the raw bytes is what moves the cursor: {r}"
    );
}

#[test]
fn defeat_run_interchanging_raw_and_public_offsets_replays_the_wrong_bytes() {
    let fx = Fx::new("defeat-off");
    let (_, code) = fx.worker(1, &[("FASTENV_LP_MODE", "declared")]);
    assert_eq!(code, 0);
    // Both streams have bytes, so a cursor of either names a real position in
    // its own space.
    let (report, code) = fx.worker(
        2,
        &[
            ("FASTENV_LP_MODE", "declared"),
            ("FASTENV_LP_INTERCHANGE", "1"),
        ],
    );
    assert_eq!(code, 0);
    let r = report.expect("a report");
    assert_eq!(
        r["public_from_raw_cursor_refusal"].as_str().unwrap_or(""),
        "unknown-public-segment",
        "a raw cursor names no public segment: {r}"
    );
    assert_eq!(
        r["raw_from_public_cursor_refusal"].as_str().unwrap_or(""),
        "unknown-raw-segment",
        "and a public cursor names no raw segment: {r}"
    );
    assert!(
        r["defeated_replay_differs"].as_bool().unwrap(),
        "with one shared offset space the replay returns another position's bytes: {r}"
    );
}

// ---- the worker --------------------------------------------------------------

/// The worker. It is not a test: it runs only when a fixture above starts this
/// binary again with FASTENV_LP_WORKER=1.
#[test]
fn runtime_log_pipeline_worker_helper() {
    if std::env::var("FASTENV_LP_WORKER").as_deref() != Ok("1") {
        return;
    }
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    assert_ne!(uid, 0, "the log pipeline never runs as host root");
    let dir = PathBuf::from(std::env::var_os("FASTENV_LP_DIR").unwrap());
    let report_path = PathBuf::from(std::env::var_os("FASTENV_LP_REPORT").unwrap());
    let id = IncarnationId::parse(&std::env::var("FASTENV_LP_INC").unwrap()).unwrap();
    let monitoring = match std::env::var("FASTENV_LP_MODE").as_deref() {
        Ok("declared") => Monitoring::Declared,
        Ok("optional") => Monitoring::Optional,
        _ => Monitoring::Required,
    };
    let slow = std::env::var("FASTENV_LP_SLOW_MONITOR").as_deref() == Ok("1");
    let stop_after = std::env::var("FASTENV_LP_STOP_AFTER").unwrap_or_default();
    // Hold the monitor until the workload's pipe reaches EOF, so one pass
    // covers the whole stream. A crash fixture needs its boundary to be
    // exactly "everything captured, then this step", and a pass per chunk
    // would instead put it after however much of the shell's output happened
    // to arrive in the first read.
    let scan_at_eof =
        std::env::var("FASTENV_LP_SCAN_AT_EOF").as_deref() == Ok("1") || stop_after == "incidents";
    let rescan_only = std::env::var("FASTENV_LP_RESCAN_ONLY").as_deref() == Ok("1");
    let interchange = std::env::var("FASTENV_LP_INTERCHANGE").as_deref() == Ok("1");

    let settings = settings_from_env_or_default();
    let (p, restored) = open_pipeline(&dir, &settings);
    let mut report = json!({
        "capture_generation": restored.capture_generation,
        "restored_gaps": restored.gaps.len(),
        "lost_capture": restored.lost_capture.len(),
    });
    match std::env::var("FASTENV_LP_DEFEAT").as_deref() {
        Ok("monitor-reads-public") => p.set_defeat(Defeat::MonitorReadsPublic),
        Ok("shared-offsets") => p.set_defeat(Defeat::SharedOffsetSpace),
        _ => {}
    }
    let who = enroll(&p);

    // A worker that only re-reads what is already there: the defeat runs.
    if rescan_only {
        let from = p.acknowledged(&id).unwrap();
        let batch = p.subscribe(&who, &from);
        let scan = p.redactor().scan(&batch.bytes);
        report["rescan_matches"] = json!(scan.matches.len());
        report["rescan_saw_redaction_marker"] =
            json!(String::from_utf8_lossy(&batch.bytes).contains("[redacted]"));
        // The acknowledgment the defeated monitor would make. The source
        // recomputes the digest over its own raw bytes, so a receipt of
        // anything else is refused and the cursor does not move.
        p.set_defeat(Defeat::None);
        let ack = p.acknowledge_through(
            &who,
            &RawMonitorCursor {
                incarnation: id.clone(),
                position: p.frontier(&id).unwrap(),
                policy_epoch: from.policy_epoch,
            },
            Receipt {
                scan_digest: batch.scan_digest.clone(),
                detector_version: DETECTOR.to_owned(),
                incidents: vec![],
                gaps_acknowledged: batch.gaps.iter().map(|g| g.seq).collect(),
                incidents_durable: true,
            },
        );
        report["rescan_ack"] = match ack {
            Ok(_) => json!("accepted"),
            Err(e) => json!(e
                .refusal()
                .reason
                .split(':')
                .next()
                .unwrap_or("")
                .to_owned()),
        };
        write_report(&report_path, &report);
        return;
    }

    if interchange {
        let raw = p.frontier(&id).unwrap();
        let public = p.public_frontier(&id).unwrap();
        // A raw cursor presented to the public reader.
        let e = p
            .read_public(
                &PublicLogCursor {
                    incarnation: id.clone(),
                    position: LogCursor {
                        segment: raw.segment,
                        offset: 4,
                    },
                    redaction_version: public.redaction_version.clone(),
                },
                1 << 20,
            )
            .expect_err("a raw cursor is not a public cursor");
        report["public_from_raw_cursor_refusal"] =
            json!(e.refusal().reason.split(':').next().unwrap().to_owned());
        // A public cursor presented to the monitor.
        let e = p
            .monitor_batch(
                &who,
                &RawMonitorCursor {
                    incarnation: id.clone(),
                    position: public.position,
                    policy_epoch: std::num::NonZeroU64::new(1).unwrap(),
                },
            )
            .expect_err("a public cursor is not a raw cursor");
        report["raw_from_public_cursor_refusal"] =
            json!(e.refusal().reason.split(':').next().unwrap().to_owned());
        // The raw bytes at that offset, which is what a client replaying a raw
        // cursor believes it will get.
        let raw_tail = String::from_utf8_lossy(
            &p.subscribe(
                &who,
                &RawMonitorCursor {
                    incarnation: id.clone(),
                    position: LogCursor {
                        segment: raw.segment,
                        offset: 4,
                    },
                    policy_epoch: std::num::NonZeroU64::new(1).unwrap(),
                },
            )
            .bytes,
        )
        .into_owned();
        p.set_defeat(Defeat::SharedOffsetSpace);
        let got = p
            .read_public(
                &PublicLogCursor {
                    incarnation: id.clone(),
                    position: LogCursor {
                        segment: raw.segment,
                        offset: 4,
                    },
                    redaction_version: public.redaction_version.clone(),
                },
                1 << 20,
            )
            .expect("the defeated reader accepts it");
        report["defeated_replay_differs"] = json!(got.text != raw_tail && !got.text.is_empty());
        report["defeated_replay_offset"] = json!(got.at.offset);
        write_report(&report_path, &report);
        return;
    }

    // A capture this incarnation already has is a predecessor's. This worker
    // is then the successor: it resumes that stream from what is durable and
    // starts no second workload, because the first one's output is gone with
    // the process that held the pipe.
    let resuming = p.capture(&id).is_some();
    if !resuming {
        p.open_capture(&id, monitoring).expect("open the capture");
    }
    if let Ok(at) = std::env::var("FASTENV_LP_CRASH_AT") {
        p.set_crash_at(match at.as_str() {
            "after-raw-write" => Some(CrashPoint::AfterRawWrite),
            "after-public-write" => Some(CrashPoint::AfterPublicWrite),
            "after-ack" => Some(CrashPoint::AfterAckRecord),
            _ => None,
        });
    }

    if resuming {
        // Scan, acknowledge and publish what survived, until the acknowledged
        // cursor stops moving. Replay is at least once: an incident the
        // predecessor stored and never acknowledged is found again and
        // deduplicates, and a publication it wrote and never recorded is
        // written again byte for byte.
        let mut pass;
        let mut straddling = 0usize;
        let cursors = |p: &Pipeline| {
            (
                p.acknowledged(&id).expect("a raw cursor").position,
                p.public_frontier(&id).expect("a public cursor").position,
            )
        };
        loop {
            let before = cursors(&p);
            pass = monitor_pass(&p, &who, &id, &dir, true);
            straddling = straddling.max(pass.straddling);
            p.publish(&id).expect("publish");
            if cursors(&p) == before {
                break;
            }
        }
        report["resumed"] = json!(true);
        report["eof"] = json!(true);
        report["backpressured"] = json!(false);
        report["dropped_bytes"] = json!(0);
        report["incidents"] = json!(p.incidents(&id).len());
        report["acknowledged_offset"] = json!(pass.acked_offset);
        report["workload_still_running"] = json!(false);
        report["raw_segments"] = json!(raw_segments_used(&p, &id));
        report["straddling_fixtures"] = json!(straddling);
        let c = p.coverage(&id);
        report["coverage_complete"] = json!(c.complete);
        report["coverage_reasons"] = json!(c.reasons);
        report["scanned_bytes"] = json!(c.scanned_bytes);
        report["public_text"] = json!(public_text(&p, &id));
        report["cleanup_ok"] = json!(p.close_capture(&id).is_ok());
        write_report(&report_path, &report);
        return;
    }

    // The workload: a separate operating-system process whose stdout is a real
    // pipe this process reads.
    let script = match std::env::var("FASTENV_LP_FLOOD") {
        Ok(n) => flood_script(n.parse().unwrap_or(100)),
        Err(_) => workload_script(),
    };
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(&script)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .expect("spawn the workload");
    let mut out = child.stdout.take().expect("the workload's pipe");

    let mut backpressured = false;
    let mut dropped = 0u64;
    let mut eof = false;
    let mut acked_through = p.acknowledged(&id).map(|c| c.position.offset).unwrap_or(0);
    let mut incidents_found = 0usize;
    let mut straddling = 0usize;

    if slow {
        // The monitor never runs, so the spool fills. `pump` is the path that
        // never takes a byte off the pipe it cannot store: it checks the room
        // before each read, so a full spool in a required-monitor profile
        // leaves the bytes in the pipe and the writer blocked on its own
        // write, with nothing read and nothing lost.
        let pumped = p.pump(&id, &mut out).expect("pump");
        backpressured = pumped.backpressured;
        dropped = pumped.dropped_bytes;
        eof = pumped.eof;
        report["pumped_bytes"] = json!(pumped.bytes);
        report["pump_gaps"] = json!(pumped.gaps.len());
    }

    // Read, scan, store, acknowledge, publish. One pass over each chunk.
    if !slow {
        loop {
            let mut buf = [0u8; 4096];
            let n = match out.read(&mut buf) {
                Ok(0) => {
                    eof = true;
                    0
                }
                Ok(n) => n,
                Err(e) => panic!("read the workload's pipe: {e}"),
            };
            if n > 0 {
                match p.append(&id, &buf[..n]).expect("append") {
                    CaptureOutcome::Written { .. } => {}
                    CaptureOutcome::Backpressure { .. } => {
                        backpressured = true;
                    }
                    CaptureOutcome::Dropped { gap } => dropped += gap.bytes_lost,
                }
            }
            if eof {
                p.close_capture(&id).expect("close the capture");
            }
            if !scan_at_eof {
                // `publish` never acknowledges at all, which in a profile that
                // declares the gap still fills the public stream.
                if stop_after.is_empty() {
                    let pass = monitor_pass(&p, &who, &id, &dir, true);
                    incidents_found = pass.found;
                    acked_through = pass.acked_offset;
                    straddling = straddling.max(pass.straddling);
                }
                p.publish(&id).expect("publish");
            }
            if eof || backpressured {
                break;
            }
        }
        if scan_at_eof {
            // Everything the workload printed is captured and closed. One pass
            // over the whole of it. `incidents` stops at the durable incident
            // store, before the acknowledgment and before any publication.
            let acknowledging = stop_after != "incidents";
            let pass = monitor_pass(&p, &who, &id, &dir, acknowledging);
            incidents_found = pass.found;
            acked_through = pass.acked_offset;
            straddling = straddling.max(pass.straddling);
            if acknowledging {
                p.publish(&id).expect("publish");
            }
        }
    }

    report["eof"] = json!(eof);
    report["backpressured"] = json!(backpressured);
    report["dropped_bytes"] = json!(dropped);
    report["incidents"] = json!(if stop_after == "incidents" {
        incidents_found
    } else {
        p.incidents(&id).len()
    });
    report["acknowledged_offset"] = json!(acked_through);
    report["workload_still_running"] = json!(child.try_wait().ok().flatten().is_none());
    report["raw_segments"] = json!(raw_segments_used(&p, &id));
    report["straddling_fixtures"] = json!(straddling);
    let c = p.coverage(&id);
    report["coverage_complete"] = json!(c.complete);
    report["coverage_reasons"] = json!(c.reasons);
    report["scanned_bytes"] = json!(c.scanned_bytes);
    if monitoring == Monitoring::Required {
        report["activation_refusal"] = match p.admit_activation(&id, true) {
            Ok(()) => json!("admitted"),
            Err(e) => json!(e.refusal().reason.split(':').next().unwrap().to_owned()),
        };
    }
    report["public_text"] = json!(public_text(&p, &id));
    // Cleanup is always possible: closing takes no work budget, and the gap
    // record it may need is already charged to the headroom.
    report["cleanup_ok"] = json!(p.close_capture(&id).is_ok());
    let _ = child.kill();
    let _ = child.wait();
    write_report(&report_path, &report);
}

/// What one monitor pass did.
#[derive(Debug, Clone, Copy, Default)]
struct Pass {
    /// Incidents in the monitor's own durable store after this pass.
    found: usize,
    /// The durable acknowledged offset after it.
    acked_offset: u64,
    /// Matches whose raw span crosses a segment boundary. A fixture that
    /// straddles one is the case the overlap exists for.
    straddling: usize,
}

/// One monitor pass: subscribe, scan, store the incidents durably, then
/// acknowledge. The order is the contract: nothing is acknowledged that is not
/// already stored. `ack: false` stops at the durable store, which is the crash
/// boundary one fixture proves.
fn monitor_pass(
    p: &Pipeline,
    who: &MonitorEnrollment,
    id: &IncarnationId,
    dir: &Path,
    ack: bool,
) -> Pass {
    let from = p.acknowledged(id).expect("a cursor");
    let batch = p.subscribe(who, &from);
    let scan = p.redactor().scan(&batch.bytes);
    let straddling = scan
        .matches
        .iter()
        .filter(|m| {
            m.end > m.start
                && batch.position_of(m.start).segment != batch.position_of(m.end - 1).segment
        })
        .count();
    // The batch maps a match index back to its raw position itself, over the
    // segment layout it was served. Index 0 is the first overlap byte, so a
    // fixture that straddles the cursor lands at the position it really has.
    let incidents: Vec<Incident> = scan
        .matches
        .iter()
        .map(|m| Incident {
            at: batch.position_of(m.start),
            length: (m.end - m.start) as u64,
            fingerprint: m.fingerprint.clone(),
            lease: Some(m.lease.clone()),
        })
        .collect();
    // The monitor's own durable store, fsynced before the acknowledgment.
    let mut stored = load_incidents(dir);
    for i in &incidents {
        let key = json!({
            "segment": i.at.segment,
            "offset": i.at.offset,
            "detector": DETECTOR,
        });
        if !stored.iter().any(|s| s["key"] == key) {
            stored.push(json!({"key": key, "fingerprint": i.fingerprint, "lease": i.lease}));
        }
    }
    let found = stored.len();
    store_incidents(dir, &stored);
    let held = Pass {
        found,
        acked_offset: from.position.offset,
        straddling,
    };
    if !ack {
        // Durable incidents, no acknowledgment: the crash this proves.
        return held;
    }
    if batch.through == from.position {
        // An empty range. An acknowledgment cannot advance the cursor over
        // one, and a loss at the frontier is not inside it, so there is
        // nothing to present and nothing is presented.
        return held;
    }
    let acked = p
        .acknowledge_through(
            who,
            &RawMonitorCursor {
                incarnation: id.clone(),
                position: batch.through,
                policy_epoch: batch.policy_epoch,
            },
            Receipt {
                scan_digest: batch.scan_digest.clone(),
                detector_version: DETECTOR.to_owned(),
                incidents,
                gaps_acknowledged: batch.gaps.iter().map(|g| g.seq).collect(),
                incidents_durable: true,
            },
        )
        .expect("acknowledge");
    Pass {
        found,
        acked_offset: acked.through.offset,
        straddling,
    }
}

/// How many raw segments the capture has used. A segment number is never
/// reused and a pruned segment keeps its index entry, so this is the whole
/// history of the rotation and not what is still on disk.
fn raw_segments_used(p: &Pipeline, id: &IncarnationId) -> usize {
    p.capture(id).map(|v| v.raw_segments.len()).unwrap_or(0)
}

/// Every protected raw byte still on the spool, read straight off disk as the
/// uid that owns it. `Pipeline` exposes no public raw read at all -- the
/// monitor subscription is the only way in -- so a test that wants to see what
/// redaction has to remove opens the files itself. This is also the assertion
/// that chapter 8's `(incarnation, segment, raw_offset)` identity is a real
/// byte offset in a real per-segment file, under a mode the owner alone holds.
fn raw_spool_bytes(dir: &Path, id: &IncarnationId) -> Vec<u8> {
    let spool = dir.join("logs").join("raw").join(id.to_string());
    let mut names: Vec<PathBuf> = std::fs::read_dir(&spool)
        .expect("the raw spool directory")
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    let mut out = Vec::new();
    for n in names {
        let mode = std::fs::metadata(&n).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "a raw segment is readable by its owner only: {n:?}"
        );
        out.extend_from_slice(&std::fs::read(&n).unwrap());
    }
    out
}

fn write_report(path: &Path, report: &Value) {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(report).unwrap()).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

/// Short form for a subscription that must succeed.
trait Subscribe {
    fn subscribe(
        &self,
        who: &MonitorEnrollment,
        from: &RawMonitorCursor,
    ) -> fastenv::log_pipeline::MonitorBatch;
}

impl Subscribe for Pipeline {
    fn subscribe(
        &self,
        who: &MonitorEnrollment,
        from: &RawMonitorCursor,
    ) -> fastenv::log_pipeline::MonitorBatch {
        self.monitor_batch(who, from).expect("a monitor batch")
    }
}

/// Wait for a condition, for the few places a real process needs a moment.
#[allow(dead_code)]
fn eventually(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}
