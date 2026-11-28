//! Wire shapes of the leak monitor (ADR 0006, message types 86 to 97).
//!
//! Two audiences use them.
//!
//! * A responder, an administrator or any local reader asks core for the
//!   incident report (86, 87), the rotation work (88, 89) and the frozen
//!   sources (90, 91). Core answers each from its own durable state. The
//!   fingerprint field of an incident row is present only when core's own rule
//!   allows it for the peer's kernel UID, which is a configured monitor or a
//!   listed responder. This module encodes what core hands it and decides
//!   nothing.
//! * The monitor process, which runs under the configured monitor UID and owns
//!   no durable state, reads its cursor (92, 93), stores incidents (94, 95),
//!   records a loss (96) and moves the cursor (97). Core authorizes each from
//!   the socket's kernel peer UID, exactly as it does for the library.
//!
//! No message here carries matched material. An incident is a position, a
//! length, a detector version and a keyed fingerprint.

use ciborium::value::Value;

use crate::{array_n, as_u64, fixed, text_array, text_val, text_vec, u8_val, DecodeError};

/// Most incident rows one message carries. Core's store holds 4096 incidents
/// and refuses more, so no honest message needs more.
pub const MAX_INCIDENT_ROWS: usize = 4096;
/// Most rotation items one reply carries.
pub const MAX_ROTATION_ITEMS: usize = 4096;
/// Most frozen sources one reply carries.
pub const MAX_FROZEN_SOURCES: usize = 1024;

/// The `ack` byte of one denial in [`MonitorOutcomeWire`]: latched and fsynced,
/// and the journal also recorded it.
pub const DENIAL_DURABLE: u8 = 0;
/// Latched and fsynced, with no journal record.
pub const DENIAL_DURABLE_LATCH_ONLY: u8 = 1;
/// In memory only: core is `Stopped`.
pub const DENIAL_NOT_DURABLE: u8 = 2;

/// Provider status bytes of a report row.
pub const PROVIDER_PENDING: u8 = 0;
pub const PROVIDER_UNSUPPORTED: u8 = 1;
pub const PROVIDER_CONFIRMED: u8 = 2;
pub const PROVIDER_FAILED: u8 = 3;
pub const PROVIDER_EXPIRED: u8 = 4;

/// One row of the incident report. `local_denied` and `provider` are separate
/// fields and never merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentViewWire {
    pub source: String,
    pub generation: u64,
    pub segment: u64,
    pub offset: u64,
    pub length: u64,
    pub detector_version: u32,
    /// `None` for every reader that is not a configured monitor or a listed
    /// responder.
    pub fingerprint: Option<[u8; 32]>,
    pub lease: Option<[u8; 16]>,
    pub local_denied: bool,
    pub provider: u8,
    pub time: u64,
}

/// A lease an attributable incident put on the rotation queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationItemWire {
    pub lease: [u8; 16],
    pub sources: Vec<String>,
    pub incidents: u64,
    pub first_seen: u64,
    pub local_denied: bool,
    pub provider: u8,
}

/// What the monitor asks core to store about one hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorIncidentWire {
    pub source: String,
    pub generation: u64,
    pub segment: u64,
    pub offset: u64,
    pub length: u64,
    pub fingerprint: [u8; 32],
    pub lease: Option<[u8; 16]>,
    pub detector_version: u32,
}

/// The monitor's position in one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorCursorWire {
    pub source: String,
    pub generation: u64,
    pub segment: u64,
    pub offset: u64,
    /// Incidents durably stored for the range this cursor closes.
    pub incidents: u64,
}

/// One recorded loss in a raw source. `kind` is the `GapKind` code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorGapWire {
    pub source: String,
    pub generation: u64,
    pub segment: u64,
    pub offset: u64,
    pub bytes_lost: u64,
    pub kind: u8,
}

/// What storing a batch of incidents did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MonitorOutcomeWire {
    pub stored: u64,
    pub duplicates: u64,
    /// Leases stopped, each with a `DENIAL_*` byte.
    pub denials: Vec<([u8; 16], u8)>,
    pub frozen: Vec<String>,
}

fn uint(v: u64) -> Value {
    Value::Integer(v.into())
}

fn num(v: &Value) -> Result<u64, DecodeError> {
    as_u64(v).ok_or(DecodeError::Shape("item is not a uint"))
}

fn flag(v: Value) -> Result<bool, DecodeError> {
    match v {
        Value::Bool(b) => Ok(b),
        _ => Err(DecodeError::Shape("item is not a bool")),
    }
}

/// An optional fixed-size byte string is empty when absent.
fn opt_fixed<const N: usize>(v: Value) -> Result<Option<[u8; N]>, DecodeError> {
    match v {
        Value::Bytes(b) if b.is_empty() => Ok(None),
        other => fixed(other).map(Some),
    }
}

