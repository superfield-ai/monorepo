# ETL: the melt-etl feature split

Status: built in feature `melt-etl-source-without-pg`. Crate: `melt-etl`.

This note covers how melt-etl splits into a part that needs a database and a part that does not. The runner, the sink, the journal, and reconciliation are described in the crate's own module docs.

## Rule

A worker has no database and no way to get one (blueprint WORKER-P-001). An ingest worker still needs to list a source. So the sources build without Postgres, and only the part that writes needs it.

## The `store` and `imap` features

melt-etl has two features, `store` and `imap`, both on by default.

| Part | Modules | Needs `store` |
| --- | --- | --- |
| The source contract | `source`: `Source`, `Cursor`, `Fetched`, `Item`, `SourceError`, `VecSource` | no |
| The token source contract | `source`: `TokenSource`, `TokenPage`, `Continuation`, `TokenError`, `token_digest` | no |
| The adapters | `http` (`HttpApiSource`, `ItemFetcher`, `fetch_item`, `fetch_content`), `graph` (`GraphDeltaSource`), `csv`, and `imap` with the `imap` feature | no |
| The runner's settings | `config`: `Config`, `Budget`, `PoisonPolicy`, and `HttpApiSource::check_runner_config`, the overlap check | no |
| The runner, the raw sink, and reconciliation | `runner`, `store`, `reconcile` | yes: melt-pg and melt-cred (the KMS) |

`store` turns on melt-pg and melt-cred. melt-etl takes melt-http with default features off, so melt-http's `auth` feature, and melt-auth with its Postgres stores, stay out too (`docs/design/http.md`, Features).

`imap` turns on async-imap and compiles the `imap` module. async-imap brings pin-utils, which RUSTSEC-2026-0441 marks unmaintained. A consumer that ingests no mail turns `imap` off and has no async-imap and no pin-utils in its tree. One that ingests mail with default features off adds `features = ["imap"]` (`docs/decisions.md`, 2026-11-13, "the IMAP source moves behind an `imap` feature").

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

- The URL follows the source's trust rule: `https` with `trust_pem` or the opt-in `trust_public_roots` (never both), or plain `http` to a loopback host. Any other URL is `Failed`, and no request is sent. The token provider and the timeout are the source's.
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

## The Microsoft Graph delta source

Status: built in feature `melt-etl-graph-delta-source` (`docs/decisions.md`, 2026-11-13). Blueprint rules ETL-X-006, ETL-P-002, ETL-P-004, ETL-P-006, ETL-D-005 and ETL-D-008.

`melt_etl::graph::GraphDeltaSource` reads a drive's `/drives/{id}/root/delta` feed. It is a `TokenSource`, so `Runner::run_tokens` runs it, not `Runner::run`. A `GraphDeltaConfig` names the Graph base URL, the drive id, `trust_pem` or the opt-in `trust_public_roots` for the public Graph endpoint, and a `melt_http::TokenProvider` such as `melt_http::oauth::ClientCredentials`.

The token cursor:

- ETL-X-006 refuses page numbers. A provider token names a point in the change stream, not a page, so it is an allowed item-level cursor.
- A token cannot be compared, so the journal keeps its own commit sequence in `etl_journal.committed_pos`. The sealed token sits beside it in `etl_token_journal`. A commit is refused unless it names the committed sequence as its predecessor (ETL-P-002).
- With no token, a run starts a full round. Each page's `@odata.nextLink` is committed with the page, so a budget can stop a long first sync and the next run resumes. The `@odata.deltaLink` that ends a round is committed, and the run ends. The next run asks for only what changed.
- A page is the unit of commit. `Budget::max_items` may be passed by up to one page. Under `PoisonPolicy::Halt`, nothing of a page with a poison item is kept.

The resync epoch:

- The epoch is the drive id plus a resync generation in `etl_token_streams`, written `<drive id>:r<generation>`.
- A 410 Gone, or an error naming `resyncRequired`, fails the run as `SourceError::Contract`. Nothing of that response is committed. The generation goes up by one.
- The next run opens the new epoch with no token and does a full round. The old epoch's rows are kept.

The overlap rule:

- A token has no position to step back from. `GraphDeltaSource::check_runner_config` and `Runner::run_tokens` refuse `Config.overlap` above 0.
- The delta feed returns every change since the token. A replayed token is absorbed by the item id, `<drive id>:<item id>:<cTag or eTag>`, so ETL-D-005's optional overlap window is not used.
- Replaying a token returns the current state of each changed item, not every intermediate version. That is the consistency limit of a delta feed under ETL-P-006.

Other rules:

- A deleted item lands as an item. Its payload is the element with its `deleted` facet, and its version is `deleted` when Graph sends no tag.
- Only `GET` is sent, through the one attempt loop, with the 401 fresh-token retry. A link must keep the base URL's scheme, host and port.
- No error, report or ledger row carries a link, only a short digest.
- Reconciliation level 3 is refused (`TokenSource::enumerate_round`). Levels 1 and 2 hold.

