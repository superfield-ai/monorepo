# Why Rust target dirs reached 800 GB (scout, 2 November 2026)

Feature: `scout-why-rust-target-dirs-reached-800gb`. Read-only measurement. Nothing was deleted.

Inventory tool: `scripts/inventory-rust-targets.sh` (finds every directory holding a cargo `CACHEDIR.TAG` or `.rustc_info.json`, whatever its name or depth, under the given roots, default `$HOME`).

## 1. Inventory and reconciliation

| Run                                  | Total    | Dirs | Note                                                              |
| ------------------------------------ | -------- | ---- | ----------------------------------------------------------------- |
| First pass (script v1, 10 min walk)  | 925.8 GB | 188  | Output was lost to a tee bug (fixed). Totals only, from stderr.   |
| Second pass (04:21)                  | 508.4 GB | 93   | Full TSV kept.                                                    |
| Third pass (04:23)                   | 496.7 GB | 93   | The 11.7 GB difference is `cl-target-melt-ui`, deleted by a peer. |
| Glob patterns in the feature problem | 240 GB   | 264  | Misses `target-*` variants, `.local/state`, and other repos.      |

Findings:

- The glob search missed about half of the bytes. The largest miss is `~/tmp/superfield-worktrees/atomica-aptos/target-baseline` (90.6 GB, another repository, not monorepo). The next is `~/.local/state/forgectl/*/cache/*/ci/target/per-checkout-*` (41.5 GB across 10 dirs, written by `forgectl run-ci`). Third is the main checkout `~/superfield/monorepo/target/cli` (31.9 GB).
- The owner figure of about 800 GB sits between the first pass (925.8 GB) and the later passes (about 500 GB). Between the first and second pass the count fell from 188 to 93 dirs while `df` used space stayed at 702 to 714 GB. So the drop is not explained by reclaimed disk. Not proven: peer workers created and removed `cl-target-*` dirs (the first pass reported `stat` failures on `cl-target-nexum` mid-walk), and the first pass may have counted transient dirs. Treat 500 GB as the steady figure and 800 to 900 GB as the peak with live cheap-loop workers.
- `df` shows 702 to 714 GB used on `/drive2` in total. Rust build output is 497 GB of that. The other 205 to 217 GB is not cargo output (junk test dirs under `~/tmp` with 200k entries, repos, caches).
- Not covered: other users, the root disk (`/tmp` is off limits to this scout), deleted-but-open files. Two dirs are root-owned (`monorepo-ci-target` 3.5 GB, `melt-bridge-root/target` 1.3 GB) and cannot be removed by the developer user.

## 2. Root-cause breakdown (second pass, 508.4 GB, 93 dirs)

| Cause                                                                                     |       GB | Dirs | How measured                                              |
| ----------------------------------------------------------------------------------------- | -------: | ---: | --------------------------------------------------------- |
| `monorepo-ci-user-<name>` per-feature copies (AGENTS.md:35 command with a new `$d`)       |    102.9 |   15 | inventory, path pattern                                   |
| Other ad hoc private dirs (`tgt-*`, `ct-*`, `cg/*`, `sched-*`, `melt-prov-ci`, `cargo-*`) |     99.9 |   43 | inventory                                                 |
| Another repository (`atomica-aptos/target-baseline`)                                      |     90.6 |    1 | inventory, out of monorepo scope                          |
| `~/tmp/cargo-target/<feature>` (one dir per feature, 2 to 14 GB)                          |     50.4 |    5 | inventory                                                 |
| `forgectl run-ci` per-checkout targets under `~/.local/state/forgectl`                    |     41.5 |   10 | inventory                                                 |
| `monorepo-ci-user/target` (the AGENTS.md:35 shared name)                                  |     40.4 |    1 | inventory                                                 |
| Main checkout `target/cli` (the `.cargo/config.toml` default)                             |     31.9 |    1 | inventory                                                 |
| Build variants inside `monorepo-ci-user` (`target-br`, `-mn`, `-sb`, `-sm`, `-wasm`, ...) |     22.5 |    7 | inventory                                                 |
| `cl-target-*` private dirs from AGENTS.md:43 (cheap loop workers)                         |     11.7 |    1 | inventory (peers deleted the rest during this scout)      |
| Monorepo worktree `target/cli`, branch merged                                             |      8.8 |    3 | inventory plus `git branch --merged main`                 |
| Monorepo worktree `target/cli`, branch unmerged                                           |      3.0 |    4 | inventory                                                 |
| Root-owned                                                                                |      4.7 |    2 | inventory                                                 |
| Shared store `~/.cache/forge-rustc-cache` (RES-01)                                        |    0.001 |  n/a | `du`: 1.3 MB. Idle. It holds nothing worth the name.      |

Reading:

