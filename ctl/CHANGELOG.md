# ctl changelog

The notes of each ctl release. See "Release notes" in [AGENTS.md](AGENTS.md).

## Unreleased

- `forge-rustc-cache` never sets the time of a hardlinked file
  (`rustc-cache-restore-changes-files-a-linker-reads`). A cache hit in one
  build dir no longer stops a wild link in another with "was changed while we
  were running". The smallest output of each crate, usually its `.rmeta`, is
  now a private copy with a new time, so a restored build dir takes more disk
  than before. Store entries keep their format. The fix works once every build
  on the host runs the new wrapper, so install it before you drop
  `FORGE_RUSTC_CACHE_RESTORE=copy`.
- `build-output register --worktree <path> <dir>` records who owns a build
  dir: the plan feature of the worktree's branch, or the worktree itself when
  no feature has the branch. A dir that has a record keeps it. A
  worktree-owned dir is freed once the worktree's path and its git entry are
  both gone (`build-output-owned-by-worktree`).
- A single `merge-feature` releases the landed feature's build dirs, as a batch
  landing does. Both then consider every worktree-owned dir and print a reason
  for each.
- A build dir that a process has mounted, such as a container at `/target`,
  counts as in use. A dir that cannot be removed whole loses what can go: the
  release names the paths left, keeps the record and goes on.

## 0.26.0

- `show` and `show-plan` print no `RELEASE DUE` line for a completed plan
  group, their `--json` output has no `release_due` list, and `merge-feature`
  prints no `release:` reminder (`forgectl-no-release-due-for-groups`, owner
  decision of 15 December 2026).
- The `replan` and `spec` skills and the plugin README say who runs
  `force-close`: `--merged` is for work already on trunk, and `--wontfix` is
  the owner's alone.
- Plan groups organize work only (`forgectl-groups-are-not-releases`, owner
  concern of 15 December 2026). `forgectl release-tag` is removed: clap
  answers `unrecognized subcommand 'release-tag'`. flowd refuses a `release-tag`
  gate request as an unknown command, and the wire value `RELEASE_TAG = 6`
  stays reserved in `flowd.proto`. Each repo names and cuts its own releases.
- `forgectl backup` pushes no tags by default. It pushes the tags reachable
  from trunk that match the new `release_tag_patterns` list in
  `.forgectl.yaml`, such as `['v*', 'melt/v*']`. A `<group>/v*` tag is not
  pushed unless a pattern names it. An older forgectl refuses a
  `.forgectl.yaml` that sets the key, so install this release before a repo
  sets it.
- `forgectl-hosted-plan` is a new program (`ctl-hosted-plan-adapter`). It serves
  one project's plan to a hosted forge over loopback HTTP, through forgectl's
  own commands. Its plan commits carry the trailers `Hosted-Call`,
  `Hosted-Digest`, `Hosted-Member` and `Hosted-Result`. A member can close only
  a ticket whose branch is on trunk. `forgectl` itself behaves as before.
- `forgectl-hosted-plan --share-records` moves a plan's queue and batch records
  out of `local.json` into plan files that every writer sees
  (`ctl-shared-batch-and-queue-records`). It is opt-in, one way and untested.
  A `forgectl` older than this ignores the moved records. Any other plan stays
  as it was.
- A hosted plan has a serial queue (`ctl-serial-queue-for-hosted-plan`):
  enter, leave, park, answer, compose a candidate and admit it. The candidate
  is the batch `queue-<ticket>`, so `run-ci --batch` tests it. Only a pass in
  flowd's run ledger admits it. It needs a plan with shared records. Untested.
- `forgectl queue-split <TICKET> --budget <N>` is a new command
  (`ctl-failed-batch-split-wired`). It splits the failed candidate of a hosted
  queue through fresh flowd runs. The ticket at fault leaves the queue, and
  nothing lands. Untested.
