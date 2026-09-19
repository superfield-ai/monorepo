# The data store is the filesystem, not a database server

> **Kept as rationale.** The decision it explains is made in
> [`multimaster-forge.md`](multimaster-forge.md) §1 and the format-level
> choices are decided in [`store-formats.md`](store-formats.md). See the
> [documentation index](../README.md) for the full owner map.

**Status:** rationale for a decision already taken. The choice itself is
[`multimaster-forge.md`](multimaster-forge.md) §1, adopted 2026-08-22; this
document records *why* it was taken, in terms that outlive the specific
alternatives that were on the table. Nothing here reopens the choice, and
nothing here is a design — the design is in the companion document.

## Summary

`ctl`'s tools keep every byte of their state in ordinary files, in ordinary
directories, in formats a person can read and a shell can process: YAML for the
plan, JSONL for logs, git refs for claims, git commits for transactions. There
is no database server, and adding one is not a deferred nicety — it is the thing
being deliberately refused.

Postgres was the runner-up, and would have worked. It has mature queue
primitives, a pure-Rust client, and would have handed us multi-writer
concurrency for free — the one thing files genuinely make us work for. It was
rejected because **a database server makes the state reachable only through
itself**, and every property `ctl` is actually built around depends on the state
being reachable *without* us:

- an agent can inspect the whole plan with `cat` and `grep`, with no client
  library, no credentials, and no schema in its head;
- a user can build on it — a status dashboard is a twenty-line web server over a
  directory, not a feature request filed against `forgectl`;
- the plan is reviewable, diffable, revertable, and mergeable, because it is
  text in git like the code it describes;
- there is nothing to install, run, back up, port-forward, or version-skew
  against; `cp -r` is the backup story and per-repo isolation is a directory.

This is the same thesis as the README's "elemental, Unix-like CLI tools [that]
compose through shared data formats rather than compiled dependencies," applied
to persistence. It was the one component that didn't follow it.

## The argument against a database server

Not "Postgres is bad." Postgres is excellent at what it is for. The claim is
narrower: **a server-mediated store is the wrong shape for a tool whose primary
users are agents and whose primary value is composition.**

### 1. A query interface is a wall; a file is a door

Every tool that already exists — `grep`, `jq`, `diff`, `git`, `rsync`, `ssh`,
`make`, `fzf`, `rg`, an editor, a static site generator — speaks files. None of
them speak your schema. The moment state lives behind a connection, every
integration becomes a program someone has to write, review, deploy, and keep in
sync with a schema they don't own.

With files, integration is the absence of work. "Show me every feature that
mentions bincode" is `grep -rl bincode features/`. "What changed in the plan this
week" is `git log -p --since=1.week`. "Give me the plan as JSON" is a `yq`
invocation, not an export endpoint we had to think of in advance.

### 2. Agents read filesystems natively; they do not read databases natively

This is the decisive one, because agents are the primary consumer.

An agent handed a repository can already inspect the plan: it lists a directory,
reads a file, greps for a string. Those are the operations every coding agent has
in its tool set on day one, in every harness, with no MCP server, no connection
string, no credential to leak into a transcript, and no risk of a malformed query
locking a table.

Behind Postgres, the same question requires the agent to know the schema, hold a
credential, have a client tool available in its sandbox, and produce valid SQL —
four new failure modes for a question that was previously `cat`. Worse, the
failure modes are *silent and plausible*: a subtly wrong join returns rows, and
the agent believes them.

There is a second-order effect that matters more than the ergonomics. State an
agent can read, it can also *check*: a plan file is diffable against what the
agent believes it wrote. State behind a server is state the agent can only ask
about, and `forgectl`'s entire thesis is that status is derived and verifiable
rather than claimed.

### 3. Extension without permission

The concrete case that decided this: **a user wants a dashboard.**

With files, that is a static file server plus a template — or `python3 -m
http.server` in the plan checkout, if all they want is to click through the YAML.
Nothing needs to be added to `forgectl`. Nothing needs to be exposed. Nobody
needs our agreement. If they want it live, an inotify watch on a directory is
five lines; if they want history, the plan repo is already a git repo and `git
log` is the changelog.

With a database, the same user needs credentials, a schema they must reverse
engineer, a client library, and a stable-schema promise from us — or, more
realistically, they file an issue asking us to build the dashboard, and now the
dashboard is our problem forever.

The general form: **files make the extension point the default, and the API
surface optional.** A server makes the API surface mandatory, and every
capability we didn't anticipate is a feature request.

