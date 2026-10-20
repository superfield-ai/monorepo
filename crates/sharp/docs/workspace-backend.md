# Sharp Workspace: One Contract, Two Backends

_Status, 2026-10-14: design. Nothing in this document is built. It extends [`git-backed-design.md`](./git-backed-design.md) §11. The workspace is advisory, ephemeral, and shares detail only between agents whose work collides, by file or by dependency (§1)._

## 1. The decision

Owner decision, 2026-10-14: an organisation's agents share one **workspace**. The workspace is two things at once. It is the monorepo projection of every member repository. It is also the messaging layer through which agents on separate machines learn what the others are changing, early enough to avoid a conflict instead of resolving one.

The correct backend for the workspace is Postgres. A git repository on a dumb remote is the poor man's backend: it works anywhere a git remote works, with no database to run, at lower speed and smaller scale. The two backends are swappable behind one contract. A workspace picks its backend by URL.

What the decision does not change:

- **Code stays in git in both backends.** Member repositories, their objects, their trunks, footprint notes and episodes stay exactly as `git-backed-design.md` describes. The workspace backend stores the current manifest, presences, detail events and locks, all ephemeral (§3.7). It never stores a blob of source code. Events and manifests name code only by git object id.
- **A single repository needs no workspace.** Every verb of `git-backed-design.md` §10 keeps working with no workspace configured.
- **The `sharp` binary stays standalone.** The git backend is built in. The Postgres backend is a cargo feature (§7).

Owner decision, 2026-10-14: **the workspace is advisory.** Anyone may push to a member trunk directly, with or without Sharp, exactly as they do today. The manifest follows the member trunks. It never gates them and is never their source of truth. Using Sharp stays optional. A member repository, its pull requests and the forge's own views behave as plain git for people who do not use Sharp. People and agents who do use Sharp get the projection, early warning of conflicting work, and replayable operations, without changing anyone else's workflow.

The owner weighed two alternatives and declined both. Making the manifest the only path to member trunks gives atomic cross-member landing, but it forces every person and tool through Sharp. A mixed rule, where agents must go through the workspace and people may push directly, was rejected as a footgun: a gated commit and an ungated one look the same on trunk.

The cost is accepted: a change across members lands one member at a time and can stop partway (§3.4).

Owner decision, 2026-10-14: **the workspace's main job is compression.** Almost nothing about an agent's work needs to leave its machine until its work and another agent's can collide. A collision is not only two agents editing the same file. It follows the code's dependency graph: an agent in the process of breaking a symbol another agent depends on collides with that agent, even in another file or another repository. So disclosure escalates in three levels (§3.2). By default an agent publishes one small, fixed-size summary of where it is working. When two summaries collide, those two agents, and only they, begin broadcasting their work to each other: their changesets, the symbols they depend on, and the interface changes they are making. Sharp projects the changesets against each other and warns both agents when they are heading into a conflict. When a conflict is real, Sharp decides which agent writes first. The other agent yields and continues on top of the first agent's landed work. Traffic grows with the number of collisions, not with the number of agents or the length of their logs.

Owner decision, 2026-10-14: **the workspace is ephemeral by default.** Every record in it is garbage once the conflict it served is gone. A closed contact leaves nothing behind. A workspace with no open task holds nothing but the current manifest, and the manifest can be rebuilt from member trunks at any time. The durable record of the work is the member repositories and their episodes, never the workspace. An organisation that wants the coordination history kept, for audit or as a training corpus, opts in with `retain = true` (§3.7).

This decision revises `git-backed-design.md` §1 for the workspace layer only. "No database" still holds for a repository. It no longer holds for an organisation that wants the fast backend.

## 2. What the workspace holds

