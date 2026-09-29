# melt-telemetry, melt-probe, melt-test

Scope: every file under `crates/melt-telemetry`, `crates/melt-probe`, `crates/melt-test` (src and tests).
Reproductions live in `/drive2/home/lucas/tmp/review/scratch/telemetry/repro/tests/` (`prior.rs`, `newf.rs`, `fix.rs`).
No Postgres container was started, so findings that need a live database are marked verified-by-reading.

Note on the prior review's line numbers: for these three crates they are correct. Every cited line matched the code.

## Prior findings verdicts

| id | verdict | real file:line | evidence |
|---|---|---|---|
| telemetry-1 | CONFIRMED (reproduced) | `crates/melt-telemetry/src/scrub.rs:135`, `crates/melt-telemetry/src/exporter.rs:253-255` | `scrub_str("b你好吗")` panics with "end byte index 6 is not a char boundary". `store.write` runs on the writer thread outside any catch, and `in_flight -= batch.len()` sits after it, so it never runs. |
| telemetry-2 | CONFIRMED (reproduced) | `crates/melt-telemetry/src/scrub.rs:160-188` | `card 4111111111111111 12/25`, `4111111111111111 123`, `ssn 123-45-6789 42` and fullwidth digits all come back unchanged. |
| telemetry-3 | CONFIRMED (reproduced) | `crates/melt-telemetry/src/scrub.rs:287-289` and `:133` | `password:\thunter2`, `password:\nhunter2`, `Bearer\tabc123def` come back unchanged. |
| telemetry-4 | CONFIRMED (reproduced) | `crates/melt-telemetry/src/scrub.rs:390-392` | A certificate block followed by a private key block comes back unchanged, because `if !is_private { break; }` ends the loop. |
| telemetry-5 | CONFIRMED (reproduced) | `crates/melt-telemetry/src/scrub.rs:357-359`, `:406-417` | `AWS_ACCESS_KEY_ID=AKIA...`, `?key=sk_live_...`, `session=eyJ...` come back unchanged, because `=` joins the name and the secret into one word. |
| telemetry-6 | CONFIRMED (reproduced) | `crates/melt-telemetry/src/scrub.rs:259-263` | `"token".repeat(n)` in a debug build: n=1000 takes 0.34 s, n=2000 takes 1.2 s, n=4000 takes 5.3 s. Time grows four times when n doubles. |
| telemetry-7 | CONFIRMED (reproduced) | `crates/melt-telemetry/src/trace.rs:67-72` | A 56 byte header ending in `-0é` panics with "end byte index 55 is not a char boundary". `bridge.rs:168` calls `parse` on the request thread. |
| telemetry-8 | CONFIRMED (by reading) | `crates/melt-probe/src/run.rs:117`, `:136`, `:150` | `format!("transport: {e}")` goes into `failures`, then into `status_message` and the log body. The sink scrubber catches some shapes later, but the probe itself adds no redaction. |
| telemetry-9 | CONFIRMED (reproduced) | `crates/melt-probe/src/run.rs:39-46`, `crates/melt-test/src/fixtures.rs:58-67` | Both copies give `https://user:p` for `https://user:p#ss@host/x` and leave `https://user:pa/ss@host/` unchanged. The two copies have the same logic, so they have not drifted apart. |
| telemetry-10 | CONFIRMED (reproduced) | `crates/melt-test/src/fixtures.rs:95` | A body of `{"ada@example.com": 1}` gives a stored shape with the key `$.ada@example.com`. |
| telemetry-11 | CONFIRMED (reproduced) | `crates/melt-test/src/fixtures.rs:82-87` | A `Link` header with `access_token=abc123def456` is stored as is. |
| telemetry-12 | CONFIRMED (by reading) | `crates/melt-test/src/lint.rs:12`, `:33-42`, `:96` | `BANNED` holds five fragments only. `is_test_file` knows `tests` directories and five script extensions only. The test module trigger is the exact prefix `#[cfg(test)]`. `struct Fake` at `crates/melt-probe/src/run.rs:173` holds no banned fragment. |

