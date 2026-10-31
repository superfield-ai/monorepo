//! Tests for the native CI runner against a stateful provider double. Advisory: no real fastenv, container or
//! toolchain image ran (see the design document, "Not observed").

use super::*;
use std::cell::Cell;
use std::sync::Mutex;

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

#[derive(Clone, Copy, PartialEq)]
enum ReceiptMode {
    Good,
    Missing,
    WrongSha,
    WrongEpoch,
    WrongProfile,
    WrongIncarnation,
    Tampered,
    Garbage,
    /// A receipt that binds, with no signature.
    Unsigned,
    /// Signed by a key that is not the enrolled one, under the enrolled key id.
    ForgedSignature,
    /// Signed by the stranger under the stranger's own key id.
    ForeignKeyId,
}

struct Fake {
    state: Mutex<FakeState>,
}

struct FakeState {
    caps: HostCapabilities,
    starts: u32,
    started_mounts: Vec<NativeMount>,
    started_egress: Vec<String>,
    incarnation: Option<String>,
    /// Observations in order. The last one repeats.
    script: Vec<HostObservation>,
    cursor: usize,
    /// Observation returned after a stop.
    after_stop: Option<HostObservation>,
    stopped: bool,
    stops: Vec<(String, String)>,
    receipt: ReceiptMode,
    observe_error: bool,
    start_error: Option<HostError>,
}

fn obs(phase: HostPhase, exit: Option<HostExit>) -> HostObservation {
    HostObservation {
        phase,
        incarnation: Some("inc-1".into()),
        exit,
    }
}

impl Fake {
    fn new(script: Vec<HostObservation>) -> Fake {
        Fake {
            state: Mutex::new(FakeState {
                caps: HostCapabilities {
                    profiles: vec![NATIVE_CI_PROFILE.into()],
                    endpoints: vec!["registry".into(), "evil".into()],
                    mounts: true,
                    storage_limit: true,
                    user_mapping: true,
                    nested: NestedSupport::default(),
                },
                starts: 0,
                started_mounts: Vec::new(),
                started_egress: Vec::new(),
                incarnation: None,
                script,
                cursor: 0,
                after_stop: None,
                stopped: false,
                stops: Vec::new(),
                receipt: ReceiptMode::Good,
                observe_error: false,
                start_error: None,
            }),
        }
    }
    fn exits(code: i32) -> Fake {
        Fake::new(vec![
            obs(HostPhase::Running, None),
            obs(HostPhase::Exited, Some(HostExit::Code(code))),
        ])
    }
    fn with(self, f: impl FnOnce(&mut FakeState)) -> Fake {
        f(&mut self.state.lock().unwrap());
        self
    }
    fn starts(&self) -> u32 {
        self.state.lock().unwrap().starts
    }
}

