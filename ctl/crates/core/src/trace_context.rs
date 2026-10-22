//! W3C trace context carried through a run, and nothing else
//! (`docker-api-job-carries-trace-context`,
//! `docs/technical/trace-context.md`).
//!
//! ctl links no OpenTelemetry crate and emits no spans. All this module does
//! is validate a `traceparent` header value and name the 32-hex trace id
//! inside it, so that
//!
//! - flowd's `docker_api` lane can hand the job the same `TRACEPARENT` the
//!   caller handed workctl (`crates/flowd/src/docker_api/wiring.rs`), and
//! - a recorded run can name the trace a reader should look the run up by
//!   (`trace_id` on [`crate::plan::results::StepResultFile`]).
//!
//! The sink is the monorepo's own OTLP receiver. ctl only has to carry the
//! value without corrupting it, which is why the validated value is kept
//! **verbatim** rather than re-formatted from its parsed parts: a header this
//! side cannot fully interpret (a future `version`) must still reach the job
//! byte-for-byte.

/// The environment variable the W3C spec names for a propagated
/// `traceparent`, both on the way in (the workctl process) and on the way out
/// (the job container).
pub const TRACEPARENT_ENV: &str = "TRACEPARENT";

/// A `traceparent` value this side accepted, and the trace id in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    /// The header value exactly as it was given — never re-serialized.
    pub traceparent: String,
    /// The 32 lowercase hex digits of field 2, the one thing a reader needs
    /// to find this run in the trace store.
    pub trace_id: String,
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Accept `value` as a W3C `traceparent`, or say why it cannot be.
///
/// The spec's `version-trace_id-parent_id-trace_flags`, checked exactly as
/// far as a *carrier* must: lowercase hex of the right widths, no all-zero
/// trace or span id (the spec's own "invalid" sentinels), and `ff` refused
/// as the reserved version. A version above `00` may carry extra
/// hyphen-separated fields and is accepted with them intact — the spec
/// requires a forwarder to pass an unknown future version through rather
/// than drop it, and this side never claims to understand the extra fields.
pub fn parse(value: &str) -> Result<TraceContext, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("it is empty".to_string());
    }
    let fields: Vec<&str> = value.split('-').collect();
    if fields.len() < 4 {
        return Err(format!(
            "it has {} hyphen-separated fields, and a traceparent has at least 4 \
             (version-trace_id-parent_id-trace_flags)",
            fields.len()
        ));
    }
    let (version, trace_id, parent_id, flags) = (fields[0], fields[1], fields[2], fields[3]);
    if !is_lower_hex(version, 2) {
        return Err(format!(
            "its version {version:?} is not 2 lowercase hex digits"
        ));
    }
    if version == "ff" {
        return Err("its version is ff, which the spec reserves and forbids".to_string());
    }
    if version == "00" && fields.len() != 4 {
        return Err(format!(
            "it is version 00 with {} fields, and version 00 has exactly 4",
            fields.len()
        ));
    }
    if !is_lower_hex(trace_id, 32) {
        return Err(format!(
            "its trace id {trace_id:?} is not 32 lowercase hex digits"
        ));
    }
    if trace_id.bytes().all(|b| b == b'0') {
        return Err("its trace id is all zeroes, which the spec calls invalid".to_string());
    }
    if !is_lower_hex(parent_id, 16) {
        return Err(format!(
            "its parent id {parent_id:?} is not 16 lowercase hex digits"
        ));
    }
    if parent_id.bytes().all(|b| b == b'0') {
        return Err("its parent id is all zeroes, which the spec calls invalid".to_string());
    }
    if !is_lower_hex(flags, 2) {
        return Err(format!(
            "its trace flags {flags:?} are not 2 lowercase hex digits"
        ));
    }
    Ok(TraceContext {
        traceparent: value.to_string(),
        trace_id: trace_id.to_string(),
    })
}

/// The `traceparent` this process was given, verbatim and unjudged.
///
/// Deliberately *not* validated here: whoever actually acts on the value
/// (flowd's `docker_api` wiring) is the one place that decides a bad value
/// is dropped, so there is one rule and one warning rather than a client-side
/// filter the server's own check can never disagree with out loud.
pub fn from_env() -> Option<String> {
    let value = std::env::var(TRACEPARENT_ENV).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// The trace id of `traceparent`, when there is one this side accepts.
///
/// What a recorder wants: an unusable value records no trace id at all
/// rather than a half-parsed one, on the same terms flowd drops it rather
/// than passing it to a job.
pub fn trace_id_of(traceparent: Option<&str>) -> Option<String> {
    parse(traceparent?).ok().map(|c| c.trace_id)
}

/// The trace id of this process's own `TRACEPARENT`, when it has a usable
/// one — what a run record names so a reader can find the run in the trace
/// store ([`crate::plan::results::StepResultFile::trace_id`]).
pub fn trace_id_from_env() -> Option<String> {
    trace_id_of(from_env().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn a_valid_traceparent_keeps_its_bytes_and_names_its_trace_id() {
        let c = parse(VALID).expect("the spec's own example must parse");
        assert_eq!(c.traceparent, VALID, "the value must be carried verbatim");
        assert_eq!(c.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(c.trace_id.len(), 32);
        assert_eq!(
            trace_id_of(Some(VALID)).as_deref(),
            Some(c.trace_id.as_str())
        );
    }

    #[test]
    fn a_future_version_is_carried_through_with_its_extra_fields() {
        let future = "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra";
        let c = parse(future).expect("a forwarder passes an unknown version on");
        assert_eq!(c.traceparent, future);
        assert_eq!(c.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
    }

    #[test]
    fn every_way_a_traceparent_can_be_unusable_is_refused_by_name() {
        for bad in [
            "",
            "not-a-traceparent",
            // Three fields.
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            // A 31-hex trace id.
            "00-4bf92f3577b34da6a3ce929d0e047363-00f067aa0ba902b-01",
            // Upper-case hex, which the spec does not allow.
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            // The spec's invalid sentinels.
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            // The reserved version.
            "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            // Version 00 with a fifth field.
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra",
            // Non-hex flags.
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-xx",
        ] {
            let refused = parse(bad);
            assert!(refused.is_err(), "{bad:?} must not be accepted");
            assert!(
                !refused.unwrap_err().is_empty(),
                "{bad:?} must be refused with a reason"
            );
            assert_eq!(trace_id_of(Some(bad)), None, "{bad:?} records no trace id");
        }
        assert_eq!(trace_id_of(None), None);
    }
}
