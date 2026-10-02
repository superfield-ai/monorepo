# ADR 0006: Leak source adapters and incident handling

**Status:** Proposed — coverage and throughput validation pending.
**Date:** 2026-09-28
**Scope:** [PRD P6/P8](../prd.md), review finding 8.

## Decision

Monitor registered plaintext sources asynchronously. Initial sources are explicitly configured agent log files and bounded execution-proxy event streams. The proxy never logs injected credentials merely to feed the scanner. Git hooks, history, clipboard, container/Kubernetes/CI logs, editor files, terminal capture, browser tools, and extension logs require later adapters; their absence is reported as unsupported coverage.

Adapters are compiled-in modules running in a separate monitor process, not arbitrary dynamically loaded libraries. Conceptual source contract: `open(source_id, cursor)`, `read_batch(max_bytes, deadline)`, `ack(cursor)`, `health`, and `close`. A batch carries stable event IDs, source identity/generation, cursor, and observed time. Worker restarts recover authoritative cursors from core; a disposable worker itself owns no irreplaceable durable state.

For files, track file identity, generation, and byte offset, not just pathname. Follow rename rotation by draining the old descriptor then starting the new file. Detect truncation/copytruncate and create a new generation with an explicit possible-gap event. Crash replay is at least once; deduplicate incidents by source generation/offset/detector version. Commit cursor advancement with resulting incidents before acknowledging a batch. A disappearing file, permission loss, truncation, or overflow must never silently advance past unseen data.

Bound batches to 1 MiB, a record to 64 KiB, normalization depth to two, and expanded bytes to four times input. Process stream chunks with overlap sufficient for the declared detector maximum match length; initially support matches up to 4 KiB and flag larger/oversize records as incomplete coverage. Normalize base64, hex, percent encodings, JSON escapes, and bounded whitespace splits. Add vendor-pattern and entropy detectors with reviewed benign allowlists. Fingerprints are keyed digests associated with known lease IDs; restrict fingerprint material to the monitor and do not claim it cannot be brute-forced for low-entropy secrets. Never retain raw matching excerpts or include them in alerts.

Apply bounded queues and backpressure where the source supports it. For unpausable streams, record dropped byte/event counts and a coverage-gap incident; never claim complete scanning. Proposed mandatory-source threshold is 30 seconds lag: enter the resumable `source_paused` state for new sessions using that source until healthy. That pause is distinct from an incident freeze and lifts automatically; a freeze never does. Optional sources only report degraded health. Source registration and mandatory/optional status are signed policy. These thresholds require load tests before release.

A known lease match requests an immediate `emergency_stop` and then a `durable_revocation` through the denial latch of [ADR 0010](0010-denial-durability-and-fencing.md), so a denial issued while the journal or audit spool is unavailable survives restart (adversarial finding AR-05); it persists a deduplicated incident and queues provider revocation plus a rotation work item. The work item is local durable state; external ticket creation is an optional notifier integration, not assumed available. Pattern/entropy-only hits without attribution create an incident and apply only the configured source/session freeze; do not revoke arbitrary credentials based on guesswork. Record local revoked, provider pending/confirmed/unsupported/failed, and residual provider expiry separately. Automatic unfreeze is prohibited.

## Consequences and alternatives

Out-of-band detection preserves the execution path but cannot prevent the first leak. Crash replay may duplicate scanning; cursor/incident deduplication prevents duplicate actions. Inline scanning, silent redaction, general host sniffing, and claims of universal coverage are rejected.

## Validation

Known/plain and encoded fixtures, boundary-spanning matches, oversized/hostile expansion, false positives, cursor restart, rename/copytruncate, inaccessible sources, queue saturation, mandatory-source freeze, deduplication, unknown attribution, provider revocation failure, and absence of secrets in incidents. Publish supported adapters and measured lag with each release.
