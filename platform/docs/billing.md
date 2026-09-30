# Usage billing

**Product rule, 30 September 2026:** Superfield Platform is 100% pay as you go. There are no subscriptions.

## $10 deferred-use credit

An agent whose browser installation, development device, and agent harness have sufficiently reliable fingerprints may be offered **$10 of usage credit to pay later**. This is a repayable advance against metered usage, not a free promotional credit. The agent must show the amount owed, how usage consumes the advance, and the later payment obligation to the customer before the customer accepts it. An ineligible customer can use the same services with ordinary pay-as-you-go payment from the first charge.

Eligibility must be a versioned decision based on all three enrolled signals:

1. **Browser:** a stable browser installation public-key fingerprint and proof of possession.
2. **Development device:** a stable enrolled device public-key fingerprint and proof of possession, preferably held by CCSD when that integration is available.
3. **Agent harness:** an identified, supported harness installation with an integrity or provenance signal appropriate to its trust level.

The precise thresholds, renewal rules, and abuse controls are still to be defined and tested. Browser attributes such as user agent and screen size are not sufficient proof. The pairing URL alone never qualifies someone for credit or grants service access. Eligibility affects the payment path only; authorization and workload admission remain separate.

## Ledger and customer view

Every billable operation records a usage event with tenant, service, unit, quantity, price version, amount, and request/run ID. The ledger shows the advance granted, amount consumed, remaining advance, amount owed for later payment, and subsequent pay-as-you-go charges. Retries cannot bill the same operation twice. The agent-visible billing API and any generated human billing surface must display these figures and the applicable repayment terms. No recurring subscription charge is created.

The timing and collection method for the deferred $10 require an explicit product decision before the offer goes live. Until then, Platform must not describe the advance as available or charge a customer against it.
