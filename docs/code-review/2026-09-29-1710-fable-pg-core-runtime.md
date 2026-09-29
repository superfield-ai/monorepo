# melt-core, melt-pg, melt-runtime

Note on the prior review's line numbers: they are not random. The prior reviewer numbered lines across several files joined together. For `conn.rs` subtract 263 (the length of `proto.rs`). For `pool.rs` subtract 465. For `tests/tls.rs` subtract 259. For `containers_only.rs` subtract 443. The `proto.rs` numbers are already correct.

## Prior findings verdicts

| id | verdict | real file:line | evidence |
|---|---|---|---|
| pg-1 | CONFIRMED | `crates/melt-pg/src/conn.rs:360,362` (parsers at `:414-441`), `crates/melt-pg/src/proto.rs:99-108` | `parse_columns(&m.body)?` and `parse_row(&m.body)?` return from `collect` with no drain and no `broken = true`. `startup` sends only `user` and `database`. |
| pg-2 | CONFIRMED | `crates/melt-pg/src/conn.rs:246` (SASL final at `:277-285`) | `0 => return Ok(())` runs with no check that `verify_server` ever ran, or that `scram_client` is set. |
| pg-3 | CONFIRMED | `crates/melt-pg/src/pool.rs:134-145`, `crates/melt-pg/src/conn.rs:310,353` | `Drop for Pooled` pushes any non-broken connection to `idle`. The `Z` body (transaction status byte) is never read. |
| pg-4 | CONFIRMED | `crates/melt-pg/src/conn.rs:378-405` | The loop calls `proto::read_message` directly, not `self.read()`, so line 400 returns the error without setting `broken`. `Ok(_) => continue` at `:391` restarts the full timeout for each non-notification message. |
| pg-5 | CONFIRMED | `crates/melt-pg/src/conn.rs:171`, `crates/melt-pg/src/pool.rs:80-85` | `TcpStream::connect((host, port))` has no timeout. The pool does `st.open += 1` before it connects. |
| pg-6 | CONFIRMED | `crates/melt-pg/src/conn.rs:356-366` | `rows` is reset only on `T`. An INSERT sends no `T`, so its `C` overwrites `rows.tag` while the SELECT rows stay. |
| pg-7 | CONFIRMED | `crates/melt-pg/src/conn.rs:367` | Tag `G` falls into `_ => {}`. The client then blocks in `read`. With `timeout: None` it blocks forever. |
| pg-8 | CONFIRMED | `crates/melt-pg/src/proto.rs:89,141` (also `:121`) | `(self.buf.len() as i32) + 4`, `v.len() as i32`, `data.len() as i32`. Only reachable above 2 GiB. |
| pg-9 | CONFIRMED | `crates/melt-pg/tests/tls.rs:137-138`, `:65-69` | `assert!(!e.to_string().contains(&impostor.password))` checks the error text only. The wrong-name check is `matches!(.., Err(Io(_)) | Err(Tls(_)))`. |
| pg-10 | CONFIRMED | `crates/melt-runtime/tests/testpg.rs:27,20`, `crates/melt-runtime/src/testpg.rs:201-206` | `let _ = sweep_orphans;` only names the function. `sweep_orphans` removes every container with the label. `assert_eq!(count_labelled(), before + 1)` counts containers from every process on the host. |
| pg-11 | CONFIRMED | `crates/melt-runtime/tests/containers_only.rs:68`, `:94-98` | The filter is `l.contains(b) && !l.contains("forbid") && ...`. The helper check is `text.contains("melt_runtime::testpg")`. |

Totals: 11 confirmed, 0 wrong, 0 unclear. No prior finding exists for melt-core.

## New findings

```
ID: new-pg-1
File: crates/melt-pg/src/pool.rs:71-79
Severity: medium
Kind: correctness
Problem: `Pool::get` hands out an idle connection after checking only the `broken` flag, which is set by past I/O failures, so a connection the server closed while idle is returned as healthy.
Failure scenario: A pool holds 5 idle connections. Postgres restarts, or a firewall drops idle TCP sessions. The next 5 callers each get a dead connection. Each first query fails with `Closed` or `Io`. No caller in the workspace retries (for example `crates/melt-queue/src/views.rs:70` does `self.pool.get(self.wait)?.query(...)?`). The test at `crates/melt-pg/tests/pool.rs:40-53` pins this behaviour ("The next use fails, then the pool replaces it").
Suggested fix: On checkout of an idle connection, do a non-blocking peek of the socket (EOF or pending bytes means discard), or track an idle age limit and reconnect past it.
Confidence: verified-by-reading
```

