//! Budget and spend: the one definition, with the one check.
//!
//! `forge-core` re-exports these, so `forge_core::Spend` and
//! `forge_flow_model::spend::Spend` are the same type. The check lives here so
//! that [`crate::reduce::reduce`] can refuse to issue a costly command without
//! a database in sight.

use serde::{Deserialize, Serialize};

/// A ceiling on what a flow execution (and everything it nest-runs) may
/// spend. This, not a depth or cycle limit, is what makes an intentionally
/// self-referential flow terminate: recursion itself is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Budget {
    pub max_tokens: Option<u64>,
    pub max_usd: Option<f64>,
}

/// Cumulative spend charged against a *root* execution: nested executions
/// triggered via `@skill:<id>` share their root's wallet rather than getting
/// their own, so a nested loop can't dodge its parent's ceiling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Spend {
    pub tokens: u64,
    pub usd: f64,
}

impl Spend {
    /// This spend with `delta` charged on top.
    pub fn plus(self, delta: Spend) -> Spend {
        Spend {
            tokens: self.tokens + delta.tokens,
            usd: self.usd + delta.usd,
        }
    }
}

impl Budget {
    /// `Err` with the reason when `spend` is at or over a ceiling.
    pub fn check(&self, spend: &Spend) -> Result<(), String> {
        if let Some(max_tokens) = self.max_tokens {
            if spend.tokens >= max_tokens {
                return Err(format!(
                    "budget exhausted: {} of {} tokens used",
                    spend.tokens, max_tokens
                ));
            }
        }
        if let Some(max_usd) = self.max_usd {
            if spend.usd >= max_usd {
                return Err(format!(
                    "budget exhausted: ${:.4} of ${:.4} used",
                    spend.usd, max_usd
                ));
            }
        }
        Ok(())
    }
}

/// [`Budget::check`] over an optional budget: no budget is always headroom.
pub fn check_budget(budget: Option<&Budget>, spend: &Spend) -> Result<(), String> {
    match budget {
        Some(b) => b.check(spend),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_or_over_either_ceiling_is_exhausted() {
        let b = Budget {
            max_tokens: Some(10),
            max_usd: Some(1.0),
        };
        assert!(b
            .check(&Spend {
                tokens: 9,
                usd: 0.5
            })
            .is_ok());
        assert!(b
            .check(&Spend {
                tokens: 10,
                usd: 0.0
            })
            .is_err());
        assert!(b
            .check(&Spend {
                tokens: 0,
                usd: 1.0
            })
            .is_err());
        assert!(check_budget(
            None,
            &Spend {
                tokens: 99,
                usd: 99.0
            }
        )
        .is_ok());
    }
}
