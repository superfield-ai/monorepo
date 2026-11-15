//! The clients of core's team messages (ADR 0001, wire types 113 to 120).
//!
//! `ccsd-ctl team ...` is the administrator's command and `ccsd-approver
//! fetch` reads what an approver reviews. Both act as the caller's own kernel
//! UID: core derives the requester from the socket, so nothing here can name
//! one. The approver's private key never touches this module or the socket:
//! an approver signs a fetched request on its own and only a bundle of
//! signatures comes back (`ccsd-ctl team execute`).

use std::io::Write;
use std::path::Path;

use ccsd_protocol::{team_wire as w, Message};

use crate::approval::{ApprovalRequest, Roster};
use crate::provider_client::{ProviderClient, WireError};

/// The text a refusal shows: core's own reason, never a secret.
pub fn wire_text(what: &str, e: WireError) -> String {
    match e {
        WireError::Refused(reason) => format!("{what}: refused: {reason}; nothing changed"),
        other => format!("{what}: {other:?}"),
    }
}

impl ProviderClient {
    /// Puts an operation before the approvers. Returns the canonical request
    /// bytes. The requester is the caller's kernel UID, never a field.
    pub fn team_request(&self, request: w::TeamRequestWire) -> Result<Vec<u8>, WireError> {
        match self.call(Message::TeamRequest { request })? {
            Message::TeamRequestReply { request } => Ok(request),
            _ => Err(WireError::Unexpected),
        }
    }

    pub fn team_execute(&self, bundle: Vec<u8>) -> Result<w::TeamOutcomeWire, WireError> {
        match self.call(Message::TeamExecute { bundle })? {
            Message::TeamOutcome { outcome } => Ok(outcome),
            _ => Err(WireError::Unexpected),
        }
    }

    /// The canonical roster bytes, none when no roster is enrolled.
    pub fn team_roster(&self) -> Result<Option<Vec<u8>>, WireError> {
        match self.call(Message::TeamRosterRequest)? {
            Message::TeamRoster { roster } if roster.is_empty() => Ok(None),
            Message::TeamRoster { roster } => Ok(Some(roster)),
            _ => Err(WireError::Unexpected),
        }
    }

    pub fn team_pending(&self) -> Result<Vec<w::TeamPendingWire>, WireError> {
        match self.call(Message::TeamPendingRequest)? {
            Message::TeamPending { items } => Ok(items),
            _ => Err(WireError::Unexpected),
        }
    }
}

/// Writes a new file with mode 0600, refusing one that exists.
pub fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Writes `OPID.request` and `OPID.payload` into `dir` and returns the lines
/// that describe the request. The request is decoded first: bytes core would
/// not have produced are refused here, not written.
pub fn write_request_files(
    dir: &Path,
    request: &[u8],
    payload: &[u8],
) -> Result<Vec<String>, String> {
    let r =
        ApprovalRequest::decode(request).map_err(|e| format!("core sent a bad request: {e:?}"))?;
    let op = hex::encode(r.operation_id);
    let req_file = dir.join(format!("{op}.request"));
    let pay_file = dir.join(format!("{op}.payload"));
    write_new(&req_file, request)?;
    write_new(&pay_file, payload)?;
    Ok(vec![
        format!("operation_id {op}"),
        format!("action {:?}", r.action),
        format!("requester {}", r.requester_id),
        format!("expires_at {}", r.expires_at),
        format!("request_hash {}", hex::encode(r.request_hash())),
        format!("request_file {}", req_file.display()),
        format!("payload_file {}", pay_file.display()),
    ])
}

/// The outcome as `name value` lines.
pub fn display_outcome(o: &w::TeamOutcomeWire) -> String {
    let mut s = format!(
        "operation_id {}\naction {}\npolicy_epoch {}\nroster_epoch {}\ntier {}\nsigner_count {}\nrecorded {}\n",
        hex::encode(o.operation_id),
        crate::approval::ApprovalAction::from_u8(o.action).map_or_else(|| format!("unknown({})", o.action), |a| format!("{a:?}")),
        o.policy_epoch,
        o.roster_epoch,
        if o.tier == 2 { "hardware" } else { "software" },
        o.signer_count,
        o.recorded
    );
    for n in &o.signers {
        s.push_str(&format!("signer {}\n", n.escape_debug()));
    }
    if let Some(e) = &o.export {
        s.push_str(&format!(
            "export {} version {} recipient {}\n",
            e.path.escape_debug(),
            e.version,
            hex::encode(e.recipient_key_hash)
        ));
    }
    s
}

/// One-line roster summary for the operator.
pub fn display_roster(r: &Roster) -> String {
    let mut s = format!(
        "roster epoch {} threshold {} of {}\n",
        r.epoch,
        r.threshold,
        r.entries.len()
    );
    for e in &r.entries {
        s.push_str(&format!(
            "approver {} key {} {}\n",
            e.id.escape_debug(),
            hex::encode(e.public_key),
            if e.revoked { "REVOKED" } else { "active" }
        ));
    }
    s
}
