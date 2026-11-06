# Melt changelog

Every melt release tag `melt/vYYYY.MM.DD` has one section here, newest first. A section names the tag, the commit it sits on, its evidence tier, and what changed since the previous tag. `melt new` pins the newest tag by default (`DEFAULT_MELT_TAG` in `crates/melt-cli/src/new.rs`). The test `crates/melt-cli/tests/changelog_tags.rs` fails when a `melt/v*` tag has no section here, or a section names a tag that does not exist.

Evidence tiers:

- **gated**: cut by `ctl/scripts/release-tag.sh` after the sandboxed end-to-end gate passed on the commit.
- **advisory**: cut by hand with `git tag`, without the sandboxed gate. The tag is usable. Its evidence is advisory only.

To cut a release: tag a trunk commit `melt/vYYYY.MM.DD`, add its section here, and move `DEFAULT_MELT_TAG` to it in the same change.

## melt/v2026.11.06

- Commit: `af2338f17fd4e91cd51053b06a6c64246f0e854a` (merge: fastenv-native-fault-control-restartable-server), on the trunk.
- Evidence tier: advisory. The tag was hand-cut with `git tag`. The sandboxed end-to-end gate was not run (owner decision, 31 October 2026). Native fastenv paths ran on a developer host with the host grant, never on a protected runner.
- Changes since `melt/v2026.11.05`:
  - Consumer CI: no consumer CI image is published (owner decision, 5 November 2026).
  - Inference: melt-inference links no database crate (`default-features = false` on melt-http, `Ctx::new`); a public per-request `InferenceClient::check`, per-provider document limits, and batch errors that name the item.
  - ETL: `fetch_item` fetches one item under the source's retry policy and byte cap.
  - Queue and workers: tasks carry `created_by` (inherited by `enqueue_for_task`) and a W3C `traceparent`; `create_schedule_in` and `set_schedule_enabled_in` write on the caller's transaction; the sweep can skip disabled people (`sweep_schedules_skipping`); workers export spans and logs through `worker.telemetry`, with no database crate.
  - HTTP and Postgres: `Router::routes()` lists routes with their permission tags; `melt_pg::ConnectOptions::from_config` reads the `MELT_DB_*` keys.
  - Deploy: `melt deploy` returns, and the scaling loop runs as `melt deploy scheduler`; plan preflights scaled services; every native workload declares `limits.disk_mb` and `limits.cpu_millis`; each scaled replica gets an enrolled certificate on a melt-cred lease socket, revoked when it stops.
  - Runbooks: an `operation` kind for one-environment operator actions, prod included; runbooks run remotely and reach a host only over ssh (owner decision, 5 November 2026).
  - fastenv (native provider, experimental): tcp readiness probes are a plain connect; a bounded QUIC datagram path across the relay; native `replace`; a real-server conformance harness with identity, network, volume, limits and inventory cases, and a restartable server with fault control.
  - Fixes: the host-Postgres guard passes again; a test daemon helper no longer leaks.

## melt/v2026.11.05

- Commit: `473981d98bbd511cc85fac4921711ea5af7145c5` (merge: melt-scheduled-backup-hosting-and-native), on the trunk.
- Evidence tier: advisory. The tag was hand-cut with `git tag`. The sandboxed end-to-end gate was not run (owner decision, 31 October 2026). Real fastenv server paths ran at fixture or unit tier only (`docs/design/deploy.md`).
- Changes since `melt/v2026.11.03`:
  - Scaffold and consumer CI: `melt new` backend-only apps, `--adopt`, a deploy spec, and a forgectl CI mode; a per-tag consumer CI image that resolves the app's melt crates offline; database tests in consumer CI through the docker API.
  - Auth and HTTP: browser session login, a single-use first passkey enrollment grant, the public `melt_test::webauthn::SoftAuthenticator`, JSON refusal bodies, named UI action authorization.
  - Data, queue and workers: enqueue and registry writes in the caller's transaction (audit outbox), app-defined queue API operations, a payload read from the API server for database-free workers, the schedule sweep, a melt-etl source with no Postgres, an HTTP API source.
  - Inference: the inference client, base64 PDF document blocks, a typed refusal result, a public model-server double, PDF text extraction.
  - Deploy: `melt deploy plan` dry run, bridge network and rolling replace, worker scaling, snapshot before migration, scheduled database backups (hosted and native), runbook kinds and a dev environment, credential leases on a local socket. Native provider (experimental, opt-in): the typical app profile, snapshot layout and run-once jobs, egress to an outside DNS host, a throwaway rootless fastenv server for tests.
  - Fixes: host Postgres scan false hits, the scheduler scale-from-zero flake, vendored chord pin drift.

## melt/v2026.11.03

- Commit: `a7ade13684579f5aca7bd4d5f0a122446f257c65` (merge: melt-runtime-native-default), on the trunk.
- Evidence tier: advisory. The tag was hand-cut with `git tag`. The sandboxed end-to-end gate was not run (owner decision, 31 October 2026).
- Changes: the first melt release tag. It covers every melt change merged to the trunk up to and including `melt-runtime-native-default`.