| Record   | What it is                                                                                                           | Who reads it          | Lifetime                          |
| -------- | -------------------------------------------------------------------------------------------------------------------- | --------------------- | --------------------------------- |
| Manifest | One observed version of the organisation: each member's name, URL and trunk commit. The projection is built from it. | everyone              | Current only; rebuilt from trunks |
| Presence | One agent's fixed-size footprint summary: where it is working, never what it wrote (§3.2).                           | everyone              | Until the task ends or expires    |
| Detail   | Events about the colliding paths and symbols only: changeset ids, symbol uses, replayable operations (§3.2, §3.3).   | the agents in contact | Until the contact closes          |
| Lock     | Which agent writes first on contested paths or symbols (§3.5). Only Sharp users see it.                              | the agents in contact | Until the holder lands or expires |
| Trunk    | An event that a member trunk moved, by anyone (§3.4).                                                                | everyone              | Until superseded by the manifest  |

Members are listed in the manifest itself, with their dependency graph (§3.1). There is no separate member registry.

## 3. The contract

Both backends implement one Rust trait, `WorkspaceBackend`. The semantics below are identical in both. A client that works against one works against the other. Backends may differ only in latency, throughput and retention beyond the minimum stated here.

```rust
pub trait WorkspaceBackend {
    /// Current manifest and its version token.
    fn head(&self) -> Result<Head, WsError>;
    /// Replace the caller's presence summary (§3.2, level 0). Never contends with another agent.
    fn announce(&self, agent: &AgentId, presence: &Presence) -> Result<(), WsError>;
    /// Presence summaries and trunk events that changed after `cursor`. Waits up to `wait`.
    fn scan(&self, cursor: &Cursor, wait: Duration) -> Result<(Scan, Cursor), WsError>;
    /// Append detail events to the caller's own stream (§3.2, level 1).
    fn publish(&self, agent: &AgentId, events: &[Event]) -> Result<(), WsError>;
    /// Detail events after `cursor` from the named agents only. Waits up to `wait`.
    fn poll(&self, from: &[AgentId], cursor: &Cursor, wait: Duration) -> Result<(Vec<Event>, Cursor), WsError>;
    /// Take a lock on every key or none (§3.5). Fails with the current holders when any is held and live.
    fn lock(&self, holder: &AgentId, keys: &[LockKey], deadline: Deadline) -> Result<(), WsError>;
    /// Release locks the caller holds. Releasing an absent lock is not an error.
    fn release(&self, holder: &AgentId, keys: &[LockKey]) -> Result<(), WsError>;
    /// Record newly observed member trunks (§3.4). Compare-and-swap on the head.
    fn advance(&self, expected: &Version, manifest: &Manifest) -> Result<ManifestVersion, WsError>;
    /// Delete every record that no open conflict needs (§3.7).
    fn collect(&self, now: Timestamp) -> Result<Collected, WsError>;
}
```

The trait is synchronous, like gitlib. `WsError` has one variant per exit code of `git-backed-design.md` §10: a lost compare-and-swap is exit 3, a held lock is exit 2.

### 3.1 The manifest

A manifest is canonical JSON: members sorted by name, each with `name`, `url`, `commit`, and `depends_on`, a list of member names. Its **content hash** is the SHA-256 of those bytes. The content hash is the manifest's identity in both backends. It survives a move from one backend to the other.

A **version token** is opaque to clients. The git backend uses the manifest commit id. The Postgres backend uses a sequence number. Clients compare tokens only for equality and pass them back unchanged.

`depends_on` gives the workspace the idea a Cargo or pnpm workspace has. It sets the gate's scope: a change to a member re-gates that member and its dependents. It sets the order in which a cross-member change lands, dependencies first (§3.4).

### 3.2 Escalating disclosure

Disclosure has three levels. An agent moves up a level only with the agents its work collides with, and only for the paths and symbols involved.

**Symbols.** A symbol is a named definition: a function, method, type, field, trait, enum variant, constant or module item. Its key is the member name plus its language-qualified path, such as `core::config::Config::parse`. Each symbol has an **interface**: what a user of it can see and depend on. That is its signature, visibility and name, a struct's public fields, a trait's method set, an enum's variant set. Its **body** is everything else. A body-only edit cannot break anyone who depends on the symbol. An interface change can.