The sharing `Prefer` header (feature `melt-etl-graph-delta-sends-sharing-prefer`, `docs/decisions.md`, 2026-12-14):

- Every delta `GET` carries `Prefer: deltashowsharingchanges, hierarchicalsharing` by default. That covers the start URL, each `@odata.nextLink` and each `@odata.deltaLink`. The value is the public const `melt_etl::graph::GRAPH_DELTA_PREFER`.
- Why: a SharePoint library the app reads through a grant by list or by item (`Sites.Selected` with `Lists.SelectedOperations.Selected` or `ListItems.SelectedOperations.Selected`) answers a delta round without it with the drive root alone, once per page. That looks like an empty library. With the header the round lists every item the app may read.
- `GraphDeltaConfig::prefer` holds the value. Set another value to send it verbatim, or `None` to send no `Prefer`. `check()` refuses an empty value and any byte that is not legal in an HTTP header value, such as CR or LF.
- With the header the feed leaves the drive root item out. The source does not invent one. A caller that rebuilds paths reads the root id from `GraphDeltaSource::root_item_id`, which GETs `{base_url}/drives/{drive_id}/root` through the same attempt loop and trust rule. No error carries its URL.
- `fetch_content`, its redirect hop and `root_item_id` send no `Prefer`. `HttpApiSource` and `fetch_item` send none either.

Proof: `tests/graph_delta.rs` runs against a fake Graph drive on 127.0.0.1 and real Postgres. Its sharing-gated mode lists only the root without the header. The defeat runs are in `docs/decisions.md`, 2026-11-13 and 2026-12-14.

## Downloading a file through a redirect

Status: built in feature `melt-etl-graph-content-follows-redirect-without-bearer` (`docs/decisions.md`, 2026-11-20).

Microsoft Graph serves a drive item's file at `/drives/{drive-id}/items/{item-id}/content`. It answers 302 with a short-lived pre-authenticated URL on another host. `fetch_item` fails every 3xx, so melt-etl has a second call for this:

| Call | Use |
| --- | --- |
| `source.fetch_content(item_id, cap)` on a `GraphDeltaSource` | A drive item's file, by its Graph `id`. |
| `fetcher.fetch_content(url, cap)` on an `ItemFetcher` | Any URL that redirects once to a pre-authenticated download. |

The rules:

- The first URL is fetched like `fetch_item`: the same trust rule, token provider, attempt loop and byte cap.
- On 301, 302, 303, 307 or 308 the `Location` is fetched once, with no `Authorization` header, under its own attempt loop and the same cap.
- A missing or relative `Location`, one with another scheme than the first URL, or one that fails the trust rule is `Failed`. No request is sent to it.
- A second redirect is `Failed`. At most one hop is followed, and the bearer reaches only the first URL.
- A 401 from the download host is `Failed` at once. No fresh token is asked for.
- No `Failed` string carries the `Location`, only its `token_digest`.
- `melt_http::Client` follows no redirect. Only `fetch_content` does.

In production the download host is a public SharePoint host, so the source needs `trust_public_roots`.

Proof: `tests/fetch_redirect.rs` runs two in-process servers on 127.0.0.1 that record each request's `Authorization` header, on a test clock. It needs no database. The defeat runs are in `docs/decisions.md`, 2026-11-20.

## A worker turns `store` off

A database-free worker depends on melt-etl like this:

```toml
melt-etl = { version = "0.2.0", default-features = false }
```

That turns `imap` off too. A worker that reads mail writes `default-features = false, features = ["imap"]`. It lists a source and checks a runner `Config` against it. It hands what it read to a service that holds the database, which runs the runner. The worker never links the runner.

## Proof

`tests/no_store_probe.rs` in melt-etl runs `cargo tree` and `cargo test` on `crates/melt-etl/no-store-probe`. The probe is its own Cargo workspace that takes melt-etl with default features off, so no other crate can turn `store` back on through feature unification. The test fails if melt-pg, melt-cred, melt-auth, melt-data, melt-queue, or melt-runtime is in the probe's tree, if async-imap or pin-utils is (the probe has `imap` off), or if the probe does not build or its tests fail. The probe keeps its own `Cargo.lock`, and both commands run offline and locked. When a melt-etl or melt-http dependency changes, copy the root `Cargo.lock` into the probe and run `cargo tree --offline` there once.

Defeat run, 4 November 2026: importing `melt_pg` from `src/http.rs` again makes the probe fail to build (`unresolved import melt_pg`), and `the_probe_builds_and_its_tests_pass_without_the_store` fails.

Defeat run, 13 November 2026: making async-imap a non-optional dependency of melt-etl again puts pin-utils back in `cargo tree -p melt-etl --no-default-features -i pin-utils`, and both probe tests fail, because the probe's locked tree no longer matches.
