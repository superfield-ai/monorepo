# ctl changelog

The notes of each ctl release. See "Release notes" in [AGENTS.md](AGENTS.md).

## Unreleased

**All hosts must upgrade together.** Every host that writes a plan installs this
release before any of them runs `adopt-merged` on a feature with open criteria.

- `batch-compose`, `show-batch`, `batch-record`, `check-merge-ready --batch`
  and `merge-feature --batch --no-push` land a batch of features whole. The
  batch is composed into one tip, one hand-run `gate-packages` line is bound to
  that tip, and trunk moves once, by compare-and-swap, to the tested commit.
  Every member is marked merged in the same save. `queue-reconcile` finishes a
  batch that crashed after trunk moved. `queue-add` refuses a batch member.
  `merge-feature --batch` without `--no-push` refuses `batch-push-not-built`.
  Batch records live in `local.json`; forgectl 0.23.0 and older keep them and
  do not read them.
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
