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
used, and every extern's content. Since `ci-host-store-keys-match-paths`
every path in a key is *where* it sits relative to one of three roots rather
than an absolute path ("Paths that differ on two machines" below), so two
worktrees at the same
`Cargo.lock` share every dependency and every workspace library whose inputs
are equal, while a hit still needs equal content, flags and compiler.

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

The hand-run CI command in the monorepo's root `AGENTS.md` follows the same
rule (`loop-compile-store-read-only-for-hand-runs`). It bind mounts the host
store read-only at its own path, names it in
`FORGE_RUSTC_CACHE_READ_ONLY_DIR`, and points `FORGE_RUSTC_CACHE_DIR` at a
store inside the run's build dir, which the run removes when it ends. A write
to the host store from inside the container fails with "Read-only file
system". Mounted read-write, as the command did before, branch code could
replace an entry's files and a later host build would restore them.

One CI-image build may write the host store: a build of merged main
(`hand-runs-hit-the-shared-compile-store`). The monorepo's
`scripts/warm-compile-store.sh` runs it after each merge to main, as
`ci-image-hand-run.sh warm-store`, from one detached worktree at main's
commit. That mode refuses a tree whose `HEAD` is not main's commit or that
has any change or untracked file, and only then mounts the host store
writable as `FORGE_RUSTC_CACHE_DIR`. Merged main is the code every worktree
already starts from, so its entries carry no code a branch chose. Branch
code still never writes the host store. The warm build and every hand run
set `CARGO_INCREMENTAL=0`: an incremental compile passes through
(`args.rs`, the `-C incremental` rule) and stores nothing, so without it
no workspace crate is ever stored or restored. Warm entries are keyed like
any image build: the image's compiler, the worktree as `/forge/workspace`,
`/target` as the build directory, so a hand run in any other worktree
restores them read-only.

An entry's output names are data whoever wrote the store chose, and each is
joined to the out-dir on restore. `Store::lookup` treats an entry as absent
unless every name is one plain file name (no `/`, not `.` or `..`), so the
crate compiles and `insert` replaces the entry in the own store. `restore`
refuses such a name too, with `InvalidData`, before it joins anything. A
read-only store's entry is never removed.

The host store is left out, with the reason in the run's `rustc_cache`
record, in three cases: the container is privileged (`nested_containers` or
`--privileged`, which could remount the bind writable), the store does not
exist (it is never created for CI), or this user does not own it (so no
project's CI reads another user's store). A CI hit on a host entry needs the
same compiler and the same inputs; since `ci-host-store-keys-match-paths` it
no longer needs the same absolute paths.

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

The fixture crate is an executable, which passes through. That run needed
the vendored sources at the same absolute path on both sides and still got
no hit for the workspace library, because the key held the cwd: the checkout
on the host, `/workspace` in CI. Both of those conditions are gone with
`ci-host-store-keys-match-paths` (next section): measured 2026-10-20 against
a real `~/.cargo`-shaped registry, a `cargo build` of a crate depending on
`itoa 1.0.18` at one checkout path and CARGO_HOME, then the same build at
another checkout path and another CARGO_HOME with the first store mounted
read-only, restores both `itoa` and the crate's own library from it
(`hit itoa ... read-only`, `hit fx ... read-only`), writes no entry of its
own, and is wholly `Fresh` on the next build.

Per-worktree target dirs stay, holding only what is cheap to regenerate:
the restored libraries (reflinks where the filesystem supports them, else
hardlinks on one mount, else copies; see the next section), binaries, test harnesses and build-script
outputs. Each worktree locks only its own target dir, so parallel builds
never wait on each other; the store itself takes no lock to read or write.

## Restore by link (`rustc-cache-restore-by-link`)

A hit restores each artifact by the cheapest method that shares bytes:
a reflink (`FICLONE`, its own inode), else a hardlink to the store file
(one mount), else a copy. Each hit's event line carries a sixth field,
`reflink=N,hardlink=N,copy=N` (a decompressed `.zst` counts as a copy), and
`stats` reports `rustc_cache_restored_reflink`, `_hardlink` and `_copy`.
`FORGE_RUSTC_CACHE_RESTORE=copy` turns linking off.

### One output carries the restore's time (`rustc-cache-restore-changes-files-a-linker-reads`)

A hardlink shares one inode with the store and with every other build dir
that restored the file. A restore therefore never sets the time of a
hardlinked file. It used to, and that broke two things on 23 December 2026:

- The wild linker compares each input's modification time at open with its
  time at the end of the link. A restore in another build dir moved it, and
  the link stopped with "was changed while we were running". Wild 0.11.0
  compares that time only, not size or ctime (`verify_unchanged` in
  `libwild/src/fs.rs`), so the link count and ctime changes a hardlink makes
  do not matter.
- The other build dir's executable became older than its libraries, so its
  next `cargo build` linked again.

Cargo still needs a new time. Its freshness check takes the newest `.rlib`,
`.rmeta` or `.so` of a unit and compares it with the outputs of the unit's
dependencies (`check_filesystem` in cargo 1.98.1). A build script's output is
one of those, and it is written new in every build dir. Source files are
compared with a file in cargo's own fingerprint directory instead.

One new output per unit is enough. The restore gives the unit's smallest
output its own inode and the time now, and links the rest. For a library
that is the `.rmeta`, which no linker reads. A unit with one output
(`cargo check` metadata, a proc macro) is copied whole.

A library that depends on a library is compared with the `.rmeta` alone
(`only_requires_rmeta`). Everything else is compared with the newest output.
Both hold when the private file is the only new one.

Bytes written by a restore, measured 23 December 2026 with `forge-agent`
(debug, a temporary store on ext4, every library a hit):

| build | restored | before | now | copy only when needed (computed) |
| --- | --- | --- | --- | --- |
| `cargo build` | 294.6 MB | 0.4 MB | 75.3 MB | 63.8 MB |
| `cargo check` | 86.7 MB | 0.4 MB | 59.9 MB | 59.3 MB |

Two cheaper choices were rejected:

- Give the new time to the dep-info file. Cargo does not count the `.d` file
  as an output, so its time changes nothing.