- Only 2 percent of the bytes (11.8 GB) are per-worktree `target/cli` dirs inside monorepo worktrees, and the main checkout adds 6 percent. The rest is dirs a person or agent named by hand: ad hoc dirs, `monorepo-ci-user*`, `cargo-target/*` and a second repository. The per-worktree default is not the main driver here.
- The fan-out is by name, not by worktree. `monorepo-ci-user-<name>` copies (15 dirs, 103 GB) exist because the AGENTS.md:35 command sets `d=$HOME/tmp/monorepo-ci-user` and workers edited the name to avoid cargo's target-dir lock.
- Build variants in one dir: 22.5 GB over 7 `target-*` dirs plus `target-wtgit` 4.9 GB. Each is a full second compile of the workspace.

### Duplicate dependency artifacts (hash measurement)

Measured by `sha256sum` of every `deps/` file (not `.d`) of the five largest `monorepo-ci-user-*` dirs: main, mine, sched, credorch-main, credorch. Raw data: 53.5 GB over 8,676 files.

- Byte-identical across dirs: 6.8 GB, 13 percent.
- Same file name (crate plus metadata hash) as `main`: mine 97 percent, sched 96 percent, credorch 16 percent. credorch is on a different feature set.
- So 96 to 97 percent of compile output is the same compile of the same crate at the same version. Only 12 percent is byte-identical. rustc embeds the build path and debug info in each artifact, so the copies differ. A file-level dedup (reflink, hardlink, `rdfind`) would save about 13 percent. A compile cache keyed on rustc inputs (`forge-rustc-cache`) avoids the compile and the copy and so addresses the other 85 percent.



## 3. Why `superfield-shared-compile-cache` did not prevent it

The design (`ctl/docs/technical/rustc-cache.md`) works by one file: `$HOME/tmp/superfield-worktrees/<repo>/.cargo/config.toml`, written by `forgectl cache enable`. Measured on 2 November 2026:

1. The file does not exist. `~/tmp/superfield-worktrees/monorepo/.cargo` is absent. `~/.cargo/config.toml` is absent too, so the `sccache` and rustc-wrapper that the repo's `.cargo/config.toml` comment points at is not configured either. `enable` was never run, by design: "it is a per-repo, explicit step" (rustc-cache.md, Scope). Nobody owned that step.
2. The store is empty: `~/.cache/forge-rustc-cache` is 1.3 MB.
3. The CI-image command in root AGENTS.md (line 35) bypasses the wrapper twice. It sets `HOME="$d/home"` and `CARGO_TARGET_DIR="$d/target"`, so the config above is not read. It mounts neither `forge-rustc-cache` nor the store, so even a config would find no wrapper in the image.
4. The only path that mounts the wrapper is `forgectl run-ci` (`.forgectl.yaml:83` `ci.rustc_cache: true`). That command is paused ("Planner only, decided 30 October 2026"). The 10 `per-checkout-*` dirs (41.5 GB) in `~/.local/state/forgectl` are its pre-pause output, and even there each run keeps its own target.
5. The repo's `.cargo/config.toml` sets `target-dir = "target/cli"`, so every checkout and worktree builds its own full target by default.

Instructions and defaults that steer agents to private dirs:

- AGENTS.md:35 hard-codes `d=$HOME/tmp/monorepo-ci-user` and `CARGO_TARGET_DIR="$d/target"`. Concurrent workers get cargo's lock wait, so they pick a new `$d`. This produced 15 `monorepo-ci-user-<name>` dirs (103 GB).
- AGENTS.md:43: "Give a parallel worker a private `CARGO_TARGET_DIR` and delete it when done." It names no wrapper, no store, no root, and no enforcement of "delete it when done". The `cl-target-*` dirs that existed at the start of this scout were gone or going within minutes (peers deleted them), so that part works when the worker follows it. The ad hoc dirs (`tgt-*`, `ct-*`, `cg`, `cargo-vs`, ...) were never removed (99.9 GB, 43 dirs, last used 20 to 30 October).
- `rustc-cache.md` itself says a shared `CARGO_TARGET_DIR` is not the fix (cargo locks per target dir). The only lock-free fix is a compile store, which was off.
- No release: sweeping is disarmed (`build-cleanup-disarmed`, merged 15 October 2026) and `build-cleanup-tmp-target-dirs` has not landed. Nothing frees a dir when its feature merges. Only 8.8 GB of the 508 GB belongs to a merged branch that is still discoverable. Most dirs have no worktree link at all, so merge state cannot be recovered (inventory column `no-worktree`).

## 4. Remediation evaluation

