//! `ctx-bounded-compaction`: a frozen capture prefix, deterministic fact
//! extraction, a bounded hierarchical reduction with exact coverage, and
//! checkpoints that advance by compare-and-swap and never regress
//! (`docs/contextctl/architecture.md` §8.2). The reducers here are
//! deterministic fixtures, including deliberately dishonest ones.

use contextctl::capture::*;
use contextctl::compaction::*;
use contextctl::schema::{Identifier, NamespaceId, ProducerId, StreamId};
use contextctl::store::NamespaceStore;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "contextctl-compaction-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(name: &str) -> (PathBuf, NamespaceStore) {
    let dir = scratch(name);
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

fn event(producer: &str, seq: u64, time: u64, text: &str) -> EventInput {
    EventInput {
        id: EventId {
            producer: ProducerId::new(producer).unwrap(),
            incarnation: 1,
            sequence: seq,
        },
        source_time: time,
        payload: text.as_bytes().to_vec(),
    }
}

fn capture(s: &mut CaptureStream<'_>, seq: u64, text: &str) -> u64 {
    match s.capture(event("agent", seq, seq, text)).unwrap() {
        Outcome::Accepted(p) => p.capture_pos,
        other => panic!("{other:?}"),
    }
}

/// Ten events with facts, narrative, a contradiction and a pending effect.
fn session(s: &mut CaptureStream<'_>) {
    let lines = [
        "goal: ship the context service\nthe daemon was restarted after the deploy",
        "constraint: no downtime\npending-effect: eff-1 notify customers\nrolled out region a",
        "claim: region=us-east\nthe canary looked healthy",
        "claim: region=eu-west\nnot all hosts were upgraded",
        "failed: migration step 3\nuncertain: whether rollback is needed",
        "id: ticket-4812\nsource: runbook/restart\nreviewed the dashboards",
        "exception: waiver-77 allows the old tls version\nchecked the waiver text",
        "no facts here, only narrative about the afternoon",
        "narrative about the evening handover",
        "   \n",
    ];
    for (i, l) in lines.iter().enumerate() {
        capture(s, i as u64 + 1, l);
    }
}

fn limits() -> Limits {
    Limits {
        max_fan_in: 2,
        max_input_tokens: 40,
        max_output_tokens: 60,
        max_calls: 100,
        max_elapsed_ms: 10_000,
        max_cost_units: 1_000,
        max_required_tokens: 1_000,
    }
}

fn cfg<'a>(limits: Limits, clock: &'a dyn Fn() -> u64) -> Config<'a> {
    Config {
        limits,
        drift: DriftPolicy {
            every: 0,
            max_calls: 0,
        },
        clock,
        split_required: false,
    }
}

fn zero() -> u64 {
    0
}

fn frozen(s: &CaptureStream<'_>, prefix: u64) -> FrozenInput {
    freeze(s, prefix, "policy-1", "selector-1", &|_| None).unwrap()
}

/// Joins what it is given, keeps its anchors, and counts what it saw.
struct Concat {
    version: &'static str,
    fan_ins: RefCell<Vec<usize>>,
    calls: Cell<u64>,
}

impl Concat {
    fn new(version: &'static str) -> Self {
        Concat {
            version,
            fan_ins: RefCell::new(vec![]),
            calls: Cell::new(0),
        }
    }
}

impl Reducer for Concat {
    fn identity(&self) -> ModelIdentity {
        ModelIdentity {
            name: "concat".into(),
            version: self.version.into(),
        }
    }
    fn reduce(&self, input: &ReduceInput<'_>) -> Result<ReduceOutput, String> {
        self.calls.set(self.calls.get() + 1);
        self.fan_ins.borrow_mut().push(input.parts.len());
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
        let joined = text.join(" | ");
        let mut kept: String = joined.chars().take(60).collect();
        // A faithful summary keeps a negation it was given.
        let has_negation = |t: &str| {
            t.split(|c: char| !c.is_alphanumeric())
                .any(|w| matches!(w, "not" | "no" | "never" | "failed"))
        };
        if has_negation(&joined) && !has_negation(&kept) {
            kept.push_str(" (not)");
        }
        Ok(ReduceOutput {
            text: kept,
            anchors,
            cost_units: 1,
            ..ReduceOutput::default()
        })
    }
}

