# Melt changelog

Every melt release tag `melt/vYYYY.MM.DD` has one section here, newest first. A section names the tag, the commit it sits on, its evidence tier, and what changed since the previous tag. `melt new` pins the newest tag by default (`DEFAULT_MELT_TAG` in `crates/melt-cli/src/new.rs`). The test `crates/melt-cli/tests/changelog_tags.rs` fails when a `melt/v*` tag has no section here, or a section names a tag that does not exist.

Evidence tiers:

- **gated**: cut by `ctl/scripts/release-tag.sh` after the sandboxed end-to-end gate passed on the commit.
- **advisory**: cut by hand with `git tag`, without the sandboxed gate. The tag is usable. Its evidence is advisory only.

To cut a release: tag a trunk commit `melt/vYYYY.MM.DD`, add its section here, and move `DEFAULT_MELT_TAG` to it in the same change.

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
