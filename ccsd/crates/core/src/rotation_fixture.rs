//! The fixture rotation provider's client (feature `test-fixture-rotation-adapter`).
//!
//! TEST-ONLY. No default build has it, so no shipped binary links it. It is a
//! [`ProviderAdapter`] whose rotation operations talk to a FIXTURE provider
//! over a plain TCP line protocol on a loopback address. The fixture provider
//! is a thread of `tests/rotation_process.rs`. It proves the broker's path
//! (poll core, call the adapter, report) against a real socket that the test
//! can cut. It proves nothing about any real provider's rotation API.
//!
//! Lines, one request and one reply per connection:
//!
//! ```text
//! STAGE job_hex op_hex        -> STAGED secret_hex | FAIL | NO
//! CANARY job_hex cand_hex op_hex -> PASS | FAIL | NO
//! RETIRE job_hex old|cand cand_hex op_hex -> DONE | PENDING | FAIL | NO
//! INSPECT op_hex              -> ISSUED handle_hex | NONE | NO
//! SECRET op_hex               -> SECRET secret_hex | NO
//! ```
//!
//! `INSPECT` asks what an operation id left at the provider, the lookup
//! `ProviderAdapter::inspect` has for a mint. An operation the provider acted
//! on answers `ISSUED` with a handle (a staged candidate's handle is its root,
//! as above). `SECRET` returns the staged root again. A reply that does not
//! arrive is `Unknown`, never `NotIssued`.
//!
//! A connection that cannot be opened before anything is sent is a definite
//! `Failed` for a stage. A connection cut after the request was sent, or a
//! reply that does not arrive in time, is `Ambiguous`: the provider may have
//! acted. The staged value is the new root itself: its digest is the handle
//! digest, and the bytes go to the broker, which sends them to core.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use crate::provider::{
    handle_digest, CanaryOutcome, InspectOutcome, MintIntent, ProviderAdapter,
    ProviderCapabilities, ProviderError, ProviderGrant, RetireTarget, RevokeOutcome, RotationCall,
    StageOutcome,
};

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
        .collect()
}

pub struct FixtureRotationAdapter {
    pub addr: SocketAddr,
    pub timeout: Duration,
}

enum Reply {
    Line(String),
    /// Nothing was sent: the provider was not reached.
    NotReached,
    /// The request went out and no reply came: a cut or a timeout.
    Lost,
}

impl FixtureRotationAdapter {
    fn ask(&self, line: &str) -> Reply {
        let Ok(mut s) = TcpStream::connect_timeout(&self.addr, self.timeout) else {
            return Reply::NotReached;
        };
        if s.set_read_timeout(Some(self.timeout)).is_err()
            || s.set_write_timeout(Some(self.timeout)).is_err()
            || s.write_all(format!("{line}\n").as_bytes()).is_err()
        {
            return Reply::Lost;
        }
        let mut reply = String::new();
        match BufReader::new(s).read_line(&mut reply) {
            Ok(n) if n > 0 && reply.ends_with('\n') => Reply::Line(reply.trim().to_string()),
            _ => Reply::Lost,
        }
    }
}

impl ProviderAdapter for FixtureRotationAdapter {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        None
    }

    fn mint(&self, _intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        Err(ProviderError::NotIssued)
    }

    fn revoke(&self, _handle: &[u8], _operation_id: &[u8; 16]) -> RevokeOutcome {
        RevokeOutcome::Failed
    }

    fn inspect(&self, operation_id: &[u8; 16]) -> InspectOutcome {
        match self.ask(&format!("INSPECT {}", hex(operation_id))) {
            Reply::Line(l) => match l.split_once(' ') {
                Some(("ISSUED", h)) => match unhex(h) {
                    Some(handle) if !handle.is_empty() => InspectOutcome::Issued {
                        handle: zeroize::Zeroizing::new(handle),
                        provider_expires_at: 0,
                    },
                    _ => InspectOutcome::Unknown,
                },
                _ if l == "NONE" => InspectOutcome::NotIssued,
                _ if l == "NO" => InspectOutcome::Unsupported,
                _ => InspectOutcome::Unknown,
            },
            Reply::NotReached | Reply::Lost => InspectOutcome::Unknown,
        }
    }

    fn candidate_secret(
        &self,
        o: &RotationCall,
        _handle: &[u8],
    ) -> Option<ccsd_protocol::SecretBytes> {
        match self.ask(&format!("SECRET {}", hex(&o.operation_id))) {
            Reply::Line(l) => match l.split_once(' ') {
                Some(("SECRET", h)) => unhex(h)
                    .filter(|s| !s.is_empty())
                    .map(ccsd_protocol::SecretBytes::new),
                _ => None,
            },
            _ => None,
        }
    }

    fn stage_rotation(&self, o: &RotationCall) -> StageOutcome {
        match self.ask(&format!(
            "STAGE {} {}",
            hex(&o.job_id),
            hex(&o.operation_id)
        )) {
            Reply::Line(l) => match l.split_once(' ') {
                Some(("STAGED", h)) => match unhex(h) {
                    Some(secret) if !secret.is_empty() => StageOutcome::Staged {
                        candidate: handle_digest(&secret),
                        secret: ccsd_protocol::SecretBytes::new(secret),
                    },
                    _ => StageOutcome::Ambiguous,
                },
                _ if l == "NO" => StageOutcome::Unsupported,
                _ if l == "FAIL" => StageOutcome::Failed,
                _ => StageOutcome::Ambiguous,
            },
            Reply::NotReached => StageOutcome::Failed,
            Reply::Lost => StageOutcome::Ambiguous,
        }
    }

    fn canary(&self, o: &RotationCall) -> CanaryOutcome {
        match self.ask(&format!(
            "CANARY {} {} {}",
            hex(&o.job_id),
            hex(&o.candidate),
            hex(&o.operation_id)
        )) {
            Reply::Line(l) => match l.as_str() {
                "PASS" => CanaryOutcome::Passed,
                "FAIL" => CanaryOutcome::Failed,
                "NO" => CanaryOutcome::Unsupported,
                _ => CanaryOutcome::Ambiguous,
            },
            Reply::NotReached | Reply::Lost => CanaryOutcome::Ambiguous,
        }
    }

    fn retire(&self, o: &RotationCall) -> RevokeOutcome {
        let which = match o.target {
            RetireTarget::Old => "old",
            RetireTarget::Candidate => "cand",
        };
        match self.ask(&format!(
            "RETIRE {} {which} {} {}",
            hex(&o.job_id),
            hex(&o.candidate),
            hex(&o.operation_id)
        )) {
            Reply::Line(l) => match l.as_str() {
                "DONE" => RevokeOutcome::Confirmed,
                "PENDING" => RevokeOutcome::Pending,
                "NO" => RevokeOutcome::Unsupported,
                _ => RevokeOutcome::Failed,
            },
            // The retirement may or may not have happened. `RevokeOutcome` has
            // no ambiguous value, so the adapter says it is not confirmed:
            // `Pending` keeps the job `retiring` and a human may retire again.
            // It is never `Failed`, which would end the job.
            Reply::NotReached | Reply::Lost => RevokeOutcome::Pending,
        }
    }
}
