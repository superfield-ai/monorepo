//! Signed audit retention receipts and the fail-closed deadline (ADR 0011).
//!
//! Core trusts no shipper acknowledgement in the hardened profile. The
//! acknowledged sequence advances only on a [`SignedReceipt`] that core checks
//! itself: an Ed25519 signature (through `ring`) by a pinned issuer key over
//! the deterministic CBOR `[1, store_id, store_incarnation, stream_epoch,
//! sequence, record_hash, retained_at, receipt_key_id]`, the store, incarnation
//! and stream epoch core's own, a sequence above the current one, a
//! `record_hash` equal to the hash of core's own record at that sequence, and
//! a `retained_at` within the skew of core's clock. The sequence never moves
//! backwards.
//!
//! The deadline is computed from core's head sequence and the newest valid
//! receipt: alert after 10 s, deny new grants and proxy use after 60 s, and a
//! later valid receipt lifts the denial. Time comes from the caller's clock
//! reading, and a reading older than one already seen is not believed.
//!
//! This is a library with a clock seam. It has no wire, owns no socket and is
//! not yet called from the runtime's grant and proxy-use gates: the caller
//! feeds it core's head sequence and asks [`ReceiptTracker::gate`].
//! Development mode may trust the shipper's own acknowledgement
//! ([`Trust::DevelopmentShipperAck`]). That trust is declared as a
//! [`ReceiptEvent::TrustDeclared`] audit event and in [`ReceiptTracker::report`],
//! and [`ReceiptTracker::new`] refuses it under the hardened profile.

use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};

use crate::audit::{Action, OUTCOME_DENIED_BASE};
use crate::codec::{self, CodecError, Fields};
use crate::platform::Profile;

pub const RECEIPT_VERSION: u64 = 1;
pub const RECEIPT_DOMAIN: &[u8] = b"ccsd-audit-receipt-v1\0";
pub const MAX_RECEIPT_BYTES: usize = 256;
/// Seconds without a valid receipt, while records are unacknowledged, before an alert.
pub const ALERT_AFTER_SECS: u64 = 10;
/// Seconds before new grants and proxy use are denied.
pub const DENY_AFTER_SECS: u64 = 60;
/// Default allowed distance between `retained_at` and core's clock.
pub const DEFAULT_SKEW_SECS: u64 = 30;

/// A receipt's fields, in signing order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub store_id: [u8; 16],
    pub store_incarnation: u64,
    pub stream_epoch: u64,
    pub sequence: u64,
    pub record_hash: [u8; 32],
    pub retained_at: u64,
    pub receipt_key_id: [u8; 16],
}

impl Receipt {
    pub fn encode(&self) -> Vec<u8> {
        codec::encode(&codec::array(vec![
            codec::uint(RECEIPT_VERSION),
            codec::bytes(&self.store_id),
            codec::uint(self.store_incarnation),
            codec::uint(self.stream_epoch),
            codec::uint(self.sequence),
            codec::bytes(&self.record_hash),
            codec::uint(self.retained_at),
            codec::bytes(&self.receipt_key_id),
        ]))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let value = codec::decode_canonical(bytes, MAX_RECEIPT_BYTES)?;
        let mut f = Fields::new(&value)?;
        if f.u64()? != RECEIPT_VERSION {
            return Err(CodecError::Shape);
        }
        let r = Receipt {
            store_id: f.fixed()?,
            store_incarnation: f.u64()?,
            stream_epoch: f.u64()?,
            sequence: f.u64()?,
            record_hash: f.fixed()?,
            retained_at: f.u64()?,
            receipt_key_id: f.fixed()?,
        };
        f.finish()?;
        Ok(r)
    }
}

/// Receipt bytes and the issuer's signature over [`RECEIPT_DOMAIN`] and the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedReceipt {
    pub bytes: Vec<u8>,
    pub signature: [u8; 64],
}

fn signed_input(bytes: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(RECEIPT_DOMAIN.len() + bytes.len());
    v.extend_from_slice(RECEIPT_DOMAIN);
    v.extend_from_slice(bytes);
    v
}

/// The receipt issuer: the sink, or the independent verifier of architecture
/// section 5. Core never holds this key. It lives here so the local
/// two-process deployment and the tests have an issuer.
pub struct ReceiptIssuer {
    pair: Ed25519KeyPair,
    key_id: [u8; 16],
}

