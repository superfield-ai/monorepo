# fastenv redesign — adversarial design review record

**Feature:** `fastenv-redesign-review`
**Reviewed at:** 2026-10-19 (UTC)
**Repository:** monorepo (worktree `wt-fastenv-redesign-review`)
**Branch:** `fastenv-redesign-review`
**Pinned commit:** `bd8ccb34a70d841c1461e473636a27e4a21286ad`
**Scope:** `crates/fastenv/docs/redesign-architecture.md` and its evidence
`crates/fastenv/docs/rootless-design.md`, compared against
`crates/fastenv/docs/prd.md` (OD-5, RL/N invariants),
`crates/fastenv/docs/architecture.md`, and the ctl canonical docs
`ci-sandbox-backends.md` and `ci-node-oci-registry.md`.

## Method

Two reviews ran, per the agent handoff: `review-security` (adversarial,
whole-system, attacking the grant model and isolation claims) and
`review-docs` (drift and contradiction among the canonical documents). Each
worker was read-only. Host facts were re-verified directly on the CI host
(uid 1003, kernel 6.8.0-146, Ubuntu 24.04, AppArmor 4.0.1): H-1 to H-5
reproduced, `fs.protected_hardlinks` is 1, `kernel.io_uring_disabled` is 0,
`yama/ptrace_scope` is 1, and `/usr/local/libexec/fastenv/fastenv-ns` is
absent (no grant on this host).

## Headline verdict

The design records OD-5 consistently and is honest with its verified/inferred
tags, but it had two classes of real defect: a grant model that protected the
launcher **file** without protecting the granted **process** from same-uid
injection, and two doc-vs-doc contradictions (the image-pull mechanism and
the ctl probe contract). All fifteen findings are dispositioned below. Twelve
are resolved in the design docs in this commit; three carry a residual that an
owner or a ctl feature must close before implementation, recorded as accepted
risk / prerequisite.

## Dimensions required by the acceptance criteria (N-8)

- **Isolation claims honesty:** SEC-1, SEC-2, SEC-3, SEC-4, SEC-6, SEC-8.
- **The (a)/(b)/(c) decision:** verified recorded consistently across prd.md,
  architecture.md, and redesign-architecture.md — no drift (clean). F3 fixed a
  miscount of which invariants OD-5 amended.
- **Backend exclusivity:** selection logic matches ctl (clean); F5 fixed an
  over-generalized refusal description; F2 fixed the ctl-contract contradiction.
- **Honesty of claims:** SEC-4 (inferred rows stated as settled), F6
  (provenance of H-2/H-4), F7 (misleading "enabled" row).

## Findings and dispositions

### Security review

| ID    | Severity | Finding                                                                                                                                                                                                        | Disposition                                                                                                                                                                                               |
| ----- | -------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| SEC-1 | high     | `fastenv-ns` is injectable via the dynamic loader: not setuid, so `AT_SECURE` is unset and `LD_PRELOAD`/`LD_AUDIT`/`LD_LIBRARY_PATH` run attacker code inside the granted process. G-4 defended only the file. | **Resolved in doc.** redesign §3: `fastenv-ns` must be a static binary; new claim G-5; defeat run 2a.                                                                                                     |
| SEC-2 | high     | Same-uid `PTRACE_ATTACH` of the setup lineage (`ptrace_scope` 1) breaks the RL-2 "until execve" boundary.                                                                                                      | **Resolved in doc.** redesign §3: AppArmor `ptrace` deny + `PR_SET_DUMPABLE` 0; new claim G-6; defeat run 2a.                                                                                             |
| SEC-3 | high     | seccomp is a denylist; I-5 was proven only for `CLONE_NEWUSER` (host denied the mount family even unconfined), and the list omits `io_uring`, `keyctl`, `userfaultfd`, `pidfd_getfd`.                          | **Resolved in doc.** redesign I-5 reworded; denylist extended; defeat run 5a added for a grant host.                                                                                                      |
| SEC-4 | medium   | Inferred rows I-3 and I-5 were asserted as settled boundaries (§5 and M-3), breaching N-7 in the doc's own prose.                                                                                              | **Resolved in doc.** §5, the grant-surface bullet, and M-3 now say "pending defeat run", not fact.                                                                                                        |
| SEC-5 | medium   | Verify-then-use TOCTOU: the image store is user-owned, so a same-uid payload can overwrite verified content between pull and fork.                                                                             | **Resolved in doc, residual to owner.** redesign §5 requires re-verify or seal at fork time (defeat run 8). Residual: the same-uid CI trust model is an owner risk-acceptance — see "Residual decisions". |
| SEC-6 | medium   | The probe checked only userns/uid_map/mount, not Landlock or seccomp install, so a host missing a hygiene layer could run a weaker job (violates N-6).                                                         | **Resolved in doc.** redesign §3: probe installs Landlock + seccomp; any uninstallable claimed layer is a refusal; defeat run 9.                                                                          |
| SEC-7 | low      | The egress mode for I-3 was undefined; network isolation had zero spike evidence.                                                                                                                              | **Resolved in doc.** defeat run 4 now requires the egress mechanism be specified first and both no-egress and egress reachability (plus abstract-socket isolation) proven.                                |
| SEC-8 | low      | G-4 attributed safety to "root-owned path" alone; real defenses are the exact-pathname AppArmor match plus `fs.protected_hardlinks`; G-3 overlayfs-in-userns is CVE-heavy surface.                             | **Resolved in doc.** G-4 rewritten with the real invariants (`protected_hardlinks` 1 verified); G-3 and the grant-surface bullet note the overlayfs surface.                                              |

