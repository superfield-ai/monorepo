# ADR 0007: Rotation lifecycle and verified releases

**Status:** Proposed. The manual rotation job is implemented as a library against a fixture provider (16 November 2026, see architecture.md), and since 16 November 2026 a completed activation changes what the vault issues (see "Candidate custody and activation"). Automation, quorum and the release gates are not implemented.
**Date:** 2026-09-28
**Scope:** [PRD P3/P7/P8](../prd.md), review findings 9 and 10.

## Rotation decision

Persist one rotation job per secret with states `requested → staged → canary_passed → active → retiring → complete`, plus `failed` and `outcome_unknown`. Each step records operation ID, old/new versions, policy epoch, actor, deadline, provider status, and signed audit intent. Resuming after a crash reconciles with the provider before retrying non-idempotent effects.

Tier 1 manual rotation requires an authorized human and a policy permitting the operation; it does not widen policy. Tier 2 rotation requires quorum and its unseal ceremony. Automation is later work and requires a quorum-approved scheduling rule containing interval, provider/secret scope, canary specification, overlap cap, and failure policy. Do not quietly convert one human approval into indefinite scheduled authority.

Canaries are bounded, non-destructive provider checks specified by reviewed adapter code/configuration, not arbitrary commands run with a credential. A failure leaves the old version active and the candidate quarantined or revoked where supported. On success, atomically direct new issuance to the new version; retire old roots after the approved overlap and explicit accounting for outstanding derivatives. Disabling a root is not assumed to revoke its derivatives. If the overlap budget cannot accommodate residual provider lifetime, deny the rotation plan or use an explicit emergency outage procedure. Never automatically resurrect a retired credential after failure.

The initial team workflow supports manual stage/canary/activate/retire and a durable rotation work item. Automated key creation/retirement is adapter-specific and unavailable until that adapter implements the lifecycle. Provider mint support alone does not imply provider root-rotation support.

## Candidate custody and activation

Decided 16 November 2026 (`ccsd-m4-rotation-candidate-activation`), by the supervisor.

**Where the candidate's bytes come from.** The provider broker creates the candidate at the provider, so only the broker holds it first. The broker sends the bytes to core once, in the stage report, as wire message `RotationCandidate` (type 111): the job id, the digest of the provider handle and the bytes in a redacted `SecretBytes` field (its `Debug` prints `<redacted>`, as for `SecretStore` and `SecretReleased`). Core accepts it only from the broker UID configured for the job's provider identity, and only while that job has a stage effect in flight and before its deadline. A stage report without bytes, or with empty ones, is refused (`NoCandidate`, code 92) and the job stays in flight. The bytes never go in argv, the environment, a file, a log, the journal in clear, an audit `detail` or a `RotationReport`. The digest alone stays in the job.

**Why this does not break "core never sees a minted credential".** That rule (ADR 0002, ADR 0008) is about derivative credentials: a lease or token minted from a root, which the broker keeps and core only authorizes. A rotated root is not minted from another root. It is the secret core's vault already holds and releases to the broker (ADR 0005 and ADR 0012), so the new root enters the same custody as the old one. Core holding it sealed is the point of the rotation.

**The vault's candidate state.** An entry has a third and fourth state beside `Active` and `Retired`: `Candidate` (a staged new version) and `Retiring` (the version an activation replaced). Neither is ever issued or released, `latest_active` and `open_entry` ignore both, and each holds a sealed value under its own DEK like any version. The stage report seals the bytes as version old+1 in the same journal record as the `staged` transition and its signed audit record: a `RotationStep` that carries the new vault's commit counter and manifest hash (journal type 25). The vault file is written and fsynced aside first, then the record is journaled, then the file is renamed over the old one, as for every vault commit, so a restart rolls a committed leftover forward and removes an uncommitted one.