fn opt_bytes(v: &Option<impl AsRef<[u8]>>) -> Value {
    Value::Bytes(v.as_ref().map(|b| b.as_ref().to_vec()).unwrap_or_default())
}

fn rows(v: Value, max: usize, what: &'static str) -> Result<Vec<Value>, DecodeError> {
    let Value::Array(items) = v else {
        return Err(DecodeError::Shape(what));
    };
    if items.len() > max {
        return Err(DecodeError::Shape("too many rows"));
    }
    Ok(items)
}

pub(crate) fn incident_views_value(items: &[IncidentViewWire]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|i| {
                Value::Array(vec![
                    Value::Text(i.source.clone()),
                    uint(i.generation),
                    uint(i.segment),
                    uint(i.offset),
                    uint(i.length),
                    uint(i.detector_version as u64),
                    opt_bytes(&i.fingerprint),
                    opt_bytes(&i.lease),
                    Value::Bool(i.local_denied),
                    uint(i.provider as u64),
                    uint(i.time),
                ])
            })
            .collect(),
    )
}

pub(crate) fn incident_views_of(body: Value) -> Result<Vec<IncidentViewWire>, DecodeError> {
    let mut out = Vec::new();
    for item in rows(body, MAX_INCIDENT_ROWS, "incidents is not an array")? {
        let [s, g, seg, off, len, dv, fp, lease, den, prov, t] = array_n(item)?;
        out.push(IncidentViewWire {
            source: text_val(s)?,
            generation: num(&g)?,
            segment: num(&seg)?,
            offset: num(&off)?,
            length: num(&len)?,
            detector_version: u32::try_from(num(&dv)?)
                .map_err(|_| DecodeError::Shape("uint overflows u32"))?,
            fingerprint: opt_fixed(fp)?,
            lease: opt_fixed(lease)?,
            local_denied: flag(den)?,
            provider: u8_val(&prov)?,
            time: num(&t)?,
        });
    }
    Ok(out)
}

pub(crate) fn rotation_value(items: &[RotationItemWire]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|r| {
                Value::Array(vec![
                    Value::Bytes(r.lease.to_vec()),
                    text_array(&r.sources),
                    uint(r.incidents),
                    uint(r.first_seen),
                    Value::Bool(r.local_denied),
                    uint(r.provider as u64),
                ])
            })
            .collect(),
    )
}

pub(crate) fn rotation_of(body: Value) -> Result<Vec<RotationItemWire>, DecodeError> {
    let mut out = Vec::new();
    for item in rows(body, MAX_ROTATION_ITEMS, "items is not an array")? {
        let [lease, sources, n, first, den, prov] = array_n(item)?;
        out.push(RotationItemWire {
            lease: fixed(lease)?,
            sources: text_vec(sources)?,
            incidents: num(&n)?,
            first_seen: num(&first)?,
            local_denied: flag(den)?,
            provider: u8_val(&prov)?,
        });
    }
    Ok(out)
}

pub(crate) fn sources_of(body: Value) -> Result<Vec<String>, DecodeError> {
    let items = rows(body, MAX_FROZEN_SOURCES, "sources is not an array")?;
    items.into_iter().map(text_val).collect()
}

pub(crate) fn monitor_incidents_value(items: &[MonitorIncidentWire]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|i| {
                Value::Array(vec![
                    Value::Text(i.source.clone()),
                    uint(i.generation),
                    uint(i.segment),
                    uint(i.offset),
                    uint(i.length),
                    Value::Bytes(i.fingerprint.to_vec()),
                    opt_bytes(&i.lease),
                    uint(i.detector_version as u64),
                ])
            })
            .collect(),
    )
}

pub(crate) fn monitor_incidents_of(body: Value) -> Result<Vec<MonitorIncidentWire>, DecodeError> {
    let mut out = Vec::new();
    for item in rows(body, MAX_INCIDENT_ROWS, "incidents is not an array")? {
        let [s, g, seg, off, len, fp, lease, dv] = array_n(item)?;
        out.push(MonitorIncidentWire {
            source: text_val(s)?,
            generation: num(&g)?,
            segment: num(&seg)?,
            offset: num(&off)?,
            length: num(&len)?,
            fingerprint: fixed(fp)?,
            lease: opt_fixed(lease)?,
            detector_version: u32::try_from(num(&dv)?)
                .map_err(|_| DecodeError::Shape("uint overflows u32"))?,
        });
    }
    Ok(out)
}

pub(crate) fn cursor_value(c: &MonitorCursorWire) -> Value {
    Value::Array(vec![
        Value::Text(c.source.clone()),
        uint(c.generation),
        uint(c.segment),
        uint(c.offset),
        uint(c.incidents),
    ])
}

