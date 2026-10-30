//! Credential orchestration against fixture seams. All evidence here is advisory: the authority and the process
//! host are in-memory doubles, not CCSD or the fastenv server (neither serves the activation wire yet).

use melt_runtime::credential_orchestration::*;
use melt_runtime::credential_start::{steps_for, CredentialMode, StartStep};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

const SECRET: &str = "s3cr3t-bytes-that-must-never-be-journaled";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessState {
    Inactive,
    Bound,
    Denied,
}
struct Sess {
    state: SessState,
    expires_at: u64,
    incarnation: Option<String>,
}
#[derive(Default)]
struct World {
    now: u64,
    log: Vec<String>,
    sessions: BTreeMap<String, Sess>,
    op_session: BTreeMap<String, String>,
    incs: BTreeMap<String, ProcState>,
    op_inc: BTreeMap<String, String>,
    reserved: Vec<String>,
    files_delivered: Vec<String>,
    next: u32,
    activations: u32,
    // knobs
    stop_fails: bool,
    unknown_at: Option<&'static str>,
    ready: Option<Readiness>,
    proxy_as_file: bool,
}
type W = Rc<RefCell<World>>;

impl World {
    fn session_active(&self, id: &str) -> bool {
        let s = &self.sessions[id];
        s.state == SessState::Bound && self.now < s.expires_at
    }
    fn live_incs(&self) -> usize {
        self.incs
            .values()
            .filter(|s| **s != ProcState::Exited)
            .count()
    }
    fn active_sessions(&self) -> usize {
        self.sessions
            .keys()
            .filter(|k| self.session_active(k))
            .count()
    }
}

struct Host {
    w: W,
    caps: HostCapabilities,
}
struct Auth {
    w: W,
    sessions: bool,
}
fn caps_all() -> HostCapabilities {
    HostCapabilities {
        ccsd_proxy_activation: true,
        file_delivery: true,
    }
}

impl ProcessHost for Host {
    fn capabilities(&self) -> HostCapabilities {
        self.caps
    }
    fn reserve(&mut self, op: &str) -> CallResult<()> {
        let mut w = self.w.borrow_mut();
        w.log.push("reserve".into());
        w.reserved.push(op.into());
        Ok(())
    }
    fn release_reservation(&mut self, op: &str) -> CallResult<()> {
        let mut w = self.w.borrow_mut();
        w.log.push("release_reservation".into());
        w.reserved.retain(|r| r != op);
        Ok(())
    }
    fn bind_resources(&mut self, _op: &str, mode: CredentialMode, _s: &[String]) -> CallResult<()> {
        let mut w = self.w.borrow_mut();
        w.log.push("bind_resources".into());
        if mode == CredentialMode::ExplicitFile || w.proxy_as_file {
            w.files_delivered.push(SECRET.into());
        }
        Ok(())
    }
    fn prepare_process(
        &mut self,
        op: &str,
        _m: CredentialMode,
        session: Option<&str>,
    ) -> CallResult<String> {
        let mut w = self.w.borrow_mut();
        let state = session.map(|s| w.sessions[s].state);
        w.log.push(format!("prepare_process session={state:?}"));
        w.next += 1;
        let id = format!("inc-{}", w.next);
        w.incs.insert(id.clone(), ProcState::Prepared);
        w.op_inc.insert(op.into(), id.clone());
        Ok(id)
    }
    fn observe(&mut self, inc: &str) -> CallResult<Observation> {
        let w = self.w.borrow();
        match w.incs.get(inc) {
            Some(s) => Ok(Observation {
                incarnation: inc.into(),
                state: *s,
                observed_at: w.now,
            }),
            None => Err(CallError::Failed("unknown incarnation".into())),
        }
    }
    fn consume_activation(&mut self, inc: &str, r: &ActivationReceipt) -> CallResult<()> {
        let mut w = self.w.borrow_mut();
        w.log.push("consume_activation".into());
        if w.unknown_at == Some("consume") {
            return Err(CallError::Unknown);
        }
        assert!(!r.0.is_empty());
        assert_eq!(w.incs[inc], ProcState::Prepared);
        w.activations += 1;
        Ok(())
    }
    fn release_barrier(&mut self, inc: &str) -> CallResult<()> {
        let mut w = self.w.borrow_mut();
        w.log.push("release_barrier".into());
        w.incs.insert(inc.into(), ProcState::Running);
        Ok(())
    }
    fn await_ready(&mut self, _inc: &str) -> CallResult<Readiness> {
        let mut w = self.w.borrow_mut();
        w.log.push("await_ready".into());
        Ok(w.ready.unwrap_or(Readiness::Healthy))
    }
    fn stop(&mut self, inc: &str) -> CallResult<()> {
        let mut w = self.w.borrow_mut();
        w.log.push(format!("stop {inc}"));
        if w.stop_fails {
            return Err(CallError::Failed("stop refused".into()));
        }
        w.incs.insert(inc.into(), ProcState::Exited);
        Ok(())
    }
    fn lookup(&mut self, op: &str) -> CallResult<Option<String>> {
        Ok(self.w.borrow().op_inc.get(op).cloned())
    }
}

