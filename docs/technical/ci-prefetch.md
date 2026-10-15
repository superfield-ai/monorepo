# CI prefetch: fetch with the network, then run the job without it

Status: implemented (`flowd-ci-prefetch-step`). Builds on the declared CI
sandbox in `docs/technical/ci-sandbox-backends.md`. The shape is the one the
melt demo proved by hand (`melt-demo-ops-dash` `docs/ci-container.md` at
`1b0d24f`): `cargo fetch --locked` and a testpg image cache filled once with
the network on, then 315 DB tests passing under `--network none`.

## Who gets it

Only a project that declares `ci.sandbox` (or `ci.require`). `ci.prefetch`
without a declared backend is refused at config load:

`ci.prefetch needs a declared CI backend: add ci.sandbox: [docker] (docs/technical/ci-prefetch.md).`

A project with no `ci.prefetch` runs exactly as before.

## Config key

```yaml
ci:
  sandbox: [docker]
  image: ghcr.io/acme/ci@sha256:<64 hex>
  docker_args: ['-e', 'CARGO_HOME=/cargo-home']
  cache:
    - {name: cargo-home, key: v1, paths: [/cargo-home]}
    - {name: testpg, key: v1, paths: [/mtp]}
    - {name: target, key: v1, paths: [/workspace/target]}
  prefetch:
    - run: cargo fetch --locked
      cache: [cargo-home]
      crates: Cargo.lock
    - run: melt-testpg prefetch --into /mtp
      cache: [testpg]
      image: ghcr.io/acme/testpg@sha256:<64 hex>
      manifest: /mtp/manifests/testpg.json
    - run: fetch-toolchain --out /cargo-home/toolchain.tar.xz
      cache: [cargo-home]
      toolchain: /cargo-home/toolchain.tar.xz
      sha256: <64 hex>
```

Each entry is one shell command, the `ci.cache` names it writes, and exactly
one verified kind:

| Kind | Keys | Load-time rule |
| --- | --- | --- |
| crates | `crates: <lockfile, relative to the workspace>` | `run` must contain `--locked` |
| image | `image: <name@sha256:hex>`, `manifest: <container path>` | `image` pinned by digest; `manifest` under a path of a named cache |
| toolchain | `toolchain: <container path>`, `sha256: <64 hex>` | `toolchain` under a path of a named cache |

Every name in `cache:` must be a `ci.cache` entry, and must not be
`ephemeral` (an ephemeral mount is gone before the job reads it).
`ci.capabilities` may not hold `network` when `ci.prefetch` is set: the
prefetch phase is the only networked phase.

## The three runs

All three are ordinary flowd step runs of step id `ci`, in the declared
backend, with the project's own image, the unprivileged uid, `--cap-drop=ALL`,
`no-new-privileges` and the read-only root (`ci-sandbox-backends.md`). flowd
partitions caches by step id and ledger project, so the prefetch and verify
runs carry the job's step id, project and sha. Their ledger lines are filed
under the workflow hash `prefetch-<job hash>`, so a green prefetch is never
read back as the gate's verdict.

1. **Prefetch.** The `run` commands, in order, stopping at the first
   failure. Capability `network` (the node must grant it to step `ci`, the
   same grant a networked `ci.command` needs today). The workspace is
   mounted read-only (`SandboxConfig::workspace_read_only`), so the only
   writable places are the cache mounts and the `/tmp` tmpfs. The prefetched
   caches are writable here.
2. **Verify.** A second container: `--network=none`, workspace and
   prefetched caches read-only. It only prints `sha256sum` of each
   `manifest` and `toolchain` path. It runs in a fresh container, so a
   prefetch command cannot forge its output. The host compares.
3. **Job.** `ci.command` as before, `--network=none`. Every cache named by a
   prefetch entry is mounted `:ro` (`CacheMount::read_only`). Other caches
   (a `target` dir) stay writable.

## What "verify" means

- **crates.** The host reads the lockfile from the worktree and records its
  sha256. The command's `--locked` makes cargo refuse to fetch anything the
  lockfile does not already pin, so exit 0 means the fetched set is the
  lockfile's set. The workspace is read-only during prefetch, so the
  lockfile cannot change under it.
