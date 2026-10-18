# Authority and the production contract

Status: recommended design. Preserve the selected v2 architecture; specify its missing operational decisions.

## Ownership

`forgectl` owns feature dependencies, selection, claims, readiness and candidate preparation. `workctl` owns prompts, vendors, worker recovery and flow orchestration. `flowd` owns authenticated admission, confined execution, evidence, and protected effects. `forge-sandbox` owns runtime mechanics. Plan inspection and editing remain available without flowd.

Extract the durable authority domain from `forge-flowd-proto-grpc` into a transport-independent module/crate as it becomes production code. gRPC adapters translate validated messages; they must not own the authorization or lifecycle rules. Keep protocol/client crates free of vendor and plan dependencies. This makes direct domain tests and transport conformance tests exercise the same authority.

The production security profile is a Linux authority under a separate service account, with protected policy, secrets, runtime access and push keys; remote workers must not administer that host. A same-user install is explicitly a developer profile, and its receipts cannot satisfy a protected executor policy. Client portability is independent of executor portability: qualify Linux/macOS/Windows clients against the protected Linux executor first. Do not promise native macOS or Windows enforcement before their runtime and storage semantics pass equivalent fault tests.

## Libraries and protocol

Keep the existing tonic/prost and rustls stack shown in `crates/flowd-proto-grpc/Cargo.toml`; pin the supported dependency set in Cargo.lock and test upgrades separately. Keep one public carrier: gRPC over authenticated server TLS. Use opaque scoped bearer sessions with online policy checks. A TLS connection never grants authority by itself.

Select Ed25519 receipts and `ed25519-dalek` strict verification, with a reviewed pinned release compatible with the repository's compiler policy. Avoid claiming that the selected latest version has been qualified. Use dedicated receipt keys, distinct from TLS, node attribution, and push credentials. The [upstream strict-verification API](https://docs.rs/ed25519-dalek/latest/ed25519_dalek/struct.VerifyingKey.html#method.verify_strict) provides the verifier; application trust and canonicalization remain our responsibility.

## Trust rotation

Provision initial endpoint identity and trust anchors through the installer or verified administrative channel. Bind credentials to installation identity and endpoint; never follow redirects carrying a credential.

For planned TLS rotation: distribute the new anchor through the existing trusted administrative channel, accept old+new during a bounded migration window, switch the server, then remove the old anchor after clients acknowledge. On suspected key compromise, use an independent administrative channel: the compromised key cannot authenticate its replacement. Offline clients fail closed until reprovisioned. Receipt key rotation retains old public keys only under explicit historical-verification policy; revocation for compromise can reject historical receipts and require retesting. TLS rotation does not silently change executor trust.

## Proposed budgets, subject to measurement

Start with control RPC deadline 5 s, connect/TLS deadline 3 s each within that overall budget; local warm control p95 target 100 ms and cancellation acknowledgment p95 250 ms under saturated builds. Reserve control capacity independently from execution slots. Measure release size, cold startup and clean/incremental build cost with the existing carrier harness on named hardware before adopting a packaging threshold.

Initial limits: request body 1 MiB, metadata 16 KiB, output event 64 KiB, per-attempt retained output 64 MiB, two watchers per session, four delegation levels, seven-day completed-result retention, at most 60 s credential overlap, at most 1 s watch authorization-check interval. Disk/workspace, CPU, memory, process and execution-time quotas belong to named execution profiles; no unbounded profile is eligible for a protected gate. These are proposed defaults, not measured guarantees. Ancestors share cumulative budgets; delegation cannot multiply resources.

On output exhaustion, stop execution and record an explicit failure after confirming termination. Keep terminal-state capacity separate from output capacity. Active idempotency mappings cannot be evicted to admit more work.

For a starting `ci-small` profile, propose 2 CPU cores, 4 GiB RAM, 512 processes, 10 GiB writable workspace/build storage and a 30-minute whole-attempt deadline (including preparation and cleanup). Set host concurrency by the minimum available CPU, memory and storage capacity after an explicit authority reserve; do not configure a fixed concurrency value that oversubscribes those limits. Builders consume the same attempt's aggregate allowance. Larger repositories require an explicitly configured larger profile. A runtime unable to enforce a configured hard storage/process limit must refuse that profile or advertise a separately named weaker developer profile. Validate these starting values on this repository before installing them as defaults.

## Trusted workflows and manifests

Resolve project/source from the authority registry. Resolve the top-level required gate from approved policy pinned to the expected trunk, not the candidate's self-selected CI definition. Policy changes take effect on subsequent candidates after authorized promotion; changing a test file is allowed but cannot erase the required gate. Record the exact source object, object format, policy revision, resolved defaults, ordered steps, environment references, image/build inputs, runtime profile, network policy, secret version identifiers, platform and limits.

Use the JCS normalization already selected in `docs/flowd-transports.md`; version it, reject duplicate and unknown security fields, define absent/default treatment, and exclude secret values. Publish golden canonical-byte/digest vectors. Receipt verification checks the accompanying manifest against current merge policy; a valid signature over an unexplained digest is insufficient.

## Production acceptance

Exercise the installed daemon over real TLS with real execution, enrollment, cancel, restart and conditional push. The present `submit_run` handler still emits `output line i` in `crates/flowd-proto-grpc/src/lib.rs`; this is direct evidence that library tests alone cannot qualify the service. Require tests denying arbitrary host paths, Docker arguments, environment forwarding, caller-supplied success, altered manifests and worker credentials updating the protected ref. Transport benchmarks do not substitute for these tests.

Sources: [v2 ownership and authorization](../../flowd-transports.md#5-proposed-ownership-and-interfaces), [phase-2 service gap](../../plan/phase2-ctl-plan.md#phase-5--flowd-v2-transport-hardening-re-ranked).
