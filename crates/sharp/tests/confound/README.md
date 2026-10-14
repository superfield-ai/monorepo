# The confound corpus

A runnable set of merges that plain git gets wrong, with the outcome the
Sharp git overlay owes for each one.

## What it proves

Every case here is a merge of branch `b` into branch `a` that confounds
`git merge-tree --write-tree a b` in one of two ways:

- `conflict`: git exits 1 and leaves markers, although the merge has an
  unambiguous answer or an honest dilemma.
- `wrong`: git exits 0 with a clean tree that fails the case's `check`
  (usually `cargo check`). This is the silent breakage of whitepaper §1.

For each case, `expect.toml` records what Sharp owes under
[`git-backed-design.md`](../../docs/git-backed-design.md) §5 and §5.1:

- `sharp = "clean"`: `sharp projection b --target a` reports `clean` and
  the projection tree passes `check`.
- `sharp = "dilemma"`: the projection reports `dilemma` with terms. This is
  the honest expectation whenever two resolutions are both valid, or when
  the fix needs a value nobody wrote (a new argument, a new method body).
  A dilemma is never a failure here. A `clean` status with a broken tree is.

Expectations follow the design documents, not the current reach of
`src/tier1.rs`. The ladder resolves rename redirection, symbol-rename
propagation, AST whitespace equivalence, concat additions, and modify/delete
escalation. Cases that need more than that (adjacent edits to two
functions, comment-versus-code, import reordering, wrap-and-reindent,
identical deletion with a neighbouring edit, duplicate imports) are marked
`clean` because whitepaper §1 and taxonomy section A say the answer is
unambiguous. When they fail against a real binary, the scoreboard names the
gap. That is the point of the corpus.

## Layout

```
tests/confound/
  README.md
  run.sh                     the runner, bash only
  cases/_lib.sh              repo_init, crate, commit, branch
  cases/NN-slug/setup.sh     builds a throwaway repo in $1
  cases/NN-slug/expect.toml  git, sharp, check, taxonomy
```

`setup.sh <dir>` creates a repository in `<dir>` with a base commit on
`main`, a branch `a` and a branch `b`, using only git and coreutils. Rust
cases write the same files `cargo init --lib --vcs none` would, so cargo is
only needed to run `check`. Each crate is a few lines and has no
dependencies.

`expect.toml` keys:

| key        | values                                                       |
| ---------- | ------------------------------------------------------------ |
| `git`      | `conflict` or `wrong`                                        |
| `sharp`    | `clean` or `dilemma`                                         |
| `check`    | a shell command run inside the merged tree; exit 0 is a pass |
| `taxonomy` | an id from `docs/merge-conflict-taxonomy.md`                 |

## How to run

```sh
bash crates/sharp/tests/confound/run.sh            # all cases
bash crates/sharp/tests/confound/run.sh 03-rename-fn-stale-call
SHARP=target/debug/sharp bash crates/sharp/tests/confound/run.sh
bash crates/sharp/tests/confound/run.sh --keep     # keep the temp dir
```

Needs bash, git 2.38 or newer (`merge-tree --write-tree`), tar, and cargo
for the Rust checks. Rust checks run offline with a shared
`CARGO_TARGET_DIR` under the temp dir.

Per case the runner:

1. runs `setup.sh` into a temp dir;
2. runs `git merge-tree --write-tree a b`. Exit 1 is `conflict`. Exit 0
   extracts the tree with `git archive` and runs `check`: a failing check is
   `wrong`, a passing one is `clean-ok`, which means the case does not
   confound git and the fixture is broken;
3. when a `sharp` binary is on `PATH` or given as `SHARP`, runs
   `sharp projection b --target a` inside the repo, reads the status word
   from its output, finds the projection tree at
   `refs/sharp/projections/a/b` (or a `tree` field in the output), extracts
   it with `git archive` and runs `check` in it.

Exit status: non-zero if any git expectation fails, or, with a binary
present, if any sharp expectation fails. Without a binary the sharp and
check columns are `-` and the run ends with a note.

## How to read the scoreboard

```
| case | taxonomy | git | sharp | check | result |
```

- `git`: `conflict`, `wrong`, `clean-ok`, or `error(N)`. Every row must
  show `conflict` or `wrong`.
- `sharp`: the status word Sharp printed, `unknown` if none was found, or
  `error(N)` on a non-zero exit with no status.
