//! Assembling a split key for one privileged operation (blueprint AUTH-D-006, AUTH-C-019).
//!
//! Holders submit their shares one at a time. When enough distinct holders have, the key is rebuilt in memory and
//! handed out once, for a short time, and then wiped. The rules that make it worth splitting the key at all:
//!
//! - One share per holder, and a share can be used by only one holder, so one person cannot stand in for two.
//! - Every step is recorded before it happens. If the record cannot be written the step is refused.
//! - Every holder is notified when a session opens, when a share arrives, and when the key is assembled.
//! - A session is time-bounded. After its deadline nothing more is accepted.
//! - The assembled key is valid for a short time and for one use. `use_once` consumes it, so a second use does not compile.
//!
//! The session lives in one process. It cannot tell whether two holders sit on separate devices, and that is
//! the operators' procedure to keep.

use crate::shamir::{parse_share, recover, ShamirError};
use std::collections::BTreeMap;
use std::sync::Arc;
use zeroize::Zeroizing;

pub const MAX_SESSION_SECS: u64 = 86_400;
pub const MAX_KEY_SECS: u64 = 600;

/// Where the record of each step goes. It must be durable before it returns.
pub trait AssemblyAudit: Send + Sync {
    fn record(&self, event: &str, operator: &str, purpose: &str) -> Result<(), String>;
}

/// Out-of-band notice to every holder.
pub trait HolderNotice: Send + Sync {
    fn notify(&self, message: &str);
}

#[derive(Debug, PartialEq, Eq)]
pub enum AssemblyError {
    /// The session has passed its deadline.
    Expired,
    /// The key was not used before its short life ended.
    KeyExpired,
    Refused(&'static str),
    /// The step was not recorded, so it was not done.
    Audit(String),
    Shamir(ShamirError),
}

impl std::fmt::Display for AssemblyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AssemblyError::Expired => f.write_str("the assembly session has ended"),
            AssemblyError::KeyExpired => {
                f.write_str("the assembled key was not used in time and has been discarded")
            }
            AssemblyError::Refused(m) => f.write_str(m),
            AssemblyError::Audit(m) => write!(f, "refused because it could not be recorded: {m}"),
            AssemblyError::Shamir(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AssemblyError {}

#[derive(Debug, PartialEq, Eq)]
pub struct Progress {
    pub have: usize,
    /// Known after the first share arrives.
    pub need: Option<usize>,
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct Assembly {
    purpose: String,
    deadline: u64,
    key_ttl: u64,
    threshold: Option<u8>,
    set: Option<String>,
    shares: BTreeMap<String, (u8, Zeroizing<String>)>,
    done: bool,
    audit: Arc<dyn AssemblyAudit>,
    notice: Arc<dyn HolderNotice>,
    clock: Clock,
}

/// A key rebuilt for one operation.
pub struct AssembledKey {
    key: Zeroizing<Vec<u8>>,
    valid_until: u64,
    clock: Clock,
}

impl AssembledKey {
    /// Run `f` with the key and then wipe it. Fails if the key's short life is over. It takes `self`, so a key
    /// cannot be used twice.
    pub fn use_once<T>(self, f: impl FnOnce(&[u8]) -> T) -> Result<T, AssemblyError> {
        if (self.clock)() >= self.valid_until {
            return Err(AssemblyError::KeyExpired);
        }
        Ok(f(&self.key))
    }

    pub fn valid_until(&self) -> u64 {
        self.valid_until
    }
}

impl std::fmt::Debug for AssembledKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "AssembledKey {{ valid_until: {}, key: [wiped on drop] }}",
            self.valid_until
        )
    }
}

fn valid_operator(o: &str) -> bool {
    !o.trim().is_empty() && o.len() <= 128 && !o.chars().any(char::is_control)
}

fn holder_id(operator: &str) -> String {
    operator.trim().to_lowercase()
}

