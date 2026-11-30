//! What a refused `SessionRenew` means for whoever keeps a broker serving on the session (ccsd ADR 0035, item 11).
//!
//! Every renewal loop that binds sessions reads core's refusal code through [`judge`], so none of them takes a late
//! renewal for a lost session, or binds a new one after a denial.

/// The meaning of a `RuntimeRefused` code that answers a `SessionRenew`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenewRefusal {
    /// Renewed too early (8) or the window would not grow (9). Core checked the session first: it is alive.
    TooEarly,
    /// The session is over and nothing denies it: core does not know it, such as one an unclean restart closed (12),
    /// it expired (14), or it belongs to an older policy (16). A new session may be bound, under today's policy.
    Over,
    /// A denial covers the session, its principal or the store (13). Stop serving and bind nothing.
    Denied,
    /// Core did not decide: the session may still be live. Ask again. A late observation (17), a reconcile or a
    /// stopped store (2), a journal fault (25, 99), a lost audit receipt (22) and every other code.
    Later,
}

pub fn judge(code: u16) -> RenewRefusal {
    match code {
        8 | 9 => RenewRefusal::TooEarly,
        12 | 14 | 16 => RenewRefusal::Over,
        13 => RenewRefusal::Denied,
        _ => RenewRefusal::Later,
    }
}