Sharp extracts symbols with tree-sitter, which it already links for the semantic merge. Definitions and references are resolved by name through each file's imports. That over-approximates: a name can match a symbol it does not really refer to. Over-approximation only opens a contact that the precise check at level 1 closes again. When rust-analyzer is present, Sharp resolves references exactly. Rust is the first language, matching the gate. A file in a language Sharp cannot parse contributes paths only.

**Level 0: presence.** Every agent with an open task publishes one presence record:

```json
{
  "v": 1,
  "agent": "…",
  "task": "<episode id>",
  "base": "<manifest content hash>",
  "deadline": "2026-10-14T09:05:00Z",
  "priority": 0,
  "gated": false,
  "edits": "<Bloom filter, base64>",
  "breaks": "<Bloom filter, base64>",
  "depends": "<Bloom filter, base64>"
}
```

Three Bloom filters summarise the work. Each entry is hashed with a salt stored in the workspace.

| Filter    | Holds                                                                                                                                                                                                                           |
| --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `edits`   | every path the agent wrote, every symbol whose definition it changed in any way, every path or directory it declared at `task start`, every resource from `.sharp/resources.toml` it touched                                    |
| `breaks`  | every symbol whose interface the agent changed or deleted, found by comparing the symbol's interface hash at the base with the hash in the agent's latest changeset. A planner may also declare intended breaks at `task start` |
| `depends` | every symbol the agent's own new or changed code refers to: calls, type uses, field accesses, trait implementations, matches over an enum                                                                                       |

Each filter is sized to its entries at about ten bits per entry, which gives a false "maybe" about one time in a hundred and never a false "no". A typical presence is under two kilobytes. An agent republishes it only when a filter gains an entry, or to extend its deadline. Nothing else leaves the agent's machine at this level. The filters reveal no path or symbol in clear text, though a reader who guesses a name can test for it.

**Collision detection.** Each agent tests its own concrete entries against every other presence's filters. One side detecting a collision is enough. There are three rules:

1. **Same code.** One of my `edits` is in their `edits`. A file I wrote is also tested as each of its parent directories, so a directory another agent declared catches it.
2. **I am breaking them.** One of my `breaks` is in their `depends`.
3. **They are breaking me.** One of my `depends` is in their `breaks`.

Rules 2 and 3 are the same collision seen from either side. They fire as soon as the breaking agent writes the first changeset that changes the interface, long before it lands. Detection follows direct dependencies only. A break that reaches an agent through an intermediate symbol shows up when that symbol's own interface changes, or in the breaking agent's gate, which compiles trunk's dependents. The workspace does not chase the transitive closure.

A body-only edit to a symbol other agents depend on enters `edits` but not `breaks`, so it opens no contact. That is where most of the compression comes from.

**Level 1: contact.** The agent that detects a collision publishes a `contact` event naming the other agent, the rule that fired, and the paths or symbols in clear text. A filter false positive ends here: the other agent answers that it holds none of them, and the contact closes. Otherwise both agents begin broadcasting their work on those paths and symbols to each other:

| `kind`    | `body`                                                                                                             |
| --------- | ------------------------------------------------------------------------------------------------------------------ |
| `contact` | the other agent, the rule, the paths or symbols, `open` or `close`                                                 |
| `wip`     | a changeset id touching them, pushed to that member's `refs/sharp/pending/<change-id>`                             |
| `uses`    | how the agent depends on each symbol: the call sites or uses, the blob id it read, the interface hash it relies on |
| `op`      | an interface change on a symbol, as a replayable operation when it is one (§3.3)                                   |
| `lock`    | the outcome of a lock decision: holder, yielder, keys (§3.5)                                                       |
| `finish`  | status, and the change id and member commits if it landed                                                          |

Each agent fetches the other's `wip` changesets from the member repository and runs `sharp projection` of the other's work against its own, on current trunk, with the honesty gate of `git-backed-design.md` §6.2. The gate matters here: a dependency collision usually merges without a textual conflict and fails only when compiled. The result decides what happens next:

- **Clean.** Both agents keep working. The projection reruns whenever either side publishes a new `wip` or `op`.
- **Clean after replay.** The breaking agent's `op` applies to the dependent agent's uses (§3.3). The dependent agent applies it before its next `write-changeset`, and both keep working.
- **Dilemma.** The two changesets will conflict or fail to compile when the second one lands. Sharp warns both agents with the dilemma's terms and moves to level 2.

A contact closes when the collision disappears: one agent lands and the other re-projects clean on the new trunk, the breaking agent restores the interface, or one agent finishes or expires.

**Level 2: lock.** Sharp decides who writes first on the contested keys (§3.5). The holder keeps writing and lands. The yielder stops writing the contested code and keeps working elsewhere. When the holder's `trunk` event arrives, the yielder projects its changesets onto the new trunk and continues from there. That replaces git's rebase: history is never rewritten, and the yielder's next changeset simply has the holder's landed commit as its base.

For a dependency collision the order decides who adapts. If the breaking agent writes first, the dependent agent adapts its uses after the break lands, usually by replaying the `op`. If the dependent agent writes first, its new uses are on trunk when the breaking agent next projects, and the breaking agent's gate makes it update them as part of its change.

Guarantees in both backends:

- **Per-agent order.** Events from one agent arrive in order. There is no order across agents. A client must not depend on one.
- **At least once.** A client may see an event twice. It deduplicates by agent and sequence number.
- **Bounded size.** No record carries source code. Content stays in member repositories and is named by id.
- **Retention.** Detail lives until its contact closes plus a grace period. Presence lives until its task ends or expires. The durable record of the work is the episode in the member repository.

**Traffic.** With N agents and k colliding pairs, every agent reads N presences of under two kilobytes each when they change. Detail flows only within the k pairs. When the planner keeps most work disjoint, k stays near zero and the workspace carries almost nothing.

### 3.3 Operations an agent can replay

An `op` names a change another agent can apply to its own work without seeing the author's files. Version 1 has the five kinds the confound corpus shows git getting wrong:

| Op                 | Body                                    | Corpus case it prevents                 |
| ------------------ | --------------------------------------- | --------------------------------------- |
| `rename_symbol`    | symbol, new name                        | rename with a stale caller (03, 23)     |
| `change_signature` | symbol, old and new signature           | signature change with a new caller (13) |
| `delete_symbol`    | symbol                                  | deleted declaration, new caller (22)    |
| `add_trait_method` | trait, method signature, default or not | trait method, stale implementor (18)    |
| `add_enum_variant` | enum, variant                           | new variant, new match (19)             |

Operations travel only at level 1, between agents in contact. A receiving agent whose `uses` include the op's symbol applies it to its own tree before its next `write-changeset`. Replay is only defined for these kinds. Two ops on the same symbol from different agents, such as two different renames, are not ordered by the workspace. The receiving agent treats that pair as a dilemma. Any other interface change, one that is not among these kinds, is reported to the dependent agent with the symbol's old and new interface, and never replayed.

### 3.4 Following trunks, and landing across members

**The manifest follows trunks.** `sharp workspace sync` reads each member's trunk. When any trunk moved, it writes a new manifest with the observed commits, advances the head by compare-and-swap, and publishes one `trunk` event per moved member. It does not care who moved the trunk: a person, a pull request merge, a bot, or a Sharp agent. Any client may run `sync`. Two clients racing produce one winner, and the loser re-reads. A manifest therefore records what was true, never what was allowed.

**Sharp agents learn of every trunk move.** `trunk` events reach every agent through `scan`, alongside presences. An agent whose footprint intersects the moved member re-projects against the new trunk at once. That is the early warning, extended to changes made without Sharp.

**A change across members lands one member at a time.**