impl NativeCiHost for Fake {
    fn capabilities(&self) -> Result<HostCapabilities, HostError> {
        Ok(self.state.lock().unwrap().caps.clone())
    }
    fn start(&self, _id: &str, r: &NativeCiRequest) -> Result<String, HostError> {
        let mut s = self.state.lock().unwrap();
        if let Some(e) = s.start_error.clone() {
            return Err(e);
        }
        if let Some(i) = &s.incarnation {
            return Ok(i.clone());
        }
        s.starts += 1;
        s.started_mounts = r.mounts.clone();
        s.started_egress = r.egress.clone();
        s.incarnation = Some("inc-1".into());
        Ok("inc-1".into())
    }
    fn observe(&self, _id: &str) -> Result<HostObservation, HostError> {
        let mut s = self.state.lock().unwrap();
        if s.observe_error {
            return Err(HostError::Unavailable("provider is gone".into()));
        }
        if s.stopped {
            if let Some(o) = s.after_stop.clone() {
                return Ok(o);
            }
        }
        let at = s.cursor.min(s.script.len() - 1);
        s.cursor += 1;
        Ok(s.script[at].clone())
    }
    fn receipt(&self, incarnation: &str) -> Result<Option<Vec<u8>>, HostError> {
        let s = self.state.lock().unwrap();
        let code = match s.script.last().and_then(|o| o.exit) {
            Some(HostExit::Code(c)) => c,
            _ => 0,
        };
        let r = request();
        let mut rc = NativeReceipt::seal(
            &r.sha,
            incarnation,
            &r.profile,
            &r.image_digest,
            r.controller_epoch.get(),
            code,
        );
        match s.receipt {
            ReceiptMode::Good => {}
            ReceiptMode::Missing => return Ok(None),
            ReceiptMode::Garbage => return Ok(Some(b"not json".to_vec())),
            ReceiptMode::WrongSha => {
                rc = NativeReceipt::seal(
                    "othersha",
                    incarnation,
                    &r.profile,
                    &r.image_digest,
                    1,
                    code,
                )
            }
            ReceiptMode::WrongEpoch => {
                rc = NativeReceipt::seal(&r.sha, incarnation, &r.profile, &r.image_digest, 99, code)
            }
            ReceiptMode::WrongProfile => {
                rc = NativeReceipt::seal(
                    &r.sha,
                    incarnation,
                    "native-service",
                    &r.image_digest,
                    1,
                    code,
                )
            }
            ReceiptMode::WrongIncarnation => {
                rc = NativeReceipt::seal(&r.sha, "inc-other", &r.profile, &r.image_digest, 1, code)
            }
            ReceiptMode::Tampered => rc.binding = "0".repeat(64),
            ReceiptMode::Unsigned => return Ok(Some(rc.to_bytes())),
            ReceiptMode::ForgedSignature => {
                return Ok(Some(
                    rc.signed_by(test_keys::KEY_ID, test_keys::stranger_pair())
                        .to_bytes(),
                ))
            }
            ReceiptMode::ForeignKeyId => {
                return Ok(Some(
                    rc.signed_by("stranger", test_keys::stranger_pair())
                        .to_bytes(),
                ))
            }
        }
        Ok(Some(
            rc.signed_by(test_keys::KEY_ID, test_keys::provider_pair())
                .to_bytes(),
        ))
    }
    fn stop(&self, id: &str, incarnation: &str, _grace: u64) -> Result<(), HostError> {
        let mut s = self.state.lock().unwrap();
        s.stops.push((id.into(), incarnation.into()));
        s.stopped = true;
        Ok(())
    }
}

fn request() -> NativeCiRequest {
    NativeCiRequest {
        sha: "abc123".into(),
        grant: NativeGrant {
            principal: "ci-user".into(),
            domain: "monorepo".into(),
        },
        controller_epoch: NonZeroU64::new(1).unwrap(),
        image_digest: DIGEST.into(),
        image_repository: "registry.example/ci".into(),
        command: vec!["cargo".into(), "test".into()],
        env: vec![("HOME".into(), "/scratch".into())],
        profile: NATIVE_CI_PROFILE.into(),
        mounts: vec![
            NativeMount {
                volume: "workspace".into(),
                path: "/workspace".into(),
                read_only: false,
            },
            NativeMount {
                volume: "cargo-cache".into(),
                path: "/cache".into(),
                read_only: true,
            },
        ],
        egress: vec!["registry".into()],
        uid: 1003,
        gid: 1003,
        memory_bytes: 4 << 30,
        storage_bytes: 8 << 30,
        pids: Some(512),
        wall_clock_secs: 5,
        nested_containers: false,
    }
}

fn approval() -> NativeApproval {
    NativeApproval {
        mounts: vec![
            NativeMount {
                volume: "workspace".into(),
                path: "/workspace".into(),
                read_only: false,
            },
            NativeMount {
                volume: "cargo-cache".into(),
                path: "/cache".into(),
                read_only: true,
            },
        ],
        endpoints: vec!["registry".into()],
        provider_key: Some(test_keys::provider_key()),
    }
}

/// Run with a clock that advances one second per pause and a cancel that fires on the `cancel_at`th poll.
fn run_with(host: &Fake, req: &NativeCiRequest, cancel_at: Option<u32>) -> NativeCiOutcome {
    let clock = Cell::new(100u64);
    let polls = Cell::new(0u32);
    let now = || clock.get();
    let pause = || clock.set(clock.get() + 1);
    let cancelled = || {
        polls.set(polls.get() + 1);
        cancel_at.is_some_and(|n| polls.get() >= n)
    };
    run_native_ci_job(
        host,
        req,
        &approval(),
        &RunEnv {
            now_secs: &now,
            pause: &pause,
            cancelled: &cancelled,
        },
    )
}

