# Agent Harness Integration (Episodes)

This document is the API-depth companion to [`episodes.md`](./episodes.md). It specifies the Rust library in [`src/episode.rs`](../src/episode.rs) that a harness uses to record and replay an agent run. The canonical episode model is the full provenance model, stored under `refs/sharp/episodes/<id>` (owner decision 2026-10-14, [`git-backed-design.md`](./git-backed-design.md) §9 and §17). Sharp has no database. The Postgres episode library this document used to describe is deleted.

## 1. Problem statement

An agent harness runs many change attempts against a repository. It fans out candidate runs from one parent commit, judges them, promotes a winner, retries failures, and replays archived runs against a newer model. Each run must leave an append-only record of its prompts, context, tool calls, patches, validations and judge scores. That record links to the commit it produced and to its sibling runs. The harness needs a small typed surface to open a run, append artifacts, finish it, and link it.

## 2. Core concepts

**Episode.** One ref, `refs/sharp/episodes/<id>`, whose tip tree is:

```
meta.json              agent, model, harness, tool versions, decoding params, change, parent commit, declared paths
events/0001.json       start, touch, the seven artifact kinds, finish, redaction
links.json             sibling, retry_of, replay_of, superseded_by
artifacts/<blob-id>    the bytes of every blob-backed artifact
```

Every write is one commit on the previous tip, moved by compare-and-swap. A lost swap recomputes the write on the new tip.

**Artifact kinds** (`ArtifactKind`): `Prompt`, `Context`, `ToolCall`, `ToolResult`, `IntermediatePatch`, `Validation`, `Judge`. The event's `kind` is the snake-case name. `prompt` and `context` are the replay inputs. `validation` records a deterministic gate such as `cargo check`. `judge` records a scorer outcome. Judge content is free-form JSON.

**Status** (`EpisodeStatus`): `Completed`, `Failed`, `Abandoned`. Every variant is terminal, so an episode cannot be finished into a non-terminal state. Partial failure is `Failed` plus the `validation` and `judge` artifacts that say what passed.

**Link relations** (`LinkRelation`): `Sibling` is a set. `RetryOf`, `ReplayOf` and `SupersededBy` hold one episode each. A link lives in the `from` episode's `links.json`.

**Consumers today.** `sharp task start` and `sharp task finish` call `episode::open` and `episode::finish`. `superfield episode` runs `sharp task`. No in-tree harness calls the artifact, link or replay functions yet. `crates/sharp/tests/episode_model.rs` is their only caller.

## 3. API

```rust
pub fn open(repo: &Repo, provenance: &Provenance) -> Result<(String, Appended), SharpError>;
pub fn add_artifact_inline(repo: &Repo, id: &str, kind: ArtifactKind, inline: Value)
    -> Result<Appended, SharpError>;
pub fn add_artifact(repo: &Repo, id: &str, kind: ArtifactKind, data: &[u8])
    -> Result<Appended, SharpError>;
pub fn finish(repo: &Repo, id: &str, status: EpisodeStatus, promoted: Option<ObjectId>,
    extra: Map<String, Value>) -> Result<Appended, SharpError>;
pub fn link(repo: &Repo, from: &str, to: &str, relation: LinkRelation)
    -> Result<Option<Appended>, SharpError>;
pub fn redact(repo: &Repo, id: &str, seq: u32, reason: Option<String>)
    -> Result<Redacted, SharpError>;

pub fn read(repo: &Repo, id: &str) -> Result<Episode, SharpError>;   // provenance, events, links
pub fn artifact_payload(repo: &Repo, event: &Value) -> Result<Payload, SharpError>;
pub fn replay_inputs(repo: &Repo, id: &str) -> Result<Vec<(ArtifactKind, Payload)>, SharpError>;
```

The caller chooses inline or blob storage. Small structured payloads go inline. Large or binary payloads, such as patches and system prompts, go to `add_artifact`. Git stores identical bytes once, so two episodes that append the same patch share one blob.

`Episode::status()` returns the terminal status, or `None` while the episode is open. `Episode::finished()` says whether a finish event exists.

## 4. Invariants

Each invariant has a test in `crates/sharp/tests/episode_model.rs`, which `scripts/ci-gates.sh ci` runs through `cargo test -p sharp`.

| #   | Invariant                                                                                                                                                                                                                                                                                          | Test                                                                                                                           |
| --- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| 1   | Events are numbered from 1 with no gap. `events/NNNN.json` is named for its `seq`. Every write is one commit whose parent is the previous tip. `read` returns events in `seq` order.                                                                                                               | `seq_starts_at_one_and_each_write_is_one_commit_on_the_tip`                                                                    |
| 2   | An artifact event holds exactly one of `inline` and `content_ref`. A blob artifact's bytes stay on the tip under `artifacts/<blob-id>`. `artifact_payload` refuses an event with both or neither (`InvalidArtifact`). An unknown kind is `InvalidArtifact`.                                        | `artifacts_are_inline_or_blob_never_both`, `artifact_payload_refuses_both_or_neither`                                          |
| 3   | A link already present writes no commit and returns `None`. A one-value relation that names another episode is refused. A self link is refused. A link to an unknown episode is `RefNotFound`. Links may be written after finish and append no event.                                              | `links_are_idempotent_and_one_value_relations_do_not_move`                                                                     |
| 4   | A second finish is refused (`Refused`) and writes nothing. Any event after finish is refused. Racing finishers leave exactly one finish event. A second `sharp task finish` is refused.                                                                                                            | `double_finish_and_append_after_finish_are_refused`, `racing_finishers_leave_one_finish_event`, `task_finish_twice_is_refused` |
| 5   | Redaction replaces one event in a new commit and names who redacted it. A blob artifact's bytes leave the tip unless another event names the same blob. The parent commit still holds the original. Redaction works after finish and is refused twice. A redacted finish still closes the episode. | `redaction_replaces_the_event_and_history_keeps_the_original`                                                                  |
| 6   | The replay recipe of §5 runs end to end through the library.                                                                                                                                                                                                                                       | `replay_recipe_runs_end_to_end`                                                                                                |

