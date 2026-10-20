//! The episode model's invariants, one test each
//! (`docs/agent-harness-integration.md` §4, `docs/git-backed-design.md` §9).
//!
//! Every test runs on a fresh bare repository through the public library,
//! the way a harness calls it.

use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;

use serde_json::{json, Map, Value};
use sharp::episode::{
    self, ArtifactKind, EpisodeStatus, LinkRelation, Payload, Provenance, ARTIFACTS_DIR,
};
use sharp::error::SharpError;
use sharp::gitlib::{self, ObjectId, Repo};

fn repo(dir: &Path) -> Repo {
    gitlib::init_bare(dir).unwrap()
}

fn provenance(repo: &Repo) -> Provenance {
    let tree = gitlib::write_empty_tree(repo).unwrap();
    let parent = gitlib::write_commit(repo, tree, &[], "root\n").unwrap();
    Provenance {
        agent: Some("worker-1".into()),
        model: Some("model-a".into()),
        harness: Some("0.2.0".into()),
        change: None,
        parent: Some(parent),
        paths: vec!["src".into()],
        tool_versions: json!({ "cargo": "1.92.0" }),
        decoding_params: json!({ "temperature": 0.2 }),
    }
}

fn tip(repo: &Repo, id: &str) -> ObjectId {
    gitlib::ref_target(repo, &episode::episode_ref(id).unwrap())
        .unwrap()
        .unwrap()
}

fn tip_has(repo: &Repo, id: &str, path: &str) -> bool {
    let tree = gitlib::read_commit(repo, tip(repo, id)).unwrap().tree;
    gitlib::tree_lookup(repo, tree, path).unwrap().is_some()
}

fn seqs(events: &[Value]) -> Vec<u64> {
    events.iter().map(|e| e["seq"].as_u64().unwrap()).collect()
}

/// Invariant 1: events are numbered from 1 with no gap, each event file is
/// named for its number, and every write is one commit on the previous tip.
#[test]
fn seq_starts_at_one_and_each_write_is_one_commit_on_the_tip() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let (id, start) = episode::open(&repo, &provenance(&repo)).unwrap();
    assert_eq!(start.event.as_deref(), Some("events/0001.json"));
    assert_eq!(start.parent, None);

    let mut prev = start.commit;
    let kinds = [
        ArtifactKind::Prompt,
        ArtifactKind::ToolCall,
        ArtifactKind::Judge,
    ];
    for (i, kind) in kinds.into_iter().enumerate() {
        let a = episode::add_artifact_inline(&repo, &id, kind, json!({ "n": i })).unwrap();
        assert_eq!(a.parent, Some(prev), "an append is parented on the tip");
        assert_eq!(a.event, Some(format!("events/{:04}.json", i + 2)));
        prev = a.commit;
    }
    episode::finish(&repo, &id, EpisodeStatus::Completed, None, Map::new()).unwrap();

    let ep = episode::read(&repo, &id).unwrap();
    assert_eq!(seqs(&ep.events), vec![1, 2, 3, 4, 5]);
    let kinds: Vec<&str> = ep
        .events
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["start", "prompt", "tool_call", "judge", "finish"]);
    assert_eq!(ep.status(), Some("completed"));
}