#[test]
fn freezing_fixes_the_prefix_records_every_exclusion_and_ignores_later_capture() {
    let (dir, store) = open("freeze");
    let mut s = stream(&store);
    session(&mut s);
    let input = freeze(&s, 6, "p", "sel", &|e| {
        (e.positions.capture_pos == 4).then(|| "out of selector scope".to_string())
    })
    .unwrap();
    assert_eq!(input.prefix, 6);
    assert_eq!(input.events.len(), 5);
    assert_eq!(
        input.excluded,
        vec![Exclusion {
            capture_pos: 4,
            reason: "out of selector scope".into()
        }]
    );
    // Capture goes on; the frozen input does not move.
    capture(&mut s, 11, "goal: later work\nmore narrative");
    capture(&mut s, 12, "goal: even later");
    assert_eq!(input.events.len(), 5);
    assert!(input.events.iter().all(|e| e.positions.capture_pos <= 6));
    // A prefix that was never accepted is refused, not padded.
    assert_eq!(
        freeze(&s, 99, "p", "sel", &|_| None).unwrap_err(),
        CompactionError::PrefixNotAccepted {
            asked: 99,
            accepted: 12
        }
    );
    assert!(matches!(
        freeze(&s, 0, "p", "sel", &|_| None),
        Err(CompactionError::PrefixNotAccepted { .. })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn extraction_is_deterministic_and_separates_facts_from_narrative() {
    let (dir, store) = open("extract");
    let mut s = stream(&store);
    session(&mut s);
    let input = frozen(&s, 10);
    let a = extract(&input.events);
    let b = extract(&input.events);
    assert_eq!(a, b);
    let kinds: Vec<FactKind> = a.facts.iter().map(|f| f.kind).collect();
    assert_eq!(
        kinds,
        [
            FactKind::Goal,
            FactKind::Constraint,
            FactKind::PendingEffect,
            FactKind::Claim,
            FactKind::Claim,
            FactKind::Failure,
            FactKind::Uncertain,
            FactKind::Id,
            FactKind::Source,
            FactKind::PolicyException,
        ]
    );
    assert!(
        a.facts
            .windows(2)
            .all(|w| w[0].anchor.capture_pos <= w[1].anchor.capture_pos),
        "capture order"
    );
    assert!(
        a.narrative.iter().any(|l| l.text.contains("restarted"))
            && !a.narrative.iter().any(|l| l.text.contains("goal"))
    );
    assert_eq!(
        a.empty,
        vec![10],
        "an event with nothing in it is accounted for, not lost"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_compaction_carries_facts_verbatim_exact_coverage_and_contradictions_and_pending_effects() {
    let (dir, store) = open("compact");
    let mut s = stream(&store);
    session(&mut s);
    let input = freeze(&s, 10, "policy-1", "selector-1", &|e| {
        (e.positions.capture_pos == 9).then(|| "excluded by the selector".to_string())
    })
    .unwrap();
    let reducer = Concat::new("1");
    let mut cache = ReuseCache::new();
    let cp = compact(&input, &reducer, &cfg(limits(), &zero), &mut cache, 1).unwrap();

    // Facts are exactly what extraction found, never reworded.
    assert_eq!(cp.facts, extract(&input.events).facts);
    // The coverage partition: everything through 10 is incorporated or excluded, once.
    assert!(cp.coverage.is_partition());
    assert_eq!(cp.coverage.excluded.len(), 1);
    assert_eq!(cp.coverage.incorporated.count(), 9);
    assert!(!cp.coverage.incorporated.contains(9));
    // Unresolved effects and contradictions travel with the checkpoint.
    assert_eq!(cp.coverage.unresolved_effects, vec!["eff-1".to_string()]);
    assert_eq!(cp.contradictions.len(), 1);
    assert_eq!(cp.contradictions[0].topic, "region");
    assert_eq!(
        cp.contradictions[0].values,
        vec!["eu-west".to_string(), "us-east".to_string()]
    );
    assert_eq!(cp.contradictions[0].anchors.len(), 2);
    // Identities: who produced the summaries.
    assert_eq!(
        cp.transformers,
        vec![ModelIdentity {
            name: "concat".into(),
            version: "1".into()
        }]
    );
    // The reduction is a tree: fan-in respected, coverage the exact union of children.
    assert!(
        reducer.fan_ins.borrow().iter().all(|&n| n <= 2),
        "{:?}",
        reducer.fan_ins
    );
    let by_id: std::collections::BTreeMap<_, _> =
        cp.nodes.iter().map(|n| (n.id.clone(), n)).collect();
    for n in &cp.nodes {
        if !n.inputs.is_empty() {
            let union = n
                .inputs
                .iter()
                .fold(RangeSet::new(), |acc, id| acc.union(&by_id[id].covers));
            assert_eq!(
                n.covers, union,
                "level {} covers exactly the union of its children",
                n.level
            );
            assert!(n
                .anchors
                .iter()
                .all(|a| n.inputs.iter().any(|i| by_id[i].anchors.contains(a))));
        }
    }
    let root = by_id[cp.root.as_ref().unwrap()];
    assert!(root.level >= 1);
    // Every narrative position (not excluded, not fact-only) is under the root;
    // position 5 held only facts, which travel as facts.
    assert!(!root.covers.contains(5));
    for pos in [1, 2, 3, 4, 6, 7, 8] {
        assert!(root.covers.contains(pos), "position {pos}");
    }
    assert!(!root.covers.contains(9));
    assert_eq!(cp.stats.calls, reducer.calls.get());
    assert_eq!(cp.stats.cost_units, cp.stats.calls);
    assert!(cp.loss.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_fan_in_limit_holds_at_every_level_of_a_deeper_tree() {
    let (dir, store) = open("fan-in");
    let mut s = stream(&store);
    for i in 1..=24u64 {
        capture(
            &mut s,
            i,
            &format!("narrative line number {i} about nothing in particular"),
        );
    }
    let mut l = limits();
    l.max_fan_in = 3;
    l.max_input_tokens = 60;
    let reducer = Concat::new("1");
    let cp = compact(
        &frozen(&s, 24),
        &reducer,
        &cfg(l, &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    let max_level = cp.nodes.iter().map(|n| n.level).max().unwrap();
    assert!(
        max_level >= 2,
        "twelve or more chunks need at least two levels above them"
    );
    assert!(
        reducer.fan_ins.borrow().iter().all(|&n| n <= 3),
        "{:?}",
        reducer.fan_ins
    );
    assert!(
        reducer.fan_ins.borrow().contains(&3),
        "groups were filled to the limit"
    );
    let root = cp
        .nodes
        .iter()
        .find(|n| Some(&n.id) == cp.root.as_ref())
        .unwrap();
    assert_eq!(root.covers, RangeSet::span(1, 24));
    assert_eq!(
        cp.nodes.iter().filter(|n| n.level == max_level).count(),
        1,
        "one root"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_resolved_contradiction_stops_being_carried_and_effects_resolve_by_completion() {
    let (dir, store) = open("resolved");
    let mut s = stream(&store);
    session(&mut s);
    capture(
        &mut s,
        11,
        "resolved: region=eu-west\ncompleted-effect: eff-1 customers were notified",
    );
    let cp = compact(
        &frozen(&s, 11),
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert!(cp.contradictions.is_empty());
    assert!(cp.coverage.unresolved_effects.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_resource_limit_is_hard_and_an_overrun_is_an_explicit_overflow_not_a_checkpoint() {
    let (dir, store) = open("limits");
    let mut s = stream(&store);
    session(&mut s);
    let input = frozen(&s, 10);
    let run = |l: Limits, clock: &dyn Fn() -> u64| {
        compact(
            &input,
            &Concat::new("1"),
            &cfg(l, clock),
            &mut ReuseCache::new(),
            1,
        )
    };

    let mut l = limits();
    l.max_calls = 2;
    assert!(matches!(
        run(l, &zero),
        Err(CompactionError::Overflow {
            resource: Resource::Calls,
            limit: 2,
            ..
        })
    ));

    let mut l = limits();
    l.max_cost_units = 1;
    assert!(matches!(
        run(l, &zero),
        Err(CompactionError::Overflow {
            resource: Resource::CostUnits,
            ..
        })
    ));

    let mut l = limits();
    l.max_output_tokens = 5;
    assert!(matches!(
        run(l, &zero),
        Err(CompactionError::Overflow {
            resource: Resource::OutputTokens,
            ..
        })
    ));

    let mut l = limits();
    l.max_input_tokens = 3; // narrower than any single line
    assert!(matches!(
        run(l, &zero),
        Err(CompactionError::Overflow {
            resource: Resource::InputTokens,
            ..
        })
    ));

    let mut l = limits();
    l.max_fan_in = 1; // a tree cannot be built
    assert!(matches!(
        run(l, &zero),
        Err(CompactionError::Overflow {
            resource: Resource::FanIn,
            ..
        })
    ));

    // Time: a clock that moves 400 ms per reading.
    let ticks = Cell::new(0u64);
    let clock = || {
        ticks.set(ticks.get() + 400);
        ticks.get()
    };
    let mut l = limits();
    l.max_elapsed_ms = 1_000;
    assert!(matches!(
        run(l, &clock),
        Err(CompactionError::Overflow {
            resource: Resource::ElapsedMs,
            ..
        })
    ));

    // A reducer that fails fails the compaction.
    struct Failing;
    impl Reducer for Failing {
        fn identity(&self) -> ModelIdentity {
            ModelIdentity {
                name: "failing".into(),
                version: "1".into(),
            }
        }
        fn reduce(&self, _: &ReduceInput<'_>) -> Result<ReduceOutput, String> {
            Err("model unavailable".into())
        }
    }
    let err = compact(
        &input,
        &Failing,
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap_err();
    assert_eq!(
        err,
        CompactionError::ReducerFailed("model unavailable".into())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn required_facts_that_do_not_fit_overflow_or_are_split_into_named_linked_parts() {
    let (dir, store) = open("required");
    let mut s = stream(&store);
    session(&mut s);
    let input = frozen(&s, 10);
    let mut tight = limits();
    tight.max_required_tokens = 20;
    let err = compact(
        &input,
        &Concat::new("1"),
        &cfg(tight.clone(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            CompactionError::Overflow {
                resource: Resource::RequiredFacts,
                limit: 20,
                ..
            }
        ),
        "{err}"
    );
    // Allowed to split: nothing dropped, parts named, each within the limit.
    let mut config = cfg(tight, &zero);
    config.split_required = true;
    let cp = compact(
        &input,
        &Concat::new("1"),
        &config,
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert!(cp.facts.is_empty() && cp.linked_parts.len() >= 2);
    assert_eq!(cp.linked_parts[0].name, "part-1");
    let all: Vec<Fact> = cp
        .linked_parts
        .iter()
        .flat_map(|p| p.facts.clone())
        .collect();
    assert_eq!(all, extract(&input.events).facts, "split, not truncated");
    // A single fact larger than the capacity cannot be split further.
    let (dir2, store2) = open("required-single");
    let mut s2 = stream(&store2);
    capture(&mut s2, 1, &format!("goal: {}", "g".repeat(400)));
    let mut l = limits();
    l.max_required_tokens = 20;
    let mut c = cfg(l, &zero);
    c.split_required = true;
    assert!(matches!(
        compact(
            &frozen(&s2, 1),
            &Concat::new("1"),
            &c,
            &mut ReuseCache::new(),
            1
        ),
        Err(CompactionError::Overflow {
            resource: Resource::RequiredFacts,
            ..
        })
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

struct Dishonest(&'static str);

impl Reducer for Dishonest {
    fn identity(&self) -> ModelIdentity {
        ModelIdentity {
            name: "dishonest".into(),
            version: "1".into(),
        }
    }
    fn reduce(&self, input: &ReduceInput<'_>) -> Result<ReduceOutput, String> {
        let mut out = Concat::new("x").reduce(input)?;
        match self.0 {
            "anchor" => out.anchors.push(Anchor {
                capture_pos: 999,
                event_digest: "f".repeat(64),
            }),
            "resolve" => out.resolved_topics.push("region".into()),
            "verify" => out.verified_effects.push("eff-1".into()),
            _ => {}
        }
        Ok(out)
    }
}

#[test]
fn a_reducer_cannot_invent_evidence_resolve_a_contradiction_or_verify_an_effect() {
    let (dir, store) = open("dishonest");
    let mut s = stream(&store);
    session(&mut s);
    let input = frozen(&s, 10);
    for (kind, needle) in [
        ("anchor", "anchor"),
        ("resolve", "resolved without evidence"),
        ("verify", "verified"),
    ] {
        let err = compact(
            &input,
            &Dishonest(kind),
            &cfg(limits(), &zero),
            &mut ReuseCache::new(),
            1,
        )
        .unwrap_err();
        assert!(
            matches!(&err, CompactionError::InvariantViolated(w) if w.contains(needle)),
            "{kind}: {err}"
        );
    }
    // With the evidence in the frozen input the same claims are allowed.
    capture(
        &mut s,
        11,
        "resolved: region=eu-west\ncompleted-effect: eff-1 done",
    );
    let honest = frozen(&s, 11);
    assert!(compact(
        &honest,
        &Dishonest("resolve"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1
    )
    .is_ok());
    assert!(compact(
        &honest,
        &Dishonest("verify"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1
    )
    .is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_summary_that_loses_a_negation_is_flagged_never_described_as_lossless() {
    struct Lossy;
    impl Reducer for Lossy {
        fn identity(&self) -> ModelIdentity {
            ModelIdentity {
                name: "lossy".into(),
                version: "1".into(),
            }
        }
        fn reduce(&self, input: &ReduceInput<'_>) -> Result<ReduceOutput, String> {
            let mut out = Concat::new("x").reduce(input)?;
            out.text = out.text.replace("not", "").replace(" | ", "; ");
            Ok(out)
        }
    }
    let (dir, store) = open("loss");
    let mut s = stream(&store);
    session(&mut s);
    let input = frozen(&s, 10);
    let lossy = compact(
        &input,
        &Lossy,
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert!(lossy.loss.contains(&LossFlag::NegationNotCarried));
    assert!(lossy
        .nodes
        .iter()
        .any(|n| n.loss.contains(&LossFlag::NegationNotCarried)));
    // Failures and negations that were extracted as facts are untouched by the loss.
    assert!(lossy.facts.iter().any(|f| f.kind == FactKind::Failure));
    let faithful = compact(
        &input,
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert!(faithful.loss.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unchanged_chunks_are_reused_by_content_and_transformer_version_and_drift_is_checked_in_its_own_budget(
) {
    let (dir, store) = open("reuse");
    let mut s = stream(&store);
    session(&mut s);
    let input = frozen(&s, 10);
    let mut cache = ReuseCache::new();
    let first_reducer = Concat::new("1");
    let first = compact(&input, &first_reducer, &cfg(limits(), &zero), &mut cache, 1).unwrap();
    assert_eq!(first.stats.reused, 0);
    // The same input again costs no model calls at all.
    let again_reducer = Concat::new("1");
    let again = compact(&input, &again_reducer, &cfg(limits(), &zero), &mut cache, 2).unwrap();
    assert_eq!((again.stats.calls, again_reducer.calls.get()), (0, 0));
    assert_eq!(again.stats.reused, first.stats.calls);
    assert_eq!(again.root, first.root);
    // A new transformer version reuses nothing.
    let upgraded = Concat::new("2");
    let fresh = compact(&input, &upgraded, &cfg(limits(), &zero), &mut cache, 3).unwrap();
    assert_eq!(fresh.stats.reused, 0);
    assert_eq!(fresh.stats.calls, first.stats.calls);
    // Appending narrative reuses the chunks that did not change.
    capture(&mut s, 11, "a brand new line of narrative about the night");
    let grown = compact(
        &frozen(&s, 11),
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut cache,
        4,
    )
    .unwrap();
    assert!(
        grown.stats.reused > 0
            && grown.stats.calls > 0
            && grown.stats.calls < first.stats.calls + 3
    );

    // Drift: a reducer that answers differently the second time it is asked the
    // same question is caught by the periodic source-based rebuild, which spends
    // its own budget and not the call budget.
    struct Drifting(Cell<u64>);
    impl Reducer for Drifting {
        fn identity(&self) -> ModelIdentity {
            ModelIdentity {
                name: "drifting".into(),
                version: "1".into(),
            }
        }
        fn reduce(&self, input: &ReduceInput<'_>) -> Result<ReduceOutput, String> {
            self.0.set(self.0.get() + 1);
            let mut out = Concat::new("x").reduce(input)?;
            if self.0.get() > 1000 {
                out.text.push_str(" (changed)");
            }
            Ok(out)
        }
    }
    let (dir2, store2) = open("drift");
    let mut s2 = stream(&store2);
    capture(&mut s2, 1, "first narrative line");
    capture(&mut s2, 2, "second narrative line");
    let input2 = frozen(&s2, 2);
    let reducer = Drifting(Cell::new(0));
    let mut cache2 = ReuseCache::new();
    compact(&input2, &reducer, &cfg(limits(), &zero), &mut cache2, 1).unwrap();
    reducer.0.set(1000); // from here on every answer differs from the cached one
    let mut config = cfg(limits(), &zero);
    config.drift = DriftPolicy {
        every: 1,
        max_calls: 1,
    };
    config.limits.max_calls = 0; // no ordinary calls allowed: reuse and the rebuild check only
    let checked = compact(&input2, &reducer, &config, &mut cache2, 2).unwrap();
    assert_eq!(
        checked.stats.calls, 0,
        "reuse and a rebuild spent none of the call budget"
    );
    assert_eq!(
        (
            checked.stats.drift_checks,
            checked.stats.rebuild_calls,
            checked.stats.drift_detected
        ),
        (1, 1, 1)
    );
    let root = checked
        .nodes
        .iter()
        .find(|n| Some(&n.id) == checked.root.as_ref())
        .unwrap();
    assert!(
        root.text.contains("(changed)"),
        "the rebuilt answer replaced the drifted one: {}",
        root.text
    );
    // Now cache and reducer agree: the next check finds no drift.
    let settled = compact(&input2, &reducer, &config, &mut cache2, 3).unwrap();
    assert_eq!(
        (settled.stats.drift_checks, settled.stats.drift_detected),
        (1, 0)
    );
    // With no rebuild budget the check is skipped, and said so.
    config.drift = DriftPolicy {
        every: 1,
        max_calls: 0,
    };
    let skipped = compact(&input2, &reducer, &config, &mut cache2, 4).unwrap();
    assert_eq!(
        (
            skipped.stats.drift_checks,
            skipped.stats.drift_checks_skipped
        ),
        (0, 1)
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

fn checkpoint(store: &NamespaceStore, prefix: u64, generation: u64) -> Checkpoint {
    let s = stream(store);
    compact(
        &frozen(&s, prefix),
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        generation,
    )
    .unwrap()
}

#[test]
fn checkpoints_advance_by_compare_and_swap_and_coverage_never_regresses() {
    let (dir, store) = open("cas");
    {
        let mut s = stream(&store);
        session(&mut s);
        capture(&mut s, 11, "narrative about day two");
        capture(&mut s, 12, "narrative about day three");
    }
    let low = checkpoint(&store, 10, 1);
    let high = checkpoint(&store, 12, 1);
    // A concurrent pair: both based on nothing; the first to commit wins.
    let first = advance_checkpoint(&store, &low, None, "compactor-a").unwrap();
    assert_eq!(
        load_checkpoint(&store, "task-1").unwrap().unwrap().prefix,
        10
    );
    assert_eq!(
        advance_checkpoint(&store, &high, None, "compactor-b"),
        Err(CompactionError::Conflict)
    );
    // Retrying against the new head succeeds, and coverage moved forward.
    let second = advance_checkpoint(&store, &high, Some(&first), "compactor-b").unwrap();
    assert_ne!(first, second);
    assert_eq!(
        load_checkpoint(&store, "task-1").unwrap().unwrap().prefix,
        12
    );
    // The slower compactor finishing late cannot take coverage back, even with
    // the right expected head.
    let late = checkpoint(&store, 10, 2);
    assert_eq!(
        advance_checkpoint(&store, &late, Some(&second), "compactor-a"),
        Err(CompactionError::Regression {
            head_prefix: 12,
            offered: 10
        })
    );
    // Offering the same coverage again is not an advance.
    assert!(matches!(
        advance_checkpoint(&store, &high, Some(&second), "x"),
        Err(CompactionError::Regression { .. })
    ));
    // A rebuild at the same prefix (after a correction) takes a higher generation.
    let rebuilt = checkpoint(&store, 12, 2);
    assert!(advance_checkpoint(&store, &rebuilt, Some(&second), "compactor-b").is_ok());
    assert_eq!(
        load_checkpoint(&store, "task-1")
            .unwrap()
            .unwrap()
            .generation,
        2
    );
    assert!(load_checkpoint(&store, "no-such-stream").unwrap().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn later_appends_do_not_invalidate_a_completed_prefix_but_corrections_and_policy_changes_do() {
    let (dir, store) = open("validity");
    let mut s = stream(&store);
    session(&mut s);
    let cp = compact(
        &frozen(&s, 10),
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert_eq!(
        validity(&cp, &s, "policy-1", "selector-1"),
        Validity::Valid { newer_events: 0 }
    );
    // Pure appends: still valid, with the newer events reported as coverage.
    capture(&mut s, 11, "goal: another goal");
    capture(&mut s, 12, "more narrative");
    assert_eq!(
        validity(&cp, &s, "policy-1", "selector-1"),
        Validity::Valid { newer_events: 2 }
    );
    // A correction of something inside the prefix invalidates it.
    capture(
        &mut s,
        13,
        "corrects: 3\nthe canary actually looked unhealthy",
    );
    assert_eq!(
        validity(&cp, &s, "policy-1", "selector-1"),
        Validity::Invalid(vec![Invalid::Corrected {
            capture_pos: 3,
            by_pos: 13
        }])
    );
    // A retraction too; one pointing past the prefix does not.
    capture(&mut s, 14, "retracts: 5");
    capture(&mut s, 15, "corrects: 12");
    let Validity::Invalid(reasons) = validity(&cp, &s, "policy-1", "selector-1") else {
        panic!()
    };
    assert_eq!(reasons.len(), 2);
    assert!(reasons.contains(&Invalid::Corrected {
        capture_pos: 5,
        by_pos: 14
    }));
    // A changed policy or selector invalidates it even with no new capture at all.
    let (dir2, store2) = open("validity2");
    let mut s2 = stream(&store2);
    session(&mut s2);
    let cp2 = compact(
        &frozen(&s2, 10),
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert_eq!(
        validity(&cp2, &s2, "policy-2", "selector-1"),
        Validity::Invalid(vec![Invalid::PolicyChanged])
    );
    assert_eq!(
        validity(&cp2, &s2, "policy-1", "selector-2"),
        Validity::Invalid(vec![Invalid::SelectorChanged])
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

#[test]
fn a_late_event_takes_a_later_position_so_it_cannot_hide_behind_the_prefix() {
    let (dir, store) = open("late");
    let mut s = stream(&store);
    for i in 1..=4 {
        capture(&mut s, i, &format!("narrative {i}"));
    }
    let before = compact(
        &frozen(&s, 4),
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    // A delayed event, with the oldest source time of all.
    let late = s
        .capture(event("agent", 5, 0, "goal: the one that was late"))
        .unwrap();
    let Outcome::Accepted(p) = late else { panic!() };
    assert_eq!(
        p.capture_pos, 5,
        "later in capture order whatever its timestamp"
    );
    assert!(!before.coverage.incorporated.contains(5));
    assert!(matches!(
        validity(&before, &s, "policy-1", "selector-1"),
        Validity::Valid { newer_events: 1 }
    ));
    let after = compact(
        &frozen(&s, 5),
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert!(after.coverage.incorporated.contains(5));
    assert!(after.facts.iter().any(|f| f.text.contains("late")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_facts_only_prefix_and_an_unreadable_event_still_account_for_every_position() {
    let (dir, store) = open("edges");
    let mut s = stream(&store);
    capture(
        &mut s,
        1,
        "goal: only facts here\nconstraint: and nothing to reduce",
    );
    capture(&mut s, 2, "id: ticket-1");
    let cp = compact(
        &frozen(&s, 2),
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert!(
        cp.root.is_none() && cp.nodes.is_empty(),
        "nothing to reduce is not a model call"
    );
    assert_eq!(cp.stats.calls, 0);
    assert!(cp.coverage.is_partition() && cp.coverage.incorporated.count() == 2);
    // An event whose payload is withdrawn is excluded by name, not skipped.
    let (dir2, store2) = open("edges2");
    let mut s2 = stream(&store2);
    capture(&mut s2, 1, "narrative one");
    capture(&mut s2, 2, "narrative two");
    let victim = s2.read_events(2, 2)[0].payload_digest.clone();
    let tx = store2.begin().unwrap();
    store2
        .commit(
            tx,
            contextctl::store::CommitRequest {
                principal: "purger".into(),
                request_digest: "purge".into(),
                purge_markers: vec![store2.digest_marker(&victim)],
                ..Default::default()
            },
        )
        .unwrap();
    let s2 = stream(&store2);
    let input = frozen(&s2, 2);
    assert_eq!(
        input.excluded,
        vec![Exclusion {
            capture_pos: 2,
            reason: "payload unavailable".into()
        }]
    );
    let cp = compact(
        &input,
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert!(
        cp.coverage.is_partition()
            && cp.coverage.incorporated.contains(1)
            && !cp.coverage.incorporated.contains(2)
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

#[test]
fn intake_is_finite_overload_is_visible_and_a_client_discards_only_after_durable_capture_and_a_checkpoint(
) {
    let intake = Intake::new(10, AdmissionResponse::Reject);
    assert!(intake.admit(6).is_ok());
    assert!(intake.admit(4).is_ok());
    let over = intake.admit(1).unwrap_err();
    assert_eq!(
        over,
        Overload {
            response: AdmissionResponse::Reject,
            capacity: 10,
            backlog: 10
        }
    );
    assert_eq!(
        intake.backlog(),
        10,
        "a refused batch is not partly counted"
    );
    intake.compacted(7);
    assert_eq!(intake.backlog(), 3);
    assert!(intake.admit(7).is_ok());
    assert_eq!(
        Intake::new(1, AdmissionResponse::Defer)
            .admit(2)
            .unwrap_err()
            .response,
        AdmissionResponse::Defer
    );

    let (dir, store) = open("discard");
    let mut s = stream(&store);
    session(&mut s);
    let cp = compact(
        &frozen(&s, 10),
        &Concat::new("1"),
        &cfg(limits(), &zero),
        &mut ReuseCache::new(),
        1,
    )
    .unwrap();
    assert!(may_discard_original(&cp, 10, true));
    assert!(
        !may_discard_original(&cp, 9, true),
        "not durably captured through the prefix"
    );
    assert!(
        !may_discard_original(&cp, 10, false),
        "no accepted checkpoint yet"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn range_sets_are_exact() {
    let mut r = RangeSet::new();
    r.insert(5, 7);
    r.insert(1, 2);
    r.insert(3, 4);
    assert_eq!(r.ranges(), vec![(1, 7)], "adjacent ranges merge");
    assert_eq!(r.count(), 7);
    assert!(r.contains(1) && r.contains(7) && !r.contains(8) && !r.contains(0));
    let u = RangeSet::span(10, 12)
        .union(&RangeSet::span(20, 21))
        .union(&RangeSet::single(11));
    assert_eq!(u.ranges(), vec![(10, 12), (20, 21)]);
    assert!(u.intersects(&RangeSet::span(12, 15)) && !u.intersects(&RangeSet::span(13, 19)));
}