1. The agent lands into each touched member with that member's own `sharp land` (`git-backed-design.md` §8): gate, compare-and-swap, push. It goes in `depends_on` order, so a library lands before its callers.
2. After each member, the agent runs `sync`, so other agents see the move.
3. The episode records which members landed. Every member commit carries the same `Change:` trailer.
4. If a member refuses, the earlier members stay landed. `workspace land` reports `partial`, names the members left, and exits 2. The agent retries the remainder with the same change id.

The workspace makes no atomicity claim and offers no rollback across members. Breaking changes across members follow expand and contract: add the new form in the dependency, move the callers, then remove the old form, each step landable alone. Dependency order makes that the natural shape, since each step leaves every member compiling.

### 3.5 Deciding who writes first

Both agents in a dilemma compute the same preference from data both can see, so neither needs a server to decide:

1. the higher `priority` in the presence, which a planner may set at `task start`
2. the agent whose own projection already passed the gate, the `gated` flag
3. the agent whose task started first
4. the smaller agent id

The preferred agent takes the lock on the contested keys, all or none, by compare-and-swap. The other agent does not try unless the preferred agent fails to take it within one poll interval. The compare-and-swap settles any race that slips through, so at most one agent ever holds a contested path. The holder publishes a `lock` event naming both agents. The lock releases when the holder lands, finishes, or expires.

A yielder may choose between waiting and restarting. Waiting is the default: it keeps working outside the contested code and re-projects after the holder lands. Restarting abandons the task and starts again from the new trunk, which is cheaper when the yielder's work in the contested paths is small.

Locks are advisory. They coordinate Sharp users with one another. A person who does not use Sharp never sees them and is never blocked by them.

A lock key names a member and a path, a member and a symbol, or a resource. A same-code collision locks paths or symbols. A dependency collision locks the symbol being broken. A resource from `.sharp/resources.toml`, such as a migrations directory, is one key, so changes to any file under it contend for one lock.

### 3.6 Time and expiry

Every presence, stream and lock carries a deadline written by its holder. A collector may remove one only after the deadline plus a grace period, by the collector's own clock. The grace period, default 30 seconds, absorbs clock skew between machines. Both backends use writer deadlines, not a server clock, so expiry behaves the same in both. A holder extends its deadline by republishing its presence.

Taking over an expired lock is one compare-and-swap from the old holder's record to the new one. It is never a delete followed by a create.

### 3.7 Garbage collection

A record is garbage as soon as no open conflict needs it:

| Record                                   | Garbage when                                                                |
| ---------------------------------------- | --------------------------------------------------------------------------- |
| Detail events between two agents         | their contact closes                                                        |
| A lock                                   | its holder lands, finishes or expires                                       |
| A presence                               | its task finishes or expires                                                |
| A live stream                            | its agent has no open contact                                               |
| A pending changeset ref in a member repo | its contact closes, or it lands                                             |
| A manifest                               | a newer one replaces it. When no presence remains, even the last one may go |

Collection is eager. The agent whose action made a record garbage deletes it in the same push or transaction: a landing deletes its locks and its pending refs, and closing a contact deletes the detail for it. `collect` sweeps up after agents that crashed or expired. Any client may run it. Every deletion is a compare-and-swap on the record's current value, so collection never removes a record someone just renewed.

The member repositories need the same care. Sharp pushes `refs/sharp/pending/<change-id>` to a member only while its agent is in contact. Those refs are deleted with the contact. A person browsing the member on the forge never sees Sharp's leftovers.

An idle workspace is therefore empty, or holds one manifest. Deleting the workspace outright loses nothing. The next `sync` rebuilds the manifest from member trunks.

**Retention.** With `retain = true` in `.sharp/workspace.toml`, nothing is collected except expired presences. Manifest versions, contacts, detail and lock decisions are kept, which is the coordination corpus the whitepaper's episode data wants. Retention is off by default.

## 4. The git backend

A workspace repository on any git remote, including GitHub. It holds no source code.

