# Sharp Workspace: One Contract, Two Backends

_Status, 2026-10-14: design. Nothing in this document is built. It extends [`git-backed-design.md`](./git-backed-design.md) §11 and replaces its non-atomic cross-member landing._

## 1. The decision

Owner decision, 2026-10-14: an organisation's agents share one **workspace**. The workspace is two things at once. It is the monorepo projection of every member repository. It is also the messaging layer through which agents on separate machines learn what the others are changing, early enough to avoid a conflict instead of resolving one.

The correct backend for the workspace is Postgres. A git repository on a dumb remote is the poor man's backend: it works anywhere a git remote works, with no database to run, at lower speed and smaller scale. The two backends are swappable behind one contract. A workspace picks its backend by URL.

What the decision does not change:

- **Code stays in git in both backends.** Member repositories, their objects, their trunks, footprint notes and episodes stay exactly as `git-backed-design.md` describes. The workspace backend stores the manifest, events, claims and the landing log. It never stores a blob of source code. Events and manifests name code only by git object id.
- **A single repository needs no workspace.** Every verb of `git-backed-design.md` §10 keeps working with no workspace configured.
- **The `sharp` binary stays standalone.** The git backend is built in. The Postgres backend is a cargo feature (§7).

This decision revises `git-backed-design.md` §1 for the workspace layer only. "No database" still holds for a repository. It no longer holds for an organisation that wants the fast backend.

## 2. What the workspace holds

| Record   | What it is                                                                                            | Lifetime                            |
| -------- | ----------------------------------------------------------------------------------------------------- | ----------------------------------- |
| Manifest | One version of the organisation: each member's name, URL and commit. The projection is built from it. | Durable, append-only history        |
| Event    | One fact an agent publishes about its work in progress, such as a symbol it read or a rename it made. | Ephemeral, dropped after the task   |
| Claim    | An exclusive hold on a named resource, such as a migrations directory or a lockfile.                  | Until released or expired           |
| Landing  | The record that one manifest version replaced another, with its change id and released claims.        | Durable, it is the manifest history |

Members are listed in the manifest itself, with their dependency graph (§3.1). There is no separate member registry.

## 3. The contract

Both backends implement one Rust trait, `WorkspaceBackend`. The semantics below are identical in both. A client that works against one works against the other. Backends may differ only in latency, throughput and retention beyond the minimum stated here.

```rust
pub trait WorkspaceBackend {
    /// Current manifest and its version token.
    fn head(&self) -> Result<Head, WsError>;
    /// Manifests after `since`, oldest first.
    fn history(&self, since: Option<&Version>, limit: usize) -> Result<Vec<Landing>, WsError>;
    /// Append events to the caller's own stream. Never contends with another agent.
    fn publish(&self, agent: &AgentId, events: &[Event]) -> Result<(), WsError>;
    /// Events after `cursor` from every stream. Waits up to `wait` when there are none.
    fn poll(&self, cursor: &Cursor, wait: Duration) -> Result<(Vec<Event>, Cursor), WsError>;
    /// Take every resource or none. Fails with the current holders when any is held and live.
    fn claim(&self, holder: &AgentId, resources: &[Resource], deadline: Deadline) -> Result<(), WsError>;
    /// Release resources the caller holds. Releasing an absent claim is not an error.
    fn release(&self, holder: &AgentId, resources: &[Resource]) -> Result<(), WsError>;
    /// The commit point of a landing (§3.4). All of it happens or none of it does.
    fn land(&self, txn: &LandingTxn) -> Result<Landing, WsError>;
    /// Remove streams and claims whose deadline passed (§3.5).
    fn reap(&self, now: Timestamp) -> Result<Reaped, WsError>;
}
```

The trait is synchronous, like gitlib. `WsError` has one variant per exit code of `git-backed-design.md` §10: a lost compare-and-swap is exit 3, a held claim is exit 2.

### 3.1 The manifest

A manifest is canonical JSON: members sorted by name, each with `name`, `url`, `commit`, and `depends_on`, a list of member names. Its **content hash** is the SHA-256 of those bytes. The content hash is the manifest's identity in both backends. It survives a move from one backend to the other.

