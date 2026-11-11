# Sharp Hooks

> **Pre-merge hooks are wired into the landing path, owner decision 2026-10-14 (review item 7).** They are not dormant. `sharp land` runs every `pre-merge` hook in the gate's scratch directory after the gate passes, and a non-zero exit or a timeout vetoes the landing (`crates/sharp/src/land.rs` and [`git-backed-design.md`](./git-backed-design.md) §7). Any merge path that lands a tree must run them. `tier1_merge` and `semantic_merge_ts` run them against the merged tree when their `workspace_root` option is set (`crates/sharp/src/tier1.rs`, `crates/sharp/src/semantic_merge_ts.rs`). The other `HookEvent` variants stay declared and unfired, and this decision does not cover them.

Reference for the Sharp hooks system (whitepaper.md, "The merge paths as built"; engineering-plan §7a).

`tier1_merge` is toolchain-free. The Rust path `semantic_merge_rust` consults rust-analyzer and gates on `cargo check`. The TypeScript path `semantic_merge_ts` consults the tsserver bridge and has no compile gate. `land` runs a gate command it detects from the tree. Project-specific checks — `tsc --noEmit` on the library TypeScript path, linters, project tests — are layered on through hooks. This keeps the merge contract portable across languages and toolchains while making the operationally common practice ("don't merge anything that doesn't compile") trivial to opt into.

---

## Events

`HookEvent` (`crates/sharp/src/hooks.rs`) declares five events. Only `pre-merge` fires today, and only from three call sites:

| Call site                                         | When `pre-merge` runs                                 | A veto becomes      |
| ------------------------------------------------- | ----------------------------------------------------- | ------------------- |
| `gate_in` in `src/land.rs`                        | Every `sharp land`, after the gate command passes     | `HookVeto`, exit 2  |
| `run_hook_gate` in `src/tier1.rs`                 | `tier1_merge` with `Tier1Options::workspace_root` set | a `Dilemma` outcome |
| `semantic_merge_ts` in `src/semantic_merge_ts.rs` | `TsMergeOptions::workspace_root` set                  | `HookVeto`          |

<!-- SCOUT(sharp-land-gate-policy-from-trunk-and-no-build-scripts) DOC: if the land gate is kept, say `land` discovers hooks in the target (trunk) tip, not the candidate tree. -->

`semantic_merge_rust` and `sharp projection` run no hook. The library call sites discover hooks under `workspace_root`. `land` discovers them in the candidate tree.

| Event         | When it fires                                                    | Veto? | Status    |
| ------------- | ---------------------------------------------------------------- | ----- | --------- |
| `pre-commit`  | Before `write-changeset` writes a commit                         | Yes   | Not built |
| `post-commit` | After a changeset has been written and its ref advanced          | No    | Not built |
| `pre-merge`   | In the gate's scratch directory of `land`, after the gate passes | Yes   | Built     |
| `post-merge`  | After a successful landing                                       | No    | Not built |
| `pre-push`    | Before `push` sends objects                                      | Yes   | Not built |

A **veto** means that a non-zero exit code or a timeout refuses the operation. There is no server, so there is no server-side hook and no `pre-receive` event.

---

## Location

Hooks live in the repository tree under `.sharp/hooks/<event>/`. Any executable file in that directory is a hook for that event. Multiple hooks per event run in lexicographic order by filename. Non-executable files are skipped.

```
my-repo/
└── .sharp/
    └── hooks/
        └── pre-merge/
            ├── 10-tsc-noemit
            └── 20-clippy
```

<!-- SCOUT(sharp-land-gate-policy-from-trunk-and-no-build-scripts) DOC: if the land gate is kept, rewrite this paragraph: land reads pre-merge hooks from the target (trunk) tip, so the branch being landed cannot add, change or remove one. -->

`land` discovers hooks in the candidate tree it materialised, so the hooks that run are the ones committed on the branch being landed. A hook is versioned and reviewed like any other file.

No stock example hooks ship with Sharp. The TypeScript prototype's examples were deleted with it. [`hooks-guide.md`](./hooks-guide.md) shows hooks to copy.

---

## Payload (stdin)

Each hook receives a JSON object on stdin. `land` sends:

```json
{
  "event": "pre-merge",
  "tree": "<candidate tree id>",
  "trunk": "<trunk ref>",
  "candidate_root": "<scratch directory>"
}
```

The hook's working directory is the candidate tree on disk, so a hook can run `tsc --noEmit` or `cargo check` directly. The environment carries `SHARP_HOOK=1`.

---

## Exit Codes

| Exit code | Meaning                 |
| --------- | ----------------------- |
| `0`       | Hook passed; proceed    |
| Non-zero  | Veto: the landing stops |

Stdout and stderr are captured. When a hook vetoes, `land` refuses and its JSON error names the hook and its exit code or timeout, with trimmed stderr. Stdout reaches no caller.

---

## Timeout

Under `land`, each hook shares the gate's timeout: `[gate] timeout_seconds` in `.sharp/policy.toml`, default 600 seconds ([`server-config.md`](./server-config.md) §2.1). A library caller sets `HookExecOptions::timeout_ms`, default 60 000 ms. A hook that exceeds the timeout is killed with its whole process group, so nothing it spawned outlives the veto, and it is treated as a non-zero exit.

A hook that cannot be started is reported as exit code -1 with the spawn error on stderr. One case is retried: when exec fails with `ETXTBSY` (text file busy), because a hook file that was just written can still be held open by a fork on another thread, `run_hook` tries again up to five more times, 10 ms apart, before reporting the failure (`SPAWN_BUSY_RETRIES` in `crates/sharp/src/hooks.rs`; the error is matched by errno 26 because the workspace MSRV predates `ErrorKind::ExecutableFileBusy`). Every other spawn error is reported at once.

---

## Security Notes

Hooks are executables that run with the **full developer environment**. They inherit:

- `HOME` and all user-level config files
- `RUSTUP_HOME`, `CARGO_HOME`, `GOPATH`, and other toolchain paths
- Any secrets present in environment variables at the time `sharp land` is invoked
- The current user's filesystem access

<!-- SCOUT(sharp-land-gate-policy-from-trunk-and-no-build-scripts) DOC: if the land gate is kept, say that pre-merge hooks come from the target tip, so a landing branch cannot add or remove one; rewrite this threat-model paragraph and the "Review hooks like code" bullet. -->

This is the same threat model as Git hooks, with one difference: a hook comes from the branch being landed. Implications:

- **Review hooks like code.** A branch that adds a malicious hook runs it on the landing host when it lands. Land only branches whose `.sharp/hooks/` you trust.
- **Run `land` with least privilege.** Do not run it as root.
- **Environment isolation.** For production use, consider wrapping hooks with an explicit `env -i` invocation to control exactly which environment variables are visible.
