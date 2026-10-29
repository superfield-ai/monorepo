# 12. Roadmap and cutover gates

## Sequence

The feature names below are proposed implementation units, not new ledger entries. Each needs criteria, a test plan with defeat runs, concrete touchpoints, and an evidence classification when filed in the owning plan group. This document changes the design directly; the forgectl plan remains the tracker.

1. **Contracts and canonical reconciliation.** Publish protocol identities, capabilities, state ownership, rootless scope, and credential modes. Correct CCSD's existing-code baseline. Preserve the confirmed Melt-to-fastenv library direction and reconcile stale wording in its owning docs. Keep the recorded pending owner decisions explicit.
2. **Provider interface and transitional adapter.** Introduce the versioned backend client and profiles. Wrap today's launcher as LocalProvider with truthful capability reporting. Add Docker only for the local-app subset it can prove. Existing consumers retain their current configured path.
3. **Authorized durable native service.** Implement grant enrollment/attenuation, immutable generations/incarnations, durable operations/events, process adoption, independent job watchdog, quota reservations, authorized registry access and volume fencing. Move applicable launcher code and tests; do not import a root fallback or arbitrary host hooks.
4. **Networking and worker path.** Prove the TCP relay mechanism under the host grant, then run an authenticated worker/API/database/collector path with ingress and health. Implement queue worker registration/drain, controller leases, scheduling and external-effect acceptance. Unsupported image users and protocols remain explicit compatibility blockers.
5. **Credential activation and monitored profiles.** Build the remaining CCSD sessions/proxy, prepared-incarnation binding, signed activation receipt, bounded liveness/revocation, and raw-log monitor path. Existing key creation/signing code is part of the baseline, not another feature to rebuild.
6. **Consumer cutovers.** Move each Melt helper/application and ctl CI only when its actual profile and failure cases pass. Workctl agent migration also requires CI parity (chapter 10 decision) and credential-delivery evidence. Delete a legacy path only when its last consumer has an accepted replacement.
7. **Compose and optional VM lifecycle.** Deliver the explicit import/export subset independently of native isolation claims. Build the org VM tier with its own lifecycle, transport, storage, network and failure evidence before permitting cross-org hosting.

Steps 2 and the independent implementation portions of step 3 may proceed after their shared contracts are stable. Step 4 depends on step 3's authority/state mechanisms. Proxy work can proceed in CCSD in parallel, but step 5's integrated profile depends on the prepared-incarnation contract and networking where required. No native default or CI cutover occurs merely because the service now listens on a socket.

## Proposed units and dependencies

| Feature                             | Owner                    | Depends on / proves                                                                                          |
| ----------------------------------- | ------------------------ | ------------------------------------------------------------------------------------------------------------ |
| `fastenv-general-runtime-design`    | fastenv                  | Canonical seam, rootless scope and profile schema; pending choices recorded                                  |
| `fastenv-backend-trait`             | fastenv/Melt integration | Design contract; negotiated client, request outcomes and LocalProvider                                       |
| `fastenv-socket-grant`              | fastenv                  | Decided 25 Oct 2026: signed job tokens; enrollment, scope, revocation, delegation accounting                 |
| `fastenv-runtime-journal-recovery`  | fastenv                  | Protocol/identity contract; operation dedup, process barrier, adoption, unknown outcomes and event replay    |
| `fastenv-registry-authorized-cache` | fastenv/ctl registry     | Registry policy API; equal local/HTTP/cache authority, safe unpack, pins and GC                              |
| `fastenv-runtime-admission-storage` | fastenv                  | Grant/journal; aggregate reservations, volume lifetime, bounded control plane and truthful disk guarantees   |
| `fastenv-launcher-from-melt`        | fastenv                  | Grant/journal; applicable launcher/health/sampler move without core root mode                                |
| `fastenv-network-relay`             | fastenv                  | Grant, quotas and launcher; rootless transport prototype, address policy, ingress and revocation             |
| `fastenv-defeat-run-i5`             | fastenv                  | Real grant host; applicable namespace/seccomp evidence                                                       |
| `fastenv-seam-services`             | fastenv                  | Integrated journal, admission, images, launcher and declared network capabilities                            |
| `melt-worker-registration-drain`    | Melt                     | Queue/API identity; claim/drain atomicity, activity reports and cancellation context                         |
| `melt-scheduler`                    | Melt                     | Native controller epochs/reservations, worker API and useful-work path; queue retries and effect dedup       |
| `ccsd-lease-for-workload`           | CCSD                     | Existing keys plus policy/lease/proxy features; inactive finite sessions and durable denial                  |
| `ccsd-bind-session-to-container`    | CCSD/fastenv integration | Prepared identity, typed receipts, liveness reconciliation and conservative restart                          |
| `ccsd-container-log-adapter`        | CCSD/fastenv integration | Bounded privileged spool, pre-redaction monitor and durable incident/cursor                                  |
| `fastenv-docker-backend`            | fastenv                  | Versioned profile and durable adapter reconciliation; only implemented capabilities advertised               |
| `runtime-efficiency-bench`          | fastenv/Melt             | Lifecycle + useful-work path; measured full latency and resource costs                                       |
| `melt-runtime-fastenv-provider`     | Melt                     | Each consumer's compatibility and applicable profile evidence; explicit selection before default change      |
| `melt-runtime-delete-launcher`      | Melt                     | All existing consumers migrated; same release as removal of the final LocalProvider use                      |
| `ctl-ci-fastenv-backend`            | ctl                      | `ci-isolated` acceptance on real images, mounts, network, storage, cancellation and exit evidence            |
| `ctl-nested-containers-via-fastenv` | ctl                      | Recursive containment contract (confirmed 23 Oct 2026), grants, parent accounting, network and child cleanup |
| `ctl-agent-sandbox-on-fastenv`      | ctl                      | Answer in ch. 10; CI parity first; own switch; vendor image, credential proof                                |
| `fastenv-trusted-tier`              | fastenv                  | Rejected 25 October 2026; not to be implemented or enabled. Docker backend is the supported alternative      |
| `melt-deploy-compose-ramp`          | Melt                     | Docker subset and refusal matrix; deterministic semantic round trips                                         |
| `fastenv-ext-vm-per-org`            | fastenv                  | Separate lifecycle design; per-org authority, crash recovery, ingress and storage isolation                  |