**Activate is one commit.** The record that moves the job to `active` is the same record that flips the candidate to `Active` and the old version to `Retiring`. A restart shows exactly the old vault with the old job or exactly the new vault with the new job. The old key is kept until the provider reports the retirement `Confirmed`. That report is the record that moves the job to `complete` and erases the old key. A retire that is `Pending`, `Failed` or `Unsupported` leaves the old entry `Retiring`, and the job view says so (`old_retiring`). An operator may erase a stuck `Retiring` version with `vault retire`. When the job fails or is aborted before activation, or its canary fails, the candidate is erased in the record that moves the job to `failed`. A new import of the path erases a candidate and a retiring version too, and core then refuses to activate a job whose candidate is gone (`CandidateMissing`, code 93). The job view and `ccsd-ctl rotation show` give `issued_version` apart from the state.

**Retirement failure and outstanding leases (`ccsd-m4-provider-retirement-and-outstanding-leases`).** A retire the provider fails or does not support leaves the job `retiring`, not `failed` (a retire nobody can answer is `outcome_unknown`). The job view keeps the local job (`state`), the local key (`old_retiring`) and the provider's answer (`provider_status`, `retire_status`) apart, and `rotated` is true only at `complete`. A human may ask again at most 5 times (`RetryExhausted`, code 95). A retire of an `outcome_unknown` job is refused (`RetryForbidden`, code 96): reconcile asks the provider first. A lease or token is of the old version when it was minted from the same path no later than the activation. It is outstanding until the provider confirms it revoked or its provider expiry passes. While one is outstanding the job cannot complete even if the provider confirmed the retire: the job stays `retiring` with `retire_status` `BlockedByLeases`, the old key stays, and the report is refused with `LeasesOutstanding` (code 94). `Runtime::rotation_outstanding` lists them per lease with the provider expiry. For a provider that cannot revoke one credential (the AWS STS shape) a lease is outstanding until its expiry and is never reported revoked. The incident report and the rotation queue carry that expiry beside the `Unsupported` provider status. Evidence is advisory: a fixture provider, one host UID, library tests only. Not done: the overlap cap that would deny a rotation whose residual lease lifetime exceeds the budget, the wire and `ccsd-ctl` view of the new fields.

**Not decided here.** Erasing the old key when the overlap budget ends without a confirmed retire, the overlap cap, and derivative accounting belong to the overlap feature. Evidence is advisory: a fixture provider and one host UID.

## Tier 2 rotation under a quorum

Decided 16 November 2026 (`ccsd-m4-tier2-rotation-quorum`), by the supervisor.

**The ceremony is configured when the store has a roster and `Config::tier2_quorum_key`.** Until both exist every Tier 2 path is refused with `TierNotSupported` (code 87), as before. The quorum key is the public half of a P-256 key the quorum holds. Core never has the private half.

**Custody.** A Tier 2 entry (an import, or a rotation candidate) has its data key wrapped to the quorum key with an ephemeral ECDH, never to the software KEK. Core cannot open it (`open_entry` refuses Tier 2 with `UnsupportedTier`) and a restore does not rewrap it. The entry carries an approver tier label, software or hardware, in the vault. A candidate's label is the lower of the configured tier and the tier of the bundle that started the job, so a software quorum is never labelled hardware. The label is encoded for Tier 2 entries only, so a Tier 0 or Tier 1 vault encodes byte for byte as before. A single administrator may import a first Tier 2 version, and replacing one by import is `QuorumRequired`.

**Steps.** The start, the activation and the retirement each need one bundle of the roster's M-of-N approvers (ADR 0001 actions 9, 6 and 7). Staging and the canary need none, because they only create or test a candidate nothing issues. A plain start, activation or retirement of a Tier 2 job is `QuorumRequired`. The request binds the path (target), the old version (target version), a payload of `[job id, path, old version, new version, step]` and a base hash over the job state, the candidate digest and the active entry. A start's job id is chosen by core and signed in the payload. A bundle for another step is `WrongStep` (code 97), one already used is `Replayed`, and one for a job that moved on is `StalePrecondition`. A Tier 1 path asked for a quorum rotation is `NotTier2` (code 98).