- `forgectl-hosted-plan` ticks acceptance criteria
  (`ctl-hosted-plan-adapter`): `complete-criterion`, `reopen-criterion` and
  `set-criterion-evidence`. They run the checklist commands of `forgectl`. The
  hosted call needs evidence and the revision it read. `read-ticket` lists the
  criteria. Untested.
- `forgectl-hosted-plan` takes a withdrawal request
  (`ctl-hosted-plan-adapter`): `request-withdrawal` takes the ticket out of the
  queue, gives up its claim and notes the reason on its handoff. The ticket
  stays open, and `list-tickets` shows the request. Only the owner drops work,
  with `force-close --wontfix`. Untested.
- A project may store a split budget (`ctl-failed-batch-split-wired`). The
  hosted call `set-queue-policy` writes `queue_split_budget` to `plan.yaml`,
  and `queue-split` uses it when `--budget` is left out. The key raises that
  one file to format version 9, so an older `forgectl` still reads the plan and
  refuses to save it. The call needs `lock_out_older_forgectl`. A plan that
  never sets it keeps its bytes. Untested.
- Two `forgectl queue-add` commands at once keep both tickets. `local.json`
  now merges `merge_queue` and `composition_conflicts` one ticket at a time.
  The second save used to write its own line over the first one's ticket, and
  both commands had said yes. The file format and the output are the same.
  Untested.
- `forgectl-hosted-plan --flowd <url>` passes workflow calls on to flowd
  (`flowd-workflow-registration-by-call`): `register-workflow`,
  `resolve-workflow` and `list-workflows`. `read-reuse-predictions` reads the
  shadow log (`flowd-reuse-receipt`). Every check still runs. flowd has two new
  calls for them, `ListWorkflows` and `ReadReusePredictions`. Without the flag
  each call is refused by name. Untested.
- `forgectl-hosted-plan --remote <name>` reads pushed branches from a Git remote
  of its checkout before it queues or composes them, and pushes each
  candidate's branch there (`ctl-hosted-plan-adapter`). It never fetches over
  trunk and never pushes it. Without the flag it touches no remote, as before.
  Untested.
- `forgectl queue-split --sharp <program>` splits a candidate that Sharp
  composed (`ctl-failed-batch-split-wired`). A split with another composer than
  the candidate's is refused by name. The default stays plain git. Untested.
- `batch-record` accepts a `gate-lane` line as evidence for a batch tip
  (`forgectl-landing-accepts-lane-proof`, owner decision of 21 December 2026).
  A `lane=code` pass clears any change. A `lane=docs` pass clears only a change
  that trunk's `docs` globs and trunk's `scripts/ci-scope.sh` both call docs;
  otherwise it is refused as `batch-lane-mismatch`, or `batch-lane-no-scope`
  when trunk has no picker. `show-batch` and `check-merge-ready --batch` print
  the lane. A `gate-packages` line is handled as before.
- The forgectl plugin is 0.33.41. Its new hook refuses software CI on a
  docs-only change (`ci-docs-lane-without-cargo-and-docs-only-refusals`). It
  takes force once this plugin version is installed.
- The example dashboard loads archive months, CI evidence and feature details
  on demand, through the new `forgectl dashboard-view <view> [<id>]` command,
  which prints compact JSON.

## 0.25.0

- `sync-branch` records a batch landing as merged. The merge marker now accepts
  the subject `scripts/integration-batch.sh` writes for each member,
  `merge: <id> in batch <name> (<note>)`. `sync-branch` also releases the claim
  on a feature it finds merged (`merge-marker-accepts-batch-subject`).
- `scripts/integration-batch.sh` composes, records and lands a batch through
  `batch-compose`, `batch-record` and `merge-feature --batch --no-push`. It
  refuses a forgectl without `batch-compose` by name. The old flow stays as
  `scripts/integration-batch-legacy.sh`
  (`integration-batch-script-uses-forgectl-batch`).