impl Assembly {
    /// Open a session for `purpose`. It accepts shares for `session_secs`, and the key it yields lives `key_secs`.
    pub fn open(
        purpose: &str,
        session_secs: u64,
        key_secs: u64,
        audit: Arc<dyn AssemblyAudit>,
        notice: Arc<dyn HolderNotice>,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Result<Assembly, AssemblyError> {
        if purpose.trim().is_empty()
            || purpose.chars().count() > 200
            || purpose.chars().any(char::is_control)
        {
            return Err(AssemblyError::Refused(
                "a session needs a purpose of up to 200 characters",
            ));
        }
        if session_secs == 0 || session_secs > MAX_SESSION_SECS {
            return Err(AssemblyError::Refused(
                "a session lasts more than zero seconds and at most a day",
            ));
        }
        if key_secs == 0 || key_secs > MAX_KEY_SECS {
            return Err(AssemblyError::Refused(
                "an assembled key lives more than zero seconds and at most ten minutes",
            ));
        }
        audit
            .record("assembly.opened", "system", purpose)
            .map_err(AssemblyError::Audit)?;
        notice.notify(&format!("A key assembly session was opened for: {purpose}"));
        let now = clock();
        Ok(Assembly {
            purpose: purpose.into(),
            deadline: now + session_secs,
            key_ttl: key_secs,
            threshold: None,
            set: None,
            shares: BTreeMap::new(),
            done: false,
            audit,
            notice,
            clock: Arc::new(clock),
        })
    }

    fn live(&self) -> Result<(), AssemblyError> {
        if self.done {
            return Err(AssemblyError::Refused(
                "the key was already assembled in this session",
            ));
        }
        if (self.clock)() >= self.deadline {
            return Err(AssemblyError::Expired);
        }
        Ok(())
    }

    /// A holder submits their share.
    pub fn submit(&mut self, operator: &str, share: &str) -> Result<Progress, AssemblyError> {
        self.live()?;
        if !valid_operator(operator) {
            return Err(AssemblyError::Refused(
                "a holder needs a name of up to 128 printable characters",
            ));
        }
        let parsed = parse_share(share).ok_or(AssemblyError::Shamir(ShamirError::Malformed(0)))?;
        if let (Some(set), Some(m)) = (&self.set, self.threshold) {
            if *set != parsed.set || m != parsed.threshold {
                return Err(AssemblyError::Shamir(ShamirError::Mixed));
            }
        }
        let holder = holder_id(operator);
        if holder.len() > 128 {
            return Err(AssemblyError::Refused(
                "holder name is too long after normalization",
            ));
        }
        if self.shares.contains_key(&holder) {
            return Err(AssemblyError::Refused(
                "this holder has already submitted a share",
            ));
        }
        if self.shares.values().any(|(i, _)| *i == parsed.index) {
            return Err(AssemblyError::Refused(
                "that share was already submitted, and one share cannot count twice",
            ));
        }
        self.audit
            .record("assembly.share_submitted", operator, &self.purpose)
            .map_err(AssemblyError::Audit)?;
        self.set = Some(parsed.set.clone());
        self.threshold = Some(parsed.threshold);
        self.shares.insert(
            holder,
            (parsed.index, Zeroizing::new(share.trim().to_string())),
        );
        self.notice.notify(&format!(
            "{operator} submitted a share for: {}",
            self.purpose
        ));
        Ok(Progress {
            have: self.shares.len(),
            need: self.threshold.map(usize::from),
        })
    }

    /// Rebuild the key once enough holders have submitted. The shares are wiped afterward.
    pub fn assemble(&mut self) -> Result<AssembledKey, AssemblyError> {
        self.live()?;
        if self.threshold.is_none() {
            return Err(AssemblyError::Shamir(ShamirError::TooFew {
                have: 0,
                need: 2,
            }));
        }
        let texts: Vec<&str> = self.shares.values().map(|(_, s)| s.as_str()).collect();
        self.audit
            .record("assembly.attempted", "system", &self.purpose)
            .map_err(AssemblyError::Audit)?;
        let key = match recover(&texts) {
            Ok(key) => key,
            Err(error) => {
                self.audit
                    .record("assembly.failed", "system", &self.purpose)
                    .map_err(AssemblyError::Audit)?;
                self.notice
                    .notify(&format!("The key assembly failed for: {}", self.purpose));
                return Err(AssemblyError::Shamir(error));
            }
        };
        // Recorded before the key leaves this function, so no key is handed out without a record.
        self.audit
            .record("assembly.assembled", "system", &self.purpose)
            .map_err(AssemblyError::Audit)?;
        self.done = true;
        self.shares.clear();
        self.notice
            .notify(&format!("The key was assembled for: {}", self.purpose));
        Ok(AssembledKey {
            key,
            valid_until: (self.clock)() + self.key_ttl,
            clock: self.clock.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shamir::split;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Mutex;

    const T0: u64 = 1_800_000_000;

    #[derive(Default)]
    struct Log {
        events: Mutex<Vec<String>>,
        fail: AtomicBool,
    }

    impl AssemblyAudit for Log {
        fn record(&self, event: &str, operator: &str, _purpose: &str) -> Result<(), String> {
            if self.fail.load(Ordering::SeqCst) {
                return Err("audit store down".into());
            }
            self.events
                .lock()
                .unwrap()
                .push(format!("{event}:{operator}"));
            Ok(())
        }
    }

    #[derive(Default)]
    struct Notes(Mutex<Vec<String>>);

    impl HolderNotice for Notes {
        fn notify(&self, message: &str) {
            self.0.lock().unwrap().push(message.into());
        }
    }

    struct Rig {
        log: Arc<Log>,
        notes: Arc<Notes>,
        clock: Arc<AtomicU64>,
        shares: Vec<Zeroizing<String>>,
        secret: Vec<u8>,
    }

    fn rig() -> Rig {
        let secret = b"signing key material 0123456789".to_vec();
        Rig {
            log: Arc::new(Log::default()),
            notes: Arc::new(Notes::default()),
            clock: Arc::new(AtomicU64::new(T0)),
            shares: split(&secret, 3, 5).unwrap(),
            secret,
        }
    }

    fn session(r: &Rig) -> Assembly {
        let c = r.clock.clone();
        Assembly::open(
            "rotate the signing key",
            3600,
            60,
            r.log.clone(),
            r.notes.clone(),
            move || c.load(Ordering::SeqCst),
        )
        .unwrap()
    }

    #[test]
    fn three_distinct_holders_rebuild_the_key_and_it_is_usable_once() {
        let r = rig();
        let mut a = session(&r);
        assert_eq!(
            a.submit("ana", &r.shares[0]).unwrap(),
            Progress {
                have: 1,
                need: Some(3)
            }
        );
        assert_eq!(
            a.submit("ben", &r.shares[2]).unwrap(),
            Progress {
                have: 2,
                need: Some(3)
            }
        );
        assert_eq!(
            a.assemble().unwrap_err(),
            AssemblyError::Shamir(ShamirError::TooFew { have: 2, need: 3 })
        );
        assert_eq!(a.submit("cy", &r.shares[4]).unwrap().have, 3);
        let key = a.assemble().unwrap();
        assert_eq!(key.valid_until(), T0 + 60);
        let out = key.use_once(|k| k.to_vec()).unwrap();
        assert_eq!(out, r.secret);
        // The session is spent.
        assert!(matches!(a.assemble(), Err(AssemblyError::Refused(_))));
        assert!(matches!(
            a.submit("dee", &r.shares[1]),
            Err(AssemblyError::Refused(_))
        ));
        let events = r.log.events.lock().unwrap().clone();
        assert_eq!(
            events,
            [
                "assembly.opened:system",
                "assembly.share_submitted:ana",
                "assembly.share_submitted:ben",
                "assembly.attempted:system",
                "assembly.failed:system",
                "assembly.share_submitted:cy",
                "assembly.attempted:system",
                "assembly.assembled:system"
            ]
        );
        let notes = r.notes.0.lock().unwrap().clone();
        assert_eq!(
            notes.len(),
            6,
            "opened, three submissions, failed attempt, assembled: {notes:?}"
        );
        assert!(
            notes.iter().all(|n| !n.contains(r.shares[0].as_str())),
            "no notice carries a share"
        );
    }

    #[test]
    fn holder_names_are_normalized_before_counting() {
        let r = rig();
        let mut a = session(&r);
        a.submit("ana", &r.shares[0]).unwrap();
        for alias in ["ana ", "ANA", " Ana "] {
            assert!(matches!(
                a.submit(alias, &r.shares[1]),
                Err(AssemblyError::Refused(_))
            ));
        }
        assert_eq!(a.submit("ben", &r.shares[1]).unwrap().have, 2);
    }

    #[test]
    fn the_assembled_key_lives_a_short_time_and_never_past_it() {
        let r = rig();
        let mut a = session(&r);
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            a.submit(name, &r.shares[i]).unwrap();
        }
        let key = a.assemble().unwrap();
        r.clock.store(T0 + 60, Ordering::SeqCst);
        assert_eq!(
            key.use_once(|k| k.len()),
            Err(AssemblyError::KeyExpired),
            "at the deadline it is gone"
        );
        let mut b = session(&r);
        r.clock.store(T0, Ordering::SeqCst);
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            b.submit(name, &r.shares[i]).unwrap();
        }
        r.clock.store(T0 + 59, Ordering::SeqCst);
        assert!(
            b.assemble().unwrap().use_once(|k| k.len()).is_ok(),
            "a second before it is fine"
        );
    }

    #[test]
    fn a_holder_gets_one_share_and_a_share_counts_once() {
        let r = rig();
        let mut a = session(&r);
        a.submit("ana", &r.shares[0]).unwrap();
        assert!(
            matches!(a.submit("ana", &r.shares[1]), Err(AssemblyError::Refused(m)) if m.contains("already submitted a share"))
        );
        assert!(
            matches!(a.submit("ben", &r.shares[0]), Err(AssemblyError::Refused(m)) if m.contains("cannot count twice"))
        );
        a.submit("ben", &r.shares[1]).unwrap();
        assert_eq!(
            a.assemble().unwrap_err(),
            AssemblyError::Shamir(ShamirError::TooFew { have: 2, need: 3 }),
            "one person cannot stand in for two"
        );
        for bad in ["", "   ", &"x".repeat(129), "a\nb"] {
            assert!(
                matches!(a.submit(bad, &r.shares[3]), Err(AssemblyError::Refused(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn bad_shares_and_shares_from_another_split_are_refused_at_the_door() {
        let r = rig();
        let other = split(b"another key entirely", 3, 5).unwrap();
        let mut a = session(&r);
        a.submit("ana", &r.shares[0]).unwrap();
        assert_eq!(
            a.submit("ben", &other[1]).unwrap_err(),
            AssemblyError::Shamir(ShamirError::Mixed)
        );
        assert_eq!(
            a.submit("ben", "not a share").unwrap_err(),
            AssemblyError::Shamir(ShamirError::Malformed(0))
        );
        let two_of_three = split(&r.secret, 2, 3).unwrap();
        assert_eq!(
            a.submit("ben", &two_of_three[0]).unwrap_err(),
            AssemblyError::Shamir(ShamirError::Mixed)
        );
        assert_eq!(
            a.submit("ben", &r.shares[1]).unwrap().have,
            2,
            "the refused ones left no trace"
        );
    }

    #[test]
    fn a_session_ends_at_its_deadline() {
        let r = rig();
        let mut a = session(&r);
        a.submit("ana", &r.shares[0]).unwrap();
        r.clock.store(T0 + 3599, Ordering::SeqCst);
        a.submit("ben", &r.shares[1]).unwrap();
        r.clock.store(T0 + 3600, Ordering::SeqCst);
        assert_eq!(
            a.submit("cy", &r.shares[2]).unwrap_err(),
            AssemblyError::Expired
        );
        assert_eq!(a.assemble().unwrap_err(), AssemblyError::Expired);
    }

    #[test]
    fn nothing_is_done_that_cannot_be_recorded() {
        let r = rig();
        r.log.fail.store(true, Ordering::SeqCst);
        let c = r.clock.clone();
        let open = Assembly::open("p", 60, 60, r.log.clone(), r.notes.clone(), move || {
            c.load(Ordering::SeqCst)
        });
        assert!(matches!(open, Err(AssemblyError::Audit(_))));
        assert!(
            r.notes.0.lock().unwrap().is_empty(),
            "no notice for a session that never opened"
        );
        r.log.fail.store(false, Ordering::SeqCst);
        let mut a = session(&r);
        a.submit("ana", &r.shares[0]).unwrap();
        a.submit("ben", &r.shares[1]).unwrap();
        r.log.fail.store(true, Ordering::SeqCst);
        assert!(matches!(
            a.submit("cy", &r.shares[2]),
            Err(AssemblyError::Audit(_))
        ));
        r.log.fail.store(false, Ordering::SeqCst);
        // The refused submission stored nothing, so the same share can still be sent.
        assert_eq!(a.submit("cy", &r.shares[2]).unwrap().have, 3);
        r.log.fail.store(true, Ordering::SeqCst);
        assert!(
            matches!(a.assemble(), Err(AssemblyError::Audit(_))),
            "no key without a record"
        );
        r.log.fail.store(false, Ordering::SeqCst);
        assert!(
            a.assemble().is_ok(),
            "and once the record can be written the same session still works"
        );
    }

    #[test]
    fn shares_that_are_well_formed_but_wrong_do_not_yield_a_key() {
        let r = rig();
        let mut a = session(&r);
        a.submit("ana", &r.shares[0]).unwrap();
        a.submit("ben", &r.shares[1]).unwrap();
        // A share with altered data and a matching checksum passes the door but not the verifier.
        let (body, _) = r.shares[2].rsplit_once(':').unwrap();
        let mut fields: Vec<String> = body.split(':').map(String::from).collect();
        let mut data = base64_decode(&fields[5]);
        data[0] ^= 1;
        fields[5] = base64_encode(&data);
        let new_body = fields.join(":");
        let forged = format!("{new_body}:{}", crate::shamir::check_for_test(&new_body));
        a.submit("cy", &forged).unwrap();
        assert_eq!(
            a.assemble().unwrap_err(),
            AssemblyError::Shamir(ShamirError::WrongSecret)
        );
        let events = r.log.events.lock().unwrap().clone();
        assert!(events.iter().any(|e| e == "assembly.attempted:system"));
        assert!(events.iter().any(|e| e == "assembly.failed:system"));
        assert!(r
            .notes
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|n| n.contains("failed")));
        assert!(
            !r.log
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.starts_with("assembly.assembled")),
            "no assembly is recorded for a failed rebuild"
        );
    }

    fn base64_decode(s: &str) -> Vec<u8> {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        URL_SAFE_NO_PAD.decode(s).unwrap()
    }

    fn base64_encode(b: &[u8]) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        URL_SAFE_NO_PAD.encode(b)
    }

    #[test]
    fn a_share_with_the_same_set_but_a_different_threshold_is_refused_at_the_door() {
        let r = rig();
        let mut a = session(&r);
        a.submit("ana", &r.shares[0]).unwrap();
        let (body, _) = r.shares[1].rsplit_once(':').unwrap();
        let mut fields: Vec<String> = body.split(':').map(String::from).collect();
        fields[2] = "4".into();
        let new_body = fields.join(":");
        let forged = format!("{new_body}:{}", crate::shamir::check_for_test(&new_body));
        assert_eq!(
            a.submit("ben", &forged).unwrap_err(),
            AssemblyError::Shamir(ShamirError::Mixed)
        );
    }

    #[test]
    fn assembling_with_no_shares_says_so() {
        let r = rig();
        let mut a = session(&r);
        assert_eq!(
            a.assemble().unwrap_err(),
            AssemblyError::Shamir(ShamirError::TooFew { have: 0, need: 2 })
        );
    }

    #[test]
    fn opening_is_recorded_before_it_is_announced() {
        let r = rig();
        let _a = session(&r);
        assert_eq!(
            r.log.events.lock().unwrap().clone(),
            ["assembly.opened:system"]
        );
        assert_eq!(r.notes.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_session_needs_a_purpose_and_bounded_lifetimes() {
        let r = rig();
        let open = |purpose: &str, session, key| {
            let c = r.clock.clone();
            Assembly::open(
                purpose,
                session,
                key,
                r.log.clone(),
                r.notes.clone(),
                move || c.load(Ordering::SeqCst),
            )
        };
        assert!(open("ok", 60, 60).is_ok());
        assert!(open(&"é".repeat(200), 60, 60).is_ok());
        for (label, res) in [
            ("empty purpose", open("", 60, 60)),
            ("blank purpose", open("  ", 60, 60)),
            ("long purpose", open(&"x".repeat(201), 60, 60)),
            (
                "control in purpose",
                open("ticket\nforged log line", 60, 60),
            ),
            ("zero session", open("p", 0, 60)),
            ("day and a second", open("p", MAX_SESSION_SECS + 1, 60)),
            ("zero key life", open("p", 60, 0)),
            ("long key life", open("p", 60, MAX_KEY_SECS + 1)),
        ] {
            assert!(matches!(res, Err(AssemblyError::Refused(_))), "{label}");
        }
        assert!(
            open("p", MAX_SESSION_SECS, MAX_KEY_SECS).is_ok(),
            "the limits are inclusive"
        );
    }

    #[test]
    fn an_assembled_key_never_prints_its_bytes() {
        let r = rig();
        let mut a = session(&r);
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            a.submit(name, &r.shares[i]).unwrap();
        }
        let key = a.assemble().unwrap();
        let shown = format!("{key:?}");
        assert!(shown.contains("wiped on drop"));
        assert!(!shown.contains("signing"), "{shown}");
    }
}