pub(crate) fn cursor_of(body: Value) -> Result<MonitorCursorWire, DecodeError> {
    let [s, g, seg, off, n] = array_n(body)?;
    Ok(MonitorCursorWire {
        source: text_val(s)?,
        generation: num(&g)?,
        segment: num(&seg)?,
        offset: num(&off)?,
        incidents: num(&n)?,
    })
}

/// `None` is an empty array, so a source with no cursor yet is distinct from
/// a malformed one.
pub(crate) fn opt_cursor_value(c: &Option<MonitorCursorWire>) -> Value {
    match c {
        Some(c) => cursor_value(c),
        None => Value::Array(Vec::new()),
    }
}

pub(crate) fn opt_cursor_of(body: Value) -> Result<Option<MonitorCursorWire>, DecodeError> {
    match body {
        Value::Array(a) if a.is_empty() => Ok(None),
        other => cursor_of(other).map(Some),
    }
}

pub(crate) fn gap_value(g: &MonitorGapWire) -> Value {
    Value::Array(vec![
        Value::Text(g.source.clone()),
        uint(g.generation),
        uint(g.segment),
        uint(g.offset),
        uint(g.bytes_lost),
        uint(g.kind as u64),
    ])
}

pub(crate) fn gap_of(body: Value) -> Result<MonitorGapWire, DecodeError> {
    let [s, g, seg, off, lost, kind] = array_n(body)?;
    Ok(MonitorGapWire {
        source: text_val(s)?,
        generation: num(&g)?,
        segment: num(&seg)?,
        offset: num(&off)?,
        bytes_lost: num(&lost)?,
        kind: u8_val(&kind)?,
    })
}

pub(crate) fn ack_value(c: &MonitorCursorWire, incidents: &[MonitorIncidentWire]) -> Value {
    Value::Array(vec![cursor_value(c), monitor_incidents_value(incidents)])
}

pub(crate) fn ack_of(
    body: Value,
) -> Result<(MonitorCursorWire, Vec<MonitorIncidentWire>), DecodeError> {
    let [c, i] = array_n(body)?;
    Ok((cursor_of(c)?, monitor_incidents_of(i)?))
}

pub(crate) fn outcome_value(o: &MonitorOutcomeWire) -> Value {
    Value::Array(vec![
        uint(o.stored),
        uint(o.duplicates),
        Value::Array(
            o.denials
                .iter()
                .map(|(l, a)| Value::Array(vec![Value::Bytes(l.to_vec()), uint(*a as u64)]))
                .collect(),
        ),
        text_array(&o.frozen),
    ])
}

