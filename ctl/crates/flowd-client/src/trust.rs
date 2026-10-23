//! Trust-anchor rotation for the client (`trust-rotation`,
//! `docs/technical/daemon.md` §9.3).
//!
//! Every function takes `now` (unix seconds) explicitly so rotation steps are
//! testable without a clock.
//!
//! * Planned rotation: old and new anchors are both accepted for a bounded
//!   window, then the old anchor is retired.
//! * Compromise rotation: only an independent administrative channel may
//!   order it, the old anchors are dropped at once, and a client that has not
//!   heard from that channel within `max_offline_secs` fails closed.
//! * Redirects: a request carrying a credential never follows one.

use crate::{build_tls_config_from_der, ClientError};
use tokio_rustls::rustls::ClientConfig as RustlsClientConfig;

/// Longest planned-rotation overlap the client will honour (7 days).
pub const MAX_ROTATION_WINDOW_SECS: u64 = 7 * 24 * 3600;

/// One trusted TLS anchor, identified by an operator label and its DER bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustAnchor {
    pub id: String,
    pub der: Vec<u8>,
}

impl TrustAnchor {
    pub fn new(id: impl Into<String>, der: Vec<u8>) -> Self {
        Self { id: id.into(), der }
    }
}

/// How a rotation order reached the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationChannel {
    /// Delivered over the TLS connection being rotated. Never sufficient for
    /// a compromise: the compromised anchor could forge it.
    InBand,
    /// Delivered over a channel independent of the TLS anchors (operator
    /// config push, out-of-band pinned file, package update).
    Administrative,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustError {
    /// The window is zero or longer than [`MAX_ROTATION_WINDOW_SECS`].
    WindowOutOfBounds(u64),
    /// A rotation is already in progress.
    RotationInProgress,
    /// Compromise rotation must come over the administrative channel.
    CompromiseNeedsAdministrativeChannel,
    /// The client has not heard from the administrative channel in time.
    StaleFailClosed { age_secs: u64, max_secs: u64 },
    /// No anchor is currently acceptable.
    NoAnchors,
}

impl std::fmt::Display for TrustError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WindowOutOfBounds(w) => write!(
                f,
                "rotation window {w}s must be between 1 and {MAX_ROTATION_WINDOW_SECS}s"
            ),
            Self::RotationInProgress => write!(f, "a planned rotation is already in progress"),
            Self::CompromiseNeedsAdministrativeChannel => write!(
                f,
                "compromise rotation must arrive over the independent administrative channel"
            ),
            Self::StaleFailClosed { age_secs, max_secs } => write!(
                f,
                "trust state is {age_secs}s old (max {max_secs}s) with no administrative confirmation: failing closed"
            ),
            Self::NoAnchors => write!(f, "no trust anchor is currently acceptable"),
        }
    }
}

impl std::error::Error for TrustError {}

impl From<TrustError> for ClientError {
    fn from(e: TrustError) -> Self {
        ClientError::Tls(e.to_string())
    }
}

#[derive(Debug, Clone)]
struct Retiring {
    anchor: TrustAnchor,
    until: u64,
}

/// The client's set of acceptable anchors over time.
#[derive(Debug, Clone)]
pub struct TrustStore {
    current: TrustAnchor,
    retiring: Option<Retiring>,
    /// Last time the administrative channel confirmed this state.
    last_admin_confirmation: u64,
    max_offline_secs: u64,
}

impl TrustStore {
    pub fn new(current: TrustAnchor, now: u64, max_offline_secs: u64) -> Self {
        Self {
            current,
            retiring: None,
            last_admin_confirmation: now,
            max_offline_secs,
        }
    }

    /// Record a heartbeat from the administrative channel.
    pub fn confirm_administrative(&mut self, now: u64) {
        self.last_admin_confirmation = now;
    }

    /// Start a planned rotation: `new` becomes current, the old anchor stays
    /// acceptable until `now + window_secs`.
    pub fn begin_planned_rotation(
        &mut self,
        new: TrustAnchor,
        now: u64,
        window_secs: u64,
    ) -> Result<(), TrustError> {
        if window_secs == 0 || window_secs > MAX_ROTATION_WINDOW_SECS {
            return Err(TrustError::WindowOutOfBounds(window_secs));
        }
        self.settle(now);
        if self.retiring.is_some() {
            return Err(TrustError::RotationInProgress);
        }
        let old = std::mem::replace(&mut self.current, new);
        self.retiring = Some(Retiring {
            anchor: old,
            until: now.saturating_add(window_secs),
        });
        Ok(())
    }

    /// Compromise rotation: drop every old anchor immediately. Refused unless
    /// the order came over the administrative channel.
    pub fn compromise_rotate(
        &mut self,
        new: TrustAnchor,
        channel: RotationChannel,
        now: u64,
    ) -> Result<(), TrustError> {
        if channel != RotationChannel::Administrative {
            return Err(TrustError::CompromiseNeedsAdministrativeChannel);
        }
        self.current = new;
        self.retiring = None;
        self.last_admin_confirmation = now;
        Ok(())
    }

    fn settle(&mut self, now: u64) {
        if self.retiring.as_ref().is_some_and(|r| now >= r.until) {
            self.retiring = None;
        }
    }

    /// Anchors acceptable at `now`. Fails closed when the administrative
    /// channel has been silent for longer than `max_offline_secs`.
    pub fn accepted_anchors(&self, now: u64) -> Result<Vec<&TrustAnchor>, TrustError> {
        let age = now.saturating_sub(self.last_admin_confirmation);
        if age > self.max_offline_secs {
            return Err(TrustError::StaleFailClosed {
                age_secs: age,
                max_secs: self.max_offline_secs,
            });
        }
        let mut out = vec![&self.current];
        if let Some(r) = &self.retiring {
            if now < r.until {
                out.push(&r.anchor);
            }
        }
        Ok(out)
    }

