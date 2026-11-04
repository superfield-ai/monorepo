//! Scoped, short-lived leases on secrets that melt-cred holds sealed.
//!
//! A [`LeaseStore`] keeps each secret as a `kms` envelope under a scope name, such as `melt-inference.api-key`. The
//! master keys stay inside the store's [`Kms`]. A caller is identified by a kernel uid, never by anything it says:
//! the socket server ([`crate::socket`]) takes the uid from `SO_PEERCRED`. A [`LeasePolicy`] names which uid may
//! lease which scope, and for how long at most.
//!
//! A lease is bound to the uid that obtained it and to one scope. A read opens the envelope again and returns the
//! secret only while the lease is live: a read at or after its expiry is [`LeaseError::Expired`], and a read after
//! revoke is [`LeaseError::Revoked`]. Revoking one lease leaves every other lease alone. Time comes from a
//! [`Clock`], so tests can move it.
//!
//! No type here prints a secret. [`Secret`] zeroes its memory on drop and its `Debug` shows only its length.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zeroize::Zeroizing;

use crate::kms::Kms;

/// The key id a secret is sealed under when the store seals it itself. The context is the scope name.
pub const LEASE_KEY_ID: &str = "melt-cred.lease";
/// The longest scope name. A scope is ASCII letters, digits and `._/:-`.
pub const MAX_SCOPE_LEN: usize = 128;
/// The most leases the store tracks at once, live or kept to answer `Expired` and `Revoked`.
pub const MAX_LEASES: usize = 4096;
/// How long an expired or revoked lease is kept so a late read gets a typed refusal instead of `UnknownLease`.
pub const TOMBSTONE_GRACE: Duration = Duration::from_secs(3600);
/// Length of a lease id in bytes before hex encoding.
pub const LEASE_ID_BYTES: usize = 16;

/// Where time comes from. Seconds and fractions since the Unix epoch.
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

/// The wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
    }
}

/// A clock that moves only when told to, in milliseconds. For tests.
#[derive(Debug, Default, Clone)]
pub struct ManualClock(Arc<AtomicU64>);

impl ManualClock {
    pub fn starting_at(t: Duration) -> ManualClock {
        ManualClock(Arc::new(AtomicU64::new(t.as_millis() as u64)))
    }
    pub fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::SeqCst))
    }
}

/// A secret handed out under a lease. Zeroed on drop. `Debug` shows the length only.
pub struct Secret(Zeroizing<Vec<u8>>);

impl Secret {
    pub fn new(bytes: Zeroizing<Vec<u8>>) -> Secret {
        Secret(bytes)
    }
    /// The secret bytes. Never log or format the result.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret(<redacted, {} bytes>)", self.0.len())
    }
}

/// An opaque lease handle: hex of [`LEASE_ID_BYTES`] random bytes. It is not a bearer token: a read must also come
/// from the uid the lease was issued to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LeaseId(String);