```
refs/sharp/manifest/<generation>  the current manifest; the generation counts up
refs/sharp/presence/<agent>  one presence per agent with an open task
refs/sharp/live/<agent>      detail stream, created only while the agent is in contact
refs/sharp/locks/<key>       one lock per contested path, key percent-encoded
```

- **Manifest.** The tree of a manifest commit holds one gitlink per member, named by member, plus `workspace.json` with the canonical manifest. A gitlink names a commit without requiring the commit to be present, so pushing a manifest uploads one tree and one commit. The commit message carries the content hash. A manifest commit has no parent, so an old one becomes unreachable the moment its ref is deleted. Advancing is one atomic push that creates the next generation's ref, expecting it absent, and deletes the current one, expecting its value. Two clients racing on the same generation produce one winner. No force push is ever needed. `mono build` expands the gitlinks into subtrees locally, from member clones.
- **Presence.** Each announce appends one commit with the empty tree to the agent's presence ref. The commit message is the presence JSON. Only the owner writes its ref, so announces never contend.
- **Scan.** One protocol-v2 `ls-refs` request with the `refs/sharp/presence/` prefix lists every presence tip. Unmoved tips cost nothing more. Moved tips are fetched with the previous tips as haves, so only the new presence commit arrives. `wait` is a poll loop with a configurable interval, default 2 seconds. A new manifest generation is the `trunk` event, so a scan also lists `refs/sharp/manifest/`.
- **Detail.** Each publish appends empty-tree commits to the agent's live ref, created at its first contact. `poll` fetches only the live refs of the agents named, so an agent never downloads detail from agents it is not in contact with. The live ref is deleted when the agent's last contact closes.
- **Locks.** A lock ref points to a commit whose message holds the holder and deadline. Taking a free lock is a push with the old value "absent". Taking several is one atomic push. A remote that refuses atomic push cannot host a workspace. GitHub, GitLab and the git daemon accept it.
- **Advance.** One push of `main` from the expected version to the new manifest commit. A landing agent may add its lock deletions and `finish` event to the same atomic push.
- **Collect.** Deleting a ref also checks its old value, so collection is a compare-and-swap too. A deleted ref leaves its commits unreachable. The forge's own garbage collection reclaims their bytes, on its schedule. With `retain = true`, manifests keep a parent chain and refs are kept instead.
- **Push rule.** Every ref update is fast-forward, create, or a checked delete. The git backend never force-pushes, which keeps `git-backed-design.md` §2.4's minimal surface.

Limits of this backend:

- Every push first receives the remote's full ref list. Escalating disclosure keeps that list short: one presence per active agent, plus live streams and locks only for agents in contact. A few hundred refs is the comfortable ceiling.
- All agents push to one repository, so forge rate limits apply to the whole organisation. Presence changes only when a footprint grows, which keeps the push rate low. Detail publishes are batched, default every 5 seconds.
- Propagation is push time plus poll interval: seconds, not milliseconds.
- The forge's permissions are per repository. Anyone who can read the workspace sees the clear-text paths and symbols in detail events, though presences hide them behind the filters. One workspace serves one trust domain.

## 5. The Postgres backend

One schema, `sharp_ws`, in a database the organisation runs. Plain SQL, written out in the crate, no macros.

```sql
create table manifest (
  ws text not null, version bigint not null, parent bigint,
  content_hash bytea not null, body jsonb not null,
  observed_at timestamptz not null default now(),
  primary key (ws, version));
create table head (ws text primary key, version bigint not null);
create table presence (
  ws text not null, agent text not null, id bigserial, deadline timestamptz not null,
  body jsonb not null, primary key (ws, agent));
create table event (
  ws text not null, id bigserial, agent text not null, seq bigint not null,
  deadline timestamptz not null, body jsonb not null,
  primary key (ws, id), unique (ws, agent, seq));
create table lock (
  ws text not null, key text not null, holder text not null,
  deadline timestamptz not null, primary key (ws, key));
```