Totals: 12 confirmed, 0 wrong, 0 unclear.

## New findings

```
ID: new-telemetry-1
File: crates/melt-telemetry/src/exporter.rs:269-286 (with crates/melt-telemetry/src/model.rs:65-124 and crates/melt-telemetry/src/store.rs:171,202)
Severity: high
Kind: correctness
Problem: A row that the database will always refuse is requeued at the front forever, so one bad row blocks every later row.
Failure scenario: An app logs a string that holds a NUL byte, for example `info!("{}", user_input)` with `a\0b`. `validate` accepts it and the scrubber keeps it (reproduced: `validate = Ok(())`, scrubbed attributes `{"k":"x\u0000y"}`). Postgres refuses 0x00 in TEXT and `\u0000` in JSONB, so the multi-row INSERT fails. The exporter treats every error as a transient outage, puts the whole batch back at the front, and retries it on every cycle. Nothing is written again until restart. The queue fills and drops rows.
Suggested fix: Reject or strip NUL in `validate`, and on a server-side data error (SQLSTATE class 22) write the batch row by row and count the bad row as rejected.
Confidence: verified-by-reading (the validation half is reproduced, the Postgres refusal is documented server behaviour and was not run)
```

```
ID: new-telemetry-2
File: crates/melt-telemetry/src/exporter.rs:272-276 and :292-296
Severity: medium
Kind: correctness
Problem: On shutdown with the database down the writer gives up one batch at a time and sleeps the backoff between batches, so `shutdown` and `Drop` hang.
Failure scenario: Reproduced with a store that points at a closed port, capacity 100, batch 10, 100 queued rows: `shutdown()` took 4.5 s. With the defaults (capacity 10000, batch 500) a full queue is 20 batches, which is about 10.5 s of sleep, plus the connect timeout or the 5 s pool wait per batch if the host does not answer. The comment at line 273 says "Give up on shutdown rather than hang".
Suggested fix: After the first failed write during shutdown, count the whole remaining queue as dropped and return without sleeping.
Confidence: reproduced
```

```
ID: new-telemetry-3
File: crates/melt-telemetry/src/exporter.rs:278-285
Severity: low
Kind: coherence
Problem: After a failed write the requeue trims from the back, which drops the newest rows, while the module doc (line 5), the `capacity` field doc, and conformance item OBS-T-007 all say the oldest row is dropped.
Failure scenario: Capacity 3, batch 3. Rows 1,2,3 are in flight and the write is failing. Rows 4,5,6 arrive. The batch goes back to the front, giving 1..6, and `pop_back` drops 6, 5 and 4. `submit` on a full queue drops from the front. Which rows survive an outage depends on timing.
Suggested fix: Trim from the front after the requeue, or drop the failed batch first when the queue is full.
Confidence: verified-by-reading
```

```
ID: new-telemetry-4
File: crates/melt-telemetry/src/store.rs:134-204, crates/melt-telemetry/src/exporter.rs:256-268
Severity: low
Kind: correctness
Problem: `write` runs the span insert and the log insert as two separate statements, so a failure on the second loses the count of the first.
Failure scenario: A batch holds 5 spans and 5 logs. The span insert succeeds. The log insert fails. `write` returns `Err`, so `written_spans` gets nothing. On the retry the spans hit `on conflict do nothing` and report 0 affected. The spans are in the table and `written_spans` never counts them. `submitted` no longer equals written plus dropped plus rejected. Logs have no idempotency key, so a connection lost after the log insert commits writes the logs twice on the retry.
Suggested fix: Run both inserts in one transaction, or return the partial counts with the error.
Confidence: verified-by-reading
```

```
ID: new-telemetry-5
File: crates/melt-telemetry/src/bridge.rs:142-146 and :165-171
Severity: medium
Kind: correctness
Problem: The bridge throws away the `sampled` flag of an incoming `traceparent`, and `context_of` always answers `sampled: true`.
Failure scenario: Reproduced. A root span with `traceparent = "00-4bf9...4736-00f0...02b7-00"` (not sampled) gives the outgoing header `00-4bf9...4736-<span>-01`. The span is also recorded. A caller's choice not to sample is reversed for every hop after melt.
Suggested fix: Keep `sampled` in `SpanData`, inherit it from the local parent or the remote context, and return it from `context_of`.
Confidence: reproduced
```