pub(crate) fn outcome_of(body: Value) -> Result<MonitorOutcomeWire, DecodeError> {
    let [stored, dup, den, frozen] = array_n(body)?;
    let mut denials = Vec::new();
    for d in rows(den, MAX_INCIDENT_ROWS, "denials is not an array")? {
        let [l, a] = array_n(d)?;
        denials.push((fixed(l)?, u8_val(&a)?));
    }
    Ok(MonitorOutcomeWire {
        stored: num(&stored)?,
        duplicates: num(&dup)?,
        denials,
        frozen: text_vec(frozen)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{message_type, DecodeError, Frame, Message};

    fn rt(message: Message, ty: u64) {
        assert_eq!(message.message_type(), ty);
        let frame = Frame {
            request_id: [3; 16],
            message,
        };
        assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
    }

    fn view(fingerprint: Option<[u8; 32]>) -> IncidentViewWire {
        IncidentViewWire {
            source: "agent-log".into(),
            generation: 2,
            segment: 1,
            offset: 40,
            length: 36,
            detector_version: 1,
            fingerprint,
            lease: Some([7; 16]),
            local_denied: true,
            provider: PROVIDER_UNSUPPORTED,
            time: 99,
        }
    }

    fn mincident(lease: Option<[u8; 16]>) -> MonitorIncidentWire {
        MonitorIncidentWire {
            source: "agent-log".into(),
            generation: 1,
            segment: 0,
            offset: 12,
            length: 40,
            fingerprint: [9; 32],
            lease,
            detector_version: 1,
        }
    }

    fn cursor() -> MonitorCursorWire {
        MonitorCursorWire {
            source: "agent-log".into(),
            generation: 1,
            segment: 0,
            offset: 100,
            incidents: 2,
        }
    }

    #[test]
    fn every_monitor_message_round_trips_and_keeps_its_number() {
        rt(Message::IncidentReportRequest, 86);
        rt(
            Message::IncidentReport {
                incidents: vec![view(Some([5; 32])), view(None)],
            },
            87,
        );
        rt(Message::RotationWorkRequest, 88);
        rt(
            Message::RotationWork {
                items: vec![RotationItemWire {
                    lease: [7; 16],
                    sources: vec!["a".into(), "b".into()],
                    incidents: 3,
                    first_seen: 5,
                    local_denied: true,
                    provider: PROVIDER_PENDING,
                }],
            },
            89,
        );
        rt(Message::FrozenSourcesRequest, 90);
        rt(Message::IncidentBlocksClear { bundle: Vec::new() }, 218);
        rt(
            Message::IncidentBlocksClear {
                bundle: vec![9; 32],
            },
            218,
        );
        rt(Message::IncidentClearRequest { validity_secs: 300 }, 220);
        rt(
            Message::IncidentClearReply {
                request: vec![1; 8],
                payload: vec![2; 8],
            },
            221,
        );
        rt(
            Message::IncidentBlocksCleared {
                leases: vec![[1; 16], [2; 16]],
                sources: vec!["spool".into()],
            },
            219,
        );
        rt(
            Message::FrozenSources {
                sources: vec!["agent-log".into()],
            },
            91,
        );
        rt(
            Message::MonitorCursorRequest {
                source: "agent-log".into(),
            },
            92,
        );
        rt(Message::MonitorCursor { cursor: None }, 93);
        rt(
            Message::MonitorCursor {
                cursor: Some(cursor()),
            },
            93,
        );
        rt(
            Message::MonitorRecordIncidents {
                incidents: vec![mincident(None), mincident(Some([1; 16]))],
            },
            94,
        );
        rt(
            Message::MonitorIncidentsRecorded {
                outcome: MonitorOutcomeWire {
                    stored: 2,
                    duplicates: 1,
                    denials: vec![([1; 16], DENIAL_DURABLE), ([2; 16], DENIAL_NOT_DURABLE)],
                    frozen: vec!["agent-log".into()],
                },
            },
            95,
        );
        rt(
            Message::MonitorRecordGap {
                gap: MonitorGapWire {
                    source: "agent-log".into(),
                    generation: 1,
                    segment: 0,
                    offset: 9,
                    bytes_lost: 4,
                    kind: 1,
                },
            },
            96,
        );
        rt(
            Message::MonitorAckCursor {
                cursor: cursor(),
                incidents: vec![mincident(None)],
            },
            97,
        );
    }

    #[test]
    fn a_hidden_fingerprint_stays_absent_on_the_wire() {
        let hidden = Message::IncidentReport {
            incidents: vec![view(None)],
        };
        let frame = Frame {
            request_id: [3; 16],
            message: hidden,
        };
        let Ok(Frame {
            message: Message::IncidentReport { incidents },
            ..
        }) = Frame::decode_payload(&frame.encode_payload())
        else {
            panic!("did not decode");
        };
        assert_eq!(incidents[0].fingerprint, None);
    }

    #[test]
    fn malformed_monitor_bodies_are_refused_not_truncated() {
        let frame_of = |ty: u64, body: ciborium::value::Value| {
            let mut out = Vec::new();
            ciborium::into_writer(
                &ciborium::value::Value::Array(vec![
                    ciborium::value::Value::Integer(1.into()),
                    ciborium::value::Value::Integer(ty.into()),
                    ciborium::value::Value::Bytes(vec![0; 16]),
                    body,
                ]),
                &mut out,
            )
            .unwrap();
            out
        };
        // A request with a body.
        let bad = frame_of(
            message_type::INCIDENT_REPORT_REQUEST,
            ciborium::value::Value::Array(vec![]),
        );
        assert!(matches!(
            Frame::decode_payload(&bad),
            Err(DecodeError::Shape(_))
        ));
        // A fingerprint of the wrong length.
        let row = ciborium::value::Value::Array(vec![
            ciborium::value::Value::Text("s".into()),
            ciborium::value::Value::Integer(1.into()),
            ciborium::value::Value::Integer(0.into()),
            ciborium::value::Value::Integer(0.into()),
            ciborium::value::Value::Integer(1.into()),
            ciborium::value::Value::Bytes(vec![1; 31]),
            ciborium::value::Value::Bytes(vec![]),
            ciborium::value::Value::Integer(1.into()),
        ]);
        let bad = frame_of(
            message_type::MONITOR_RECORD_INCIDENTS,
            ciborium::value::Value::Array(vec![row]),
        );
        assert!(matches!(
            Frame::decode_payload(&bad),
            Err(DecodeError::Shape(_))
        ));
        // More rows than core's store could hold.
        let many = Message::MonitorRecordIncidents {
            incidents: vec![mincident(None); MAX_INCIDENT_ROWS + 1],
        };
        let frame = Frame {
            request_id: [3; 16],
            message: many,
        };
        assert!(matches!(
            Frame::decode_payload(&frame.encode_payload()),
            Err(DecodeError::Shape(_))
        ));
    }
}
