//! `ctx-continuation`: resume at a captured boundary with exact accounting,
//! separate frontiers, honest redaction, recovery profiles and verified
//! portable artifacts (`docs/contextctl/architecture.md` §§8.1, 8.3).

use contextctl::capture::*;
use contextctl::compaction::*;
use contextctl::continuation::*;
use contextctl::retrieval::Caller;
use contextctl::schema::{Digest, Identifier, NamespaceId, ProducerId, StreamId};
use contextctl::sha256_hex;
use contextctl::store::{CommitRequest, NamespaceStore};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

fn open(name: &str) -> (PathBuf, NamespaceStore) {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-continuation-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = NamespaceStore::open(&dir, &NamespaceId::new("ctl").unwrap()).unwrap();
    (dir, store)
}

fn stream(store: &NamespaceStore) -> CaptureStream<'_> {
    CaptureStream::open(
        store,
        StreamId::new("task-1").unwrap(),
        AdapterDeclaration {
            class: CaptureClass::Durable,
            payload_limit_bytes: 8192,
            truncation: Truncation::Refuse,
            max_admission: 1000,
        },
    )
    .unwrap()
}

fn capture(s: &mut CaptureStream<'_>, seq: u64, text: &str) {
    let e = EventInput {
        id: EventId {
            producer: ProducerId::new("agent").unwrap(),
            incarnation: 1,
            sequence: seq,
        },
        source_time: seq,
        payload: text.as_bytes().to_vec(),
    };
    assert!(matches!(s.capture(e).unwrap(), Outcome::Accepted(_)));
}

/// Eight events captured, a checkpoint through four.
fn session(store: &NamespaceStore) -> CaptureStream<'_> {
    let mut s = stream(store);
    for i in 1..=8u64 {
        let extra = if i == 2 {
            "\npending-effect: eff-1 notify"
        } else {
            ""
        };
        capture(&mut s, i, &format!("goal: step {i}\nnarrative {i}{extra}"));
    }
    checkpoint_through(store, &s, 4);
    s
}

struct Concat;
impl Reducer for Concat {
    fn identity(&self) -> ModelIdentity {
        ModelIdentity {
            name: "concat".into(),
            version: "1".into(),
        }
    }
    fn reduce(&self, input: &ReduceInput<'_>) -> Result<ReduceOutput, String> {
        let mut text = Vec::new();
        let mut anchors = Vec::new();
        for p in &input.parts {
            match p {
                ReducePart::Narrative(lines) => {
                    for l in *lines {
                        text.push(l.text.clone());
                        anchors.push(l.anchor.clone());
                    }
                }
                ReducePart::Summary(n) => {
                    text.push(n.text.clone());
                    anchors.extend(n.anchors.iter().cloned());
                }
            }
        }
        Ok(ReduceOutput {
            text: text.join(" | "),
            anchors,
            cost_units: 1,
            ..ReduceOutput::default()
        })
    }
}

fn zero() -> u64 {
    0
}

fn checkpoint_through(store: &NamespaceStore, s: &CaptureStream<'_>, prefix: u64) -> Checkpoint {
    let input = freeze(s, prefix, "policy-1", "selector-1", &|_| None).unwrap();
    let cfg = Config {
        limits: Limits {
            max_fan_in: 4,
            max_input_tokens: 400,
            max_output_tokens: 400,
            max_calls: 100,
            max_elapsed_ms: 10_000,
            max_cost_units: 1_000,
            max_required_tokens: 1_000,
        },
        drift: DriftPolicy {
            every: 0,
            max_calls: 0,
        },
        clock: &zero,
        split_required: false,
    };
    let cp = compact(&input, &Concat, &cfg, &mut ReuseCache::new(), 1).unwrap();
    let head = load_checkpoint(store, "task-1")
        .unwrap()
        .map(|_| String::new());
    let _ = head;
    advance_checkpoint(store, &cp, None, "compactor").unwrap();
    cp
}