Where a unit crosses products, file owning features with explicit dependency edges and update both contracts together. Implementations must use the repository's buy-versus-build procedure for any dependency choice; a proposed protocol does not authorize a new daemon, SDK or privileged host prerequisite.

## Cutover checklist for each consumer

1. Name its provider/profile, real OCI image/user, protocols, mounts/volumes, credential mode, and resource policy. Reject unsupported requirements during preflight.
2. Run its useful-work case and the fault matrix in chapter 11, including daemon/caller death, uncertain outcomes, event gaps, full disk, cancellation and unauthorized access.
3. Classify the evidence by actual tier and protection. Record missing evidence and leave the production switch closed if the required release assurance is absent. A refusal or skipped assertion cannot establish profile support.
4. Show rollout, rollback, adoption and data-volume behavior on both sides of the migration. Preserve working consumers until their replacement passes; no silent tier/provider fallback.
5. Change the configured default explicitly, then remove a legacy path only after no consumer depends on it. A migrated helper such as `testpg` must exercise the actual supported image startup, not a placeholder image chosen only to pass the new tier.

## Canonical document updates

Feature `fastenv-general-runtime-design` published the first row's identity, state and profile contract in `crates/fastenv/docs/service-seam.md` and the Melt provider and deploy sections. The rows below keep naming where later implementation features record their results.

| Contract                                              | Destination on implementation                                                                                             |
| ----------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| Runtime authority, journal, quotas, network and tiers | `crates/fastenv/docs/service-seam.md`, `redesign-architecture.md`, `prd.md`                                               |
| Backend/deployment/scheduler                          | `melt/docs/design/runtime.md`, `deploy.md`, new `scheduler.md`; reconcile the 23 October decision's stale no-link wording |
| Key baseline, sessions, binding, denial, monitoring   | `ccsd/docs/architecture.md`, `prd.md`, owning ADRs                                                                        |
| CI/agent sandbox and registry integration             | `ctl/docs/technical/ci-sandbox-backends.md`, `ctl/docs/architecture.md`, registry contract                                |
| Signals and evidence                                  | anomaly conventions, product telemetry contracts and CI profile records                                                   |
| Optional org VMs                                      | FastEnv migration/lifecycle docs and Platform architecture                                                                |

## Canonical decisions

The `trusted` tier is resolved as a rejection (owner decision of 25 October 2026, `crates/fastenv/docs/prd.md`). Native recursive containment is confirmed (owner decision of 23 October 2026; reconciled 27 October 2026, `crates/fastenv/docs/prd.md`): native nesting requires recursive hierarchical containment, parent-owned lifetime and independent non-escalation enforcement, while sibling services are explicitly distinct and never count as native nesting acceptance. Mechanism feasibility is left to the bounded prototype without weakening RL-1 through RL-9 or payload I-5. The unmerged branch a9800557/d6c6910c was re-reviewed and rejected. The ctl agent migration is resolved: allowed only after CI parity, Docker stays the default, and it needs its own explicit switch (owner decision of 25 October 2026 delegated to the coordinator, most conservative option, chapter 10, `ctl-agent-runtime-decision`). Collector egress is resolved: it is always explicitly granted and never automatic (owner decision of 25 October 2026, chapter 8). The connection grant versus job token decision is resolved: job-scoped signed tokens, owner decision of 25 October 2026 delegated to the coordinator, most conservative option (chapter 9, `fastenv-socket-grant-decision`). Transferable per-connection capabilities are rejected. This revision keeps egress empty unless explicitly granted, and keeps unapproved profiles unavailable. Native root mode has been removed to honor RL-1; it is not silently added to the pending list as a new requirement.