A **version token** is opaque to clients. The git backend uses the manifest commit id. The Postgres backend uses a sequence number. Clients compare tokens only for equality and pass them back unchanged.

`depends_on` gives the workspace the idea a Cargo or pnpm workspace has. It sets the gate's scope: a change to a member re-gates that member and its dependents. It sets the order in which members catch up (§3.4).

### 3.2 Events

An event is one JSON object, at most 4 KiB:

```json
{ "v": 1, "agent": "…", "task": "<episode id>", "seq": 17,
  "base": "<manifest content hash>", "time": "2026-10-14T09:00:00Z",
  "deadline": "2026-10-14T09:05:00Z", "kind": "op", "body": { … } }
```

| `kind`      | `body`                                                                                                     |
| ----------- | ---------------------------------------------------------------------------------------------------------- |
| `start`     | change id, declared paths                                                                                  |
| `read`      | symbols the agent depends on: `member/path::qualified::name`, the blob id it read, a hash of the signature |
| `op`        | a replayable edit on one symbol, from a base blob id (§3.3)                                                |
| `wip`       | a member commit id holding work in progress, pushed to that member, for a client that needs the content    |
| `heartbeat` | nothing; it moves the stream's deadline                                                                    |
| `finish`    | status, and the change id if it landed                                                                     |

Guarantees in both backends:

- **Per-agent order.** Events from one agent arrive in `seq` order. There is no order across agents. A client must not depend on one.
- **At least once.** A client may see an event twice. It deduplicates by `(agent, seq)`.
- **Bounded size.** Payloads never carry source code. A client that needs content fetches the `wip` commit from the member.
- **Retention.** A stream lives until its agent's `finish` plus a grace period, or until its deadline passes. The durable record of the work is the episode in the member repository, not the event stream.

The **cursor** is opaque. The git backend's cursor is the tip of each stream it has seen. The Postgres backend's is one sequence number.

### 3.3 Operations an agent can replay

An `op` names a change another agent can apply to its own work without seeing the author's files. Version 1 has the five kinds the confound corpus shows git getting wrong:

| Op                 | Body                                    | Corpus case it prevents                 |
| ------------------ | --------------------------------------- | --------------------------------------- |
| `rename_symbol`    | symbol, new name                        | rename with a stale caller (03, 23)     |
| `change_signature` | symbol, old and new signature           | signature change with a new caller (13) |
| `delete_symbol`    | symbol                                  | deleted declaration, new caller (22)    |
| `add_trait_method` | trait, method signature, default or not | trait method, stale implementor (18)    |
| `add_enum_variant` | enum, variant                           | new variant, new match (19)             |

A receiving agent whose `read` set intersects an op applies it to its own tree before its next `write-changeset`. Replay is only defined for these kinds. Two ops on the same symbol from different agents, such as two different renames, are not ordered by the workspace. The receiving agent treats that pair as a dilemma. Any other overlap, an edit to a symbol another agent read, is reported to the agent and never replayed.

### 3.4 Landing

A landing across members has a candidate phase and a commit point.

1. **Candidates.** The agent pushes one commit per touched member to that member's `refs/sharp/pending/<change-id>`. Member trunks do not move.
2. **Gate.** The agent builds the projection of the new manifest locally and runs the gate over the affected members and their dependents.
3. **Commit point.** `land` takes a `LandingTxn`: the expected head version, the new manifest, the claims to release, and the `finish` event. The backend applies all of it at once, or reports a lost compare-and-swap and applies nothing.
4. **Catch-up.** Each member's trunk is fast-forwarded to the commit the manifest names, in dependency order. Any agent may run catch-up, `sharp workspace sync`, because the manifest fully determines it. It is safe to repeat.

The manifest is the organisation's write-ahead log. A member trunk that has not caught up is behind, never wrong. This replaces the ordered, non-atomic landing of `git-backed-design.md` §11, where a refused member left a change half landed.

### 3.5 Time and expiry

Every stream and claim carries a deadline written by its holder. A reaper may remove a stream or claim only after the deadline plus a grace period, by the reaper's own clock. The grace period, default 30 seconds, absorbs clock skew between machines. Both backends use writer deadlines, not a server clock, so expiry behaves the same in both. A holder extends its deadline with a `heartbeat` or by claiming again.