```
ID: new-pg-2
File: crates/melt-pg/src/conn.rs:353,363-366
Severity: low
Kind: correctness
Problem: `batch_execute("commit")` returns `Ok` when the server actually rolled back, because Postgres answers COMMIT in a failed transaction with the tag `ROLLBACK` and no ErrorResponse, and the client checks neither the tag nor the ReadyForQuery status.
Failure scenario: A caller runs `begin`, a statement fails with 23505, the caller handles that error and carries on, then calls `commit`. melt-pg returns `Ok(Rows { tag: "ROLLBACK" })`. Every transaction helper in the workspace (`melt-data/src/flags.rs:171-183`, `melt-data/src/migrate.rs:214-217`, `melt-etl/src/runner.rs:248`, `melt-auth/src/recovery_flow.rs:340`) treats `Ok` as committed. This bites only when a body swallows a statement error. I did not find such a body in my unit.
Suggested fix: Add a `Connection::transaction` helper, or make a `commit` whose tag is `ROLLBACK` an error, and expose the ReadyForQuery status byte (this also fixes pg-3).
Confidence: verified-by-reading
```

```
ID: new-pg-3
File: crates/melt-pg/src/conn.rs:28-29,188,208
Severity: low
Kind: coherence
Problem: `PgError::Tls` is documented as "TLS was asked for and could not be set up", yet a failed certificate check is reported as `PgError::Io`, because `Stream::wrap` only builds the rustls state and the handshake runs lazily inside the first `send` of the startup message.
Failure scenario: A server presents a certificate from the wrong authority. rustls fails inside `write_all`. `send` maps the `io::Error` through `From<io::Error>` to `PgError::Io` (or `PgError::Closed` on EOF). A caller that matches on `PgError::Tls` to raise a security alert never sees it. It sees the same variant as a network blip. The tests accept `Io | Tls | Closed` for this reason (`tests/tls.rs:134-136`), which hides the mismatch.
Suggested fix: Drive the handshake to completion inside `Stream::wrap` (loop `complete_io` while `is_handshaking`) and map any failure there to `PgError::Tls`.
Confidence: verified-by-reading
```

```
ID: new-pg-4
File: crates/melt-pg/src/base64.rs:42-57
Severity: low
Kind: correctness
Problem: `decode` accepts non-canonical input where the unused low bits of the last symbol are not zero.
Failure scenario: `decode("Zh==")` returns `Some([102])`, the same bytes as the canonical `"Zg=="`. `decode("Zm9=")` returns `Some([102, 111])`, the same as `"Zm8="`. Two different strings decode to one value, so the SCRAM server signature check accepts a `v=` value that is not the exact string the server would send. The module test `rejects_bad_input` does not cover this case. The impact on SCRAM is small because the decoded bytes are still compared in full.
Suggested fix: After the loop, reject when `pad == 2 && n & 0xFFFF != 0` or `pad == 1 && n & 0xFF != 0`.
Confidence: reproduced (scratch build of the real `base64.rs`)
```

```
ID: new-pg-5
File: crates/melt-pg/src/pool.rs:68
Severity: low
Kind: correctness
Problem: `Instant::now() + wait` panics on overflow, so a caller that passes a very large wait to mean "wait forever" crashes the thread instead of waiting.
Failure scenario: `pool.get(Duration::MAX)` panics with "overflow when adding duration to instant" before it takes the lock. No caller passes `Duration::MAX` today.
Suggested fix: Use `Instant::now().checked_add(wait)` and treat `None` as no deadline.
Confidence: verified-by-reading
```

```
ID: new-pg-6
File: docs/engineering-plan.md:56,117 (code: crates/melt-pg/src/conn.rs:347-370)
Severity: low
Kind: coherence
Problem: The plan lists "COPY for bulk" as part of melt-pg and of milestone M1, the progress notes for M1 never list COPY as not done, and the code has no COPY support at all.
Failure scenario: A reader of the plan's M1 notes (lines 328-331) sees "Not done in M1 yet: TLS, the three role pools, ..." with no mention of COPY, and assumes bulk load exists. Calling `batch_execute("copy t from stdin")` hangs (prior finding pg-7).
Suggested fix: Add COPY to the "not built" list in the plan, and make the client return an error on `G`, `H`, or `W` until COPY exists.
Confidence: verified-by-reading
```

