# sharp

Agent version control on git's formats.

Sharp is one binary that an agent uses instead of `git`. It stores everything in a standard git repository, blobs, trees, commits, refs and notes, through the gitoxide library, and never runs the `git` program. A machine running Sharp does not need git installed. A repository Sharp has worked on is an ordinary repository that any git client, including GitHub, reads without change.

An agent never checks out. It reads objects by id, sends changed files, and receives commit ids. The only tree that touches disk is a scratch directory Sharp creates for the gate and deletes afterwards. Every verb prints one JSON object on stdout; on failure it prints one JSON error on stderr and exits with a fixed code.

The design of record is [`docs/git-backed-design.md`](docs/git-backed-design.md). Section numbers below refer to it.

## Install

```sh
cargo build -p sharp --bin sharp            # target/debug/sharp
cargo install --path crates/sharp           # ~/.cargo/bin/sharp
```

Sharp has no runtime dependency. The gate (§7) runs whatever the tree asks for: `cargo check` when the tree holds `Cargo.toml`, `tsc --noEmit` for `tsconfig.json`, `go vet` for `go.mod`, or the command in `.sharp/policy.toml`. Language servers (`rust-analyzer`, the tsserver bridge) are optional and found at run time.

Every verb runs inside the repository found from `--repo <path>` or the current directory.

## Exit codes (§10)

| Code | Meaning                                                  |
| ---- | -------------------------------------------------------- |
| 0    | success                                                  |
| 2    | dilemma or refusal; the JSON on stderr says which        |
| 3    | compare-and-swap lost after retries: another process won |
| 64   | not implemented                                          |
| 1    | any other error, including bad usage                     |

The error object is `{"error":{"kind":"...","message":"..."},"exit":N}`.

## Verbs

One example each. Ids are shortened.

**Read**

```sh
sharp read main src/lib.rs
# {"content":"...","encoding":"utf8","mode":"100644","path":"src/lib.rs","recorded":false,...}
sharp tree -r main src
# {"entries":[{"id":"...","mode":"100644","path":"src/lib.rs"},...]}
sharp show main
# {"commit":"8589259...","trailers":{"Change":"...","Agent":"tester"},"changes":[{"kind":"added","path":"b.txt",...}],"footprint":{"writes":["b.txt"],"reads":[],"resources":[]},...}
sharp log main -- src/lib.rs
sharp diff main~1 main -p
sharp blame main src/lib.rs
```

Binary content comes back base64 with `"encoding":"base64"`. `read` and `tree` record the path in the open task's read set (§9).

**Write a changeset (§5)**

```sh
sharp write-changeset --parent main --add src/new.rs=/path/to/new.rs --delete old.txt \
  -m "add new" --branch main --agent tester --model m1
# {"commit":"8589259...","change":"16253b4...","footprint":{"writes":["old.txt","src/new.rs"],...},
#  "branch":{"name":"refs/heads/main","before":"72dc141...","after":"8589259..."}}
```

A changeset is an ordinary commit with the trailers `Change:`, `Agent:`, `Model:`, `Harness:`, `Episode:` and a footprint note under `refs/notes/sharp/footprint`. Without `--branch` it moves no ref. With `--branch` the ref moves by compare-and-swap against `--parent`; a lost race exits 3. `--json` reads the whole changeset from stdin, with base64 content and modes.

**Project and resolve (§6, §6.1)**

```sh
sharp projection feat --target main
# {"status":"clean","commit":"04d7638...","tree":"85d3a90...","terms":[]}            exit 0
# {"status":"dilemma","terms":[{"path":"a","term":"f2ad69c...","classification":"both-modified",...}]}  exit 2
sharp dilemma feat
# the terms with base, ours and theirs materialised
sharp resolve f2ad69c2... /path/to/resolved
# writes a resolution changeset on feat, memoizes the term, recomputes the projection
```

A projection is the merge of a branch over a target, kept as a commit under `refs/sharp/projections/<target>/<branch>`. A dilemma is a commit with terms; a resolution is a changeset, and every later projection meeting the same three blobs applies it without asking.

**Land (§7, §8, §12)**

```sh
sharp land feat --no-push
# {"status":"landed","commit":"98f642c...","parents":["8589259...","ce782df..."],
#  "gate":{"status":"passed","command":["cargo","check"],"gated_at":"8589259..."},"push":{"skipped":"--no-push"}}
sharp land feat --dry-run        # gate only, nothing moves
sharp land feat --fission        # land the landable prefix, defer the rest on feat-deferred
```

`land` needs a clean projection, extracts its tree into a scratch directory, runs the gate and the hooks under `.sharp/hooks/pre-merge/`, writes a two-parent merge commit, moves the target by compare-and-swap, logs the move, and pushes unless `--no-push`. The scratch directory is deleted whether the gate passes or fails. A landing retry whose trunk delta is disjoint from the changeset's footprint skips the gate.

**Undo (§8.1)**

```sh
sharp undo
# {"undone":[{"seq":4,"verb":"land",...}],"moves":[{"name":"refs/heads/main","before":"98f642c...","after":"8589259..."}]}
sharp undo --episode 5670e57b...
sharp log refs/sharp/ops
```

Every verb that moves a ref appends to `refs/sharp/ops`. `undo` reverses the last operation in one ref transaction and refuses, exit 2, if any ref moved since. Reversed commits stay addressable.

**Tasks (§9)**

```sh
sharp task start --change c1 --agent ag --model mo --paths 'src/**'
sharp task touch docs/plan.md
sharp task finish --status completed --promoted main
sharp task drift 5670e57b...
sharp task redact 5670e57b... 2 --reason secret
```