fn run_approved(host: &Fake, req: &NativeCiRequest, approval: &NativeApproval) -> NativeCiOutcome {
    let clock = Cell::new(100u64);
    let now = || clock.get();
    let pause = || clock.set(clock.get() + 1);
    let cancelled = || false;
    run_native_ci_job(
        host,
        req,
        approval,
        &RunEnv {
            now_secs: &now,
            pause: &pause,
            cancelled: &cancelled,
        },
    )
}

fn run(host: &Fake) -> NativeCiOutcome {
    run_with(host, &request(), None)
}

struct DefeatGuard;
impl DefeatGuard {
    fn set(d: Defeat) -> DefeatGuard {
        DEFEAT.with(|c| c.set(d));
        DefeatGuard
    }
}
impl Drop for DefeatGuard {
    fn drop(&mut self) {
        DEFEAT.with(|c| c.set(Defeat::None));
    }
}

#[test]
fn an_observed_zero_exit_with_a_bound_receipt_is_green_and_names_what_it_observed() {
    let host = Fake::exits(0);
    let out = run(&host);
    let NativeCiOutcome::Passed(e) = &out else {
        panic!("{out:?}")
    };
    assert_eq!(e.sha, "abc123");
    assert_eq!(e.incarnation, "inc-1");
    assert_eq!(e.profile, NATIVE_CI_PROFILE);
    assert_eq!(e.image_digest, DIGEST);
    assert_eq!(e.controller_epoch, 1);
    assert_eq!((e.uid, e.gid, e.exit_code), (1003, 1003, 0));
    assert!(out.is_green());
    assert_eq!(out.conclusion(), StepConclusion::Success);
    let tier = out.tier(&request()).unwrap();
    assert_eq!(tier.record().backend, "fastenv");
    assert_eq!(tier.record().uid, 1003);
    assert_eq!(host.starts(), 1);
}

#[test]
fn a_nonzero_exit_is_failed_with_its_code_and_a_signal_is_killed() {
    let out = run(&Fake::exits(3));
    assert!(
        matches!(&out, NativeCiOutcome::Failed { code: 3, .. }),
        "{out:?}"
    );
    assert_eq!(out.conclusion(), StepConclusion::Failure);
    let sig = Fake::new(vec![obs(HostPhase::Exited, Some(HostExit::Signal(9)))]);
    assert_eq!(run(&sig), NativeCiOutcome::Killed { signal: 9 });
    assert!(!run(&sig).is_green());
}

#[test]
fn a_missing_or_unobserved_exit_is_unknown_never_green() {
    for exit in [None, Some(HostExit::Unobserved)] {
        let host = Fake::new(vec![obs(HostPhase::Exited, exit)]);
        let out = run(&host);
        assert!(matches!(out, NativeCiOutcome::Unknown(_)), "{out:?}");
        assert!(!out.is_green());
        assert_eq!(out.conclusion(), StepConclusion::Failure);
    }
}

/// Defeat run: infer green from a missing exit. With the defeat on, the same provider answer is green. That is
/// the false green the missing-exit test above exists to catch.
#[test]
fn defeat_run_inferring_green_from_a_missing_exit_is_caught() {
    let host = Fake::new(vec![obs(HostPhase::Exited, None)]);
    assert!(!run(&host).is_green(), "the real path must refuse");
    let g = DefeatGuard::set(Defeat::GreenFromMissingExit);
    let falsely = run(&Fake::new(vec![obs(HostPhase::Exited, None)]));
    assert!(
        falsely.is_green(),
        "the defeat must produce the false green the canary exists to catch"
    );
    drop(g);
    assert!(
        !run(&Fake::new(vec![obs(HostPhase::Exited, None)])).is_green(),
        "restoring the rule restores the refusal"
    );
}

#[test]
fn a_receipt_that_does_not_bind_this_job_is_never_green() {
    for mode in [
        ReceiptMode::Missing,
        ReceiptMode::WrongSha,
        ReceiptMode::WrongEpoch,
        ReceiptMode::WrongProfile,
        ReceiptMode::WrongIncarnation,
        ReceiptMode::Tampered,
        ReceiptMode::Garbage,
    ] {
        let out = run(&Fake::exits(0).with(|s| s.receipt = mode));
        assert!(matches!(out, NativeCiOutcome::Unknown(_)), "{out:?}");
    }
    // A failing exit with a bad receipt is not trusted as a failure either.
    let out = run(&Fake::exits(1).with(|s| s.receipt = ReceiptMode::WrongSha));
    assert!(matches!(out, NativeCiOutcome::Unknown(_)), "{out:?}");
}