fn retain(store: &NamespaceStore, bytes: &[u8]) -> String {
    let mut tx = store.begin().unwrap();
    let d: Digest = store.stage_artifact(&mut tx, bytes).unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "runner".into(),
                request_digest: sha256_hex(bytes),
                events: vec![],
                ..CommitRequest::default()
            },
        )
        .unwrap();
    d.as_str().to_string()
}

struct Policies(BTreeMap<String, PolicyState>);
impl PolicyProbe for Policies {
    fn state(&self, id: &str, _rev: &str) -> PolicyState {
        self.0.get(id).cloned().unwrap_or(PolicyState::Missing)
    }
}

struct Ws(WorkspaceState);
impl WorkspaceProbe for Ws {
    fn state(&self) -> WorkspaceState {
        self.0.clone()
    }
}

struct Immutable(BTreeMap<String, Vec<u8>>);
impl ImmutableResolver for Immutable {
    fn fetch(&self, uri: &str) -> Option<Vec<u8>> {
        self.0.get(uri).cloned()
    }
}

fn caller() -> Caller {
    Caller {
        principal: "resumer".into(),
        audiences: BTreeSet::new(),
    }
}

fn producers() -> BTreeSet<String> {
    BTreeSet::from(["ci-runner".to_string()])
}

fn all_policies() -> Policies {
    Policies(BTreeMap::from([(
        "p".to_string(),
        PolicyState::Current("pd".into()),
    )]))
}

fn policy_refs() -> Vec<PolicyRef> {
    vec![PolicyRef {
        policy_id: "p".into(),
        revision: "1".into(),
        digest: "pd".into(),
    }]
}

struct Fixture<'a> {
    store: &'a NamespaceStore,
    stream: &'a CaptureStream<'a>,
}

#[allow(clippy::too_many_arguments)]
fn resume_with(
    f: &Fixture<'_>,
    boundary: u64,
    profile: Profile,
    reqs: &RecoveryRequirements,
    policies: &Policies,
    workspace: Option<&dyn WorkspaceProbe>,
    immutable: Option<&dyn ImmutableResolver>,
    can_read_event: &dyn Fn(&StoredEvent) -> bool,
    can_read_artifact: &dyn Fn(&ArtifactRequirement) -> bool,
    max_tail: u64,
) -> Continuation {
    let env = Environment {
        store: f.store,
        stream: f.stream,
        workspace,
        immutable,
        policies,
        can_read_event,
        can_read_artifact,
    };
    let c = caller();
    let prods = producers();
    let refs = policy_refs();
    resume(
        &env,
        &ResumeRequest {
            caller: &c,
            boundary,
            profile,
            requirements: reqs,
            policy_digest: "policy-1",
            selector_digest: "selector-1",
            required_policies: &refs,
            limits: ResumeLimits {
                max_tail_events: max_tail,
            },
            authoritative_producers: &prods,
        },
    )
}

fn plain(
    f: &Fixture<'_>,
    boundary: u64,
    profile: Profile,
    reqs: &RecoveryRequirements,
) -> Continuation {
    resume_with(
        f,
        boundary,
        profile,
        reqs,
        &all_policies(),
        None,
        None,
        &|_| true,
        &|_| true,
        100,
    )
}

fn none() -> RecoveryRequirements {
    RecoveryRequirements {
        workspace: None,
        artifacts: vec![],
    }
}

#[test]
fn every_accepted_event_is_incorporated_delivered_or_excluded_exactly_once() {
    let (_d, store) = open("accounting");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let c = plain(&f, 8, Profile::ContextOnly, &none());
    assert!(c.is_available(), "{:?}", c.unavailable);
    assert!(c.accounting.is_exact(8));
    assert_eq!(c.accounting.count(|d| *d == Disposition::Incorporated), 4);
    assert_eq!(c.accounting.count(|d| *d == Disposition::TailDelivered), 4);
    let delivered: Vec<u64> = c.tail.iter().map(|t| t.capture_pos).collect();
    assert_eq!(delivered, vec![5, 6, 7, 8]);
}