## 5. Replay recipe

An archived episode's provenance plus its `prompt` and `context` artifacts are the replay request. To replay episode `E` against a new model:

1. `read(E)` returns `provenance`. `replay_inputs(E)` returns the inputs in `seq` order with their content.
2. `open` a new episode with `E`'s provenance, overriding `model`, `harness` and `decoding_params`.
3. Re-append each input with the same kind: `Payload::Inline` through `add_artifact_inline`, `Payload::Blob` through `add_artifact`.
4. Run the harness, `finish` the new episode, and `link(new, E, LinkRelation::ReplayOf)`.

Sharp ships these primitives, not a `replay()` driver. A redacted input is left out of `replay_inputs`.

## 6. Example

```rust
use serde_json::{json, Map};
use sharp::episode::{self, ArtifactKind, EpisodeStatus, LinkRelation, Provenance};

fn run_attempt(repo: &Repo, provenance: &Provenance, task: &str) -> Result<String, SharpError> {
    let (id, _) = episode::open(repo, provenance)?;
    episode::add_artifact_inline(repo, &id, ArtifactKind::Prompt, json!({ "content": task }))?;
    let patch: &[u8] = b"--- a/foo.rs\n+++ b/foo.rs\n...";
    episode::add_artifact(repo, &id, ArtifactKind::IntermediatePatch, patch)?;
    let compiles = run_cargo_check(); // harness logic
    episode::add_artifact_inline(repo, &id, ArtifactKind::Validation,
        json!({ "tool": "cargo check", "result": if compiles { "pass" } else { "fail" } }))?;
    let status = if compiles { EpisodeStatus::Completed } else { EpisodeStatus::Failed };
    episode::finish(repo, &id, status, None, Map::new())?;
    Ok(id)
}

// Fan-out: link siblings both ways, then supersede each loser by the winner.
fn judge_fanout(repo: &Repo, attempts: &[String], winner: &str) -> Result<(), SharpError> {
    for a in attempts {
        for b in attempts.iter().filter(|b| *b != a) {
            episode::link(repo, a, b, LinkRelation::Sibling)?;
        }
    }
    for loser in attempts.iter().filter(|a| a.as_str() != winner) {
        episode::link(repo, loser, winner, LinkRelation::SupersededBy)?;
    }
    Ok(())
}
```

A run that is killed or times out should finish `Abandoned`. The promoted commit carries `Episode: <id>` in its trailer. `finish` records that trailer as `promoted_episode`.

## 7. Known limitations

- **No `replay()` driver.** The recipe of §5 is four library calls, not one.
- **No structured judge type.** Judge content is free-form JSON.
- **No query index.** Finding every failed sibling of a task means walking `refs/sharp/episodes/*` and calling `read` on each. The in-memory index of [`git-backed-design.md`](./git-backed-design.md) §9 is not built.
- **Redaction does not rewrite history.** The original event and blob stay reachable from earlier commits on the ref, which is the audit trail. Removing them for good needs the ref rewritten and the objects pruned.
- **No artifact or link verb on the command line.** `sharp task` covers start, touch, finish, drift and redact. A harness in another language cannot append artifacts yet.

## 8. Runtime signals

A runtime signal is a production error, crash, health failure or behavioral anomaly of a deployed change. Sharp does not record, store or read runtime signals. sf-db owns them in `forge.runtime_signals`, and `crates/sf-db/src/runtime_signal.rs` is the one writer and reader. Sharp's own `runtime_signal.rs` and its Postgres episode link were deleted with the `postgres` feature ([`git-backed-design.md`](./git-backed-design.md) §14).

The seam between the two is the commit id. sf-db keys each new signal by the full git object id of the deployed commit (`commit_id`, 40 or 64 hex digits). A changeset written inside a task carries an `Episode: <id>` trailer (`src/changeset.rs`), and `finish` records it as `promoted_episode`. So a consumer goes from a signal to the run that produced it in three steps:

1. Read the signal's `commit_id` through `sf_db::runtime_signal` (`find`, `query_by_commit`, `query_by_deployment` or `fetch_recent_runtime_signals`).
2. Read that commit's `Episode:` trailer with `episode::promoted_episode`, or with `sharp show <commit>`.
3. Read the episode with `episode::read`.

Rows written before the move to sf-db carry the old Postgres `episode_id` and no `commit_id`. That id names a row in the deleted store, not a ref under `refs/sharp/episodes/`, so step 3 does not apply to them. No code links the `sharp` crate to reach a signal: nexum's projection and the gardening loop call sf-db directly. Sharp writes no event to an episode when a signal arrives.