A task's episode is an append-only ref `refs/sharp/episodes/<id>` holding `meta.json`, `events/NNNN.json` and `links.json`. `drift` compares declared paths with the footprint writes of every commit carrying `Episode: <id>`.

**Admit (§12)**

```sh
sharp admit t1 --paths src/a.rs docs
# {"verdict":"deny","overlaps":[{"path":"src/a.rs","commit":"af1cf97...","refs":["refs/heads/featA"]}]}
```

Declared paths, or `.sharp/tasks/<id>.toml`, against the footprints of every in-flight commit and every open task. `admit`, `deny`, or `unknown` when nothing is declared.

**Transport (§3)**

```sh
sharp clone file:///srv/remote.git clone1      # a bare repository
sharp --repo clone1 fetch origin
sharp --repo clone1 push origin feat
# {"mode":"fast-forward","objects":3,...}
# a non-fast-forward: {"error":{"kind":"refused","message":"refused: non-fast-forward: ..."},"exit":2}
```

Push is Sharp's own send-pack over the library's transport. It only fast-forwards.

**Monorepo projection (§11)**

```sh
sharp mono members                # from .sharp/mono.toml
sharp mono ref beta
sharp mono build
# {"commit":"fe873a8...","tree":"bf0c537...","unchanged":false,"alternates_added":[...]}
sharp read refs/sharp/mono/main beta/README.md
```

One view commit whose tree holds every member's tip tree under its name, shared by id through `objects/info/alternates`.

**Organisation workspace (design only)**

Across many repositories, Sharp's agents can share a workspace: the monorepo projection plus a coordination layer. Each agent publishes one small summary of the files and symbols it edits, the interfaces it is changing, and the symbols it depends on. Two agents collide when they edit the same code, or when one is breaking an interface the other depends on, in any file or repository. Only colliding agents broadcast their changesets to each other. Sharp warns both when they are heading into a conflict, and a lock decides who writes first. The workspace is advisory, so anyone may still push member repositories directly. It is ephemeral, so it is garbage collected once no conflict needs it. Its backend is a git repository on any remote, or Postgres. None of it is built. The design is [`docs/workspace-backend.md`](docs/workspace-backend.md).

## Policy under `.sharp/` (§4)

All optional, versioned in the repository.

- `policy.toml`: `[gate] command = "..."`, `[gate] timeout_seconds = N`, `[push] remote = "name"`.
- `resources.toml`: `[[resource]]` tables with `name` and `paths = [globs]`; a path under a resource carries its name in the footprint.
- `mono.toml`: `[[member]]` tables with `name`, `source` and `ref`.
- `workspace.toml`: the organisation workspace's URL, name and `retain` flag. Design only.
- `tasks/<id>.toml`: `paths = [...]` a planner declares for a task.
- `hooks/pre-merge/*`: executables run in the gate directory; a non-zero exit vetoes.

## Refused operations (§2.4)

Sharp has no verb for, and the library refuses:

- rebase, cherry-pick, amend, squash, filter, or any rewrite of an existing commit;
- force push, or any push that is not a fast-forward of the remote ref;
- reset, checkout, switch, stash, or any working-copy manipulation;
- deleting or moving the trunk ref except through `land` and `undo`;
- `reflog expire`, `gc --prune`, or anything that makes an object unreachable on purpose;
- submodules.

These rules protect history. Projection refs are caches, and the workspace's coordination refs are ephemeral records, so Sharp deletes both on purpose, always with a delete that checks the ref's current value (design §2.4).

History only grows. The only way backward is `undo`, which is itself a logged forward operation. A changeset that must be redone is superseded by a new one carrying `Supersedes:`.

## Not built

See §16.2 of the design for the full list. In short: `watch` and `mono land` exit 64, and the workspace design that replaces them is not built; a monorepo member with a URL source is not fetched; footprints are path level, so `refs/notes/sharp/symbols` is never written; the changeset size limit and the affected-crate tests after landing are not built; transport carries branches, tags and tracking refs but not Sharp's notes, operation log or episode refs; `write-changeset` cannot create a root commit.

## The confound corpus (§13)

Twenty-eight merges that plain git gets wrong, each with the outcome Sharp owes. The runner shadows the `git` binary for every `sharp` call, so a Sharp that shells out fails the whole corpus.

```sh
cargo build -p sharp --bin sharp
SHARP=target/debug/sharp bash crates/sharp/tests/confound/run.sh
# ... | cases: 28, git mismatches: 0, sharp mismatches: 0
SHARP=target/debug/sharp bash crates/sharp/tests/confound/run.sh --keep 04-rename-file-vs-edit
```

`TMPDIR` chooses where the throwaway repositories go. See [`tests/confound/README.md`](tests/confound/README.md).

## Developing

```sh
rustup component add rust-analyzer                         # once: the merge and scenario tests run it
(cd crates/sharp/ts-bridge && bun install --frozen-lockfile) # once: the bridge's pinned typescript
cargo test -p sharp                      # every test, none ignored
cargo build -p sharp --features postgres # the legacy Postgres modules sf-cli and sf-loop link
```

No test is ignored or skipped for a missing tool. A test that needs `cargo`, `rust-analyzer`, or `bun` with the bridge's `typescript` package checks for it first and fails by the tool's name. Install bun at the version [`ci/bun.version`](../../ci/bun.version) pins. The CI image (`ci/Dockerfile`) installs all of them at build time and sets `NODE_PATH` to its copy of `typescript`. The Postgres tests in `tests/postgres.rs` build only with `--features postgres` and stay ignored until `sharp-retire-postgres-modules` in the plan removes them.

`gitlib.rs` is the one module that talks to gitoxide. Every other module goes through it. `grep -rn 'Command::new' src` must list only clap's builder, the gate command, the hooks, `cargo check`, and the language servers. Sharp never starts `git`.
