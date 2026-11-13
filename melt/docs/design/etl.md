# ETL: the melt-etl feature split

Status: built in feature `melt-etl-source-without-pg`. Crate: `melt-etl`.

This note covers how melt-etl splits into a part that needs a database and a part that does not. The runner, the sink, the journal, and reconciliation are described in the crate's own module docs.

## Rule

A worker has no database and no way to get one (blueprint WORKER-P-001). An ingest worker still needs to list a source. So the sources build without Postgres, and only the part that writes needs it.

## The `store` feature

melt-etl has one feature, `store`, on by default.

| Part | Modules | Needs `store` |
| --- | --- | --- |
| The source contract | `source`: `Source`, `Cursor`, `Fetched`, `Item`, `SourceError`, `VecSource` | no |
| The adapters | `http` (`HttpApiSource`, `ItemFetcher`, `fetch_item`), `csv`, `imap` | no |
| The runner's settings | `config`: `Config`, `Budget`, `PoisonPolicy`, and `HttpApiSource::check_runner_config`, the overlap check | no |
| The runner, the raw sink, and reconciliation | `runner`, `store`, `reconcile` | yes: melt-pg and melt-cred (the KMS) |

`store` turns on melt-pg and melt-cred. melt-etl takes melt-http with default features off, so melt-http's `auth` feature, and melt-auth with its Postgres stores, stay out too (`docs/design/http.md`, Features).

With default features, every melt-etl API is where it was. `melt_etl::runner::Config` and `melt_etl::Config` still name the same type.

## Fetching one item's body

Status: built in feature `melt-etl-fetch-item-with-source-retry`. Blueprint rules ETL-P-004 and ETL-D-005.

A Melt app often lists items through `HttpApiSource`, then downloads each item's body in a queue task. melt-etl does that download, so no app writes its own attempt loop.

| Call | Use |
| --- | --- |
| `ItemFetcher::new(&cfg)`, then `fetcher.fetch_item(url, cap)` | Many items: the fetcher keeps one connection pool. |
| `source.fetch_item(url, cap)` on an `HttpApiSource` | The source's own transport. |
| `melt_etl::http::fetch_item(&cfg, url, cap)` | One item, with a one-off transport. |

Each returns an `ItemBody`: `Fetched(bytes)`, `OverCap(declared length)`, or `Failed(reason)`. The rules it carries come from the source's `HttpApiConfig`:

- The URL follows the source's trust rule: `https` with `trust_pem`, or plain `http` to a loopback host. Any other URL is `Failed`, and no request is sent. The token provider and the timeout are the source's.
- A transport error, a timeout, HTTP 429 and any 5xx are retried. The wait doubles from `backoff_base` up to `backoff_cap`. A `Retry-After` in seconds replaces the backoff, capped by the same `backoff_cap`. After `max_attempts` tries the call is `Failed`.
- Any other 4xx fails at once, with no retry.
- A body over `cap` is `OverCap`. It is never read whole into memory. A declared `Content-Length` over the cap is refused before the body is read, and a body with no length stops being read once it passes the cap. It is not retried.
- Only `GET` is sent. The call blocks, so run it on a blocking thread.

The list path and `fetch_item` run every request through one attempt loop, `ItemFetcher::with_retry` in `src/http.rs`. There is no second copy of the retry rules.

Proof: `tests/fetch_item.rs` runs each rule against an in-process HTTP server on a test clock. It needs no database.

Defeat run, 5 November 2026: making the loop retry a 404 (`retried_status` in `src/http.rs`) fails `a_404_fails_after_one_attempt_with_no_retry` and `the_source_and_the_one_off_call_share_the_same_policy`.

## The bearer token

Status: built in feature `melt-http-client-credentials-token` (`docs/decisions.md`, 2026-11-13).

The HTTP source takes its bearer token from a `melt_http::TokenProvider` (`docs/design/http.md`, "Token providers"):

- `HttpApiConfig::token_provider` names the provider, such as `melt_http::oauth::ClientCredentials` for a Microsoft Graph source. The app turns on melt-http's `oauth` feature itself. melt-etl uses only the trait, so its database-free build is unchanged.
- `HttpApiConfig::bearer` still takes a fixed token, wrapped in `melt_http::StaticToken`. A config that sets both is refused.
- Each try of the list path and `fetch_item` asks the provider for the token. A provider that cannot give one fails the call: the provider has its own retry bound.
- On a 401 under a provider that refreshes, the adapter calls `invalidate()` and retries that request once, at once and outside `max_attempts`. A second 401 is `SourceError::Unavailable` on the list path and `ItemBody::Failed` from `fetch_item`, and is never retried again. A 401 under a fixed token is not retried, as before.
- The runner commits nothing of a page that failed this way, so the cursor stays where it was.

Proof: `tests/token_provider.rs` (no database) and the `token_` tests in `tests/http_api.rs` (Postgres). Defeat run, 13 November 2026: with the 401 retry removed, the stale-token tests in both files fail.

## A worker turns `store` off

A database-free worker depends on melt-etl like this:

```toml
melt-etl = { version = "0.1.0", default-features = false }
```

It lists a source and checks a runner `Config` against it. It hands what it read to a service that holds the database, which runs the runner. The worker never links the runner.

## Proof

`tests/no_store_probe.rs` in melt-etl runs `cargo tree` and `cargo test` on `crates/melt-etl/no-store-probe`. The probe is its own Cargo workspace that takes melt-etl with default features off, so no other crate can turn `store` back on through feature unification. The test fails if melt-pg, melt-cred, melt-auth, melt-data, melt-queue, or melt-runtime is in the probe's tree, or if the probe does not build or its tests fail. The probe keeps its own `Cargo.lock`, and both commands run offline and locked. When a melt-etl or melt-http dependency changes, copy the root `Cargo.lock` into the probe and run `cargo tree --offline` there once.

Defeat run, 4 November 2026: importing `melt_pg` from `src/http.rs` again makes the probe fail to build (`unresolved import melt_pg`), and `the_probe_builds_and_its_tests_pass_without_the_store` fails.
