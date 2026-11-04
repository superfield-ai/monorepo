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
| The adapters | `http` (`HttpApiSource`), `csv`, `imap` | no |
| The runner's settings | `config`: `Config`, `Budget`, `PoisonPolicy`, and `HttpApiSource::check_runner_config`, the overlap check | no |
| The runner, the raw sink, and reconciliation | `runner`, `store`, `reconcile` | yes: melt-pg and melt-cred (the KMS) |

`store` turns on melt-pg and melt-cred. melt-etl takes melt-http with default features off, so melt-http's `auth` feature, and melt-auth with its Postgres stores, stay out too (`docs/design/http.md`, Features).

With default features, every melt-etl API is where it was. `melt_etl::runner::Config` and `melt_etl::Config` still name the same type.

## A worker turns `store` off

A database-free worker depends on melt-etl like this:

```toml
melt-etl = { version = "0.1.0", default-features = false }
```

It lists a source and checks a runner `Config` against it. It hands what it read to a service that holds the database, which runs the runner. The worker never links the runner.

## Proof

`tests/no_store_probe.rs` in melt-etl runs `cargo tree` and `cargo test` on `crates/melt-etl/no-store-probe`. The probe is its own Cargo workspace that takes melt-etl with default features off, so no other crate can turn `store` back on through feature unification. The test fails if melt-pg, melt-cred, melt-auth, melt-data, melt-queue, or melt-runtime is in the probe's tree, or if the probe does not build or its tests fail. The probe keeps its own `Cargo.lock`, and both commands run offline and locked. When a melt-etl or melt-http dependency changes, copy the root `Cargo.lock` into the probe and run `cargo tree --offline` there once.

Defeat run, 4 November 2026: importing `melt_pg` from `src/http.rs` again makes the probe fail to build (`unresolved import melt_pg`), and `the_probe_builds_and_its_tests_pass_without_the_store` fails.
