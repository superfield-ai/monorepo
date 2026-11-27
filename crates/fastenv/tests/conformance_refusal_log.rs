//! A conformance case the provider refuses logs the refusal's own field and reason (feature
//! `grant-host-reference-run-diagnosable-and-stable`). `fastenv record-profile` runs this harness with a
//! subscriber on stderr, and its report keeps only the missing capability's name.
//!
//! Canonical docs: "Recording the native-service run" in `crates/fastenv/docs/service-seam.md`.

use std::io::Write;
use std::sync::{Arc, Mutex};

use fastenv::backend::*;
use fastenv::conformance::fixture::JournalFixture;
use fastenv::conformance::{run_case_body, FaultControl, Harness, Outcome, Subject, CORE_PROFILE};

/// The journal fixture, except that every `prepare` is refused as image admission refuses it.
struct RefusingImages(JournalFixture);

impl Backend for RefusingImages {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.0.backend().capabilities()
    }
    fn submit(&self, e: &Envelope) -> Result<Operation, BackendError> {
        if matches!(e.body, Mutation::Prepare) {
            return Err(BackendError::Refused(Refusal::new(
                "image",
                "expansion-exceeded",
                Some("image-admission"),
            )));
        }
        self.0.backend().submit(e)
    }
    fn operation(&self, s: &SessionId, r: &RequestId) -> Result<Operation, BackendError> {
        self.0.backend().operation(s, r)
    }
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        self.0.backend().snapshot(scope)
    }
    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        self.0.backend().events(scope, after)
    }
    fn logs(&self, i: &IncarnationId, from: LogCursor) -> Result<LogStream, BackendError> {
        self.0.backend().logs(i, from)
    }
}

impl Harness for RefusingImages {
    fn subject(&self) -> Subject {
        self.0.subject()
    }
    fn backend(&self) -> &dyn Backend {
        self
    }
    fn faults(&self) -> Option<&dyn FaultControl> {
        self.0.faults()
    }
}

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_case_refused_for_image_admission_logs_the_case_the_field_and_the_reason() {
    let log = Buffer::default();
    let writer = log.clone();
    // The shape `record-profile` logs in: JSON lines.
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    let case = "recovery-death-at-every-durable-boundary";
    let outcome = tracing::subscriber::with_default(subscriber, || {
        run_case_body(&RefusingImages(JournalFixture::new()), CORE_PROFILE, case)
    });
    assert_eq!(
        outcome,
        Some(Outcome::RefusedUnsupported {
            missing: "image-admission".into()
        })
    );
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    println!("{text}");
    let line = text
        .lines()
        .find(|l| l.contains("conformance case refused"))
        .unwrap_or_else(|| panic!("no refusal line: {text:?}"));
    for want in [
        r#""level":"WARN""#,
        &format!(r#""case":"{case}""#),
        r#""field":"image""#,
        r#""reason":"expansion-exceeded""#,
        r#""missing_capability":"image-admission""#,
    ] {
        assert!(line.contains(want), "{want} is not in {line}");
    }
}