**Order and crash.** Core journals the bundle's consumption (`TeamApproval`) before the rotation step. A crash between the two loses the step and leaves no reusable bundle: the approvers sign a new request. A restart rebuilds the consumed set and each started job's approver tier from the journal.

**Not decided or built here.** Wire messages and `ccsd-ctl` and `ccsd-approver` commands for these requests, a hardware approver, and how the quorum shares the private half of its key. Evidence is advisory: software approvers, a fixture provider and one host UID.

## Scheduled rotation

Decided 16 November 2026 (`ccsd-m6-scheduled-rotation`), by the supervisor.

A schedule drives the manual job. It is a second caller of the same steps, never a second authority. It names one secret path, one administrator, an interval, a window at the start of each interval and a retry bound (at most 3, `rotation_schedule.rs`). Each step runs as that administrator and needs typed policy to allow `Rotate` for that UID and path at that step, so a policy that stops allowing it stops the schedule and a schedule never widens policy. The window is bounded: a tick starts a job, or moves one to activation, only inside the window. An activated job is still retired after the window, because leaving the old credential live is the worse outcome. The schedule keeps no state of its own. What was done in the window is read from the journaled jobs, so a restart cannot start a second rotation.

**Coverage.** Each adapter ships its own list of `stage_rotation`, `canary` and `retire` (`adapter_coverage`, with the Postgres list in `pg_rotation.rs`). A schedule is refused by name unless the secret's adapter has all three: `UnsupportedAdapter` (code 140), or `NoRetirement` (141) when only the retire is missing. No adapter inherits another's claim, and an adapter no list names is unsupported. Postgres passes. The GitHub App key fails.

**Explicit limits.** No scheduling for a Tier 2 secret (`Tier2NeedsQuorum`, 142): each of its steps needs a quorum bundle that a timer cannot hold. A quorum-approved schedule is not built. No scheduling for a provider with no retirement. A rotation can cause an availability gap: activation directs new issuance to the candidate, and the old credential ends when the provider retires it. A failed rotation leaves the old credential active and is never reported rotated: the tick says `Complete` only for a job whose provider retire was confirmed. A tick never retries an `outcome_unknown` step (reconcile asks the provider), a retire already asked 5 times, an unsupported retire, or a retire that outstanding leases block. A failed job is retried at most the schedule's bound within one window, then the tick says `GaveUp`.

Not done: the daemon calling the tick on a timer, a wire or `ccsd-ctl` view, a quorum-approved schedule, the audit of a scheduler-only refusal (the tick returns it).

## Release decision

Adapters are compiled into the artifact and isolated at runtime; arbitrary dynamic plugins are unsupported. No plugin ABI or unimplemented plugin signature loader is promised. Adding runtime plugins requires a separate compatibility/trust ADR.

A distributable build must pin toolchain/dependencies, include a lockfile, generate an SBOM and provenance, and publish signed artifact hashes plus license/notice files. Verify signatures against explicitly configured release identities/keys before install; pin the expected build identity/issuer for any Sigstore/cosign use. Selecting the actual release signer and provisioning its custody is a release gate, not an assumed deployed service.

Production release additionally requires two isolated rebuilds with matching unsigned payload digests, documented exceptions for packaging signatures, and a maintained vulnerability/license review. Installation retains a trusted highest accepted release version and refuses older versions by default; any emergency rollback is an explicit authorized operation with compatibility checks. Root can bypass a local updater, so this is supply-chain protection rather than a rooted-host guarantee. TUF-style online update metadata and automatic updates are deferred until a dedicated updater design exists.

## Consequences and alternatives

Manual verified installation and compiled-in adapters give a bounded first release surface. Dynamic loading and an automatic updater would add trust roots and rollback complexity before the core is validated. Scheduled rotation adds availability risk and must not ship as a generic promise across providers.

## Validation

Canary failure, concurrent rotation, crash at every transition, expired overlap, provider retirement failure, outstanding tokens, forbidden automatic retries, invalid release signatures, wrong signing identity, modified artifacts, rollback refusal, reproducible payloads, and SBOM/license completeness. [CI policy](../CI.md) specifies which evidence gates each release.
