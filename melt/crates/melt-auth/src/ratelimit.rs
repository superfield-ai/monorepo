//! Rate limits and progressive delay for the login path (blueprint AUTH-T-006, AUTH-C-014, AUTH-C-024, IMPL-AUTH-RS-017, IMPL-AUTH-RS-018).
//!
//! Two layers, both keyed twice (by client address and by account name):
//! - a token bucket bounds the raw request rate, and
//! - a failure tracker adds an exponentially growing wait after repeated failures, instead of a hard lockout.
//!
//! A hard lockout lets an attacker lock a victim out by failing on purpose. A growing delay, capped, slows a
//! guesser to a crawl and costs the victim at most a few minutes.
//!
//! All state is in memory and bounded. Every call takes the time as an argument, so tests are exact and never sleep.
//! Multiple server processes each keep their own counters, so the effective limit is per process. A shared
//! limiter is future work and is listed in the plan.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_KEY_LEN: usize = 256;

/// Lowercase, trim, and cap a key so hostile input cannot bloat the tables.
pub fn normalize_key(raw: &str) -> String {
    let mut out = String::with_capacity(MAX_KEY_LEN);
    for c in raw.trim().chars().flat_map(char::to_lowercase) {
        if out.len() + c.len_utf8() > MAX_KEY_LEN {
            break;
        }
        out.push(c);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allowed,
    /// Refused. Try again after this long.
    Denied {
        retry_after: Duration,
    },
}

impl Decision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Decision::Allowed)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BucketConfig {
    /// Burst size: how many requests a fresh key may make at once.
    pub capacity: u32,
    /// Sustained rate: tokens added per second.
    pub refill_per_sec: f64,
    /// Most distinct keys held in memory. Additional keys share a bounded overflow bucket.
    pub max_keys: usize,
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// The longest wait a limiter reports. About 136 years.
const MAX_RETRY: Duration = Duration::from_secs(u32::MAX as u64);

/// A token bucket per key.
pub struct RateLimiter {
    cfg: BucketConfig,
    buckets: Mutex<HashMap<String, Bucket>>,
    overflow: Mutex<Option<Bucket>>,
}

impl RateLimiter {
    pub fn new(cfg: BucketConfig) -> RateLimiter {
        assert!(
            cfg.capacity >= 1 && cfg.refill_per_sec > 0.0 && cfg.max_keys >= 1,
            "a limiter needs room and a refill rate"
        );
        RateLimiter {
            cfg,
            buckets: Mutex::new(HashMap::new()),
            overflow: Mutex::new(None),
        }
    }

