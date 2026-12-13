//! Separate accounts for core, brokers and workloads (feature
//! `melt-separate-accounts-for-ccsd-brokers-and-workloads`, ADR 0035, item 14).
//!
//! Core tells callers apart only by the kernel's UID, and every runtime call takes that UID as an argument. So the
//! three accounts (administrator, broker, workloads) are tested here as three UIDs of one process, which is what a
//! CI host with one real account allows. What one process cannot show, a hand run on a host with real accounts
//! shows (`melt/docs/design/deploy.md`, "Separate accounts"). The defeat runs make the same requests with the
//! workload on the administrator's UID, so each test tells the two models apart.

use std::collections::BTreeSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::vault::VAULT_FILE;
use zeroize::Zeroizing;

const STORE: [u8; 16] = [9; 16];
/// CCSD's administrator: an account no workload runs as.
const ADMIN: u32 = 2;
const RESPONDER: u32 = 1;
const BROKER: u32 = 3000;
/// Two workloads, each its own account.
const WORK_A: u32 = 1000;
const WORK_B: u32 = 1001;
const SECRET: &[u8] = b"SYNTHETIC-SEPARATE-ACCOUNTS-SECRET-5e1c";

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.brokers = [(BROKER, "prov-a".to_string())].into_iter().collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    /// A store whose policy names `/app/**` for workload A alone, and holds one secret of A's there and one outside.
    fn fresh(&self, cfg: Config) -> Runtime {
        let rt = Runtime::bootstrap(cfg).unwrap();
        rt.apply_policy(ADMIN, &app_policy(1).encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        for path in ["/app/key", "/db/other"] {
            rt.import_secret(
                ADMIN,
                WORK_A,
                path,
                1,
                "prov-a",
                Zeroizing::new(SECRET.to_vec()),
            )
            .unwrap();
        }
        rt
    }

    fn records(&self) -> Vec<audit::AuditRecord> {
        let mut out = Vec::new();
        crate::journal::replay_readonly(&self.dir.path().join("journal.log"), |_, a| {
            if let Some(a) = a {
                out.push(audit::AuditRecord::decode(&a.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        out
    }

    /// The audit records of `action`, as (principal, outcome).
    fn of(&self, action: AuditAction) -> Vec<(u32, u16)> {
        self.records()
            .iter()
            .filter(|r| r.action == action as u8)
            .map(|r| (r.principal_uid, r.outcome))
            .collect()
    }
}

/// `/app/**` for workload A, with a 60-second window. Nothing names `/db/**`.
fn app_policy(epoch: u64) -> Policy {
    let mut p = policy(vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    )]);
    p.policy_epoch = epoch;
    p
}

fn ids(n: u8) -> SessionIds {
    SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: None,
    }
}

fn req_for(uid: u32, path: &str) -> policy::Request {
    let mut r = request();
    r.uid = uid;
    r.path = path.into();
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
    r.scopes = BTreeSet::new();
    r.destination = Some("api.example".into());
    r
}

fn presence(e: &Env, n: u8) -> Presence {
    Presence {
        incarnation_id: [n + 100; 16],
        service_id: [n; 16],
        digest: [n + 7; 32],
        observed_at: e.now(),
    }
}

fn live(e: &Env, n: u8) -> Liveness {
    Liveness {
        incarnation_id: [n + 100; 16],
        observed_at: e.now(),
    }
}

/// A session of `owner` that the administrator bound, as `ccsd-ctl session bind` does.
fn operator_bound(rt: &Runtime, owner: u32, n: u8) -> [u8; 16] {
    rt.operator_bind_session(ADMIN, owner, ids(n), req_for(owner, "/app/key"))
        .unwrap()
}

fn code(r: &Refusal) -> u16 {
    refusal_code(r)
}

// ---- the administrator's bind on a loaded host -----------------------------------------------------------------

/// Core is the observer of an administrator's bind, so a slow prepare never makes that bind stale. The clock here
/// moves 3 seconds at each read, as a loaded host's prepare record and state lock can: the time core took before the
/// prepare is more than `LIVENESS_MAX_AGE_SECS` old at the bind check, and core refused its own bind as
/// `StaleLiveness` (seen as refusal 17 from `ccsd-ctl session keep` in the batch gate of 13 December 2026). A stale
/// observation from any other caller is still refused.
#[test]
fn an_administrators_bind_is_never_stale_on_a_slow_host_and_a_callers_stale_evidence_still_is() {
    let e = env();
    let step = Arc::new(AtomicU64::new(0));
    let mut cfg = e.cfg();
    let (time, s) = (Arc::clone(&e.time), Arc::clone(&step));
    cfg.clock = Arc::new(move || {
        let d = s.load(Ordering::SeqCst);
        time.fetch_add(d, Ordering::SeqCst) + d
    });
    let rt = e.fresh(cfg);
    step.store(3, Ordering::SeqCst);
    let id = rt
        .operator_bind_session(ADMIN, WORK_A, ids(1), req_for(WORK_A, "/app/key"))
        .unwrap();
    step.store(0, Ordering::SeqCst);
    rt.authorize_use(WORK_A, id, live(&e, 1)).unwrap();
    // The control: a caller's own evidence, 6 seconds old at the bind, is still stale.
    let prepared = rt
        .prepare_session(WORK_A, ids(2), req_for(WORK_A, "/app/key"))
        .unwrap();
    let old = e.now();
    e.advance(LIVENESS_MAX_AGE_SECS + 1);
    let ev = Evidence {
        incarnation_id: ids(2).incarnation_id,
        nonce: ids(2).nonce,
        service_id: ids(2).service_id,
        digest: ids(2).digest,
        observed_at: old,
    };
    assert_eq!(
        rt.bind_session(WORK_A, prepared, ev),
        Err(Refusal::StaleLiveness)
    );
}

// ---- session renewal for another UID --------------------------------------------------------------------------

#[test]
fn an_administrator_renews_a_workloads_session_past_60_seconds_and_nothing_else_does() {
    let e = env();
    let rt = e.fresh(e.cfg());
    let kept = operator_bound(&rt, WORK_A, 1);
    let unkept = operator_bound(&rt, WORK_A, 2);
    let bound_at = e.now();
    // Six renewals, 20 seconds apart: the session lives to bound_at + 120 + 60, far past its 60-second bound.
    for _ in 0..6 {
        e.advance(20);
        let r = rt
            .operator_renew_session(ADMIN, WORK_A, kept, presence(&e, 1))
            .unwrap();
        assert_eq!(r.session_id, kept);
        assert_eq!(r.expires_at, e.now() + 60);
    }
    assert!(e.now() >= bound_at + 120);
    // The session is the workload's: its own UID uses it, and the administrator's UID cannot.
    rt.authorize_use(WORK_A, kept, live(&e, 1)).unwrap();
    assert_eq!(
        rt.authorize_use(ADMIN, kept, live(&e, 1)).unwrap_err(),
        Refusal::UnknownSession
    );
    // The control: the session nobody renewed ended at 60 seconds.
    assert_eq!(
        rt.authorize_use(WORK_A, unkept, live(&e, 2)).unwrap_err(),
        Refusal::Expired
    );
    // Core audited all six, under the administrator's UID, the one that asked.
    let renewals = e.of(AuditAction::SessionRenew);
    assert_eq!(renewals.len(), 6, "{renewals:?}");
    assert!(renewals
        .iter()
        .all(|(uid, outcome)| *uid == ADMIN && *outcome == OUTCOME_ALLOWED));
}

#[test]
fn a_workload_or_a_broker_cannot_renew_for_another_uid_and_the_refusal_is_audited() {
    let e = env();
    let rt = e.fresh(e.cfg());
    let id = operator_bound(&rt, WORK_A, 1);
    e.advance(20);
    for uid in [WORK_A, WORK_B, BROKER, RESPONDER] {
        assert_eq!(
            rt.operator_renew_session(uid, WORK_A, id, presence(&e, 1))
                .unwrap_err(),
            Refusal::Unauthorized,
            "uid {uid}"
        );
    }
    let refused = e.of(AuditAction::SessionRenew);
    let want = code(&Refusal::Unauthorized);
    assert_eq!(refused.len(), 4, "{refused:?}");
    assert_eq!(
        refused.iter().map(|r| r.0).collect::<Vec<_>>(),
        [WORK_A, WORK_B, BROKER, RESPONDER]
    );
    assert!(refused.iter().all(|r| r.1 == want));
    // None extended it: it ends 60 seconds after the bind.
    e.advance(41);
    assert_eq!(
        rt.authorize_use(WORK_A, id, live(&e, 1)).unwrap_err(),
        Refusal::Expired
    );
}

#[test]
fn defeat_run_with_the_administrator_check_off_a_workload_renews_another_uids_session() {
    let e = env();
    let mut cfg = e.cfg();
    cfg.defeat_operator_admin = true;
    let rt = e.fresh(cfg);
    let id = operator_bound(&rt, WORK_A, 1);
    e.advance(20);
    // The same request the previous test refuses is served, so the test can tell the two apart.
    let r = rt
        .operator_renew_session(WORK_B, WORK_A, id, presence(&e, 1))
        .unwrap();
    assert_eq!(r.expires_at, e.now() + 60);
}

#[test]
fn an_administrators_renewal_checks_the_owner_the_binding_and_the_observation() {
    let e = env();
    let rt = e.fresh(e.cfg());
    let id = operator_bound(&rt, WORK_A, 1);
    e.advance(20);
    // Another UID's session looks missing, as for the owner's own renewal.
    assert_eq!(
        rt.operator_renew_session(ADMIN, WORK_B, id, presence(&e, 1))
            .unwrap_err(),
        Refusal::UnknownSession
    );
    let mut wrong = presence(&e, 1);
    wrong.digest = [0xee; 32];
    assert_eq!(
        rt.operator_renew_session(ADMIN, WORK_A, id, wrong)
            .unwrap_err(),
        Refusal::BindingMismatch
    );
    let mut stale = presence(&e, 1);
    stale.observed_at = e.now() - 600;
    assert_eq!(
        rt.operator_renew_session(ADMIN, WORK_A, id, stale)
            .unwrap_err(),
        Refusal::StaleLiveness
    );
    // The refusals above are the administrator's own, so the audit names the administrator, never the owner.
    let refused = e.of(AuditAction::SessionRenew);
    // (Another UID's session is answered as a missing one and writes no record, as for the owner.)
    assert_eq!(refused.len(), 2, "{refused:?}");
    assert!(refused.iter().all(|(uid, _)| *uid == ADMIN), "{refused:?}");
    // Too early, as for the owner.
    rt.operator_renew_session(ADMIN, WORK_A, id, presence(&e, 1))
        .unwrap();
    e.advance(5);
    assert_eq!(
        rt.operator_renew_session(ADMIN, WORK_A, id, presence(&e, 1))
            .unwrap_err(),
        Refusal::RenewTooEarly
    );
    // A denial of the workload's UID ends it for the administrator's renewal too.
    e.advance(15);
    rt.deny(RESPONDER, crate::latch::Scope::Principal(WORK_A))
        .unwrap();
    assert_eq!(
        rt.operator_renew_session(ADMIN, WORK_A, id, presence(&e, 1))
            .unwrap_err(),
        Refusal::Denied
    );
}

// ---- what a workload's UID may ask of core --------------------------------------------------------------------

/// Each request of a taken-over workload: a policy change, a secret replaced, a secret policy does not name.
fn taken_over_workload_asks(rt: &Runtime, uid: u32) -> Vec<Result<(), Refusal>> {
    let mut grant_all = app_policy(2);
    grant_all.rules[0].selectors.uids.insert(uid);
    grant_all.rules[0].selectors.paths.insert("/db/**".into());
    vec![
        rt.apply_policy(uid, &grant_all.encode()).map(|_| ()),
        rt.import_secret(
            uid,
            uid,
            "/app/new",
            1,
            "prov-a",
            Zeroizing::new(b"replaced".to_vec()),
        )
        .map(|_| ()),
        rt.prepare_session(uid, ids(5), req_for(uid, "/db/other"))
            .map(|_| ()),
    ]
}

#[test]
fn a_workload_uid_is_refused_a_policy_change_a_replaced_secret_and_a_secret_its_policy_does_not_name(
) {
    let e = env();
    let rt = e.fresh(e.cfg());
    let before = e.records().len();
    let got = taken_over_workload_asks(&rt, WORK_A);
    assert_eq!(
        got,
        vec![
            Err(Refusal::Unauthorized),
            Err(Refusal::Unauthorized),
            Err(Refusal::Policy(Denial::NoApplicableAllow)),
        ]
    );
    // Audited under the workload's own UID, each with the refusal's code.
    let seen: Vec<(u8, u32, u16)> = e.records()[before..]
        .iter()
        .map(|r| (r.action, r.principal_uid, r.outcome))
        .collect();
    assert_eq!(
        seen,
        vec![
            (
                AuditAction::PolicyApply as u8,
                WORK_A,
                code(&Refusal::Unauthorized)
            ),
            (
                AuditAction::VaultImport as u8,
                WORK_A,
                code(&Refusal::Unauthorized)
            ),
            (
                AuditAction::SessionPrepare as u8,
                WORK_A,
                code(&Refusal::Policy(Denial::NoApplicableAllow))
            ),
        ]
    );
    // A session on a path policy does name still cannot release a path it does not: the secret at /db/other is
    // A's own, and policy still withholds it.
    let id = rt
        .prepare_session(WORK_A, ids(6), req_for(WORK_A, "/app/key"))
        .unwrap();
    rt.bind_session(
        WORK_A,
        id,
        Evidence {
            incarnation_id: [106; 16],
            nonce: [56; 16],
            service_id: [6; 16],
            digest: [13; 32],
            observed_at: e.now(),
        },
    )
    .unwrap();
    let ask = |path: &str| {
        rt.release_to_broker(
            BROKER,
            id,
            BrokerRequest {
                path: path.into(),
                destination: Some("api.example".into()),
                scopes: BTreeSet::new(),
            },
            live(&e, 6),
        )
        .map(|_| ())
    };
    assert_eq!(ask("/app/key"), Ok(()));
    assert_eq!(
        ask("/db/other"),
        Err(Refusal::Policy(Denial::NoApplicableAllow))
    );
    // Another workload's UID reaches nothing of A's, and the answer is the same as for a missing secret.
    assert_eq!(
        rt.prepare_session(WORK_B, ids(7), req_for(WORK_B, "/app/key"))
            .map(|_| ()),
        Err(Refusal::Policy(Denial::NoApplicableAllow))
    );
}

#[test]
fn defeat_run_the_same_requests_from_a_workload_on_the_administrators_uid_succeed() {
    let e = env();
    let rt = e.fresh(e.cfg());
    // The one-account model: the workload's UID is the administrator's.
    let got = taken_over_workload_asks(&rt, ADMIN);
    assert_eq!(
        got[0],
        Ok(()),
        "a policy change from the administrator's UID"
    );
    assert_eq!(
        got[1],
        Ok(()),
        "a replaced secret from the administrator's UID"
    );
    // The policy it just changed now names it for /db/**, so its session on the secret outside /app/** is prepared.
    assert_eq!(
        got[2],
        Ok(()),
        "a secret its policy did not name, once it changed the policy"
    );
}

// ---- files a workload UID must not read -----------------------------------------------------------------------

#[test]
fn no_file_of_cores_store_is_owned_or_readable_by_another_account() {
    let e = env();
    let mut cfg = e.cfg();
    cfg.dir = e.dir.path().join("store");
    cfg.kek_dir = e.dir.path().join("store/kek");
    // The installer makes the store directory private to core's account, as a service manager does.
    std::fs::create_dir(&cfg.dir).unwrap();
    std::fs::set_permissions(&cfg.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let me = unsafe { libc::geteuid() };
    let rt = {
        let rt = Runtime::bootstrap(cfg.clone()).unwrap();
        rt.apply_policy(ADMIN, &app_policy(1).encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        rt.import_secret(
            ADMIN,
            WORK_A,
            "/app/key",
            1,
            "prov-a",
            Zeroizing::new(SECRET.to_vec()),
        )
        .unwrap();
        rt
    };
    let store = e.dir.path().join("store");
    for name in [
        "journal.log",
        "denial.latch",
        VAULT_FILE,
        "kek/software.kek",
    ] {
        let m = std::fs::symlink_metadata(store.join(name)).unwrap();
        assert!(m.is_file(), "{name}");
        assert_eq!(m.uid(), me, "{name} is not owned by core's account");
        assert!(![WORK_A, WORK_B, BROKER].contains(&m.uid()), "{name}");
        assert_eq!(
            m.mode() & 0o077,
            0,
            "{name}: group or other can read it: {:o}",
            m.mode()
        );
    }
    // The directories too, so no account can list them or walk to a file.
    for dir in [store.clone(), store.join("kek")] {
        let m = std::fs::metadata(&dir).unwrap();
        assert_eq!(m.uid(), me, "{dir:?}");
        assert_eq!(m.permissions().mode() & 0o077, 0, "{dir:?}: {:o}", m.mode());
    }
    drop(rt);
}

#[test]
fn a_receipt_key_core_would_read_must_be_its_own_and_private() {
    // The receipt key of `--fastenv` is read through `private_file`, which refuses a key another account could
    // read, and one it does not own. Core never writes it: the operator makes it, for core's account alone.
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("receipt.key");
    std::fs::write(&key, "00".repeat(32)).unwrap();
    for mode in [0o640, 0o644, 0o604, 0o660] {
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(mode)).unwrap();
        let why = crate::fastenv_watch::private_file("receipt_key_file", &key, 4096).unwrap_err();
        assert!(
            why.contains("foreign") && why.contains("0600"),
            "{mode:o}: {why}"
        );
    }
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(crate::fastenv_watch::private_file("receipt_key_file", &key, 4096).is_ok());
}