- **Head.** `update head set version = $new where ws = $ws and version = $expected`. Zero rows updated is a lost compare-and-swap.
- **Announce.** One upsert of the agent's presence row, which takes a fresh `id` each time. Agents never write the same rows.
- **Scan.** Presences and manifest versions with an `id` past the cursor. `wait` uses `LISTEN` on a per-workspace channel that every announce and advance `NOTIFY`s, so a waiting client wakes in milliseconds.
- **Publish and poll.** One insert per batch. A poll selects only rows whose `agent` is in the named set, with its own channel per agent, so detail never reaches agents outside the contact.
- **Lock.** In one transaction, insert each key. A conflict with a live holder rolls the transaction back and returns the holders. A conflict with an expired holder is an update guarded on that holder and deadline.
- **Advance.** One transaction: the head compare-and-swap, the manifest insert, the delete of the previous manifest row unless `retain` is set, and a `NOTIFY`.
- **Collect.** Deletes in the same transaction that made a record garbage, and a sweep for expired rows. An idle workspace has one manifest row and one head row. With `retain = true`, rows are kept.

The cursor is the largest `id` seen. `bigserial` ids can commit out of order under concurrency, so a poll re-reads a short window behind its cursor and deduplicates by `(agent, seq)`. That is the at-least-once rule of §3.2.

The client is the Postgres wire protocol crate the monorepo already bought, `postgres-protocol`, under a thin layer inside Sharp. `sqlx` is refused by `docs/engineering-strategy.md` §3. Owner decision, 2026-10-14: Sharp does not import `melt-pg`. Sharp is a foundational component and imports no Superfield crate (`git-backed-design.md` §2.2). It does use the same `postgres-protocol` version `melt-pg` uses, through a shared workspace pin, because Sharp uses the same third-party dependencies as the rest of Superfield.

## 6. Choosing a backend

`.sharp/workspace.toml` in a member repository names the workspace:

```toml
workspace = "git+https://github.com/acme/workspace.git"   # the git backend
# workspace = "postgres://sharp@db.acme.internal/sharp"    # the Postgres backend
name = "acme"                                             # ws key in Postgres; ignored by git
```

The URL scheme picks the backend. Credentials come from the environment, never the file.

**Moving between backends.** An ephemeral workspace has nothing worth moving. Wait until no task is open, point `.sharp/workspace.toml` at the new URL, and run `sync`, which writes the first manifest from member trunks. A retained workspace is copied with `sharp workspace export` and `import`, which preserve content hashes.

## 7. Verbs

New verbs, added to the `git-backed-design.md` §10 table:

| Verb                                | What it does                                                                                              | Exit                                 |
| ----------------------------------- | --------------------------------------------------------------------------------------------------------- | ------------------------------------ |
| `sharp workspace status`            | head manifest, presences, open contacts, held locks                                                       | 0                                    |
| `sharp workspace watch [--wait]`    | scan presences, open or close contacts, project the contacts' changesets, report clean, replay or dilemma | 0, 2 dilemma                         |
| `sharp workspace lock <key>…`       | take the lock on contested paths or symbols, all or none (§3.5)                                           | 0, 2 when held                       |
| `sharp workspace release <key>…`    | release                                                                                                   | 0                                    |
| `sharp workspace land <change-id>`  | land each touched member in dependency order, `sync` after each (§3.4)                                    | 0, 2 dilemma or partial, 3 lost race |
| `sharp workspace sync`              | observe member trunks, advance the manifest, publish `trunk` events                                       | 0, 3 lost race                       |
| `sharp workspace gc`                | delete every record no open conflict needs (§3.7)                                                         | 0                                    |
| `sharp workspace export` / `import` | copy a retained workspace to another backend                                                              | 0                                    |

When a workspace is configured, `sharp task start` publishes the agent's presence. `sharp write-changeset` extracts the changeset's symbols and adds its paths and edited symbols to `edits`, its interface changes to `breaks`, and the symbols its new code refers to to `depends`. While the agent is in contact, `write-changeset` also pushes the changeset to the member's pending ref and publishes `wip`, `uses` and `op` events for the colliding paths and symbols. `sharp watch` becomes `workspace watch` in a loop.

