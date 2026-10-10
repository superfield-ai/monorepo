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

Every billable operation records a usage event with tenant, service, unit, quantity, price version, amount, and request/run ID. Each Dave reply is a billable operation; its usage event also records the model provider, model ID, and token counts. The ledger shows the advance granted, amount consumed, remaining advance, amount owed, prepaid balance, and subsequent pay-as-you-go charges. Retries cannot bill the same operation twice. The agent-visible billing API and any generated human billing surface must display these figures and the applicable repayment terms. No recurring subscription charge is created.

**What exists now, 9 October 2026.** The price catalog and the usage ledger are built in `src/billing.rs`. Their tables are part of Platform's master seed, which melt-data applies. No production price is in source: prices are an owner decision, and an operator loads them with `superfield-platform prices load <file>`.

- A price version holds one currency and a unit price for each service and unit, in integer minor units. The highest version is in force. Versions and prices never change in place, so a new price is a new version, and it applies to new usage only.
- A price is always per unit of metered usage. The catalog has no period, interval, or recurring field. The loader refuses unknown fields. A database check refuses a unit that names a period or a plan, such as `month`, `monthly`, `seat`, or `subscription`. A usage unit such as `gb-month` stays allowed.
- Each usage event carries the request or run ID as its idempotency key. A unique index and an insert that does nothing on conflict record it once, even under concurrent retries. A replay returns the original entry. The amount is computed once, at recording, and stored with its price version. Ledger rows never change.
- Billable services put usage events on melt-queue under the same key. The worker drains the queue into the ledger. Delivery is at least once and the ledger key makes the effect exactly once.
- The worker also runs melt-queue's sweep, every `PLATFORM_QUEUE_SWEEP_SECS` seconds (default 30). A usage task held by a worker that died goes back to the queue once its claim expires, and the redelivered event is recorded once. Each reset is written to melt-data's audit log first. That log sits in the app database for now, sealed with `audit.key` from the data directory (mode 0600). A separate audit database with an insert-only role is later work.
- A usage task that keeps failing ends as `dead` in `task_queue`. It is kept and never billed. The worker logs each one once, with its request ID and last error, so an operator can fix the cause and requeue it.
- The ledger answers per-tenant totals. Usage, credits, payments, and billing links are keyed by the real [tenant](architecture.md#tenants-and-git-ingress) ID, and each usage row also records the agent that caused it. Two agents in one tenant share one balance and one bill.
- Rows written before the tenant key, keyed by an agent ID, are moved to their agent's tenant by the background data moves in `superfield-platform moves run`, never by the seed. The moves are melt-data data moves: journaled in `data_moves`, batched by keyset, resumable, idempotent per batch, and run under a short-lived migration role. Until they finish, every read counts a row keyed by an agent ID as its agent's tenant's, so a balance is right before, during, and after the moves. The ledger's rows stay immutable: the only change a trigger allows is that re-keying.

## Collecting the advance

**Owner decision, 8 October 2026.** The $10 advance is extended up front, at acceptance. Collection is triggered by spend, not by date:

1. Platform checks the customer's balance when it admits each billable request, before work starts.
2. The request that takes spend past $10 completes and is billed. Spend may therefore end slightly above $10, for example $10.01.
3. Every later billable request, including a Dave reply, answers `402 Payment Required`. The response body is machine-readable: it names the amount owed and the billing page URL. The customer's agent routes the human to that page.
4. The billing page collects the amount owed plus any new prepaid balance the customer chooses, in one payment. For example, $10.01 owed plus a $5 balance is one payment of $15.01.
5. Once the payment settles, the advance is closed and later usage draws on the prepaid balance. When that balance is used up, the same `402` flow repeats.

Until the amount owed is paid, every billable service keeps answering `402`. Nothing else is decided yet for an advance that is never repaid.

The payment method is whatever the billing page's payment provider accepts. Choosing that provider is a separate decision.

**Owner decision, 9 October 2026: mock the payment provider.** Checkout runs against a mock payment provider behind a provider interface. The real provider is still to be chosen. The mock is the only implementation, and nothing outside it names a vendor. The mock is local and deterministic and uses no network. It opens a payment session for an amount and settles it when its confirmation step says so. It then delivers a signed settlement notice that Platform verifies, so a forged or tampered notice is refused. Each notice carries an idempotency key, so a replay is applied once.

**What exists now, 9 October 2026.** `src/payments.rs` builds pay as you go on the usage ledger.

- A tenant's balance is its settled payments minus its usage. Both are rows that never change. Admission, the `402`, and checkout look up the calling agent's tenant and work on that tenant's balance.
- Every billable request is admitted before work starts, while the balance plus the advance headroom is above zero. The advance is the next feature, so the headroom is zero today, and a new principal pays before its first billable request. The request that crosses zero completes and is billed. After it, every billable request answers `402` with `amount_owed` (minor units and currency) and `billing_url`. Services call this gate around their work. Dave's replies are the first billable service. Each reply is admitted before its model call. [Onboarding](onboarding.md#3-dave) section 3 has the details.
- The billing page is `/billing/<id>`. Its ID is random and holds no credential. The page and its checkout open only for the browser that holds the billing role for that principal, after it proves possession of its installation key (onboarding, [browser roles](onboarding.md#browser-roles)). A request with only the link, or from another principal's browser, is refused and shows no amount. `sf billing` turns a `402` body into one line the agent can hand its person. It takes one payment of the amount owed plus a chosen prepaid amount through the provider interface. The mock provider's page is `/mock-pay/<session>`, and settlement notices arrive at `POST /v1/payments/notify`.
- A settled payment is credited once. A replayed notice changes nothing, and a forged or altered one is refused. Admission resumes once the balance is above zero again.
- A payment is one amount, paid once. No table or request can hold a period, an interval, or a recurring charge.
- The mock's signing key and sessions live only in the worker process, so a restart forgets open mock sessions.
