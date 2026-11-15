# Usage billing

**Product rule, 30 September 2026:** Superfield Platform is 100% pay as you go. There are no subscriptions.

**Owner decision, 8 October 2026:** billing starts with a new user's first billable event, including Dave's first reply. Only a customer who passes the anti-Sybil threshold may get credit, and the credit is at most $10. Everyone else always pays as they go.

## Deferred-use credit of up to $10

Only a customer who passes the anti-Sybil threshold may be offered **up to $10 of usage credit to pay later**. The threshold exists to stop one actor from collecting many advances through many fake identities. This is a repayable advance against metered usage, not a free promotional credit. The agent must show the amount owed, how usage consumes the advance, and the later payment obligation to the customer before the customer accepts it. A customer below the threshold always pays as they go, from the first charge, and can use the same services.

The anti-Sybil score must be a versioned decision based on all three enrolled signals:

1. **Browser:** a stable browser installation public-key fingerprint and proof of possession.
2. **Development device:** a stable enrolled device public-key fingerprint and proof of possession, preferably held by CCSD when that integration is available.
3. **Agent harness:** an identified, supported harness installation with an integrity or provenance signal appropriate to its trust level.

Browser attributes such as user agent and screen size are not sufficient proof. The pairing URL alone never qualifies someone for credit or grants service access. Eligibility affects the payment path only; authorization and workload admission remain separate.

## Anti-Sybil policy, version 1

**Version `sybil-v1`, 10 October 2026.** The owner left the thresholds, renewal, and abuse controls open. This is the first version, derived from the rules above. Any change to a rule here is a new version. Each decision records the version that made it.

**Signals.** Platform scores the three signals after claim. Each signal passes or fails on its own.

1. **Browser.** It passes when the agent's current paired browser has proved possession of its installation key, through the browser-session proof ([browser roles](onboarding.md#browser-roles)). Its fingerprint is the SHA-256 of that key, which is the pairing address. A revoked address never passes.
2. **Development device.** It passes when a device key signs a fresh, single-use device challenge. The challenge is bound to the origin, the protocol version, and the agent. The device signs CCSD's domain followed by the challenge, as CCSD signs. Its fingerprint is the SHA-256 of the device key. The device key must not be an agent key. Rule derived: the threshold exists to stop one actor with many identities. Every identity comes with a new agent key. That key says nothing about the device. Only a key that stays with the device across identities can count.
3. **Agent harness.** It passes when the agent names a supported harness, an installation ID, and a version. The supported harnesses are `claude-cli`, `codex`, `agy`, and `opencode`, from the PRD's list of local agents. Its fingerprint is the SHA-256 of the harness name and installation ID. Its trust level is `reported`. No harness offers an integrity or provenance proof Platform can check yet. A later version raises this signal when one exists.

**Threshold.** Each passing signal scores one point. The threshold is three points. So every signal must pass. Rule derived: the decision must rest on all three enrolled signals.

**Abuse controls.**

- **One tenant per signal.** A signal that verifies is bound to the first tenant that presents it. The same signal from another tenant scores `reused` and no point. So a second identity that replays the same device or harness value is refused credit. A client that makes a fresh value for every identity is not stopped ("Forgery cost and the owner decision" below). A signal that did not verify binds nothing.
- **One advance per tenant, ever.** A tenant that has taken its advance gets no new decision.
- **Explicit acceptance.** The offer carries the amount, the currency, and the repayment terms (`advance-terms-v1`). The agent shows them to its person. Acceptance must send `"accept": true` and name the terms version in force. It may take any amount from 0.01 to 10.00 USD.
- **Only the latest decision counts.** Acceptance names the tenant's latest decision. That decision must pass, carry the version in force, and be less than one day old.
- **Rows never change.** Decisions, signal bindings, and advances are immutable rows.

**Renewal.** There is none. The advance is extended once, up front, at acceptance. The first settled payment that pays an amount owed after acceptance repays and closes it. Paying early closes it too. Later usage is pay as you go, drawing on the prepaid balance. Rule derived: once the payment settles, the advance is closed (see "Collecting the advance").