Cargo features: `workspace-git` on by default, `workspace-postgres` off by default. A binary built without the Postgres feature refuses a `postgres://` URL with exit 64.

## 8. Proof

One conformance suite runs every test against both backends. A test that passes on one and fails on the other is a defect in a backend, not in the test.

- **Contract tests.** Every guarantee in §3 has a test, including a lost head compare-and-swap, an all-or-nothing lock, takeover of an expired lock, and an at-least-once poll.
- **Collection.** When every contact has closed and every task has finished, the git workspace holds at most one manifest ref, and the Postgres workspace one manifest row. No member repository holds a `refs/sharp/pending/` ref. A crashed agent's records are gone after one `gc` past their deadline. Defeat run: with `retain = true`, every record is still present.
- **Compression.** Eight agents on disjoint paths for an hour create no live stream and no lock. The bytes each agent writes stay within its presence updates. Defeat run: the same agents with escalation disabled, publishing every event, show the difference.
- **Dependency collision.** Agent A changes the signature of a function in one file. Agent B, in another file or another member, adds a call to it. They open a contact within one scan interval of A's changeset, B receives the `op`, and both land clean. Defeat run: with `breaks` and `depends` disabled, so only paths are compared, no contact opens and the second landing is a dilemma.
- **Body-only edits stay quiet.** Agent A rewrites the body of a function that agent B calls, without changing its interface. No contact opens.
- **Escalation.** Two agents writing one file open a contact within one scan interval. A filter false positive closes its contact after one exchange. Two agents whose projection is a dilemma end with exactly one lock holder, and the yielder's next changeset has the holder's landed commit as its base.
- **Multi-agent simulation.** Two to eight simulated agents on separate clones work through the dilemma cases of the confound corpus at once. With the workspace on, cases 03, 13, 18, 19, 22 and 23 must land clean, because the agents come into contact and the receiving agent replays the op. With the workspace off, they must stay dilemmas. The second run is the defeat run.
- **Crash.** An agent killed partway through a cross-member landing leaves the earlier members landed and recorded in its episode. A rerun with the same change id lands the remainder and nothing twice.
- **Outside pushes.** A plain `git push` to a member trunk, with no Sharp involved, appears in the next manifest and reaches pollers as a `trunk` event.
- **Optional.** A member repository with no Sharp user behaves exactly as plain git. Nothing Sharp writes appears on a member trunk except commits Sharp users chose to land.
- **Latency.** The suite records announce-to-contact and publish-to-visible time for each backend. Postgres must beat git. Neither has a hard target in version 1.

## 9. Open decisions

Settled: which side is truth when someone pushes a member trunk directly. The member trunk is. The workspace is advisory (§1).

Settled: whether the Postgres layer reuses `melt-pg`. It does not. Sharp keeps its own thin layer over the same `postgres-protocol` version (§5).

Settled: whether the workspace keeps history. It does not by default. It is ephemeral, and `retain = true` keeps history (§3.7).

Settled: whether `wip` changesets are pushed on every changeset. Only while the agent is in contact, and only for changesets touching the colliding paths or symbols (§3.2).

Settled: what counts as a collision. Not only the same file. An agent breaking the interface of a symbol another agent depends on collides with it, in any file or member (§3.2).

1. **Whether detail events carry symbol names in clear text.** Presences hide paths and symbols behind the filters. Detail between agents in contact is clear text, and anyone who can read the workspace can read it. Default: clear text, one workspace per trust domain.
2. **The lock preference order.** Default: priority, then gated, then earlier start, then agent id (§3.5). A planner may want a different order.
3. **Whether a yielder waits or restarts by default.** Default: wait.
4. **The filter size, grace period and intervals.** Defaults: about ten bits per entry, 30 seconds of grace, a 2-second scan and a 5-second detail batch, until the latency and compression tests give numbers.
