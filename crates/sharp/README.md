# sharp

Agent version control on git's formats.

Sharp is one binary that an agent uses instead of `git`. It stores everything in a standard git repository, blobs, trees, commits, refs and notes, through the gitoxide library, and never runs the `git` program. A machine running Sharp does not need git installed. A repository Sharp has worked on is an ordinary repository that any git client, including GitHub, reads without change.

An agent never checks out. It reads objects by id, sends changed files, and receives commit ids. The only tree that touches disk is a scratch directory Sharp creates for the gate and deletes afterwards. Every verb prints one JSON object on stdout; on failure it prints one JSON error on stderr and exits with a fixed code.

The design of record is [`docs/git-backed-design.md`](docs/git-backed-design.md). Section numbers below refer to it.

## One build, for the binary and for a library consumer

Every verb and every module is in the one build. Sharp has no cargo feature. "Platform links Sharp directly" (Owner decision, 22 December 2026, recorded in [`docs/prototypes/forge-prototype-plan.md`](../../docs/prototypes/forge-prototype-plan.md) section 3), so Platform is the first library consumer of the merge verbs. Until that date they sat behind the feature `non-selection-verbs`, which waited for the land gate fix `sharp-land-gate-policy-from-trunk-and-no-build-scripts`. That fix is in [`src/land.rs`](src/land.rs) and [`src/rust_analyzer_client.rs`](src/rust_analyzer_client.rs). `sharp symbol-selection`, which `ci/select-packages.sh` runs, is unchanged.

A consumer calls the function behind a verb, never the command line:

| Verb                          | Function                                                               |
| ----------------------------- | ---------------------------------------------------------------------- |
| `read`, `tree`, `log`, `diff` | `readverbs::read`, `readverbs::tree`, `logverb::log`, `diffverb::diff` |
| `write-changeset`             | `changeset::write_changeset`                                           |
| `admit`                       | `admit::admit`                                                         |
| `projection`                  | `projection_git::compute_with`, `ensure_with`                          |
| `dilemma`, `resolve`          | `dilemma::dilemma`, `dilemma::resolve`                                 |
| `land`, `land --fission`      | `land::land_report`, `land::fission_report`                            |
| `undo`                        | `ops::undo`                                                            |

Three rules are engineering choices of this feature, not owner decisions. A library function prints nothing: a landing that stops returns its report in `land::Stopped`. A function that can run the gate takes the runner, so the caller chooses the sandbox by name. The gate starts its own runtime, so an async server calls these functions from a blocking thread. [`tests/library_consumer.rs`](tests/library_consumer.rs) is a consumer that calls each one.

## What is built and what is specified only

Built, with tests, in this crate:

- every verb of the §10 table except `watch` and `mono land`: reading, changesets, projections and dilemmas, the gate and `land`, the operation log and `undo`, tasks on episode refs, `admit`, transport, and the monorepo projection over local members;
- the Rust semantic merge (Tier 1) with rust-analyzer and a `cargo check` gate, and the TypeScript merge path through the tsserver bridge, which has no compile gate of its own;
- pre-merge hooks on the landing path;
- the episode library that `sharp task` writes.

Specified only, with no code behind it:

- `watch` and `mono land`, which exit 64, and the organisation workspace ([`docs/workspace-backend.md`](docs/workspace-backend.md));
- symbol-level footprints, write-time admission and semantic patches ([`docs/write-time-mergeability.md`](docs/write-time-mergeability.md), [`docs/semantic-patches.md`](docs/semantic-patches.md));
- Tier-2 oracle scoring: [`src/oracle.rs`](src/oracle.rs) is a scaffold that never fires;
- the differential test harness against git ([`docs/test-plan.md`](docs/test-plan.md));
- everything marked [design target] in [`docs/whitepaper.md`](docs/whitepaper.md);
- the gaps listed in "Not built" below and in §16.2 of the design.

## Install

```sh
cargo build -p sharp --bin sharp            # target/debug/sharp
cargo install --path crates/sharp           # ~/.cargo/bin/sharp
```

