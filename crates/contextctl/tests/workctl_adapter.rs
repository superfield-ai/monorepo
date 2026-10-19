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
