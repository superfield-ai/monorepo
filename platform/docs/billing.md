# Usage billing

**Product rule, 30 September 2026:** Superfield Platform is 100% pay as you go. There are no subscriptions.

**Owner decision, 8 October 2026:** billing starts with a new user's first billable event, including Dave's first reply. Only a customer who passes the anti-Sybil threshold may get credit, and the credit is at most $10. Everyone else always pays as they go.

## Deferred-use credit of up to $10

Only a customer who passes the anti-Sybil threshold may be offered **up to $10 of usage credit to pay later**. The threshold exists to stop one actor from collecting many advances through many fake identities. This is a repayable advance against metered usage, not a free promotional credit. The agent must show the amount owed, how usage consumes the advance, and the later payment obligation to the customer before the customer accepts it. A customer below the threshold always pays as they go, from the first charge, and can use the same services.

The anti-Sybil score must be a versioned decision based on all three enrolled signals:

1. **Browser:** a stable browser installation public-key fingerprint and proof of possession.
2. **Development device:** a stable enrolled device public-key fingerprint and proof of possession, preferably held by CCSD when that integration is available.
3. **Agent harness:** an identified, supported harness installation with an integrity or provenance signal appropriate to its trust level.

The precise thresholds, renewal rules, and abuse controls are still to be defined and tested. Browser attributes such as user agent and screen size are not sufficient proof. The pairing URL alone never qualifies someone for credit or grants service access. Eligibility affects the payment path only; authorization and workload admission remain separate.

## Ledger and customer view

Every billable operation records a usage event with tenant, service, unit, quantity, price version, amount, and request/run ID. Each Dave reply is a billable operation; its usage event also records the model provider, model ID, and token counts. The ledger shows the advance granted, amount consumed, remaining advance, amount owed for later payment, and subsequent pay-as-you-go charges. Retries cannot bill the same operation twice. The agent-visible billing API and any generated human billing surface must display these figures and the applicable repayment terms. No recurring subscription charge is created.

The timing and collection method for the deferred $10 require an explicit product decision before the offer goes live. Until then, Platform must not describe the advance as available or charge a customer against it.
