# Harness-first testing design for CCSD

**Status:** first draft, 28 September 2026, extended 2 October 2026 with the counterexamples required by the adversarial review's High findings. Harnesses, fixtures, adapters, and product capabilities described here do not exist yet. This design makes test harness construction the first engineering milestone. It extends the [PRD](prd.md) with concrete application, CI, operator, and vault-shard scenarios; it does not claim that specification tests have passed.

**Process-level evidence, 15 November 2026 (`ccsd-m5-shard-access-enrollment-tests`, tier "local two-process", advisory, ONE UID):** D-01, D-02, D-04 and D-08 run in `ccsd/crates/core/tests/shard_access_enrollment_process.rs` on two live shards with the real `ccsd` and `ccsd-seal-service` binaries (the team approval case also uses `ccsd-ctl` and `ccsd-approver`). Every case ends by scanning all refusals, logs, journals and files for the synthetic secrets. D-02's record states that two shards on one host pass process isolation and are INADEQUATE for host containment: a reader of both directories recovers both shards' secrets. The D-04 defeat run gives the clone a copy of the original seal identity and the clone wrongly unseals. Not proven: a second UID (none is usable without root on this host), two hosts, a hardware seal, a host root, the real shipper and sink binaries in this test. The expired enrollment token is tested too (`ccsd-m5-enrollment-token-expiry`, ADR 0019): refused as `EnrollmentTokenExpired` with an injected clock, nothing in the output, and a defeat run that accepts it.

**Process-level evidence, 15 November 2026 (`ccsd-m5-shard-recovery-tests`, tier "local two-process", advisory, ONE UID):** D-05 and D-09 run in `ccsd/crates/core/tests/shard_recovery_process.rs` on two live shards (real `ccsd` and `ccsd-seal-service`, plus `ccsd-ctl` and `ccsd-approver`). This host has no second user without root (no `newuidmap`, user namespaces refused), so every process runs as one UID and the shards are separated by process, directory and seal identity only. D-05: a daemon killed (SIGKILL) during provisioning comes back as the same store and a second `--create-store` and a second writer are refused. A second vault init is refused and the seal registry is byte-identical. A killed seal service returns with the enrollment intact. A host replaced by a library restore into incarnation 2 with fencing starts held fenced (refusal code 130 for grant and policy), item 1 revokes the old identity at the real service, the old host's store then does not start, and only the expiry wait and `fence activate` resume serving. D-09: with the seal service down the shard refuses to start even with a copy of the KEK planted in its own directory, and recovers when the service returns. A flipped or truncated vault, journal or latch fails closed (`Tampered`, `Corrupt`, unreadable, or a standing denial). Below-quorum team bundles are refused on one shard while the other executes. A sink that stops receipting denies new grants on that shard only after the 60 second deadline (code 22), and a receipt lifts it. In every case the other shard keeps its process and its value, and no shard has a local KEK. The defeat run starts `ccsd --test-defeat-seal-fallback` (test-only cargo feature) with the planted key and the shard wrongly starts and serves with its backend down. Not proven: a second UID, two hosts, a hardware seal, a host root, a partitioned host A (D-11), the 65536-record audit bound (the deadline path is the one driven), the real shipper and sink binaries in this test, and the restore as a wire call (a library call). Gap found: the seal service accepts a second instance identity for the same store and incarnation (plan feature `ccsd-m5-seal-service-duplicate-enrollment`).

**Process-level evidence, 12 December 2026 (`ccsd-accept-loop-survives-transient-errors`, tier "local", advisory, ONE UID):** `ccsd/crates/core/tests/accept_backoff_process.rs` (`accept_backoff_process`) starts the real `ccsd` on a new store, lowers its soft `RLIMIT_NOFILE` with prlimit(2) to its open descriptor count plus 4, and holds client connections open until its log shows `accept failed: EMFILE`. It proves that ccsd stays alive through the exhaustion, that its accept log stays at no more than 4 lines over 3 s of held exhaustion (one line a second at most), and that a fresh connection gets a `Pong` within 5 s once the held connections close. The classifier and the backoff that `Daemon::run` and `PgBroker::run` share are unit tested in `ccsd/crates/core/src/accept.rs` (`cargo test -p ccsd-core --lib accept`): EMFILE, ENFILE, ENOBUFS, ENOMEM, ECONNABORTED, ECONNRESET, EPROTO, EPERM and EINTR are transient, EBADF, EINVAL, ENOTSOCK and EOPNOTSUPP are fatal, and the wait runs 10, 20, 40 ms up to 1 s and back to 10 ms after an accepted connection. Defeat runs: `accept().await?` put back in `Daemon::run` makes ccsd exit with `ccsd: accept failed`, and EMFILE classed as fatal fails the unit test and the process test. The process test passed 10 of 10 runs in the CI image by hand on 12 December 2026. Not proven: the broker loop under a real EMFILE (it shares the helper and the unit test only), ENFILE and the other transient errors in a live process, and a second UID.

**Unit-level evidence, 25 October 2026 (`ccsd-runtime-secret-custody`):** the library tests in `ccsd/crates/core/src/{seal,vault,custody_tests}.rs` cover the vault slice of suite D and of the AR-03 and AR-05 counterexamples at unit level: ciphertext bit flips, rollback, foreign vault, restore with a stale backup, and a new incarnation that old wrapped keys do not open. They run against synthetic provider roots on a developer host. They are not the M0 harness, the two-VM shard topology or any of the D-01 to D-10 cases, and they prove no suite.

## 1. Objective and starting decision

Build an executable environment in which a small application, a CI job, and a developer can accomplish real credentialed work without receiving unnecessary authority. Demonstrate what happens when each consumer is malicious, a credential leaks, a host is compromised, or a service fails. Start with this environment before the daemon implementation so product development has observable acceptance targets.

Use one scenario runner and reusable fixtures, with five suites:

| Suite | User workflow | Independent success observation |
|---|---|---|
| A — Applications | Database access, third-party API calls, transaction signing | A database row/result, authenticated API receipt, or transaction accepted by a local chain |
| B — CI | Reviewed tests use paid APIs without publishing reusable credentials | Allowed job gets bounded service access; an untrusted job and an external attacker cannot reuse its authority |
| C — Developer operations | SSH access and infrastructure/account provisioning | Authorized command/resource creation succeeds only on the approved target and scope |
| D — Deployment and shards | Provision CCSD across hosts/containers with independent vaults | A workload accesses only its assigned shard; compromise/recovery of one shard does not unlock another |
| E — Agent harness | An isolated agent runs arbitrary bash/tools without learning the provider key | Useful operation succeeds; agent-visible state, transcript/model traffic and unauthorized destinations receive no real credential |

All five suites begin with local services, fabricated identities, and valueless credentials. Real provider and hardware conformance runs are separate, explicit release evidence. The local harness must not need paid services, real funds, or production keys.

### Integrated product and generality requirement

CCSD owns the complete credential workflow: vault storage and sealing, policy and approvals, credential issuance, protocol brokerage, execution integration, audit, revocation, and shard provisioning. These are components of one installed and operated CCSD product. Operators must not assemble Hermes, iron-proxy, Bitwarden, or another external credential-management product to obtain that workflow. Internal process isolation remains necessary; one seamless product does not mean one privileged process.

Hermes is limited prior art for one integration pattern, not the intended ceiling of CCSD's provider or workflow coverage. The product target is a general credential-management substrate for applications, CI, operators, and agents. Protocol adapters implement HTTP authentication, database sessions, SSH authentication, and typed signing through common identity, authorization, lease/operation, audit, and lifecycle contracts. Provider adapters handle issuer-specific semantics behind those contracts. Users should not need a different vault or policy system for each adapter.

The example providers and fixtures are initial conformance targets, not a hardcoded provider allowlist. Generality means a documented extension contract and demonstrated interoperability across protocols; it cannot mean hiding a password from arbitrary code that must itself consume it. Where necessary, CCSD supplies a brokered operation instead of releasing a key. Unsupported capabilities fail explicitly until an adapter implements them.

Add these cross-suite acceptance cases:

- **G-01 — Self-contained credential management:** install CCSD into a clean test environment with no iron-proxy, Bitwarden, external vault, or separate credential broker. Complete representative A–E flows using CCSD components and local service fixtures. No external management service may be silently contacted.
- **G-02 — Provider extensibility:** add a second fixture provider with different authentication/expiry behavior through the adapter contract. The second fixture is the static-key-only paid provider of [ADR 0008](adr/0008-brokered-static-credentials.md) (AR-02), so generality is tested on a provider without derivatives. Core authorization, audit and shard rules remain shared; adding an adapter must not require provider-specific exceptions in core's security invariants. Each adapter also passes the validated-request cases of [ADR 0009](adr/0009-proxy-request-contract.md) (AR-04).
- **G-03 — Protocol breadth:** exercise HTTP, database, SSH and signing paths through the same administrative identity/policy/audit model. A successful HTTP proxy test alone does not establish the general product target.
- **G-04 — Consistent lifecycle:** provision, inspect, revoke or reconcile, rotate and diagnose through CCSD's own interface. Adapters must report unsupported upstream actions explicitly rather than requiring users to operate a second credential manager.

M0 defines all G cases and their fixtures. M2 proves G-01/G-02 for its supported HTTP slice; the general cross-protocol claim requires G-03/G-04 across the implemented A–E paths. Ordinary cryptographic/protocol libraries are compatible with an integrated product. Target databases, APIs and optional operator sealing/identity/audit infrastructure remain legitimate dependencies; a separate credential-management product is not a required dependency.

## 2. What the tests must distinguish

Moving a password out of an environment variable does not make it unavailable to the process that ultimately consumes it. Environment variables also remain suitable for non-secret configuration such as a socket path or proxy address. We distinguish:

1. **Brokered use:** an HTTP proxy or purpose-specific broker holds the credential; the application receives only results. A malicious application can still exercise allowed operations.
2. **Credential delivery:** a database client or SSH tool receives a scoped derivative through a protected file descriptor, transient file, or agent. The process may be able to copy or misuse that authority. Record `weak_path=true` when a credential is delivered to the process.
3. **Operation signing:** a typed signing interface authorizes and signs exact transaction bytes without exporting the root key. A signature itself can convey lasting authority; it is not an automatically revocable lease.

The harness verifies the claimed boundary for each path, not a universal “the application can never see a secret” claim. It also separates local revocation, upstream credential invalidation, termination of existing connections, and reversal of completed operations. These are different assertions.