| Candidate                                                          | Verdict           | Plan feature                                      |
| ------------------------------------------------------------------ | ----------------- | ------------------------------------------------- |
| Corrected AGENTS.md instruction for parallel workers               | File              | `agents-md-parallel-worker-build-dir`             |
| Reference-counted release of build outputs (RM-5)                  | File              | `build-output-refcount-release`                   |
| Per-node disk ledger and budget (RM-6)                             | File              | `node-disk-ledger-and-budget`                     |
| Target dir as a copy-on-write layer over the shared store (RM-2)   | File (revised)    | `rustc-cache-restore-by-link`                     |
| `loop-shared-compile-store-for-hand-runs` (RES-01)                 | Keep and widen    | existing feature, handoff updated                 |

RM-2 as a copy-on-write layer: first rejected on the 13 percent figure in section 2, then reversed by the controlled comparison in section 5. That 13 percent is for independent compiles. A store hit restores byte-identical artifacts, so linking them (reflink, else hardlink) would share every restored byte. The wrapper copies them today. Filed as `rustc-cache-restore-by-link`.

Keep `loop-shared-compile-store-for-hand-runs`, widened by handoff note: it must also set `CARGO_TARGET_DIR` once per worktree (not per `$d`), so the lock never forces a new directory, and it must cover the main checkout (`target/cli`, 31.9 GB, refused by `enable` by design). Its dependency on this scout stays.

## 5. Controlled comparison

Setup: two fresh worktrees of the same commit (`cmp-scout-a`, `cmp-scout-b`), `cargo build --offline -p sf-notify`, private `CARGO_TARGET_DIR` per worktree, run one after the other. The wrapped case uses `RUSTC_WRAPPER=forge-rustc-cache` with a private empty store.

| Case                         | Build secs (a, b) | Target dir a | Target dir b | Store after a, b | Disk added by the second worktree |
| ---------------------------- | ----------------- | -----------: | -----------: | ---------------- | --------------------------------: |
| Private target, no wrapper   | 7, 7              |       268 MB |       268 MB | none             |                            268 MB |
| Private target, wrapper+store | 8, 3             |       268 MB |       268 MB | 69 MB, 72 MB     |                      268 MB + 3 MB |

Result: the wrapper cut the second build from 7 s to 3 s. It did not cut disk. Only 3 of 99 `.rlib` files in the second target dir are hardlinked. The store restores by copy. The shared store alone therefore does not stop target dirs from growing with every worktree. It needs link-restore (`rustc-cache-restore-by-link`) and release of finished dirs (`build-output-refcount-release`). This is also why enabling the store (RES-01) is necessary but not sufficient.

Caveats: sf-notify is a small crate (268 MB). The full workspace is 7 to 17 GB, so the effect scales up. The build ran on the dev profile only.

## 6. Dirs safe to delete (owner approves, scout deletes nothing)

The list is in `docs/code-reviews/2026-11-02-rust-target-dirs-800gb-safe-to-delete.tsv`: 82 dirs, about 327 GB. Columns: GB, path, newest file date, branch state.

Evidence applied to each row, all read-only:

- Owned by the developer user (root-owned dirs are excluded).
- Newest file date before 1 November 2026.
- No file modified in the last 180 minutes when the list was made (a live cargo build touches files in its target dir).
- Not a worktree of an unmerged branch, not the main checkout, not the atomica-aptos repository.
- Not under `cl-target-*` (live cheap-loop workers).

Before deleting, the owner should check three things this scout cannot see: whether a named session still plans to reuse a dir, whether a process holds the dir open (`ls -l /proc/*/cwd`), and whether the dir is `monorepo-ci-user/target` (40.4 GB), which AGENTS.md:35 names as the standing default. The list is a one-time cleanup, not a fix. Without the plan features above it grows back.

## 7. Repeatability

Test plan item 1. Runs on 2 November 2026:

| Time  | Total    | Dirs | Note                                                                          |
| ----- | -------- | ---: | ----------------------------------------------------------------------------- |
| 04:21 | 508.4 GB |   93 | first kept run                                                                |
| 04:23 | 496.7 GB |   93 | one peer dir (`cl-target-melt-ui`, 11.7 GB) deleted in between                |
| 04:26 | 498.8 GB |   99 | includes this scout's 4 comparison targets (1.07 GB) and the 20 MB defeat dir |

The runs were 2 to 5 minutes apart, not ten, because each walk takes 35 seconds once the page cache is warm (the cold first walk took 10 minutes). Totals agree within the churn of peers and of this scout's own builds.

Defeat run: a directory named `not-named-target` holding a cargo `CACHEDIR.TAG`, at `~/tmp/zz-scout-defeat/deep/er/.hidden/not-named-target`, was found at 0.02 GB. It was removed afterwards (it was this scout's own).

The one limit: the script walks `$HOME` by default. Root-disk paths (`/tmp`, `/var/tmp`) are not walked. Pass them as arguments when the owner runs it.

Note on filesystems: `/drive2` is ext4, which has no reflink. `rustc-cache-restore-by-link` therefore needs the hardlink path here.