- Copy only when the stored time is older than a dependency's. Most crates
  are downstream of a build script, so this saves 11.5 MB of 75.3 MB in a
  build and almost nothing in a check. The wrapper would have to repeat
  cargo's dependency rules, and an error there makes a crate stale in every
  build. `cargo check` also sets the time of each `.rmeta` it asked for
  (`rustc` in cargo's `compiler/mod.rs`), so a linked one would change in
  every other build dir even if the wrapper never touched it.

### Compression

Compression and linking exclude each other, so `FORGE_RUSTC_CACHE_COMPRESS`
is now three-valued. Unset, an entry is stored raw when the store and the
target dir share a filesystem (links are possible) and compressed when they
do not. `1` always compresses, `0` never does. The trade is store size for
target-dir size: with N worktrees the raw store plus N linked target dirs is
smaller than N copied ones.

Store files are read-only, so a write through a hardlinked artifact is
refused. A `chmod` in a target dir still reaches the store through the
hardlink: the target file and the store file are one inode, so making one
writable makes both writable. A script's `chmod -R u+rwX` before `rm`, or a
developer answering rustc's "output file ... is not writeable -- check its
permissions", does exactly that. Every restore then refuses the entry.

The repair (`rustc-cache-writable-store-files-never-heal`):

- A host build that hits a writable store file refuses the entry, deletes it
  and recompiles.
- A reader of a read-only store (`FORGE_RUSTC_CACHE_READ_ONLY_DIR`, the CI
  image's mount of the host store) never changes that store. It refuses the
  entry and compiles, and the entry stays.
- The host's eviction pass removes every entry with a writable output file,
  whatever the budget, so a later host build stores it again read-only. The
  wrapper runs the pass after a store. `forgectl cache evict` runs it now.
- The `restore-failed` event names the failure kind as its sixth field
  (`writable`, `not-found`, `invalid` or `io`; the fifth is the source).
  `stats` prints `rustc_cache_restore_failed <kind> <n>`, and
  `forgectl cache status` prints `restore_failed <kind> <n>` and
  `writable_entries <n>`.

Measured on the scratch workspace in `tests/real_cargo.rs`: the
second worktree adds 15 percent of the first (69,719 of 453,729 bytes, 23
December 2026), the private `.rmeta` files, and copy mode adds the full size
again.

## Paths that differ on two machines (`ci-host-store-keys-match-paths`)

The measurement above found the gap: reading the host store only paid for a
dependency whose absolute path was identical on both sides. Registry crates
live under `~/.cargo` on the host and under the image's own CARGO_HOME in
CI; a workspace member compiles with the checkout as rustc's working
directory on the host and `/workspace` in CI. Every one of those keys
differed, so almost nothing a host build had compiled was reused.

A key may not depend on *where* those roots are; it must still depend on
everything rustc reads. So `paths.rs` gives each root a token:

| root | token | found from |
| --- | --- | --- |
| CARGO_HOME | `/forge/cargo` | the `registry/src`, `registry/cache`, `registry/index`, `git/checkouts` or `git/db` marker in the invocation's own cwd or input path; else `$CARGO_HOME`; else `$HOME/.cargo` |
| the build directory | `/forge/target` | `$CARGO_TARGET_DIR`, and `--out-dir`'s grandparent |
| rustc's working directory | `/forge/workspace` | cwd, unless it is inside one of the roots above — a registry crate compiles with its own directory under CARGO_HOME as cwd |

The cwd, the arguments and the input paths are hashed with the longest
matching root replaced by its token. **The same substitution goes to rustc
as `--remap-path-prefix`**, which is what keeps the output correct for
whichever side restores it: the paths rustc embeds in debuginfo and in
`file!()` become the tokens, identical on both sides, instead of one
machine's absolute paths. Measured 2026-10-20 with rustc 1.99.1: with the
mappings a fixture's `libitoa` and its own library are byte-identical across
two CARGO_HOMEs and two checkout paths; without them both differ. rustc
applies the last matching mapping, so the most specific root is passed last.

Two things outside the wrapper have to hold for a workspace library to
match, and do: cargo gives a member a *relative* input path (so a warning
about it reads exactly as it always did, with no mapping matching it), and
cargo's own `-C metadata`/`-C extra-filename` for a path package do not
depend on where the checkout is — measured with cargo 1.99.1: the same
member at two checkout paths gets the same metadata hash. An older cargo
that put the path in that hash would miss, never hit wrongly.

Three things deliberately do *not* move:

- The value of an environment variable the compilation read (dep-info's
  `env-dep` lines) and of `--env-set`. Those reach the output as literals
  through `env!`, so a key that ignored where they point would hand the
  restoring side the other side's path. A crate that reads an absolute path
  out of the environment keeps a path-dependent key and simply misses. The
  one exception is `OUT_DIR`, below.
- The dep-info run that lists the inputs to digest gets no mapping: its
  paths have to be the ones on this disk.
- The dep-info *output*. Cargo reads it the moment the wrapper exits to
  decide what is fresh next time, so the copy in the out-dir keeps this
  side's paths while the stored copy holds the tokens (and `OUT_MARK` for
  the out-dir) and is turned back on restore. The same goes for the stored
  diagnostics, and for what the wrapper streams through while rustc runs: a
  warning always names a file the reader has.

What it costs: a library's debuginfo and panic messages name
`/forge/workspace/...` rather than the checkout, so a debugger needs a
source map (`set substitute-path /forge/workspace <checkout>` in gdb) to
find the sources. Diagnostics are unaffected — the wrapper localises them on
the way out. Executables, test harnesses and build scripts pass through and
are never remapped. `FORGE_RUSTC_CACHE_REMAP=0` turns the whole thing off
for one build: raw paths in the key, exactly as before, and no argument
added to rustc. Normalised keys carry one extra field (`paths.rs`'s `RULES`)
so the two key spaces never mix, which also means an existing store's
entries are not read by a wrapper that normalises — the first build after
this landed is cold.

### OUT_DIR is keyed by content (`ctl-rustc-cache-out-dir-content-key`)

Before: `OUT_DIR=<abs path>` was an `env-dep` line hashed raw, so every crate
with a build script (serde_core, serde, thiserror) missed in a second
worktree. The path protects against exactly one thing: the value of
`OUT_DIR` reaching the output as data (`env!("OUT_DIR")` is a string literal
in the emitted code, so a restored entry would carry the other side's path).

The key now hashes `OUT_DIR` as the build-directory token plus the path
below it (`/forge/target/debug/build/<pkg>-<hash>/out`) plus a digest of the
directory's content, **only when all four conditions hold**. Otherwise the
raw `NAME=value` is keyed, as before, and a new location misses.

1. The value lies under the build directory, so the path rustc embeds for it
   (spans, debuginfo, `file!()`) is already rewritten to the token by
   `--remap-path-prefix`. A value outside it, or with remapping off
   (`FORGE_RUSTC_CACHE_REMAP=0`), stays raw.
2. The crate's own input files name `OUT_DIR` at least once, and every
   occurrence, anywhere in any input, is exactly
   `include!`/`include_str!`/`include_bytes!(concat!(env!("OUT_DIR"), "literal"))`.
   Then the value only locates a file, whose content is hashed (rule 3) and
   whose path in the output is the token. Any other use (`env!("OUT_DIR")`
   alone, `.len()`, `option_env!`, a second `concat!` argument, a mention in
   a comment, a macro from another crate that expands to it, so no
   occurrence in the crate's own files) is "other" and misses. This is a
   lexical check, so it errs towards a miss, never a hit.
3. The directory holds only regular files and directories. Every relative
   name and every file's bytes are hashed, raw. A symlink or any other entry
   keeps the path in the key. A build script that writes an absolute path
   into its output therefore changes the hash and misses when that path
   differs: nothing inside `OUT_DIR` is normalised.
4. Everything else the build script influences is still in the key through
   its own channel: `cargo:rustc-cfg` and `rustc-link-*` are arguments,
   `cargo:rustc-env` is another `env-dep` line (raw), a native search dir is
   hashed by content, and the rustc version, target and flags are fields.

Why equal keys mean equal output: the output is a function of the sources,
the arguments, the env values, the compiler, and the files read through
`OUT_DIR`. All are in the key except the `OUT_DIR` path itself, and rule 2
shows that path is never data, while rule 1 shows the path rustc records is
the same token on both sides. The restored dep-info is localised back, so
cargo sees this side's `OUT_DIR`.

`FORGE_RUSTC_CACHE_OUT_DIR=path` keys `OUT_DIR` by path again (the
pre-change behaviour). Entries keyed before this change are not read for
such crates: the first build after it is a miss for them.

Tests: `key.rs` (`out_dir_is_keyed_by_content_so_a_second_worktree_hits`,
`out_dir_stays_path_keyed_when_the_value_could_be_data`,
`only_include_of_concat_env_out_dir_is_a_safe_use`) and `tests/real_cargo.rs`
(`a_second_build_dir_with_the_same_build_script_output_hits`,
`a_changed_build_script_output_misses_and_path_keying_does_not_cross_dirs`).

Measured 3 November 2026 (rustc wrapper built from this change, scratch
package depending on `serde` with `derive` and `thiserror` 2, offline, one
store, three target dirs at different paths):

| keying | second dir | third dir |
| --- | --- | --- |
| path (`FORGE_RUSTC_CACHE_OUT_DIR=path`) | 8 hits, 3 misses: serde_core, serde, thiserror | not run |
| content (default) | 11 hits, 0 misses | 11 hits, 0 misses |

## Known limits

- A key covers the files and environment rustc's dep-info lists
  (`key.rs`, the `input` and `env` fields). A proc macro that reads a file or
  an environment variable on its own (a schema, a template, a migration
  directory) is not listed there on stable rustc, so a change to that file
  alone keys the same and is a stale hit. Touch a listed source, or set
  `RUSTC_WRAPPER=` for that build, after changing such a file.
- An unreadable `-L native=` directory hashes as empty rather than refusing
  the compile.

## Budget and eviction

- Budget: `FORGE_RUSTC_CACHE_BUDGET` (for example `40G`), else the `budget`
  file in the store (`forgectl cache budget 40G`), else 32 GiB.
- Last use is the entry's `meta.json` mtime, touched on every hit.
- Eviction first removes every entry with a writable output file (see
  "Restore by link"), then the least recently used entries until the store
  fits.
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

## Freed by reference (`rustc-cache-free-by-reference`)

Owner decision, 22 December 2026, recorded in
`docs/prototypes/forge-prototype-plan.md` section 3: Platform is the customer,
and a gap in a component is a requirement on that component (decision 11).
Section 4.7 of that plan asks that an entry no live commit uses is freed, and
never by age. How the store does it, below, is an engineering choice of 22
December 2026.

The size budget above stays the outer limit, unchanged, for every store. A
pass that frees by reference is a separate call. The wrapper never runs it, so
a store nobody calls it on behaves as before.

**What is recorded.** Whoever starts a build sets `FORGE_RUSTC_CACHE_COMMIT`
to the full commit id. The wrapper then records each entry the build stored or
restored under that commit, in `uses/` beside `entries/`. With the variable
unset or malformed, the use is unknown.

**When a record is believed.** A record holds the last-use time its last
recorded use left on the entry's `meta.json`. It counts only while the entry
still carries that exact time. A wrapper older than this feature moves the time
on every hit and records nothing, so its hit makes the entry's use unknown.
Such a wrapper reads and writes the store as before: `uses/` is outside
`entries/`, and no entry's files changed. An entry whose use was ever unknown
stays so until it is stored again. That includes every entry of a store that
existed before this feature.

**The call.**

```sh
forge-rustc-cache record-uses --store S --job-store DIR --commit COMMIT
forge-rustc-cache free --store S --trunk COMMIT \
    [--ticket C]... [--candidate C]... [--never-built C]...
```

- `free` removes an entry when all its uses are known and none is a live
  commit's. It prints how many entries it freed, and how many it kept as live
  and as unknown. An entry with an unknown use leaves only by the budget.
- `free` refuses the whole pass, and frees nothing, when trunk is not named,
  when a live commit is not a full id, or when a live commit has no recorded
  build. What an unrecorded commit uses is unknown. `--never-built` is the
  caller's statement that no build of that commit ever ran.
- A job that reads the store through `FORGE_RUSTC_CACHE_READ_ONLY_DIR` cannot
  write its uses there. It lists them in its own store. `record-uses` copies
  them in, once the job is over and before its store is removed. The caller
  names the commit. The job supplies only keys, so it can keep an entry and
  can never free one.

**Limits.**

- The caller records every job of a commit. A job whose uses were never
  copied is invisible to `free`, once another job of the commit was recorded.
- A record costs one short line per commit, and it is not pruned.
- An older wrapper's hit that lands between this wrapper's read of the time and
  its write, a few microseconds, is not seen.
- A wrong answer costs a compile, never a wrong artifact. A reader that found
  an entry just before it was freed fails its restore and compiles.

## Hits and misses per build

Every event line carries a fourth field, the id of the cargo process that
ran the wrapper, so one `cargo build` is one group. `forgectl cache status`
prints the store's size against its budget, totals, and hits and misses for
the most recent builds. `events.log` is rotated to `events.log.1` past 8 MiB
by the eviction pass; appenders open it per line, so a rename loses nothing.
CI still gets its own per-run file through `FORGE_RUSTC_CACHE_EVENTS`.

## Regression guards

- `crates/rustc-cache/tests/real_cargo.rs`
  (`an_entry_naming_a_parent_or_absolute_output_is_refused_and_removed`) and
  `src/store.rs` (`restore_refuses_a_parent_or_absolute_name_and_touches_nothing`):
  an entry whose `meta.json` names `../escape` or an absolute file writes
  nothing outside the out-dir, deletes nothing, compiles, and is replaced by
  an entry naming only plain files.
- `crates/rustc-cache/tests/shared_host_store.rs`: two worktrees of one
  commit, the second compiles nothing at all; a CI-shaped run under another
  cargo home and another checkout path restores both the dependency and the
  workspace library from the host store, hands back outputs that name the
  roots and not the host, recompiles nothing on a second run, and still
  misses a dependency whose source differs by one byte; one changed
  dependency input is rebuilt; the 20261010T021849Z shape (one checkout
  path, a branch's `runtime` replacing main's) never restores main's
  artifact; parallel worktree builds alongside a zero-budget evictor all
  succeed with the right output; the config `forgectl cache enable` writes
  really routes cargo through the wrapper.
- `real_cargo.rs::two_checkout_paths_share_libraries_unless_the_normalisation_is_turned_off`
  and `key.rs`'s two key tests: the same compile under two cargo homes and
  two checkouts is one key, a changed source, flag, compiler or extern is
  not, and `FORGE_RUSTC_CACHE_REMAP=0` puts the paths back in the key and
  the mappings back out of rustc's arguments.
- `host::tests::a_root_holding_another_project_is_refused_unless_forced`:
  real git worktrees; the shared parent, another repo and a plain project
  folder are refused, this repo's worktree folder is not; a checkout (this
  repo's, one worktree, another repo) is refused with and without `--force`.
- `evict::tests::a_reader_paused_mid_eviction_sees_all_of_an_entry_or_none`:
  a test-only pause point after the first file of an evicted entry is
  removed; an in-place delete fails it (a reader restores 1 of 2 outputs).
- `tests/rustc_cache_host.rs`: `forgectl cache enable|status|budget|disable`
  against a fixture `HOME` and `XDG_CACHE_HOME`.