Sharp has no runtime dependency. The gate (§7) runs whatever the tree asks for: `cargo check` when the tree holds `Cargo.toml`, `tsc --noEmit` for `tsconfig.json`, `go vet` for `go.mod`, or the command in `.sharp/policy.toml`. The gate command, its timeout, the push remote and the pre-merge hooks come from the target (trunk) tip's `.sharp/policy.toml` and `.sharp/hooks`, never from the candidate being landed. Semantic merge starts `rust-analyzer` with build scripts and proc macros off. Its `cargo check` runs the merged crate's build script, so it runs through the sandbox launcher named by `SHARP_CHECK_SANDBOX` (the repository ships `scripts/sharp-check-sandbox`, over fastenv) and refuses with `sandbox_unavailable` when none is set (`git-backed-design.md` §10.1 and §16). Language servers (`rust-analyzer`, the tsserver bridge) are optional and found at run time.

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

## Modules

Each module's header links the section of the docs it implements.

| Module                                                                                                                                                                                         | What it does                                                    |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------- |
| [`main.rs`](src/main.rs), [`cli.rs`](src/cli.rs)                                                                                                                                               | the binary and the verb table (§10)                             |
| [`gitlib.rs`](src/gitlib.rs)                                                                                                                                                                   | the one module that talks to gitoxide (§3, §14)                 |
| [`readverbs.rs`](src/readverbs.rs), [`show.rs`](src/show.rs), [`logverb.rs`](src/logverb.rs), [`diffverb.rs`](src/diffverb.rs), [`blameverb.rs`](src/blameverb.rs)                             | `read`, `tree`, `show`, `log`, `diff`, `blame`                  |
| [`changeset.rs`](src/changeset.rs)                                                                                                                                                             | `write-changeset` and footprint notes (§5)                      |
| [`projection_git.rs`](src/projection_git.rs), [`dilemma.rs`](src/dilemma.rs)                                                                                                                   | `projection`, `dilemma`, `resolve` (§6, §6.1)                   |
| [`land.rs`](src/land.rs), [`hooks.rs`](src/hooks.rs)                                                                                                                                           | the gate, `land`, `--fission`, pre-merge hooks (§7, §8, §12)    |
| [`ops.rs`](src/ops.rs)                                                                                                                                                                         | the operation log and `undo` (§8.1)                             |
| [`task.rs`](src/task.rs), [`episode.rs`](src/episode.rs)                                                                                                                                       | `task` verbs and the episode library (§9)                       |
| [`admit.rs`](src/admit.rs)                                                                                                                                                                     | `admit` (§12)                                                   |
| [`transport.rs`](src/transport.rs)                                                                                                                                                             | `clone`, `fetch`, `push` (§3)                                   |
| [`mono.rs`](src/mono.rs), [`watch.rs`](src/watch.rs)                                                                                                                                           | the monorepo projection (§11); `watch` exits 64                 |
| [`tier1.rs`](src/tier1.rs), [`textmerge.rs`](src/textmerge.rs), [`file_rename.rs`](src/file_rename.rs)                                                                                         | the Tier-1 merge driver, line and token merge, rename detection |
| [`semantic_merge.rs`](src/semantic_merge.rs), [`rust_analyzer_client.rs`](src/rust_analyzer_client.rs), [`cargo_check.rs`](src/cargo_check.rs), [`ast_equivalence.rs`](src/ast_equivalence.rs) | the Rust semantic merge and its gate                            |
| [`semantic_merge_ts.rs`](src/semantic_merge_ts.rs), [`tsserver_bridge_client.rs`](src/tsserver_bridge_client.rs), [`ts-bridge/`](ts-bridge/)                                                   | the TypeScript merge path                                       |
| [`oracle.rs`](src/oracle.rs)                                                                                                                                                                   | Tier-2 scoring scaffold, never fired                            |
| [`error.rs`](src/error.rs)                                                                                                                                                                     | the error kinds and exit codes                                  |

`gitlib.rs` is the one module that talks to gitoxide. Every other module goes through it. `grep -rn 'Command::new' src` must list only clap's builder, the gate command, the hooks, `cargo check`, and the language servers. Sharp never starts `git`.

## Running the tests

```sh
rustup component add rust-analyzer                         # once: the merge and scenario tests run it
(cd crates/sharp/ts-bridge && bun install --frozen-lockfile) # once: the bridge's pinned typescript
cargo test -p sharp                      # every test, none ignored
cargo test -p sharp --test scenarios     # the 12 Rust merge fixtures under tests/scenarios
```

No test is ignored or skipped for a missing tool. A test that needs `cargo`, `rust-analyzer`, or `bun` with the bridge's `typescript` package checks for it first and fails by the tool's name. Install bun at the version [`ci/bun.version`](../../ci/bun.version) pins. Sharp has no database and no cargo feature. [`tests/no_database.rs`](tests/no_database.rs) fails if `sqlx`, a `postgres` feature or a Superfield crate comes back.