```
ID: new-telemetry-6
File: crates/melt-telemetry/src/bridge.rs:195-203 (also :57-63 and :178-182)
Severity: medium
Kind: correctness
Problem: `traceparent` and `otel.kind` have their special meaning only when given as string values at span creation. Recorded later, or given with `?` or `%`, they behave differently or silently fall back.
Failure scenario: Reproduced. `info_span!("late", traceparent = Empty, otel.kind = Empty)` followed by `record(...)` gives a new random trace, no parent, kind 1, and the raw header stored as the attribute `traceparent`. `otel.kind = ?k` with `k = "server"` gives kind 1, because the Debug form carries quotes. A server that builds its request span before it reads the headers never joins the caller's trace, and nothing reports it.
Suggested fix: Handle both names in `on_record` while the span has no local parent, and strip quotes from Debug text before matching.
Confidence: reproduced
```

```
ID: new-telemetry-7
File: crates/melt-telemetry/src/bridge.rs:81-83
Severity: low
Kind: correctness
Problem: A float field that is NaN or infinite becomes JSON `null`, because `json!(v)` cannot hold it.
Failure scenario: Reproduced. `info_span!("nan", v = f64::NAN)` gives attributes `{"v":null}`. A ratio with a zero divisor is stored as null with no hint of why.
Suggested fix: Store non-finite floats as the strings `"NaN"`, `"inf"`, `"-inf"`.
Confidence: reproduced
```

