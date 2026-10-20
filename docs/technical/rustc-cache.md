# One compile store for every host build (`superfield-shared-compile-cache`)

`forge-rustc-cache` (crates/rustc-cache) is a content-addressed rustc
wrapper. CI has used it since `ci-rustc-content-cache`, and since
`rustc-cache-provided-by-forgectl` a static build of it is installed next to
forgectl. This page is how host builds — every superfield repo and every
worktree on the node — compile through it as well.

## The problem it answers

Measured 2026-10-14: about 432 GB of cargo output on one node, 84 worktree
target dirs of 7 to 11 GB each, nearly all of it the same dependencies
compiled again per checkout. A shared `CARGO_TARGET_DIR` is not the fix:
cargo locks a target dir per build, so parallel worktrees serialize, and its
freshness check is mtimes plus a path fingerprint, which is how monorepo run
20261010T021849Z compiled a branch's tests against main's `melt-runtime`.

## Choice: a cargo config in this repo's worktree folder, written by forgectl

`forgectl cache enable`, run inside a repo, writes one `.cargo/config.toml`
in that repo's worktree folder `$HOME/tmp/superfield-worktrees/<repo>`.
`--root` names other worktree folders explicitly. It never writes into a
checkout.

```toml
# forge-rustc-cache: managed by `forgectl cache enable`; ...
[build]
rustc-wrapper = "/home/<user>/.local/bin/forge-rustc-cache"

[env]
FORGE_RUSTC_CACHE_DIR = "/home/<user>/.cache/forge-rustc-cache"
```

Why this and not the alternatives:

- Cargo reads `.cargo/config.toml` from every ancestor of the directory it
  runs in. One file in the repo's worktree folder covers every worktree that
  will ever be created there, with no env hook that a fresh shell, an IDE or
  an agent's Bash call could miss.
- It sits above the worktrees, outside every git tree, so it is never
  untracked state in a checkout and absolute host paths are fine.
- An env hook in the worktree tooling covers only the shells that tooling
  spawns. `~/.cargo/config.toml` would reach every project on the node.
- `[env]` does not override a variable already set, so CI (which sets
  `FORGE_RUSTC_CACHE_DIR` itself) and an explicit caller keep their store.

**Scope, decided 2026-10-14.** `$HOME/tmp/superfield-worktrees` holds other
people's projects, building under their own sessions. A config at that
shared parent, or at `$HOME/superfield`, would silently put this wrapper
into their builds. So:

- `enable` is never run by `scripts/install-release.sh`; it is a per-repo,
  explicit step.
- The default root is only the current repo's worktree folder.
- A checkout (any git working tree, including a single worktree) is refused
  by name, even with `--force`. Decided 2026-10-14: an untracked config in a
  checkout is invisible state; hiding it with `.git/info/exclude` would clash
  silently the day the repo commits its own `.cargo/config.toml` (`git pull`
  refuses to overwrite the untracked file); and workers build in worktrees
  anyway. A trunk-checkout build compiles without the store.
- Every other root is checked, from the filesystem: it must be a folder
  whose every entry is a worktree of this repo (same git common dir). A
  different repository, or any other project folder, is refused by name
  unless `--force` is passed. `--force` covers foreign worktree folders,
  never checkouts.

Opting out is `forgectl cache disable` (removes only the files it wrote), or
`RUSTC_WRAPPER= cargo build` for one build.

Refusals, by name, so nothing breaks silently:

- a checkout, always; a folder holding anything but this repo's worktrees,
  without `--force` (above).
- no `forge-rustc-cache` next to forgectl (or `--wrapper`): `enable` refuses
  and writes nothing; a node without the wrapper never gets a config naming
  one.
- a `.cargo/config.toml` already at a root that forgectl did not write.
- a store or root outside `$HOME`. Nothing here needs root.
- `forgectl cache status` reports a config whose wrapper has since gone
  missing (cargo itself would also fail loudly, naming the path).

## The store: `$XDG_CACHE_HOME/forge-rustc-cache`

One store per user, default `~/.cache/forge-rustc-cache`. It is the existing
store (`store.rs`), not a second cache. Keys are what rustc reads: compiler
version, normalised args, cwd, every dep-info input's content, the env rustc
used, and every extern's content. Registry crates compile with their
registry directory as cwd, so two worktrees at the same `Cargo.lock` share
every dependency; workspace members key on their own checkout, so a hit
never crosses checkouts with different inputs.