**Everyone else.** A decision below the threshold carries no offer. It carries the pay-as-you-go billing page instead. Without an advance the admission headroom is zero. So the first billable request answers `402` with that billing page before any work runs.

### Forgery cost and the owner decision

Decision, 14 November 2026 (feature `platform-anti-sybil-signals-scout`, review finding PLAT-N-7). **The three signals cost nothing to forge, and "refused credit" above holds only for a client that replays a value.** A script that makes fresh values for every identity passes all three signals for every identity. Trace: `POST /v1/billing/eligibility` (`src/edge.rs`, the `credit.decide` route) calls `credit::decide` (`src/credit.rs`), which scores `browser_signal`, `device_signal` and `harness_signal` and then calls `bind_and_record`. `bind_and_record` refuses only a fingerprint that another tenant already holds, and a fresh value is never held.

| Signal  | What a script supplies per identity                                                                                                         | Cost to forge                                                                                                                  | Where it is checked                   |
| ------- | ------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------- |
| Browser | A fresh P-256 key, paired and then proved through the browser-session routes                                                                | One key generation and about seven rate-limited open requests, with no human step                                              | `browser_signal` (`src/credit.rs`)    |
| Device  | A second fresh P-256 key that is not an agent key, signing one device challenge                                                             | One key generation and one signature. The server cannot see where the key is held                                              | `device_signal` (`src/credit.rs`)     |
| Harness | A supported harness name, any 16 to 128 character installation ID, and a version                                                            | A random string. The trust level is `reported` and no proof exists                                                             | `harness_signal` (`src/credit.rs`)    |

The only per-identity cost is the open-route rate limit. It is per peer address, 60 requests per minute by default (`PLATFORM_OPEN_ROUTE_RATE`, `src/quota.rs`). An identity needs about seven of those requests (pairing, claim challenge, claim, and the browser-session challenge and proof, plus the session pair). That is about eight identities a minute from one address, or about 12,000 a day. The limit is keyed by source, so more addresses raise it in proportion.

**Expected loss per day at the $10 advance.** The ceiling is the number of identities times $10, so one address could be offered about $120,000 of headroom a day. The loss is smaller than that, because it is what the advance's headroom lets a forged tenant spend before the first `402`, at the price in force, and Platform pays the model provider for that spend. It is zero today for a real customer, because no customer can pay (`platform-real-payment-provider`) and no price is in source. The loss starts when a real provider and a price exist and an unpaid advance stays unpaid (see "Open items"). From then it grows by up to $10 per forged identity, with no cap other than the rate limit.

**Defeat check.** Before this change no test failed when all three signals were forged, because both tests that name the rule replay one device key and one installation ID. `a_script_with_fresh_forged_signals_per_identity_is_eligible_every_time` (`src/credit.rs`) now forges fresh values per identity. It passes while the gap is open and holds a defeat run: the same script, replaying one device key and installation, is refused. It must be changed to expect a refusal when a verifiable signal lands.

**Owner decision.** Add a signal the server can verify, and extend no advance until it exists. The signal is a verified payment instrument held by the tenant, checked through the provider interface. Until it lands, no advance is offered to a real customer, which costs nothing today because nobody can pay. The harness attestation stays an open item, since no harness offers one. The scout records this as the decision that the finding's remedy and the plan already point to. It is reversible by the owner: a cap on the loss, or dropping the advance, are the other two options and need no code from this feature. The change is the plan feature `platform-advance-requires-verified-payment-instrument`. It waits on `platform-real-payment-provider`.


**Open items.** Each needs an owner decision or a later version:

- A harness integrity or provenance proof, to raise the harness signal above `reported`.
- Platform cannot see where a device key is held. The `sf` CLI keeps it in CCSD (see "The `sf` commands").
- What happens to an advance that is never repaid. Today the `402` simply stays.
- Whether a tenant with a second agent may present that agent's signals.

## Ledger and customer view

Every billable operation records a usage event with tenant, service, unit, quantity, price version, amount, and request/run ID. Each Dave reply is a billable operation; its usage event also records the model provider, model ID, and token counts. The ledger shows the advance granted, amount consumed, remaining advance, amount owed, prepaid balance, and subsequent pay-as-you-go charges. Retries cannot bill the same operation twice. The agent-visible billing API and any generated human billing surface must display these figures and the applicable repayment terms. No recurring subscription charge is created.