### Docs review

| ID  | Severity | Finding                                                                                                                                                                                                                         | Disposition                                                                                                                                                                                                                                          |
| --- | -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| F1  | high     | `$FORGE_OCI_REGISTRY` was cited as the host-side pull mechanism, but ctl sets it only inside a no-egress job's network (`http://forge-registry:5000`) and only melt's test runtime reads it; a host-side fastenv never sees it. | **Resolved in doc, residual to ctl.** redesign §5 now uses the loopback default `127.0.0.1:5005` directly and stops citing the variable. Residual: delivering a non-default listen address to host clients is a ctl seam — see "Residual decisions". |
| F2  | high     | "This design needs no ctl change" contradicted ctl's own committed docs, which still describe a socket probe + a CAP_SYS_ADMIN host service that OD-5 deletes.                                                                  | **Resolved in doc, residual to ctl.** redesign §4 now states ctl's design is stale and a ctl feature (retire the socket probe and the CAP_SYS_ADMIN refusal) is a prerequisite for the first implementation feature — see "Residual decisions".      |
| F3  | medium   | redesign said OD-5 amends "three claims" and "RL-1 to RL-5 stand", but RL-2 was also amended (the capability carve-out).                                                                                                        | **Resolved in doc.** redesign "Amendments" now lists four claims including RL-2; the "stand" list drops RL-2.                                                                                                                                        |
| F4  | medium   | architecture §9 Doctor was stale: "no required check needs an admin step" and no grant check, after OD-5 added the host grant.                                                                                                  | **Resolved in doc.** architecture §9 adds a required `host_grant` check, the exit-3 relationship, and corrects the admin-step sentence.                                                                                                              |
| F5  | low      | "Three cases select both backends … names both backends" misdescribed the require-not-listed / duplicate case, which names one backend.                                                                                         | **Resolved in doc.** redesign §4 separates the config-inconsistency case from the genuine both-selected cases.                                                                                                                                       |
| F6  | medium   | H-2/H-3/H-4 are tagged "verified" with inline output but no committed artifact, unlike H-7..H-9.                                                                                                                                | **Resolved in doc.** redesign notes H-1..H-5 are re-runnable one-liners, re-run by this review, and that defeat run 1 captures H-2 durably at implementation.                                                                                        |
| F7  | info/low | rootless-design's "Host facts" labels user namespaces flatly "enabled", opposite to the design's "without user namespaces" premise.                                                                                             | **Resolved in doc.** the row now reads "creatable but useless" with the AppArmor caveat and H-1..H-4 cross-reference.                                                                                                                                |

## Residual decisions (must close before implementation)

These are recorded as accepted-risk / prerequisite items for the owner and
the ctl plan. They do not block the review, which is a gate that surfaces
them; they block the first fastenv implementation feature.

1. **Same-uid CI trust (from SEC-5).** fastenv runs as the invoking user, and
   CI runs untrusted job payloads as that same user across runs. The doc now
   mandates re-verify-or-seal at fork time, which closes the pull→fork window.
   The owner should confirm the residual assumption that same-uid payloads are
   otherwise in-scope-trusted, or require a root-owned immutable store (a
   second operator step beyond the grant).
2. **Host-side registry endpoint delivery (from F1).** fastenv uses the
   `127.0.0.1:5005` default. A node that moves `oci_registry.listen` needs a
   way to tell a host client; the design does not parse flowd's config. File a
   ctl feature to deliver the host-side endpoint to host clients.
3. **ctl probe/refusal contract (from F2).** ctl's committed
   `ci-sandbox-backends.md` still describes the socket probe and the
   CAP_SYS_ADMIN host service. File a ctl feature to replace them with the
   `fastenv probe` child-process contract and the host grant. This is a
   prerequisite for the first fastenv implementation feature, not optional.

## Clean areas (adversarially checked, held up)

- OD-5 (a)/(b)/(c) recorded consistently across prd.md, architecture.md, and
  redesign-architecture.md: (c) chosen, (a) rejected, (b) not chosen, no
  degraded mode.
- Backend selection is a single value (`require` else `sandbox[0]`); later
  list entries are never probed as a fallback — matches ctl exactly.
- Registry facts (default port, pull-only, digest-only, off-unless-configured,
  upstream paths) match ctl's registry doc.
- `.forgectl.yaml` declares `sandbox: [docker]`; `scripts/product-deps.toml`
  gives fastenv no linker key, so M-1 holds.
- The spike is candidly honest that only the two user-namespace rows prove the
  seccomp filter — that honesty is what surfaced SEC-3.

## Limitations

- No grant exists on this host, so G-1/G-2/G-3/G-5/G-6 and the namespace
  isolation rows could not be dynamically tested; they are the implementation
  defeat runs in §7. SEC-1/SEC-2 are reasoned from loader and ptrace semantics
  plus the confirmed `ptrace_scope` 1, not demonstrated against a live granted
  binary.
- ctl was reviewed via its two named canonical docs, not its source tree.
- The design governs unbuilt code, so every "inferred" row is untestable now
  by construction (correct per N-7); F1 and F2 are the contradictions that
  matter most because they are doc-vs-doc.