- `check`: `pass`, `fail`, or `no-tree` when no projection tree was found.
  For a `dilemma` expectation the check result is informational.
- `result`: `ok` when both columns match `expect.toml`, otherwise `FAIL`
  with the expectation.

A `FAIL` on a `clean` row with `check = fail` is a broken merge Sharp
called clean. A `FAIL` on a `dilemma` row with `sharp = clean` is the same
thing. Both are the failure the gate of §6 exists to prevent.

## Cases

| case                              | taxonomy | git      | sharp   | shape                                                            |
| --------------------------------- | -------- | -------- | ------- | ---------------------------------------------------------------- |
| 01-adjacent-insert-one-fn         | A1       | conflict | clean   | both insert a statement after the same line of one function      |
| 02-adjacent-fns-edit              | D1       | conflict | clean   | two one-line functions on adjacent lines, each side edits one    |
| 03-rename-fn-stale-call           | B1       | wrong    | clean   | a renames a function, b adds a caller of the old name            |
| 04-rename-file-vs-edit            | D4       | conflict | clean   | a renames and reformats a file, b edits the old path             |
| 05-concat-impl-additions          | A2       | conflict | clean   | different methods appended to one impl block                     |
| 06-concat-enum-variants           | A4       | conflict | clean   | different variants appended to one enum                          |
| 07-whitespace-vs-edit             | A5       | conflict | clean   | rustfmt on one side, a value change on the other                 |
| 08-modify-delete                  | C3       | conflict | dilemma | a deletes a module, b edits it                                   |
| 09-import-reorder-vs-new-import   | A3       | conflict | clean   | a sorts the use block, b adds a use line                         |
| 10-match-arms                     | A1       | conflict | clean   | different arms added before the wildcard                         |
| 11-tests-same-module              | A2       | conflict | clean   | different tests appended to one test module                      |
| 12-struct-field-vs-new-ctor       | D3       | wrong    | dilemma | a adds a field, b writes a struct literal of the old shape       |
| 13-signature-change-new-caller    | B2       | wrong    | dilemma | a adds a parameter, b adds a caller with the old arity           |
| 14-comment-vs-code                | A7       | conflict | clean   | a rewrites a comment, b edits the line under it                  |
| 15-config-divergence              | C5       | conflict | dilemma | both set one TOML key to different values                        |
| 16-rename-plus-edit-inside        | D4       | conflict | clean   | a renames the file and a parameter, b edits the expression       |
| 17-identical-delete-adjacent-edit | A10      | conflict | clean   | both delete the same lines, a also edits the next line           |
| 18-trait-method-stale-impl        | B7       | wrong    | dilemma | a adds a trait method, b adds an implementor without it          |
| 19-enum-variant-vs-new-match      | B8       | wrong    | dilemma | a adds a variant, b adds an exhaustive match                     |
| 20-same-symbol-both-add           | B11      | wrong    | dilemma | both add `fn clamp` with different bodies in different places    |
| 21-schema-migrations              | C8       | wrong    | dilemma | both add migration 0002 with different names                     |
| 22-delete-decl-new-caller         | B3       | wrong    | dilemma | a deletes a function, b adds a caller of it                      |
| 23-reverse-rename-direction       | B1       | wrong    | clean   | case 03 with the rename on b and the stale caller on a           |
| 24-wrap-reindent                  | A6       | conflict | clean   | a wraps the body in `if let`, b changes a value inside           |
| 25-trailing-newline               | A9       | conflict | clean   | a adds a trailing newline, b edits the last line                 |
| 26-crlf-vs-edit                   | A8       | conflict | clean   | a normalises CRLF to LF, b edits one value                       |
| 27-duplicate-import               | B13      | wrong    | clean   | both add the same use line at different anchors                  |
| 28-rename-rename                  | C6       | conflict | dilemma | both rename the same file to different names                     |

A file mode change against a content edit (A11) was tried and dropped:
git's `ort` strategy merges it correctly, so it does not confound git.

## Adding a case

Copy a neighbouring directory, keep the crate name unique, and make sure
`git merge-tree --write-tree a b` conflicts or produces a tree that fails
`check`. Run `run.sh <case>` with no binary: the git column must read
`conflict` or `wrong`. Pick `sharp = "dilemma"` only when two resolutions
are both valid or the fix needs a value nobody wrote. Name the taxonomy row
in `expect.toml` and in the table above.