impl ReceiptIssuer {
    pub fn from_seed(seed: &[u8; 32], key_id: [u8; 16]) -> Result<Self, ReceiptError> {
        let pair = Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| ReceiptError::BadKey)?;
        Ok(Self { pair, key_id })
    }

    pub fn key_id(&self) -> [u8; 16] {
        self.key_id
    }

    pub fn public_key(&self) -> [u8; 32] {
        let mut k = [0u8; 32];
        k.copy_from_slice(self.pair.public_key().as_ref());
        k
    }

    /// Signs a receipt that names this issuer's key id.
    pub fn sign(&self, mut r: Receipt) -> SignedReceipt {
        r.receipt_key_id = self.key_id;
        let bytes = r.encode();
        let sig = self.pair.sign(&signed_input(&bytes));
        let mut signature = [0u8; 64];
        signature.copy_from_slice(sig.as_ref());
        SignedReceipt { bytes, signature }
    }
}

/// The key id `ccsd-ctl verifier-key create` gives a receipt issuer: the first
/// 16 bytes of SHA-256 over a domain and the issuer's public key, so the same
/// seed always has the same id and two seeds almost never share one.
pub fn issuer_key_id(public_key: &[u8; 32]) -> [u8; 16] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"ccsd-receipt-issuer-key-id-v1\0");
    ctx.update(public_key);
    let mut id = [0u8; 16];
    id.copy_from_slice(&ctx.finish().as_ref()[..16]);
    id
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptError {
    BadKey,
}

/// An issuer public key core pins: by configuration in development, by signed
/// policy in team mode (ADR 0021).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedKey {
    pub key_id: [u8; 16],
    pub public_key: [u8; 32],
}

/// Whose word advances the acknowledged sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// Only a verified receipt from a pinned issuer.
    Receipts,
    /// Development only: the shipper's own acknowledgement.
    DevelopmentShipperAck,
}

/// Core's own audit records, as the verifier sees them.
pub trait RecordLog {
    /// The hash of core's own record at `sequence`, if core has one.
    fn record_hash(&self, sequence: u64) -> Option<[u8; 32]>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptConfig {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    pub stream_epoch: u64,
    pub skew_secs: u64,
    pub pinned: Vec<PinnedKey>,
    pub trust: Trust,
    pub profile: Profile,
    /// Test-only: believe an unsigned or shipper-only acknowledgement.
    #[cfg(feature = "test-defeat-receipt-trust")]
    pub defeat_trust_unsigned_ack: bool,
    /// Test-only: do not compare the receipt's record hash with core's own
    /// record. A receipt for an object the store never retained then advances.
    #[cfg(feature = "test-defeat-receipt-trust")]
    pub defeat_skip_hash_match: bool,
    /// Test-only: keys a rotation retired that core still honors, so a receipt
    /// signed by a retired key is taken as if the pin set had not changed.
    #[cfg(feature = "test-defeat-receipt-trust")]
    pub defeat_keep_pins: Vec<PinnedKey>,
}

impl ReceiptConfig {
    pub fn new(
        store_id: [u8; 16],
        incarnation: u64,
        stream_epoch: u64,
        pinned: Vec<PinnedKey>,
        profile: Profile,
    ) -> Self {
        Self {
            store_id,
            incarnation,
            stream_epoch,
            skew_secs: DEFAULT_SKEW_SECS,
            pinned,
            trust: Trust::Receipts,
            profile,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_trust_unsigned_ack: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_skip_hash_match: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_keep_pins: Vec::new(),
        }
    }
}

/// Why a receipt was ignored. Each is audited as `receipt_rejected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Malformed,
    UnpinnedKey,
    BadSignature,
    WrongStore,
    /// An incarnation other than core's own (older, or not this one).
    WrongIncarnation,
    /// A stream epoch other than core's own.
    WrongEpoch,
    NotAboveCurrent,
    /// Core has no record at that sequence.
    UnknownSequence,
    HashMismatch,
    RetainedOutsideSkew,
    /// A shipper acknowledgement where only receipts are trusted.
    ShipperAckNotTrusted,
}

impl Rejection {
    /// The audit outcome: [`OUTCOME_DENIED_BASE`] plus 60 plus a reason number.
    /// Wire and refusal-code tables are untouched: there is no wire here.
    pub fn outcome(self) -> u16 {
        OUTCOME_DENIED_BASE + 60 + self as u16
    }
}

/// An audit event the tracker raised. The runtime journals it with
/// [`ReceiptEvent::audit_parts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptEvent {
    /// A receipt was ignored. `sequence` is the receipt's claim, or 0 if unreadable.
    Rejected { reason: Rejection, sequence: u64 },
    /// The acknowledged sequence now stands at this value.
    Advanced { sequence: u64 },
    /// Development trust of the shipper's acknowledgement, declared once at start.
    TrustDeclared { trust: Trust },
}