- **image.** An OCI image digest is the sha256 of its manifest bytes. The
  verify run hashes the manifest file the prefetch left in the cache. It must
  equal the digest in `image`. A tag is refused at load, so an image is only
  ever pulled by digest.
- **toolchain.** The verify run hashes the file. It must equal `sha256`.

## Run-record fields

`StepResultFile` gains one optional field, left out when absent so every
existing result reads and writes byte-identically:

```yaml
prefetch:
  crates:
    - lockfile: Cargo.lock
      sha256: <hex>
  images:
    - reference: ghcr.io/acme/testpg@sha256:<hex>
      digest: sha256:<hex>
  toolchains:
    - path: /cargo-home/toolchain.tar.xz
      sha256: <hex>
```

The `run_end` log event carries the same object. `ci.prefetch` also joins the
config's workflow hash (only when set), so a result is keyed by the prefetch
list that produced it.

## Failure rule

The job starts only after every prefetch command exits 0 and every hash is
verified. Each of these fails the run, records it red, and never starts the
job:

- a prefetch command exits non-zero:
  `prefetch failed: '<run>' exited <code>; the job did not start`
- a lockfile cannot be read:
  `prefetch cannot verify crates: <path>: <why>; the job did not start`
- the CI image has no `sha256sum`:
  `prefetch cannot verify: the CI image <image> has no sha256sum, which the verify run needs (install coreutils or busybox in it); the job did not start`
- a manifest or toolchain file is missing, or its hash differs:
  `prefetch cannot verify image <ref>: manifest <path> hashes to sha256:<got>, not the pinned digest; the job did not start`
  `prefetch cannot verify toolchain <path>: hashes to <got>, not the declared sha256 <want>; the job did not start`

## Scope

`forgectl run-ci` and `sync-all` run the phases. `ci-exec` (named workflow
steps sent by digest) does not read `ci.prefetch` yet.

## cargo with a read-only `CARGO_HOME`

Measured, not assumed. With rust 1.98 (`rust@sha256:a8a5f0a1…`), a fixture
crate with one crates.io dependency (`itoa =1.0.11`):

- `cargo fetch --locked` with the network on downloads the `.crate` files and
  unpacks them into `CARGO_HOME/registry/src`. It also writes the index cache
  and the lock files `.package-cache`, `.package-cache-mutate` and
  `.global-cache` at the top of `CARGO_HOME`.
- `cargo build --offline --locked` with `--network=none` and that
  `CARGO_HOME` mounted `:ro` builds and runs. cargo needs no writable path in
  `CARGO_HOME` for this. It skips the package-cache lock on a read-only
  filesystem. No writable overlay is needed.
- The build output goes to `target/`, which is in the writable workspace or a
  writable `ci.cache` mount.

`run_ci_prefetches_then_builds_offline_against_a_read_only_cargo_home`
(`crates/workflow/src/tests/prefetch.rs`) is this measurement as a test,
through `run_ci`. Its job also proves a write into the cache fails.

## Cache ownership under a root flowd

A declared job runs as the workspace owner. A cache directory created by a
root process would be root-owned and unwritable to that uid, so
`forge_core::cache::prepare_mounts_in` hands a freshly made, root-owned cache
directory to the workspace owner when that owner is not root. Nothing else
changes ownership.

## Tests run everywhere docker is

The prefetch tests never skip on root or on a missing image. As root they
hand the fixture to `nobody` (65534) and assert the recorded uid. A missing
image is pulled by digest (`forge_ci::prefetch::ensure_pinned_image`, which
refuses a tag), and a failed pull fails the test with docker's reason. The
one skip is a host with no docker, which prints `skipped: no docker`.

## Known limits

- A tool that writes into `CARGO_HOME` (`cargo audit`'s advisory db) fails
  against a read-only cache. Leave such a cache out of every prefetch entry's
  `cache:`, which keeps it writable and unverified.
- The verify run needs `sha256sum` in the CI image (coreutils or busybox). An
  image without it is refused by name (above).