```
ID: new-telemetry-8
File: crates/melt-telemetry/src/scrub.rs:480-492
Severity: low
Kind: correctness
Problem: Keys are scrubbed into a new map, so two keys that both scrub to `[redacted]` collide and one value is lost.
Failure scenario: Reproduced. `{"a@b.co": 1, "c@d.co": 2}` becomes `{"[redacted]": 2}`. A per-user counter map loses all entries but one.
Suggested fix: Add a suffix to a scrubbed key that already exists, for example `[redacted]#2`.
Confidence: reproduced
```

```
ID: new-telemetry-9
File: crates/melt-telemetry/src/scrub.rs:17-45 and :57-60
Severity: low
Kind: coherence
Problem: The sensitive key list matches by substring, so standard OpenTelemetry attribute names lose their values, which conflicts with the claim that rows follow the OTLP model and its semantic conventions (docs/plan.md:24, model.rs:3-5).
Failure scenario: Reproduced. `server.address`, `client.address`, `session.id`, `gen_ai.usage.input_tokens` (a number) and `cardinality` all become `"[redacted]"`. A span for a database call can never show which host it called.
Suggested fix: Add an allowlist of exact semantic-convention names that is checked before the substring list.
Confidence: reproduced
```

```
ID: new-telemetry-10
File: crates/melt-telemetry/src/exporter.rs:87-91 and :155-157
Severity: low
Kind: correctness
Problem: `start` clamps `batch` to the store limit but not to `capacity`, so a batch larger than the capacity turns the size trigger off.
Failure scenario: `capacity: 3, batch: 1000` (the values the crate's own test at tests/episodes.rs:247-251 uses). The queue can never reach 1000 rows, so `queue.len() >= batch` is never true. Rows are written only on the interval or on `flush`, and rows are dropped in between.
Suggested fix: Clamp `batch` to `min(capacity, MAX_BATCH)` in `start`.
Confidence: verified-by-reading
```

```
ID: new-telemetry-11
File: crates/melt-telemetry/tests/episodes.rs:234-239
Severity: low
Kind: correctness
Problem: The shutdown part of the exporter test reads `stats()` before `shutdown()` and asserts on that copy, so it cannot see rows dropped during shutdown.
Failure scenario: If shutdown dropped rows, `stats_before.dropped` would still be 0. Only the row count check at line 238 guards the behaviour. No test covers shutdown while the database is down, which is where new-telemetry-2 lives.
Suggested fix: Add a test that shuts down against a closed port and bounds the time taken.
Confidence: verified-by-reading
```

```
ID: new-telemetry-12
File: crates/melt-telemetry/Cargo.toml:3, docs/decisions.md:70-71 and :76, docs/architecture.md:9, docs/engineering-plan.md:41, docs/deps.md
Severity: low
Kind: coherence
Problem: Several documents describe a melt-telemetry that does not exist.
Failure scenario: (a) The manifest description says "OTLP receiver, on-disk store, cross-tier trace query, emit layer". The crate has no receiver and no on-disk store, and lib.rs says "No collector". (b) decisions.md:70-71 says the `opentelemetry` crates are bought for the bridge and is not marked superseded by decisions.md:164, which says no OpenTelemetry crate is used. (c) decisions.md:76 says the module docs state that non-ASCII addresses are not matched. The module docs state no gaps and scrub.rs:603-608 tests that they are matched. (d) architecture.md:9 says all tiers emit into one store, and engineering-plan.md:41 says probes write "over the API". No crate or example outside melt-telemetry builds a `TelemetryLayer` or an `Exporter`, and no ingest API exists. (e) deps.md has a `serde_json` line for melt-auth and melt-data only, while melt-telemetry, melt-probe and melt-test depend on it directly.
Suggested fix: Correct the manifest description, mark the older decision superseded, and add "not built yet" next to the architecture claims.
Confidence: verified-by-reading
```

```
ID: new-probe-1
File: crates/melt-probe/src/run.rs:60
Severity: low
Kind: correctness
Problem: `JsonEquals` compares `serde_json::Value`s, where the integer 1 and the float 1.0 are not equal.
Failure scenario: Reproduced. A check `JsonEquals("/n", json!(1.0))` against the body `{"n":1}` fails with "value at "/n" is not the expected one". A service that changes `1` to `1.0` in its output raises a false outage.
Suggested fix: Compare numbers by value (`as_f64`) when both sides are numbers.
Confidence: reproduced
```

```
ID: new-probe-2
File: crates/melt-probe/src/def.rs:90-105, crates/melt-probe/src/run.rs:71-77
Severity: low
Kind: correctness
Problem: `MaxLatency` has no validation, so a probe whose only check is a latency budget counts as having a check while it accepts any response.
Failure scenario: `checks: [MaxLatency(10 s)]`, `timeout: 10 s`. The target answers HTTP 500 in 20 ms. `judge` compares the latency only, so the run is `ok: true` with span status 1. `MaxLatency(0)` is also accepted and can only pass on a zero reading.
Suggested fix: Require a budget above zero and below the timeout, and require at least one check that reads the response.
Confidence: verified-by-reading
```

```
ID: new-probe-3
File: crates/melt-probe/src/def.rs:62-73
Severity: low
Kind: correctness
Problem: The URL rule says "with a host" but only refuses an empty rest or a leading `/`.
Failure scenario: `https://?x=1`, `https://:8080/p`, `https://user:pw@/p` and `https://#f` all pass `problems()` and reach the transport with no host. A tab character also passes, because only space, CR, LF and NUL are refused.
Suggested fix: Split the authority off first and require a non-empty host after the userinfo and before the port.
Confidence: verified-by-reading
```

```
ID: new-probe-4
File: crates/melt-probe/Cargo.toml:3, docs/architecture.md:42, docs/engineering-plan.md:64
Severity: low
Kind: coherence
Problem: The manifest and the architecture document describe probe executables of three kinds (API, HTTP, Chromium over CDP), and none exists.
Failure scenario: The crate is a library with a `Transport` trait and no implementation outside the test `Fake`. It has no binary, and no other crate depends on it. lib.rs lists all of this as "Not built yet", but architecture.md:42 does not.
Suggested fix: Mark the three kinds as planned in architecture.md and change the manifest description to "probe core".
Confidence: verified-by-reading
```

```
ID: new-test-1
File: crates/melt-test/src/fixtures.rs:101-105 and :141-151
Severity: medium
Kind: correctness
Problem: Headers are a list in memory and a JSON object on disk, so repeated header names collapse to the last one and the order changes.
Failure scenario: Reproduced. A response with two `Link` headers, an `ETag` and a `Content-Type` records four headers. After `to_json` and `from_json` it holds three, sorted by name, with the first `Link` value gone. `Fixture::load(path) == recorded` is false. The round trip test at line 469 uses one header, so it cannot see this.
Suggested fix: Store headers as a JSON array of `[name, value]` pairs.
Confidence: reproduced
```

```
ID: new-test-2
File: crates/melt-test/src/shape.rs:31-35 and :69-81
Severity: medium
Kind: correctness
Problem: An array that is empty in the live response removes every item path, and drift reports each one as a breaking removal.
Failure scenario: Reproduced. The fixture recorded `{"items":[{"id":1}]}`. The live API returns `{"items":[]}`. Drift is `Removed("$.items[]")` and `Removed("$.items[].id")`, both `breaking()`. The API has not changed. The other direction (recorded empty, live filled) reports `Added`, which is not breaking.
Suggested fix: Skip item paths under an array that is empty on either side.
Confidence: reproduced
```

```
ID: new-test-3
File: crates/melt-test/src/fixtures.rs:94 and :290-292
Severity: medium
Kind: correctness
Problem: `record` scrubs once and `check_dir` requires the body to be a fixed point of the scrubber, and the scrubber is not idempotent.
Failure scenario: Reproduced. A body of `{"note":"4111111111111111 4111111111111111"}` is stored as `{"note":"4111111111111111 [redacted]"}`. `check_dir` on the file that `record` just wrote answers "the body holds data the scrubber removes". A card number is on disk, and `melt fixtures check` fails on a fresh recording. A fuzz of 200000 short strings found 29 inputs where a second scrub changes the text. The root is prior finding telemetry-2.
Suggested fix: In `record`, scrub until the value stops changing (with a small bound), and return an error if it does not settle.
Confidence: reproduced
```

```
ID: new-test-4
File: crates/melt-test/src/fixtures.rs:284-288
Severity: low
Kind: correctness
Problem: Staleness is judged in seconds and reported in whole days, so the message contradicts itself at the boundary.
Failure scenario: Reproduced. A fixture recorded 30 days and 1 second ago gives "recorded 30 days ago, so it is stale (the limit is 30)".
Suggested fix: Report "more than 30 days ago", or round the age up.
Confidence: reproduced
```

```
ID: new-test-5
File: crates/melt-test/src/shape.rs:28 and :33
Severity: low
Kind: correctness
Problem: Paths join keys with `.` and mark arrays with `[]` without escaping, so a key that holds those characters collides with a nested path.
Failure scenario: Reproduced. Recorded `{"a":{"b":1}}`, live `{"a":{"b":1},"a.b":"x"}`. Drift reports `TypeChanged` at `$.a.b` from number to number and string. The true change is an added key, which is not breaking.
Suggested fix: Escape `.`, `[` and `]` inside keys, or quote each key in the path.
Confidence: reproduced
```

```
ID: new-test-6
File: crates/melt-test/src/fixtures.rs:94-95, crates/melt-test/src/shape.rs:1-2
Severity: low
Kind: coherence
Problem: A fixture's stored body does not have the fixture's stored shape, which conflicts with the shape module's claim that same-shape responses are interchangeable for a test.
Failure scenario: Reproduced. A body with `"password": 12345` is stored with `"password": "[redacted]"` and shape `number`. `drift_against` run on the fixture's own body reports `TypeChanged` at `$.password`. A test that replays the fixture parses a string where the live API sends a number. Nothing can check a fixture file against its own shape.
Suggested fix: Keep the type when redacting (a number becomes 0, a string becomes `[redacted]`) inside fixtures.
Confidence: reproduced
```

```
ID: new-test-7
File: crates/melt-test/src/fixtures.rs:310-321, crates/melt-test/src/lib.rs:3-6, scripts/verify.sh:15-16
Severity: low
Kind: coherence
Problem: The crate doc says it "refuses fixtures older than 30 days" and replays them, but `Replay::load` takes no clock and checks nothing but the format.
Failure scenario: A fixture recorded a year ago, or one with a hand-added `authorization` header, loads and replays. The age, future date, scrub and allowlist rules live only in `check_dir`, which only `melt fixtures check` calls. `scripts/verify.sh` runs `lint-tests` and does not run `fixtures check`.
Suggested fix: Give `Replay::load` a `now` argument and make it run the `check_dir` rules.
Confidence: verified-by-reading
```

```
ID: new-test-8
File: docs/architecture.md:48, docs/engineering-plan.md:70
Severity: low
Kind: coherence
Problem: The documents list conformance suites, HTTP interception, replay and recovery harness, twin harness and property helpers for melt-test, and the crate holds the fixture recorder, the shape diff and the lint only.
Failure scenario: lib.rs names HTTP interception and the refresh job as not built. The conformance suites and the harnesses are not named anywhere as missing. The adversarial PII suite that engineering-plan.md:70 puts in melt-test lives in `crates/melt-telemetry/tests/pii_adversarial.rs`.
Suggested fix: List what is built and what is planned for melt-test in architecture.md.
Confidence: verified-by-reading
```

## Checked and found sound

- Span parent and child links: `span.parent()` covers contextual and explicit parents, and a local parent wins over a header (bridge.rs:160-176).
- Span close timing: the row is emitted in `on_close`, children hold the parent open, and `span_end` guards a backward clock.
- Exporter wake-ups: the writer checks `due` again before each wait, so a notify sent while it is writing is not lost. `flush` waits on both the queue and `in_flight`.
- Store SQL: column order, casts and placeholder numbering match the DDL. 1000 rows by 12 columns stays under the bind limit. `on conflict do nothing` accepts duplicate keys inside one statement.
- `Streak`: no off-by-one. Threshold 0 and 1 both fire on the first failure. A success resets the count and fires `Recovered` once.
- Probe trace link: the header carries the probe span's own id, so app spans hang under it.
- The two `safe_url` copies are logically the same. They share the prior defect and have not drifted.

## Files read

- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/Cargo.toml
- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/src/lib.rs
- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/src/bridge.rs
- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/src/exporter.rs
- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/src/model.rs
- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/src/scrub.rs
- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/src/store.rs
- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/src/trace.rs
- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/tests/episodes.rs
- /drive2/home/lucas/superfield/melt/crates/melt-telemetry/tests/pii_adversarial.rs
- /drive2/home/lucas/superfield/melt/crates/melt-probe/Cargo.toml
- /drive2/home/lucas/superfield/melt/crates/melt-probe/src/lib.rs
- /drive2/home/lucas/superfield/melt/crates/melt-probe/src/def.rs
- /drive2/home/lucas/superfield/melt/crates/melt-probe/src/run.rs
- /drive2/home/lucas/superfield/melt/crates/melt-probe/src/streak.rs
- /drive2/home/lucas/superfield/melt/crates/melt-test/Cargo.toml
- /drive2/home/lucas/superfield/melt/crates/melt-test/src/lib.rs
- /drive2/home/lucas/superfield/melt/crates/melt-test/src/fixtures.rs
- /drive2/home/lucas/superfield/melt/crates/melt-test/src/lint.rs
- /drive2/home/lucas/superfield/melt/crates/melt-test/src/shape.rs
- Supporting reads, in part: docs/code-review/2026-09-29-full-review.md (section for these crates), docs/architecture.md, docs/decisions.md, docs/engineering-plan.md, docs/deps.md, docs/plan.md, docs/blueprint/conformance.yaml (entries that name these crates), scripts/verify.sh, crates/melt-core/src/config.rs (`require`), crates/melt-pg/src/conn.rs, proto.rs and pool.rs (`query`, `extended`, `affected`, `get`), crates/melt-cli/src/main.rs (the `lint-tests` and `fixtures check` commands)
