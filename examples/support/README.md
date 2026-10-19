# Support reference integration

`reference.json` is the reference configuration of the customer-support
profile (`docs/contextctl/architecture.md` §11.3): one decision topic
(`refund`), its required policy at an exact revision, the clauses with their
scope, exceptions and precedence, the store's current policy state, and
cases with the decision each must get.

Run it:

```sh
cargo run -p contextctl --example support_reference -- examples/support/reference.json
```

For each case it prints the resolution and the gate a consequential action
must pass. A case whose inputs do not settle every mandatory clause hands
off; a missing, revoked or changed required policy is unavailable. The
support system, not this example, authorizes any action.

`crates/contextctl/tests/support_profile.rs` runs the same file and checks
every expected decision.