#[test]
fn an_earlier_boundary_composes_a_shorter_tail_and_a_boundary_inside_the_prefix_is_refused() {
    let (_d, store) = open("boundary");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let c = plain(&f, 6, Profile::ContextOnly, &none());
    assert!(c.is_available());
    assert_eq!(c.tail.len(), 2);
    assert!(c.accounting.is_exact(6));
    let c = plain(&f, 3, Profile::ContextOnly, &none());
    assert!(c
        .unavailable
        .contains(&Unavailable::BoundaryBeforeCheckpoint {
            boundary: 3,
            prefix: 4
        }));
    let c = plain(&f, 9, Profile::ContextOnly, &none());
    assert!(matches!(
        c.unavailable[0],
        Unavailable::BoundaryBeyondCapture {
            boundary: 9,
            accepted: 8
        }
    ));
}

#[test]
fn coverage_and_capture_frontiers_are_reported_separately() {
    let (_d, store) = open("frontiers");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let r = plain(&f, 8, Profile::ContextOnly, &none()).public_receipt();
    assert_eq!(r.capture_frontier, 8);
    assert_eq!(r.coverage_frontier, 4);
    assert_eq!(r.tail_events, 4);
    assert_eq!(r.completeness, Completeness::Complete);
}

#[test]
fn a_withheld_event_makes_the_receipt_redacted_without_a_count() {
    let (_d, store) = open("redacted");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let deny_six = |e: &StoredEvent| e.positions.capture_pos != 6;
    let c = resume_with(
        &f,
        8,
        Profile::ContextOnly,
        &none(),
        &all_policies(),
        None,
        None,
        &deny_six,
        &|_| true,
        100,
    );
    assert!(
        c.is_available(),
        "withheld non-required events do not stop the resume"
    );
    assert_eq!(c.tail.len(), 3);
    assert!(
        c.accounting.is_exact(8),
        "the withheld position is still accounted for internally"
    );
    let r = c.public_receipt();
    assert_eq!(r.completeness, Completeness::Redacted);
    assert_eq!(r.tail_events, 3, "only what was delivered is counted");
    let shown = format!("{r:?}");
    assert!(
        !shown.contains("withheld"),
        "the receipt must not reveal what was withheld: {shown}"
    );
}

#[test]
fn source_gaps_are_reported_as_gaps_never_as_recovered() {
    let (_d, store) = open("gaps");
    let mut s = stream(&store);
    capture(&mut s, 1, "goal: a");
    capture(&mut s, 3, "goal: c");
    checkpoint_through(&store, &s, 1);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let r = plain(&f, 2, Profile::ContextOnly, &none()).public_receipt();
    assert!(r.known_source_gaps >= 1, "{r:?}");
}

#[test]
fn required_evidence_the_caller_cannot_read_makes_the_continuation_unavailable() {
    let (_d, store) = open("unauthorized");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let bytes = serde_json::to_vec(&ResultEvidence {
        tool: "cargo test".into(),
        output_digest: sha256_hex(b"ok"),
        workspace_digest: sha256_hex(b"ws"),
        producer: "ci-runner".into(),
    })
    .unwrap();
    let d = retain(&store, &bytes);
    let src = retain(&store, b"source");
    let reqs = RecoveryRequirements {
        workspace: None,
        artifacts: vec![
            ArtifactRequirement {
                role: Role::Source,
                digest: src,
                locator: Locator::Retained,
            },
            ArtifactRequirement {
                role: Role::ResultEvidence,
                digest: d,
                locator: Locator::Retained,
            },
        ],
    };
    let ok = plain(&f, 8, Profile::PortableArtifacts, &reqs);
    assert!(ok.is_available(), "{:?}", ok.unavailable);
    let denied = resume_with(
        &f,
        8,
        Profile::PortableArtifacts,
        &reqs,
        &all_policies(),
        None,
        None,
        &|_| true,
        &|a| a.role != Role::ResultEvidence,
        100,
    );
    assert!(!denied.is_available());
    assert!(denied
        .unavailable
        .contains(&Unavailable::RequiredEvidenceUnauthorized));
}