```
ID: new-core-1
File: crates/melt-core/src/config.rs:42
Severity: low
Kind: correctness
Problem: `Config::from_env` uses `std::env::vars()`, which panics when any variable in the environment holds bytes that are not valid Unicode.
Failure scenario: The process starts with an unrelated variable such as `LC_FOO=\xff`. `from_env` panics during `collect()`. The module promises "A missing or malformed key is an error before the service listens", yet here the result is a panic with no key name and no `ConfigError`. No crate calls `from_env` yet, so this waits for the first server binary.
Suggested fix: Use `std::env::vars_os()` and skip, or report as `ConfigError::Invalid`, any pair that fails `into_string()`.
Confidence: verified-by-reading
```

```
ID: new-core-2
File: crates/melt-core/src/config.rs:59-63,79-83,87
Severity: low
Kind: coherence
Problem: The three accessors disagree on what an empty value means: `require` treats it as missing, `parse_or` treats it as present and then fails with `Missing`, and `forbid` treats it as set.
Failure scenario: A manifest sets `MELT_POLL_MS=""`. `WorkerConfig::from_config` (`crates/melt-worker/src/config.rs:67`) calls `parse_or` with a default of 2000. The worker refuses to start with "missing required key MELT_POLL_MS", for a key that is optional and has a default. Separately, `DATABASE_URL=""` trips `forbid` although `require("DATABASE_URL")` would say the key is missing.
Suggested fix: Pick one rule (empty means absent) and apply it in `parse_or` and `forbid`, or return `Invalid` with the expected text from `parse_or`.
Confidence: verified-by-reading
```

```
ID: new-core-3
File: crates/melt-core/src/error.rs:4-5, crates/melt-core/src/service.rs:50-59
Severity: low
Kind: coherence
Problem: `Error` is documented as "the error type every melt crate converts into at its public boundary", and `Service` and `Lifecycle` as the service contract, yet no crate outside melt-core uses any of them.
Failure scenario: A grep of every `use melt_core::` line in the workspace finds only `Redacted`, `Config`, `ConfigError`, `ActorKind`, `AuditEntry`, `AuditResult`. Each crate has its own error enum (`PgError`, `QueueError`, `InitError`, `FlagError`, ...) with no `From` into `melt_core::Error`. `ActorType` and `Capability` are also unused. `docs/engineering-plan.md:55` also lists `AnalyticsEvent` and `TokenPayload` in melt-core, which do not exist. Line 291 of the plan says `AuditEntry` is still open, which is stale because it exists in `actor.rs:65-75`.
Suggested fix: Change the doc comment to say what is true today, and update lines 55 and 291 of the plan.
Confidence: verified-by-reading
```

```
ID: new-runtime-1
File: crates/melt-runtime/src/testpg.rs:24
Severity: low
Kind: coherence
Problem: The doc comment on `StartError::Unavailable` says "Tests may skip on this", which contradicts `docs/decisions.md:47-48`, the doc on `start()` at `testpg.rs:208-210`, and `tests/no_docker.rs`.
Failure scenario: A new test author reads the enum doc, matches on `Unavailable`, and returns early. The run passes with no database. The guard tests do not catch it, since the file still mentions `melt_runtime::testpg`.
Suggested fix: Replace the comment with "Docker is missing or refused. Tests must fail on this."
Confidence: verified-by-reading
```

```
ID: new-runtime-2
File: crates/melt-runtime/src/testpg.rs:7,201-206, crates/melt-runtime/src/testmail.rs:3-4
Severity: low
Kind: coherence
Problem: Module docs and `docs/engineering-plan.md:330` say `sweep_orphans` cleans up containers left by a crashed run, yet nothing in the workspace ever calls it.
Failure scenario: A test binary is killed with SIGKILL, or hits a test timeout, so `Drop` never runs. `--rm` only removes a container when it exits, and Postgres keeps running. The containers stay until someone removes them by hand. The only reference to the function is `let _ = sweep_orphans;` (prior finding pg-10 covers that the test is empty, not that there is no caller).
Suggested fix: Give each run a second label with the process id, sweep only containers whose owner process is gone, and call that sweep at the top of `TestPg::start`.
Confidence: verified-by-reading
```