    /// Whether an anchor with these DER bytes is acceptable at `now`.
    pub fn accepts(&self, der: &[u8], now: u64) -> Result<bool, TrustError> {
        Ok(self.accepted_anchors(now)?.iter().any(|a| a.der == der))
    }

    /// Build a TLS client config from the anchors acceptable at `now`.
    pub fn tls_config(&self, now: u64) -> Result<RustlsClientConfig, ClientError> {
        let anchors = self.accepted_anchors(now)?;
        if anchors.is_empty() {
            return Err(TrustError::NoAnchors.into());
        }
        build_tls_config_from_der(anchors.iter().map(|a| a.der.clone()))
    }
}

/// A redirect refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectRefused {
    pub status: u16,
    pub location: String,
}

impl std::fmt::Display for RedirectRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing HTTP {} redirect to {} for a request carrying a credential",
            self.status, self.location
        )
    }
}

impl std::error::Error for RedirectRefused {}

/// Decide what to do with a response. A redirect to a request that carried a
/// credential is never followed, whatever the target. A credential-free
/// request may follow.
pub fn check_redirect(
    request_carries_credential: bool,
    status: u16,
    location: &str,
) -> Result<(), RedirectRefused> {
    let is_redirect = matches!(status, 301 | 302 | 303 | 307 | 308);
    if is_redirect && request_carries_credential {
        return Err(RedirectRefused {
            status,
            location: location.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(id: &str) -> TrustAnchor {
        TrustAnchor::new(id, id.as_bytes().to_vec())
    }

    const T0: u64 = 1_000;
    const DAY: u64 = 86_400;

    #[test]
    fn planned_rotation_accepts_both_then_retires_old() {
        let mut s = TrustStore::new(a("old"), T0, 30 * DAY);
        assert!(s.accepts(b"old", T0).unwrap());
        assert!(!s.accepts(b"new", T0).unwrap());
        s.begin_planned_rotation(a("new"), T0, DAY).unwrap();
        // inside the window both work
        assert!(s.accepts(b"old", T0 + DAY - 1).unwrap());
        assert!(s.accepts(b"new", T0 + DAY - 1).unwrap());
        // at the window end the old anchor is retired
        assert!(!s.accepts(b"old", T0 + DAY).unwrap());
        assert!(s.accepts(b"new", T0 + DAY).unwrap());
    }

    #[test]
    fn rotation_window_is_bounded() {
        let mut s = TrustStore::new(a("old"), T0, 30 * DAY);
        assert_eq!(
            s.begin_planned_rotation(a("new"), T0, 0),
            Err(TrustError::WindowOutOfBounds(0))
        );
        assert!(s
            .begin_planned_rotation(a("new"), T0, MAX_ROTATION_WINDOW_SECS + 1)
            .is_err());
        assert!(
            !s.accepts(b"new", T0).unwrap(),
            "refused rotation changed nothing"
        );
    }

    #[test]
    fn second_rotation_inside_window_is_refused() {
        let mut s = TrustStore::new(a("old"), T0, 30 * DAY);
        s.begin_planned_rotation(a("new"), T0, DAY).unwrap();
        assert_eq!(
            s.begin_planned_rotation(a("newer"), T0 + 5, DAY),
            Err(TrustError::RotationInProgress)
        );
        // after the window it is allowed
        s.begin_planned_rotation(a("newer"), T0 + DAY, DAY).unwrap();
    }

    #[test]
    fn compromise_rotation_rejects_in_band_order() {
        let mut s = TrustStore::new(a("old"), T0, 30 * DAY);
        assert_eq!(
            s.compromise_rotate(a("new"), RotationChannel::InBand, T0),
            Err(TrustError::CompromiseNeedsAdministrativeChannel)
        );
        assert!(s.accepts(b"old", T0).unwrap());
    }

    #[test]
    fn compromise_rotation_drops_old_anchors_at_once_even_mid_window() {
        let mut s = TrustStore::new(a("old"), T0, 30 * DAY);
        s.begin_planned_rotation(a("mid"), T0, DAY).unwrap();
        s.compromise_rotate(a("new"), RotationChannel::Administrative, T0 + 10)
            .unwrap();
        assert!(!s.accepts(b"old", T0 + 10).unwrap());
        assert!(!s.accepts(b"mid", T0 + 10).unwrap());
        assert!(s.accepts(b"new", T0 + 10).unwrap());
    }

    #[test]
    fn offline_client_fails_closed() {
        let mut s = TrustStore::new(a("old"), T0, DAY);
        assert!(s.accepts(b"old", T0 + DAY).unwrap());
        let err = s.accepts(b"old", T0 + DAY + 1).unwrap_err();
        assert!(matches!(err, TrustError::StaleFailClosed { .. }), "{err}");
        assert!(s.tls_config(T0 + DAY + 1).is_err());
        // an administrative heartbeat restores service
        s.confirm_administrative(T0 + DAY + 1);
        assert!(s.accepts(b"old", T0 + DAY + 2).unwrap());
    }

    #[test]
    fn credentialed_redirects_are_never_followed() {
        for status in [301, 302, 303, 307, 308] {
            let e = check_redirect(true, status, "https://evil.example/").unwrap_err();
            assert_eq!(e.status, status);
        }
        assert!(check_redirect(true, 200, "").is_ok());
        assert!(check_redirect(false, 302, "https://ok.example/").is_ok());
    }
}