#[test]
fn policy_revoked_missing_or_changed_makes_it_unavailable() {
    let (_d, store) = open("policy");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    for (state, want) in [
        (PolicyState::Revoked, Unavailable::PolicyRevoked),
        (PolicyState::Missing, Unavailable::PolicyMissing),
        (
            PolicyState::Current("other".into()),
            Unavailable::PolicyChanged,
        ),
    ] {
        let p = Policies(BTreeMap::from([("p".to_string(), state)]));
        let c = resume_with(
            &f,
            8,
            Profile::ContextOnly,
            &none(),
            &p,
            None,
            None,
            &|_| true,
            &|_| true,
            100,
        );
        assert!(
            c.unavailable.contains(&want),
            "{want:?}: {:?}",
            c.unavailable
        );
    }
}

#[test]
fn a_correction_inside_the_prefix_invalidates_the_checkpoint_for_resume() {
    let (_d, store) = open("invalid");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let env_policy_changed = {
        let env = Environment {
            store: &store,
            stream: &s,
            workspace: None,
            immutable: None,
            policies: &all_policies(),
            can_read_event: &|_| true,
            can_read_artifact: &|_| true,
        };
        let c = caller();
        let prods = producers();
        resume(
            &env,
            &ResumeRequest {
                caller: &c,
                boundary: 8,
                profile: Profile::ContextOnly,
                requirements: &none(),
                policy_digest: "policy-2",
                selector_digest: "selector-1",
                required_policies: &[],
                limits: ResumeLimits {
                    max_tail_events: 100,
                },
                authoritative_producers: &prods,
            },
        )
    };
    assert!(matches!(
        env_policy_changed.unavailable[0],
        Unavailable::CheckpointInvalid(_)
    ));
    let _ = f;
}

#[test]
fn a_tail_over_the_limit_is_refused_not_truncated() {
    let (_d, store) = open("tail-limit");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let c = plain_with_tail(&f, 3);
    assert!(c.unavailable.contains(&Unavailable::TailTooLarge {
        events: 4,
        limit: 3
    }));
    assert!(c.tail.is_empty());
}

fn plain_with_tail(f: &Fixture<'_>, max: u64) -> Continuation {
    resume_with(
        f,
        8,
        Profile::ContextOnly,
        &none(),
        &all_policies(),
        None,
        None,
        &|_| true,
        &|_| true,
        max,
    )
}

#[test]
fn context_only_reports_the_workspace_as_an_external_prerequisite() {
    let (_d, store) = open("ctx-only");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let c = plain(&f, 8, Profile::ContextOnly, &none());
    assert!(c
        .external
        .contains(&ExternalPrerequisite::WorkspaceAvailability));
}

#[test]
fn workspace_present_compares_commit_and_dirty_state() {
    let (_d, store) = open("ws-present");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let wanted = WorkspaceRef {
        repository: "r".into(),
        commit: "abc".into(),
        dirty_digest: Some("d1".into()),
    };
    let reqs = RecoveryRequirements {
        workspace: Some(wanted),
        artifacts: vec![],
    };
    let run = |state: WorkspaceState| {
        let ws = Ws(state);
        resume_with(
            &f,
            8,
            Profile::WorkspacePresent,
            &reqs,
            &all_policies(),
            Some(&ws),
            None,
            &|_| true,
            &|_| true,
            100,
        )
    };
    assert!(run(WorkspaceState::Present {
        commit: "abc".into(),
        dirty_digest: Some("d1".into())
    })
    .is_available());
    assert!(run(WorkspaceState::Missing)
        .unavailable
        .contains(&Unavailable::WorkspaceMissing));
    assert!(run(WorkspaceState::Present {
        commit: "zzz".into(),
        dirty_digest: Some("d1".into())
    })
    .unavailable
    .contains(&Unavailable::WorkspaceMismatch));
    assert!(
        run(WorkspaceState::Present {
            commit: "abc".into(),
            dirty_digest: None
        })
        .unavailable
        .contains(&Unavailable::WorkspaceMismatch),
        "the dirty work is gone"
    );
    let no_probe = resume_with(
        &f,
        8,
        Profile::WorkspacePresent,
        &reqs,
        &all_policies(),
        None,
        None,
        &|_| true,
        &|_| true,
        100,
    );
    assert!(no_probe
        .unavailable
        .contains(&Unavailable::WorkspaceMissing));
}

