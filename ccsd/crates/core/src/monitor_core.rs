//! What the monitor worker asks of core, and the two ways it asks.
//!
//! ADR 0006 puts the monitor in a process of its own that owns no durable
//! state. [`Monitor`](crate::monitor::Monitor) therefore holds a
//! [`MonitorCore`], not a `Runtime`. A `Runtime` is one implementation: the
//! library and its tests call core in the same process. [`MonitorWire`] is the
//! other: the shipped `ccsd-monitor` process calls core over core's socket
//! (message types 92 to 97). Core authorizes each call from the socket's
//! kernel peer UID, so the `uid` a caller passes is ignored on the wire.
//!
//! A wire failure is [`MonitorError::Wire`]. It carries core's own refusal
//! text or "transport", and never a secret: no message holds matched material.

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use ccsd_protocol::monitor_wire as w;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

use crate::log_source::{GapKind, Position};
use crate::monitor::MonitorError;
use crate::runtime::{CursorRecord, DenialAck, GapRecord, Incident, IncidentOutcome, Runtime};

/// The calls the monitor worker makes of core.
pub trait MonitorCore {
    /// Core's durable cursor for `source`, which a restarted worker resumes from.
    fn monitor_cursor(&self, uid: u32, source: &str) -> Result<Option<CursorRecord>, MonitorError>;
    /// Stores incidents durably and answers every attributable one with a denial.
    fn record_incidents(
        &self,
        uid: u32,
        incidents: &[Incident],
    ) -> Result<IncidentOutcome, MonitorError>;
    /// Journals one loss before any cursor may pass it.
    fn record_gap(&self, uid: u32, gap: &GapRecord) -> Result<(), MonitorError>;
    /// Moves the cursor, which core refuses unless the incidents are durable.
    fn acknowledge_cursor(
        &self,
        uid: u32,
        cursor: &CursorRecord,
        incidents: &[Incident],
    ) -> Result<(), MonitorError>;
    /// Reports the source's health, which gates activation.
    fn report_source_health(
        &self,
        uid: u32,
        source: &str,
        healthy: bool,
    ) -> Result<(), MonitorError>;
}

impl MonitorCore for Runtime {
    fn monitor_cursor(&self, uid: u32, source: &str) -> Result<Option<CursorRecord>, MonitorError> {
        Ok(Runtime::monitor_cursor(self, uid, source)?)
    }
    fn record_incidents(
        &self,
        uid: u32,
        incidents: &[Incident],
    ) -> Result<IncidentOutcome, MonitorError> {
        Ok(Runtime::record_incidents(self, uid, incidents)?)
    }
    fn record_gap(&self, uid: u32, gap: &GapRecord) -> Result<(), MonitorError> {
        Ok(Runtime::record_gap(self, uid, gap)?)
    }
    fn acknowledge_cursor(
        &self,
        uid: u32,
        cursor: &CursorRecord,
        incidents: &[Incident],
    ) -> Result<(), MonitorError> {
        Ok(Runtime::acknowledge_cursor(self, uid, cursor, incidents)?)
    }
    fn report_source_health(
        &self,
        uid: u32,
        source: &str,
        healthy: bool,
    ) -> Result<(), MonitorError> {
        Ok(Runtime::report_source_health(self, uid, source, healthy)?)
    }
}

pub(crate) fn incident_to_wire(i: &Incident) -> w::MonitorIncidentWire {
    w::MonitorIncidentWire {
        source: i.source.clone(),
        generation: i.generation,
        segment: i.at.segment,
        offset: i.at.offset,
        length: i.length,
        fingerprint: i.fingerprint,
        lease: i.lease,
        detector_version: i.detector_version,
    }
}

pub(crate) fn incident_of_wire(i: &w::MonitorIncidentWire) -> Incident {
    Incident {
        source: i.source.clone(),
        generation: i.generation,
        at: Position {
            segment: i.segment,
            offset: i.offset,
        },
        length: i.length,
        fingerprint: i.fingerprint,
        lease: i.lease,
        detector_version: i.detector_version,
    }
}

pub(crate) fn cursor_to_wire(c: &CursorRecord) -> w::MonitorCursorWire {
    w::MonitorCursorWire {
        source: c.source.clone(),
        generation: c.generation,
        segment: c.at.segment,
        offset: c.at.offset,
        incidents: c.incidents,
    }
}

pub(crate) fn cursor_of_wire(c: &w::MonitorCursorWire) -> CursorRecord {
    CursorRecord {
        source: c.source.clone(),
        generation: c.generation,
        at: Position {
            segment: c.segment,
            offset: c.offset,
        },
        incidents: c.incidents,
    }
}

/// How one request reaches core and one reply comes back.
type Transport = Box<dyn Fn(Message) -> Result<Message, MonitorError> + Send + Sync>;

