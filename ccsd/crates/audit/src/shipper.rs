//! The audit shipper (ADR 0024): carries core's signed audit records to the
//! sink and what proves retention back to core.
//!
//! It runs as its own process under its own UID and holds no signing key. Each
//! pass reads core's unacknowledged records over core's socket, appends each
//! to the sink (the sink takes the same bytes twice, so a killed shipper loses
//! nothing and repeats nothing that matters), asks the independent verifier for
//! a receipt for the newest record and hands that receipt to core. Core checks
//! the receipt itself. Without a verifier the shipper sends its own
//! acknowledgement, which only core's declared development trust accepts.
//!
//! The shipper keeps no durable state: it resumes from the acknowledged
//! sequence core reports, because core sends only unacknowledged records.

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ccsd_core::audit::{AuditRecord, SignedAudit};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

use crate::sink::{AuditSink, SinkError, StreamId};
use crate::verifier::object_bytes;
use crate::verifier_server::RemoteVerifier;

/// Why a pass did not finish. The loop logs it and tries again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShipError {
    /// Core's socket or core's answer.
    Core(String),
    /// Core refused with a code and a reason.
    Refused {
        code: u16,
        reason: String,
    },
    Sink(SinkError),
    Verifier(String),
}

/// What one pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pass {
    /// Records appended to the sink.
    pub shipped: usize,
    /// The sequence core was asked to acknowledge.
    pub reported: Option<u64>,
}

pub struct Shipper {
    core_socket: PathBuf,
    sink: Box<dyn AuditSink>,
    verifier: Option<RemoteVerifier>,
    /// Test-only: retain nothing and acknowledge the head.
    #[cfg(feature = "test-lying-shipper")]
    pub lie: bool,
    ids: AtomicU64,
}

impl Shipper {
    pub fn new(
        core_socket: PathBuf,
        sink: Box<dyn AuditSink>,
        verifier: Option<RemoteVerifier>,
    ) -> Self {
        Self {
            core_socket,
            sink,
            verifier,
            #[cfg(feature = "test-lying-shipper")]
            lie: false,
            ids: AtomicU64::new(1),
        }
    }

    fn call(&self, message: Message) -> Result<Message, ShipError> {
        let mut c = UnixStream::connect(&self.core_socket)
            .map_err(|e| ShipError::Core(format!("connect: {e}")))?;
        let t = Some(std::time::Duration::from_secs(10));
        let _ = c.set_read_timeout(t);
        let _ = c.set_write_timeout(t);
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&self.ids.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        id[8..].copy_from_slice(&u64::from(std::process::id()).to_le_bytes());
        write_frame(
            &mut c,
            &Frame {
                request_id: id,
                message,
            },
        )
        .map_err(|e| ShipError::Core(format!("write: {e}")))?;
        let f = read_frame(&mut c).map_err(|e| ShipError::Core(format!("read: {e}")))?;
        match f.message {
            Message::RuntimeRefused { code, reason } => Err(ShipError::Refused { code, reason }),
            Message::Error(e) => Err(ShipError::Core(format!("error frame {e:?}"))),
            m => Ok(m),
        }
    }

    /// One pass: pull, retain, ask for a receipt, return it.
    pub fn run_once(&self) -> Result<Pass, ShipError> {
        let Message::AuditBatch { batch } = self.call(Message::AuditPull { after: 0, max: 256 })?
        else {
            return Err(ShipError::Core("not an audit batch".into()));
        };
        let stream = StreamId {
            store_id: batch.store_id,
            incarnation: batch.incarnation,
            epoch: batch.epoch,
        };
        let mut pass = Pass::default();
        let mut last = None;
        for r in &batch.records {
            let signed = SignedAudit {
                bytes: r.bytes.clone(),
                signature: r.signature,
            };
            let rec = AuditRecord::decode(&signed.bytes)
                .map_err(|_| ShipError::Core("core sent an undecodable record".into()))?;
            #[cfg(feature = "test-lying-shipper")]
            if self.lie {
                last = Some((rec.sequence, signed.hash()));
                continue;
            }
            self.sink
                .append(stream, rec.sequence, &object_bytes(&signed))
                .map_err(ShipError::Sink)?;
            pass.shipped += 1;
            last = Some((rec.sequence, signed.hash()));
        }
        let Some((sequence, hash)) = last else {
            return Ok(pass);
        };
        pass.reported = Some(sequence);
        #[cfg(feature = "test-lying-shipper")]
        let ask_verifier = !self.lie;
        #[cfg(not(feature = "test-lying-shipper"))]
        let ask_verifier = true;
        match &self.verifier {
            Some(v) if ask_verifier => {
                let s = v
                    .request(stream, sequence, hash)
                    .map_err(ShipError::Verifier)?;
                self.call(Message::ReceiptSubmit {
                    receipt: s.bytes,
                    signature: s.signature,
                })?;
            }
            _ => {
                self.call(Message::ShipperAck { sequence })?;
            }
        }
        Ok(pass)
    }
}