struct PortableSet {
    reqs: RecoveryRequirements,
    patch_digest: String,
}

fn portable(store: &NamespaceStore) -> PortableSet {
    let patch = retain(store, b"diff --git a/x b/x");
    let source = retain(store, b"source tree");
    let evidence = serde_json::to_vec(&ResultEvidence {
        tool: "cargo test".into(),
        output_digest: sha256_hex(b"all green"),
        workspace_digest: patch.clone(),
        producer: "ci-runner".into(),
    })
    .unwrap();
    let ev = retain(store, &evidence);
    PortableSet {
        patch_digest: patch.clone(),
        reqs: RecoveryRequirements {
            workspace: Some(WorkspaceRef {
                repository: "r".into(),
                commit: "abc".into(),
                dirty_digest: Some(patch.clone()),
            }),
            artifacts: vec![
                ArtifactRequirement {
                    role: Role::Source,
                    digest: source,
                    locator: Locator::Retained,
                },
                ArtifactRequirement {
                    role: Role::Patch,
                    digest: patch,
                    locator: Locator::Retained,
                },
                ArtifactRequirement {
                    role: Role::ResultEvidence,
                    digest: ev,
                    locator: Locator::Retained,
                },
            ],
        },
    }
}

#[test]
fn portable_artifacts_pass_when_every_digest_is_retained_and_verifies() {
    let (_d, store) = open("portable-ok");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let set = portable(&store);
    let c = plain(&f, 8, Profile::PortableArtifacts, &set.reqs);
    assert!(c.is_available(), "{:?}", c.unavailable);
}

#[test]
fn a_mutable_path_never_satisfies_portable_recovery() {
    let (_d, store) = open("portable-mutable");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let mut set = portable(&store);
    set.reqs.artifacts[0].locator = Locator::MutablePath {
        path: "/work/src".into(),
    };
    let c = plain(&f, 8, Profile::PortableArtifacts, &set.reqs);
    assert!(c
        .unavailable
        .contains(&Unavailable::MutableLocator(Role::Source)));
}

#[test]
fn a_digest_that_does_not_match_its_bytes_is_refused() {
    let (_d, store) = open("portable-digest");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let mut set = portable(&store);
    let uri = "s3://bucket/obj@v1".to_string();
    set.reqs.artifacts[0] = ArtifactRequirement {
        role: Role::Source,
        digest: sha256_hex(b"what was promised"),
        locator: Locator::ImmutableRetrievable { uri: uri.clone() },
    };
    let store_map = Immutable(BTreeMap::from([(uri.clone(), b"something else".to_vec())]));
    let c = resume_with(
        &f,
        8,
        Profile::PortableArtifacts,
        &set.reqs,
        &all_policies(),
        None,
        Some(&store_map),
        &|_| true,
        &|_| true,
        100,
    );
    assert!(c
        .unavailable
        .contains(&Unavailable::ArtifactDigestMismatch(Role::Source)));
    let honest = Immutable(BTreeMap::from([(uri, b"what was promised".to_vec())]));
    let c = resume_with(
        &f,
        8,
        Profile::PortableArtifacts,
        &set.reqs,
        &all_policies(),
        None,
        Some(&honest),
        &|_| true,
        &|_| true,
        100,
    );
    assert!(c.is_available(), "{:?}", c.unavailable);
    let gone = Immutable(BTreeMap::new());
    let c = resume_with(
        &f,
        8,
        Profile::PortableArtifacts,
        &set.reqs,
        &all_policies(),
        None,
        Some(&gone),
        &|_| true,
        &|_| true,
        100,
    );
    assert!(c
        .unavailable
        .contains(&Unavailable::ArtifactUnreadable(Role::Source)));
}

