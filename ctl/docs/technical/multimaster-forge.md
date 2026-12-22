# Multimaster forge: the plan as a git repo, nodes as peers

**Status: adopted 2026-08-22, and substantially shipped since.** Written
2026-08-21 after a design discussion and one review pass, and accepted in full
the following day; groups E2 through E7 of the plan proceed on this basis.
**This document is the design rationale, not a description of the current
system** — read [`../architecture.md`](../architecture.md) for what actually
shipped: the plan repo and per-node ref namespaces (§1, §2), sync/merge/claims
(§3, §5), CI fan-out via `ci-exec`/`ci-enqueue`/`ci-worker` (§6), node
identity, pairing and the roster (§7), and the protocol-version check (§8) are
all implemented, not proposed. Two gaps are honestly still open, so a reader
should not assume every sentence below is current: the peer-acknowledged claim
protocol (`forgectl node claim`) still takes peers by explicit
`--peer`/`--peer-repo` rather than discovering them from the roster `node
pair`/`node join` now populate, and `node peer-status`/`node sync-plan` still
carry the protocol-version check through the shared plan-store git repository
rather than dialing ssh directly, the way §5's "same direct ssh channel" and
§7 both describe. Every question that gated later work is answered under
[Decisions at adoption](#decisions-at-adoption) below. Companion:
[`statemachine-dsl-unification.md`](statemachine-dsl-unification.md), which
decides what *drives* the state this document decides where to *keep*.

## Summary

forgectl should graduate from "one binary, one host, one bincode file" to a
fleet of **isomorphic nodes** — each a full forge that holds the plan, runs
agents, runs CI, and serves `forgectl` calls — with **no database vendor and no
hosted git origin required**. The plan stops being a serialized struct and
becomes a **git repository of small YAML files**; nodes sync it the way they
already sync code; each node is a git server in the only sense that matters
(`sshd` plus a forced command over bare repos); identity is a per-node
Ed25519 key, admission is a one-time pairing code, and the dangerous
operations are arbitrated by git's own ref compare-and-swap rather than by a
database.

The short version of the argument: forgectl's thesis has always been *git is
the truth* — status is derived from branches and CI, never claimed. The
database was the one component that didn't follow that thesis. This proposal
makes it follow.

## Requirements, as stated

1. **Very fast status.** `forgectl status`, `show-ready`, `check-merge-ready` are
   short-lived executables, often called by agents in a loop. Milliseconds.
2. **Survives migrations.** A schema change must never make existing data
   unreadable. (A `SCHEMA_VERSION` bump refused to load the old file three
   times in one session; recovery was re-entering the plan by hand until
   `forgectl import` existed.)
3. **Multiplayer.** Multiple hosts running forgectl, each serving agents that
   may be co-located or remote; a host is added to get more CI concurrency;
   agents may run local forges that see the same plan. Nodes are
   **isomorphic** — no coordinator/worker split, no node whose *install* is
   special.
4. **One binary, many repos per host, each with its own isolated plan.**
   Already true; must stay true.
5. **Logs of every CI operation**, without making the plan store unwieldy.
6. **No assumptions.** Neither a shared SQL server nor a hosted git origin may
   be load-bearing.

## Three facts that shape the answer

**The data is tiny and stays tiny.** The live plan at time of writing is 62KB
for 28 features; a thousand-feature plan is low single-digit megabytes. "Fast
status" is a *process-startup and connection* problem, not a query-engine
problem. Any embedded store meets it; any remote store fails it unless there
is a local replica.

**The state has several kinds with different needs.** Conflating them is what
makes "pick a database" feel hard.

| Slice | Examples | Nature | Needs |
|---|---|---|---|
| Plan | features, groups, deps, specs | authored, slow-changing, reviewable | versioning, diffs, mergeability |
| Project config | trunk, CI workflow, peers, arbiter | authored, rare | travels with the code |
| Derived cache | `branch_sha`, `ci_green`, `draft`, `mergeable`, lifecycle status | recomputable from git + CI results | speed; **never synced** |
| Coordination | claims, heartbeats, capacity, CI-in-progress | needs exclusivity or liveness | arbitration; no history |
| CI results | conclusion per (sha, workflow, image) | small facts, append-mostly | sync, durability |
| CI / agent logs | stdout, transcripts | bulk, append-only, read rarely | locality; fetch on demand |
| Runtime (workctl) | flow executions, spend | per-loop operational | local |

Almost all multiplayer difficulty lives in the coordination row. A CRDT can
merge a plan; it cannot merge a mutex.

**The dangerous operation is already serialized by git.** Landing on trunk is
a push, and a push is an atomic compare-and-swap on a ref. Two nodes racing to
merge cannot both win. So the coordination layer's job is to prevent *waste*
(two agents claiming one feature, two nodes running the same CI), not to
prevent *corruption*. That is a much weaker requirement than a typical
scheduler faces, and it is what makes eventual consistency with a
deterministic tiebreak acceptable here where it normally would not be.

## Options considered

Breadth-first; the table records why each was kept or dropped so the
reasoning survives. Maintenance signals are from crates.io at the time of
writing.

| Option | Verdict |
|---|---|
| **Postgres** (hub) | Mature queue primitives, universal, pure-Rust sync client. Forges isomorphic, store not. Status is a LAN round-trip. **Runner-up.** |
| MySQL/MariaDB, Cockroach/Yugabyte | Same model, weaker or heavier. Not a start. |
| **libSQL/Turso** | Embedded replica = local reads over a remote primary; best single-engine "fast + shared". Primary is a special node; remote is `sqld`. **Runner-up** for the "we run the server" path. |
| rqlite / dqlite | Raft needs three nodes; two-node clusters lose writes when one dies. Out. |
| LiteFS / Litestream | Single-writer. Out. |
| cr-sqlite / Corrosion | CRDT-replicated SQLite, Rust, leaderless. **Fallback** if git-native sync proves too slow. |
| Dolt | Branch/merge on SQL; thematically lovely, Go server, branching isn't what coordination needs. Out. |
| SurrealDB, CozoDB | Move the DAG into a query language the codebase deliberately keeps in Rust. Out. |
| redb, sled | Embedded KV, no remote story (sled stale since 2024). Out. |
| Automerge / Loro / yrs + iroh | Merge plans, cannot express exclusivity. Out as store; pattern relevant. |
| **Git as the substrate** | Every clone is a full replica; the only single-master thing is the trunk ref, which is exactly the serialization wanted. Prior art: Fossil, Radicle, git-bug, Beads. **Chosen.** |
| `forgectl serve` daemon | Fastest status, trivial coordination, but a new server per repo per host and contradicts the README's "no server." Out. (22 December 2026: `forgectl-hosted-plan` is a different thing, see "What this does not change".) |

### Prior art: Radicle collaborative objects

Radicle (a p2p git forge in Rust) stores issues, patches, and identity *in
git* as collaborative objects: a DAG of change commits under
`refs/cobs/<type>/<id>`, object id = hash of the root commit, parents = causal
dependencies, state materialized by replaying history through an
app-defined `Evaluate`. Sync is `git fetch` because the causal graph *is*
git's commit graph. The `radicle-cob` crate (v0.21) provides the DAG and
storage traits; merge logic is the consumer's. It deliberately does not
provide authorization or exclusivity — a claim is a tiebreak on replay, same
conclusion as above. Whether to adopt the crate or only the pattern is open;
the pattern is adopted either way. Its per-peer ref namespacing is adopted
directly (§2).

## Proposal

### 1. The plan is a git repository of YAML files

Each code repo `<repo>` has a sibling plan repo `<repo>.plan.git`, bare on
every node, with a working checkout the node's forgectl reads and writes.
Per-repo isolation (requirement 4) holds by construction.

```
plan.yaml                    format version, plan-level settings
features/<id>.yaml           active: problem, spec, deps, kind, risk, touchpoints
groups/<id>.yaml             active: name, goal, children, completion rule, depends_on
archive/<YYYY>/<MM>/features/<id>.yaml   completed, by completion month
archive/<YYYY>/<MM>/groups/<id>.yaml
ci/<sha>/<workflow>/<step>.yaml   conclusion, counts, duration, node, image digest
peers/<node-id>.yaml         roster: id, label, url, pubkey, admitted_at (§7)
```

**Completed work moves to `archive/`.** A feature that reaches `merged` or
`wontfix` is moved — same file, same schema, same id — into the month it
completed in. Three reasons, in order of weight:

1. **The hot path stays small.** Every `forgectl` invocation reads the active set.
   A repo with 2,000 finished features should not pay for them on every
   `show-plan`. Directory size is the cost model here, so the fix is fewer
   entries, not a faster parser.
2. **It is the natural retention boundary.** Pruning, or splitting the plan
   repo's history, operates on whole month directories rather than on a
   predicate over file contents.
3. **Completion date is the axis people actually search.** "What shipped in
   August" is a directory listing.

Partitioned by **completion** date, not creation: archiving is triggered by the
merge, and it is the question the layout should answer cheaply.

The schema does not change across the boundary, so a reader that globs both
`features/*.yaml` and `archive/*/*/features/*.yaml` sees the whole history with
no special case, and ids stay globally unique so `forgectl show-feature <id>`
resolves wherever the file lives. Archiving is a move plus a commit, inside the
same one-commit-per-invocation transaction as the merge that caused it.

**Format: YAML.** Specs are hand-edited prose and YAML carries block scalars
well; the parser is the maintained `serde-saphyr`. Two disciplines make it
safe as a machine-written store: the writer always quotes scalars and uses
block scalars for prose (no `no`/`on`/`1.10` surprises), and — more
important — **human-edited and machine-churned fields never share a file**:
derived state is not in the plan files at all (§3), so a `sync-all` never
rewrites a file a human is editing.

A mutation is an edit plus a commit; the commit is the transaction; **one
commit per `forgectl` invocation**, however many files it touches. `forgectl status`
reads the checkout — tens of small files, sub-millisecond, faster than
opening SQLite, no network hop. The in-memory `Database` model and every DAG
algorithm in `forge-core` stay as they are; only load/save changes.

**Migrations** become: `plan.yaml` carries a format version; forgectl upgrades
files forward and commits; every old version stays readable at its own
commit forever. `forgectl export`/`import` survive as thin shims.

**Same-host concurrency:** a `flock` on the plan checkout, held across
mutate-and-commit *and* across fetch-and-merge (§5), so two `forgectl` processes
on one box serialize and sync never merges into a dirty tree. This replaces
the `(mtime, len)` stamp check, which was never airtight.

### 2. Ephemeral state lives in per-node ref namespaces, not commits

Claims and CI-in-progress churn; a commit per change is absurd. They live in
**refs**, which are cheap, create no history, and fetch like anything else —
with one rule learned in review: **refs do not merge, so every node writes
only its own namespace.**

```
refs/forge/<node-id>/claim/<feature-id>     → blob {agent, since}
refs/forge/<node-id>/ci/<sha>/<workflow>/<step> → blob {status: in_progress, since}
refs/forge/jobs/<job-id>                    (code repo) → the commit a CI job runs at
```

Every node reads every namespace and evaluates locally ("who holds `foo`?" =
fold over all `refs/forge/*/claim/foo`, honouring acks and expiry per §5). A node never
writes another's namespace; the forced command in §7 enforces that
mechanically. This is Radicle's per-peer layout, and it is what makes
multi-writer refs sound.

**Heartbeats and capacity are not refs.** Liveness changes every few seconds
and would churn packed-refs on every peer forever. They are answered by a
direct probe — `ssh <peer> forgectl peer-status` returns `{node, labels,
slots_total, slots_free, load}` — which is cheap, leaves git alone, and is
trivially what a scheduler wants to ask. Claims stay in refs because they
must survive a restart; liveness is, by definition, what doesn't.

**CI logs and agent transcripts are neither.** They are JSONL files on the
node that produced them, one event per line, fetched on demand (`forgectl ci log
<run-id>` → ssh to the executing node, stream). Git is wrong for append-only
bulk on every axis; this is the standard status/log split every CI system
makes.

They are written straight into a date partition:

```
<state-dir>/<repo>/logs/ci/<YYYY>/<MM>/<DD>/<run-id>.jsonl
```

`<repo>` is the *repository*, named after the plan store that ledgers it
(`<x>.plan` → `<x>`), not after the checkout a command was run from. A
repository is worked in several linked worktrees at once here, and `git
rev-parse --show-toplevel` answers whichever of them you are standing in — so
naming the segment after the checkout gives one repository a log root per
worktree, and then "one root" is false, `grep -r` misses whatever an agent
recorded from a worktree, and a worktree that is later removed strands a log
root nothing will ever prune. The store is what every worktree of a repository
shares.

Unlike plan files, logs are **born into their final directory and never move**.
A run finishes in minutes, so an "active then archived" split would buy nothing
and cost a second write. The date partition *is* the archive, and rotation is
therefore retention applied to whole day directories — the cheapest possible
operation, and one that never has to read a file to decide.

Two properties are load-bearing and constrain the implementation:

- **Plain JSONL, uncompressed, under one root.** `grep -r` across every log the
  node has ever written must keep working, because that is how an agent
  actually debugs "has this flake happened before?". Compression breaks the
  one interface that matters, so it is off by default; where retention enables
  it, it applies only to partitions older than the grep horizon, and `forgectl ci
  grep` reads both forms so the answer never depends on a file's age.
- **Retention is a policy, not a script.** Expressed in config (§4) as a number
  of days, enforced by forgectl. A cron job with `find -delete` is how a
  retention rule ends up deleting the run someone is reading.

Cross-run *search* beyond grep, if ever needed, is a local index over the
JSONL — derived, throwaway.

### 3. Sync facts, not derivations

`Feature` today carries `draft`, `mergeable`, `branch_behind`, lifecycle
`status`. All are computable from the branch ref plus CI results. Once refs
and results sync, **each node recomputes them locally and they are never
merged.** This removes the entire derived-cache slice from the merge driver
and from the plan files.

| Synced between nodes | Via |
|---|---|
| Plan: features, groups, deps, specs | plan repo files, fetch + merge |
| Project config | `.forgectl.yaml`, committed in the code repo |
| CI result records | plan repo files, append-mostly |
| Branch refs, trunk | code repo refs; trunk via the arbiter (§5) |
| Claims, CI-in-progress | `refs/forge/<node-id>/*` |
| Roster | plan repo files |

| Local to a node | Why |
|---|---|
| Derived status, `draft`, `mergeable`, `behind` | recomputed from synced facts |
| Heartbeat, capacity | probed, not stored |
| CI / agent logs | bulk; fetched on demand |
| Flow executions, spend, `select_history`, remediation attempts | per-loop runtime |
| Worktrees, slot semaphore, local index, global config | physical to the host / operator |

### 4. Configuration: two layers, both YAML

**Global**, per operator, never committed — `~/.config/forgectl/config.yaml`
(XDG): node key path and label (§7), default agent name, default sandbox
image, credential *pointers* (env var names, never values), state-dir
location, optional `cluster.secret_env` for unattended joins.

**Project**, committed at the code repo root — `.forgectl.yaml`: trunk
branch, CI workflow(s) and which steps are *required* for merge, sandbox
image, bootstrap `peers:` (§7), trunk arbiter (§5), `forge-protocol-version`
(§8), plan repo location/name. Committed so any clone on any node finds it;
secrets stay out, on git's own `.gitmodules`-plus-credential-helper split.

**Precedence:** CLI flag → env → project → global. Some keys are global-only
(identity, credentials), some project-only (trunk, workflow); a key valid in
both is overridden by project. `set-ci-command`/`set-default-branch` stop
being database writes and become edits to a committed, reviewable file.

### 5. Sync, merge, arbitration

**Sync.** On every local mutation and on a timer, a node fetches both repos
from each known peer (the roster, not just the bootstrap list) and merges the
plan under the flock. One-file-per-entity means concurrent edits to
*different* entities merge textually with no conflict.

**Merge driver.** The same entity edited on two nodes needs a semantic merge,
which forgectl owns because it owns the format. With derivations excluded
(§3) the surface is small:

| Field class | Rule |
|---|---|
| Spec prose (problem, handoff, goal) | last-writer-wins by commit time; tiebreak by node id |
| Lists (criteria, test plan, touchpoints, surfaces) | set union, order from the later writer |
| Structure (deps, membership, group config) | union of edges; a cycle rejects the merge with a named conflict |
| Scalars (risk, kind) | last-writer-wins |
| CI results | never conflict — keyed by (sha, workflow, image), append-only |
| Roster | add-wins; a removal wins over a concurrent re-add only if it is later |

This is exactly the `Evaluate` trait in the COB pattern (open question 1).

**The exact conflict-capable field list (`plan-merge-driver`, implemented).**
The table above described categories; this is the field-by-field reading of
it against the `Feature` struct as it actually exists, resolved once so the
driver's scope is settled rather than re-derived per reader. A plan file
(`crates/core/src/plan/schema.rs`'s `FeatureFileV1`) carries exactly the
**fifteen authored `Feature` fields** — everything else on the in-memory
`Feature` (`branch_sha`, `merge_commit`, `draft`, `mergeable`,
`branch_behind`, the claim pair, all five `ci_*`, both `review_*`) is derived
and never reaches a plan file at all, so it never conflicts by construction:

| Rule | Fields |
|---|---|
| Prose, last-writer-wins by commit time, node id tiebreak | `problem`, `agent_handoff` |
| Lists, set union, order from the later writer | `acceptance_criteria`, `test_plan`, `expected_touchpoints`, `test_surfaces` |
| Structure, union of edges, self-cycle rejected | `dependencies` |
| Scalars, last-writer-wins | `branch_name`, `kind`, `risk`, `spec_quality`, `adhoc`, `bumped_now` (two more scalars, the parallel flag and parallel group name, were removed at plan format 6; see [decisions.md](../decisions.md), 12 November 2026) |

Two things learned by actually building this, that the table above does not
say and that the implementation depends on:

- **Not every cycle can be caught in the same place.** A dependency cycle
  formed by *two different feature files* (A gains a dependency on B in one
  branch, B gains a dependency on A in the other, neither branch touching the
  other's file) is never even offered to a merge driver — confirmed against
  real git: a per-file 3-way merge where only one side touched the path
  resolves with no content merge and no driver call at all, for either file.
  So `plan-merge-driver`'s own per-file check can only catch a feature
  depending on itself; a cycle spanning more than one file is caught by a
  second, whole-graph check (`forge_core::plan::sync_plan_from`) run once
  after `git pull` succeeds, over the fully merged plan — the only point in
  the pipeline that ever sees more than one file at a time. A cycle found
  there means git's own opinion of the merge (clean, exit 0) disagrees with
  the plan's, so the merge commit is undone with `git reset --hard` back to
  the pre-pull tip (`git merge --abort` does not work by that point — the
  merge is already committed, not mid-flight).
- **The roster's "removal beats a concurrent re-add" half cannot be
  implemented as a merge driver at all.** That race is a delete on one side
  and a modify on the other, and git resolves *dispatch* for a modify/delete
  conflict before any `merge=<driver>` attribute is ever consulted — the path
  is left conflicted with whatever content it already had, no driver called.
  Confirmed empirically with a driver that logs every invocation: it never
  fires for this shape. `plan-merge-driver` therefore only implements the
  half of the roster's policy that *is* a content conflict — two nodes
  admitting the same id with different keys before either has seen the
  other's commit (an add/add, which git *does* route to the driver, with an
  empty ancestor) — resolved the same way a scalar field is. The
  remove-vs-re-add race is left as git's ordinary conflicted-file behaviour
  until a mechanism above the merge driver (one that inspects the leftover
  `git status` after a merge and decides from commit times) is built; none
  exists yet, and this is recorded rather than silently assumed away.

**Claims: acknowledged before work starts; lease by liveness.** A claim is
provisional until the fleet acknowledges it, so the loser of a race never
starts working. The protocol, over the same direct ssh channel as
`peer-status` (milliseconds, not sync cadence):

1. The node writes its own `refs/forge/<self>/claim/<task>` → `{agent,
   since: t}` — the durable record.
2. It sends `claim(task, self, t)` to every peer in the roster.
3. A peer **acks** unless it has already acked an *earlier* claim for that
   task, or holds its own pending claim with an earlier `t`; then it
   **nacks with the winner's id**. Equal `t` breaks by `hash(task ‖ node)`.
   This is the only tiebreak, applied once, deterministically, at ack time.
4. The claim is **held** once every peer reachable within `T` (seconds) has
   acked; peers that do not answer are skipped and marked suspect.
5. On any nack: delete the ref, re-select. No work was started.
6. **Lease = liveness.** A claim is valid while its owner answers
   `peer-status`. An owner unreachable for `X` (minutes) has **expired**: its
   claim refs are ignored and any node may claim from step 1. There are no
   renewal ticks — node liveness is the renewal — and a node releases the
   claims of any local agent that dies.
7. An owner returning after expiry tries to renew, is nacked with the new
   holder, and aborts. For CI steps that is free (results are keyed by
   (sha, workflow, image) and idempotent); for feature work the branch push
   is serialized by git, so the cost is wasted effort on the returning side,
   bounded by `X`.

`T` and `X` are per task kind — a CI step's `X` can be short, a feature's
longer. **Known limit:** under a partition each side sees the other as
unreachable, and both may hold the same task until it heals. With two nodes
there is no quorum to prevent that; it is acceptable because trunk is
serialized by git and CI results are idempotent (the third fact), so the
cost is bounded waste, never a corrupted plan — and it is why `X` is minutes,
not seconds.

**Trunk: one configured arbiter per repo.** `.forgectl.yaml` names the node
whose trunk ref is canonical. `merge-feature` on any node pushes trunk
*there* with `--force-with-lease` semantics; everyone else mirrors. This is
how git itself has always worked — "distributed" never meant "no blessed
repo" — and trunk merges are rare enough that it costs nothing. The role is
a line of per-repo data, so nodes stay isomorphic; it moves by editing the
file. If the arbiter is down, merges queue and everything else proceeds. A
fully leaderless trunk (sharded: `hash(key) mod N` picks the arbiter per
ref) is possible and recorded as an open question; it is not needed for two
nodes.

### 6. CI fan-out

The scenario that started this: a node with five container slots wants five
more. The *unit* of CI work is a `run` step of a flow (see the DSL document);
`ci_command` is the one-step special case.

| Problem | Design |
|---|---|
| Scheduling | **Pull.** Every node runs a `ci-worker` loop that claims queued steps whose `runs-on` labels it has and for which it has a free slot. Self-scheduling balances load; a dead node's in-progress refs expire and the step re-queues. |
| Execution | **`forgectl ci-exec`**, stateless: `(sha, step, image) → (conclusion, counts, duration, log)`. Makes a worktree at the SHA, runs the step in the sandbox container, writes JSONL, cleans up. No plan access required. |
| Tree transport | The step record carries `(sha, ref, source_node)`. **A step is never queued until its SHA is reachable from every peer**: the enqueuing node pushes `refs/forge/jobs/<id>` to peers first, then writes the queue entry. Named refs, so `uploadpack.allowAnySHA1InWant` is never required. |
| Capacity | Each node owns a **slot semaphore** (`flock`-held slot files); `ci-exec` acquires or returns `busy` immediately. Slots and labels are reported by the `peer-status` probe. One node can serve several callers without coordination. |
| Results | `ci/<sha>/<workflow>/<step>.yaml`, keyed by **(sha, workflow definition hash, image digest)** — the same SHA under a different workflow or image is a different test — committed by the executing node and synced like any file. `check-merge-ready` on any node reads the *required* steps' conclusions. |

The executor seam is independent of the scheduler: a dev machine can also
dispatch to `ci-exec` directly over ssh (push model) with none of the sync
machinery — a useful stepping stone and a degraded mode if sync is down.

**Implemented (`ci-worker-pull-loop`), and where it reads narrower than the
table above.** `forgectl ci-enqueue` and `forgectl ci-worker` are real, in
`forge_core::ci_queue` and `forge_ci::worker`. Three places the landed shape
is a specific reading of what is sketched above, recorded the same way
`plan-merge-driver`'s own addendum resolves §5's field table against the real
`Feature` struct:

- **The claim task, not a second ref shape.** The table's `refs/forge/
  <node-id>/ci/<sha>/<workflow>/<step>` namespace was never built as its own
  thing — a queue job's *claim* goes through `crate::claim_ack`'s existing
  `refs/forge/<node-id>/claim/<task>`, with `task` set to the job id. §5's
  protocol is generic over "a feature id, or a CI step" already; this is that
  genericity used, not a parallel mechanism next to it.
- **Peers are still named explicitly, not discovered.** §7's roster and
  pairing gate discovery in the design, but neither has been wired into
  `ci-worker`'s job-fold or `ci-enqueue`'s peer-repo push — both take
  `--peer`/`--peer-repo <node-id>=<path>`, the same explicit-address-book
  shape `node claim`/`who-holds`/`sync-plan` already use, for the same reason
  those commands do (see §7's own note that discovery is unimplemented).
- **`workflow_hash` is folded from the queued step's own serialized
  definition**, not from `Config::ci_workflow_hash()` — a scheduled step is
  not necessarily this project's one `ci_command`, so there is no single
  project-level workflow definition to hash. The key shape in the Results row
  above — `(sha, workflow, hash, image)` — is unchanged; only what feeds the
  hash for a queue-originated result differs from a `run-ci`-originated one.

### 7. Identity, admission, discovery

**Identity is a per-node Ed25519 key.** `forgectl node init` generates it; the
**node id is the key's fingerprint** — stable, globally unique without
coordination, unforgeable without the private key. The human label (`vm-b`)
is an alias in config, never the id. The same key is the node's ssh key for
peer traffic and signs its plan/CI commits (git's native `gpg.format=ssh`),
so `forgectl` can say *which node* produced a result — attribution, not defense
(see trust below). Agent id = `<node-id>/<agent-name>`, with a generated
per-process nonce when no name is given, so the old `unidentified` collision
becomes impossible rather than discouraged.

**Admission is a one-time pairing code** (the Tailscale / Syncthing shape),
not a long-lived secret:

```
bob$   forgectl node pair
       Pairing open for 10m on 127.0.0.1:7432 — on the joining node run:
         forgectl node join forge@bob:/srv/forge/ctl --code 7QF3-K9X2-MN4P-B8RT-SHA256:aB3d…
alice$ forgectl node join forge@bob:/srv/forge/ctl --code 7QF3-…-SHA256:aB3d…
       Paired with vm-bob. Roster updated; syncing.
```

`pair` opens a listener (std `TcpListener`, no new dependency) with a
**128-bit random code concatenated with bob's own fingerprint** — that
suffix lets alice verify she is talking to the intended node without a
PAKE. `join` sends `{alice_pubkey, HMAC(code, alice_pubkey)}`; bob verifies,
answers with his pubkey signed over alice's; alice checks it against the
fingerprint in the code. Bob adds alice's key to `authorized_keys` under a
**forced command** (`forgectl git-serve`: only `upload-pack`/`receive-pack` on
forge repos, and writes only to `refs/forge/<alice-id>/*`) and commits
`peers/<alice-id>.yaml` to the roster. The listener **closes after one
successful claim or the TTL**. Defaults: loopback bind (the operator reaches
it via the ssh access they already have, `ssh -L 7432:127.0.0.1:7432 bob`;
`--listen 0.0.0.0` is the explicit opt-in), 10-minute TTL, single use. Since
admission is the *only* gate, those properties are the security, not
niceties.

**Unattended admission** (cloud-init, fleet automation) may instead use a
shared secret named by `cluster.secret_env` in global config: the joiner
presents `HMAC(secret, pubkey ‖ timestamp)` to any peer. The secret is used
for admission only — never stored in any file, never HMAC'd onto traffic —
and a node joins by exactly one of the two doors. Rotating it stops new
joins; it does not affect admitted nodes.

**Trust is uniform and fleet-wide.** Pairing with any one node admits to the
whole fleet; there are no tiers and no bilateral relationships. Any node can
admit. Revocation is removing the roster entry — every node drops the key on
its next sync. Namespace ownership (§2) is kept for *correctness* of
multi-writer refs, not out of suspicion; among trusted peers it is the only
restriction the forced command applies.

**Discovery is gossip over the roster.** `peers/<id>.yaml` carries id,
label, URL, pubkey; a node learns the fleet from whichever peer admitted it
and thereafter from sync. The `peers:` list in `.forgectl.yaml` is
**bootstrap seeds** — enough to find the fleet from a fresh clone — not an
authoritative list: a URL whose key is not in the roster is refused, like an
unknown `known_hosts` entry. Liveness comes from the `peer-status` probe.

**Single-player** needs none of this: `init` still generates the key, so a
later `join` is a config change rather than a re-identify; nothing checks it
until there is a peer.

### 8. Versions across the fleet

Per-file format versions (§1) cover *data*. Two nodes on different forgectl
builds must also agree on the *protocol* — ref layout, step-outcome shape,
merge rules. `.forgectl.yaml` carries `forge-protocol-version`; `peer-status`
reports it; a node refuses to sync with a peer on an incompatible version
and says so, rather than half-merging. This is what makes "survives
migrations" true across two nodes and not only on one.

### 9. Operations

- `forgectl node init | pair | join | list | remove` — identity and roster.
- `forgectl peers` — roster plus live `peer-status` for each.
- `forgectl ci log <run-id>` — stream a log from the node that has it.
- Garbage: `refs/forge/jobs/*` are deleted by the executing node when the
  step concludes; CI results older than N merged trunk commits are pruned by
  a periodic `forgectl gc`; claim refs are deleted on release and ignored when
  their node's heartbeat is stale.
- Any clone is a backup of the plan; ephemeral refs are not backed up, by
  design.

### 10. Trust

A CI result from a peer is trusted exactly as much as a local one —
`check-merge-ready` does not distinguish, and signing exists so it *could*
attribute, not so it must verify. Code never leaves the set of nodes the
operator admitted; a hosted origin, if wanted, is just another peer that
also receives trunk. Byzantine peers are a non-goal.

## What this replaces

| Today | After |
|---|---|
| `.forgectl.db` (bincode, whole-file rewrite) | `<repo>.plan.git` checkout (YAML, one commit per invocation) |
| `SCHEMA_VERSION` hard-refusal | per-file format version, forward-migrated in commits; protocol version for sync |
| `(mtime, len)` stamp check, `.forgectl.db.tmp` race | `flock` on the plan checkout; git merge across nodes |
| `claimed_by`/`claimed_at`, 4h lease, `unidentified` fallback | `refs/forge/<node-id>/claim/*`, agent id `<node-id>/<name>`, expiry by probe |
| `FORGECTL_AGENT` optional | node key + agent name / nonce |
| trunk pushed to GitHub after merge | trunk pushed to the configured arbiter peer; origin optional |
| `ci_command` run where `run-ci` was invoked; result keyed by SHA | `run` steps of a flow, pulled by any node with capacity; keyed by (sha, workflow, image) |
| `set-ci-command`, `set-default-branch` write the DB | edits to `.forgectl.yaml` |

Tickets superseded or reframed: `migrate-off-bincode`, `db-concurrency-locking`,
the residual of `schema-migration-or-export`, the `unidentified` gap in the
claim/lease work, the re-verify-at-merge and configuration-digest halves of
`gate-sha-binding`, and the tree-transport half of any CI-distribution design.

## What this does not change

- `forge-core`'s in-memory model and every DAG algorithm.
- "Status is derived from git and CI, never claimed." Strengthened.
- One `forgectl` binary, one plan per repo, path resolution from the git common
  dir — now resolving to the plan repo's checkout.
- The README's "no server" stance: no daemon, no API. `sshd` was already
  there; the forced command is a restriction on it, not a service.
  *Amended 2026-09-03:* one per-node daemon now exists, `flowd`
  ([`flowd.md`](flowd.md), revision section). It is node-local, holds no
  cross-node state and answers no remote query, so every property this
  document derives from isomorphic, coordinator-free nodes is unchanged;
  only the literal "no daemon" is no longer true. "No API" survives in the
  sense meant here: flowd exposes no status or query surface, only
  `RunStep` and `Gate` requests over a local unix socket.
  *Amended 2026-09-24 (`flowd-v2-decisions-recorded`):* Cross-node CI evidence is
  exchanged via signed Ed25519 execution receipts (`docs/flowd-transports.md` §7.2,
  §11) carried byte-for-byte in git fact sync, rather than requiring a central
  build coordinator. Communication with flowd uses gRPC over server-authenticated
  TLS (`docs/flowd-transports.md` §11). The isomorphic, coordinator-free node model
  remains fully preserved.
  *Amended 2026-12-22 (`ctl-hosted-plan-adapter`):* Platform owns the hosted forge
  and is ctl's customer (Owner decision, 22 December 2026, recorded in
  `docs/prototypes/forge-prototype-plan.md` section 3). The engineering choice that
  follows: a node that serves a hosted project may run `forgectl-hosted-plan`, one
  loopback HTTP program for one project's plan. It is optional. It holds no state of
  its own, because every answer is read from the plan store and every write is an
  ordinary save under the store's lock and compare-and-swap. A node without it is
  unchanged. "`forgectl serve` … Out" above still stands for a status daemon per repo.

## Phasing

Each phase is a strict improvement on its own and single-player-safe. Phase
numbers interleave with the DSL document's; the combined order is under
[Combined roadmap](#combined-roadmap).

1. **Plan as files.** YAML layout, loader/writer, `flock`, format version,
   `.forgectl.yaml` + global config. Replaces bincode. No sync yet.
2. **Identity.** `node init`, keypair, agent ids; `(host, agent)` language
   gone everywhere.
3. **Executor seam.** `forgectl ci-exec` + slot semaphore + `peer-status`.
   Usable over ssh from one machine to one VM before any sync exists.
4. **Multi-node test harness.** Two nodes on one machine = two state dirs +
   bare repos with `file://` remotes. Built *before* sync, not after; if two
   nodes can't be expressed cleanly here, stop and rethink.
5. **Per-node refs + acknowledged claims + liveness leases**, in the harness.
6. **Peer sync.** Roster, pairing, forced command, fetch loop, semantic
   merge, protocol version, `node`/`peers` commands.
7. **Trunk arbiter + CI queue.** Scheduled `run` steps pulled by
   `ci-worker`; results keyed by (sha, workflow, image); required checks.
8. **Docs.** `architecture.md` persistence, concurrency, capabilities
   (identity is separate from capability: a known node can still be denied
   a gate-family command by flowd's policy; the `spec`/`plan`/`replan`
   families were removed on 4 November 2026, see `capability-grants.md`),
   sandboxing; plugin skill for the multi-node loop.

## Combined roadmap

The two documents' phases, interleaved so that storage and DSL work never
touch `forge-core` at the same time, with the ledger tickets each step closes.

| Step | Work | Closes / supersedes | Depends on |
|---|---|---|---|
| 0 | DSL consolidation: one evaluator in `forge-flow`, precedence fixed, dead code gone (DSL 1) | `flow-condition-precedence`; the evaluator half of `remove-duplicate-stale-core-methods` | — |
| 0 | Exit-code truthfulness; capability gating of merge/gate setters | `propagate-operation-failures`; half of `gate-sha-binding` | — |
| 1 | Plan as files + config layering + flock (MM 1) | `migrate-off-bincode`, `db-concurrency-locking`, residual `schema-migration-or-export` | — |
| 2 | Outcome model, `run` steps, `ci-exec`, slot semaphore, `peer-status` (DSL 2, MM 3) | `ci-zero-tests-blocks-merge` | 0 |
| 3 | Identity (MM 2); multi-node harness with `file://` peers (MM 4); per-node refs, acknowledged claims, leases (MM 5) | the `unidentified` gap; the group-blocker half of `scheduling-nondeterminism` | 1 |
| 4 | Peer sync: roster, pairing, forced command, merge driver, protocol version (MM 6) | — | 3 |
| 5 | Scheduled mode + `runs-on`, `ci-worker`, results keyed by (sha, workflow, image), trunk arbiter, required checks (DSL 3, MM 7) | re-verify-at-merge half of `gate-sha-binding` | 2, 4 |
| 6 | Actions-shaped surface, shim table, `ci lint`/`import`, this repo's `ci.yml` converted (DSL 4) | — | 5 |
| 7 | `workctl` on the shared engine; definitions as files; registry → cache (DSL 5–6); docs (MM 8) | — | 0, 1, 5 |
| ∥ | `docker-sandbox-git-isolation` and `gh-compat` proceed independently; `pr checks` gets better data after step 5 | — | — |

Steps 0–2 are low-risk and valuable even if multimaster never ships. Step 3
is the cheap gate before the expensive steps: if two nodes cannot be
expressed cleanly in the harness, stop and rethink before writing a merge
driver. Prototypes to run before step 4: per-node refs and the claim/ack protocol
in the harness; a `radicle-cob` `Feature` evaluator; the exact list of
conflict-capable plan fields.

## Decisions at adoption

Adopted 2026-08-22. Each question that gated later work is settled here; two are
deliberately deferred, with the trigger that reopens them named rather than left
implicit.

1. **Adopt `radicle-cob`, or only its design? — The design only.** Decided
   without the prototype, because the prototype would have measured the wrong
   thing. The question is not whether its evaluator is ergonomic; it is that the
   crate is coupled to radicle's identity, storage and ref layout, and we have
   already committed to our own (§7: per-node Ed25519 identity, pairing codes, a
   gossiped roster). Adopting the crate means adopting that model. We take the
   `Evaluate` pattern — a typed fold over change commits — and own the storage.

2. **Leaderless trunk? — No. Configured per-repo arbiter.** Sufficient for the
    two-node case that motivated the work. Reopen when "either node can die and
    nothing stalls" becomes a real requirement rather than a nice property;
    sharded arbitration is the next step and it is not free.

    **Implementation (trunk-arbiter, 2026-08-30):** `.forgectl.yaml:arbiter` names the
    node whose trunk ref is canonical — per-repo data, not an install property, so
    nodes stay isomorphic and the role moves by editing the file. `merge-feature`
    on any node pushes trunk to that arbiter with `--force-with-lease` against the
    pre-merge tip; a stale lease reports "trunk moved" and re-runs the merge
    check rather than overwriting the winner, and exactly one of two concurrent
    merges lands. If the arbiter is unreachable the merge queues locally
    (`.git/forgectl/arbiter-queue/<id>`) and reports why while claiming, CI and
    planning proceed — an outage does not stall the loop. The alternative —
    fully leaderless sharding via `hash(key) mod N` — is deliberately not built
    here; it costs a routing table, per-ref quorum and a migration, and the
    two-node arbiter already gives the required serialization with the simple
    repair of editing the one line in `.forgectl.yaml`.

3. **Plan repo beside the code repo, or an orphan branch inside it? — Beside,
   as assumed.** Isolation and clean history outweigh one-repo convenience, and
   the archive layout (§1) makes the plan repo's history worth keeping separable.

4. **Sync cadence? — Timer, with a `post-receive` hook as an optimisation.**
   The timer is the correctness story and must work alone; the hook only
   shortens latency. Claims no longer depend on either, since they are
   acknowledged over the direct channel (§5).

5. **Merge-driver scope. — Fifteen conflict-capable fields, not "fewer than
   ten".** Enumerated from the `Feature` struct rather than estimated:

   ```
   problem              dependencies       expected_touchpoints
   branch_name          (parallel flag)    test_surfaces
   acceptance_criteria  (parallel group)   adhoc
   test_plan            kind               bumped_now
   agent_handoff        risk               spec_quality
   ```

   The two bracketed fields were removed at plan format 6
   ([decisions.md](../decisions.md), 12 November 2026); the count below is
   the one taken when this was written.

   Of 31 fields, 13 are derived and never written to plan files (§3), 2 are
   ephemeral and live in refs (§2), and `id` is the filename. The estimate was
   low by half, which matters because the merge driver's cost scales with this
   list — `plan-merge-driver` should be re-risked against 15, not 10.

6. **Local index? — Not now.** No index at realistic sizes. The constraint
   stands: the design must not preclude a derived SQLite index later.

7. **Large CI output? — On-demand only, as assumed.** Reinforced by the dated
   log partitions in §2: logs already live under a path a peer can fetch by run
   id, so copying them into refs would duplicate bulk for no gain.

### What adoption does not settle

Delivery order. E1's foundations remain worth doing on their own merits and are
not gated by this decision; E4 through E7 only pay off once a second node is
under real load. Adoption fixes the design, not the sequence.

## Non-goals

- Replacing git as the code store, or a code-hosting UI.
- Byzantine fault tolerance. Peers are admitted by an operator and trusted.
- Cross-repo queries or a global view across many plans.
- Offline-first editing with long partitions. Nodes are assumed connected;
  the merge driver handles short races, not week-long divergence.
- Cross-node CI cache sync. Warm node wins the job; that is enough.