/// The provider is authenticated, not only the digest bound. A receipt that binds but is unsigned, forged, signed
/// under another key id, or checked with no enrolled key is never green.
#[test]
fn a_receipt_the_enrolled_provider_did_not_sign_is_never_green() {
    for mode in [
        ReceiptMode::Unsigned,
        ReceiptMode::ForgedSignature,
        ReceiptMode::ForeignKeyId,
    ] {
        let out = run(&Fake::exits(0).with(|s| s.receipt = mode));
        assert!(matches!(out, NativeCiOutcome::Unknown(_)), "{out:?}");
        assert!(!out.is_green());
    }
    // A failing exit with a forged receipt is not trusted as a failure either.
    let out = run(&Fake::exits(2).with(|s| s.receipt = ReceiptMode::ForgedSignature));
    assert!(matches!(out, NativeCiOutcome::Unknown(_)), "{out:?}");
    // No enrolled key: nothing can be authenticated.
    let host = Fake::exits(0);
    let mut approval = approval();
    approval.provider_key = None;
    let out = run_approved(&host, &request(), &approval);
    assert!(
        matches!(&out, NativeCiOutcome::Unknown(m) if m.contains("no provider receipt key")),
        "{out:?}"
    );
}

/// Defeat run: accept a receipt with a forged provider signature. With the defeat on, the forged receipt is green,
/// which is the false green the authentication exists to catch.
#[test]
fn defeat_run_accepting_a_forged_provider_signature_is_caught() {
    let forged = || Fake::exits(0).with(|s| s.receipt = ReceiptMode::ForgedSignature);
    assert!(!run(&forged()).is_green(), "the real path must refuse");
    let g = DefeatGuard::set(Defeat::AcceptAnySignature);
    assert!(
        run(&forged()).is_green(),
        "the defeat must produce the false green the canary exists to catch"
    );
    drop(g);
    assert!(
        !run(&forged()).is_green(),
        "restoring the check restores the refusal"
    );
}

#[test]
fn an_exit_code_that_differs_from_the_receipt_is_refused() {
    let r = request();
    let rc = NativeReceipt::seal(&r.sha, "inc-1", &r.profile, &r.image_digest, 1, 0);
    assert!(rc.mismatch(&r, "inc-1", 0).is_none());
    assert!(rc.mismatch(&r, "inc-1", 1).unwrap().contains("exit code"));
    let parsed = NativeReceipt::parse(&rc.to_bytes()).unwrap();
    assert_eq!(parsed, rc);
}

#[test]
fn the_provider_ending_or_losing_the_job_is_interrupted_or_unknown() {
    let failed = Fake::new(vec![
        obs(HostPhase::Running, None),
        obs(HostPhase::Failed, None),
    ]);
    assert!(matches!(run(&failed), NativeCiOutcome::Interrupted(_)));
    let removed = Fake::new(vec![obs(HostPhase::Removed, None)]);
    assert!(matches!(run(&removed), NativeCiOutcome::Interrupted(_)));
    let uncertain = Fake::new(vec![obs(HostPhase::Uncertain, None)]);
    assert!(matches!(run(&uncertain), NativeCiOutcome::Unknown(_)));
    let other = Fake::new(vec![HostObservation {
        phase: HostPhase::Exited,
        incarnation: Some("inc-stale".into()),
        exit: Some(HostExit::Code(0)),
    }]);
    let out = run(&other);
    assert!(matches!(out, NativeCiOutcome::Unknown(_)), "{out:?}");
}

#[test]
fn a_provider_that_dies_mid_run_ends_at_the_deadline_never_green() {
    let host = Fake::exits(0).with(|s| s.observe_error = true);
    let out = run(&host);
    assert_eq!(out, NativeCiOutcome::DeadlineExceeded { stopped: false });
    assert!(!out.is_green());
}