CI runs read this host store and never write it (`ci-uses-host-compile-store`).
`ci.rustc_cache` bind mounts it read-only at `/var/cache/forge-rustc-host` and
names it in `FORGE_RUSTC_CACHE_READ_ONLY_DIR`. The wrapper looks there after
its own store misses, restores by copy (never a hardlink, so nothing written
to the output reaches the host's file), and records the hit with a fifth
event field, `read-only` (`rustc_cache_read_only_hits` in `stats`). Every
entry a CI job compiles goes to its own store, the flowd-managed `rustc-store`
cache mount at `/var/cache/forge-rustc`, which flowd hands to the workspace
owner so the unprivileged job uid can write it. A host build never reads that
store, so code a CI job runs cannot plant an entry a host build would reuse.

The host store is left out, with the reason in the run's `rustc_cache`
record, in three cases: the container is privileged (`nested_containers` or
`--privileged`, which could remount the bind writable), the store does not
exist (it is never created for CI), or this user does not own it (so no
project's CI reads another user's store). Keys include the cwd, so a CI hit
on a host entry also needs the dependency compiled from the same path and
toolchain on both sides; a registry crate under `~/.cargo` on the host and
`/usr/local/cargo` in the image keys differently.

### Proof: a CI run restores a host build's entries (`ci-host-store-hits-proven`)

Run 2026-10-20 with the installed 0.9.0 release (d4130d1), on the host, as
the store's owner. The fixture is a binary crate depending on `itoa 1.0.18`,
`memchr 2.8.3` and `cfg-if 1.0.4`, vendored by `cargo vendor
--versioned-dirs` into `$HOME/tmp/ctl-host-store-proof/vendor`. Its
`.cargo/config.toml` replaces crates-io with that directory source. A
directory source is not a local path source, so cargo compiles each
dependency with its vendored directory as cwd. The fixture's CI image is
`FROM rust:1.98` (rustc 1.98.1, 48a229cea, the host's own toolchain) plus a
`COPY` of the vendored crates to that same absolute path. Cwd, input paths,
input content and compiler version then match on both sides. Its
`.forgectl.yaml` sets `ci.rustc_cache: true`, `ci.command: 'cargo build
--locked'`, `ci.image: 'dockerfile:ci/Dockerfile:.'`, no capabilities (so
the container is unprivileged), and `CARGO_TERM_COLOR=never` and
`CARGO_INCREMENTAL=0` in `docker_args` to match the host build's arguments.

```sh
# host build, into the host store (3 misses stored, 4 passthroughs)
RUSTC_WRAPPER=$HOME/.local/bin/forge-rustc-cache \
FORGE_RUSTC_CACHE_DIR=$HOME/.cache/forge-rustc-cache \
CARGO_TERM_COLOR=never CARGO_INCREMENTAL=0 cargo build --locked
# the fixture's own plan, a feature branch with one commit, then CI
forgectl add-feature proof "prove host store hits" feature/proof
forgectl ensure-worktree proof
forgectl run-ci proof
```

`run-ci` passed and printed `forge-rustc-cache 0.9.0 (d4130d1): 3 hit(s)
(3 from the host store), 0 miss(es); host store mounted
$HOME/.cache/forge-rustc-cache`. The run log's record:
`{"hits":3,"host_hits":3,"host_store":"mounted …","kind":"rustc_cache","misses":0}`.
`host_hits` counts the same `read-only` events that `stats` reports. The
same image run by hand with the same mounts printed
`rustc_cache_read_only_hits 3`, `rustc_cache_hits 3`,
`rustc_cache_misses 0` and `rustc_cache_hit_bytes 1221235`, with
`rustc_cache_entries 0` in the CI store: a read-only hit is restored into
the target dir and never copied into the CI store.

The fixture crate is an executable, which passes through. A workspace
library compiles with the workspace root as cwd. That is the checkout on the
host and `/workspace` in CI, so it never hits the host store. Only dependencies whose path matches on both sides do. A registry
crate does not match by default, since `~/.cargo` and the image's cargo home
differ.

Per-worktree target dirs stay, holding only what is cheap to regenerate:
the restored libraries (hardlinks when uncompressed on one mount,
decompressed copies otherwise), binaries, test harnesses and build-script
outputs. Each worktree locks only its own target dir, so parallel builds
never wait on each other; the store itself takes no lock to read or write.

## Budget and eviction

- Budget: `FORGE_RUSTC_CACHE_BUDGET` (for example `40G`), else the `budget`
  file in the store (`forgectl cache budget 40G`), else 32 GiB.
- Last use is the entry's `meta.json` mtime, touched on every hit.
- Eviction removes the least recently used entries until the store fits.
  An entry is first **renamed** out of `entries/` into `tmp/`, then deleted,
  so a reader sees a whole entry or none: the same rule as insertion (write
  into `tmp/`, rename into place). A reader that had found an entry just
  before it moved fails its restore, counts `restore-failed`, and compiles
  for real: a slower build, never a wrong one.
- The wrapper runs eviction after a store, at most once a minute, and only
  when it wins `evict.lock` (created with `O_EXCL`). A loser skips; nobody
  waits. A lock older than ten minutes is a crashed evictor and is taken
  over. `forgectl cache evict` runs it now.
- Leftover `tmp/` directories older than an hour are removed by the same
  pass.

## Hits and misses per build

Every event line carries a fourth field, the id of the cargo process that
ran the wrapper, so one `cargo build` is one group. `forgectl cache status`
prints the store's size against its budget, totals, and hits and misses for
the most recent builds. `events.log` is rotated to `events.log.1` past 8 MiB
by the eviction pass; appenders open it per line, so a rename loses nothing.
CI still gets its own per-run file through `FORGE_RUSTC_CACHE_EVENTS`.

## Regression guards

- `crates/rustc-cache/tests/shared_host_store.rs`: two worktrees of one
  commit, the second compiles no dependency; one changed dependency input is
  rebuilt; the 20261010T021849Z shape (one checkout path, a branch's
  `runtime` replacing main's) never restores main's artifact; parallel
  worktree builds alongside a zero-budget evictor all succeed with the right
  output; the config `forgectl cache enable` writes really routes cargo
  through the wrapper.
- `host::tests::a_root_holding_another_project_is_refused_unless_forced`:
  real git worktrees; the shared parent, another repo and a plain project
  folder are refused, this repo's worktree folder is not; a checkout (this
  repo's, one worktree, another repo) is refused with and without `--force`.
- `evict::tests::a_reader_paused_mid_eviction_sees_all_of_an_entry_or_none`:
  a test-only pause point after the first file of an evicted entry is
  removed; an in-place delete fails it (a reader restores 1 of 2 outputs).
- `tests/rustc_cache_host.rs`: `forgectl cache enable|status|budget|disable`
  against a fixture `HOME` and `XDG_CACHE_HOME`.