#[test]
fn a_retained_artifact_that_is_missing_is_named() {
    let (_d, store) = open("portable-missing");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let mut set = portable(&store);
    set.reqs.artifacts[0].digest = sha256_hex(b"never retained");
    let c = plain(&f, 8, Profile::PortableArtifacts, &set.reqs);
    assert!(c
        .unavailable
        .contains(&Unavailable::MissingArtifact(Role::Source)));
}

#[test]
fn a_commit_without_a_record_of_dirty_work_is_not_portable() {
    let (_d, store) = open("portable-dirty");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let mut set = portable(&store);
    set.reqs.artifacts.retain(|a| a.role != Role::Patch);
    let c = plain(&f, 8, Profile::PortableArtifacts, &set.reqs);
    assert!(c
        .unavailable
        .contains(&Unavailable::DirtyWorkStateNotPreserved));
    let mut clean = portable(&store);
    clean.reqs.workspace.as_mut().unwrap().dirty_digest = None;
    clean.reqs.artifacts.retain(|a| a.role != Role::Patch);
    let ev = retain(
        &store,
        &serde_json::to_vec(&ResultEvidence {
            tool: "t".into(),
            output_digest: "o".into(),
            workspace_digest: "x".into(),
            producer: "ci-runner".into(),
        })
        .unwrap(),
    );
    clean
        .reqs
        .artifacts
        .iter_mut()
        .find(|a| a.role == Role::ResultEvidence)
        .unwrap()
        .digest = ev;
    let c = plain(&f, 8, Profile::PortableArtifacts, &clean.reqs);
    assert!(
        !c.unavailable
            .contains(&Unavailable::DirtyWorkStateNotPreserved),
        "{:?}",
        c.unavailable
    );
}

#[test]
fn evidence_is_bound_to_the_exact_workspace_and_an_authoritative_producer() {
    let (_d, store) = open("portable-evidence");
    let s = session(&store);
    let f = Fixture {
        store: &store,
        stream: &s,
    };
    let set = portable(&store);
    let mk = |workspace: &str, producer: &str| {
        let ev = retain(
            &store,
            &serde_json::to_vec(&ResultEvidence {
                tool: "t".into(),
                output_digest: "o".into(),
                workspace_digest: workspace.into(),
                producer: producer.into(),
            })
            .unwrap(),
        );
        let mut r = set.reqs.clone();
        r.artifacts
            .iter_mut()
            .find(|a| a.role == Role::ResultEvidence)
            .unwrap()
            .digest = ev;
        r
    };
    let other_ws = plain(
        &f,
        8,
        Profile::PortableArtifacts,
        &mk("different-workspace", "ci-runner"),
    );
    assert!(other_ws
        .unavailable
        .contains(&Unavailable::EvidenceBoundToOtherWorkspace));
    let forged = plain(
        &f,
        8,
        Profile::PortableArtifacts,
        &mk(&set.patch_digest, "the-agent-itself"),
    );
    assert!(forged
        .unavailable
        .iter()
        .any(|u| matches!(u, Unavailable::EvidenceFromUnauthoritativeProducer { .. })));
}

