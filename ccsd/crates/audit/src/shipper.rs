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
//!
//! A restart of core opens a new stream epoch. Before it ships the current
//! epoch the shipper ships every earlier epoch of the incarnation (ADR 0032):
//! it asks core for the epochs, asks the sink which sequences of each it
//! already retains, and pulls the rest from core's journal. It resumes at the
//! sink's retained head, so a killed shipper or a second restart repeats
//! nothing that matters. Receipts stay for the current epoch only.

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
    /// The current epoch for which every earlier epoch is known to be
    /// retained. Zero means none yet. The shipper asks again when it changes.
    history_done_for: AtomicU64,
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
            history_done_for: AtomicU64::new(0),
        }
    }

    /// Ships every earlier epoch than `current` that the sink does not yet
    /// hold in full. Returns the records appended.
    fn ship_history(&self, current: u64) -> Result<usize, ShipError> {
        if self.history_done_for.load(Ordering::Relaxed) == current {
            return Ok(0);
        }
        let Message::AuditEpochs { epochs } = self.call(Message::AuditEpochsRequest)? else {
            return Err(ShipError::Core("not an audit epochs reply".into()));
        };
        let mut shipped = 0;
        for e in epochs.iter().filter(|e| e.epoch < current && e.records > 0) {
            let stream = StreamId {
                store_id: e.store_id,
                incarnation: e.incarnation,
                epoch: e.epoch,
            };
            // The sink's retained head: the longest run from 1.
            let have = self.sink.sequences(stream).map_err(ShipError::Sink)?;
            let mut after = 0;
            for s in have {
                if s == after + 1 {
                    after = s;
                } else if s > after + 1 {
                    break;
                }
            }
            while after < e.records {
                let Message::AuditBatch { batch } = self.call(Message::AuditHistoryPull {
                    epoch: e.epoch,
                    after,
                    max: 256,
                })?
                else {
                    return Err(ShipError::Core("not an audit batch".into()));
                };
                if batch.records.is_empty() {
                    return Err(ShipError::Core(format!(
                        "core has no records of epoch {} above {after}",
                        e.epoch
                    )));
                }
                let mut objs = Vec::with_capacity(batch.records.len());
                let first = after + 1;
                for r in &batch.records {
                    let signed = SignedAudit {
                        bytes: r.bytes.clone(),
                        signature: r.signature,
                    };
                    let rec = AuditRecord::decode(&signed.bytes)
                        .map_err(|_| ShipError::Core("core sent an undecodable record".into()))?;
                    if rec.stream_epoch != e.epoch || rec.sequence != after + 1 {
                        return Err(ShipError::Core(
                            "core sent a record out of order or of another epoch".into(),
                        ));
                    }
                    objs.push(object_bytes(&signed));
                    after = rec.sequence;
                }
                // One durable commit for the whole pull.
                self.sink
                    .append_batch(stream, first, &objs)
                    .map_err(ShipError::Sink)?;
                shipped += objs.len();
            }
        }
        self.history_done_for.store(current, Ordering::Relaxed);
        Ok(shipped)
    }

    fn flush_run(
        &self,
        stream: StreamId,
        first: u64,
        run: &mut Vec<Vec<u8>>,
        pass: &mut Pass,
    ) -> Result<(), ShipError> {
        if run.is_empty() {
            return Ok(());
        }
        self.sink
            .append_batch(stream, first, run)
            .map_err(ShipError::Sink)?;
        pass.shipped += run.len();
        run.clear();
        Ok(())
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
        #[cfg(feature = "test-lying-shipper")]
        let ship_earlier = !self.lie;
        #[cfg(not(feature = "test-lying-shipper"))]
        let ship_earlier = true;
        if ship_earlier && batch.epoch > 1 {
            pass.shipped += self.ship_history(batch.epoch)?;
        }
        let mut last = None;
        // Consecutive records go to the sink as one batch, one durable commit.
        let mut run: Vec<Vec<u8>> = Vec::new();
        let mut run_first = 0;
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
            if !run.is_empty() && run_first + run.len() as u64 != rec.sequence {
                self.flush_run(stream, run_first, &mut run, &mut pass)?;
            }
            if run.is_empty() {
                run_first = rec.sequence;
            }
            run.push(object_bytes(&signed));
            last = Some((rec.sequence, signed.hash()));
        }
        self.flush_run(stream, run_first, &mut run, &mut pass)?;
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