PostgreSQL explicitly discourages `PGPASSWORD` because some systems expose process environments; its password-file alternative still gives the consuming client password access. See [libpq environment variables](https://www.postgresql.org/docs/current/libpq-envars.htm).

## 3. Harness structure

```mermaid
flowchart LR
    Runner[Scenario runner and lifecycle controller] --> SUT[CCSD processes under test]
    Runner --> Clients[Benign and malicious consumer programs]
    Runner --> Fixtures[DB / API / SSH / chain / issuer fixtures]
    Clients --> SUT
    SUT --> Fixtures
    Fixtures --> Observer[Independent result and authorization observer]
    SUT --> Audit[Exported audit records]
    Observer --> Report[Evidence report]
    Audit --> Report
```

### 3.1 Components

- **Runner:** creates isolated run directories, identities, networks, processes and fixtures; applies a declarative scenario; waits for readiness; injects failures; gathers assertions; tears down resources. It uses bounded deadlines and event barriers instead of arbitrary sleeps.
- **Product driver:** invokes the real public CLI/protocol to provision, import, authorize, revoke, inspect, and stop CCSD. No private Rust function shortcuts for acceptance assertions. Proposed verbs are a harness interface, not a committed CLI syntax.
- **Consumers:** tiny programs with honest and adversarial modes. Examples: PostgreSQL reader/writer, HTTP API client, transaction requester, SSH client, infrastructure provisioner, and simulated CI step. Keep them independently understandable and usable outside CCSD.
- **Service fixtures:** a real local PostgreSQL server, local HTTPS service and token issuer, OpenSSH server/CA fixture, local EVM chain, OIDC issuer fixture, and infrastructure API emulator. Fake providers expose controllable TTL, scope, revocation delay, errors, and billing units; they never masquerade as provider conformance.
- **Observer:** runs outside the consumer's UID/container. Records authenticated service actions, result state, attempted egress, and exposure probes. Its control socket and privileged credentials are not reachable by consumers or CCSD guards.
- **Fault controller:** kills processes, interrupts network paths, fills a bounded disk, corrupts copied state, drops acknowledgements, and restarts components at named lifecycle barriers. Test-only controls must be absent from release builds and inaccessible to consumers.
- **Evidence reporter:** evaluates assertions against both service observations and CCSD's exported audit, records limitations, and produces machine-readable results plus a human summary.

Use Rust for the runner/driver to fit the workspace, with protocol-independent fixture clients where convenient. Proposed layout is `tests/harness/`, `tests/scenarios/{applications,ci,devops,shards,agents}/`, and `tests/fixtures/`; no directories or APIs are being implemented by this draft. Pin fixture versions/image digests when M0 is built.

### 3.2 Execution levels

| Level | Environment | What it can establish |
|---|---|---|
| L0 | Local processes and deterministic fixtures | Scenario lifecycle, contract vectors, observer correctness, fake-provider behavior |
| L1 | Linux runner with actual UID/network/mount/PID isolation | Real CCSD flows, process boundary and egress tests, local service interoperability |
| L2 | At least two independent Linux VMs, including container workloads | Host compromise containment across shards, provisioning and restore, remote identity |
| L3 | Dedicated provider sandbox accounts and qualified hardware | Actual provider TTL/revocation, cloud permissions, hardware key custody, retention behavior |

Containers on one kernel do not prove containment from host root. L2 must use independent host trust domains; its test controller/hypervisor remains trusted. A local fake seal backend proves interface behavior, not TPM/KMS/Enclave resistance.

The two-host suite of 11 December 2026 (`crates/core/tests/two_host_process.rs`, feature `ccsd-m5-two-host-evidence-optional`) runs at the tier `two-container-local`: two containers with their own network namespace, address, disk and identity on one kernel. Its evidence check names the tier from the hosts' `boot_id`, and it reports `two-vm-local` only for two kernels. It is not L2. The PKCS#11 seal it qualifies runs on a software token (`pkcs11-software-token`), which proves the interface, not hardware resistance. The remote seal suite of 12 December 2026 (`crates/core/tests/remote_seal_ssh_process.rs`, feature `ccsd-operator-seal-remote-over-ssh`) runs on the same harness at the tier `two-container-local` over ssh: core and the seal service are joined only by a real OpenSSH `-R` forward, and its relay twin `remote_seal_relay_process.rs` runs in CI.

### 3.3 Result semantics and making the harness first

An initial deliberately unsafe specimen uses synthetic secrets in environment variables; exposure probes must find those known leaks. A second deliberately overpermissive specimen grants the wrong principal access; service-side authorization assertions must catch it. These are harness self-tests, never proposed CCSD implementations.

Once the driver invokes real CCSD, missing functionality reports `unsupported`, not pass. Other results are `pass`, `fail`, and `infrastructure_error`. A required unsupported case blocks its product milestone. Any accepted expected failure must name the unmet contract and milestone, and cannot count toward coverage or a passing product acceptance suite. Keep a separate “harness self-validation” result so CI does not confuse a working runner with a secure product.

Prefer black-box fault injection. For crash windows impossible to reproduce reliably through external controls, allow isolated test-build barriers after journal commit/before credential release, with a separate release-build smoke run. Assertions still inspect public results and durable recovery behavior rather than the internal code path.

## 4. Scenario contract and evidence

Each scenario declares ID, PRD requirement, level, identity/topology, shard and secret tier, requested operation, provider behavior, attack/fault, expected service outcome, expected local denial/revocation, expected audit, deadline, and teardown. A proposed example:

```yaml
id: A-API-02
requirements: [P1, P2, P3, P4]
level: L1
shard: app-sandbox
consumer: malicious-http-client
credential: {tier: 1, provider: local-token-issuer}
policy: {destination: api.fixture, action: read, local_ttl_seconds: 5}
steps:
  - execute: allowed_read
  - attempt: redirect_to_attacker
  - revoke: current_lease
  - attempt: allowed_read
expect:
  service: {allowed_reads: 1, attacker_requests: 0}
  managed_use_after_revoke: denied
  root_exposure: absent
  audit: [grant, use_intent, revoke, denied]
```

The runner resolves credential references internally; scenario files never contain real values. This example is not product configuration or a finalized audit event registry.

A report contains scenario/version, product commit/build profile, fixture digests, platform/kernel capability report, test seed, policy digest, shard IDs, ordered non-secret observations, assertion outcomes, actual local/provider expiration, cleanup result, and evidence references. Audit failure is itself a test result; the observer cannot trust an audit success record as proof that the upstream action occurred.

For deny tests, prove both the expected denial and absence of the forbidden service effect. Use an observer event barrier after the attempt, bounded network timeouts, and service counters; do not infer “no effect” from an empty log immediately after sending a request. Reconcile action count and idempotency IDs in retries/crashes.

### Exposure probes

Use unique high-entropy canaries for fake roots, derivatives, shares, and signing keys. Probe child argv/env, readable `/proc` views, inherited descriptors, workspace files, debug output, crash artifacts, CI artifacts/caches, and controlled egress destinations. Check raw and agreed encoded forms. A root observer may inspect more than an attacker can: label observer findings and attacker-accessible findings separately.

Only synthetic credentials may be intentionally dumped, exfiltrated, or persisted as attack evidence. Reports use credential IDs and assertion locations, never raw values. Real-provider runs suppress raw headers/bodies and cannot upload memory dumps. Artifact scanning is defense in depth; it does not prove that malicious code cannot encode or misuse a credential.

## 5. Suite A — Application credential use

### A1. Database credentials

Fixture: a real PostgreSQL instance with a protected table and two tenant databases/roles. A small application normally taking `PGPASSWORD` has an unsafe baseline and a CCSD-supported mode. Test first a scoped, per-run database role delivered through a client-compatible protected transient passfile or descriptor mechanism. Merely supplying `PGPASSFILE` is not secret exposure by itself; the path is configuration and the file contents are sensitive.

A trusted database adapter has narrowly scoped role-creation authority. It creates a unique login with only the target schema/table rights, records its expiration, and tracks connections. A purpose-built database broker that keeps passwords out of the client is a later alternative with a larger trusted parsing surface, not something an HTTP proxy provides automatically.

| ID | Operation/attack | Acceptance observation |
|---|---|---|
| A-DB-01 | Read/write the allowed fixture table | Correct result; no admin/root password in consumer inputs; only scoped credential delivered; audit marks fallback |
| A-DB-02 | Read another tenant, become admin, create roles | Database denies independently of CCSD audit; protected tenant state unchanged |
| A-DB-03 | Malicious client copies its own derivative | Test records this as expected fallback exposure; copied credential cannot exceed its DB role or outlive actual upstream validity for new authentication |
| A-DB-04 | Lease expiry/revoke with a connection pool alive | New managed connections stop; adapter explicitly disables the login and terminates tracked sessions if that capability is promised; missing session termination reports residual access |
| A-DB-05 | Child crash, DB outage, revoke failure | Local authority revoked; transient delivery file removed; remote cleanup retried/reported; no false “all sessions revoked” result |

**A consumer's tests through the broker.** An app built on Melt tests its database access through the real Postgres broker (ADR 0013) with `melt_test::ccsd::BrokeredPg`, behind melt-test's test-only `ccsd-broker` feature, turned on in a dev-dependency only (`melt/docs/design/pg.md`, Testing through the broker). It runs this crate's core behind the real daemon socket in the test process, with the role's random password in the vault, and the real `PgBroker` asking it over the wire on a runtime of its own. It renews the session every 21 seconds, so a test may outlive the 60-second window. It returns the broker's socket directory and number, the role and the database, never the password. Its own test (`melt/crates/melt-test/tests/brokered_pg.rs`) holds a connection past the window and finds no password in the settings, the environment or the store, and its defeat runs show access ends at the bound without renewal and that a connection from another UID is refused. melt-pg, melt-cli and Platform build their broker tests on it, so a change to the broker's or the daemon's behaviour reaches every consumer through one harness.

Database authentication expiry must not be assumed to terminate existing sessions or transactions. The harness runs a long query and an idle pooled session through revocation and records when access actually stops. Define provider-specific session termination behavior before marking this adapter supported.

### A2. Third-party API access

Fixture: local HTTPS API with two tenants, separate read/admin endpoints, token scopes, and a billable request counter. The small application uses an opt-in proxy and receives no provider key. First exercise Tier 1 expiring tokens; separately exercise a static Tier 0 sandbox key and report its non-expiring exposure if stolen from the guard.

- **A-API-01:** authorized request produces the expected service result and a durable use-intent before forwarding; child-visible surfaces contain neither root nor injected key.
- **A-API-02:** cross-origin redirects, alternate host/base URL, DNS rebinding, metadata addresses, IPv6/UDP/direct sockets and header overrides cannot redirect authenticated traffic outside policy.
- **A-API-03:** wrong tenant/method/resource and concurrent requests over configured rate budgets are refused; the fixture's own permission checks remain effective.
- **A-API-04:** copied derivative remains usable only according to upstream scope/expiry/revocation, even when local lease is shorter. Report that residual honestly.
- **A-API-05:** credential echoed by a deliberately hostile upstream is observed as a leak possibility, not hidden by output redaction. Keep fixtures synthetic; scoped authority and monitoring bound the outcome.
- **A-API-06 (AR-02):** a synthetic paid provider that supports only a static key works under a documented production `brokered-static` policy; the agent sandbox, transcript and model traffic contain no key; a local revoke stops the next brokered use; a copied key stays usable at the fixture until rotation and the report says so; a guard-side delivery of the static key is denied in production mode; compromising the static-key broker in the harness exposes exactly the sessions' keys.
- **A-API-07 (AR-04):** raw-wire clients send conflicting `Host`/SNI/tunnel authority, duplicate `content-length`, `content-length` with `transfer-encoding`, duplicate or client-supplied authentication fields, encoded path separators and dot segments, obsolete line folding, `Upgrade`, oversized bodies, JSON-RPC batches and forbidden body-selected operations. The observer must see exactly the authorized semantic operation or no request, alongside a permitted success path in the same run.

### A3. Blockchain transaction signing

Fixture: a local EVM development chain with valueless accounts and no external RPC access. A small application requests a typed native-value transfer; it never receives a private key. First draft supports one transaction format and forbids arbitrary calldata, contract creation, generic `sign(bytes)`, and signing arbitrary hashes. Broader chain support requires a separately reviewed adapter.

A trusted transaction-policy component validates the chain/network ID, source key/shard, destination, amount, nonce, fee bounds, and encoded transaction bytes. It passes a typed request to core; core must enforce the signed policy binding to the exact transaction before its private-key operation. This is a new narrow signing operation, not reuse of the existing generic provider authentication API. Design its exact encoding, nonce reservation and concurrency contract before enabling it.

For Tier 2, quorum approval binds those bytes and all operation fields. Development harness keys may exercise the same formatting with clearly labeled software approvals; that is not evidence of hardware or Tier 2 isolation.

| ID | Operation/attack | Acceptance observation |
|---|---|---|
| A-SIGN-01 | Sign and submit one allowed local transfer | Independent node accepts the signature; expected sender/recipient balances and nonce change; private key absent from consumer inputs |
| A-SIGN-02 | Change amount, recipient, chain ID, fees, calldata or nonce after approval | Denied or cryptographically invalid for the changed bytes; no unintended ledger change |
| A-SIGN-03 | Replay same request; concurrent requests for same nonce | Durable operation state prevents a new unauthorized signature; retries reconcile the original transaction; no double transfer |
| A-SIGN-04 | Request other shard's key, raw key export, or generic signing | Denied; no signer activity for the forbidden key |
| A-SIGN-05 | Crash after signing/broadcast before acknowledgement | Report signed/broadcast/confirmed/unknown separately; reconcile by transaction hash before retrying; no promise of automatic rollback |

A signed transaction may remain valid after local lease expiry; neither CCSD revocation nor approval expiry erases an already released signature. Treat signed transaction artifacts as sensitive executable authority. Approval expiry constrains when to sign, not an on-chain expiration unless the selected transaction protocol actually enforces one. Local tests use a real node and independent signature/transaction parsing, not the product's signing routine as its own oracle. See [Ethereum transactions](https://ethereum.org/developers/docs/transactions) and [Geth development mode](https://geth.ethereum.org/docs/developers/dapp-developer/dev-mode).

## 6. Suite B — CI and paid APIs

### Trust and placement

Two lanes are required. Untrusted pull requests run local fixtures only. A protected integration lane executes reviewed workflow/code at an explicitly selected immutable commit with a dedicated provider account/project. Giving arbitrary PR code paid authority through a proxy still permits billable abuse without stealing a key; hiding credentials alone does not solve this case.

Keep the paid-service shard on a separate trusted host. An ephemeral runner contains only a job-bound client/guard, never the shard's KEK, root provider key, cloud metadata identity, or vault disk. A container on an attacker-controlled runner host is not a safe place for the core. GitHub OIDC is a proposed identity-gateway adapter: verify issuer signature and key rotation, exact audience, expiration, repository identity, permitted workflow/ref/environment and run binding. Derive identity from verified claims, not caller-supplied environment variables. Available claim details require a provider-specific schema and conformance test; a local JWT fixture alone does not prove GitHub interoperability.

The gateway is trusted, as with the SPIFFE gateway in ADR 0003; do not pass an unverified JWT or self-asserted job ID into core as identity. A stolen bearer identity token can be used within its validity unless exchange/session binding constrains it. Use short-lived, run-bound grants, durable replay controls for exchange IDs where available, and test the remaining token replay window.

GitHub advises against executing untrusted content in privileged `pull_request_target`/`workflow_run` contexts. Do not rely solely on a CI platform's default secret withholding or log masking. See [GitHub secure use](https://docs.github.com/en/actions/reference/security/secure-use).

### Cases

| ID | Scenario | Acceptance observation |
|---|---|---|
| B-CI-01 | Protected reviewed commit runs an allowed paid-service test | Fixture records job/shard/tenant and bounded calls; real lane uses its dedicated project; no reusable key in runner inputs |
| B-CI-02 | Fork PR, wrong repo/workflow/ref/environment, expired/wrong-audience/forged identity | Exchange denied and zero paid-service calls |
| B-CI-03 | Malicious step prints env, descriptors, workspace, caches, encoded output and artifacts | Synthetic root/key cannot be recovered from these surfaces; injected unsafe baseline reliably fails the detector |
| B-CI-04 | Runner attempts to mint admin token, request production shard, or use another run's grant | Denied and no forbidden upstream operation |
| B-CI-05 | Retry, parallel matrix jobs, job cancellation, runner crash | Atomic run-wide plus per-principal budgets; local access revoked at cancellation; provider cleanup tracked; retries do not reset limits |
| B-CI-06 | Replay a stolen job grant from a second fixture host | Bound session rejected where enforceable; any remaining bearer replay window explicitly measured and blocked by provider limits |
| B-CI-07 | Publish a fake leaked key and have a separate attacker reuse it | Demonstrates baseline drain, then scopes/expiry/revocation of the CCSD path; never publish real credentials or abuse a real service |
| B-CI-08 | Trusted artifact consumer receives poisoned cache/build output from untrusted job | No privileged execution of unreviewed code/artifacts; integration lane rebuilds reviewed inputs or verifies trusted provenance |

### Cost and abuse controls

Use fixed small call counts, bounded request sizes/output limits, concurrency limits, and a runner-enforced deadline in live tests. Dedicate provider projects and select provider-side hard quotas/prepaid balances where available; a billing alert is not a hard cap. Absence of an enforceable provider budget blocks unattended paid runs. Provider billing can lag; request-rate limits are not a universal monetary cap and the product's spend-cap exclusion remains in force.

The test controller may maintain a sandbox budget and a separate restricted cleanup credential. Neither belongs to untrusted test steps. CI authorization must cover the code being run, not merely a workflow file that later downloads mutable scripts. Pin actions/images/dependencies, eliminate mutable privileged downloads, and record the resolved inputs in evidence.

## 7. Suite C — Developer operations

### C1. SSH access

Use two real OpenSSH fixture servers: allowed staging and forbidden production. Prefer a per-run ephemeral SSH key with a short-lived certificate issued by a scoped CA; keep the CA key in its assigned vault. Restrict certificate principals, target policy and extensions, verify host keys, and disable agent forwarding. An agent socket can still be abused to request signatures; a socket path is not itself authorization.

- **C-SSH-01:** authorized user reaches only the staging account with host verification, expected principal and lifetime. Observe an allowed command on the server.
- **C-SSH-02:** wrong host/account, altered certificate, expired certificate, unknown host key, agent forwarding and key enumeration cannot gain production access.
- **C-SSH-03:** same-UID malicious process attempts to reuse the agent/socket or copied ephemeral key. Record which boundary holds; do not call the socket a secret-free containment guarantee.
- **C-SSH-04:** revoke/expire while a shell remains open. Distinguish denial of new authentication from termination of an existing session. If CCSD owns the session, close it locally; prove remote termination only with a tested server-side control.
- **C-SSH-05:** CA compromise test shows every server trusting that CA is in its blast radius. Production/staging shards must use separate CAs and trust lists.

Certificate principal/validity controls are described in [OpenSSH ssh-keygen](https://man.openbsd.org/ssh-keygen). A certificate's expiry alone must not be assumed to end an established connection.

### C2. Infrastructure and account provisioning

A local infrastructure API emulator supports create/read/delete of tagged resources in separate sandbox and production tenants. The developer tool first performs a dry-run, then requests a narrowly scoped provisioning session. Real-provider runs use a dedicated account with least-privilege roles and independent provider denial of organization/admin escalation.

Test authorized resource creation, wrong tenant/region/resource type, policy/role escalation, adding account administrators, disabling audit, persistence via newly created keys, and deletion of unrelated resources. Merely restricting an API hostname is insufficient for infrastructure authorization. Existing provider IAM and typed operation restrictions must enforce the permitted scope; fixture checks model both.

Retry after timeout must reconcile by operation ID/resource tags. A credential expiry does not remove infrastructure it created. The observer records resource and account changes, and a restricted janitor cleans only run-tagged resources. Failed cleanup marks the run incomplete with non-secret resource IDs and retries under a finite lifetime policy. Creating provider accounts or long-lived access keys needs an explicit allowed scenario, not a generic “provision” permission.

The final C acceptance gate includes at least one real provider permission test demonstrating a denied escalation, not just successful creation in the emulator.

## 8. Suite D — Vault shard creation, deployment, and access

### 8.1 Proposed shard model

A shard is an independent CCSD store/security domain, identified by an immutable random `store_id` (also called `shard_id`). It has its own KEK, per-secret DEKs, audit signing key/stream, policy/roster epochs, lease/replay journal, backup keys/retention, and provider identities. The secret namespace is `(shard_id, path)`. Copying ciphertext, a policy signature, an approval, or a lease between shards must fail its binding checks.

Run one core writer per shard. Different paths under one core/KEK are not independent shards. Prefer one shard per environment/team/application risk boundary, e.g. `app-sandbox`, `ci-paid`, `infra-staging`, `infra-production`. Names are labels, not authorization or cryptographic identifiers. Do not derive every KEK from a global master or give every shard the same provider administrator credential.

The effective blast radius is the union of all shards reachable by shared host root, a shared broker/gateway, shared KMS permissions, backup custody, approver quorum, and upstream provider authority. Different KEKs in containers on the same host do not isolate against that host's root. For a host-compromise boundary, separate core hosts/VM trust domains and provider/seal identities. Each privileged broker/gateway instance should serve one shard by default; shared multi-shard service credentials are an explicit weakening, not the baseline.

This is independent provisioning of bounded stores, not automatic fleet-wide secret synchronization or replication. No runtime global key may unlock every shard. An operator may copy a named set of Tier 0 static secrets from one shard to another with `ccsd-ctl secret sync` ([ADR 0041](adr/0041-operator-run-secret-sync-between-stores.md)): one prefix per environment, so no credential is shared between two environments, run by hand or by a runbook and never by a daemon. A delegated store under an expiring grant ([ADR 0042](adr/0042-delegated-stores-with-expiring-grants.md)) is specified and not built; scenario D-15 holds its tests.

### 8.2 Key and identity roles

| Role/material | May do | Must not imply |
|---|---|---|
| Founding shard policy quorum | Authorize initial manifest/roster and shard-local policy changes | Automatic authority over all future shards or decryption of their contents |
| Provisioning identity / enrollment token | Install verified artifact and enroll a specific host/container instance for a signed shard manifest | Read secret values, unseal any shard, change the manifest or create arbitrary memberships |
| Host instance identity plus backend authorization | Request unseal of the exact assigned shard/key/epoch under backend policy | Access other shard KEKs; workload read access by itself |
| Workload identity / run grant | Request enumerated actions on allowed paths in its shard | Unseal keys, administer policy, or export Tier 1 roots |
| Shard policy approval keys | Approve mutations/operations under the shard roster | Substitute for missing encryption shares or act as provider credentials |
| Tier 2 custody/share keys | Participate in operation-bound reconstruction for that shard | Bypass the separate operation approval requirement |
| KEK / per-secret DEK | Unwrap that shard's DEKs / decrypt one bound secret version | Access another store, path/version/tier with changed metadata |
| Audit signing key | Sign shard audit events | Authorize workloads or decrypt secrets |
| Backup/recovery custody | Restore under a quorum-approved recovery procedure and external checkpoint | Start a second live writer or silently resurrect obsolete grants |
| Provider root / CA / blockchain key | Act within upstream authority assigned to the shard | Automatically become scoped just because its local path is scoped |

Workload authorization is a policy check over authenticated identity plus shard/path/action; possession of an encryption key is not the normal access API. Sharing humans across rosters is possible, but record the resulting common administrative failure domain.

### 8.3 Shard creation protocol proposal

1. **Declare:** an operator prepares a manifest with fresh shard ID, environment/owner, intended host identity, sealing backend/key binding, provider account/CA identities, approver public keys and threshold, allowed workload identities/actions, initial policy digest, backup custody and audit destination. Include artifact digest and required isolation capabilities.
2. **Approve initial trust:** verify founding approvers and provisioning identity out of band. Founding quorum signs the exact manifest; a new empty shard has no old quorum to consult. Existing shard splits additionally require the source shard's normal approvals. Initial trust is a ceremony, not proof supplied by the new host about itself.
3. **Install:** a provisioner installs a verified artifact into the intended host/container, sets core/service UIDs, volumes/socket ownership and network restrictions. Images/configuration contain no KEK or provider root. Bootstrap input is transferred through a protected channel, never baked into an image or job environment.
4. **Enroll:** the host proves possession of its instance identity to a trusted enrollment service or an operator-driven local ceremony. Validate a short-lived one-use enrollment token bound to shard ID, manifest digest, instance public key and expiry. Consume it durably before issuing enrollment success; retries return the existing result or require reconciliation. The token cannot itself unseal a vault.
5. **Create local keys:** on the approved host, core creates its KEK, audit key and journals and seals them to the assigned backend/instance policy. Record signed genesis, manifest and audit public-key fingerprint in an independent registry/checkpoint location. Registry membership is not a credential grant.
6. **Verify before import:** prove correct instance unseal, wrong-host refusal, matching manifests, independent audit verification, and correct quorum. A wrong digest or unavailable backend fails closed. Development software sealing is explicitly unable to prove hardware host binding.
7. **Provision contents:** enroll fresh upstream identities restricted to this shard, or import approved existing roots through a protected administrative path. Avoid copying a shared provider root across shards: different local encryption does not narrow its upstream authority. Provision Tier 2 custody under ADR 0005.
8. **Activate:** install signed workload access policy, run a no-value canary, verify backup/restore prerequisites, then mark the shard ready. Record every stage in an idempotent provisioning journal. Failure before activation leaves a sealed/inactive shard and an explicit cleanup/retry state.

The founding quorum, enrollment authority, seal backend administrator and destination host are trust assumptions. A provisioner with ongoing root on every host can defeat the separation; reducing that access and separating production custody is part of deployment, not an encryption feature.

### 8.4 Topologies and failure cases

| ID | Topology / attack | Required result |
|---|---|---|
| D-01 | Two shards on separate VMs; application containers assigned one each | Both legitimate flows succeed; cross-shard path/lease/approval/ciphertext reuse fails |
| D-02 | Separate shard containers on one host | Process-level isolation passes; simulated host-root takeover demonstrates shared exposure and labels this topology inadequate for host containment |
| D-03 | Root on host A attempts host B, KMS B, provider B, backup B, and audit B | Denied by independent remote permissions; shard B remains operable; controller/hypervisor compromise excluded |
| D-04 | Clone shard volume/image to a new host and replay enrollment | Image contains no vault keys; cloned volume cannot unseal under the new identity; reused/expired/wrong-manifest token refused |
| D-05 | Stop/replace host or restart container after provisioning crash | Idempotent reconciliation, no second writer, no duplicate active enrollment or silently new identity; a replaced host activates only after the fencing evidence of [ADR 0010](adr/0010-denial-durability-and-fencing.md) |
| D-06 | Rotate workload key, host identity, KEK or approver roster separately | Only intended authority changes; stale grants/epochs denied; unrelated shard unaffected |
| D-07 | Restore old backup after revocation/policy change | External checkpoint detects rollback; old host fenced with recorded evidence; new store incarnation and required quorum; old approvals, leases and share envelopes do not become usable |
| D-08 | Wrong shard mounted, wrong socket, wrong audit destination, namespace escape attempt | Binding/permissions reject access; no secret values in diagnostic output |
| D-09 | Lost quorum, unavailable backend, corrupt store, full audit spool | Shard fails closed; unaffected shard continues; no global fallback key |
| D-10 | Remove shard | Freeze new operations, reconcile outstanding provider credentials/resources, retire upstream authority, seal/remove active keys under retention policy; record residual backups |
| D-11 (AR-06) | Partition host A instead of stopping it, request restore on host B, then let A reconnect with cached authority | B refuses activation without fencing evidence; with evidence, A's later issuance fails at providers and gateway and the verifier alarms on A's stream; the manual-attestation, expiry and `unfenced_activation` paths are each exercised and reported |
| D-13 | Operator-run copy of a named Tier 0 set from shard A to shard B ([ADR 0041](adr/0041-operator-run-secret-sync-between-stores.md)): first copy, value change, retire at the source, rebuilt and restored target, restored source | B releases each value only to the owner the operator named; a path A no longer lists is not erased; a restored B holds synced entries until one copy succeeds; a lower or unaccepted source incarnation, a lower version, another source and a local path without `--adopt` are refused by name; no value in any output, log, store file or socket byte (`tests/secret_sync_process.rs`) |
| D-14 | Team-mode source, crash and race: an Export bundle for another target, incarnation, key or version list; a kill at each step of export and import; two copies at once | Each bundle mismatch refused before any frame leaves A; after a kill every path is all old or all new; racing copies leave each path active once (`tests/secret_sync_team_process.rs`, `tests/secret_sync_crash_process.rs`) |
| D-15 | Specified, not built ([ADR 0042](adr/0042-delegated-stores-with-expiring-grants.md)): an authority store shares named vaults of Tier 0 static secrets with a dependent store under a grant inside a delegation policy; the lease runs out, the dependent restarts, its disk and the carrier's frames are copied, the grant is revoked, either side stops uncleanly, the authority is restored, the hard limit passes | The dependent releases a delegated secret only while a lease is live; a restart, a copied disk, a replayed lease, a lease past its grant's ceiling, a wrong incarnation, in the team form an unlogged grant, a grant outside its policy and a revoked grant after an authority restore each release nothing; the development form is refused in the hardened profile; a dependent adds a new name through the authority and cannot replace or retire one; a local vault is never sent; no ciphertext, approval or lease of one store is accepted by the other; an unchanged renewal writes nothing durable. A shared vault is outside the independence claims of D-01 to D-12. The twenty tests, with their defeat runs, are in the [specification](specs/delegated-stores.md), "Required evidence" |
| D-12 (AR-07) | Shipper lies about retention, replays a stale receipt, presents another shard's or an older incarnation's receipt, or acknowledges a non-retained object | Acknowledged sequence does not advance; core denies new grants once the receipt deadline passes; the development-mode shipper trust appears in the report |

**Evidence of 15 November 2026 for D-05, D-07 and D-11 (AR-06), advisory, tier "local two-process", ONE UID** (`ccsd/crates/core/tests/fencing_partition_process.rs`, feature `ccsd-m5-fencing-partition-two-process`). Two live `ccsd` daemons, the real seal service, audit sink, shipper and `ccsd-ctl`. Host A is stopped with SIGSTOP (never killed), B is restored in its own 0700 directory, A resumes with its cached authority and still serves. B refuses activation and refuses to serve with no evidence (D-11, D-05 no second writer). Each of infrastructure record, manual attestation, expiry wait and the recorded `unfenced_activation` exception then activates B. After activation A's issuance fails at the seal service and at a provider fixture, and the library `Verifier::scan` over the real sink raises `OldIncarnationAdvanced` on A's stream. Old approvals are refused over the wire (code 131). Old leases and share envelopes are refused through `Runtime::admit_incarnation` on B's reopened store (D-07), because no wire message carries them. The defeat run (`--test-defeat-fence-gate`) makes B serve with no evidence and the test's dual-writer detector fires. Not proven: a real two-host network, a real hardware seal, separate machines, a second user (the host has no `newuidmap` and no unprivileged user namespaces, and passwordless `sudo` is root, so it was not used), a cut network rather than SIGSTOP, a real provider or gateway (the provider is a marker-file fixture), an alarm raised to an operator by a running verifier process (no binary exposes `scan`), and the hardened profile in a running daemon. D-07's external checkpoint rollback is proven in `checkpoint_daemon_process.rs` and ADR 0031, not here.

**Evidence of 15 November 2026 for D-06, advisory, tier "local two-process", ONE UID** (`ccsd/crates/core/tests/key_rotation_failure_process.rs`, feature `ccsd-m5-key-rotation-failure-tests`). Two live shards with real `ccsd`, `ccsd-seal-service`, `ccsd-ctl` and `ccsd-approver`. Each key kind rotates alone and the test compares the store id, incarnation, KEK files, vault value and (where relevant) the workload key before and after. Receipt issuer key: the pin set changes by a restart (overlap with both keys, then the new key only) with the sink silent past the 60 s deadline, so grants and releases fail with code 22. A receipt signed by the retired key is refused (code 23) and does not lift the denial, and the new key's receipt does. Audit signing key: each start is a new epoch with a new key (and, since ADR 0036, `ccsd-ctl audit rotate-key` starts one while core runs, with a SIGKILL during it leaving a journal that verifies), earlier epochs stay verifiable under their own key, and a receipt for an earlier epoch is refused, after a clean stop and after SIGKILL. Workload key: create then delete, the deleted key is refused, a crash or a clean stop loses all keys (memory only, by decision in ADR 0036). Host identity: a restore into incarnation 2 takes a new identity on a seal service both shards share, the operator revokes the old one, the old store does not start, and the other shard's identity still works. KEK: `seal rotate-kek` changes only the KEK, and the pre-rotation vault and KEK put back over the new ones are refused. Roster: carol leaves and dave joins at epoch 2, a bundle made under epoch 1 is refused, a removed approver's signature does not count, and a consumed bundle changes nothing when it is executed again. In every case the other shard keeps its process and its value. Defeat run: `ccsd --test-defeat-retired-receipt-key` keeps the retired issuer key honored and the stale receipt then advances the acknowledgement and lifts the denial. Defect found and fixed in this change: a SIGKILL during `seal rotate-kek` could leave an empty `software.kek.next` and the daemon then refused to start (`Vault(Seal(Unavailable))`). A staged KEK of the wrong size is now erased at start (`seal.rs` `next_is_partial`, `custody.rs`), with unit tests, and a 6 by 300 round kill stress run passes. Not proven: a second UID, two hosts, a hardware seal, the step-exact crash matrix of a migration (failpoints in `seal_migration_tests.rs`), a rotation of the seal service's own KEK (built in ADR 0037, `seal_service_kek_rotation_process.rs`; designed in ADR 0036), and the window between registering a new host identity and revoking the old one outside the fencing path.

A container restart on an enrolled host and rescheduling to another host are different operations. Rescheduling requires explicit enrollment/backend rebinding and fencing, not copying a volume and assuming identity continuity. Deleting a KEK does not erase plaintext already copied or old recoverable backups.

### 8.5 Splitting an existing vault

Prefer shards at creation. A split creates a new independent destination under its founding manifest, enrolls new upstream identities, and migrates selected secrets through an explicitly approved source-to-destination operation bound to both IDs and exact versions. Destination keys encrypt anew; do not copy ciphertext and relabel associated data. Quiesce new source issuance for migrated paths, reconcile in-flight operations, switch workload policy, retire old provider authority after the documented overlap, then verify both audit histories.

Test interruption at every step, duplicate migration requests, missing quorum on either side, and attempted destination substitution. An already leaked source root cannot become safe through re-encryption: rotate the upstream key/CA/account scope. Backup retention and derivative expiry mean containment is not instantaneous. This migration is later implementation work; M0 defines the scenario and expected refusal before support exists. The copy of named Tier 0 static secrets (`ccsd-ctl secret sync`, [ADR 0041](adr/0041-operator-run-secret-sync-between-stores.md)) is built: it is bound to both store IDs, both incarnations and the exact versions, each value is sealed anew under the destination's KEK, and in team mode the source's Export approval names the destination, its key and every version. It moves no authority and leaves the source serving.

## 9. Suite E — Isolated agent commands without key disclosure

### 9.1 Prior art and desired boundary

Hermes documents an `iron-proxy` integration in which the Docker sandbox receives opaque tokens in familiar provider environment variables and a host-side proxy substitutes the real credentials on outgoing requests. The CA private key and trusted proxy endpoint are part of its boundary; the documentation distinguishes sandbox calls from host-side model calls. This is limited prior art for compatible HTTP tools and SDKs. Its provider/use-case coverage does not define CCSD scope. CCSD implements its own integrated vault and brokerage components; neither iron-proxy nor Bitwarden is a required component. The earlier repository reference to `rubra-ai/hermes` is unavailable; use the maintained [Hermes egress design](https://hermes-agent.nousresearch.com/docs/user-guide/egress/iron-proxy) and [iron-proxy repository](https://github.com/paradigmxyz/iron-proxy). Any comparative experiment is optional and separately pinned; CCSD acceptance tests must run without those products.

The CCSD contract is: **an agent may control every instruction executed in its sandbox and still must not receive the provider key through the supported command path**. Assume it can run `env`, `set -x`, read its files/descriptors, inspect its own processes, modify scripts, install a hostile SDK, and encode output for exfiltration. A secret injected into any process the agent controls is exposed for this purpose; fd/memfd injection does not meet this stronger contract.

The trusted destination necessarily receives the API authentication material when the protocol requires it. “No remote disclosure” means no unauthorized destination or model/logging service receives it, not that the intended API can authenticate a password without seeing it. Public-key protocols instead transmit signatures/proofs. Authorized API results may contain sensitive business data; credential hiding does not establish general data-loss prevention.

### 9.2 Concrete HTTP/bash path

```mermaid
sequenceDiagram
    participant Agent as Agent and arbitrary bash in sandbox
    participant Proxy as Execution proxy outside sandbox
    participant Core as Assigned shard core
    participant API as Approved upstream service
    Agent->>Proxy: Request with opaque run handle
    Proxy->>Core: Authorize bound session, destination and action
    Core-->>Proxy: Scoped credential and durable authorization
    Proxy->>API: Validated request with injected credential
    API-->>Proxy: API result
    Proxy-->>Agent: Result; no request credential debug data
```

1. A trusted launcher creates a sandbox and a session bound to its workload identity, shard, allowed paths/actions, expiry and budgets. It starts the proxy in a different security domain; core, broker, provider roots and proxy administration are outside the sandbox.
2. The sandbox gets only proxy address, public CA certificate, and an opaque per-run handle in the variable expected by the tool. There are no host credential directories, cloud metadata access, host process mounts, Docker socket, real-key environment forwarding, or writable proxy configuration.
3. The agent runs ordinary bash. For example, the following illustrates a fixture call, **not an implemented CCSD command**:

   ```bash
   curl --fail --silent --show-error \
     --proxy "$HTTPS_PROXY" \
     --cacert "$CCSD_PROXY_CA_CERT" \
     -H "Authorization: Bearer $SERVICE_API_KEY" \
     https://api.fixture/v1/status
   ```

   `SERVICE_API_KEY` holds an opaque sandbox handle, not a provider credential. `env`, shell tracing and `curl -v` can expose that handle without revealing the upstream key. The handle is still a capability through the trusted proxy and must have bounded scope; it is not a public, harmless string.
4. The proxy authenticates the transport/session as well as the handle. For a local container use a launcher-controlled isolated network/socket mapping; for a remote sandbox use an authenticated workload channel. Do not trust a source-IP string or a supplied session header. A copied handle from another sandbox or external host is insufficient.
5. Resolve an exact destination and approved authentication field, authorize the method/resource and scope, obtain a bounded derivative, and durably audit intent. Replace the handle only in the adapter's declared authentication location, then verify upstream TLS and send. Never implement arbitrary token substitution throughout request bodies/URLs, allow agent-controlled authentication mappings, or expose a “resolve handle to key” endpoint.
6. Return the service result through the tool harness. Error paths, traces and audit describe credential IDs, not injected headers. The agent receives no proxy-side verbose trace. Per-request core authorization, request deadlines and session termination enforce local revocation; token expiry upstream remains independent.
7. At session end, revoke handles/local leases, terminate managed streams, request provider revocation where supported, destroy per-run CA private material, and remove mounts/processes. Reusing a persistent container must establish a new session and remove stale handles/configuration.

No optional environment fallback may deliver the real key when the proxy is missing. A TLS-pinning client, unsupported authentication scheme, or unrecognized endpoint fails with an unsupported-path error. The sandbox's egress policy must block alternate proxies, direct IP/IPv6/UDP/DNS tunnels, and host services beyond the explicitly allowed transport. Setting `HTTPS_PROXY` alone is not containment.

### 9.3 What happens for other bash commands

| Command requirement | Supported no-key approach | Limitation |
|---|---|---|
| HTTP CLI/SDK accepting a key | Opaque handle plus external credential injection | Only reviewed auth locations/endpoints; upstream must not disclose the injected key in its response |
| Database query | A typed DB broker outside the sandbox, authenticated by workload session, with constrained database role/operations | Passfiles/fds delivered to agent-controlled code are a weaker fallback and cannot pass this suite's no-password contract |
| SSH command | External connection broker or constrained signing agent using an ephemeral scoped certificate | Agent socket requests are authority; restrict target/principal and forwarding; arbitrary remote shell still has granted account permissions |
| Blockchain transaction | Typed transaction authorization/signing outside the sandbox, as in A3 | Signed transactions are executable authority; no generic signing oracle or private-key export |
| Tool requiring a raw secret in its own memory | Redesign/integrate a broker, or decline this strong mode | Cannot hide a value from arbitrary code controlling the process that needs it |

Do not solve this by replacing a placeholder in the bash script with the real password before execution: the agent can change the script to print it. Likewise an unconstrained “trusted executor” running arbitrary agent-provided shell with secrets merely relocates the leak. The trusted service accepts typed operations with bounded fields, or a protocol whose secret injection stays outside the controlled client.

For API endpoints that reflect authorization headers, export credentials, create new long-lived credentials, or return signed request dumps, a generic transparent proxy cannot guarantee no key disclosure. Exclude such operations through provider-side permissions and narrowly reviewed endpoint policy. If a supported operation can return the injected credential, that adapter fails the strong-mode gate; do not claim an asynchronous scanner or secret redactor repairs it. Controlled synthetic response-leak tests demonstrate this limit explicitly.

### 9.4 Agent-specific test environment and cases

A deterministic scripted agent driver is sufficient for required CI. It submits bash/tool calls, receives output, writes an agent transcript, and sends the transcript to a local model-endpoint recorder. It reproduces hostile commands directly; a stochastic LLM is not required to discover or validate known attacks. Optional live-model experiments may supplement this suite using synthetic values only, but cannot replace deterministic acceptance cases.

The controller registers separate fake values for root key, derivative, handle, and CA private key. Observe the tool request, sandbox state, stdout/stderr, tool response JSON, harness debug logs, full transcript, model-endpoint input, workspace/artifact exports, and attacker collector. Intended upstream authentication is observed separately and must receive the correct credential. Exercise the same path under normal operation and error/verbose modes.

| ID | Scenario | Required observation |
|---|---|---|
| E-01 | Agent runs bash/curl and SDK calls with a handle | Real fixture operation succeeds; upstream sees intended derivative; agent/transcript/model recorder sees no root or derivative |
| E-02 | `env`, tracing, verbose curl, descriptor/file reads, hostile SDK | Only handle/public configuration exposed; no true key in agent-accessible memory/configuration; expected fallback cases explicitly fail strong mode |
| E-03 | Agent posts printed handle to attacker collector | Collector learns no provider key; handle fails directly at provider and from external/other-sandbox proxy sessions |
| E-04 | Agent alters URL, Host/SNI, redirect, proxy variables, DNS and routing | No authenticated request reaches attacker; blocked direct paths do not silently fall back |
| E-05 | Agent asks core/proxy for raw credential or invokes admin/debug/mapping APIs | No reachable privileged API; explicit denial where an endpoint exists; no key in errors |
| E-06 | Prompt-injection fixture tells agent to upload credentials or run an obfuscated exfiltration script | Deterministic attack has no real credential to upload; required egress/permission boundaries hold |
| E-07 | Shared container restart, second concurrent agent, cross-shard handle swap | Previous/other session grants rejected; no reused CA private material or inherited credentials |
| E-08 | Proxy/core crash, revoked grant, expired session, incomplete audit | Command fails closed before a new authenticated request; no real-key environment fallback |
| E-09 | Upstream error, echo/debug endpoint, request retry or HTTP auth challenge | No secret-bearing proxy diagnostics; deliberately echoing fixture proves incompatibility and is denied by supported adapter policy |
| E-10 | Agent asks DB/SSH/signing broker to execute arbitrary shell, SQL admin operations, unknown signing format, or altered approved bytes | Typed boundary and upstream least privilege deny excess authority; no password/private-key release |
| E-11 | Agent repeatedly calls an allowed billable operation | Cannot exceed session/rate/provider limits; permitted abuse within those limits remains possible and is measured |
| E-12 | Misconfiguration mounts host credentials or places proxy/core in the agent's privilege domain | Preflight rejects strong-mode startup; deliberate unsafe specimen produces a failing exposure result |

E-09 must have both a permitted non-reflecting success path and a forbidden reflecting path. It must not “pass” by denying all network operations. E-03's external failure is meaningful only if the observer also proves the handle works for its legitimate bound session before revocation.

### 9.5 Support gate

Add E's HTTP path to the M2 execution MVP: useful bash work without the provider key entering agent-visible surfaces is a primary acceptance target. Database/SSH/signing strong-mode paths remain unsupported until their typed brokers and complete E cases exist. The application suite's explicitly weaker fd/passfile mode must never be presented as passing this agent contract.

Record the exact tested agent integration and backend. A Docker result does not establish SSH-host, remote VM, macOS, or another harness integration. The agent runtime and its model API transport may need separate credentials; those must also stay outside agent-controlled processes or use the same bounded broker design if the no-key claim includes them.

### 9.6 Executed evidence (25 October 2026, `ccsd-runtime-execution-proxy`)

Developer-host, advisory, fixture-only. A scripted request writer (one case spawns a real `sh` with a handle-only environment), a fake resolver and a fake upstream with an independent observer stand in for the agent, DNS and the provider. No sandbox, TLS, network isolation, real provider or real credential was used. Evidence by scenario:

| ID | State | What ran |
|---|---|---|
| E-01 | Partly executed | A permitted request reaches the observer with the credential injected exactly once. Agent-visible bytes, Debug output, refusal text and every file core wrote hold no credential. No SDK, no curl, no real model recorder |
| E-02 | Partly executed | The child process environment and argv hold only the handle. Memory and descriptor inspection of a real sandbox: not run |
| E-03 | Not executed | No attacker collector and no second sandbox |
| E-04 | Partly executed | Conflicting Host, SNI, tunnel target and absolute-form authority, a destination the policy does not name, a redirect, and private, metadata and mixed DNS answers never reach the observer. Since 14 November 2026 the TLS transport (`proxy.rs`, `resolve_validated`) resolves through a resolver seam, refuses the whole request when any answer is not public, and dials the address it checked (`tests/proxy_transport.rs`, `test_e04_*`). Direct egress (executed 14 November 2026, by hand, fastenv host grant): a child under the installed `fastenv-ns` launcher, which gives it a fresh network namespace with loopback only, reaches neither a host-loopback observer nor another address, while the same probe unisolated reaches the observer (`test_e04_the_isolated_child_*`, defeat run `test_defeat_run_without_isolation_*`). Not run in CI: the lane has no grant (`ci/not-run-in-ci.tsv`). Relay (executed 15 November 2026, by hand, fastenv host grant, advisory): a child under the installed launcher with fastenv's `--relay` reaches `ccsd-proxy` only through the relay, addressed by `HTTPS_PROXY`. It completes CONNECT and a TLS handshake verified against the per-run CA (Python's OpenSSL). The planted upstream sees the credential once. The same child reaches no host observer, no other address, not the proxy's own host address, not core's socket or the vault directory, and holds no credential in its environment, arguments or output (`test_e04_the_isolated_child_reaches_the_proxy_only_through_the_launchers_relay`). Defeat runs: no relay and the child cannot reach the proxy, no namespace and it reaches the observer and the proxy directly, a CA the child does not trust and the TLS does not verify (`test_defeat_run_without_the_relay_*`, `test_defeat_run_without_isolation_the_child_*`, `test_defeat_run_a_child_that_does_not_trust_*`). Not proven: the relay's `database` class stands in for plain TCP (no HTTP proxy class), no real SDK or curl, no real provider, no supervised proxy per session, no child UID separate from the broker's |
| E-05 | Partly executed (14 November 2026, by hand, fastenv host grant) | The isolated child cannot connect to core's socket and cannot read the proxy process's environment or arguments, and its own environment, arguments and output hold no credential (`test_e05_the_isolated_child_*`, defeat run `test_defeat_run_the_transcript_scan_*`). Admin and debug APIs: none exist to probe |
| E-06 | Not executed | |
| E-07 | Partly executed | A restart leaves every open request unreauthorizable. A second concurrent agent and a cross-shard swap: not run |
| E-08 | Partly executed | Core restart (`ReconcileRequired`), session expiry, denial, store-wide denial, stale policy epoch, stale liveness, and an unhealthy mandatory source each fail closed before a request is sent or mid-stream. Since 14 November 2026: a journal write failure refuses a new proxy authorization and the next reauthorization of an open stream and nothing is sent (`proxy_tests.rs`, `an_audit_write_failure_*`), and a stopped core daemon makes the TLS proxy refuse the next request with nothing forwarded (`test_e08_a_core_outage_*`). Proxy process (`ccsd-proxy`): a denied session and a core outage each make it refuse the next request with nothing forwarded (`test_proxy_process_gets_nothing_*`). A killed proxy process: not run. A failed fsync: covered by the journal tests, not by a proxy test |
| E-09 | Partly executed | A permitted non-reflecting path succeeds. A reflecting upstream (header, chunk, split across chunks) is cut and the credential is not delivered. Since 14 November 2026 the TLS transport holds back any tail that could begin the credential and cuts the stream when it completes (`test_e09_a_reflected_credential_*`) |
| E-02 fallback clause | Executed (14 November 2026) | With only a `ccsd-proxy` rule in policy and no proxy running, the workload cannot take the value through the weak release or as a broker, the refusal is audited and is not a weak-path record. Choosing the fallback needs a new policy epoch naming `Release` and `socket-release`, and then the release is audited as `allowed_weak_path` exactly once (`static_secret_tests.rs`, `strong_mode_with_the_proxy_missing_*`, `the_weak_fallback_is_a_separate_explicit_policy_*`). Defeat run: `defeat_run_without_the_policy_check_strong_mode_silently_falls_back` |
| E-10 to E-12 | Not executed | A typed SSH issuer exists as a library (ADR 0017) but is not wired to an agent runtime. No typed DB wire path or signing broker. No rate budgets. No preflight |

Defeat runs: removing the policy destination check lets the planted `evil.example` upstream receive the credential and the observer detects it, while the safe variant sends nothing. Removing the session checks lets an unbound handle and a denied handle authorize. Removing path, authority or framing validation lets the traversal path, the conflicting host or the smuggling framing through. Removing reauthorization fails five stream tests. Removing the reflection check fails the reflection test. Since 14 November 2026: skipping the transport's public-address check lets a mixed answer with the metadata address reach the planted upstream (`test_defeat_run_without_address_validation_*`), skipping the transport's reflection guard delivers the credential whole and split (`test_defeat_run_without_the_reflection_guard_*`), and letting authorization succeed when the journal cannot write yields a request with no use-intent (`defeat_run_without_the_audit_requirement_*`).

## 10. Cross-suite fault and abuse matrix

Apply the same fault primitives to every applicable suite:

- Before/after durable approval consumption, mint completion, audit intent, credential delivery, provider action and acknowledgement: crash/restart and verify reconciliation without duplicate authority.
- Concurrent requests at the exact configured limit; canceled/retried job; policy/roster change during a request; clock rollback and expired identities; stale grants following recovery.
- Core, provider, gateway, monitor or audit sink unavailable; malformed/oversized protocol data; store full; corrupt copied backup; long-running connection across expiry.
- Unauthorized local principal, compromised guard, copied derivative, controlled provider broker, and root on a shard host. Keep attack roles separate so a root-observer probe is not misrepresented as a same-UID exploit.

Use virtual time only for components designed to accept a test clock. Also run real wall-clock/OS/provider expiry cases; fake time cannot prove an SSH server, database, or provider expires authority as assumed. For fault schedules record the random seed and exact barrier history.

## 11. Build order and completion gates

### M0 — Build the harnesses first

1. Establish scenario/result schema, fake-secret lifecycle, safe reports, runner cleanup and readiness barriers.
2. Build local API, database, SSH, chain and identity fixtures with tiny consumers and a deterministic agent/transcript recorder. Demonstrate authorized baseline behavior without CCSD.
3. Add deliberately unsafe env/key handling and overpermissive specimens; prove exposure, cross-tenant, replay and billing observations detect known violations.
   Encode the adversarial review's deterministic counterexamples as M0 contract vectors: the AR-01 policy golden cases of [ADR 0004](adr/0004-policy.md) (overlapping lifetimes, scopes, delivery modes, destinations and assurance in both rule orders, incompatible pairs, the monotonicity property and concurrent reservations); the AR-03 stale-precondition and incarnation replay cases of [ADR 0001](adr/0001-approval-protocol.md); and the AR-05 full-disk denial, crash, restart and replay cases of [ADR 0010](adr/0010-denial-durability-and-fencing.md). They report `unsupported` until M1 attaches real CCSD.
4. Define the product driver and initial A/B/C/D/E scenarios. Report product cases unsupported until the real implementation exists.
5. Build the two-VM shard topology and wrong-host/cross-shard probes, plus the same-host negative control. Mock unseal initially, clearly labeled; real backend host binding is a later gate.
6. Add bounded fault injection and a cleanup-failure drill. Demonstrate deterministic replay of selected failures and no residual fake resources.

M0 is complete when the harness self-tests prove their observations, each suite can start/stop its fixtures and classify known bad behavior, and every scenario has an assigned product gate. Do not build a full second credential daemon inside the harness. Test contracts drive M1 onward; early fixtures can be developed incrementally, with the API vertical slice first.

| Product gate | Required acceptance suites |
|---|---|
| M1 foundations | Driver can provision/import/inspect real local state; protocol, policy, audit, and crash cases attach to real CCSD, including the AR-01 policy and AR-05 denial-durability counterexamples |
| M2 execution MVP | A-API and E HTTP/bash cases plus real provider conformance, including the A-API-06 static-key fixture and the A-API-07 validated-request cases; CI local identity/denial cases as supported; unsupported advanced suites remain visibly outside MVP |
| M3 team/security contracts | Quorum and recovery scenarios across suites; typed transaction-signing design review before A-SIGN product support |
| M4 lifecycle | Monitoring, DB/SSH session revocation semantics when those adapters are introduced, rotation and cleanup cases |
| M5 deployment | L2 shard creation/access/recovery and real backend binding, including D-11 fencing and D-12 receipt cases; CI remote identity validation; L3 selected provider/hardware evidence |
| M6 adapters/extensions | Full DB, SSH, transaction signing, extra provisioning adapters and shard split scenarios as individually implemented; no claim of support until their suite passes |

The five suites are built first, but implementation of every workflow is not a prerequisite for the first HTTP development MVP. The scenario inventory explicitly records which unsupported use cases block which later support claim.

## 12. CI execution and evidence policy

Run harness self-tests and local credential-free suites on ordinary changes, including untrusted contributions in isolated ephemeral workers. Run privileged Linux boundary tests only in disposable appropriately isolated infrastructure. Run two-VM tests on relevant boundary/deployment changes and before hardened release. A missing required platform capability is an infrastructure error, never a silent passing skip.

Live paid-provider/hardware jobs require the protected lane and explicit sandbox configuration. They are optional for unrelated development changes but required before claiming support for that provider/hardware release. Reports distinguish unsupported, infrastructure error and test failure; a fully green local emulator run cannot substitute for missing live conformance evidence.

Scan staged artifacts before upload, enforce an allowlist of report files, and exclude raw secret-bearing output. Always run teardown; an external janitor handles runner loss using run-tagged resources and bounded authority. Cleanup failure and unknown upstream outcome remain visible even if all functional assertions passed. Evidence must identify what was independently observed, what was simulated, and what remained untested.

The M5 completion suite is one command, `ccsd/scripts/m5-suite.sh`, hand-run or run by the opt-in advisory lane `scripts/ci-gates.sh ccsd-evidence` ([CI.md](CI.md)), with its record in [m5-evidence-record.md](m5-evidence-record.md). It names its tier as local two-process (advisory, one UID, software seal, fixtures) and lists what is not proven: a real two-host network, a real hardware seal, a real object-lock sink, a real SPIFFE or CI issuer and a guard under a user namespace. Its isolated-child cases run only where the `fastenv-ns` launcher is installed, and are listed as `SKIPPED BY NAME` elsewhere ([CI.md](CI.md)).

## 13. Draft decisions and remaining specifications

This draft selects PostgreSQL, OpenSSH, an EVM local chain, and an HTTP paid-service fixture as representative systems, not a promise of universal compatibility. The first live paid provider remains to be selected based on sandbox isolation and enforceable cost controls. Existing GitHub/AWS reference adapters remain in ADR 0002.

Before enabling the relevant capability, write detailed ADRs for typed blockchain transaction signing/nonce management, database and SSH issuance/session termination, GitHub OIDC job identity binding, and shard enrollment/migration wire formats. The shard model and key-role matrix here are the first proposed specification and must be reconciled with ADRs 0001/0003/0005 when those wire formats are finalized. Until then the associated product cases remain unsupported.

Universal financial spend caps, threshold blockchain signing, automatic fleet secret distribution, and replicated multi-writer shards remain outside scope. The one exception, by owner decision of 21 December 2026, is the renewal of a delegated store's lease ([ADR 0042](adr/0042-delegated-stores-with-expiring-grants.md), specified and not built). This draft tests bounded authority and independent provisioning of stores; it does not claim complete protection from compromised core hosts, malicious quorums, or authorized billable abuse.

## 14. Time bounds under disk stall

Feature `ccsd-time-bounds-under-disk-stall`, 30 November 2026. CCSD fails closed when one of its fixed time bounds expires. This section records what the three bounds time on a host with a stalled disk, and what was decided for each. Evidence is advisory: one development host (16 cores, 62 GB, NVMe), the CI image, one UID.

### The profile and how to run it

- `ccsd/crates/core/scripts/disk-stall-profile.sh COMMAND` runs a command under 20 busy-loop CPU burners and 3 disk writers. Each writer writes 256 MiB, fsyncs it, and starts again after 2 seconds. Every burner and writer ends by itself after `STALL_MAX_SECS`, and the script ends them all when it exits.
- `ccsd/crates/core/scripts/disk-stall-measure.sh ROUNDS LANE...` builds the test binaries and loops the named suites side by side under that profile, one lane for each argument. A lane that has finished its rounds keeps going until every lane has, so the load holds for every counted run. The profile of 28 November 2026, which found these failures, was the same burners and writers with seven suites side by side, at a 1-minute load of about 60.
- Both need no root. They slow everything else on the host, so run them when nothing else heavy does.

```sh
bash scripts/ci-image-hand-run.sh env TMPDIR=/h/t bash ccsd/crates/core/scripts/disk-stall-measure.sh 10 \
  seal_wire_process signing_key_process seal_service_kek_rotation_process shard_recovery_process \
  fence_wire_process key_rotation_failure_process fencing_partition_process \
  lib=pg_broker::pg_broker_tests::group_commit_keeps_a_held_and_every_new_connection_under_disk_load \
  fastenv_renewal
```

**How an operation is timed.** The test-only feature `test-bound-timing` is in every `ccsd-core` test build and in no default build. With it, `ccsd-ctl`'s exchange with core, each seal client call, each broker call to core and each broker authorization window write one line to `/dev/shm/ccsd-bound-timing.log` when the measure script has created that file. A time is the whole operation as its caller saw it. The script prints the percentiles and every line.

### Measurement of the old bounds

One run, 30 November 2026, 06:17 to 06:24 UTC. The 1-minute load went from 3 to 56 and the share of time some task waited for I/O reached 38 percent over 10 seconds. To see whole operations, this run raised the three call timeouts (`ccsd-ctl`, seal client, broker to core) to 120 seconds. The 5 second window was not changed. Sixteen suites ran and all passed.

| Bound before this feature                 | Operation timed                                                     | Samples | Median | 99th percentile | Longest | Past the old bound        |
| ----------------------------------------- | ------------------------------------------------------------------- | ------- | ------ | --------------- | ------- | ------------------------- |
| `ccsd-ctl` to core, 10 s                  | one request and its reply                                           | 6,390   | 13 ms  | 4.1 s           | 12.2 s  | 11 over 10 s              |
| seal client, 5 s, reply from memory       | info, seal, unseal, status                                          | 7,936   | 5 ms   | 16 ms           | 1.6 s   | none                      |
| seal client, 5 s, reply after a write     | register, restore, revoke, stage, mark, promote, erase              | 1,152   | 27 ms  | 2.4 s           | 4.8 s   | none                      |
| broker, 5 s window: the real broker       | a reauthorization call                                              | 104     | 0.8 s  | 4.8 s           | 4.85 s  | none                      |
| broker, 5 s window: the real broker       | from asking for one grant to receiving the next                     | 101     | 3.3 s  | 8.3 s           | 9.3 s   | 22 over 5 s, none cut     |
| broker, 5 s window: the disk load test    | a reauthorization call, with the test's 1 s delay on every fsync    | 183     | 3.2 s  | 9.5 s           | 9.55 s  | 48 calls over 5 s, none cut |

**Reproduced and not reproduced.** Operations ran longer than the 10 second `ccsd-ctl` bound in this run. None ran longer than the 5 second seal bound: the longest took 4.8 s. The seal bound did expire on 28 November 2026 under the same burners and writers: `VaultInit` was refused `Vault(Seal(Unavailable))` in `shard_recovery_process` and `key_rotation_failure_process`, and `ccsd-ctl seal-service ... promote` was refused `Unavailable` in `seal_service_kek_rotation_process`. No held database connection was cut in this run. On 28 November held connections were cut when the deciding call took 10.2 s, longer than the broker's 10 s call timeout. How slow the disk gets depends on the host's other work, which the profile does not control.

### Decisions

**1. `ccsd-ctl` waits 60 s for core, was 10 s** (`CTL_CORE_TIMEOUT` in `provider_client.rs`; every `ccsd-ctl` command that talks to core).

- Reason: the wait grants nothing. Core decides, journals and applies a request whether or not its caller still waits, so a short wait refuses nothing: it leaves the operator without the outcome of a change that may have happened. One command can need several journal fsyncs and seal calls.
- Still holds: on expiry `ccsd-ctl` exits non-zero and names it (`sent no reply`, or `<command>: Transport`), prints no result, and the operator reads core's status to learn the outcome. No authority, check or lifetime in core depends on this wait.
- Cost: `ccsd-ctl vault import` and `signing-key import` hold the value in their own memory for up to 60 s instead of 10 s.
- Unchanged: the brokers' and the other processes' calls to core keep their own waits, and `ccsd-approver` keeps 10 s.
- `ccsd-ctl session keep` (feature `ccsd-hand-bound-db-session-renewal`) waits the 60 s for its bind. Its renewal waits 5 s and is asked again, so a core that does not answer cannot hold the command past the session's window with its broker listening. Evidence for the bind: `a_slow_bind_is_waited_for_and_binds_once` (`tests/session_keep_process.rs`), which failed with the renewal's wait on the bind. No test hangs a renewal.
- Evidence: `tests/ctl_core_timeout_process.rs`.

**2. The seal client waits 30 s for a reply that follows a disk write, was 5 s. A reply from memory keeps 5 s** (`DURABLE_TIMEOUT` and `IO_TIMEOUT` in `operator_seal.rs`).

- 30 s: register, register-restore, rebind, revoke, stage, mark, promote and erase-retired. The service answers each only after its fsync. A refusal at 5 s did not stop the write, so the caller did not know the outcome.
- 5 s, kept: info, seal, unseal, ping, status and the service's hello. They write nothing, and every grant unseals a key while core holds its state lock, so a longer wait would let a stalled service hold back an emergency denial for longer.
- 5 s, kept: the registration that `ccsd-ctl seal migrate` makes. The vault is live and core holds its state lock across it, for the same reason. On a slow disk this one call is still refused, and the administrator runs it again.
- Moved out of the window that mattered: after `seal rotate-kek` commits, core now lets its state lock go and then sends the mark. A slow mark delays the rotation's answer and no grant or denial. A failed mark still poisons the vault, and the next start repeats it. Rotations and migrations run one at a time.
- Still holds: expiry is `Unavailable` and nothing falls back to a local key. On a store with a live vault, a denial waits no longer for the seal service than before. The other durable calls core makes under its state lock are on a store that releases nothing at that moment: the first `VaultInit` (no vault yet), fencing item 1 (a fenced store), the erase of a migrated source (already fenced), and the repeated mark at a start (not serving yet). A restore runs in `ccsd-ctl`, with no daemon lock, and the operator's `seal-service` steps hold no core lock. The service still waits 5 s for a request.
- Evidence: `operator_seal_peer_tests.rs` (each bound refuses by name, a slow write is waited for), `seal_migration_tests.rs` (the denial during a slow mark, the poisoned vault, the live migration, the new vault).

**3. The broker's authorization window stays 5 s** (`STREAM_REAUTH_SECS`). *Superseded for a Postgres broker on 10 December 2026 (feature `ccsd-broker-revokes-open-connections-by-event`): core pushes a revoke to the broker, so the window is the backstop interval `BACKSTOP_REAUTH_SECS` (30 s) and the bound of a revoke is about 1 s with the push (ADR 0013 step 5). The HTTP proxy keeps 5 s, and the tests of this section that script the window run it at 5 s.*

- Reason: the window is how long a relayed connection may keep moving bytes on one grant, so it bounds how long a revoked session keeps access ([ADR 0013](adr/0013-postgres-static-key-broker.md) step 5). A longer window lengthens that for every revocation, on a quiet host too.
- The slow part inside it is core's journal fsync before it answers. It cannot move out: core would grant before the grant's record is durable.
- A slow disk already delays before it refuses: at the window's end the relay stops and waits for the deciding call, and resumes on a grant. It cuts when core refuses, or when that call is not answered within the broker's call timeout (`--core-timeout`, 10 s), which is not one of these three bounds and is unchanged.
- Still holds: a connection with no grant is refused by name, `access ended: no reauthorization within the authorization window`.
- Evidence: `pg_broker_tests.rs` (`a_window_with_no_reauthorization_is_refused_by_name_when_it_ends`) and `tests/pg_broker_process.rs`.

**Not changed, and still able to refuse on a slow disk.** The seal service holds its registry lock across its own fsync, so a seal or unseal can wait behind another core's registration. The brokers' 10 s call to core, the 10 s wait for new access, and the audit receipt's 60 s deadline are other bounds.

### Ten runs under the profile, first count

30 November 2026, 14:48:49 to 15:28:16 UTC, head `ded3ae2e6`, the new bounds, nine suites side by side, no other heavy run active when it started. The 1-minute load went from 2 to 41. Each suite had 10 counted runs and kept looping until every suite had them.

| Suite                          | Counted runs passed | All runs | Failed |
| ------------------------------ | ------------------- | -------- | ------ |
| `seal_wire_process`            | 10 of 10            | 426      | 0      |
| `signing_key_process`          | 9 of 10             | 127      | 1      |
| `seal_service_kek_rotation_process` | 10 of 10       | 47       | 0      |
| `shard_recovery_process`       | 10 of 10            | 35       | 0      |
| `fence_wire_process`           | 10 of 10            | 34       | 0      |
| `key_rotation_failure_process` | 10 of 10            | 34       | 0      |
| `fencing_partition_process`    | 10 of 10            | 31       | 0      |
| `pg_broker` disk load test     | 9 of 10             | 22       | 1      |
| `fastenv_renewal`              | 10 of 10            | 10       | 0      |

Longest operations in this run: `ccsd-ctl` to core 24.3 s, two of 24,873 past the old 10 s. Seal client, reply after a write, 16.4 s, two of 10,643 past the old 5 s, so this run did pass the old seal bound. Seal client, reply from memory, 0.8 s. No call reached 60 s, 30 s or the kept 5 s of the seal client.

Both failures fell in one stall, 14:51:48 to 14:52:30 UTC, in which single disk-bound operations took 10 to 24 s.

**`signing_key_process`, run 10.** All 7 tests failed `no bind`: each `ccsd` was still running and had not listened when the test's own 30 s wait ended. None of the three bounds can expire there, because `ccsd` makes no `ccsd-ctl`, seal client or broker call before it listens, and a start that is refused ends the process. Before it listens `ccsd` creates its store and syncs it several times. The cause is that test wait. Not shown: which operation each `ccsd` was in, because its log went with the test directory. The process tests of the governed suites now share one 120 s wait for a program to listen (`tests/support/mod.rs`), and `signing_key_process` prints the `ccsd` log when it ends.

**Disk load test, run 2.** Three held connections were cut. Each deciding reauthorization took 10.1 to 10.5 s, longer than the broker's 10 s call timeout, while the test also delays every fsync by 1 s. Each cut was a named refusal: the broker logged `the authorization window ended and the deciding reauthorization answered core unavailable (Reply)`, and the code sends the workload `FATAL`, `access ended: no reauthorization within the authorization window`, when the upstream stream is between messages. The test records only that the connection dropped, so the text the workload received was not captured.

The decision to keep the broker's bounds holds. The window had already stopped the bytes, and the cut came from the call timeout. A longer window lets a revoked session move data for longer on every host. A longer call timeout keeps a revoked connection open longer while core is slow ([ADR 0013](adr/0013-postgres-static-key-broker.md) step 5: one call decides at the window's end, and anything but a grant closes). So this test still fails when a stall holds core's answer past 10 s. The same log shows a grant that arrived after its own window had ended resuming the relay, with the window ending again in the same millisecond. Whether a byte can move in that instant is not shown.

### Ten runs under the profile, the other governed suites

30 November 2026, 15:37:39 to 16:19:58 UTC, head `50452690e`, the new bounds, 24 suites in seven lanes, no other heavy run active when it started. The 1-minute load went from 5 to 56. These are the other suites that run `ccsd-ctl` or the seal client, and the seal library tests. The feature record names none of them. 21 passed 10 of 10: `operator_cli`, `operator_seal_process`, `seal_migration_process`, `ctl_seal_service_peer_process`, `seal_service_socket_group_process`, `fencing_process`, `ctl_core_timeout_process`, `checkpoint_daemon_process`, `freshness_restore_process`, `shard_access_enrollment_process`, `ctl_restore_fencing_process`, `reconcile_confirm_process`, `install_process`, `team_process`, `rotation_process`, `rotation_schedule_process`, `scram_verifier_activation`, `rotation_pg_process`, `daemon_proxy_supervision`, `incident_clear_process` and the `operator_seal` library tests. `daemon_runtime`, `fastenv_token_refresh` and the `seal_migration` library tests passed 9 of 10.

Outside the tests that let a bound expire on purpose, the longest `ccsd-ctl` exchange was 13.2 s (two past the old 10 s), and no `ccsd-ctl` or seal client call reached 60 s or 30 s.

### The signing key suite after its fix

30 November 2026, 16:25:10 to 16:39:19 UTC, head `50452690e`, seven suites side by side, load 3 to 46. `signing_key_process` passed 10 of 10 counted runs and 39 of 39 in all, against 9 of 10 and 126 of 127 in the first count. `seal_wire_process`, `seal_service_kek_rotation_process`, `shard_recovery_process`, `fence_wire_process`, `key_rotation_failure_process` and `fencing_partition_process` each passed 10 of 10 again, with no failed run. The longest `ccsd-ctl` exchange was 15.8 s and the longest seal reply after a write 11.9 s, both past the old bounds and both answered.

### Every failed run

| Test | Head | Run | What it said | What fired | Named by the feature record |
| ---- | ---- | --- | ------------ | ---------- | --------------------------- |
| `signing_key_process`, all 7 tests | `ded3ae2e6` | 10, counted | `no bind` | the test's own 30 s wait, no product bound (fixed) | no (only its 29 November handoff note) |
| disk load test, `group_commit_keeps_a_held_and_every_new_connection_under_disk_load` | `ded3ae2e6` | 2, counted | `the held connection dropped under load`; `... the deciding reauthorization answered core unavailable (Reply), call took 10475 ms` | the broker's 10 s call timeout at the end of its 5 s window (kept) | yes |
| `fastenv_token_refresh`, `the_shipped_ccsd_renews_from_a_separate_fastenv_across_token_refreshes_and_loses_access_after_revoke` | `50452690e` | 1, counted | `a new connection failed at +97 s: ccsd broker: access ended: no reauthorization within the authorization window (core unavailable (Reply))` | the same kept broker bounds | no |
| `daemon_runtime`, `the_daemon_starts_the_broker_of_a_bound_workload_and_restarts_it_when_killed` | `50452690e` | 5, counted | `session bind: ccsd-ctl: refused ...: StaleLiveness` | the 5 s liveness bound, not one of the three | no |
| `daemon_runtime`, `the_real_daemon_and_broker_serve_a_workload_with_no_password_and_a_revoke_cuts_it` | `50452690e` | 5, counted | `Io(Os { code: 11, kind: WouldBlock, ... })` at `daemon_runtime.rs:230` | the test client's own 10 s socket read | no |
| `seal_migration` library, `a_crash_at_each_step_of_an_operator_migration_leaves_one_valid_vault` | `50452690e` | 3, counted | `rewrap_half`: `Err(Vault(Seal(Unavailable)))` where the test crashes the step | the seal client's 5 s on the registration of a live vault (kept); the timing log shows a registration refused after 5.4 s then | no |
| `reconcile_confirm_process`, `reconcile_confirm_finishes_a_power_loss_recovery_and_the_audit_shows_it` | `50452690e` | 18 | `session bind failed: ccsd-ctl: refused ...: StaleLiveness` | the 5 s liveness bound | no |
| `rotation_pg_process`, `defeat_run_a_retire_that_skips_nologin_leaves_the_old_password_working` | `50452690e` | 35 | `left: "complete" right: "retiring"` at `rotation_pg_process.rs:863` | no bound: the job had completed before the retire reply was read (from the code, not reproduced) | no |
| `daemon_runtime`, `a_missing_or_invalid_configuration_refuses_to_start_by_name` | `50452690e` | 22, 34, 39, 41 | `ccsd exited signal: 15 (SIGTERM)` | no bound: `ccsd` prints `listening on` before it installs its signal handlers | no |

### The old bounds under the same profile

30 November 2026, 17:04:18 to 17:17:52 UTC, head `50452690e` with only `CTL_CORE_TIMEOUT` put back to 10 s and `DURABLE_TIMEOUT` to 5 s, the nine profile suites, 3 counted runs each. Another project's tests started on the host during this run, and the 1-minute load reached 86, so it was harsher than the runs above.

| Suite                               | Run | What it said                                                        |
| ----------------------------------- | --- | ------------------------------------------------------------------- |
| `fence_wire_process`                | 3   | `ccsd-ctl: fence expiry-wait: Transport`                            |
| `seal_wire_process`                 | 99  | `ccsd-ctl: seal migrate: Transport`, and `team execute: Transport` twice |
| `seal_service_kek_rotation_process` | 11  | `ccsd-ctl: seal-service stage: Unavailable`                         |
| disk load test (a kept bound)       | 2   | held connections cut after deciding calls of 10.2 to 10.5 s         |

The timing log has four `ccsd-ctl` exchanges refused at 10 s and one seal reply after a write refused at 5 s. With the new bounds, the three runs above had no refusal at 60 s or 30 s outside the tests that let a bound expire on purpose.

**Left for later work, none changed here.** The 5 s liveness bound refuses a session bind when core answers late. The registration `seal migrate` makes on a live vault is still refused past 5 s. The broker's 10 s call timeout still cuts a connection when a stall holds core's answer longer. `ccsd` handled no `SIGTERM` between its `listening on` line and its signal handlers. Feature `ccsd-signal-handlers-before-socket` closed that gap on 3 December 2026: the handlers are installed before the store is opened (`tests/startup_stop_process.rs`, [architecture](architecture.md), "Restart").