impl SessionAuthority for Auth {
    fn capabilities(&self) -> AuthorityCapabilities {
        AuthorityCapabilities {
            sessions: self.sessions,
        }
    }
    fn prepare(&mut self, op: &str, req: &PrepareSession) -> CallResult<PreparedSession> {
        let mut w = self.w.borrow_mut();
        w.log.push("prepare_session".into());
        w.next += 1;
        let id = format!("sess-{}", w.next);
        let expires_at = req.now + req.local_lifetime_secs;
        w.sessions.insert(
            id.clone(),
            Sess {
                state: SessState::Inactive,
                expires_at,
                incarnation: None,
            },
        );
        w.op_session.insert(op.into(), id.clone());
        Ok(PreparedSession { id, expires_at })
    }
    fn bind(&mut self, session: &str, inc: &str) -> CallResult<ActivationReceipt> {
        let mut w = self.w.borrow_mut();
        w.log.push("bind_session".into());
        assert_eq!(
            w.incs[inc],
            ProcState::Prepared,
            "bind only a prepared incarnation"
        );
        let s = w.sessions.get_mut(session).unwrap();
        s.state = SessState::Bound;
        s.incarnation = Some(inc.into());
        Ok(ActivationReceipt(b"receipt".to_vec()))
    }
    fn renew(&mut self, session: &str, obs: &Observation) -> CallResult<u64> {
        let mut w = self.w.borrow_mut();
        let now = w.now;
        w.log.push("renew".into());
        let s = w.sessions.get_mut(session).unwrap();
        if s.state != SessState::Bound || now >= s.expires_at {
            return Err(CallError::Refused("not renewable".into()));
        }
        assert_eq!(s.incarnation.as_deref(), Some(obs.incarnation.as_str()));
        s.expires_at = now + 60;
        Ok(s.expires_at)
    }
    fn deny(&mut self, session: &str) -> CallResult<DenyOutcome> {
        let mut w = self.w.borrow_mut();
        w.log.push("deny".into());
        w.sessions.get_mut(session).unwrap().state = SessState::Denied;
        Ok(DenyOutcome {
            local_denied: true,
            provider: Revocation::Unsupported,
        })
    }
    fn lookup(&mut self, op: &str) -> CallResult<Option<String>> {
        Ok(self.w.borrow().op_session.get(op).cloned())
    }
}

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("cred-orch-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}
fn world() -> W {
    Rc::new(RefCell::new(World {
        now: 1000,
        ..Default::default()
    }))
}
fn host(w: &W) -> Host {
    Host {
        w: w.clone(),
        caps: caps_all(),
    }
}
fn auth(w: &W) -> Auth {
    Auth {
        w: w.clone(),
        sessions: true,
    }
}
fn req(mode: CredentialMode, generation: u64) -> StartRequest {
    StartRequest {
        key: ServiceKey {
            deployment: "dep".into(),
            service: "render".into(),
            generation,
        },
        kind: WorkloadKind::App,
        profile: "native-service".into(),
        mode,
        slots: if mode == CredentialMode::None {
            vec![]
        } else {
            vec!["api".into()]
        },
        secret_files: vec![],
        secret_env: vec![],
        file_exposure: (mode == CredentialMode::ExplicitFile).then_some(FileExposure {
            provider_expires_at: Some(5000),
            revocation: Revocation::Unsupported,
        }),
        workload_digest: [7; 32],
        local_lifetime_secs: 60,
        job_deadline: None,
    }
}
const MODES: [CredentialMode; 3] = [
    CredentialMode::None,
    CredentialMode::ExplicitFile,
    CredentialMode::CcsdProxy,
];

#[test]
fn the_mode_is_explicit_and_a_typo_never_selects_a_weaker_one() {
    assert_eq!(CredentialMode::parse("none"), Ok(CredentialMode::None));
    assert_eq!(
        CredentialMode::parse("file"),
        Ok(CredentialMode::ExplicitFile)
    );
    assert_eq!(
        CredentialMode::parse("ccsd-proxy"),
        Ok(CredentialMode::CcsdProxy)
    );
    for bad in ["", "proxy", "ccsd_proxy", "File", "auto"] {
        assert!(CredentialMode::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn every_mode_runs_exactly_the_shared_step_list_and_stops_clean() {
    for mode in MODES {
        let (w, d) = (world(), dir(&format!("steps-{mode:?}")));
        let (mut h, mut a) = (host(&w), auth(&w));
        let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
        let svc = o.start(&req(mode, 1), 1000).unwrap();
        let rec = Journal::open(&d)
            .unwrap()
            .load(&svc.operation)
            .unwrap()
            .unwrap();
        assert_eq!(rec.completed, steps_for(mode), "{mode:?}");
        assert_eq!(rec.state, OpState::Running);
        assert_eq!(svc.evidence, Evidence::Advisory);
        assert_eq!(svc.session.is_some(), mode == CredentialMode::CcsdProxy);
        let rep = o.stop(&svc).unwrap();
        assert!(rep.clean, "{mode:?}: {rep:?}");
        let w = w.borrow();
        assert_eq!(w.live_incs(), 0);
        assert!(w.reserved.is_empty());
        assert_eq!(w.active_sessions(), 0);
    }
}

#[test]
fn proxy_session_is_inactive_until_the_exact_prepared_incarnation_is_bound() {
    let (w, d) = (world(), dir("order"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    o.start(&req(CredentialMode::CcsdProxy, 1), 1000).unwrap();
    let w = w.borrow();
    assert_eq!(
        w.log,
        [
            "reserve",
            "prepare_session",
            "bind_resources",
            "prepare_process session=Some(Inactive)",
            "bind_session",
            "consume_activation",
            "release_barrier",
            "await_ready"
        ]
    );
    assert_eq!(w.activations, 1);
}

#[test]
fn a_capability_not_observed_is_unsupported_and_changes_nothing() {
    for (caps, mode, cap) in [
        (
            HostCapabilities::fastenv_v1_recorded(),
            CredentialMode::CcsdProxy,
            "ccsd_proxy_activation",
        ),
        (
            HostCapabilities::fastenv_v1_recorded(),
            CredentialMode::ExplicitFile,
            "file_delivery",
        ),
    ] {
        let (w, d) = (world(), dir(&format!("unsup-{mode:?}")));
        let mut h = Host { w: w.clone(), caps };
        let mut a = auth(&w);
        let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
        match o.start(&req(mode, 1), 1000) {
            Err(StartError::Unsupported { capability, .. }) => assert_eq!(capability, cap),
            other => panic!("{other:?}"),
        }
        let w = w.borrow();
        assert!(w.log.is_empty(), "no side effect: {:?}", w.log);
        assert!(w.files_delivered.is_empty(), "no silent file fallback");
        assert!(Journal::open(&d).unwrap().all().unwrap().is_empty());
    }
    // An authority without sessions is also unsupported, never a file mount.
    let (w, d) = (world(), dir("unsup-auth"));
    let (mut h, mut a) = (
        host(&w),
        Auth {
            w: w.clone(),
            sessions: false,
        },
    );
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    assert!(matches!(
        o.start(&req(CredentialMode::CcsdProxy, 1), 1000),
        Err(StartError::Unsupported {
            capability: "ccsd_sessions",
            ..
        })
    ));
    assert!(w.borrow().files_delivered.is_empty());
}

#[test]
fn p10_mode_rejects_every_raw_secret_path_and_file_mode_cannot_serve_it() {
    let w = world();
    let (mut h, mut a) = (host(&w), auth(&w));
    let d = dir("p10");
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    let mut r = req(CredentialMode::CcsdProxy, 1);
    r.secret_files = vec!["/host/key.pem".into()];
    assert!(matches!(o.start(&r, 1000), Err(StartError::Refused { .. })));
    let mut r = req(CredentialMode::CcsdProxy, 1);
    r.secret_env = vec!["API_KEY".into()];
    assert!(matches!(o.start(&r, 1000), Err(StartError::Refused { .. })));
    // The agent-proxy profile refuses file and none.
    for mode in [CredentialMode::ExplicitFile, CredentialMode::None] {
        let mut r = req(mode, 1);
        r.profile = "native-agent-proxy".into();
        assert!(
            matches!(o.start(&r, 1000), Err(StartError::Refused { .. })),
            "{mode:?}"
        );
    }
    // none carries nothing. file needs an exposure record.
    let mut r = req(CredentialMode::None, 1);
    r.secret_env = vec!["X".into()];
    assert!(matches!(o.start(&r, 1000), Err(StartError::Refused { .. })));
    let mut r = req(CredentialMode::ExplicitFile, 1);
    r.file_exposure = None;
    assert!(matches!(o.start(&r, 1000), Err(StartError::Refused { .. })));
    assert!(w.borrow().log.is_empty());
}

#[test]
fn file_mode_records_the_copied_file_exposure_and_makes_no_ccsd_claim() {
    let (w, d) = (world(), dir("file"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    let svc = o
        .start(&req(CredentialMode::ExplicitFile, 1), 1000)
        .unwrap();
    assert!(svc.exposure.copied_file);
    assert_eq!(svc.exposure.provider_expires_at, Some(5000));
    assert_eq!(svc.exposure.revocation, Revocation::Unsupported);
    let text = svc.exposure.limits.join(" ");
    assert!(
        text.contains("not any copy") && text.contains("no CCSD or P10 claim"),
        "{text}"
    );
    assert!(svc.session.is_none());
}

#[test]
fn proxy_stop_records_local_denial_apart_from_provider_revocation() {
    let (w, d) = (world(), dir("revoke"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    let svc = o.start(&req(CredentialMode::CcsdProxy, 1), 1000).unwrap();
    let rep = o.stop(&svc).unwrap();
    assert_eq!(rep.session_denied, Some(true));
    assert_eq!(rep.provider_revocation, Some(Revocation::Unsupported));
    let rec = Journal::open(&d)
        .unwrap()
        .load(&svc.operation)
        .unwrap()
        .unwrap();
    assert_eq!(rec.exposure.revocation, Revocation::Unsupported);
    // deny runs before the stop.
    let log = w.borrow().log.clone();
    let deny = log.iter().position(|l| l == "deny").unwrap();
    let stop = log.iter().position(|l| l.starts_with("stop ")).unwrap();
    assert!(deny < stop);
}

#[test]
fn renewal_needs_fresh_liveness_of_the_same_incarnation_and_stays_bounded() {
    let (w, d) = (world(), dir("renew"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    let mut svc = o.start(&req(CredentialMode::CcsdProxy, 1), 1000).unwrap();
    assert_eq!(o.renew(&mut svc, None, 1010), RenewOutcome::NotDue);
    w.borrow_mut().now = 1020;
    assert_eq!(
        o.renew(&mut svc, None, 1020),
        RenewOutcome::Renewed { expires_at: 1080 }
    );
    // A deadline shorter than the window refuses the extension and ends the service.
    w.borrow_mut().now = 1040;
    match o.renew(&mut svc, Some(1050), 1040) {
        RenewOutcome::Ended { .. } => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(w.borrow().active_sessions(), 0);
    assert_eq!(w.borrow().live_incs(), 0);
}

#[test]
fn a_stale_observation_extends_nothing_and_an_exit_ends_the_service() {
    let (w, d) = (world(), dir("stale"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    let mut svc = o.start(&req(CredentialMode::CcsdProxy, 1), 1000).unwrap();
    // The caller's clock is 10 s ahead of the observation: stale.
    w.borrow_mut().now = 1020;
    assert!(matches!(
        o.renew(&mut svc, None, 1030),
        RenewOutcome::Skipped { .. }
    ));
    assert!(!w.borrow().log.contains(&"renew".to_string()));
    // Nothing extended: the session ends by itself at its own expiry.
    w.borrow_mut().now = 1061;
    assert_eq!(w.borrow().active_sessions(), 0);
    // An exited incarnation: denied and torn down, never renewed.
    let (w2, d2) = (world(), dir("exit"));
    let (mut h2, mut a2) = (host(&w2), auth(&w2));
    let mut o2 = Orchestrator::new(&mut h2, &mut a2, Journal::open(&d2).unwrap());
    let mut svc2 = o2.start(&req(CredentialMode::CcsdProxy, 1), 1000).unwrap();
    w2.borrow_mut()
        .incs
        .insert(svc2.incarnation.clone(), ProcState::Exited);
    w2.borrow_mut().now = 1020;
    assert!(matches!(
        o2.renew(&mut svc2, None, 1020),
        RenewOutcome::Ended { .. }
    ));
    assert!(!w2.borrow().log.contains(&"renew".to_string()));
    assert_eq!(w2.borrow().active_sessions(), 0);
}

#[test]
fn a_replacement_gets_a_fresh_session_and_the_old_one_retires_after_readiness() {
    let (w, d) = (world(), dir("replace"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    let old = o.start(&req(CredentialMode::CcsdProxy, 1), 1000).unwrap();
    let (new, retired) = o
        .replace(&old, &req(CredentialMode::CcsdProxy, 2), 1000)
        .unwrap();
    assert!(retired.clean);
    assert_ne!(new.session, old.session);
    assert_ne!(new.incarnation, old.incarnation);
    assert_eq!(o.sessions_seen().unwrap().len(), 2);
    let w = w.borrow();
    assert!(!w.session_active(old.session.as_ref().unwrap()));
    assert!(w.session_active(new.session.as_ref().unwrap()));
    assert_eq!(w.live_incs(), 1);
}

#[test]
fn a_failed_replacement_leaves_the_old_service_running_and_cleans_the_new_one() {
    let (w, d) = (world(), dir("replace-fail"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    let old = o.start(&req(CredentialMode::CcsdProxy, 1), 1000).unwrap();
    w.borrow_mut().ready = Some(Readiness::Failed);
    match o.replace(&old, &req(CredentialMode::CcsdProxy, 2), 1000) {
        Err(StartError::Failed {
            step, compensation, ..
        }) => {
            assert_eq!(step, StartStep::AwaitReadiness);
            assert!(compensation.clean);
        }
        other => panic!("{other:?}"),
    }
    let w = w.borrow();
    assert!(w.session_active(old.session.as_ref().unwrap()));
    assert_eq!(w.live_incs(), 1);
    assert_eq!(w.reserved, vec![old.operation.clone()]);
}

#[test]
fn a_worker_start_correlates_in_the_same_audit() {
    let (w, d) = (world(), dir("worker"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    let mut r = req(CredentialMode::CcsdProxy, 3);
    r.kind = WorkloadKind::Worker;
    r.key.service = "worker".into();
    let svc = o.start(&r, 1000).unwrap();
    let rec = Journal::open(&d)
        .unwrap()
        .load(&svc.operation)
        .unwrap()
        .unwrap();
    assert!(rec.audit.iter().all(|a| a.deployment == "dep"
        && a.service == "worker"
        && a.generation == 3
        && a.kind == WorkloadKind::Worker));
    let last = rec.audit.last().unwrap();
    assert_eq!(last.incarnation, svc.incarnation.clone().into());
    assert_eq!(last.session, svc.session);
}

#[test]
fn journal_and_audit_never_hold_secret_bytes_or_the_receipt() {
    for mode in [CredentialMode::ExplicitFile, CredentialMode::CcsdProxy] {
        let (w, d) = (world(), dir(&format!("secret-{mode:?}")));
        let (mut h, mut a) = (host(&w), auth(&w));
        let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
        let mut r = req(mode, 1);
        if mode == CredentialMode::ExplicitFile {
            r.secret_files = vec!["/host/key.pem".into()];
        }
        let svc = o.start(&r, 1000).unwrap();
        o.stop(&svc).unwrap();
        for e in std::fs::read_dir(&d).unwrap() {
            let text = std::fs::read_to_string(e.unwrap().path()).unwrap();
            assert!(
                !text.contains(SECRET) && !text.contains("receipt"),
                "{text}"
            );
        }
        assert_eq!(
            format!("{:?}", ActivationReceipt(b"x".to_vec())),
            "ActivationReceipt(..)"
        );
    }
}

#[test]
fn a_caller_that_dies_at_every_partial_step_leaves_expiry_and_a_recoverable_record() {
    let mut cases = 0;
    for mode in MODES {
        for step in steps_for(mode) {
            for when in [CrashWhen::Before, CrashWhen::After] {
                let (w, d) = (world(), dir(&format!("crash-{mode:?}-{step:?}-{when:?}")));
                {
                    let (mut h, mut a) = (host(&w), auth(&w));
                    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
                    o.crash_at(step, when);
                    let r = o.start(&req(mode, 1), 1000);
                    assert!(
                        matches!(r, Err(StartError::Crashed { .. })),
                        "{mode:?} {step:?} {when:?}: {r:?}"
                    );
                }
                // Independent expiry: with no recovery at all, no session grants anything after its window.
                w.borrow_mut().now = 1061;
                assert_eq!(
                    w.borrow().active_sessions(),
                    0,
                    "{mode:?} {step:?} {when:?}"
                );
                w.borrow_mut().now = 1000;
                // A new caller recovers from the journal alone.
                let (mut h, mut a) = (host(&w), auth(&w));
                let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
                let rep = o.recover().unwrap();
                assert!(rep.unclean.is_empty() && rep.running.is_empty(), "{rep:?}");
                let w = w.borrow();
                assert_eq!(w.live_incs(), 0, "{mode:?} {step:?} {when:?}");
                assert_eq!(w.active_sessions(), 0);
                assert!(
                    w.reserved.is_empty(),
                    "{mode:?} {step:?} {when:?}: {:?}",
                    w.reserved
                );
                assert!(w.activations <= 1);
                cases += 1;
            }
        }
    }
    assert_eq!(
        cases,
        2 * (steps_for(MODES[0]).len() + steps_for(MODES[1]).len() + steps_for(MODES[2]).len())
    );
}

#[test]
fn an_unknown_activation_outcome_is_torn_down_not_retried_or_reissued() {
    let (w, d) = (world(), dir("unknown"));
    w.borrow_mut().unknown_at = Some("consume");
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    match o.start(&req(CredentialMode::CcsdProxy, 1), 1000) {
        Err(StartError::Failed {
            step, compensation, ..
        }) => {
            assert_eq!(step, StartStep::ConsumeActivation);
            assert!(compensation.clean);
        }
        other => panic!("{other:?}"),
    }
    let w = w.borrow();
    assert_eq!(
        w.log.iter().filter(|l| *l == "consume_activation").count(),
        1
    );
    assert_eq!(w.log.iter().filter(|l| *l == "prepare_session").count(), 1);
    assert_eq!(w.live_incs(), 0);
    assert_eq!(w.active_sessions(), 0);
}

#[test]
fn an_unclean_compensation_retains_the_reservation_until_a_later_recovery_finishes() {
    let (w, d) = (world(), dir("unclean"));
    w.borrow_mut().stop_fails = true;
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    w.borrow_mut().ready = Some(Readiness::Failed);
    match o.start(&req(CredentialMode::CcsdProxy, 1), 1000) {
        Err(StartError::Failed { compensation, .. }) => {
            assert!(!compensation.clean);
            assert_eq!(compensation.session_denied, Some(true));
            assert_eq!(compensation.incarnation_stopped, Some(false));
            assert!(!compensation.reservation_released);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(w.borrow().reserved.len(), 1, "capacity stays held");
    assert_eq!(
        w.borrow().active_sessions(),
        0,
        "authority is cut even when the stop failed"
    );
    let rep = o.recover().unwrap();
    assert_eq!(rep.unclean.len(), 1);
    w.borrow_mut().stop_fails = false;
    let rep = o.recover().unwrap();
    assert_eq!(rep.compensated.len(), 1);
    assert!(w.borrow().reserved.is_empty());
    assert_eq!(w.borrow().live_incs(), 0);
}

#[test]
fn recovery_leaves_a_running_service_for_the_snapshot_reconcile() {
    let (w, d) = (world(), dir("running"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    o.start(&req(CredentialMode::CcsdProxy, 1), 1000).unwrap();
    let rep = o.recover().unwrap();
    assert_eq!(rep.running.len(), 1);
    assert_eq!(w.borrow().live_incs(), 1);
}

// ---- Defeat run -------------------------------------------------------------------------------------------
// The acceptance checks below are the secrecy and expiry criteria. The defeat run shows each one FAILS when the
// rule is broken: proxy silently replaced by a file mount, and renewal that ignores liveness.

fn secrecy_acceptance(w: &W, mode: CredentialMode) -> Result<(), String> {
    if mode == CredentialMode::CcsdProxy && !w.borrow().files_delivered.is_empty() {
        return Err("a credential file was delivered in ccsd-proxy mode".into());
    }
    Ok(())
}
fn expiry_acceptance(w: &W) -> Result<(), String> {
    let w = w.borrow();
    for (id, s) in &w.sessions {
        let inc_alive = s
            .incarnation
            .as_ref()
            .is_some_and(|i| w.incs.get(i).is_some_and(|p| *p != ProcState::Exited));
        if w.session_active(id) && !inc_alive {
            return Err(format!(
                "session {id} grants authority with no live incarnation"
            ));
        }
    }
    Ok(())
}

#[test]
fn defeat_run_proxy_replaced_by_a_file_mount_fails_the_secrecy_acceptance() {
    // Honest host: the acceptance passes.
    let (w, d) = (world(), dir("defeat-ok"));
    let (mut h, mut a) = (host(&w), auth(&w));
    Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap())
        .start(&req(CredentialMode::CcsdProxy, 1), 1000)
        .unwrap();
    secrecy_acceptance(&w, CredentialMode::CcsdProxy).unwrap();
    // A host that silently mounts a file for the proxy request: the acceptance fails.
    let (w, d) = (world(), dir("defeat-file"));
    w.borrow_mut().proxy_as_file = true;
    let (mut h, mut a) = (host(&w), auth(&w));
    Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap())
        .start(&req(CredentialMode::CcsdProxy, 1), 1000)
        .unwrap();
    assert!(secrecy_acceptance(&w, CredentialMode::CcsdProxy).is_err());
    // And the orchestrator itself never chooses that path: a host without proxy support is Unsupported.
    let w = world();
    let mut h = Host {
        w: w.clone(),
        caps: HostCapabilities {
            ccsd_proxy_activation: false,
            file_delivery: true,
        },
    };
    let mut a = auth(&w);
    let d = dir("defeat-nofallback");
    let r = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap())
        .start(&req(CredentialMode::CcsdProxy, 1), 1000);
    assert!(matches!(r, Err(StartError::Unsupported { .. })));
    secrecy_acceptance(&w, CredentialMode::CcsdProxy).unwrap();
}

#[test]
fn defeat_run_renewal_without_liveness_fails_the_expiry_acceptance() {
    // Orchestrated renewal: the incarnation exits, the renewer notices, authority ends.
    let (w, d) = (world(), dir("defeat-renew-ok"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    let mut svc = o.start(&req(CredentialMode::CcsdProxy, 1), 1000).unwrap();
    w.borrow_mut()
        .incs
        .insert(svc.incarnation.clone(), ProcState::Exited);
    w.borrow_mut().now = 1020;
    o.renew(&mut svc, None, 1020);
    expiry_acceptance(&w).unwrap();
    // A naive renewer that renews on a timer with no liveness, for the length of the deployment.
    let (w, d) = (world(), dir("defeat-renew-naive"));
    let (mut h, mut a) = (host(&w), auth(&w));
    let svc = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap())
        .start(&req(CredentialMode::CcsdProxy, 1), 1000)
        .unwrap();
    w.borrow_mut()
        .incs
        .insert(svc.incarnation.clone(), ProcState::Exited);
    for t in [1020u64, 1040, 1060, 1080] {
        w.borrow_mut().now = t;
        let obs = Observation {
            incarnation: svc.incarnation.clone(),
            state: ProcState::Running,
            observed_at: t,
        };
        a.renew(svc.session.as_ref().unwrap(), &obs).unwrap();
    }
    assert!(expiry_acceptance(&w).is_err());
}

#[test]
fn the_recorded_fastenv_v1_server_cannot_serve_any_credential_mode_but_none() {
    let w = world();
    let mut h = Host {
        w: w.clone(),
        caps: HostCapabilities::fastenv_v1_recorded(),
    };
    let mut a = auth(&w);
    let d = dir("v1");
    let mut o = Orchestrator::new(&mut h, &mut a, Journal::open(&d).unwrap());
    assert!(matches!(
        o.start(&req(CredentialMode::CcsdProxy, 1), 1000),
        Err(StartError::Unsupported { .. })
    ));
    assert!(matches!(
        o.start(&req(CredentialMode::ExplicitFile, 1), 1000),
        Err(StartError::Unsupported { .. })
    ));
    assert!(o.start(&req(CredentialMode::None, 1), 1000).is_ok());
}