impl LeaseId {
    /// Parse a handle as sent on the wire. Refuses anything but `2 * LEASE_ID_BYTES` lowercase hex digits.
    pub fn parse(s: &str) -> Result<LeaseId, LeaseError> {
        let ok = s.len() == LEASE_ID_BYTES * 2
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if ok {
            Ok(LeaseId(s.to_string()))
        } else {
            Err(LeaseError::Malformed("lease id".into()))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    fn random() -> Result<LeaseId, LeaseError> {
        let mut b = [0u8; LEASE_ID_BYTES];
        getrandom::fill(&mut b).map_err(|_| LeaseError::Random)?;
        Ok(LeaseId(b.iter().map(|x| format!("{x:02x}")).collect()))
    }
}

impl fmt::Display for LeaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the holder learns when a lease is issued. It carries no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseGrant {
    pub id: LeaseId,
    pub scope: String,
    /// Seconds since the Unix epoch, truncated. A read at or after this instant is refused.
    pub expires_at: u64,
}

/// Why a lease request was refused. No variant carries secret material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    /// The peer's kernel uid may not lease this scope, or the lease belongs to another uid. Carries the kernel uid.
    Forbidden { uid: u32 },
    /// The lease's ttl has elapsed.
    Expired,
    /// The lease was revoked.
    Revoked,
    /// No such lease, or it was forgotten after [`TOMBSTONE_GRACE`].
    UnknownLease,
    /// The store holds no secret under this scope.
    UnknownScope,
    /// The ttl asked for is zero or longer than the policy allows for this uid and scope.
    TtlRefused,
    /// The store already tracks [`MAX_LEASES`] leases.
    TooManyLeases,
    /// A scope name, lease id or request line is not well formed. Carries which part.
    Malformed(String),
    /// The sealed secret did not open under the store's keys.
    Unseal,
    /// The random source failed.
    Random,
}

impl LeaseError {
    /// The code sent on the wire.
    pub fn code(&self) -> &'static str {
        match self {
            LeaseError::Forbidden { .. } => "forbidden",
            LeaseError::Expired => "expired",
            LeaseError::Revoked => "revoked",
            LeaseError::UnknownLease => "unknown-lease",
            LeaseError::UnknownScope => "unknown-scope",
            LeaseError::TtlRefused => "ttl-refused",
            LeaseError::TooManyLeases => "too-many-leases",
            LeaseError::Malformed(_) => "malformed",
            LeaseError::Unseal => "unseal",
            LeaseError::Random => "random",
        }
    }
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LeaseError::Forbidden { uid } => write!(f, "uid {uid} may not use this lease or scope"),
            LeaseError::Expired => f.write_str("lease expired"),
            LeaseError::Revoked => f.write_str("lease revoked"),
            LeaseError::UnknownLease => f.write_str("unknown lease"),
            LeaseError::UnknownScope => f.write_str("unknown scope"),
            LeaseError::TtlRefused => f.write_str("ttl is zero or longer than the policy allows"),
            LeaseError::TooManyLeases => write!(f, "more than {MAX_LEASES} leases"),
            LeaseError::Malformed(what) => write!(f, "malformed {what}"),
            LeaseError::Unseal => f.write_str("sealed secret did not open"),
            LeaseError::Random => f.write_str("random source failed"),
        }
    }
}

impl std::error::Error for LeaseError {}

/// Check a scope name: 1 to [`MAX_SCOPE_LEN`] bytes of ASCII letters, digits and `._/:-`.
pub fn check_scope(scope: &str) -> Result<(), LeaseError> {
    let ok = !scope.is_empty()
        && scope.len() <= MAX_SCOPE_LEN
        && scope
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/:-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(LeaseError::Malformed("scope".into()))
    }
}

/// Which uid may lease which scope, and the longest ttl for each pair. Empty by default: nothing is allowed.
#[derive(Debug, Clone, Default)]
pub struct LeasePolicy {
    grants: BTreeMap<(u32, String), Duration>,
}

impl LeasePolicy {
    pub fn new() -> LeasePolicy {
        LeasePolicy::default()
    }
    /// Let `uid` lease `scope` for at most `max_ttl`.
    pub fn allow(mut self, uid: u32, scope: &str, max_ttl: Duration) -> LeasePolicy {
        self.grants.insert((uid, scope.to_string()), max_ttl);
        self
    }
    fn max_ttl(&self, uid: u32, scope: &str) -> Option<Duration> {
        self.grants.get(&(uid, scope.to_string())).copied()
    }
}

struct Sealed {
    key_id: String,
    context: String,
    envelope: String,
}

struct Entry {
    uid: u32,
    scope: String,
    expires_at: Duration,
    revoked: bool,
}

#[derive(Default)]
struct State {
    secrets: BTreeMap<String, Sealed>,
    leases: BTreeMap<LeaseId, Entry>,
}