- `adopt-merged` is removed (owner decision, 12 December 2026), one release
  after 0.24.0 printed its deprecation line. With any arguments it exits 6 and
  prints `adopt-merged was removed: land with merge-feature, or close plan
  debris with force-close (owner only)` on stderr. It reads no plan and writes
  nothing, and `--help` no longer lists it. Old records still load: a feature
  with `adopted_ci_evidence`, `superseded_merge_commits` or `pending_merge`
  reads as before, and a `merged-pending-criteria` feature completes when its
  last item is ticked. No command writes those fields any more. flowd refuses a
  gate request named `adopt-merged` as an unknown command, and the wire value
  `ADOPT_MERGED = 7` stays reserved in `flowd.proto`.

## 0.24.0

- `force-close <id> --merged [--commit <sha>] | --wontfix --reason <text>`
  closes a feature without a gated merge, for plan cleanup only (owner
  decision, 12 December 2026). It runs no CI and ticks nothing. Every reader
  marks the feature `UNATTESTED`: `show-feature`, `show --completed`,
  `archive-status --month`, and the export's `completion_outcome`
  (`force-merged`, `force-wontfix`). `archive-status` counts it on its own
  line, never as merged. It is in flowd's gate family: a policy that does not
  list `force-close` refuses it with exit 3. A feature file that carries the
  close is written at format version 8, which forgectl 0.23.0 and older refuse
  to load, as for an open-criteria merge.
- `set-status` is removed: every value, `wontfix` included, is refused with
  exit 6, naming `force-close` and `remove-feature`. Scripts that ran
  `set-status <id> wontfix` move to `force-close <id> --wontfix --reason <text>`.
- `adopt-merged` prints a deprecation line on stderr on every call. Its exit
  codes and stdout are unchanged. It is removed in a later release.

**All hosts must upgrade together.** Every host that writes a plan installs this
release before any of them runs `adopt-merged` on a feature with open criteria.

- `batch-compose`, `show-batch`, `batch-record`, `check-merge-ready --batch`
  and `merge-feature --batch --no-push` land a batch of features whole. The
  batch is composed into one tip, one hand-run `gate-packages` line is bound to
  that tip, and trunk moves once, by compare-and-swap, to the tested commit.
  Every member is marked merged in the same save. `queue-reconcile` finishes a
  batch that crashed after trunk moved. `queue-add` refuses a batch member.
  Batch records live in `local.json`; forgectl 0.23.0 and older keep them and
  do not read them.
- `run-ci <name> --batch` runs CI on a batch tip through flowd. The ledger line
  is under the tip sha, and the verdict goes on the batch record with the run
  id and the tip tree. No member's CI fields change. Under an executor trust
  policy only this flowd run clears a batch, never a hand-run record, and the
  receipt of that run on the tip answers for every member's own receipt.
  `merge-feature <name> --batch` without `--no-push` now pushes: flowd needs a
  passing ledger run for the tip and moves the remote trunk to the tip commit
  itself. A push that fails leaves a pending push naming the tip.
- `merge-feature <id>` on the push path for a queued feature sends its
  speculative commit, so the queue's ledger run counts and the remote trunk
  is that commit. flowd reads a new optional `land_commit` request field, so
  upgrade flowd together with forgectl.
- `adopt-merged` on a feature with an open checklist item records the merge and
  leaves the feature `merged-pending-criteria`. Ticking the last item completes
  it, dated by that tick.
- While such a feature is in a plan, forgectl 0.23.0 and older refuse to load
  that plan. The refusal names the feature's file and calls it damaged. It is
  not. Upgrade that host. Do not edit the file.
- flowd's input fingerprint is stated in the monorepo. It was always empty
  there. A client now accepts a daemon with the same fingerprint at an older
  commit, with no restart. A build with no workspace `Cargo.lock` fails and
  names the file.
- A second build of `forge-oci` and `forge-rustc-cache` with no change no
  longer reruns their build scripts.
- `build-output register --batch <name> --feature <id>... <dir>` owns a
  batch's build dir for every member feature. The last member's
  `adopt-merged` frees it. A ledger with one feature per record reads and
  releases as before. forgectl 0.23.0 and older keep a batch dir forever, and
  a release they run drops its members from the ledger. Register it again
  after the upgrade.