### 4. Operational weight, per repo, per host

`ctl` is meant to be usable by dropping one binary somewhere. A store that needs
a server contradicts that at four separate points: something must be installed,
something must be running before `forgectl status` works, something must be backed up
on its own schedule, and something must be at a compatible version on every host.
Requirement 4 of the design ("one binary, many repos per host, each with its own
isolated plan") holds by *construction* when a plan is a directory; behind a
server it takes schemas, roles, or separate clusters to get the same isolation.

The multiplayer case makes this sharper rather than softer. Two hosts sharing a
Postgres means one of them owns the database — a coordinator, a special install,
a thing that can die and stall the fleet. Two hosts sharing a git repo of files
are symmetric peers, each holding a complete replica, which is what
"isomorphic nodes" actually requires.

### 5. Latency, honestly measured

`forgectl status`, `show-ready`, and `check-merge-ready` are short-lived processes an
agent calls in a loop. The live plan measured 62KB at 28 features when the design
was written, and holds 62 features today; a thousand-feature plan is low
single-digit megabytes. Reading a few dozen small files from page cache is faster
than establishing a connection, and it is *always* faster than a LAN round trip. The data is small enough that the database's actual advantage —
query planning over data that doesn't fit in memory — never arrives.

### 6. Migrations stop being an event

The bincode file made a schema change into an outage: `SCHEMA_VERSION` refused to
load the old file three times in one session, and each recovery lost detail. That
is not bincode's fault in particular; it is what a *positional, non-self
describing* format guarantees, and a relational schema has the same property with
better tooling wrapped around it.

Text with a per-file version marker inverts it. An unknown key is ignored, a
missing key defaults, and the upgrade is a rewrite committed alongside everything
else. Old versions stay readable at their own commit, forever, because the format
does not need our binary to interpret it. Removing `bincode` also retires
RUSTSEC-2025-0141 — an unmaintained crate we were carrying only because the file
format required it.

## The unix rules we actually follow

The tradition is more specific than "use files." Five rules do the work, and each
one is load-bearing somewhere in this codebase.

### One entity per file, path as the primary key

`features/<id>.yaml`, `groups/<id>.yaml`, `peers/<node-id>.yaml`. The directory
is the index; the filename is the id. `/etc/passwd`, maildir, `dpkg`'s
`info/<pkg>.list`, and systemd's `foo.service.d/*.conf` all work this way, and
they all get the same payoff: **two writers touching different entities never
conflict.** That is what makes textual git merge sufficient for concurrent edits
across nodes, leaving the semantic merge driver to handle only the genuine case
of one entity edited twice.

The drop-in directory (`conf.d/`) is the same rule read backwards: adding state
must never require rewriting a file someone else owns.

### Atomicity is `rename(2)`; transactions are commits

A single file is replaced by writing a sibling temp file, `fsync`, then `rename`
over the target — atomic on POSIX, so a reader sees the old file or the new one
and never a torn one. `Database::save` does this today, and it stays.

What files do not give you is *multi-file* atomicity, and that is exactly the gap
git closes: **one commit per `forgectl` invocation, however many files it touches.**
The commit is the transaction, the history is the journal, and crash recovery is
`git status` rather than a recovery mode. This is the piece that makes the
filesystem approach viable for state that a plain `/etc`-style store could not
hold safely.

### Split state by lifetime and authority, not by struct

The most common way homegrown persistence goes wrong is putting every kind of
state in one container. Then an ephemeral heartbeat rewrites the file a human is
editing, and nothing distinguishes what must be preserved from what can be
regenerated. The FHS is that lesson written down; the right-hand column is where
each kind lands once the plan repo replaces `.forgectl.db`:

| FHS | Nature | `ctl` equivalent |
|---|---|---|
| `/etc` | authored by humans, rare, version-controlled | `.forgectl.yaml` in the code repo; plan files in `<repo>.plan.git` |
| `/var/lib` | must survive restart | plan repo, CI result records |
| `/run` (tmpfs) | ephemeral, must not survive | claims in `refs/forge/<node-id>/*`, the pid sidecar |
| `/var/cache` | derived; deletable at any time | recomputed status, `draft`, `mergeable`, `behind` |
| `/var/log` | append-only bulk, rotated by policy | `logs/ci/<YYYY>/<MM>/<DD>/<run-id>.jsonl` |

The rule that falls out of the table is the one implementers must not violate:
**human-edited and machine-churned fields never share a file.** Derived state is
kept out of plan files entirely, which is what stops a `sync-all` from rewriting a
file a person has open. Get that wrong and a YAML store becomes unbearable — not
because YAML is bad, but because the file's mtime stops meaning anything.

### Facts are append-only; everything else is derived

Write what happened, once, and recompute the current view. CI results are facts
keyed by `(sha, workflow, image)` and never conflict. Branch state is a fact in
git. Status, mergeability, and readiness are *not* stored — they are folded from
those facts on read. This is syslog and the WAL and `git reflog`, and it makes
crash recovery the normal path rather than a special one.

It is also the reason the derived cache is allowed to be a local, deletable file:
if it is wrong, deleting it costs a recomputation and never data.

### Forward-tolerant, self-describing formats

`/etc/passwd` survived four decades because appending a field doesn't break an old
reader — not because its parser is good. Every file carries a format version;
unknown keys are ignored; missing keys default. A version bump upgrades files
forward in a commit. A format that *refuses* to load is the anti-pattern we are
leaving behind.

## What this costs, stated plainly

A rationale document that only lists advantages is marketing. The real costs:

| Cost | Mitigation, and its limit |
|---|---|
| No multi-file transaction from the filesystem alone | git commit is the transaction; it costs a `fork`/`exec` per mutation, on the order of milliseconds |
| No concurrent-writer isolation | an advisory `flock` at `<store>.write-lock`, held across the whole of a save — weaker than MVCC, and advisory means it excludes forgectl processes and not a human's editor, which is why the per-entity conflict checks stay |
| No queries, joins, or indexes | the DAG algorithms are Rust over an in-memory model; at plan sizes this is faster than a query planner, and stops being true at a size we do not have |
| Directory size is the cost model | completed work moves to `archive/<YYYY>/<MM>/`, so the hot path stays proportional to *active* work rather than total history |
| No triggers, no `LISTEN/NOTIFY` | a timer plus a `post-receive` hook; the timer is the correctness story and the hook only shortens latency |
| YAML's ambiguous scalars (`no`, `on`, `1.10`) | the writer always quotes scalars and uses block scalars for prose — a discipline enforced in one emitter rather than trusted at each call site |
| Text is bulkier than a packed binary | irrelevant at single-digit megabytes; deliberately traded for greppability |

**The escape hatch, named in advance.** If a derived index is ever needed,
the answer is a *derived* SQLite file rebuilt from the plan files — never the
plan moving into a database. SQLite would honour most of this document's
requirements (one file, no daemon, real transactions) and fails only the ones
that turn out to matter most here: it is not greppable, not diffable, and not
hand-editable. That is the ranking to remember — **no-server is the property a
database could keep, and plain-text is the property it cannot.**

## When to reopen this

Concrete triggers, so the decision is falsifiable rather than a belief:

- `forgectl show-plan` on a realistic plan stops being perceptibly instant, and
  profiling blames file reads rather than process startup. (Then: a derived
  index, not a server.)
- Genuine write contention appears — many processes per repo on one host, not the
  two-node case the design targets. (Then: revisit locking, then revisit the
  store.)
- Cross-repo queries across many plans become a real requirement rather than a
  nice idea. (Explicitly a non-goal today.)

None of these are near. All of them are measurable.

## Rules this imposes on implementers

1. Anything a human authors and anything a machine churns go in **different
   files**.
2. Derived state is **never** written to plan files, and deleting any cache must
   be safe at any moment.
3. The hot range of logs stays **plain, uncompressed JSONL under one root**, so
   `grep -r` keeps answering "has this flake happened before?" — the question
   agents actually ask.
4. Every file carries a **format version**, and readers ignore what they don't
   know.
5. No format that requires our binary to read it. If `cat` can't show it and `git
   diff` can't review it, it does not belong in the plan repo.

## See also

- [`store-formats.md`](store-formats.md) — which of these formats holds which
  kind of state, decided with measurements rather than argument: per-field diff
  granularity, `merge=union` behaviour, and parse cost at 34 and 1000 records.
- [`multimaster-forge.md`](multimaster-forge.md) — the design this rationale
  belongs to: the plan repo layout, per-node ref namespaces, sync and merge.
- [`statemachine-dsl-unification.md`](statemachine-dsl-unification.md) — what
  *drives* the state this document decides where to keep.
- [`../architecture.md`](../architecture.md) — the current implementation,
  including the bincode persistence being replaced.
