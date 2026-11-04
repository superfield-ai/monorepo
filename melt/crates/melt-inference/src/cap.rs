//! The in-process spend ledger: reserve, settle, release, under one lock.
//!
//! Admission is one critical section. `reserve` reads the totals, checks `estimate + reserved + spent <= cap`, and
//! records the reservation without letting go of the lock, so two submissions that each fit but together pass the
//! cap cannot both be admitted. Single calls and batches use the same path, so a call made while a batch holds a
//! reservation counts that reservation against the cap.
//!
//! The ledger is memory only. A process that restarts forgets its reservations. `InferenceClient::adopt_batch`
//! re-registers one from a stored `BatchRecord` (`melt/docs/design/inference.md`, Grounding and spend).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::accounting::{Rates, Usage};

/// A refusal at admission. Carries the four numbers the check compared, all in micro-units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapRefused {
    pub estimate: u64,
    pub already_reserved: u64,
    pub spent: u64,
    pub cap: u64,
}

impl fmt::Display for CapRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "spend cap refused: estimate {} + reserved {} + spent {} would pass the cap {} (micro-units)",
            self.estimate, self.already_reserved, self.spent, self.cap
        )
    }
}

/// An item whose actual cost passed what was reserved for it. The actual cost is recorded as spent, never clipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverCap {
    pub reserved: u64,
    pub actual: u64,
}

/// What settling one item did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settlement {
    pub reserved: u64,
    pub cost: u64,
    pub over_cap: Option<OverCap>,
}

/// A reservation still held, as `InferenceClient::outstanding_reservations` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutstandingReservation {
    /// The provider's batch id, or `None` for a single call in flight.
    pub batch_id: Option<String>,
    pub reserved_micros: u64,
    pub items: usize,
}

/// The ledger's totals at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerSnapshot {
    pub cap_micros: u64,
    pub spent_micros: u64,
    pub reserved_micros: u64,
    pub usage: Usage,
    /// Items settled: one per single call, one per batch item.
    pub settled_items: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReservationId(u64);

#[derive(Debug)]
struct Reservation {
    batch_id: Option<String>,
    items: BTreeMap<String, u64>,
}

#[derive(Debug, Default)]
struct State {
    next_id: u64,
    spent: u64,
    reserved: u64,
    usage: Usage,
    settled_items: u64,
    reservations: BTreeMap<ReservationId, Reservation>,
}

#[derive(Debug)]
pub struct Ledger {
    cap: u64,
    rates: Rates,
    state: Mutex<State>,
}

impl Ledger {
    pub fn new(cap_micros: u64, rates: Rates) -> Ledger {
        Ledger {
            cap: cap_micros,
            rates,
            state: Mutex::new(State::default()),
        }
    }

    pub fn rates(&self) -> &Rates {
        &self.rates
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Reserve every item of one submission atomically, or refuse all of them. `items` maps an item id to its
    /// estimate in micro-units.
    pub fn reserve(
        &self,
        batch_id: Option<String>,
        items: Vec<(String, u64)>,
    ) -> Result<ReservationId, CapRefused> {
        let mut st = self.lock();
        let mut estimate: u64 = 0;
        let mut map = BTreeMap::new();
        for (id, micros) in items {
            estimate = estimate.saturating_add(micros);
            *map.entry(id).or_insert(0u64) += micros;
        }
        let total = estimate
            .saturating_add(st.reserved)
            .saturating_add(st.spent);
        if total > self.cap {
            return Err(CapRefused {
                estimate,
                already_reserved: st.reserved,
                spent: st.spent,
                cap: self.cap,
            });
        }
        st.next_id += 1;
        let id = ReservationId(st.next_id);
        st.reserved += estimate;
        st.reservations.insert(
            id,
            Reservation {
                batch_id,
                items: map,
            },
        );
        Ok(id)
    }

    /// Name the provider batch a reservation belongs to, once the provider has accepted it.
    pub fn attach_batch_id(&self, id: ReservationId, batch_id: &str) {
        if let Some(r) = self.lock().reservations.get_mut(&id) {
            r.batch_id = Some(batch_id.to_string());
        }
    }

    /// Settle one item at its actual usage: its reservation is removed, its actual cost is added to spent, and the
    /// rest is released. An item that is not reserved (already settled, or never reserved) is charged its actual cost
    /// with nothing released, so usage is never lost.
    pub fn settle(&self, id: ReservationId, item: &str, usage: &Usage) -> Settlement {
        let cost = self.rates.cost(usage);
        let mut st = self.lock();
        let mut reserved = 0;
        let mut empty = false;
        if let Some(r) = st.reservations.get_mut(&id) {
            reserved = r.items.remove(item).unwrap_or(0);
            empty = r.items.is_empty();
        }
        if empty {
            st.reservations.remove(&id);
        }
        st.reserved = st.reserved.saturating_sub(reserved);
        st.spent = st.spent.saturating_add(cost);
        st.usage.add(usage);
        st.settled_items += 1;
        Settlement {
            reserved,
            cost,
            over_cap: (cost > reserved).then_some(OverCap {
                reserved,
                actual: cost,
            }),
        }
    }

    /// Release whatever is left of a reservation, unspent. Returns the micro-units released.
    pub fn release(&self, id: ReservationId) -> u64 {
        let mut st = self.lock();
        let freed = st
            .reservations
            .remove(&id)
            .map(|r| r.items.values().sum::<u64>())
            .unwrap_or(0);
        st.reserved = st.reserved.saturating_sub(freed);
        freed
    }

    /// The micro-units still reserved under `id`.
    pub fn reserved_for(&self, id: ReservationId) -> u64 {
        self.lock()
            .reservations
            .get(&id)
            .map(|r| r.items.values().sum())
            .unwrap_or(0)
    }

    pub fn outstanding(&self) -> Vec<OutstandingReservation> {
        self.lock()
            .reservations
            .values()
            .map(|r| OutstandingReservation {
                batch_id: r.batch_id.clone(),
                reserved_micros: r.items.values().sum(),
                items: r.items.len(),
            })
            .collect()
    }

    pub fn snapshot(&self) -> LedgerSnapshot {
        let st = self.lock();
        LedgerSnapshot {
            cap_micros: self.cap,
            spent_micros: st.spent,
            reserved_micros: st.reserved,
            usage: st.usage,
            settled_items: st.settled_items,
        }
    }
}
