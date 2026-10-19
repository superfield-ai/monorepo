# Company-domain reference integration

`reference.json` is the reference configuration of the company-domain
profile (`docs/contextctl/architecture.md` §11.2). It has three parts.

- `profile`: the versioned profile. Two domains, `finance` and `people`,
  each declare authoritative imports, observation leases, owners, challenge
  routing, promotion rules, consumer channels and a maintenance budget. The
  overlap between them names the `policy-council` role as arbiter.
- `graph`: records shared by both domains. One guidance record
  (`expense-codes`) carries a single ID in both domains. The two domains
  disagree on the remote-work stipend. Evidence is restricted to
  `finance-staff` or `hr-staff`, one memo is revoked, and one link was
  approved by only one domain's owner.
- `readers`: an employee, a finance analyst and an HR partner, each with
  their own audience grants.

Run it:

```sh
cargo run -p contextctl --example company_reference -- examples/company/reference.json
```

It prints one JSON line per step:

1. The overview expanded for each reader. Each reader reaches only the
   records their own grants allow. Records they cannot see are counted, not
   named. The revoked memo and the ungoverned link are withheld. The stipend
   conflict is listed.
2. The decision on each subject for each reader. The shared expense codes
   decide. The stipend is `conflicted` until someone with the arbiter role
   resolves it.
3. The finance domain's journey: import, two deliveries, two observed
   failures routed to the finance controller, a proposed correction, an
   independent human evaluation, acceptance by the routed authority, later
   use of the corrected revision, a maintenance charge, and then a
   withdrawal. The withdrawal republishes the baseline as a new revision
   and invalidates the consumer that received the correction.
4. The open stewardship tasks and the maintenance cost against the budget.

## Withdrawal and stewardship procedures

- **Withdraw a correction that failed in use.** An owner, or a holder of
  the routed authority role, calls `DomainLedger::withdraw`. The result
  names the new revision and every consumer whose view is invalidated.
  Re-deliver to each one. `stewardship` lists `invalidated_view` until you
  do. A withdrawal never restores a revoked revision. If the policy names
  one, the record becomes unavailable and stays listed as `unavailable`
  until it is re-imported or corrected again.
- **Revoke an authoritative record.** `DomainLedger::revoke` marks the
  current revision revoked. Nothing falls back to an older revision.
- **Answer a challenge.** Each observed failure is routed to the role its
  topic names, with a deadline. Past the deadline without a live
  intervention it shows as `challenge_overdue`.
- **Refresh.** An import older than its refresh interval shows as
  `stale_import`. A lapsed observation shows as `lease_expired`. Neither is
  delivered.
- **Hand over a domain.** An authenticated human owner calls
  `DomainLedger::transfer`. The last owner cannot leave without a successor.
- **Spend maintenance.** Every investigation, evaluation or rollback is a
  `charge` against the period budget. A charge past any limit is refused by
  name.

`crates/contextctl/tests/company_profile.rs` loads the same file, checks
each of these behaviours, and scores a fixed-seed fixture with
`forge_eval::company`. That fixture shows the gate works. It is not a
production-readiness result.