**What exists now, 9 October 2026.** The price catalog and the usage ledger are built in `src/billing.rs`. Their tables are part of Platform's master seed, which melt-data applies. No production price is in source: prices are an owner decision, and an operator loads them with `superfield-platform prices load <file>`.

- A price version holds one currency and a unit price for each service and unit, in integer minor units. The highest version is in force. Versions and prices never change in place, so a new price is a new version, and it applies to new usage only.
- A price is always per unit of metered usage. The catalog has no period, interval, or recurring field. The loader refuses unknown fields. A database check refuses a unit that names a period or a plan, such as `month`, `monthly`, `seat`, or `subscription`. A usage unit such as `gb-month` stays allowed.
- Each usage event carries the request or run ID as its idempotency key. A unique index and an insert that does nothing on conflict record it once, even under concurrent retries. A replay returns the original entry. The amount is computed once, at recording, and stored with its price version. Ledger rows never change.
- Billable services put usage events on melt-queue under the same key. The worker drains the queue into the ledger. Delivery is at least once and the ledger key makes the effect exactly once.
- The worker also runs melt-queue's sweep, every `PLATFORM_QUEUE_SWEEP_SECS` seconds (default 30). A usage task held by a worker that died goes back to the queue once its claim expires, and the redelivered event is recorded once. Each reset is written to melt-data's audit log first. That log sits in the app database for now, sealed with `audit.key` from the data directory (mode 0600). A separate audit database with an insert-only role is later work.
- A service request bills only when its succeeded result is published. A request canceled before its result was recorded is never billed, even when its executor reports the run finished ([Request cancellation](architecture.md#request-cancellation)).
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

The payment method is whatever the billing page's payment provider accepts. The real vendor is an optional adapter the owner chooses at any time (owner decision, 15 November 2026, "Optional external items" in the engineering strategy). It never gates a feature. The payment methods and the hosted checkout choice are recorded here when the vendor is chosen, and not before.

**Owner decision, 9 October 2026: mock the payment provider.** Checkout runs against a mock payment provider behind a provider interface. The real provider is not chosen: `platform-payment-provider-decision` is wontfix, and no customer could pay then. The mock is the shipped default (a configured provider is described below), and nothing outside an adapter names a vendor. The mock is local and deterministic and uses no network. It opens a payment session for an amount and settles it when its confirmation step says so. It then delivers a signed settlement notice that Platform verifies, so a forged or tampered notice is refused. Each notice carries an idempotency key, so a replay is applied once.

**What exists now, 9 October 2026.** `src/payments.rs` builds pay as you go on the usage ledger.

- A tenant's balance is its settled payments minus its usage. Both are rows that never change. Admission, the `402`, and checkout look up the calling agent's tenant and work on that tenant's balance.
- Every billable request is admitted before work starts, while the balance plus the advance headroom, less the open admission reservations, is above zero. The headroom is an accepted advance while it is open, and zero otherwise. So a principal without an advance pays before its first billable request. The request that crosses zero completes and is billed. After it, every billable request answers `402` with `amount_owed` (minor units and currency) and `billing_url`. Services call this gate around their work. Dave's replies are the first billable service. Each reply is admitted before its model call. [Onboarding](onboarding.md#3-dave) section 3 has the details.
- **The bound on overdraft, 12 November 2026.** Admission reserves each admitted request's estimated cost: one unit at the price in force. The balance check and the reservation run in one transaction under a per-tenant lock. So parallel requests are admitted one after another, and each sees what the ones before it hold. A tenant's spend therefore passes its balance plus its headroom by less than the estimated cost of one request. With a one-cent balance and a price of one cent or more, one request runs and every parallel one answers `402`. The bound holds for the estimate. A service that records more than one unit for one request could go past it by the difference. None does: usage comes only from the dispatcher's completion, which records one unit once per request. The caller usage route that could post more is gone (`platform-remove-caller-as-executor-routes`, 13 November 2026). Rule derived: the request that crosses zero completes (owner decision, 8 October 2026), and the review finding that parallel replies all passed on one cent.
- A reservation ends once. A request's reservation is settled in the transaction that records its usage, and released in the transaction that ends it unbilled: a failed run, a cancel, or an unpriced completion. A Dave reply's reservation is settled with the reply's turn, and released when the reply fails. A database trigger refuses any change to a reservation that already ended. After a crash, the dispatcher's sweep and every admission end the reservations whose work is over. A request's reservation ends when the request leaves the queued, running, and cancel states. A Dave reply holds a lease of 15 minutes, longer than the longest model call.
- A billable request with no price in force is refused with `503 service_not_priced`, naming the service and the unit, before anything is written. This holds for every service, Dave's replies included, and with no price version loaded at all. Nothing runs unbilled.
- The billing page is `/billing/<id>`. Its ID is random and holds no credential. The page and its checkout open only for the browser that holds the billing role for that principal, after it proves possession of its installation key (onboarding, [browser roles](onboarding.md#browser-roles)). A request with only the link, or from another principal's browser, is refused and shows no amount. `sf billing` turns a `402` body into one line the agent can hand its person. It takes one payment of the amount owed plus a chosen prepaid amount through the provider interface. The mock provider's page is `/mock-pay/<session>`, and settlement notices arrive at `POST /v1/payments/notify`.
- A settled payment is credited once. A replayed notice changes nothing, and a forged or altered one is refused. Admission resumes once the balance is above zero again.
- A payment is one amount, paid once. No table or request can hold a period, an interval, or a recurring charge.
- The mock's signing key and sessions live only in the worker process, so a restart forgets open mock sessions.

**Provider-neutral settlement, 14 November 2026.** Owner direction: specific providers are irrelevant to progress and must be swappable at any point. Settlement is built so that no provider is named and none is chosen. The owner's choice and the vendor adapter stay in `platform-real-payment-provider`.

- **One seam.** `PaymentProvider` (`src/payments.rs`) is the only thing a vendor touches. The adapter opens a session and supplies the authenticity check: `verify_settlement` answers a settlement (session, amount, currency, the provider's settlement key, and the time it issued the notice) only for a notice it has verified, and refuses any other with `Forged`. The settlement key is the idempotency key. The advance needs no field of its own: a tenant has one advance, and it closes when the payment that paid an amount owed after acceptance is credited (`credit.rs`, `closing_payment`). So the payment Platform opened is the reference to it.
- **Everything else is the same for every provider.** `apply_settlement` checks the session is one this provider opened, the amount and currency match the payment, and the notice is not older than 24 hours (`Expired`) nor dated more than five minutes ahead (`Forged`). It then credits once. Two unique indexes on `balance_credits`, one on the payment and one on the settlement key, make a replay and a concurrent duplicate credit nothing. A replay answers the original credit as `replayed` with a success status, so a provider that retries delivery stops. A key already used for another payment answers `409`.
- **Named refusals.** `Forged` and `Expired` answer `401`, an unknown session `404`, and a wrong amount or currency `409`. None credits anything.
- **Proof it is swappable.** The settlement tests are written once over a provider trait object and run against the mock and against a second test provider with a different notice format and authenticity check. A notice from one provider never settles a session another provider opened. The defeat run drops the two unique indexes and shows a replay then credits twice.
- **Adapters.** `no_vendor_is_named_outside_an_adapter` scans every source file and this document. A file named `payment_adapter_<name>.rs` under `src/` is the one place a vendor may be named. None exists yet.
- **Not decided here.** Which provider, how its notices are signed, and its delivery retry window. The 24-hour window is a default that the adapter's feature may revise with the owner.

**A configured provider, 15 November 2026** (`platform-real-payment-provider`, `src/payment_http.rs`). The provider is configuration behind `PaymentProvider`, and Platform reaches it through its own thin HTTP client.

- **Configuration.** `PLATFORM_PAYMENT_PROVIDER_URL` (the endpoint, `http` or `https`), `PLATFORM_PAYMENT_PROVIDER_NAME` (the name its notices carry, never `mock`), `PLATFORM_PAYMENT_NOTICE_KEY` (its public key, an uncompressed SEC1 P-256 point in base64url) and optionally `PLATFORM_PAYMENT_PROVIDER_TIMEOUT_SECS` (default 10). With the URL unset the worker uses the mock. With the URL set and anything else missing or malformed the worker refuses to start. It never falls back to the mock. Changing the provider is a change of these values and a restart.
- **The contract.** Platform calls `POST <endpoint>/sessions` with `{"payment_id", "amount_minor", "currency"}` and expects `{"session_id", "pay_url"}`. The provider delivers `base64url(payload).base64url(signature)` to `POST /v1/payments/notify`, signed ECDSA P-256 in the low-S form, with a JSON payload of `provider`, `session_id`, `amount_minor`, `currency`, `settlement_id` and `issued_at`. The module comment holds the same text. A session that cannot be opened (the provider is down, answers an error, or answers something malformed) records no payment and the checkout fails.
- **Buy versus build.** The client is Platform's own thin layer over `ureq` and `serde_json`, which Platform already links, and over `p256` for the signature. No vendor SDK is linked, because an SDK changes on the vendor's strategy ("Buy versus build" step 4 in the engineering strategy). The one outbound call is "open a session" and the one check is a signature, so no bought library does work worth its coupling. A vendor whose notice format differs writes its own `PaymentProvider` in a `payment_adapter_<name>.rs` file and replaces this client.
- **Proof, and what it does not prove.** The tests start a fixture provider (`payment_http::fixture`): an HTTP server on loopback that opens sessions and signs its own notices. The provider-neutral settlement suite runs against it beside the mock and the second test provider. A settled payment credits the prepaid balance once, closes the advance in the advance journey (`credit.rs`), and a forged, tampered, expired, stray, mismatched or replayed notice credits nothing. The defeat runs sign with another key and replay a notice. This is the fixture tier. It does not prove a real vendor's sandbox settlement, the vendor's real notice format, its payment methods, its hosted checkout page, or the delivery of a notice over the public internet to `/v1/payments/notify`. That evidence belongs to the optional feature `platform-payment-vendor-adapter-optional`, which nothing depends on.

**What exists now, 10 October 2026.** `src/credit.rs` builds the anti-Sybil decision and the advance on the ledger and on checkout. Each route needs an agent session.

- `POST /v1/billing/eligibility/challenges` with `{"public_key"}` issues a device challenge.
- `POST /v1/billing/eligibility` with `{"device": {"challenge_id", "public_key", "signature"}, "harness": {"name", "installation_id", "version"}}` scores the signals. A part left out makes that signal missing. The answer names the version, the score, the threshold, and each signal's status: `pass`, `missing`, `invalid`, or `reused`. A passing decision carries the offer and its terms. Any other decision carries the pay-as-you-go `billing_url`.
- `POST /v1/billing/advance` with `{"decision_id", "accept": true, "amount_minor", "terms_version"}` takes the advance. A replay changes nothing. A decision below the threshold answers `403`.
- `GET /v1/billing/ledger` shows the advance (`none`, `open`, or `closed`, with granted, used, and remaining amounts), the amount owed, the prepaid balance, and the latest decision.
- The browser signal is recorded when a paired browser proves possession of its key.

**The `sf` commands, 13 October 2026.** `sf` reaches the three routes above.

- `sf eligibility` has CCSD create a development-device key once. It is a second CCSD key, never the agent key, and its ID stays in the state file across re-pairings. `sf` signs the device challenge with it, sends the harness from `--harness-name`, `--harness-installation`, and `--harness-version` (or `SF_HARNESS_NAME`, `SF_HARNESS_INSTALLATION_ID`, `SF_HARNESS_VERSION`), and prints the signals. An eligible decision prints the offer and every term, and says that nothing is accepted. Any other decision prints the pay-as-you-go billing page for the person to open in the paired browser.
- `sf accept-advance [--amount USD]` is the only command that sends `"accept": true`. It uses the decision and the terms version that `sf eligibility` last showed. With no offer on file it refuses. The amount is 0.01 up to the offer, and defaults to the whole offer.
- The end-to-end test `tests/sf_eligibility.rs` runs real `sf`, `ccsd`, and Postgres to an accepted advance. Its defeat run signs the device challenge with the agent key and shows the device signal fails.
- Evidence is advisory. The tests run under the developer's own uid.
