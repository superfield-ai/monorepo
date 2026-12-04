# ctl changelog

The notes of each ctl release. See "Release notes" in [AGENTS.md](AGENTS.md).

## Unreleased

**All hosts must upgrade together.** Every host that writes a plan installs this
release before any of them runs `adopt-merged` on a feature with open criteria.

- `adopt-merged` on a feature with an open checklist item records the merge and
  leaves the feature `merged-pending-criteria`. Ticking the last item completes
  it, dated by that tick.
- flowd's input fingerprint is stated in the monorepo. It was always empty
  there. A client now accepts a daemon with the same fingerprint at an older
  commit, with no restart. A build with no workspace `Cargo.lock` fails and
  names the file.
- A second build of `forge-oci` and `forge-rustc-cache` with no change no
  longer reruns their build scripts.
- While such a feature is in a plan, forgectl 0.23.0 and older refuse to load
  that plan. The refusal names the feature's file and calls it damaged. It is
  not. Upgrade that host. Do not edit the file.