/// Invariant 2: an inline artifact holds `inline` and no `content_ref`; a
/// blob artifact holds `content_ref` and no `inline`, and its bytes stay
/// reachable under `artifacts/<blob-id>`. Identical bytes are one blob.
#[test]
fn artifacts_are_inline_or_blob_never_both() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let (a, _) = episode::open(&repo, &provenance(&repo)).unwrap();
    let (b, _) = episode::open(&repo, &provenance(&repo)).unwrap();
    let patch: &[u8] = b"--- a/foo.rs\n+++ b/foo.rs\n@@ -1 +1 @@\n-1\n+2\n";

    episode::add_artifact_inline(
        &repo,
        &a,
        ArtifactKind::Validation,
        json!({ "result": "pass" }),
    )
    .unwrap();
    episode::add_artifact(&repo, &a, ArtifactKind::IntermediatePatch, patch).unwrap();
    episode::add_artifact(&repo, &b, ArtifactKind::IntermediatePatch, patch).unwrap();

    let ep = episode::read(&repo, &a).unwrap();
    let inline = &ep.events[1];
    assert_eq!(inline["inline"], json!({ "result": "pass" }));
    assert!(inline.get("content_ref").is_none());
    let blob = &ep.events[2];
    assert!(blob.get("inline").is_none());
    let blob_id = blob["content_ref"].as_str().unwrap().to_string();
    assert_eq!(blob["size"], json!(patch.len()));
    assert!(tip_has(&repo, &a, &format!("{ARTIFACTS_DIR}/{blob_id}")));

    assert_eq!(
        episode::artifact_payload(&repo, inline).unwrap(),
        Payload::Inline(json!({ "result": "pass" }))
    );
    assert_eq!(
        episode::artifact_payload(&repo, blob).unwrap(),
        Payload::Blob(patch.to_vec())
    );

    let other = episode::read(&repo, &b).unwrap();
    assert_eq!(
        other.events[1]["content_ref"].as_str(),
        Some(blob_id.as_str())
    );
}

/// Invariant 2, failure path: an event with both or neither is refused.
#[test]
fn artifact_payload_refuses_both_or_neither() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let blob = gitlib::write_blob(&repo, b"x").unwrap();
    let both = json!({ "seq": 2, "inline": {}, "content_ref": blob });
    let neither = json!({ "seq": 3, "kind": "prompt" });
    for event in [both, neither] {
        assert!(matches!(
            episode::artifact_payload(&repo, &event),
            Err(SharpError::InvalidArtifact(_))
        ));
    }
    assert!(matches!(
        ArtifactKind::parse("tool-call"),
        Err(SharpError::InvalidArtifact(_))
    ));
}

/// Invariant 3: a link already present writes nothing. A one-value relation
/// that names another episode, a self link and a link to an unknown episode
/// are refused. A link may follow finish.
#[test]
fn links_are_idempotent_and_one_value_relations_do_not_move() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let p = provenance(&repo);
    let (a, _) = episode::open(&repo, &p).unwrap();
    let (b, _) = episode::open(&repo, &p).unwrap();
    let (c, _) = episode::open(&repo, &p).unwrap();
    episode::finish(&repo, &a, EpisodeStatus::Failed, None, Map::new()).unwrap();

    assert!(episode::link(&repo, &a, &b, LinkRelation::Sibling)
        .unwrap()
        .is_some());
    let after_first = tip(&repo, &a);
    assert!(episode::link(&repo, &a, &b, LinkRelation::Sibling)
        .unwrap()
        .is_none());
    assert_eq!(
        tip(&repo, &a),
        after_first,
        "a repeated link writes no commit"
    );
    episode::link(&repo, &a, &c, LinkRelation::Sibling).unwrap();

    episode::link(&repo, &a, &b, LinkRelation::SupersededBy).unwrap();
    assert!(episode::link(&repo, &a, &b, LinkRelation::SupersededBy)
        .unwrap()
        .is_none());
    assert!(matches!(
        episode::link(&repo, &a, &c, LinkRelation::SupersededBy),
        Err(SharpError::Refused(_))
    ));
    assert!(matches!(
        episode::link(&repo, &a, &a, LinkRelation::Sibling),
        Err(SharpError::Refused(_))
    ));
    assert!(matches!(
        episode::link(&repo, &a, "missing", LinkRelation::RetryOf),
        Err(SharpError::RefNotFound(_))
    ));

    let ep = episode::read(&repo, &a).unwrap();
    assert_eq!(ep.links["sibling"], json!([b, c]));
    assert_eq!(ep.links["superseded_by"], json!(b));
    assert_eq!(ep.links["retry_of"], Value::Null);
    assert_eq!(ep.events.len(), 2, "links append no event");
}