#[test]
fn the_deadline_stops_the_exact_incarnation_and_reports_whether_it_ended() {
    let running = obs(HostPhase::Running, None);
    let host = Fake::new(vec![running.clone()]).with(|s| {
        s.after_stop = Some(obs(HostPhase::Exited, Some(HostExit::Signal(9))));
    });
    // The exit seen while stopping is a fact: the job was killed.
    assert_eq!(run(&host), NativeCiOutcome::Killed { signal: 9 });
    assert_eq!(
        host.state.lock().unwrap().stops,
        vec![(request().job_id(), "inc-1".to_string())]
    );
    // A stop the provider never confirms is not reported as stopped.
    let stuck = Fake::new(vec![running]);
    assert_eq!(
        run(&stuck),
        NativeCiOutcome::DeadlineExceeded { stopped: false }
    );
    assert_eq!(stuck.state.lock().unwrap().stops.len(), 1);
}

#[test]
fn cancel_at_startup_starts_nothing() {
    let host = Fake::exits(0);
    let out = run_with(&host, &request(), Some(1));
    assert_eq!(
        out,
        NativeCiOutcome::Cancelled {
            started: false,
            stopped: true
        }
    );
    assert_eq!(host.starts(), 0);
    assert_eq!(out.conclusion(), StepConclusion::Cancelled);
}

#[test]
fn cancel_mid_run_stops_the_exact_incarnation_and_confirms_it() {
    let host = Fake::new(vec![obs(HostPhase::Running, None)]).with(|s| {
        s.after_stop = Some(obs(HostPhase::Removed, None));
    });
    let out = run_with(&host, &request(), Some(3));
    assert_eq!(
        out,
        NativeCiOutcome::Cancelled {
            started: true,
            stopped: true
        }
    );
    assert_eq!(host.state.lock().unwrap().stops[0].1, "inc-1");
}

#[test]
fn an_exit_observed_before_a_late_cancel_wins() {
    let host = Fake::new(vec![obs(HostPhase::Exited, Some(HostExit::Code(0)))]);
    let out = run_with(&host, &request(), Some(2));
    assert!(out.is_green(), "{out:?}");
    assert!(host.state.lock().unwrap().stops.is_empty());
    // An exit that lands while the stop is in flight is also reported as it happened.
    let racing = Fake::new(vec![obs(HostPhase::Running, None)]).with(|s| {
        s.after_stop = Some(obs(HostPhase::Exited, Some(HostExit::Code(0))));
    });
    let out = run_with(&racing, &request(), Some(2));
    assert!(out.is_green(), "{out:?}");
}

#[test]
fn a_restarted_controller_resends_the_same_request_and_starts_nothing_twice() {
    let host = Fake::exits(0);
    assert!(run(&host).is_green());
    assert!(run(&host).is_green());
    assert_eq!(host.starts(), 1);
    let mut other_epoch = request();
    other_epoch.controller_epoch = NonZeroU64::new(2).unwrap();
    assert_ne!(request().job_id(), other_epoch.job_id());
    let mut other_sha = request();
    other_sha.sha = "def456".into();
    assert_ne!(request().job_id(), other_sha.job_id());
    assert_eq!(request().job_id(), request().job_id());
}

#[test]
fn a_provider_that_may_have_started_the_job_is_unknown_not_retried() {
    let host =
        Fake::exits(0).with(|s| s.start_error = Some(HostError::Unknown("reply lost".into())));
    assert!(matches!(run(&host), NativeCiOutcome::Unknown(_)));
    let host = Fake::exits(0).with(|s| s.start_error = Some(HostError::Unavailable("down".into())));
    let out = run(&host);
    assert!(
        matches!(&out, NativeCiOutcome::Refused { field, .. } if field == "provider"),
        "{out:?}"
    );
}