/// The monitor process's client of core's socket. One connection per call, as
/// the other wire clients do, so a restarted core is simply reached again.
pub struct MonitorWire {
    send: Transport,
}

impl MonitorWire {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        let socket: PathBuf = socket.into();
        Self::over(move |m| socket_call(&socket, Duration::from_secs(10), m))
    }

    /// A client over any transport. Tests use it to put core's handler on the
    /// other end of the same encoded frames.
    pub fn over(
        send: impl Fn(Message) -> Result<Message, MonitorError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            send: Box::new(send),
        }
    }

    fn call(&self, message: Message) -> Result<Message, MonitorError> {
        (self.send)(message)
    }

    fn unexpected<T>() -> Result<T, MonitorError> {
        Err(MonitorError::Wire("unexpected reply".into()))
    }
}

impl MonitorCore for MonitorWire {
    fn monitor_cursor(
        &self,
        _uid: u32,
        source: &str,
    ) -> Result<Option<CursorRecord>, MonitorError> {
        match self.call(Message::MonitorCursorRequest {
            source: source.to_string(),
        })? {
            Message::MonitorCursor { cursor } => Ok(cursor.as_ref().map(cursor_of_wire)),
            _ => Self::unexpected(),
        }
    }

    fn record_incidents(
        &self,
        _uid: u32,
        incidents: &[Incident],
    ) -> Result<IncidentOutcome, MonitorError> {
        if incidents.is_empty() {
            return Ok(IncidentOutcome::default());
        }
        match self.call(Message::MonitorRecordIncidents {
            incidents: incidents.iter().map(incident_to_wire).collect(),
        })? {
            Message::MonitorIncidentsRecorded { outcome } => Ok(IncidentOutcome {
                stored: outcome.stored as usize,
                duplicates: outcome.duplicates as usize,
                denials: outcome
                    .denials
                    .into_iter()
                    .map(|(l, a)| {
                        (
                            l,
                            match a {
                                w::DENIAL_DURABLE => DenialAck::Durable {
                                    journal_recorded: true,
                                },
                                w::DENIAL_DURABLE_LATCH_ONLY => DenialAck::Durable {
                                    journal_recorded: false,
                                },
                                _ => DenialAck::NotDurable,
                            },
                        )
                    })
                    .collect(),
                frozen: outcome.frozen,
            }),
            _ => Self::unexpected(),
        }
    }

    fn record_gap(&self, _uid: u32, gap: &GapRecord) -> Result<(), MonitorError> {
        match self.call(Message::MonitorRecordGap {
            gap: w::MonitorGapWire {
                source: gap.source.clone(),
                generation: gap.generation,
                segment: gap.at.segment,
                offset: gap.at.offset,
                bytes_lost: gap.bytes_lost,
                kind: gap.kind.code(),
            },
        })? {
            Message::ControlOk => Ok(()),
            _ => Self::unexpected(),
        }
    }

    fn acknowledge_cursor(
        &self,
        _uid: u32,
        cursor: &CursorRecord,
        incidents: &[Incident],
    ) -> Result<(), MonitorError> {
        match self.call(Message::MonitorAckCursor {
            cursor: cursor_to_wire(cursor),
            incidents: incidents.iter().map(incident_to_wire).collect(),
        })? {
            Message::ControlOk => Ok(()),
            _ => Self::unexpected(),
        }
    }

    fn report_source_health(
        &self,
        _uid: u32,
        source: &str,
        healthy: bool,
    ) -> Result<(), MonitorError> {
        match self.call(Message::ReportSourceHealth {
            source: source.to_string(),
            healthy,
        })? {
            Message::ControlOk => Ok(()),
            _ => Self::unexpected(),
        }
    }
}

fn socket_call(
    socket: &std::path::Path,
    timeout: Duration,
    message: Message,
) -> Result<Message, MonitorError> {
    let t = |_| MonitorError::Wire("transport".into());
    let mut s = UnixStream::connect(socket).map_err(t)?;
    s.set_read_timeout(Some(timeout))
        .and_then(|_| s.set_write_timeout(Some(timeout)))
        .map_err(t)?;
    write_frame(
        &mut s,
        &Frame {
            request_id: [9; 16],
            message,
        },
    )
    .map_err(t)?;
    let reply = read_frame(&mut s).map_err(|_| MonitorError::Wire("transport".into()))?;
    match reply.message {
        Message::RuntimeRefused { reason, .. } => Err(MonitorError::Wire(reason)),
        Message::Error(code) => Err(MonitorError::Wire(format!("{code:?}"))),
        m => Ok(m),
    }
}

/// Maps a wire gap kind back, refusing one this build does not know.
pub(crate) fn gap_kind(code: u8) -> Option<GapKind> {
    GapKind::from_code(code)
}