impl ReceiptEvent {
    /// The audit action, outcome and detail digest. The detail binds the
    /// event kind and the sequence and holds no key and no signature.
    pub fn audit_parts(&self) -> (Action, u16, [u8; 32]) {
        let (action, outcome, tag, seq): (Action, u16, u8, u64) = match *self {
            ReceiptEvent::Rejected { reason, sequence } => {
                (Action::ReceiptRejected, reason.outcome(), 1, sequence)
            }
            ReceiptEvent::Advanced { sequence } => (
                Action::ReceiptAdvanced,
                crate::audit::OUTCOME_ALLOWED,
                2,
                sequence,
            ),
            ReceiptEvent::TrustDeclared { trust } => (
                Action::ReceiptTrust,
                match trust {
                    Trust::Receipts => crate::audit::OUTCOME_ALLOWED,
                    Trust::DevelopmentShipperAck => crate::audit::OUTCOME_ALLOWED_DEVELOPMENT_RESET,
                },
                3,
                0,
            ),
        };
        let mut h = Sha256::new();
        h.update(b"ccsd-receipt-event-v1\0");
        h.update([tag]);
        h.update(seq.to_le_bytes());
        (action, outcome, h.finalize().into())
    }
}

/// Retention health, from the newest valid receipt and core's head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// Every record up to core's head is acknowledged, or the lag is under 10 s.
    Ok,
    /// 10 s or more without a valid receipt while records are unacknowledged.
    Alert,
    /// 60 s or more: new grants and proxy use are denied.
    Deny,
}

/// The tracker was refused at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartRefusal {
    /// The hardened profile refuses to trust the shipper's acknowledgement.
    ShipperAckInHardened,
}

/// What the operator report says about acknowledgement trust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub trust: Trust,
    pub acknowledged: u64,
    pub head: u64,
    pub health: Health,
    /// A plain sentence: the development trust is named, never hidden.
    pub statement: &'static str,
}

pub struct ReceiptTracker {
    cfg: ReceiptConfig,
    acknowledged: u64,
    head: u64,
    /// When the oldest unacknowledged lag began, or the newest valid receipt.
    anchor: u64,
    high_water: u64,
    events: Vec<ReceiptEvent>,
}

impl ReceiptTracker {
    /// Starts at `now` with nothing acknowledged and an empty log. A
    /// development shipper trust is refused under the hardened profile and
    /// declared as an audit event otherwise.
    pub fn new(cfg: ReceiptConfig, now: u64) -> Result<Self, StartRefusal> {
        if cfg.trust == Trust::DevelopmentShipperAck && cfg.profile == Profile::Hardened {
            return Err(StartRefusal::ShipperAckInHardened);
        }
        let mut events = Vec::new();
        if cfg.trust == Trust::DevelopmentShipperAck {
            events.push(ReceiptEvent::TrustDeclared { trust: cfg.trust });
        }
        Ok(Self {
            cfg,
            acknowledged: 0,
            head: 0,
            anchor: now,
            high_water: now,
            events,
        })
    }

    /// Starts after a restart. The age of the backlog was not kept, so an
    /// unknown age is treated as the deny age: it fails closed until a valid
    /// receipt covers `head` (architecture section 5).
    pub fn restarted(cfg: ReceiptConfig, now: u64, head: u64) -> Result<Self, StartRefusal> {
        let mut t = Self::new(cfg, now)?;
        t.head = head;
        if head > 0 {
            t.anchor = now.saturating_sub(DENY_AFTER_SECS);
        }
        Ok(t)
    }

    fn effective(&mut self, now: u64) -> u64 {
        // A clock reading older than one already seen is not believed.
        self.high_water = self.high_water.max(now);
        self.high_water
    }

    /// Whose word advances the acknowledged sequence.
    pub fn trust(&self) -> Trust {
        self.cfg.trust
    }

    pub fn acknowledged(&self) -> u64 {
        self.acknowledged
    }

    /// Core's head sequence moved. Starts the lag clock when the first
    /// unacknowledged record appears.
    pub fn note_head(&mut self, head: u64, now: u64) {
        let now = self.effective(now);
        if head > self.head {
            if self.head <= self.acknowledged {
                self.anchor = now;
            }
            self.head = head;
        }
    }

    pub fn take_events(&mut self) -> Vec<ReceiptEvent> {
        std::mem::take(&mut self.events)
    }

    fn reject(&mut self, reason: Rejection, sequence: u64) -> Rejection {
        self.events
            .push(ReceiptEvent::Rejected { reason, sequence });
        reason
    }

