# Forge build checklist

What remains to build for the [forge prototype](forge-prototype-plan.md), as of 22 December 2026. Tests, load measurements and proving runs are left out. [coverage.md](forge-hero-pass/coverage.md) says what each feature does today.

This is a working list for the prototype branch. It is not a tracker. The feature ids are in section 6 of the plan. Lines marked "no feature yet" have none.

## Platform

Build the first three first. They make the forge visible, and they wait on neither FastEnv nor a protected flowd.

- [ ] **Pages and API routes** for branches, commits, tickets, the queue and CI runs (`platform-forge-pages`, `platform-forge-branch-and-commit-lists`)
- [ ] **Read-only browser access** for a paired person (`platform-forge-project-reader-role`)
- [ ] **The ctl connection:** start the plan service, then use it for tickets, the queue and questions (`platform-forge-tickets`, `platform-forge-serial-queue`, `platform-forge-questions`)
- [ ] **Trunk protection:** block direct pushes to trunk (`platform-forge-trunk-rule`)
- [ ] **First push:** a rule for the first push to an empty repository (`platform-forge-trunk-rule`)
- [ ] **Repository setup:** run Sharp's `prepare_plain_push` on each new repository (`platform-forge-serial-queue`)
- [ ] **Workflow registration:** register, list and read workflows through ctl (`platform-forge-workflow-registry`)
- [ ] **CI runs:** start runs and list their results (`platform-forge-ci-lists`)
- [ ] **Green results:** accept flowd's signed receipt, then land the candidate (`platform-forge-serial-queue`)
- [ ] **CI memory:** use the answers of Sharp and flowd about which checks a change affects (`platform-forge-ci-memory`)
- [ ] **Build storage:** call the cache's warm and free commands, then show its size (`platform-forge-build-store`)
- [ ] **Queue billing:** charge a queue run to its tenant and name the entering agent (`platform-forge-queue-actor-and-billing`)
- [ ] **Storage price:** meter stored bytes (`platform-forge-build-store`)

## FastEnv

- [ ] **The worker profile** that CI jobs need (`fastenv-ci-parity-with-docker`)
- [ ] **The ten gaps with Docker CI,** listed as `KNOWN_GAPS` in `crates/fastenv/src/forge_ci/parity.rs` (`fastenv-ci-parity-with-docker`)
- [ ] **A complete record** of the files each step reads (`fastenv-step-read-record`)

## ctl

- [ ] **Workflow registration over HTTP,** so that Platform can call it (`flowd-workflow-registration-by-call`)
- [ ] **Sharp in the failed-batch split,** which still merges with plain Git (`ctl-failed-batch-split-wired`)
- [ ] **Lost tickets:** two `queue-add` commands at once can lose one on an unshared plan, at `ctl/crates/core/src/plan/sidecar.rs:1005` (no feature yet)
- [ ] **Real skipping of repeat checks** (`flowd-reuse-receipt`). On hold: it needs two weeks of predictions with no miss, then the owner's approval

## Melt

- [ ] **The link from flow command steps to forge jobs** (`melt-flow-command-step-run-port`)

## Sharp

Nothing remains to build for the prototype.

## Setup and documents

- [ ] **A protected flowd with no second user id.** Nothing can land through Platform without a protected flowd. Today's protected install asks for a system user of its own. The owner refused a second user id on 25 November 2026 and asked to refactor whatever needs one. The owner never asked for a separate CI machine: that was an agent's reading of the refusal (`flowd-protected-install-on-hosted-platform`)
- [ ] **The forge decisions in the main documents** (`platform-forge-strategy-record`, and section 7 of the plan)