## What CI covers

- `scripts/ci-gates.sh ci`, the forgectl CI command, runs `cargo test -p sharp`: the unit tests, [`tests/integration.rs`](tests/integration.rs), the scenario fixtures and the other files under [`tests/`](tests/). The CI image ([`ci/Dockerfile`](../../ci/Dockerfile)) installs rust-analyzer, bun and the bridge's `typescript`, and sets `NODE_PATH`.
- `scripts/ci-gates.sh fast` and `docs` check Sharp's documents: every path the docs cite exists or is labelled ([`scripts/check-sharp-doc-paths.py`](../../scripts/check-sharp-doc-paths.py)), every whitepaper section reference resolves, every source comment's doc link resolves, and every link in this README resolves ([`scripts/check-sharp-readme-links.py`](../../scripts/check-sharp-readme-links.py)).
- The confound corpus is not in CI. Run it by hand as shown above.

The canonical list is "What CI evidence covers" in section 4 of [`docs/engineering-strategy.md`](../../docs/engineering-strategy.md).

## Reading order

Start with the design of record. Read the rest by what you need.

**Specification of what is built**

1. [`git-backed-design.md`](docs/git-backed-design.md): the design of record. It wins every disagreement.
2. [`storage-substrate.md`](docs/storage-substrate.md): the substrate contract, a bare git repository plus a rebuildable index.
3. [`git-interop.md`](docs/git-interop.md): how a Sharp repository is a git repository.
4. [`projections.md`](docs/projections.md): the projection lifecycle and its tests.
5. [`episodes.md`](docs/episodes.md), then [`agent-harness-integration.md`](docs/agent-harness-integration.md): the episode model, then its Rust API.
6. [`hooks.md`](docs/hooks.md), then [`hooks-guide.md`](docs/hooks-guide.md): the hook reference, then a practical guide.
7. [`server-config.md`](docs/server-config.md) and [`server-operations.md`](docs/server-operations.md): configuration and operations; each setting says whether it is built.
8. [`merge-conflict-taxonomy.md`](docs/merge-conflict-taxonomy.md): the conflict classes the scenario fixtures cover.

**Plans**

9. [`v1-plan.md`](docs/v1-plan.md): v1 scope, with a table of what exists.
10. [`engineering-plan.md`](docs/engineering-plan.md): the design-level breakdown, with a table of what exists.
11. [`test-plan.md`](docs/test-plan.md): the differential test harness, mostly a design target.
12. [`research.md`](docs/research.md): questions outside v1.

**Design papers, not built unless they say so**

13. [`whitepaper.md`](docs/whitepaper.md): the protocol, labelled [v1] or [design target] throughout.
14. [`workspace-backend.md`](docs/workspace-backend.md): the organisation workspace.
15. [`branch-semantics.md`](docs/branch-semantics.md): branches as operation sets, fission and the plan loop.
16. [`semantic-patches.md`](docs/semantic-patches.md): the formal model of independence.
17. [`write-time-mergeability.md`](docs/write-time-mergeability.md): admission-controlled writes.
18. [`monorepo-isolation.md`](docs/monorepo-isolation.md): cross-repository changes, partly superseded by §11.
19. [`jj-adoption.md`](docs/jj-adoption.md): ideas taken from Jujutsu, re-based on git.
20. [`snapshots-vs-patches.md`](docs/snapshots-vs-patches.md): why snapshots, not patches. It was written against the retired Postgres store.
21. [`client-architecture.md`](docs/client-architecture.md): the retired client design and what replaced it.
22. [`postgres-storage-plugin.md`](docs/postgres-storage-plugin.md): the retired Postgres schema, kept as history.
23. [`scale-limits.md`](docs/scale-limits.md): bounds of the retired store; §15 of the design holds the current scale posture.

**Comparisons**

24. [`comparison-to-anthropic-scion.md`](docs/comparison-to-anthropic-scion.md): Scion and Sharp at opposite ends of the scale.
25. [`comparison-jujutsu.md`](docs/comparison-jujutsu.md): Sharp and Jujutsu.
26. [`comparison-merge-theories.md`](docs/comparison-merge-theories.md): CRDTs, patch theory and Jujutsu's conflict algebra.
