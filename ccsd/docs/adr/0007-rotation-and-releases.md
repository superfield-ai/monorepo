# ADR 0007: Rotation lifecycle and verified releases

**Status:** Proposed. The manual rotation job is implemented as a library against a fixture provider (16 November 2026, see architecture.md). Automation, quorum and the release gates are not implemented.
**Date:** 2026-09-28
**Scope:** [PRD P3/P7/P8](../prd.md), review findings 9 and 10.

## Rotation decision

Persist one rotation job per secret with states `requested → staged → canary_passed → active → retiring → complete`, plus `failed` and `outcome_unknown`. Each step records operation ID, old/new versions, policy epoch, actor, deadline, provider status, and signed audit intent. Resuming after a crash reconciles with the provider before retrying non-idempotent effects.

Tier 1 manual rotation requires an authorized human and a policy permitting the operation; it does not widen policy. Tier 2 rotation requires quorum and its unseal ceremony. Automation is later work and requires a quorum-approved scheduling rule containing interval, provider/secret scope, canary specification, overlap cap, and failure policy. Do not quietly convert one human approval into indefinite scheduled authority.

Canaries are bounded, non-destructive provider checks specified by reviewed adapter code/configuration, not arbitrary commands run with a credential. A failure leaves the old version active and the candidate quarantined or revoked where supported. On success, atomically direct new issuance to the new version; retire old roots after the approved overlap and explicit accounting for outstanding derivatives. Disabling a root is not assumed to revoke its derivatives. If the overlap budget cannot accommodate residual provider lifetime, deny the rotation plan or use an explicit emergency outage procedure. Never automatically resurrect a retired credential after failure.

The initial team workflow supports manual stage/canary/activate/retire and a durable rotation work item. Automated key creation/retirement is adapter-specific and unavailable until that adapter implements the lifecycle. Provider mint support alone does not imply provider root-rotation support.

## Release decision

Adapters are compiled into the artifact and isolated at runtime; arbitrary dynamic plugins are unsupported. No plugin ABI or unimplemented plugin signature loader is promised. Adding runtime plugins requires a separate compatibility/trust ADR.

A distributable build must pin toolchain/dependencies, include a lockfile, generate an SBOM and provenance, and publish signed artifact hashes plus license/notice files. Verify signatures against explicitly configured release identities/keys before install; pin the expected build identity/issuer for any Sigstore/cosign use. Selecting the actual release signer and provisioning its custody is a release gate, not an assumed deployed service.

Production release additionally requires two isolated rebuilds with matching unsigned payload digests, documented exceptions for packaging signatures, and a maintained vulnerability/license review. Installation retains a trusted highest accepted release version and refuses older versions by default; any emergency rollback is an explicit authorized operation with compatibility checks. Root can bypass a local updater, so this is supply-chain protection rather than a rooted-host guarantee. TUF-style online update metadata and automatic updates are deferred until a dedicated updater design exists.

## Consequences and alternatives

Manual verified installation and compiled-in adapters give a bounded first release surface. Dynamic loading and an automatic updater would add trust roots and rollback complexity before the core is validated. Scheduled rotation adds availability risk and must not ship as a generic promise across providers.

## Validation

Canary failure, concurrent rotation, crash at every transition, expired overlap, provider retirement failure, outstanding tokens, forbidden automatic retries, invalid release signatures, wrong signing identity, modified artifacts, rollback refusal, reproducible payloads, and SBOM/license completeness. [CI policy](../CI.md) specifies which evidence gates each release.
