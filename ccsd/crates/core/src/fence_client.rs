//! The client of core's fence messages (ADR 0027, wire types 176 to 178).
//!
//! `ccsd-ctl fence ...` is the administrator's command. It acts as the
//! caller's own kernel UID and sends no key. Evidence is a file of canonical
//! CBOR that the signers produced elsewhere ([`crate::fencing_wire`]).

use ccsd_protocol::fence_wire as w;
use ccsd_protocol::Message;

use crate::provider_client::{ProviderClient, WireError};

impl ProviderClient {
    /// The fence: its state, what is missing, and what a signer must name.
    pub fn fence_status(&self) -> Result<w::FenceStatusWire, WireError> {
        match self.call(Message::FenceStatusRequest)? {
            Message::FenceStatus { status } => Ok(status),
            _ => Err(WireError::Unexpected),
        }
    }

    /// Submits one step (`FENCE_SUBMIT_*`) with its evidence, if it takes any.
    pub fn fence_submit(
        &self,
        kind: u8,
        evidence: Vec<u8>,
    ) -> Result<w::FenceStatusWire, WireError> {
        match self.call(Message::FenceSubmit { kind, evidence })? {
            Message::FenceStatus { status } => Ok(status),
            _ => Err(WireError::Unexpected),
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn missing_name(code: u8) -> &'static str {
    match code {
        1 => "item1.seal_revoked",
        2 => "item1.providers_disabled",
        3 => "item1.gateway_removed",
        4 => "item1.incarnation_recorded",
        w::FENCE_MISSING_ITEM2 => "item2.evidence",
        w::FENCE_MISSING_STATE => "not_fenced_state",
        _ => "unknown",
    }
}

/// The `name value` lines `ccsd-ctl fence status` prints. No key or signature.
pub fn display_status(s: &w::FenceStatusWire) -> String {
    let state = match s.state {
        w::FENCE_STATE_REQUESTED => "requested",
        w::FENCE_STATE_FENCED => "fenced",
        w::FENCE_STATE_VERIFIED => "verified",
        w::FENCE_STATE_ACTIVATED => "activated",
        _ => "unknown",
    };
    let item2 = match s.item2 {
        0 => "none",
        1 => "infrastructure_record",
        2 => "manual_attestation",
        3 => "expiry_wait",
        _ => "unknown",
    };
    let missing = if s.missing.is_empty() {
        "none".to_string()
    } else {
        s.missing
            .iter()
            .map(|m| missing_name(*m))
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut out = format!(
        "state {state}\nmissing {missing}\nitem2 {item2}\nstore_id {}\nold_instance {}\nnew_instance {}\nnew_incarnation {}\nnonce {}",
        hex(&s.store_id),
        hex(&s.old_instance),
        hex(&s.new_instance),
        s.new_incarnation,
        hex(&s.nonce),
    );
    if !s.unfenced_end_condition.is_empty() {
        out.push_str(&format!(
            "\nunfenced_end_condition {}",
            s.unfenced_end_condition
        ));
    }
    out
}

/// The submit kind for a word, `None` for an unknown one.
pub fn submit_kind(word: &str) -> Option<u8> {
    match word {
        "item1" => Some(w::FENCE_SUBMIT_ITEM1),
        "infrastructure" => Some(w::FENCE_SUBMIT_INFRASTRUCTURE),
        "manual" => Some(w::FENCE_SUBMIT_MANUAL),
        "expiry-wait" => Some(w::FENCE_SUBMIT_EXPIRY_WAIT),
        "unfenced" => Some(w::FENCE_SUBMIT_UNFENCED),
        "activate" => Some(w::FENCE_SUBMIT_ACTIVATE),
        _ => None,
    }
}

/// Whether a kind carries an evidence file.
pub fn takes_evidence(kind: u8) -> bool {
    matches!(
        kind,
        w::FENCE_SUBMIT_INFRASTRUCTURE | w::FENCE_SUBMIT_MANUAL | w::FENCE_SUBMIT_UNFENCED
    )
}