    fn take(&self, b: &mut Bucket, now: Instant) -> Decision {
        let cap = f64::from(self.cfg.capacity);
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + elapsed * self.cfg.refill_per_sec).min(cap);
        b.last = b.last.max(now);
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Decision::Allowed
        } else {
            // A tiny refill rate makes the wait enormous or infinite. Cap it, since a panic here would
            // take down whatever called the limiter.
            let wait = (1.0 - b.tokens) / self.cfg.refill_per_sec;
            Decision::Denied {
                retry_after: Duration::try_from_secs_f64(wait).unwrap_or(MAX_RETRY),
            }
        }
    }

    /// Take one token for `key`, or say how long until one is available.
    pub fn check(&self, key: &str, now: Instant) -> Decision {
        let key = normalize_key(key);
        let mut map = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if !map.contains_key(&key) && map.len() >= self.cfg.max_keys {
            drop(map);
            let mut overflow = self.overflow.lock().unwrap_or_else(|p| p.into_inner());
            let b = overflow.get_or_insert(Bucket {
                tokens: f64::from(self.cfg.capacity),
                last: now,
            });
            return self.take(b, now);
        }
        let cap = f64::from(self.cfg.capacity);
        let b = map.entry(key).or_insert(Bucket {
            tokens: cap,
            last: now,
        });
        self.take(b, now)
    }

    pub fn tracked_keys(&self) -> usize {
        self.buckets.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DelayConfig {
    /// Failures allowed with no delay.
    pub free_failures: u32,
    /// The first delay, after the free failures are used up. Each further failure doubles it.
    pub base: Duration,
    /// The longest delay, so a victim is never locked out for long.
    pub max: Duration,
    /// A key with no failures for this long is forgotten.
    pub reset_after: Duration,
    pub max_keys: usize,
}

impl Default for DelayConfig {
    fn default() -> Self {
        DelayConfig {
            free_failures: 3,
            base: Duration::from_secs(1),
            max: Duration::from_secs(300),
            reset_after: Duration::from_secs(900),
            max_keys: 100_000,
        }
    }
}

struct Failures {
    count: u32,
    last: Instant,
}

/// Progressive delay after repeated failures, per key.
pub struct FailureTracker {
    cfg: DelayConfig,
    map: Mutex<HashMap<String, Failures>>,
    overflow: Mutex<Option<Failures>>,
}

impl FailureTracker {
    pub fn new(cfg: DelayConfig) -> FailureTracker {
        assert!(
            cfg.max_keys >= 1 && !cfg.base.is_zero() && cfg.max >= cfg.base,
            "delay config must be usable"
        );
        FailureTracker {
            cfg,
            map: Mutex::new(HashMap::new()),
            overflow: Mutex::new(None),
        }
    }

    fn decision(&self, f: &Failures, now: Instant) -> Decision {
        if now.saturating_duration_since(f.last) >= self.cfg.reset_after {
            return Decision::Allowed;
        }
        let delay = self.delay_after(f.count);
        let Some(ready_at) = f.last.checked_add(delay) else {
            return Decision::Denied { retry_after: delay };
        };
        if now >= ready_at {
            Decision::Allowed
        } else {
            Decision::Denied {
                retry_after: ready_at - now,
            }
        }
    }

    /// The delay that follows the `count`th failure. Zero while failures are free.
    pub fn delay_after(&self, count: u32) -> Duration {
        if count <= self.cfg.free_failures {
            return Duration::ZERO;
        }
        let doublings = count - self.cfg.free_failures - 1;
        // Shifting past 32 doublings would overflow. The cap is reached long before.
        let factor = 1u32.checked_shl(doublings.min(31)).unwrap_or(u32::MAX);
        self.cfg.base.saturating_mul(factor).min(self.cfg.max)
    }

    /// May `key` try now? If not, how long until it may.
    pub fn check(&self, key: &str, now: Instant) -> Decision {
        let key = normalize_key(key);
        let map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        let Some(f) = map.get(&key) else {
            if map.len() < self.cfg.max_keys {
                return Decision::Allowed;
            }
            drop(map);
            return self
                .overflow
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .map_or(Decision::Allowed, |f| self.decision(f, now));
        };
        self.decision(f, now)
    }

    /// Record a failed attempt. Returns the new failure count.
    pub fn record_failure(&self, key: &str, now: Instant) -> u32 {
        let key = normalize_key(key);
        let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        if !map.contains_key(&key) && map.len() >= self.cfg.max_keys {
            drop(map);
            let mut overflow = self.overflow.lock().unwrap_or_else(|p| p.into_inner());
            let f = overflow.get_or_insert(Failures {
                count: 0,
                last: now,
            });
            if now.saturating_duration_since(f.last) >= self.cfg.reset_after {
                f.count = 0;
            }
            f.count = f.count.saturating_add(1);
            f.last = f.last.max(now);
            return f.count;
        }
        let f = map.entry(key).or_insert(Failures {
            count: 0,
            last: now,
        });
        if now.saturating_duration_since(f.last) >= self.cfg.reset_after {
            f.count = 0;
        }
        f.count = f.count.saturating_add(1);
        f.last = f.last.max(now);
        f.count
    }

    /// A successful sign-in clears the key.
    pub fn record_success(&self, key: &str) {
        self.map
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&normalize_key(key));
    }

    pub fn tracked_keys(&self) -> usize {
        self.map.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

/// The login guard: limits by client address and by account name, both for rate and for repeated failure.
///
/// The `ip` every caller passes is the client's address. Over melt-http that is `melt_http::Ctx::client`, never
/// `Ctx::peer`: behind a reverse proxy the peer is the proxy, and one attacker in the failure delay would lock every
/// client out. The server names its proxies with `Server::trusted_proxies` (melt/docs/design/http.md, "Client address").
pub struct LoginGuard {
    by_ip: RateLimiter,
    by_account: RateLimiter,
    ip_failures: FailureTracker,
    account_failures: FailureTracker,
}

impl LoginGuard {
    pub fn new(
        ip: BucketConfig,
        account: BucketConfig,
        ip_delay: DelayConfig,
        account_delay: DelayConfig,
    ) -> LoginGuard {
        LoginGuard {
            by_ip: RateLimiter::new(ip),
            by_account: RateLimiter::new(account),
            ip_failures: FailureTracker::new(ip_delay),
            account_failures: FailureTracker::new(account_delay),
        }
    }

    /// Defaults: an address may burst 20 and sustain 1 per second. An account may burst 10 and sustain one per 6 seconds.
    pub fn with_defaults() -> LoginGuard {
        LoginGuard::new(
            BucketConfig {
                capacity: 20,
                refill_per_sec: 1.0,
                max_keys: 100_000,
            },
            BucketConfig {
                capacity: 10,
                refill_per_sec: 1.0 / 6.0,
                max_keys: 100_000,
            },
            DelayConfig::default(),
            DelayConfig::default(),
        )
    }

    /// Ask before looking the account up. Attempts allowed past the delay consume bucket tokens
    /// whether or not the account exists; delayed attempts consume none.
    pub fn check(&self, ip: &str, account: &str, now: Instant) -> Decision {
        let delays = [
            self.ip_failures.check(ip, now),
            self.account_failures.check(account, now),
        ];
        if let Some(retry_after) = delays
            .iter()
            .filter_map(|d| match d {
                Decision::Denied { retry_after } => Some(*retry_after),
                Decision::Allowed => None,
            })
            .max()
        {
            return Decision::Denied { retry_after };
        }
        let ip_rate = self.by_ip.check(ip, now);
        if !ip_rate.is_allowed() {
            return ip_rate;
        }
        self.by_account.check(account, now)
    }

    pub fn record_failure(&self, ip: &str, account: &str, now: Instant) {
        self.ip_failures.record_failure(ip, now);
        self.account_failures.record_failure(account, now);
    }

    pub fn record_success(&self, ip: &str, account: &str) {
        self.ip_failures.record_success(ip);
        self.account_failures.record_success(account);
    }

    /// Recovery proves control of an account, not of the source address shared with other callers.
    pub fn record_account_success(&self, account: &str) {
        self.account_failures.record_success(account);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: f64) -> Duration {
        Duration::from_secs_f64(n)
    }

    fn bucket(capacity: u32, per_sec: f64) -> RateLimiter {
        RateLimiter::new(BucketConfig {
            capacity,
            refill_per_sec: per_sec,
            max_keys: 1000,
        })
    }

    #[test]
    fn keys_are_normalized() {
        assert_eq!(normalize_key("  Ada@Example.COM "), "ada@example.com");
        assert_eq!(normalize_key(&"x".repeat(1000)).len(), MAX_KEY_LEN);
        assert_eq!(normalize_key("É"), "é");
    }

    #[test]
    fn a_bucket_allows_a_burst_then_denies() {
        let t0 = Instant::now();
        let l = bucket(3, 1.0);
        for _ in 0..3 {
            assert!(l.check("k", t0).is_allowed());
        }
        assert!(matches!(l.check("k", t0), Decision::Denied { .. }));
    }

    #[test]
    fn retry_after_is_accurate_and_tokens_refill() {
        let t0 = Instant::now();
        let l = bucket(2, 0.5); // one token per two seconds
        l.check("k", t0);
        l.check("k", t0);
        let Decision::Denied { retry_after } = l.check("k", t0) else {
            panic!("should deny")
        };
        assert!(
            (retry_after.as_secs_f64() - 2.0).abs() < 0.01,
            "{retry_after:?}"
        );
        assert!(
            matches!(l.check("k", t0 + secs(1.0)), Decision::Denied { .. }),
            "one second is not enough"
        );
        assert!(l.check("k", t0 + secs(2.0)).is_allowed(), "two seconds is");
    }

    #[test]
    fn a_long_idle_key_refills_to_capacity_and_no_further() {
        let t0 = Instant::now();
        let l = bucket(2, 1.0);
        l.check("k", t0);
        let later = t0 + Duration::from_secs(3600);
        assert!(l.check("k", later).is_allowed() && l.check("k", later).is_allowed());
        assert!(
            matches!(l.check("k", later), Decision::Denied { .. }),
            "an hour of idling does not bank more than the burst"
        );
    }

    #[test]
    fn keys_are_independent_and_case_insensitive() {
        let t0 = Instant::now();
        let l = bucket(1, 0.01);
        assert!(l.check("Ada", t0).is_allowed());
        assert!(
            matches!(l.check("ada", t0), Decision::Denied { .. }),
            "same account, different case"
        );
        assert!(l.check("grace", t0).is_allowed());
    }

    #[test]
    fn time_going_backwards_cannot_mint_tokens() {
        let t0 = Instant::now() + Duration::from_secs(100);
        let l = bucket(1, 1.0);
        assert!(l.check("k", t0).is_allowed());
        assert!(matches!(
            l.check("k", t0 - Duration::from_secs(50)),
            Decision::Denied { .. }
        ));
        assert!(matches!(
            l.check("k", t0 + Duration::from_millis(500)),
            Decision::Denied { .. }
        ));
    }

    #[test]
    fn normalized_keys_stay_within_the_byte_cap_after_lowercasing() {
        let key = normalize_key(&"İ".repeat(256));
        assert!(key.len() <= MAX_KEY_LEN);
        assert_eq!(normalize_key(" ADA "), "ada");
    }

    #[test]
    fn the_key_table_is_bounded() {
        let t0 = Instant::now();
        let l = RateLimiter::new(BucketConfig {
            capacity: 1,
            refill_per_sec: 1.0,
            max_keys: 50,
        });
        for i in 0..500 {
            l.check(&format!("key-{i}"), t0 + Duration::from_millis(i));
        }
        assert!(l.tracked_keys() <= 50, "{}", l.tracked_keys());
    }

    #[test]
    fn new_keys_cannot_evict_an_exhausted_bucket() {
        let t0 = Instant::now();
        let l = RateLimiter::new(BucketConfig {
            capacity: 1,
            refill_per_sec: 0.001,
            max_keys: 1,
        });
        assert!(l.check("victim", t0).is_allowed());
        assert!(l.check("new-1", t0).is_allowed());
        assert!(!l.check("new-2", t0).is_allowed());
        assert!(!l.check("victim", t0).is_allowed());
        assert_eq!(l.tracked_keys(), 1);
    }

    #[test]
    fn concurrent_callers_cannot_exceed_the_burst() {
        let t0 = Instant::now();
        let l = std::sync::Arc::new(bucket(10, 0.000_001));
        let allowed = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let (l, allowed) = (l.clone(), allowed.clone());
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        if l.check("shared", t0).is_allowed() {
                            allowed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                })
            })
            .collect();
        hs.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(allowed.load(std::sync::atomic::Ordering::SeqCst), 10);
    }

    fn tracker() -> FailureTracker {
        FailureTracker::new(DelayConfig {
            free_failures: 3,
            base: Duration::from_secs(1),
            max: Duration::from_secs(30),
            reset_after: Duration::from_secs(600),
            max_keys: 100,
        })
    }

    #[test]
    fn the_delay_schedule_is_free_then_doubling_then_capped() {
        let t = tracker();
        let s: Vec<u64> = (1..=12).map(|n| t.delay_after(n).as_secs()).collect();
        assert_eq!(s, [0, 0, 0, 1, 2, 4, 8, 16, 30, 30, 30, 30]);
        assert_eq!(
            t.delay_after(u32::MAX).as_secs(),
            30,
            "no overflow at absurd counts"
        );
    }

    #[test]
    fn failures_delay_the_next_attempt_by_the_schedule() {
        let t0 = Instant::now();
        let t = tracker();
        for _ in 0..3 {
            assert!(t.check("a", t0).is_allowed());
            t.record_failure("a", t0);
        }
        assert!(t.check("a", t0).is_allowed(), "three failures are free");
        assert_eq!(t.record_failure("a", t0), 4);
        assert_eq!(
            t.check("a", t0),
            Decision::Denied {
                retry_after: Duration::from_secs(1)
            }
        );
        assert!(t.check("a", t0 + secs(1.0)).is_allowed());
        t.record_failure("a", t0 + secs(1.0));
        assert_eq!(
            t.check("a", t0 + secs(1.5)),
            Decision::Denied {
                retry_after: secs(1.5)
            },
            "the second delay is 2 seconds from the last failure"
        );
    }

    #[test]
    fn success_clears_and_idle_time_forgives() {
        let t0 = Instant::now();
        let t = tracker();
        for _ in 0..6 {
            t.record_failure("a", t0);
        }
        assert!(!t.check("a", t0).is_allowed());
        t.record_success("a");
        assert!(t.check("a", t0).is_allowed());
        for _ in 0..6 {
            t.record_failure("b", t0);
        }
        assert!(
            t.check("b", t0 + Duration::from_secs(601)).is_allowed(),
            "ten idle minutes forgive"
        );
        assert_eq!(
            t.record_failure("b", t0 + Duration::from_secs(700)),
            1,
            "and the count restarts"
        );
    }

    #[test]
    fn failures_on_one_key_do_not_slow_another() {
        let t0 = Instant::now();
        let t = tracker();
        for _ in 0..10 {
            t.record_failure("attacker", t0);
        }
        assert!(t.check("victim", t0).is_allowed());
    }

    #[test]
    fn a_victim_is_never_locked_out_for_longer_than_the_cap() {
        let t0 = Instant::now();
        let t = tracker();
        for _ in 0..1000 {
            t.record_failure("victim", t0);
        }
        assert!(
            t.check("victim", t0 + Duration::from_secs(31)).is_allowed(),
            "the cap is 30 seconds, not forever"
        );
    }

    #[test]
    fn the_failure_table_is_bounded() {
        let t0 = Instant::now();
        let t = tracker();
        for i in 0..1000 {
            t.record_failure(&format!("k{i}"), t0 + Duration::from_millis(i));
        }
        assert!(t.tracked_keys() <= 100);
    }

    #[test]
    fn new_keys_cannot_evict_a_penalized_failure_count() {
        let t0 = Instant::now();
        let t = FailureTracker::new(DelayConfig {
            max_keys: 1,
            ..DelayConfig::default()
        });
        for _ in 0..4 {
            t.record_failure("victim", t0);
        }
        for i in 0..100 {
            t.record_failure(&format!("new-{i}"), t0);
        }
        assert!(!t.check("victim", t0).is_allowed());
        assert_eq!(t.tracked_keys(), 1);
    }

    fn guard() -> LoginGuard {
        LoginGuard::new(
            BucketConfig {
                capacity: 5,
                refill_per_sec: 0.001,
                max_keys: 100,
            },
            BucketConfig {
                capacity: 3,
                refill_per_sec: 0.001,
                max_keys: 100,
            },
            DelayConfig {
                free_failures: 100,
                ..DelayConfig::default()
            },
            DelayConfig {
                free_failures: 100,
                ..DelayConfig::default()
            },
        )
    }

    #[test]
    fn one_address_cannot_stuff_credentials_across_many_accounts() {
        let t0 = Instant::now();
        let g = guard();
        let mut allowed = 0;
        for i in 0..50 {
            if g.check("203.0.113.9", &format!("user{i}"), t0).is_allowed() {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 5, "the address burst is the ceiling");
    }

    #[test]
    fn one_account_cannot_be_guessed_from_many_addresses() {
        let t0 = Instant::now();
        let g = guard();
        let mut allowed = 0;
        for i in 0..50 {
            if g.check(&format!("198.51.100.{i}"), "victim", t0)
                .is_allowed()
            {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 3, "the account burst is the ceiling");
    }

    #[test]
    fn unknown_accounts_cost_the_same_as_real_ones() {
        let t0 = Instant::now();
        let g = guard();
        // Each check consumes from the account bucket whether or not the account exists, so the answer is the same shape.
        let real: Vec<bool> = (0..5)
            .map(|_| g.check("1.1.1.1", "real", t0).is_allowed())
            .collect();
        let ghost: Vec<bool> = (0..5)
            .map(|_| g.check("2.2.2.2", "no-such-account", t0).is_allowed())
            .collect();
        assert_eq!(real, ghost);
    }

    #[test]
    fn delayed_attempts_do_not_empty_the_victims_bucket() {
        let t0 = Instant::now();
        let g = LoginGuard::new(
            BucketConfig {
                capacity: 10,
                refill_per_sec: 0.001,
                max_keys: 100,
            },
            BucketConfig {
                capacity: 1,
                refill_per_sec: 0.001,
                max_keys: 100,
            },
            DelayConfig {
                free_failures: 0,
                ..DelayConfig::default()
            },
            DelayConfig {
                free_failures: 100,
                ..DelayConfig::default()
            },
        );
        g.record_failure("attacker", "victim", t0);
        for _ in 0..10 {
            assert!(!g.check("attacker", "victim", t0).is_allowed());
        }
        assert!(g.check("different-ip", "victim", t0).is_allowed());
    }

    #[test]
    fn account_recovery_does_not_clear_address_failure_history() {
        let t0 = Instant::now();
        let g = LoginGuard::new(
            BucketConfig {
                capacity: 10,
                refill_per_sec: 1.0,
                max_keys: 100,
            },
            BucketConfig {
                capacity: 10,
                refill_per_sec: 1.0,
                max_keys: 100,
            },
            DelayConfig {
                free_failures: 0,
                ..DelayConfig::default()
            },
            DelayConfig {
                free_failures: 0,
                ..DelayConfig::default()
            },
        );
        g.record_failure("shared-address", "attacker", t0);
        g.record_account_success("attacker");
        assert!(!g.check("shared-address", "victim", t0).is_allowed());
        assert!(g.check("other-address", "attacker", t0).is_allowed());
    }

    #[test]
    fn the_guard_combines_delay_and_rate_and_reports_the_longest_wait() {
        let t0 = Instant::now();
        let g = LoginGuard::with_defaults();
        for _ in 0..8 {
            g.record_failure("9.9.9.9", "ada", t0);
        }
        let Decision::Denied { retry_after } = g.check("9.9.9.9", "ada", t0) else {
            panic!("should be delayed")
        };
        assert!(
            retry_after >= Duration::from_secs(16),
            "eight failures with three free is a 16 second delay: {retry_after:?}"
        );
        g.record_success("9.9.9.9", "ada");
        assert!(g.check("9.9.9.9", "ada", t0).is_allowed());
    }

    #[test]
    fn idle_forgiveness_applies_even_when_the_delay_outlasts_it() {
        // A delay cap larger than the reset window: without the check-time reset, a stale record would still block.
        let t0 = Instant::now();
        let t = FailureTracker::new(DelayConfig {
            free_failures: 0,
            base: Duration::from_secs(1000),
            max: Duration::from_secs(1000),
            reset_after: Duration::from_secs(100),
            max_keys: 10,
        });
        t.record_failure("a", t0);
        assert!(
            !t.check("a", t0 + Duration::from_secs(50)).is_allowed(),
            "inside the reset window the 1000 second delay holds"
        );
        assert!(
            t.check("a", t0 + Duration::from_secs(100)).is_allowed(),
            "at the reset window the record is forgotten"
        );
    }

    #[test]
    fn the_guard_reports_the_longer_of_the_ip_and_account_waits() {
        let t0 = Instant::now();
        let g = LoginGuard::new(
            BucketConfig {
                capacity: 100,
                refill_per_sec: 100.0,
                max_keys: 10,
            },
            BucketConfig {
                capacity: 100,
                refill_per_sec: 100.0,
                max_keys: 10,
            },
            DelayConfig {
                free_failures: 0,
                base: Duration::from_secs(1),
                max: Duration::from_secs(300),
                ..DelayConfig::default()
            },
            DelayConfig {
                free_failures: 0,
                base: Duration::from_secs(1),
                max: Duration::from_secs(300),
                ..DelayConfig::default()
            },
        );
        // The address has failed five times (16 second delay). The account only once (1 second).
        for _ in 0..4 {
            g.record_failure("8.8.8.8", "someone-else", t0);
        }
        g.record_failure("8.8.8.8", "ada", t0);
        let Decision::Denied { retry_after } = g.check("8.8.8.8", "ada", t0) else {
            panic!("should be delayed")
        };
        assert_eq!(
            retry_after,
            Duration::from_secs(16),
            "the address wait, not the shorter account wait"
        );
        // And the other way round.
        let g2 = LoginGuard::new(
            BucketConfig {
                capacity: 100,
                refill_per_sec: 100.0,
                max_keys: 10,
            },
            BucketConfig {
                capacity: 100,
                refill_per_sec: 100.0,
                max_keys: 10,
            },
            DelayConfig {
                free_failures: 0,
                base: Duration::from_secs(1),
                max: Duration::from_secs(300),
                ..DelayConfig::default()
            },
            DelayConfig {
                free_failures: 0,
                base: Duration::from_secs(1),
                max: Duration::from_secs(300),
                ..DelayConfig::default()
            },
        );
        for i in 0..4 {
            g2.record_failure(&format!("10.0.0.{i}"), "victim", t0);
        }
        g2.record_failure("7.7.7.7", "victim", t0);
        let Decision::Denied { retry_after } = g2.check("7.7.7.7", "victim", t0) else {
            panic!("should be delayed")
        };
        assert_eq!(
            retry_after,
            Duration::from_secs(16),
            "the account wait, not the shorter address wait"
        );
    }

    #[test]
    fn a_tiny_refill_rate_reports_a_capped_wait_instead_of_panicking() {
        let t0 = Instant::now();
        let l = RateLimiter::new(BucketConfig {
            capacity: 1,
            refill_per_sec: 1e-300,
            max_keys: 10,
        });
        assert!(l.check("k", t0).is_allowed());
        let Decision::Denied { retry_after } = l.check("k", t0) else {
            panic!("the bucket is empty")
        };
        assert_eq!(retry_after, MAX_RETRY);
    }

    #[test]
    fn a_clock_that_goes_backwards_never_shortens_the_failure_delay() {
        let t0 = Instant::now() + Duration::from_secs(1000);
        let g = FailureTracker::new(DelayConfig {
            free_failures: 0,
            base: Duration::from_secs(10),
            max: Duration::from_secs(300),
            ..DelayConfig::default()
        });
        g.record_failure("k", t0);
        let Decision::Denied { retry_after } = g.check("k", t0) else {
            panic!("delayed")
        };
        // A later failure stamped earlier must not move the clock back.
        g.record_failure("k", t0 - Duration::from_secs(500));
        let Decision::Denied { retry_after: after } = g.check("k", t0) else {
            panic!("still delayed")
        };
        assert!(after >= retry_after, "{after:?} < {retry_after:?}");
    }
}
