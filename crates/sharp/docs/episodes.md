# Sharp Episodes

> **Canonical model, owner decision 2026-10-14 (review item 6).** The full provenance model of this document is the canonical episode model, not the generic event log. It is stored under refs: each episode is an append-only tree on `refs/sharp/episodes/<id>`, and a redaction is a new commit on that ref ([`git-backed-design.md`](./git-backed-design.md) §9). The retired TypeScript episode package and its server HTTP API are deleted. `sharp task`, `superfield episode` and the Rust library `crates/sharp/src/episode.rs` write the same refs.

This document holds the episode concepts. [`agent-harness-integration.md`](./agent-harness-integration.md) is the reference for the Rust API, its invariants and the replay recipe.

---

## Overview

An **episode** is a first-class record attached to a commit. It captures everything that happened during one agent run: prompts, retrieved context, tool calls and results, intermediate patches, validation outcomes, judge scores, and the commit (if any) promoted as output. Episodes are append-only as facts; redaction is layered on top as a new commit without rewriting the earlier ones.

An episode lives in the repository it describes. Nothing else stores it: no database, no server.

---

## Storage

One ref per episode, `refs/sharp/episodes/<id>`, whose tip tree is:

```
meta.json              agent, model, harness, tool versions, decoding params, change, parent commit, declared paths
events/0001.json       start, touch, the seven artifact kinds, finish, redaction
links.json             sibling, retry_of, replay_of, superseded_by
artifacts/<blob-id>    the bytes of every blob-backed artifact
```

Every write is one commit on the previous tip, moved by compare-and-swap. The provenance in `meta.json` is written once, at open, and defines the reproducibility contract for replay.

**Artifact kinds:** `prompt`, `context`, `tool_call`, `tool_result`, `intermediate_patch`, `validation`, `judge`.

**Inline or blob.** An artifact is either inline JSON in its event or a git blob named by `content_ref`. The caller chooses. Small structured payloads go inline. Large or binary payloads, such as patches and system prompts, go to a blob. Git stores identical bytes once, so two episodes that append the same patch share one blob. No size cap is enforced.

**Status:** `completed`, `failed`, `abandoned`. Every status is terminal. A `completed` episode should name its promoted commit, which carries `Episode: <id>` in its trailer.

**Links:** `sibling` connects fan-out peers. `superseded_by` points from each losing episode to the judge's winner. `retry_of` and `replay_of` point at the episode retried or replayed. Failed siblings with `superseded_by` links are the negative-example corpus.

---

## Writing episodes

### From the command line

An agent with no harness records a task with the `sharp` binary:

```sh
sharp task start --change c1 --agent ag --model mo --paths 'src/**'
sharp read main src/lib.rs            # reads are recorded in the open task
sharp task touch docs/plan.md
sharp task finish --status completed --promoted main
sharp task drift <episode-id>          # declared paths against writes
sharp task redact <episode-id> 2 --reason secret
```

`superfield episode start|touch|finish|drift|list [--repo <path>]` runs the same verbs from the `superfield` binary and needs no database (`crates/sf-cli/src/agent.rs` (deleted 2 November 2026)).

There is no command-line verb for appending artifacts or links yet.

### From a harness

A Rust harness calls `sharp::episode` directly: `open`, `add_artifact_inline`, `add_artifact`, `finish`, `link`, `redact`, `read`, `artifact_payload` and `replay_inputs`. The signatures, a full example and the invariants each test enforces are in [`agent-harness-integration.md`](./agent-harness-integration.md) §3 to §6. A harness in another language has no library yet.

---

## Replay

Replay re-runs an archived episode's `prompt` and `context` artifacts against a new model or harness, and links the new episode to the old by `replay_of`. Sharp ships the primitives as a four-call recipe ([`agent-harness-integration.md`](./agent-harness-integration.md) §5), not a `replay()` driver. The methodology for summarizing divergence across replays is research-track ([`research.md`](./research.md) §6).

---

## Redaction

`sharp task redact <id> <seq> --reason <text>` replaces one event with a redaction record that names who redacted it and why. A blob artifact's bytes leave the tip unless another event names the same blob. Earlier commits on the ref still hold the original, so the ref's history is the audit trail. Removing the original for good needs the ref rewritten and the objects pruned, which Sharp refuses to do (README, "Refused operations").

---

## Analytics questions

Three questions the episode history must answer ([`v1-plan.md`](./v1-plan.md) §6). They need the in-memory episode index of [`git-backed-design.md`](./git-backed-design.md) §9, a rebuildable cache over `refs/sharp/episodes/*`. The index is specified and not built. Today a caller walks the episode refs and calls `episode::read` on each.

### All episodes that touched file X

Episodes whose promoted commit's footprint note (`refs/notes/sharp/footprint`) names the path.

### All failed siblings of commit Y

From the episode that produced commit Y, walk its `sibling` links and keep the peers whose status is `failed` or `abandoned`. This is the negative-example corpus for training and evaluation.

### All episodes using model Z, with success rate by harness version

Group episodes for the given model by harness, counting completed-with-promoted-commit runs as wins over total. Use this to evaluate whether a harness upgrade improved or regressed success rates against the same model.
