#![allow(dead_code)]
use std::path::PathBuf;

use ccsd_audit::sink::StreamId;
use ccsd_audit::verifier::object_bytes;
use ccsd_core::audit::{genesis_hash, Action, AuditRecord, AuditSigner, SignedAudit};
use ccsd_core::receipt::RecordLog;

pub const STORE: [u8; 16] = [7; 16];
pub const KEY_ID: [u8; 16] = [9; 16];
pub const SEED: [u8; 32] = [1; 32];

pub fn stream(inc: u64) -> StreamId {
    StreamId {
        store_id: STORE,
        incarnation: inc,
        epoch: 1,
    }
}

pub fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ccsd-audit-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    d
}

pub fn record(s: StreamId, seq: u64, prev: [u8; 32]) -> AuditRecord {
    AuditRecord {
        store_id: s.store_id,
        incarnation: s.incarnation,
        stream_epoch: s.epoch,
        sequence: seq,
        prev_hash: prev,
        event_id: [seq as u8; 16],
        time: 1000 + seq,
        principal_uid: 1000,
        action: Action::SessionUse as u8,
        session_id: [0; 16],
        policy_epoch: 1,
        outcome: 0,
        detail: [0; 32],
    }
}

/// A signed chain of `n` records from genesis, plus core's view of it.
pub struct Chain {
    pub signer: AuditSigner,
    pub records: Vec<SignedAudit>,
    pub stream: StreamId,
}

impl Chain {
    pub fn new(inc: u64, n: u64) -> Self {
        let mut c = Chain {
            signer: AuditSigner::generate().unwrap(),
            records: vec![],
            stream: stream(inc),
        };
        for _ in 0..n {
            c.push();
        }
        c
    }

    pub fn push(&mut self) {
        let s = self.stream;
        let prev = self
            .records
            .last()
            .map(|r| r.hash())
            .unwrap_or_else(|| genesis_hash(&s.store_id, s.incarnation, s.epoch, &[0; 32]));
        let rec = record(s, self.records.len() as u64 + 1, prev);
        self.records.push(self.signer.sign(&rec));
    }

    pub fn object(&self, seq: u64) -> Vec<u8> {
        object_bytes(&self.records[seq as usize - 1])
    }

    pub fn hash(&self, seq: u64) -> [u8; 32] {
        self.records[seq as usize - 1].hash()
    }
}

impl RecordLog for Chain {
    fn record_hash(&self, s: u64) -> Option<[u8; 32]> {
        self.records
            .get((s as usize).checked_sub(1)?)
            .map(|r| r.hash())
    }
}