```
ID: new-runtime-3
File: crates/melt-runtime/tests/containers_only.rs:90,94
Severity: low
Kind: correctness
Problem: The guard `postgres_tests_use_the_container_helper` only looks at files under `/tests/` and only triggers on the text `Connection::connect` or `Pool::new`, so other ways to open a connection are not guarded.
Failure scenario: A test file that uses only `Pool::with_tls(...)` is never checked. A `#[cfg(test)]` module inside `src/` is never checked (for example `crates/melt-pg/src/pool.rs:188-200` and `crates/melt-data/src/init.rs:229-237` both build `ConnectOptions` with host `127.0.0.1`). The ban list in the first guard has no entry for an IP literal, so `host: "127.0.0.1", port: 5433` passes both guards. `docs/decisions.md:49` says "Every test that opens a connection must use testpg".
Suggested fix: Trigger on `ConnectOptions` instead of the two call names, and scan `src/` test modules too.
Confidence: verified-by-reading
```

```
ID: new-runtime-4
File: crates/melt-runtime/src/testmail.rs:154-165
Severity: low
Kind: correctness
Problem: `deliver_raw` always appends `\r\n.\r\n` after the joined lines, so a message that already ends with CRLF gets one extra empty line added to its body.
Failure scenario: Input `"Subject: x\r\n\r\nbody\r\n"` is sent as `"Subject: x\r\n\r\nbody\r\n\r\n.\r\n"`. The stored message is 2 bytes longer than what the caller passed. `crates/melt-etl/tests/imap_greenmail.rs:65` passes such a message. Its checks use `contains`, so they pass today. A test that compares bytes or a hash of the raw message would fail. The doc says `raw` "is the whole RFC 5322 message".
Suggested fix: Strip one trailing `\r\n` from `raw` before the split.
Confidence: reproduced (scratch copy of the stuffing expression)
```

## Re-check of files the prior review called clean

- `escape.rs`: correct. `quote_ident` doubles `"` and refuses NUL. `quote_literal` doubles `'`, and uses `E'...'` with doubled backslashes only when a backslash is present, which is right for both values of `standard_conforming_strings`. One difference from libpq: libpq puts a space before `E`. Every caller (`melt-data/src/init.rs:94-96`, `melt-queue/src/views.rs:45`) has a space before the literal, so there is no bug today.
- `base64.rs`: one new finding (new-pg-4). Empty input, bad length, inner padding, and non-alphabet bytes are all handled correctly.
- `scram.rs`: the nonce check at `:63` is correct (prefix match plus strictly longer). The RFC 7677 vector passes through real code. Two small gaps with no live impact: `with_user` does not escape `=` and `,` in a user name (only tests call it, `Connection` uses an empty name), and an `m=` extension in server-first is ignored instead of refused.
- `tls.rs`: the config is correct. It uses an explicit root store, safe default versions, and no verifier override. The SSLRequest answer is read as one byte straight from the socket, so there is no buffered-bytes injection path. One new finding on error mapping (new-pg-3).
- `testmail.rs`: one new finding (new-runtime-4). The readiness check does a real login.

## Files read

All in full.

- `crates/melt-core/Cargo.toml`
- `crates/melt-core/src/lib.rs`
- `crates/melt-core/src/actor.rs`
- `crates/melt-core/src/config.rs`
- `crates/melt-core/src/error.rs`
- `crates/melt-core/src/redact.rs`
- `crates/melt-core/src/service.rs`
- `crates/melt-pg/Cargo.toml`
- `crates/melt-pg/src/lib.rs`
- `crates/melt-pg/src/escape.rs`
- `crates/melt-pg/src/base64.rs`
- `crates/melt-pg/src/scram.rs`
- `crates/melt-pg/src/tls.rs`
- `crates/melt-pg/src/proto.rs`
- `crates/melt-pg/src/conn.rs`
- `crates/melt-pg/src/pool.rs`
- `crates/melt-pg/tests/pool.rs`
- `crates/melt-pg/tests/tls.rs`
- `crates/melt-pg/tests/postgres.rs`
- `crates/melt-runtime/Cargo.toml`
- `crates/melt-runtime/src/lib.rs`
- `crates/melt-runtime/src/testpg.rs`
- `crates/melt-runtime/src/testmail.rs`
- `crates/melt-runtime/tests/containers_only.rs`
- `crates/melt-runtime/tests/testpg.rs`
- `crates/melt-runtime/tests/no_docker.rs`
- `docs/code-review/2026-09-29-full-review.md` (sections for these crates)
- `docs/code-review/2026-09-29-sampled-review.md`
- Matching lines of `docs/architecture.md`, `docs/decisions.md`, `docs/engineering-plan.md`, `docs/deps.md`
- Callers, read in part: `crates/melt-queue/src/lib.rs`, `crates/melt-queue/src/views.rs`, `crates/melt-data/src/init.rs`, `crates/melt-data/src/flags.rs`, `crates/melt-data/src/migrate.rs`, `crates/melt-worker/src/config.rs`, `crates/melt-etl/tests/imap_greenmail.rs`
