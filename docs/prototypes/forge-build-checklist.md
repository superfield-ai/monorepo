# Forge build checklist

What remains to build for the [forge prototype](forge-prototype-plan.md), as of 22 December 2026. Tests, load measurements and proving runs are left out. [coverage.md](forge-hero-pass/coverage.md) says what each feature does today.

**A tick means the code is written, connected and compiled. It never means tested.** No test, gate or proving run was made on any of it, and no part of it was ever started. Everything is off until an operator configures it. A line under an open box says what is left.

This is a working list for the prototype branch. It is not a tracker. The feature ids are in section 6 of the plan. Lines marked "no feature yet" have none.

## Platform

The API, its worker and the pages are off until `PLATFORM_FORGE_CONFIG` names a file.

- [x] **Pages and API routes** for branches, commits, tickets, the queue and CI runs (`platform-forge-pages`, `platform-forge-branch-and-commit-lists`)
- [x] **Read-only browser access** for a paired person (`platform-forge-project-reader-role`)
- [x] **The ctl connection:** start the plan service, then use it for tickets, the queue and questions (`platform-forge-tickets`, `platform-forge-serial-queue`, `platform-forge-questions`)
  - An operator starts `forgectl-hosted-plan` for each project. Platform starts no plan service. With `--remote` it reads the branches agents push and publishes each candidate. No ticket template is stored, so applying one is refused by name.
- [x] **Trunk protection:** block direct pushes to trunk (`platform-forge-trunk-rule`)
- [x] **First push:** a rule for the first push to an empty repository (`platform-forge-trunk-rule`)
- [x] **Repository setup:** run Sharp's `prepare_plain_push` on each new repository (`platform-forge-serial-queue`)
- [x] **Workflow registration:** register, list and read workflows through ctl (`platform-forge-workflow-registry`)
- [x] **CI runs:** start runs and list their results (`platform-forge-ci-lists`)
- [ ] **Green results:** accept flowd's signed receipt, then land the candidate (`platform-forge-serial-queue`)
  - Left: a protected flowd to sign the receipt. Platform's side is written: it verifies the receipt, asks ctl to admit, then moves trunk.
  - One run serves both checks when a project has `one_run` and its plan service has `--landing-workflow`. ctl then reads the attempt from flowd and verifies the receipt itself. Without both, ctl asks flowd's v1 ledger and a candidate has to run twice.
  - A landing that was cut off between ctl's trunk and the remote's is finished with `queue.finish_landing`, also after the receipt's 24 hours. With `parks_failed_runs` a ticket whose run failed leaves the head of the line.
- [x] **CI memory:** use the answers of Sharp and flowd about which checks a change affects (`platform-forge-ci-memory`)
  - One read shows both answers. Every check still runs. Skipping one is the open box under ctl.
- [x] **Build storage:** call the cache's warm and free commands, then show its size (`platform-forge-build-store`)
  - One FastEnv job builds each new trunk commit and fills the store. No ticket's CI job reads the store yet: flowd runs those jobs, and `build_cache::job_mounts` refuses them until FastEnv is at parity. So the bytes each ticket added are answered as not known.
- [x] **Queue billing:** charge a queue run to its tenant and name the entering agent (`platform-forge-queue-actor-and-billing`)
- [x] **Storage price:** meter stored bytes (`platform-forge-build-store`)
  - No price is in the source. Until an operator loads one, nothing is metered and nothing fills a store.

## FastEnv

- [ ] **The worker profile** that CI jobs need (`fastenv-ci-parity-with-docker`)
  - Left: a recorded run that proves `native-worker`. The server serves the profile today without one, and some cases of the profile's catalog have no body.
- [ ] **The ten gaps with Docker CI,** listed as `KNOWN_GAPS` in `crates/fastenv/src/forge_ci/parity.rs` (`fastenv-ci-parity-with-docker`)
  - Three are closed. Four close when the operator turns the setting on.
  - Left: secret files in a job and a Docker API in a job. FastEnv's PRD refuses both, so closing either needs an owner decision.
  - Left: a readiness command inside a running job. It needs a new launcher and a new host grant.
- [ ] **A complete record** of the files each step reads (`fastenv-step-read-record`)
  - The build of trunk starts one, with `build_store.jobs.step_reads`, and `ci.memory` reads it.
  - Left: a way to pin a mount that is not empty. The build of trunk reads the tenant's store and starts with a folder in its build volume, so each of its records is incomplete. A CI run of flowd's has no record.

## ctl

- [x] **Workflow registration over HTTP,** so that Platform can call it (`flowd-workflow-registration-by-call`)
- [x] **Sharp in the failed-batch split,** which still merges with plain Git (`ctl-failed-batch-split-wired`)
  - With `--sharp`. A split with another composer than the candidate's is refused. Sharp's gate needs the sandbox launcher that `SHARP_CHECK_SANDBOX` names, and it refuses without one.
- [x] **Lost tickets:** two `queue-add` commands at once can lose one on an unshared plan, at `ctl/crates/core/src/plan/sidecar.rs:1005` (no feature yet)
- [ ] **Real skipping of repeat checks** (`flowd-reuse-receipt`). On hold: it needs two weeks of predictions with no miss, then the owner's approval
  - Left: the enforcing mode and its receipt. Both refuse by name.

## Melt

- [ ] **The link from flow command steps to forge jobs** (`melt-flow-command-step-run-port`)
  - Left: a host that installs it. The link is `melt/crates/melt-flow-jobs`. No program in this repository runs a flow with it, so a `run` step is still refused. Its job names now have the form FastEnv's operator socket admits.

## Sharp

Nothing remains to build for the prototype.

## Setup and documents

- [ ] **A protected flowd with no second user id.** Nothing can land through Platform without a protected flowd. Today's protected install asks for a system user of its own. The owner refused a second user id on 25 November 2026 and asked to refactor whatever needs one. The owner never asked for a separate CI machine: that was an agent's reading of the refusal (`flowd-protected-install-on-hosted-platform`)
  - Left: all of it. No code was written.
- [x] **The forge decisions in the main documents** (`platform-forge-strategy-record`, and section 7 of the plan)
  - What the owner did not decide is marked there as deduced or as open.