Taking over an expired claim is one compare-and-swap from the old holder's record to the new one. It is never a delete followed by a create.

## 4. The git backend

A workspace repository on any git remote, including GitHub. It holds no source code.

```
refs/heads/main            manifest commits
refs/sharp/live/<agent>    one event stream per agent
refs/sharp/claims/<name>   one claim per resource, name percent-encoded
```

- **Manifest.** The tree of a manifest commit holds one gitlink per member, named by member, plus `workspace.json` with the canonical manifest. A gitlink names a commit without requiring the commit to be present, so pushing a manifest uploads one tree and one commit. The commit message carries the content hash. The previous manifest is the parent. `mono build` expands the gitlinks into subtrees locally, from member clones.
- **Events.** Each publish appends commits with the empty tree to the agent's own ref. The commit message is the event JSON. Only the owner writes its ref, so publishes never contend. A batch of events is several commits in one push.
- **Poll.** One protocol-v2 `ls-refs` request with the `refs/sharp/live/` prefix lists every stream tip. Unmoved tips cost nothing more. Moved tips are fetched with the previous tips as haves, so only new event commits arrive. `wait` is a poll loop with a configurable interval, default 2 seconds.
- **Claims.** A claim ref points to a commit whose message holds the holder and deadline. Taking a free claim is a push with the old value "absent". Taking several is one atomic push. A remote that refuses atomic push cannot host a workspace. GitHub, GitLab and the git daemon accept it.
- **Land.** One atomic push: `main` from the expected version to the new manifest commit, each released claim from its current id to deleted, and the agent's stream advanced by the `finish` event.
- **Reap.** Deleting a ref also checks its old value, so reaping is a compare-and-swap too.
- **Push rule.** Every ref update is fast-forward, create, or a checked delete. The git backend never force-pushes, which keeps `git-backed-design.md` §2.4's minimal surface.

Limits of this backend:

- Every push first receives the remote's full ref list. Live streams and claims must stay few and short-lived. A few hundred refs is the comfortable ceiling.
- All agents push to one repository, so forge rate limits apply to the whole organisation. Publishes should be batched, default every 5 seconds.
- Propagation is push time plus poll interval: seconds, not milliseconds.
- The forge's permissions are per repository. Anyone who can read the workspace sees every member's paths and symbol names in events. One workspace serves one trust domain.

## 5. The Postgres backend

One schema, `sharp_ws`, in a database the organisation runs. Plain SQL, written out in the crate, no macros.

```sql
create table manifest (
  ws text not null, version bigint not null, parent bigint,
  content_hash bytea not null, body jsonb not null, change_id text,
  landed_at timestamptz not null default now(),
  primary key (ws, version));
create table head (ws text primary key, version bigint not null);
create table event (
  ws text not null, id bigserial, agent text not null, seq bigint not null,
  deadline timestamptz not null, body jsonb not null,
  primary key (ws, id), unique (ws, agent, seq));
create table claim (
  ws text not null, resource text not null, holder text not null,
  deadline timestamptz not null, primary key (ws, resource));
```

- **Head.** `update head set version = $new where ws = $ws and version = $expected`. Zero rows updated is a lost compare-and-swap.
- **Publish.** One insert per batch. Agents never write the same rows.
- **Poll.** `select … where ws = $ws and id > $cursor order by id`. `wait` uses `LISTEN` on a per-workspace channel that every publish `NOTIFY`s, so a waiting client wakes in milliseconds.
- **Claim.** In one transaction, insert each resource. A conflict with a live holder rolls the transaction back and returns the holders. A conflict with an expired holder is an update guarded on that holder and deadline.
- **Land.** One transaction: the head compare-and-swap, the manifest insert, the claim deletes, the finish event insert, and a `NOTIFY`.
- **Retention.** The reaper deletes expired events and claims. Manifest rows are never deleted.

The cursor is the largest `id` seen. `bigserial` ids can commit out of order under concurrency, so a poll re-reads a short window behind its cursor and deduplicates by `(agent, seq)`. That is the at-least-once rule of §3.2.

The client is the Postgres wire protocol crate the monorepo already bought, `postgres-protocol`, under a thin layer inside Sharp. `sqlx` is refused by `docs/engineering-strategy.md` §3. Sharp does not import `melt-pg`, because `git-backed-design.md` §2.2 forbids sibling-crate imports (§9 item 2).