fn refused_field(req: &NativeCiRequest, host: &Fake) -> String {
    match run_with(host, req, None) {
        NativeCiOutcome::Refused { field, .. } => field,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

type Mutate = Box<dyn Fn(&mut NativeCiRequest)>;

#[test]
fn every_unadmitted_request_is_refused_by_field_before_anything_starts() {
    let cases: Vec<(&str, Mutate)> = vec![
        (
            "nested_containers",
            Box::new(|r| r.nested_containers = true),
        ),
        ("grant", Box::new(|r| r.grant.principal.clear())),
        ("user", Box::new(|r| r.uid = 0)),
        (
            "image",
            Box::new(|r| r.image_digest = "sha256:short".into()),
        ),
        ("command", Box::new(|r| r.command.clear())),
        ("memory", Box::new(|r| r.memory_bytes = 0)),
        ("storage", Box::new(|r| r.storage_bytes = 0)),
        ("wall_clock", Box::new(|r| r.wall_clock_secs = 0)),
        ("profile", Box::new(|r| r.profile = "native-service".into())),
        (
            "mounts",
            Box::new(|r| {
                r.mounts.push(NativeMount {
                    volume: "host-root".into(),
                    path: "/".into(),
                    read_only: false,
                })
            }),
        ),
        // The cache is approved read-only only.
        ("mounts", Box::new(|r| r.mounts[1].read_only = false)),
        (
            "mounts",
            Box::new(|r| r.mounts[0].path = "/workspace/../etc".into()),
        ),
        ("egress", Box::new(|r| r.egress = vec!["evil".into()])),
    ];
    for (field, mutate) in cases {
        let mut r = request();
        mutate(&mut r);
        let host = Fake::exits(0);
        assert_eq!(refused_field(&r, &host), field);
        assert_eq!(host.starts(), 0, "{field}: nothing may start on a refusal");
    }
    // The provider must prove what the request relies on.
    let host = Fake::exits(0).with(|s| s.caps.storage_limit = false);
    assert_eq!(refused_field(&request(), &host), "storage");
    let host = Fake::exits(0).with(|s| s.caps.user_mapping = false);
    assert_eq!(refused_field(&request(), &host), "user");
    let host = Fake::exits(0).with(|s| s.caps.mounts = false);
    assert_eq!(refused_field(&request(), &host), "mounts");
    let host = Fake::exits(0).with(|s| s.caps.endpoints.clear());
    assert_eq!(refused_field(&request(), &host), "egress");
    // A refusal is unsupported: it is never green and records no tier.
    let mut root = request();
    root.uid = 0;
    let out = run_with(&Fake::exits(0), &root, None);
    assert!(out.tier(&root).is_none());
    assert!(!out.is_green());
}

/// Defeat run: relax a required mount and endpoint scope. The access canaries are the host's record of what it
/// was given. With the scope check on, no unapproved mount or endpoint reaches the provider. With it relaxed,
/// both do, and the canary assertions flag the run.
#[test]
fn defeat_run_relaxing_the_mount_and_endpoint_scope_lets_the_access_canaries_through() {
    let mut r = request();
    r.mounts.push(NativeMount {
        volume: "host-root".into(),
        path: "/host".into(),
        read_only: false,
    });
    r.egress = vec!["registry".into(), "evil".into()];

    let guarded = Fake::exits(0);
    assert!(matches!(
        run_with(&guarded, &r, None),
        NativeCiOutcome::Refused { .. }
    ));
    assert!(guarded.state.lock().unwrap().started_mounts.is_empty());
    assert!(guarded.state.lock().unwrap().started_egress.is_empty());

    let _g = DefeatGuard::set(Defeat::RelaxScope);
    let relaxed = Fake::exits(0);
    run_with(&relaxed, &r, None);
    let s = relaxed.state.lock().unwrap();
    assert!(
        s.started_mounts.iter().any(|m| m.volume == "host-root"),
        "the relaxed run must hand the unapproved mount to the provider"
    );
    assert!(
        s.started_egress.iter().any(|e| e == "evil"),
        "the relaxed run must hand the unapproved endpoint to the provider"
    );
}

#[test]
fn the_outcome_maps_onto_the_shared_adapter_vocabulary() {
    let green = run(&Fake::exits(0));
    assert!(matches!(
        green.observation(vec![1]),
        ExecutionObservation::ObservedExit { code: 0, .. }
    ));
    assert!(matches!(
        NativeCiOutcome::Interrupted("x".into()).observation(vec![]),
        ExecutionObservation::Interrupted
    ));
    assert!(matches!(
        NativeCiOutcome::DeadlineExceeded { stopped: true }.observation(vec![]),
        ExecutionObservation::Unknown
    ));
    assert!(matches!(
        NativeCiOutcome::Refused {
            field: "f".into(),
            reason: "r".into()
        }
        .observation(vec![]),
        ExecutionObservation::Refused(_)
    ));
}
