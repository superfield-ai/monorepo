//! Core's side of the monitor messages (types 86 to 97).
//!
//! [`serve`] answers one request from the peer's kernel UID, and nothing else
//! decides who may see what: every rule is the library's own.
//!
//! * `incident_report` gives every local reader the rows. The fingerprint is
//!   present only for a configured monitor or a listed responder, because
//!   [`Runtime::incident_report`] sets it from the same UID.
//! * `rotation_work` is refused to a UID that is not a monitor, a responder or
//!   an administrator.
//! * `frozen_sources` names sources and nothing else, so any local reader
//!   may ask.
//! * The monitor calls (92 to 97) are refused to a UID that is not a configured
//!   monitor, by the same checks [`Runtime`] applies to the library call.
//!
//! No reply holds matched material. A lease id appears where the library's
//! report has it, which is the same rule.

use ccsd_protocol::monitor_wire as w;
use ccsd_protocol::Message;

use crate::log_source::GapKind;
use crate::monitor_core::{cursor_of_wire, cursor_to_wire, gap_kind, incident_of_wire};
use crate::runtime::{
    DenialAck, GapRecord, IncidentView, MonitorFault, ProviderStatus, Refusal, RotationItem,
    Runtime,
};

/// Test-only: switches off one rule to show what it prevents. No shipped path
/// sets one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Read the incident report as the configured monitor, whoever asks.
    ReportAsMonitor(u32),
}

fn provider(p: ProviderStatus) -> u8 {
    match p {
        ProviderStatus::Pending => w::PROVIDER_PENDING,
        ProviderStatus::Unsupported => w::PROVIDER_UNSUPPORTED,
        ProviderStatus::Confirmed => w::PROVIDER_CONFIRMED,
        ProviderStatus::Failed => w::PROVIDER_FAILED,
        ProviderStatus::Expired => w::PROVIDER_EXPIRED,
    }
}

fn view(v: IncidentView) -> w::IncidentViewWire {
    w::IncidentViewWire {
        source: v.source,
        generation: v.generation,
        segment: v.at.segment,
        offset: v.at.offset,
        length: v.length,
        detector_version: v.detector_version,
        fingerprint: v.fingerprint,
        lease: v.lease,
        local_denied: v.local_denied,
        provider: provider(v.provider),
        time: v.time,
    }
}

fn rotation(r: RotationItem) -> w::RotationItemWire {
    w::RotationItemWire {
        lease: r.lease,
        sources: r.sources.into_iter().collect(),
        incidents: r.incidents as u64,
        first_seen: r.first_seen,
        local_denied: r.local_denied,
        provider: provider(r.provider),
    }
}

/// Whether `m` is one of the messages [`serve`] answers.
pub fn is_monitor_request(m: &Message) -> bool {
    matches!(
        m,
        Message::IncidentReportRequest
            | Message::RotationWorkRequest
            | Message::FrozenSourcesRequest
            | Message::MonitorCursorRequest { .. }
            | Message::MonitorRecordIncidents { .. }
            | Message::MonitorRecordGap { .. }
            | Message::MonitorAckCursor { .. }
            | Message::IncidentBlocksClear { .. }
            | Message::IncidentClearRequest { .. }
    )
}

/// Answers one monitor message from `uid`, the kernel UID of the peer.
pub fn serve(rt: &Runtime, uid: u32, message: Message) -> Result<Message, Refusal> {
    serve_with(rt, uid, message, Defeat::None)
}

/// [`serve`] with one rule optionally switched off.
pub fn serve_with(
    rt: &Runtime,
    uid: u32,
    message: Message,
    defeat: Defeat,
) -> Result<Message, Refusal> {
    match message {
        Message::IncidentReportRequest => {
            let reader = match defeat {
                Defeat::ReportAsMonitor(m) => m,
                Defeat::None => uid,
            };
            Ok(Message::IncidentReport {
                incidents: rt.incident_report(reader)?.into_iter().map(view).collect(),
            })
        }
        Message::IncidentClearRequest { validity_secs } => {
            let r = rt.incident_clear_request(uid, validity_secs)?;
            Ok(Message::IncidentClearReply {
                request: r.request,
                payload: r.payload,
            })
        }
        Message::IncidentBlocksClear { bundle } => {
            let c = if bundle.is_empty() {
                rt.clear_incident_blocks(uid)?
            } else {
                rt.clear_incident_blocks_approved(uid, &bundle)?
            };
            Ok(Message::IncidentBlocksCleared {
                leases: c.leases,
                sources: c.sources,
            })
        }
        Message::RotationWorkRequest => Ok(Message::RotationWork {
            items: rt.rotation_work(uid)?.into_iter().map(rotation).collect(),
        }),
        Message::FrozenSourcesRequest => Ok(Message::FrozenSources {
            sources: rt.frozen_sources()?.into_iter().collect(),
        }),
        Message::MonitorCursorRequest { source } => Ok(Message::MonitorCursor {
            cursor: rt
                .monitor_cursor(uid, &source)?
                .as_ref()
                .map(cursor_to_wire),
        }),
        Message::MonitorRecordIncidents { incidents } => {
            let incidents: Vec<_> = incidents.iter().map(incident_of_wire).collect();
            let o = rt.record_incidents(uid, &incidents)?;
            Ok(Message::MonitorIncidentsRecorded {
                outcome: w::MonitorOutcomeWire {
                    stored: o.stored as u64,
                    duplicates: o.duplicates as u64,
                    denials: o
                        .denials
                        .into_iter()
                        .map(|(l, a)| {
                            (
                                l,
                                match a {
                                    DenialAck::Durable {
                                        journal_recorded: true,
                                    } => w::DENIAL_DURABLE,
                                    DenialAck::Durable {
                                        journal_recorded: false,
                                    } => w::DENIAL_DURABLE_LATCH_ONLY,
                                    DenialAck::NotDurable => w::DENIAL_NOT_DURABLE,
                                },
                            )
                        })
                        .collect(),
                    frozen: o.frozen,
                },
            })
        }
        Message::MonitorRecordGap { gap } => {
            // A kind this build does not know cannot be recorded as a loss.
            // Only a monitor is told so: any other UID is `Unauthorized`.
            let Some(kind): Option<GapKind> = gap_kind(gap.kind) else {
                rt.require_monitor(uid)?;
                return Err(Refusal::Monitor(MonitorFault::UnknownGapKind));
            };
            rt.record_gap(
                uid,
                &GapRecord {
                    source: gap.source,
                    generation: gap.generation,
                    at: crate::log_source::Position {
                        segment: gap.segment,
                        offset: gap.offset,
                    },
                    bytes_lost: gap.bytes_lost,
                    kind,
                },
            )?;
            Ok(Message::ControlOk)
        }
        Message::MonitorAckCursor { cursor, incidents } => {
            let incidents: Vec<_> = incidents.iter().map(incident_of_wire).collect();
            rt.acknowledge_cursor(uid, &cursor_of_wire(&cursor), &incidents)?;
            Ok(Message::ControlOk)
        }
        // The monitor's health report (49) is also dispatched by the daemon
        // itself. It is answered here too so one handler serves a monitor.
        Message::ReportSourceHealth { source, healthy } => {
            rt.report_source_health(uid, &source, healthy)?;
            Ok(Message::ControlOk)
        }
        _ => Err(Refusal::Unauthorized),
    }
}

#[cfg(test)]
#[path = "monitor_wire_tests.rs"]
mod tests;