/// Sealed secrets by scope, the policy, and the leases issued on them.
pub struct LeaseStore {
    kms: Kms,
    policy: LeasePolicy,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
}

impl fmt::Debug for LeaseStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (scopes, leases) = self
            .state
            .lock()
            .map(|s| {
                (
                    s.secrets.keys().cloned().collect::<Vec<_>>(),
                    s.leases.len(),
                )
            })
            .unwrap_or_default();
        f.debug_struct("LeaseStore")
            .field("kms", &self.kms)
            .field("scopes", &scopes)
            .field("leases", &leases)
            .finish()
    }
}

impl LeaseStore {
    pub fn new(kms: Kms, policy: LeasePolicy, clock: Arc<dyn Clock>) -> LeaseStore {
        LeaseStore {
            kms,
            policy,
            clock,
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Seal `plaintext` under [`LEASE_KEY_ID`] with the scope as context, and hold it under `scope`. Replaces any
    /// secret held there. Live leases on the scope read the new secret.
    pub fn put(&self, scope: &str, plaintext: &[u8]) -> Result<(), LeaseError> {
        check_scope(scope)?;
        let envelope = self
            .kms
            .encrypt(LEASE_KEY_ID, scope, plaintext)
            .map_err(|_| LeaseError::Unseal)?;
        self.put_sealed(scope, LEASE_KEY_ID, scope, &envelope)
    }

    /// Hold an envelope sealed elsewhere with the same master keys, such as the sealed key file of
    /// `melt_inference::SealedFileSource` (key id `melt-inference.api-key`, its context). It must open now.
    pub fn put_sealed(
        &self,
        scope: &str,
        key_id: &str,
        context: &str,
        envelope: &str,
    ) -> Result<(), LeaseError> {
        check_scope(scope)?;
        let envelope = envelope.trim();
        self.kms
            .decrypt(key_id, context, envelope)
            .map_err(|_| LeaseError::Unseal)?;
        self.state().secrets.insert(
            scope.to_string(),
            Sealed {
                key_id: key_id.to_string(),
                context: context.to_string(),
                envelope: envelope.to_string(),
            },
        );
        Ok(())
    }

    /// Issue a lease on `scope` to `uid` for `ttl`. `uid` must come from the kernel, never from the request.
    pub fn issue(&self, uid: u32, scope: &str, ttl: Duration) -> Result<LeaseGrant, LeaseError> {
        check_scope(scope)?;
        let max = self
            .policy
            .max_ttl(uid, scope)
            .ok_or(LeaseError::Forbidden { uid })?;
        if ttl.is_zero() || ttl > max {
            return Err(LeaseError::TtlRefused);
        }
        let now = self.clock.now();
        let mut st = self.state();
        if !st.secrets.contains_key(scope) {
            return Err(LeaseError::UnknownScope);
        }
        st.leases
            .retain(|_, e| now < e.expires_at.saturating_add(TOMBSTONE_GRACE));
        if st.leases.len() >= MAX_LEASES {
            return Err(LeaseError::TooManyLeases);
        }
        let id = loop {
            let id = LeaseId::random()?;
            if !st.leases.contains_key(&id) {
                break id;
            }
        };
        let expires_at = now.saturating_add(ttl);
        st.leases.insert(
            id.clone(),
            Entry {
                uid,
                scope: scope.to_string(),
                expires_at,
                revoked: false,
            },
        );
        Ok(LeaseGrant {
            id,
            scope: scope.to_string(),
            expires_at: expires_at.as_secs(),
        })
    }

    /// Read the secret under a live lease held by `uid`.
    pub fn read(&self, uid: u32, id: &LeaseId) -> Result<Secret, LeaseError> {
        let now = self.clock.now();
        let st = self.state();
        let e = st.leases.get(id).ok_or(LeaseError::UnknownLease)?;
        if e.uid != uid {
            return Err(LeaseError::Forbidden { uid });
        }
        if e.revoked {
            return Err(LeaseError::Revoked);
        }
        if now >= e.expires_at {
            return Err(LeaseError::Expired);
        }
        let sealed = st.secrets.get(&e.scope).ok_or(LeaseError::UnknownScope)?;
        let plain = self
            .kms
            .decrypt(&sealed.key_id, &sealed.context, &sealed.envelope)
            .map_err(|_| LeaseError::Unseal)?;
        Ok(Secret(plain))
    }

    /// Revoke a lease held by `uid`. Revoking twice is not an error. Other leases are untouched.
    pub fn revoke(&self, uid: u32, id: &LeaseId) -> Result<(), LeaseError> {
        let mut st = self.state();
        let e = st.leases.get_mut(id).ok_or(LeaseError::UnknownLease)?;
        if e.uid != uid {
            return Err(LeaseError::Forbidden { uid });
        }
        e.revoked = true;
        Ok(())
    }

    /// Leases that are neither expired nor revoked.
    pub fn live(&self) -> BTreeSet<LeaseId> {
        let now = self.clock.now();
        self.state()
            .leases
            .iter()
            .filter(|(_, e)| !e.revoked && now < e.expires_at)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kms::KEY_LEN;

    fn store(clock: ManualClock) -> LeaseStore {
        let kms = Kms::new(vec![(1, [3u8; KEY_LEN])]).unwrap();
        let policy = LeasePolicy::new()
            .allow(10, "db", Duration::from_secs(60))
            .allow(11, "db", Duration::from_secs(60));
        let s = LeaseStore::new(kms, policy, Arc::new(clock));
        s.put("db", b"hunter2").unwrap();
        s
    }

    #[test]
    fn a_lease_is_bound_to_its_uid() {
        let s = store(ManualClock::starting_at(Duration::from_secs(1000)));
        let g = s.issue(10, "db", Duration::from_secs(5)).unwrap();
        assert_eq!(
            s.read(11, &g.id).unwrap_err(),
            LeaseError::Forbidden { uid: 11 }
        );
        assert_eq!(
            s.revoke(11, &g.id).unwrap_err(),
            LeaseError::Forbidden { uid: 11 }
        );
        assert_eq!(s.read(10, &g.id).unwrap().expose(), b"hunter2");
    }

    #[test]
    fn ttl_bounds_and_scope_names_are_checked() {
        let s = store(ManualClock::starting_at(Duration::from_secs(1000)));
        assert_eq!(
            s.issue(10, "db", Duration::ZERO).unwrap_err(),
            LeaseError::TtlRefused
        );
        assert_eq!(
            s.issue(10, "db", Duration::from_secs(61)).unwrap_err(),
            LeaseError::TtlRefused
        );
        assert!(matches!(
            s.issue(10, "db x", Duration::from_secs(1)),
            Err(LeaseError::Malformed(_))
        ));
        assert!(LeaseId::parse("ABC").is_err());
    }

    #[test]
    fn tombstones_are_forgotten_after_the_grace() {
        let c = ManualClock::starting_at(Duration::from_secs(1000));
        let s = store(c.clone());
        let g = s.issue(10, "db", Duration::from_secs(1)).unwrap();
        c.advance(Duration::from_secs(2));
        assert_eq!(s.read(10, &g.id).unwrap_err(), LeaseError::Expired);
        c.advance(TOMBSTONE_GRACE);
        s.issue(10, "db", Duration::from_secs(1)).unwrap();
        assert_eq!(s.read(10, &g.id).unwrap_err(), LeaseError::UnknownLease);
    }

    #[test]
    fn put_sealed_refuses_an_envelope_that_does_not_open() {
        let s = store(ManualClock::default());
        let other = Kms::new(vec![(1, [9u8; KEY_LEN])]).unwrap();
        let env = other.encrypt("k", "c", b"x").unwrap();
        assert_eq!(
            s.put_sealed("api", "k", "c", &env).unwrap_err(),
            LeaseError::Unseal
        );
    }
}
