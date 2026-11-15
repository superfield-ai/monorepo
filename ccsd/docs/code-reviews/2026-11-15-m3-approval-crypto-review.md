# M3 approval implementation: cryptography and protocol review

**Date:** 15 November 2026. **Feature:** `ccsd-m3-team-authorization`. **Reviewed:** commit `06163ca4c` (`ccsd/crates/core/src/{approval,team_ops}.rs`, the `TeamApproval` journal event, `ccsd-approver`).

**Who reviewed.** A separate review agent (a model with a fresh context that did not write the code) read the code against [ADR 0001](../adr/0001-approval-protocol.md) and [ADR 0004](../adr/0004-policy.md), read-only. It is independent of the author, and it is not a human cryptographer and not an external firm. The criterion "an independent crypto review is recorded" is met in that sense only. A human or external review of the signing profile and of any hardware adapter is still owed before Tier 2 is offered (`ccsd/docs/plan.md` M3 keeps Tier 2 unavailable until hardware validation).

**Scope.** Software approvers only (P-256 keys in files). No hardware module exists or is claimed.

## Findings and disposition

| # | Severity | Finding | Disposition |
|---|---|---|---|
| 1 | Medium | A roster change that re-keyed an existing approver passed the possession check when that approver signed with the OLD key | Fixed: a new or re-keyed approver must appear in `proven` (a signature with the NEW key). Test `a_rekeyed_approver_must_prove_the_new_key_not_just_sign_with_the_old_one` |
| 2 | Medium | A restore starts a new incarnation with no roster and no policy, so one administrator can restore and then apply a non-team policy, dropping the quorum requirement | Filed as `ccsd-m3-restore-keeps-team-mode`, then fixed (the roster and team policy ride in the sealed vault manifest, a restore journals `TeamCarried`). |
| 3 | Medium | `requester_id` is a string the caller chooses, so the rule that a requester cannot approve its own request is advisory | Fixed by the wire feature `ccsd-m3-team-wire-and-ctl`: core derives the requester as `uid:<UID>` from the authenticated peer, the request message has no requester field, and `TeamRequestSpec` no longer has one. Test `a_body_that_names_another_requester_is_refused_and_creates_nothing` and the self-approval test in `tests/team_process.rs`. Shown for one host UID only |
| 4 | Medium | `ccsd-approver sign` accepted an undecodable payload, an action core does not execute, and showed no difference from the current policy | Fixed: `sign` refuses an undecodable payload and any action but policy apply, roster change and export, checks `--current-payload` against the bound state hash, and warns when it is absent |
| 5 | Low/Medium | Control characters in `target` or `requester_id` could forge lines in the approver's terminal | Fixed: decode refuses control characters in identifiers (also roster ids) and `render_request` escapes them. Test `identifiers_with_control_characters_are_refused_and_escaped` |
| 6 | Low | The envelope's approver id is not covered by the signature | Not a flaw as built: the signature binds the request, the enrolled key id binds the approver, roster ids and keys are distinct, so a relabel gains no quorum. ADR 0001's "envelopes bind approver ID" is read as the roster lookup. No code change |
| 7 | Low | `SoftwareApprover::load` accepted a group-readable key file, a failed `save` left a partial file | Fixed: `load` refuses any mode with group or other bits, `save` unlinks on a write error. Test `a_key_file_another_account_can_read_is_refused`. The scalar's transient `to_bytes` copy is not zeroized: accepted for a software approver |
| 8 | Low | The journal records the signer count, not the signer ids, so replay cannot re-verify a quorum. Replay also accepted a plain policy event after a team policy | Fixed the second part: replay refuses a plain `PolicyApplied` once a team policy governs. The first part is accepted: the signed audit record carries the request hash, and the bundle is not stored |
| 9 | Low | `VerifyOptions::defeat_quorum` was a public field in release builds | Fixed: the field and its branch exist only under `cfg(test)` |
| 10 | Low | One bad signature fails the whole bundle, and every refusal appends an fsynced audit record (unbounded growth under repeated failures by an administrator) | Accepted: failing closed is the intent, and the refusal audit pattern is the one every runtime call already uses |
| 11 | Info | Pending requests are memory-only. A retry after a lost reply is `Replayed`, not the recorded outcome. `requester_assurance` is not validated. A `--revoked ID` that matches no entry is ignored | Pending requests are now journaled and a retry returns the recorded outcome (`ccsd-m3-pending-approvals-journaled`). The rest: documented, no change |

## Checked and found sound

Signing profile (domain separation, hashed once, prehash signing, fixed 64-byte `r || s`, low-S enforced at verify, key validation), canonical CBOR (re-encode compare, fixed 17-field shape, recipient rule, bounds), action and field binding, distinct-identity quorum counting, revoked and wrong-key refusal, bootstrap all-sign, replay and compare-and-swap under one lock, one-record consumption and application, incarnation check, wall-clock and monotonic deadline.
