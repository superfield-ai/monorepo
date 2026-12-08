//! Batch handles and results.
//!
//! A [`BatchHandle`] holds the provider's batch id and the reservation made at submit. Fetching its results settles
//! every item and releases the rest. Cancelling it releases what is unsettled after the provider confirms. Dropping
//! it releases nothing: the reservation stays held so the cap stays conservative, and
//! `InferenceClient::outstanding_reservations` lists it.
//!
//! A handle serializes to a small [`BatchRecord`]: the provider batch id, the micro-units reserved per item, the
//! submit time and the distinct models. The app stores it however it likes and, after a restart, gives it to
//! `InferenceClient::adopt_batch` to re-register the reservation. Melt does not store it: the ledger is memory only.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize, Serializer};

use crate::cap::{OverCap, ReservationId};
use crate::client::Completion;
use crate::request::InferenceRequest;

/// What survives a restart: enough to re-register the reservation and fetch the results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchRecord {
    pub batch_id: String,
    /// Micro-units reserved for each item, by item id.
    pub reserved_micros: BTreeMap<String, u64>,
    /// Seconds since the Unix epoch.
    pub submitted_at: u64,
    /// The distinct models the items asked for, sorted, so an adopted batch's spans still name
    /// `gen_ai.request.model`. Empty in a record stored before this field existed.
    #[serde(default)]
    pub models: Vec<String>,
}

pub struct BatchHandle {
    pub(crate) reservation: ReservationId,
    pub(crate) record: BatchRecord,
    /// The requests, so results decode against what was asked. Empty for an adopted batch.
    pub(crate) requests: BTreeMap<String, InferenceRequest>,
}

impl BatchHandle {
    pub fn batch_id(&self) -> &str {
        &self.record.batch_id
    }

    pub fn record(&self) -> BatchRecord {
        self.record.clone()
    }

    pub fn reserved_micros(&self) -> u64 {
        self.record.reserved_micros.values().sum()
    }

    pub fn len(&self) -> usize {
        self.record.reserved_micros.len()
    }

    pub fn is_empty(&self) -> bool {
        self.record.reserved_micros.is_empty()
    }

    /// The `gen_ai.request.model` value every span about this batch carries.
    pub(crate) fn model_attr(&self) -> String {
        crate::span::batch_model(&self.record.models)
    }
}

impl fmt::Debug for BatchHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BatchHandle")
            .field("batch_id", &self.record.batch_id)
            .field("items", &self.record.reserved_micros.len())
            .field("reserved_micros", &self.reserved_micros())
            .field("submitted_at", &self.record.submitted_at)
            .finish()
    }
}

/// A handle serializes as its record.
impl Serialize for BatchHandle {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.record.serialize(s)
    }
}

/// Why one batch item has no completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemError {
    /// The provider reports the item failed, with its error type and message.
    Errored {
        error_type: String,
        message: String,
    },
    Canceled,
    Expired,
    /// The results file had no line for the item.
    Missing,
    /// The item's message did not decode.
    Malformed,
    /// The model declined to answer. The completion is the same type a single call returns, with
    /// `stop_reason: Some(StopReason::Refused)` and its usage settled.
    Refused(Box<Completion>),
}

/// One item's result. `cost_micros` is what was settled for it, whatever the outcome.
#[derive(Debug)]
pub struct BatchItemResult {
    pub custom_id: String,
    pub outcome: Result<Completion, ItemError>,
    pub reserved_micros: u64,
    pub cost_micros: u64,
    /// Set when the actual cost passed the reservation. The overrun is in spent.
    pub over_cap: Option<OverCap>,
}

#[derive(Debug)]
pub struct BatchResults {
    pub batch_id: String,
    /// One per submitted item, in item id order.
    pub items: Vec<BatchItemResult>,
    pub settled_micros: u64,
    pub released_micros: u64,
}
