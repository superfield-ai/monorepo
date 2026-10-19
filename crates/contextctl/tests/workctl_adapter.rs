//! `ctx-workctl-adapter`: the workctl step adapter's library contract
//! (`docs/contextctl/architecture.md` §8, §11.1, §13 item 4).
//!
//! These tests drive the same public functions a workctl step calls: pin
//! before a step, capture its observations per vendor, interrupt, reopen and
//! hand off, and adopt refreshed context only at a boundary.

use contextctl::capture::*;
use contextctl::coding::scope::resolve_scope;
use contextctl::coding::session::{checkpoint, open_store, open_stream};
use contextctl::coding::CodingConfig;
use contextctl::continuation::{Disposition, Profile};
use contextctl::schema::Identifier;
use contextctl::schema::{ProducerId, StreamId};
use contextctl::workctl::*;
use std::path::{Path, PathBuf};
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-workctl-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A clone of a small repository, with its namespace store and config.
struct Session {
    work: PathBuf,
    cfg: CodingConfig,
}

fn session(name: &str) -> Session {
    let base = scratch(name);
    let origin = base.join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    std::fs::write(
        origin.join("lib.rs"),
        "pub fn answer() -> u64 {\n    42\n}\n",
    )
    .unwrap();
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-q", "-m", "init"]);
    let work = base.join("work");
    git(
        &base,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    let store_dir = base.join("store");
    let mut cfg = CodingConfig::new(work.to_str().unwrap(), store_dir.to_str().unwrap());
    // A workctl step runs no test command of its own, so it asks for the
    // profile that needs the workspace and not retained result evidence.
    cfg.recovery_profile = Profile::WorkspacePresent;
    Session { work, cfg }
}

fn observe_all(
    stream: &mut CaptureStream<'_>,
    vendor: &str,
    step: &str,
    notes: &[&str],
) -> Vec<u64> {
    notes
        .iter()
        .map(|n| contextctl::workctl::capture_observation(stream, vendor, step, n).unwrap())
        .collect()
}

fn declaration(
    class: CaptureClass,
    limit: usize,
    truncation: Truncation,
    cap: usize,
) -> AdapterDeclaration {
    AdapterDeclaration {
        class,
        payload_limit_bytes: limit,
        truncation,
        max_admission: cap,
    }
}

fn input(producer: &str, sequence: u64, payload: &[u8]) -> EventInput {
    EventInput {
        id: EventId {
            producer: ProducerId::new(producer).unwrap(),
            incarnation: 1,
            sequence,
        },
        source_time: sequence,
        payload: payload.to_vec(),
    }
}

#[test]
fn a_step_pins_its_workspace_and_advice_and_the_receipt_verifies_exactly() {
    let s = session("pin");
    let store = open_store(&s.cfg).unwrap();

    let first = pin_step(&store, &s.cfg, "implement", 1).unwrap();
    verify_receipt(&store, &first).unwrap();
    let head = git(&s.work, &["rev-parse", "HEAD"]);
    assert_eq!(first.context.commit, head);
    assert_eq!(first.context.step_id, "implement");

    // The same unchanged workspace pins to the same state.
    let again = pin_step(&store, &s.cfg, "implement", 2).unwrap();
    assert_eq!(again.context.state_digest, first.context.state_digest);
    assert_eq!(again.context.content_digest, first.context.content_digest);

    // Uncommitted work changes the pin, and the earlier receipt still verifies
    // against the bytes it retained, not against the workspace as it is now.
    std::fs::write(
        s.work.join("lib.rs"),
        "pub fn answer() -> u64 {\n    43\n}\n",
    )
    .unwrap();
    let dirty = pin_step(&store, &s.cfg, "review", 3).unwrap();
    assert!(dirty.context.dirty_digest.is_some());
    assert_ne!(dirty.context.state_digest, first.context.state_digest);
    verify_receipt(&store, &first).unwrap();

    // A receipt that names other bytes is refused, not accepted by name.
    let mut forged = first.clone();
    forged.context.commit = "0".repeat(40);
    assert!(verify_receipt(&store, &forged).is_err());
}

#[test]
fn observations_from_switching_vendors_keep_exact_per_vendor_accounting() {
    let s = session("vendors");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();

    let a = observe_all(
        &mut stream,
        "vendor-a",
        "plan",
        &["read spec", "found gap", "chose file"],
    );
    let b = observe_all(
        &mut stream,
        "vendor-b",
        "implement",
        &["edit file", "ran tests"],
    );

    assert_eq!(a, vec![1, 2, 3]);
    assert_eq!(b, vec![4, 5]);
    let cov = stream.coverage();
    assert_eq!(cov.accepted, 5);
    assert!(
        cov.gaps.is_empty(),
        "a vendor switch must not look like a gap"
    );
    let limits = contextctl::workctl::capture_limits(&stream);
    assert!(limits.limits.is_empty(), "{:?}", limits.limits);
    let by_vendor = contextctl::workctl::observations_by_vendor(&stream);
    assert_eq!(by_vendor.get("vendor-a"), Some(&3));
    assert_eq!(by_vendor.get("vendor-b"), Some(&2));
}

#[test]
fn an_interrupted_session_hands_off_across_a_vendor_switch_with_its_tail() {
    let s = session("handoff");
    let store = open_store(&s.cfg).unwrap();
    let scope = resolve_scope(&s.work).unwrap();
    {
        let mut stream = open_stream(&store, &s.cfg).unwrap();
        observe_all(&mut stream, "vendor-a", "plan", &["one", "two", "three"]);
        checkpoint(&store, &stream, &s.cfg).unwrap();
        // The process stops here. Nothing after the checkpoint is lost.
    }
    // Reopened after the interruption, a different vendor continues the work.
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    assert_eq!(stream.coverage().accepted, 3, "capture survives a reopen");
    observe_all(&mut stream, "vendor-b", "implement", &["four", "five"]);

    let handoff = hand_off(&store, &stream, &s.cfg, &scope, 5).unwrap();
    assert_eq!(handoff.prefix, 3);
    assert_eq!(handoff.boundary, 5);
    assert_eq!(handoff.tail_positions, vec![4, 5]);
    assert!(handoff.accounting.is_exact(5));
    assert_eq!(
        handoff
            .accounting
            .count(|d| matches!(d, Disposition::Incorporated)),
        3
    );
    assert_eq!(
        handoff
            .accounting
            .count(|d| matches!(d, Disposition::TailDelivered)),
        2
    );
    assert_eq!(handoff.receipt.tail_events, 2);
}

#[test]
fn a_handoff_is_refused_when_the_context_it_needs_is_unavailable() {
    let s = session("refuse");
    let store = open_store(&s.cfg).unwrap();
    let scope = resolve_scope(&s.work).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    observe_all(&mut stream, "vendor-a", "plan", &["one", "two"]);

    // No checkpoint yet: the handoff is refused, not reported as complete.
    let err = hand_off(&store, &stream, &s.cfg, &scope, 2).unwrap_err();
    assert!(err.contains("no checkpoint"), "{err}");

    checkpoint(&store, &stream, &s.cfg).unwrap();
    // A boundary past what capture accepted is unavailable, never clamped.
    let err = hand_off(&store, &stream, &s.cfg, &scope, 9).unwrap_err();
    assert!(err.contains("unavailable"), "{err}");

    // The portable profile needs retained test evidence this step never made,
    // so it refuses by name rather than handing off without it.
    let mut portable = s.cfg.clone();
    portable.recovery_profile = Profile::PortableArtifacts;
    let err = hand_off(&store, &stream, &portable, &scope, 2).unwrap_err();
    assert!(err.contains("ResultEvidence"), "{err}");
}

#[test]
fn backpressure_truncation_and_payload_refusal_are_stated_as_limits() {
    let s = session("limits");
    let store = open_store(&s.cfg).unwrap();

    // Bounded-loss adapter: payloads over 8 bytes are stored truncated, and
    // only three events are admitted per batch.
    let mut lossy = CaptureStream::open(
        &store,
        StreamId::new("lossy").unwrap(),
        declaration(CaptureClass::BoundedLoss, 8, Truncation::TruncateMarked, 3),
    )
    .unwrap();
    let batch: Vec<EventInput> = (1..=5)
        .map(|n| input("vendor-a", n, b"0123456789abcdef"))
        .collect();
    let outcomes = lossy.capture_batch(batch).unwrap();
    let accepted = outcomes
        .iter()
        .filter(|o| matches!(o, Outcome::Accepted(_)))
        .count();
    let backpressured = outcomes
        .iter()
        .filter(|o| matches!(o, Outcome::Backpressured(_)))
        .count();
    assert_eq!(accepted, 3, "{outcomes:?}");
    assert_eq!(backpressured, 2, "{outcomes:?}");
    let limits = capture_limits(&lossy);
    assert_eq!(limits.class, CaptureClass::BoundedLoss);
    assert!(
        limits.limits.iter().any(|l| l.contains("not exact")),
        "{:?}",
        limits.limits
    );
    assert_eq!(
        limits
            .limits
            .iter()
            .filter(|l| l.contains("stored truncated"))
            .count(),
        3,
        "{:?}",
        limits.limits
    );
    drop(lossy);

    // Refusing adapter: an oversized payload is refused and nothing is stored.
    let mut strict = CaptureStream::open(
        &store,
        StreamId::new("strict").unwrap(),
        declaration(CaptureClass::Durable, 8, Truncation::Refuse, 10),
    )
    .unwrap();
    let outcome = strict.capture(input("vendor-a", 1, b"0123456789")).unwrap();
    assert!(
        matches!(outcome, Outcome::PayloadTooLarge { .. }),
        "{outcome:?}"
    );
    assert_eq!(strict.coverage().accepted, 0);
    assert!(capture_limits(&strict).limits.is_empty());
}

#[test]
fn gaps_duplicates_and_conflicts_are_accounted_not_hidden() {
    let s = session("gaps");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = CaptureStream::open(
        &store,
        StreamId::new("gappy").unwrap(),
        declaration(CaptureClass::Durable, 1 << 10, Truncation::Refuse, 10),
    )
    .unwrap();

    stream.capture(input("vendor-a", 1, b"one")).unwrap();
    // Sequence 2 never arrives: the gap is reported as a limit.
    stream.capture(input("vendor-a", 3, b"three")).unwrap();
    let limits = capture_limits(&stream);
    assert_eq!(stream.coverage().gaps.len(), 1);
    assert!(
        limits
            .limits
            .iter()
            .any(|l| l.contains("missed sequences 2..2")),
        "{:?}",
        limits.limits
    );

    // Redelivery of the same bytes is a duplicate; different bytes conflict.
    let dup = stream.capture(input("vendor-a", 1, b"one")).unwrap();
    assert!(matches!(dup, Outcome::Duplicate(_)), "{dup:?}");
    let conflict = stream.capture(input("vendor-a", 1, b"changed")).unwrap();
    assert!(matches!(conflict, Outcome::Conflict { .. }), "{conflict:?}");
    assert_eq!(stream.coverage().accepted, 2);
}

#[test]
fn a_reconnecting_producer_resumes_its_own_sequence() {
    let s = session("reconnect");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    observe_all(&mut stream, "vendor-a", "plan", &["one", "two"]);
    drop(stream);

    // A disconnect loses no accepted event, and the producer continues at 3.
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    let pos = capture_observation(&mut stream, "vendor-a", "plan", "three").unwrap();
    assert_eq!(pos, 3);
    assert!(stream.coverage().gaps.is_empty());
    assert!(stream.coverage().lost.is_empty());
}

#[test]
fn refreshed_context_is_adopted_only_at_an_explicit_boundary() {
    let s = session("adopt");
    let store = open_store(&s.cfg).unwrap();
    let current = pin_step(&store, &s.cfg, "implement", 1).unwrap().context;
    std::fs::write(
        s.work.join("lib.rs"),
        "pub fn answer() -> u64 {\n    44\n}\n",
    )
    .unwrap();
    let refreshed = pin_step(&store, &s.cfg, "implement", 2).unwrap().context;
    assert_ne!(current, refreshed);

    // Mid-step, a changed pin is refused and the running step keeps its own.
    assert_eq!(
        adopt(&current, &refreshed, Boundary::MidStep),
        Err(AdoptError::RefusedMidStep)
    );
    assert_eq!(
        adopt(&current, &current, Boundary::MidStep),
        Ok(current.clone())
    );

    // At the start of the next step, the refreshed pin is adopted.
    assert_eq!(
        adopt(&current, &refreshed, Boundary::StepStart),
        Ok(refreshed.clone())
    );
}

/// The header line and the body of a captured session log payload.
fn split_log(payload: &[u8]) -> (serde_json::Value, &[u8]) {
    let at = payload
        .iter()
        .position(|b| *b == b'\n')
        .expect("a header line");
    let header = serde_json::from_slice(&payload[..at]).expect("the header is JSON");
    (header, &payload[at + 1..])
}

#[test]
fn a_declared_session_log_is_captured_whole_with_the_digest_of_its_bytes() {
    let s = session("log-whole");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    let log = s.work.join("session.log");
    let bytes = b"tool: cargo test\nresult: ok\n".to_vec();
    std::fs::write(&log, &bytes).unwrap();

    let captured = capture_session_log(&mut stream, "vendor-a", "plan", &log).unwrap();

    assert_eq!(captured.status, "captured");
    assert_eq!(captured.bytes_kept, bytes.len() as u64);
    assert_eq!(captured.bytes_total, bytes.len() as u64);
    assert_eq!(
        captured.source_digest.as_deref(),
        Some(source_digest(&bytes).as_str())
    );
    assert!(captured.limits.is_empty(), "a whole log states no limit");
    let event = stream
        .read_events(captured.capture_pos, captured.capture_pos)
        .remove(0);
    let (header, body) = split_log(event.payload.as_deref().unwrap());
    assert_eq!(header["kind"], "session_log");
    assert_eq!(header["source_digest"], source_digest(&bytes).as_str());
    assert_eq!(body, bytes.as_slice(), "the log is stored byte for byte");
}

#[test]
fn an_oversized_session_log_is_cut_to_the_limit_and_the_cut_is_stated() {
    let s = session("log-cut");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    let limit = stream.coverage().adapter.payload_limit_bytes;
    let log = s.work.join("big.log");
    let bytes: Vec<u8> = (0..limit + 4096).map(|n| b'a' + (n % 26) as u8).collect();
    std::fs::write(&log, &bytes).unwrap();

    let captured = capture_session_log(&mut stream, "vendor-a", "plan", &log).unwrap();

    assert_eq!(captured.status, "truncated");
    assert!(captured.bytes_kept < captured.bytes_total);
    assert_eq!(captured.bytes_total, bytes.len() as u64);
    assert_eq!(
        captured.source_digest.as_deref(),
        Some(source_digest(&bytes).as_str())
    );
    assert_eq!(captured.limits.len(), 1, "{:?}", captured.limits);
    assert!(captured.limits[0].contains("the rest is not captured"));
    let event = stream
        .read_events(captured.capture_pos, captured.capture_pos)
        .remove(0);
    let payload = event.payload.as_deref().unwrap();
    assert!(
        payload.len() <= limit,
        "the payload stays within the stream limit"
    );
    let (header, body) = split_log(payload);
    assert_eq!(header["status"], "truncated");
    assert_eq!(header["bytes_kept"], captured.bytes_kept);
    assert_eq!(
        body,
        &bytes[..captured.bytes_kept as usize],
        "the kept bytes are a prefix"
    );
    // The stream itself saw a payload that fits, so nothing is marked truncated there.
    assert!(stream.coverage().truncated.is_empty());
}

#[test]
fn an_unreadable_declared_log_is_an_explicit_event_not_a_silent_skip() {
    let s = session("log-missing");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    let before = stream.coverage().accepted;
    let missing = s.work.join("never-written.log");

    let captured = capture_session_log(&mut stream, "vendor-a", "plan", &missing).unwrap();

    assert_eq!(captured.status, "unreadable");
    assert_eq!(captured.bytes_kept, 0);
    assert!(captured.source_digest.is_none());
    assert!(
        captured.limits[0].contains("could not be read"),
        "{:?}",
        captured.limits
    );
    assert_eq!(
        stream.coverage().accepted,
        before + 1,
        "the miss is one accepted event"
    );
    let event = stream
        .read_events(captured.capture_pos, captured.capture_pos)
        .remove(0);
    let (header, _) = split_log(event.payload.as_deref().unwrap());
    assert_eq!(header["status"], "unreadable");
    assert!(header["error"].as_str().is_some());
}

#[test]
fn a_tool_outcome_is_captured_under_its_vendor_and_keeps_that_vendors_sequence() {
    let s = session("tool-outcome");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();

    capture_tool_outcome(
        &mut stream,
        "vendor-a",
        "plan",
        "vendor-call",
        "reply; recovered=false",
    )
    .unwrap();
    capture_tool_outcome(
        &mut stream,
        "vendor-b",
        "plan",
        "vendor-call",
        "reply; recovered=false",
    )
    .unwrap();
    capture_tool_outcome(
        &mut stream,
        "vendor-a",
        "plan",
        "vendor-call",
        "reply; recovered=true",
    )
    .unwrap();

    let events = stream.read_events(1, stream.coverage().accepted);
    let a: Vec<u64> = events
        .iter()
        .filter(|e| e.id.producer.as_str() == "vendor-a")
        .map(|e| e.id.sequence)
        .collect();
    let b: Vec<u64> = events
        .iter()
        .filter(|e| e.id.producer.as_str() == "vendor-b")
        .map(|e| e.id.sequence)
        .collect();
    assert_eq!(
        a,
        vec![1, 2],
        "vendor-a continues its own sequence after the switch"
    );
    assert_eq!(b, vec![1]);
    assert!(stream.gaps().is_empty(), "a vendor switch is never a gap");
    let body: serde_json::Value =
        serde_json::from_slice(events[2].payload.as_deref().unwrap()).unwrap();
    assert_eq!(body["kind"], "tool_outcome");
    assert_eq!(body["tool"], "vendor-call");
    assert_eq!(body["outcome"], "reply; recovered=true");
}

#[test]
fn an_oversized_reply_is_kept_as_a_marked_prefix_and_never_refused() {
    let s = session("reply-cut");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    let limit = stream.coverage().adapter.payload_limit_bytes;
    // Multi-byte characters, so the cut has to land on a character boundary.
    let reply = "é".repeat(limit);

    let pos = capture_observation(&mut stream, "vendor-a", "plan", &reply).unwrap();

    let event = stream.read_events(pos, pos).remove(0);
    let payload = event.payload.as_deref().unwrap();
    assert!(payload.len() <= limit);
    let body: serde_json::Value = serde_json::from_slice(payload).unwrap();
    let kept = body["observation"].as_str().unwrap();
    assert!(
        reply.starts_with(kept),
        "the kept text is a prefix of the reply"
    );
    assert_eq!(body["truncated_from"], reply.len());
}

#[test]
fn a_continuation_hands_the_checkpoint_facts_then_the_tail_in_capture_order() {
    let s = session("continuation");
    let store = open_store(&s.cfg).unwrap();
    let scope = resolve_scope(&s.work).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    observe_all(&mut stream, "vendor-a", "plan", &["one", "two", "three"]);
    checkpoint(&store, &stream, &s.cfg).unwrap();
    observe_all(&mut stream, "vendor-b", "implement", &["four", "five"]);

    let cont = continuation(&store, &stream, &s.cfg, &s.work, CONTINUATION_BUDGET)
        .unwrap()
        .expect("something was captured");
    assert_eq!((cont.prefix, cont.boundary), (3, 5));
    assert!(cont.limits.is_empty(), "{:?}", cont.limits);
    let handoff = cont.handoff.expect("a checkpoint composed the handoff");
    assert_eq!(handoff.tail_positions, vec![4, 5]);
    assert_eq!(
        handoff,
        hand_off(&store, &stream, &s.cfg, &scope, 5).unwrap()
    );
    // Only the tail is delivered in order, under the vendor that said it.
    let four = cont.text.find("[vendor-b #4]").expect("tail event four");
    let five = cont.text.find("[vendor-b #5]").expect("tail event five");
    assert!(
        cont.text[four..].contains("\"observation\":\"four\""),
        "{}",
        cont.text
    );
    assert!(four < five, "{}", cont.text);
    assert!(
        !cont.text.contains("[vendor-a"),
        "checkpointed events are summarised, not replayed"
    );
}

#[test]
fn without_a_checkpoint_the_whole_capture_is_handed_and_no_handoff_is_claimed() {
    let s = session("continuation-raw");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    assert!(
        continuation(&store, &stream, &s.cfg, &s.work, CONTINUATION_BUDGET)
            .unwrap()
            .is_none()
    );
    observe_all(&mut stream, "vendor-a", "plan", &["one", "two"]);

    let cont = continuation(&store, &stream, &s.cfg, &s.work, CONTINUATION_BUDGET)
        .unwrap()
        .unwrap();
    assert_eq!((cont.prefix, cont.boundary), (0, 2));
    assert!(cont.handoff.is_none());
    assert!(cont.text.contains("[vendor-a #1]") && cont.text.contains("\"observation\":\"one\""));
    assert!(cont.text.contains("[vendor-a #2]") && cont.text.contains("\"observation\":\"two\""));
}

#[test]
fn a_continuation_over_its_budget_is_cut_at_an_event_and_the_cut_is_stated() {
    let s = session("continuation-budget");
    let store = open_store(&s.cfg).unwrap();
    let mut stream = open_stream(&store, &s.cfg).unwrap();
    observe_all(&mut stream, "vendor-a", "plan", &["one", "two", "three"]);

    let whole = continuation(&store, &stream, &s.cfg, &s.work, CONTINUATION_BUDGET)
        .unwrap()
        .unwrap();
    let first = whole.text.lines().next().unwrap().to_string();
    // Room for the first event and not the second: the second is cut whole.
    let budget = first.len() + 1;
    let cont = continuation(&store, &stream, &s.cfg, &s.work, budget)
        .unwrap()
        .unwrap();
    assert!(cont.text.len() <= budget, "{}", cont.text);
    assert_eq!(cont.text, first, "whole events only, never a fragment");
    assert_eq!(cont.limits.len(), 1, "{:?}", cont.limits);
    assert!(
        cont.limits[0].contains("capture position 2"),
        "{:?}",
        cont.limits
    );
}