/// Invariant 4: a second finish is refused and writes nothing, and so is any
/// event after finish. Two racing finishers leave exactly one finish event.
#[test]
fn double_finish_and_append_after_finish_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let (id, _) = episode::open(&repo, &provenance(&repo)).unwrap();
    episode::finish(&repo, &id, EpisodeStatus::Completed, None, Map::new()).unwrap();
    let finished = tip(&repo, &id);

    assert!(matches!(
        episode::finish(&repo, &id, EpisodeStatus::Failed, None, Map::new()),
        Err(SharpError::Refused(_))
    ));
    assert!(matches!(
        episode::add_artifact_inline(&repo, &id, ArtifactKind::Judge, json!({})),
        Err(SharpError::Refused(_))
    ));
    assert!(matches!(
        episode::add_artifact(&repo, &id, ArtifactKind::IntermediatePatch, b"late"),
        Err(SharpError::Refused(_))
    ));
    assert_eq!(tip(&repo, &id), finished);
    assert_eq!(
        episode::read(&repo, &id).unwrap().status(),
        Some("completed")
    );
}

#[test]
fn racing_finishers_leave_one_finish_event() {
    const RACERS: usize = 8;
    let dir = tempfile::tempdir().unwrap();
    let id = {
        let repo = repo(dir.path());
        episode::open(&repo, &provenance(&repo)).unwrap().0
    };
    let barrier = Arc::new(Barrier::new(RACERS));
    let handles: Vec<_> = (0..RACERS)
        .map(|_| {
            let (path, id, barrier) = (dir.path().to_path_buf(), id.clone(), barrier.clone());
            thread::spawn(move || {
                let repo = gitlib::open(Some(&path)).unwrap();
                barrier.wait();
                episode::finish(&repo, &id, EpisodeStatus::Completed, None, Map::new())
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let wins = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(wins, 1, "exactly one finish lands: {results:?}");
    for r in results.iter().filter(|r| r.is_err()) {
        assert!(
            matches!(
                r,
                Err(SharpError::Refused(_)) | Err(SharpError::RefCasFailed { .. })
            ),
            "a losing finisher is refused: {r:?}"
        );
    }
    let repo = gitlib::open(Some(dir.path())).unwrap();
    let ep = episode::read(&repo, &id).unwrap();
    assert_eq!(seqs(&ep.events), vec![1, 2]);
}

/// Invariant 4 through `sharp task`: the second `task finish` is refused.
#[test]
fn task_finish_twice_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let run = |args: &[&str]| {
        let mut argv = vec!["task"];
        argv.extend_from_slice(args);
        let m = sharp::task::command().try_get_matches_from(argv).unwrap();
        sharp::task::run(&m, &repo)
    };
    let started = run(&["start", "--agent", "a"]).unwrap();
    let id = started["episode"].as_str().unwrap().to_string();
    run(&["finish", "--status", "failed"]).unwrap();
    assert!(matches!(run(&["finish"]), Err(SharpError::Refused(_))));
    let ep = episode::read(&repo, &id).unwrap();
    assert_eq!(ep.status(), Some("failed"));
    assert_eq!(ep.provenance.agent.as_deref(), Some("a"));
}

/// Invariant 5: redaction replaces one event in a new commit, takes a blob
/// artifact's bytes off the tip, keeps the old event in the parent commit,
/// works after finish, and is refused twice. A redacted finish still closes
/// the episode.
#[test]
fn redaction_replaces_the_event_and_history_keeps_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let (id, _) = episode::open(&repo, &provenance(&repo)).unwrap();
    episode::add_artifact(&repo, &id, ArtifactKind::Prompt, b"secret system prompt").unwrap();
    let finish = episode::finish(&repo, &id, EpisodeStatus::Completed, None, Map::new()).unwrap();
    let blob_id = episode::read(&repo, &id).unwrap().events[1]["content_ref"]
        .as_str()
        .unwrap()
        .to_string();

    let r = episode::redact(&repo, &id, 2, Some("leaked key".into())).unwrap();
    assert_eq!(r.appended.parent, Some(finish.commit));
    assert_eq!(
        r.removed_artifact,
        Some(format!("{ARTIFACTS_DIR}/{blob_id}"))
    );
    assert!(!tip_has(&repo, &id, &format!("{ARTIFACTS_DIR}/{blob_id}")));
    let ep = episode::read(&repo, &id).unwrap();
    assert_eq!(ep.events[1]["kind"], "redaction");
    assert_eq!(ep.events[1]["redacted_kind"], "prompt");
    assert_eq!(seqs(&ep.events), vec![1, 2, 3]);
    let old_tree = gitlib::read_commit(&repo, finish.commit).unwrap().tree;
    let old = gitlib::tree_lookup(&repo, old_tree, "events/0002.json")
        .unwrap()
        .unwrap();
    assert_eq!(
        old.id, r.previous_blob,
        "the audit trail is the ref's history"
    );

    assert!(matches!(
        episode::redact(&repo, &id, 2, None),
        Err(SharpError::Refused(_))
    ));
    episode::redact(&repo, &id, 3, None).unwrap();
    let ep = episode::read(&repo, &id).unwrap();
    assert!(ep.finished());
    assert_eq!(ep.status(), None, "a redacted finish hides its status");
    assert!(matches!(
        episode::add_artifact_inline(&repo, &id, ArtifactKind::Judge, json!({})),
        Err(SharpError::Refused(_))
    ));
}

/// Invariant 6: the replay recipe of §5 runs end to end through the library.
#[test]
fn replay_recipe_runs_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let original = provenance(&repo);
    let (e, _) = episode::open(&repo, &original).unwrap();
    episode::add_artifact_inline(
        &repo,
        &e,
        ArtifactKind::Prompt,
        json!({ "content": "fix it" }),
    )
    .unwrap();
    episode::add_artifact_inline(&repo, &e, ArtifactKind::ToolCall, json!({ "tool": "read" }))
        .unwrap();
    episode::add_artifact(&repo, &e, ArtifactKind::Context, b"fn main() {}\n").unwrap();
    episode::finish(&repo, &e, EpisodeStatus::Failed, None, Map::new()).unwrap();

    // 1. Read the provenance and the inputs.
    let archived = episode::read(&repo, &e).unwrap();
    assert_eq!(archived.provenance, original);
    let inputs = episode::replay_inputs(&repo, &e).unwrap();
    assert_eq!(
        inputs,
        vec![
            (
                ArtifactKind::Prompt,
                Payload::Inline(json!({ "content": "fix it" }))
            ),
            (
                ArtifactKind::Context,
                Payload::Blob(b"fn main() {}\n".to_vec())
            ),
        ]
    );

    // 2. Open the replay with the same parent, agent and tools, a new model.
    let replay_prov = Provenance {
        model: Some("model-b".into()),
        harness: Some("0.3.0".into()),
        decoding_params: json!({ "temperature": 0.0 }),
        ..archived.provenance.clone()
    };
    let (r, _) = episode::open(&repo, &replay_prov).unwrap();

    // 3. Re-append the inputs in seq order, in the same storage.
    for (kind, payload) in &inputs {
        match payload {
            Payload::Inline(v) => episode::add_artifact_inline(&repo, &r, *kind, v.clone()),
            Payload::Blob(b) => episode::add_artifact(&repo, &r, *kind, b),
        }
        .unwrap();
    }

    // 4. Run the harness, finish, and link the replay to the original.
    episode::add_artifact_inline(&repo, &r, ArtifactKind::Judge, json!({ "score": 0.9 })).unwrap();
    episode::finish(&repo, &r, EpisodeStatus::Completed, None, Map::new()).unwrap();
    episode::link(&repo, &r, &e, LinkRelation::ReplayOf).unwrap();

    let replay = episode::read(&repo, &r).unwrap();
    assert_eq!(episode::replay_inputs(&repo, &r).unwrap(), inputs);
    assert_eq!(replay.links["replay_of"], json!(e));
    assert_eq!(replay.provenance.parent, original.parent);
    assert_eq!(replay.provenance.tool_versions, original.tool_versions);
    assert_eq!(replay.provenance.model.as_deref(), Some("model-b"));
    assert_eq!(replay.status(), Some("completed"));
}