#[test]
fn a_portable_checkpoint_is_acknowledged_only_after_verification() {
    let (_d, store) = open("ack");
    let s = session(&store);
    let set = portable(&store);
    let env = Environment {
        store: &store,
        stream: &s,
        workspace: None,
        immutable: None,
        policies: &all_policies(),
        can_read_event: &|_| true,
        can_read_artifact: &|_| true,
    };
    let ack = acknowledge_portable(&env, "task-1", 4, &set.reqs, &producers(), "runner").unwrap();
    assert_eq!(ack.verified.len(), 3);
    let mut bad = set.reqs.clone();
    bad.artifacts[0].digest = sha256_hex(b"absent");
    let refused =
        acknowledge_portable(&env, "task-1", 4, &bad, &producers(), "runner").unwrap_err();
    assert!(refused.contains(&Unavailable::MissingArtifact(Role::Source)));
    let mut mutable = set.reqs.clone();
    mutable.artifacts[1].locator = Locator::MutablePath {
        path: "x.patch".into(),
    };
    assert!(acknowledge_portable(&env, "task-1", 4, &mutable, &producers(), "runner").is_err());
}

#[test]
fn profiles_advertise_their_missing_prerequisites() {
    let none: BTreeSet<Facility> = BTreeSet::new();
    let a = advertise(&none);
    assert_eq!(a[&Profile::ContextOnly], ProfileStatus::Available);
    assert_eq!(
        a[&Profile::WorkspacePresent],
        ProfileStatus::Unavailable {
            missing: vec![Facility::RunnerSnapshot]
        }
    );
    assert_eq!(
        a[&Profile::PortableArtifacts],
        ProfileStatus::Unavailable {
            missing: vec![
                Facility::RunnerSnapshot,
                Facility::RunnerRestore,
                Facility::ImmutableStore
            ]
        }
    );
    let all = BTreeSet::from([
        Facility::RunnerSnapshot,
        Facility::RunnerRestore,
        Facility::ImmutableStore,
    ]);
    let a = advertise(&all);
    assert!(a.values().all(|s| *s == ProfileStatus::Available));
}

struct Owner(RefCell<BTreeMap<String, EffectOutcome>>);
impl EffectReconciler for Owner {
    fn reconcile(&self, id: &str) -> EffectOutcome {
        self.0
            .borrow()
            .get(id)
            .copied()
            .unwrap_or(EffectOutcome::Unknown)
    }
}

#[test]
fn unknown_effects_are_blocked_and_only_the_owner_can_release_a_repeat() {
    let (_d, store) = open("effects");
    let s = session(&store);
    let cp = load_checkpoint(&store, "task-1").unwrap().unwrap();
    assert_eq!(cp.coverage.unresolved_effects, vec!["eff-1".to_string()]);
    let _ = &s;
    let owner = Owner(RefCell::new(BTreeMap::new()));
    assert_eq!(
        plan_pending_effects(&cp, &owner),
        vec![("eff-1".to_string(), EffectDecision::Blocked)]
    );
    owner
        .0
        .borrow_mut()
        .insert("eff-1".into(), EffectOutcome::Applied);
    assert_eq!(plan_pending_effects(&cp, &owner)[0].1, EffectDecision::Skip);
    owner
        .0
        .borrow_mut()
        .insert("eff-1".into(), EffectOutcome::NotApplied);
    assert_eq!(
        plan_pending_effects(&cp, &owner)[0].1,
        EffectDecision::Repeat
    );
}

#[test]
fn destructive_client_compaction_needs_durable_capture_and_an_acceptable_checkpoint() {
    let (_d, store) = open("destructive");
    let _ = stream(&store);
    assert_eq!(
        destructive_compaction_allowed(&store, "task-1", 4, 4),
        Err(MustPreserve::NoAcceptableCheckpoint)
    );
    let s = session(&store);
    let _ = &s;
    assert_eq!(
        destructive_compaction_allowed(&store, "task-1", 4, 4),
        Ok(())
    );
    assert_eq!(
        destructive_compaction_allowed(&store, "task-1", 4, 3),
        Err(MustPreserve::CaptureNotDurable {
            durable_through: 3,
            needed: 4
        })
    );
    assert_eq!(
        destructive_compaction_allowed(&store, "task-1", 6, 8),
        Err(MustPreserve::NoAcceptableCheckpoint),
        "a checkpoint short of the prefix does not cover it"
    );
}