## 6. Choosing a backend

`.sharp/workspace.toml` in a member repository names the workspace:

```toml
workspace = "git+https://github.com/acme/workspace.git"   # the git backend
# workspace = "postgres://sharp@db.acme.internal/sharp"    # the Postgres backend
name = "acme"                                             # ws key in Postgres; ignored by git
```

The URL scheme picks the backend. Credentials come from the environment, never the file.

**Moving from git to Postgres.** `sharp workspace migrate --to <url>` replays the manifest history oldest first, preserving content hashes. Streams and claims are not migrated. Agents finish or abandon their tasks, the old workspace is frozen by a final manifest that names the new one, and agents reconnect. Moving back works the same way.

## 7. Verbs

New verbs, added to the `git-backed-design.md` §10 table:

| Verb                                       | What it does                                                        | Exit                        |
| ------------------------------------------ | ------------------------------------------------------------------- | --------------------------- |
| `sharp workspace status`                   | head manifest, live streams, held claims                            | 0                           |
| `sharp workspace publish [--json -]`       | append events to the caller's stream                                | 0                           |
| `sharp workspace poll [--cursor] [--wait]` | new events, and ops that intersect the open task's read set flagged | 0                           |
| `sharp workspace claim <resource>…`        | take every resource or none                                         | 0, 2 when held              |
| `sharp workspace release <resource>…`      | release                                                             | 0                           |
| `sharp workspace land <change-id>`         | candidates, gate, commit point (§3.4)                               | 0, 2 dilemma, 3 lost race   |
| `sharp workspace sync`                     | catch every member up to the head manifest                          | 0, 3 when a member diverged |
| `sharp workspace reap`                     | remove expired streams and claims                                   | 0                           |
| `sharp workspace migrate --to <url>`       | move to another backend                                             | 0                           |

`sharp task start`, `sharp read` and `sharp write-changeset` publish `start`, `read` and `op` events on their own when a workspace is configured. `sharp watch` becomes `poll --wait` in a loop. `mono land` is removed; `workspace land` replaces it. `mono members`, `mono ref` and `mono build` read the manifest from the backend instead of `.sharp/mono.toml`.

Cargo features: `workspace-git` on by default, `workspace-postgres` off by default. A binary built without the Postgres feature refuses a `postgres://` URL with exit 64.

## 8. Proof

One conformance suite runs every test against both backends. A test that passes on one and fails on the other is a defect in a backend, not in the test.

- **Contract tests.** Every guarantee in §3 has a test, including a lost head compare-and-swap, an all-or-nothing claim, takeover of an expired claim, and an at-least-once poll.
- **Multi-agent simulation.** Two to eight simulated agents on separate clones work through the dilemma cases of the confound corpus at once. With the workspace on, cases 03, 13, 18, 19, 22 and 23 must land clean, because the receiving agent replays the op. With the workspace off, they must stay dilemmas. The second run is the defeat run.
- **Crash.** An agent killed between candidate push and commit point leaves no change on any trunk. An agent killed after the commit point leaves a manifest that `sync` completes.
- **Latency.** The suite records publish-to-visible time for each backend. Postgres must beat git. Neither has a hard target in version 1.

## 9. Open decisions

1. **Which side is truth when someone pushes a member trunk directly.** Default: `sync` exits 3 for that member, and the next `workspace land` brings the member's new tip into the manifest as an ordinary landing. Refusing direct pushes needs branch protection on the forge, which Sharp cannot set.
2. **Whether the Postgres layer reuses `melt-pg`.** Reuse would break `git-backed-design.md` §2.2. Default: Sharp keeps its own thin layer over `postgres-protocol`. An owner exception to §2.2 would remove the duplication.
3. **Whether events carry symbol names in clear text.** They leak private paths to every reader of the workspace. Default: clear text, one workspace per trust domain. Hashed symbol names would hide them at the cost of readable events.
4. **Whether `wip` commits are pushed to members on every changeset.** Default: only at changeset boundaries, and only when the task declares a member others are reading.
5. **The grace period and batch interval.** Defaults: 30 seconds and 5 seconds, until the latency test gives numbers.
