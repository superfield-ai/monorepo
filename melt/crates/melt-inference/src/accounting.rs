//! Tokens and cost in integer micro-units. A micro-unit is one millionth of the currency the rates are written in.
//! No floating point is used anywhere in the money path, so a fixed sequence of calls always gives the same totals.

use serde::{Deserialize, Serialize};

/// The tokens one call used, as the provider reported them. `input_tokens` excludes the cache reads and cache
/// writes, which are counted apart because they are priced apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_input_tokens = self
            .cache_read_input_tokens
            .saturating_add(other.cache_read_input_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .saturating_add(other.cache_creation_input_tokens);
    }
}

/// Prices in micro-units per million tokens. A price of 3 currency units per million input tokens is
/// `input_per_mtok: 3_000_000`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rates {
    pub input_per_mtok: u64,
    pub output_per_mtok: u64,
    pub cache_read_per_mtok: u64,
    pub cache_write_per_mtok: u64,
}

const MTOK: u128 = 1_000_000;

fn ceil_div(n: u128, d: u128) -> u64 {
    let q = n.div_ceil(d);
    u64::try_from(q).unwrap_or(u64::MAX)
}

impl Rates {
    /// The cost of `usage`: every term summed first, then divided by a million and rounded up once.
    pub fn cost(&self, usage: &Usage) -> u64 {
        let sum = u128::from(usage.input_tokens) * u128::from(self.input_per_mtok)
            + u128::from(usage.output_tokens) * u128::from(self.output_per_mtok)
            + u128::from(usage.cache_read_input_tokens) * u128::from(self.cache_read_per_mtok)
            + u128::from(usage.cache_creation_input_tokens) * u128::from(self.cache_write_per_mtok);
        ceil_div(sum, MTOK)
    }

    /// The reservation for one request: its input estimate at the input rate plus the most output tokens it may
    /// produce at the output rate, rounded up.
    pub fn estimate(&self, input_tokens: u64, max_output_tokens: u64) -> u64 {
        self.cost(&Usage {
            input_tokens,
            output_tokens: max_output_tokens,
            ..Usage::default()
        })
    }
}