    /// Verifies one receipt. On success the acknowledged sequence is the
    /// receipt's. On any failure nothing moves and `receipt_rejected` is queued.
    pub fn accept(
        &mut self,
        signed: &SignedReceipt,
        log: &dyn RecordLog,
        now: u64,
    ) -> Result<u64, Rejection> {
        let now = self.effective(now);
        let r = match Receipt::decode(&signed.bytes) {
            Ok(r) => r,
            Err(_) => return Err(self.reject(Rejection::Malformed, 0)),
        };
        let seq = r.sequence;
        #[cfg(feature = "test-defeat-receipt-trust")]
        let skip_signature = self.cfg.defeat_trust_unsigned_ack;
        #[cfg(not(feature = "test-defeat-receipt-trust"))]
        let skip_signature = false;
        if !skip_signature {
            #[cfg(feature = "test-defeat-receipt-trust")]
            let kept: &[PinnedKey] = &self.cfg.defeat_keep_pins;
            #[cfg(not(feature = "test-defeat-receipt-trust"))]
            let kept: &[PinnedKey] = &[];
            let Some(pin) = self
                .cfg
                .pinned
                .iter()
                .chain(kept)
                .find(|p| p.key_id == r.receipt_key_id)
            else {
                return Err(self.reject(Rejection::UnpinnedKey, seq));
            };
            let key = UnparsedPublicKey::new(&ED25519, pin.public_key);
            if key
                .verify(&signed_input(&signed.bytes), &signed.signature)
                .is_err()
            {
                return Err(self.reject(Rejection::BadSignature, seq));
            }
        }
        if r.store_id != self.cfg.store_id {
            return Err(self.reject(Rejection::WrongStore, seq));
        }
        if r.store_incarnation != self.cfg.incarnation {
            return Err(self.reject(Rejection::WrongIncarnation, seq));
        }
        if r.stream_epoch != self.cfg.stream_epoch {
            return Err(self.reject(Rejection::WrongEpoch, seq));
        }
        if seq <= self.acknowledged {
            return Err(self.reject(Rejection::NotAboveCurrent, seq));
        }
        match log.record_hash(seq) {
            None => return Err(self.reject(Rejection::UnknownSequence, seq)),
            Some(h) if h != r.record_hash && !self.skip_hash_match() => {
                return Err(self.reject(Rejection::HashMismatch, seq))
            }
            Some(_) => {}
        }
        if r.retained_at.abs_diff(now) > self.cfg.skew_secs {
            return Err(self.reject(Rejection::RetainedOutsideSkew, seq));
        }
        self.advance(seq, now);
        Ok(seq)
    }

    fn skip_hash_match(&self) -> bool {
        #[cfg(feature = "test-defeat-receipt-trust")]
        return self.cfg.defeat_skip_hash_match;
        #[cfg(not(feature = "test-defeat-receipt-trust"))]
        false
    }

    /// The shipper's own acknowledgement. Only the development trust takes
    /// it. Every other configuration ignores it and audits the rejection.
    pub fn accept_shipper_ack(&mut self, sequence: u64, now: u64) -> Result<u64, Rejection> {
        let now = self.effective(now);
        #[cfg(feature = "test-defeat-receipt-trust")]
        let defeated = self.cfg.defeat_trust_unsigned_ack;
        #[cfg(not(feature = "test-defeat-receipt-trust"))]
        let defeated = false;
        if self.cfg.trust != Trust::DevelopmentShipperAck && !defeated {
            return Err(self.reject(Rejection::ShipperAckNotTrusted, sequence));
        }
        if sequence <= self.acknowledged {
            return Err(self.reject(Rejection::NotAboveCurrent, sequence));
        }
        self.advance(sequence, now);
        Ok(sequence)
    }

    fn advance(&mut self, seq: u64, now: u64) {
        self.acknowledged = seq;
        self.anchor = now;
        self.events.push(ReceiptEvent::Advanced { sequence: seq });
    }

    /// Retention health at `now`.
    pub fn health(&mut self, now: u64) -> Health {
        let now = self.effective(now);
        if self.head <= self.acknowledged {
            return Health::Ok;
        }
        let age = now.saturating_sub(self.anchor);
        if age >= DENY_AFTER_SECS {
            Health::Deny
        } else if age >= ALERT_AFTER_SECS {
            Health::Alert
        } else {
            Health::Ok
        }
    }

    /// The grant and proxy-use gate: refuses once the deny age is reached.
    pub fn gate(&mut self, now: u64) -> Result<(), Health> {
        match self.health(now) {
            Health::Deny => Err(Health::Deny),
            _ => Ok(()),
        }
    }

    /// The operator report: trust, positions and health.
    pub fn report(&mut self, now: u64) -> Report {
        let health = self.health(now);
        Report {
            trust: self.cfg.trust,
            acknowledged: self.acknowledged,
            head: self.head,
            health,
            statement: match self.cfg.trust {
                Trust::Receipts => "acknowledgement advances only on a verified signed receipt",
                Trust::DevelopmentShipperAck => {
                    "DEVELOPMENT: the shipper's own acknowledgement is trusted; \
                     no retention guarantee against a compromised shipper"
                }
            },
        }
    }
}

#[cfg(test)]
#[path = "receipt_tests.rs"]
mod tests;
