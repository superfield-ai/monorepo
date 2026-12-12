# Debugging with `melt telemetry`

**Status:** recipe of record, 21 October 2026. Reader: an AI agent debugging a Melt or Superfield system from a symptom (a failing test, a deploy id, an error message, a slow page), usually without a trace id. Design and tables: [design/telemetry.md](design/telemetry.md).

## The rules every command follows

- One JSON object on standard output. `schema` is `melt.telemetry/1`. `command` names the command.
- Read only. A tenant caller (`--tenant T`) sees that tenant and nothing else. Text is scrubbed again on read.
- Inside `--budget-bytes` (default 8192, least 1024). Rows that did not fit are counted in `omitted`. `next_cursor` and `next_command` continue the list: run `next_command`, or pass `--cursor` back. A cursor is an offset into a fixed order (severity, then time, then id).
- Every item has `next`: the exact command to run for more detail. Durations are in `*_ms`. Times are UTC ISO 8601.
- Exit codes: 0 results, 3 none, 2 a bad request, a refusal, or a database failure. `trace <id> --raw` keeps its old codes (1 not found, 3 refused).
- The database comes from melt-pg's keys, `MELT_DB_CREDENTIALS` and `MELT_DB_*` ([design/pg.md](design/pg.md), "Connection settings"). By default (`MELT_DB_CREDENTIALS` unset or `ccsd-broker`) `MELT_DB_HOST` is the CCSD Postgres broker's socket directory and `MELT_DB_PORT` the number in its socket name. A broker-only host needs no password, and a set `MELT_DB_PASSWORD` is refused. Only the lower-security opt-in `MELT_DB_CREDENTIALS=ccsd-env-lower-security` takes `MELT_DB_PASSWORD` and connects to Postgres over TCP. The roles come from `MELT_OPERATOR_SCOPES` and must include `telemetry.read`. On a broker-only host the operator reads through a read-only role and a broker of its own, which `melt deploy` provisions from a `telemetry_readers:` entry ([design/deploy.md](design/deploy.md), "An operator's telemetry reader"): as the entry's `owner_uid`, run `MELT_DB_HOST=<the entry's broker endpoint> MELT_DB_PORT=<its socket> MELT_DB_USER=<its role> MELT_DB_NAME=<its database> MELT_OPERATOR_SCOPES=telemetry.read melt telemetry top`. That role reads schema `episodes` and nothing else.

## The recipe

1. `melt telemetry top`: the ten most urgent error groups of the last hour, by service and error type. Run it first.
2. `melt telemetry explain <next>`: take the `next` of the top row. It names the first failing span, the path, the cause, what dominated the time, and what changed.
3. `melt telemetry trace <trace-id>`: the tree, when the report is `inconclusive` or you need the shape.
4. `melt telemetry changes --service S`: deployments, restarts and rollbacks, when explain points at a change.
5. `melt telemetry top --by host --filter fingerprint=<id>`: where one error is happening, in one call. Swap `host` for `version`, `tenant`, `container`, `route` or `user`. It ranks by count unless you pass `--rank-by`.
6. `melt telemetry metrics <name> --service S --since 1h`: resource use as a series summary (count, min, max, latest) with the exemplar traces to `explain`.

`melt telemetry findings [--since D] [--service S]` lists error clusters, latency outliers and orphan calls from the spans themselves. `top` also shows the latency outliers and orphan calls, as their own `kind`, when you group by service and error type only. `melt telemetry search` finds traces when you have a filter and no id.

The samples below come from the test fixture of `anomaly/crates/anomaly/tests/agent_commands.rs`: a deploy of `db`, then `db` runs out of pool connections and the checkout fails.

## `top`

`melt telemetry top [--by host,container,tenant,version,user,service,route,error_type] [--since D] [--rank-by urgency|count|rate|new|spread] [--filter key=value] [--min-severity S] [--limit N]`. The default is `--by service,error_type --rank-by urgency --limit 10 --since 1h`. Each error row has the urgency `score` and its `parts`, `count`, `rate_per_min`, `trend` (rising, flat, falling, new), `first_seen`, `last_seen`, distinct `users`, `tenants` and `hosts` (a string like `256+` is a floor), one example trace and `next`.

```json
{"by":["service","error_type"],"command":"top","items":[{"count":4,"example_span":"0000000000000004","example_trace":"0000000000000000000000000000032a","fingerprint":"ef4a766a1a82db54","first_seen":"2027-01-15T07:30:07Z","hosts":3,"key":{"error_type":"PoolError","service":"db"},"kind":"error","label":"pool.acquire: pool exhausted after #s","last_seen":"2027-01-15T07:50:05Z","next":"melt telemetry explain 0000000000000000000000000000032a","rate_per_min":0.07,"tenants":1,"trend":"new","urgency":{"parts":{"growth":10,"newness":20,"recency":0,"severity":15,"spread":2,"steady_noise":0},"score":47},"users":0},{"count":1,"example_trace":"0000000000000000000000000000032a","fingerprint":"ec71185f120d17d7","first_seen":"2027-01-15T07:30:07Z","kind":"latency","label":"pool.acquire","last_seen":"2027-01-15T07:30:07Z","max_ms":2200.0,"median_ms":10.0,"next":"melt telemetry explain 0000000000000000000000000000032a","samples":4,"service":"db","threshold_ms":40.0}],"next_cursor":null,"omitted":0,"rank_by":"urgency","rollup_rows_read":5,"schema":"melt.telemetry/1","shown":2,"until":"2027-01-15T08:00:30Z","window":"1h"}
```

## `findings`

```json
{"command":"findings","items":[{"count":4,"example_trace":"0000000000000000000000000000032a","fingerprint":"ef4a766a1a82db54","first_seen":"2027-01-15T07:30:07Z","kind":"error","label":"pool.acquire: pool exhausted after #s","last_seen":"2027-01-15T07:50:05Z","next":"melt telemetry explain 0000000000000000000000000000032a","service":"db"},{"count":1,"example_trace":"0000000000000000000000000000032a","fingerprint":"ec71185f120d17d7","first_seen":"2027-01-15T07:30:07Z","kind":"latency","label":"pool.acquire","last_seen":"2027-01-15T07:30:07Z","max_ms":2200.0,"median_ms":10.0,"next":"melt telemetry explain 0000000000000000000000000000032a","samples":4,"service":"db","threshold_ms":40.0}],"next_cursor":null,"omitted":0,"schema":"melt.telemetry/1","shown":2,"until":"2027-01-15T08:00:30Z","window":"1h"}
```

## `search`

`melt telemetry search [--service S] [--status error] [--min-duration D] [--attr key=value] [--text T] [--since D] [--limit N] [--cursor C]`. It takes the `top` dimensions as filters too: `--host`, `--container`, `--version`, `--deployment`, `--user`, `--route`, `--project`, `--error-type`, or `--filter dim=value`. Newest first. Default window 24 hours, default 20 traces.

```json
{"command":"search","items":[{"duration_ms":10.0,"failing_spans":1,"first_error":"pool exhausted after 9s","kind":"trace","next":"melt telemetry explain 00000000000000000000000000000334","root":"pool.acquire","services":["db"],"spans":1,"start":"2027-01-15T07:50:05Z","trace_id":"00000000000000000000000000000334"},{"duration_ms":10.0,"failing_spans":1,"first_error":"pool exhausted after 9s","kind":"trace","next":"melt telemetry explain 00000000000000000000000000000335","root":"pool.acquire","services":["db"],"spans":1,"start":"2027-01-15T07:49:05Z","trace_id":"00000000000000000000000000000335"}],"next_cursor":"c2","omitted":2,"order":"newest first","schema":"melt.telemetry/1","shown":2,"window":"1d","next_command":"melt telemetry search --since 1d --limit 2 --status error --cursor c2"}
```

## `explain`

`melt telemetry explain <trace-id|span-id>`. Built without a model. Each item cites a `span_id`. `verdict` is `found` only when a failing span is on the critical path and nothing was unseen. Otherwise it is `inconclusive` and `unseen` says why: an orphan call whose parent was never stored (context not propagated), a truncated trace, or no failing span on the path. The failing span is the earliest-ending failing span on the critical path. The critical path runs from the root that ends last, into the child that ends last. `usage` appears when spans carry `container.cpu*`, `container.memory*`, `host.cpu*`, `host.memory*` or `process.memory*` attributes. `metric` items name a series of the trace's hosts that crossed a threshold in the trace's window (`system.memory.available` below 256 MiB, `system.filesystem.available` below 1 GiB, `container.cpu.throttled_time` or `container.memory.oom_kills` rising), each with `next`. `deployment`, `restart` and `rollback` items are the changes of the involved services in the 24 hours before the trace. `history` counts the same fingerprint in the 7 days before.

```json
{"command":"explain","items":[{"kind":"failing_span","name":"pool.acquire","next":"melt telemetry search --service db --status error","on_critical_path":true,"service":"db","span_id":"0000000000000004","text":"pool.acquire in db is the first failing span on the critical path"},{"elided":0,"kind":"path_from_root","next":"melt telemetry trace 0000000000000000000000000000032a --summary","span_id":"0000000000000004","spans":[{"name":"GET /checkout","service":"api","span_id":"0000000000000001"},{"name":"db.query","service":"db","span_id":"0000000000000003"},{"name":"pool.acquire","service":"db","span_id":"0000000000000004"}]},{"exception.message":"pool exhausted after 5s","exception.type":"PoolError","kind":"error","next":"melt telemetry trace 0000000000000000000000000000032a --full","span_id":"0000000000000004","status_message":"pool exhausted after 5s"},{"kind":"dominant_latency","name":"pool.acquire","next":"melt telemetry search --service db --min-duration 2200ms","self_ms":2200.0,"service":"db","share_pct":84,"span_id":"0000000000000004","text":"pool.acquire spent 2200 ms of its own time, 84% of the 2600 ms trace","trace_ms":2600.0},{"attributes":{"container.memory.usage":734003200,"host.cpu.utilization":0.93},"kind":"usage","next":"melt telemetry changes --service api --since 24h","service":"api","span_id":"0000000000000001"},{"commit":"abc1234","deployment_id":"dep-77","kind":"deployment","next":"melt telemetry trace 00000000000000000000000000000320","result":"ok","service":"db","span_id":"0000000000001f41","time":"2027-01-15T05:00:05Z","version":"2.4.0"},{"fingerprint":"ef4a766a1a82db54","first_seen":null,"kind":"history","last_seen":null,"next":"melt telemetry top --by host --filter fingerprint=ef4a766a1a82db54","prior_count":0,"span_id":"0000000000000004","text":"fingerprint ef4a766a1a82db54 was not seen in the 7 days before this trace: it is new","window_days":7}],"next_cursor":null,"omitted":0,"schema":"melt.telemetry/1","shown":7,"trace_id":"0000000000000000000000000000032a","unseen":[],"verdict":"found"}
```

## `trace`

`melt telemetry trace <trace-id> [--summary|--full|--raw]`. `--summary` (the default) is the tree in display order: failing subtrees first, then start time. `critical` marks the critical path. `self_ms` is the span's duration minus the time its children cover. Three or more siblings with the same name, service and outcome (off the critical path) collapse into one `calls` row with `x`: an N+1 reads `x 214` in one row. Logs of failing spans follow the tree. `--full` has every span and every log, paged by the budget. `--raw` prints today's flat object with OTLP column names, with no `schema`, no budget and no cursor.

```json
{"command":"trace","critical_path_ms":1000.0,"duration_ms":1000.0,"failing_spans":1,"items":[{"critical":true,"depth":0,"duration_ms":1000.0,"kind":"span","name":"GET /orders","next":"melt telemetry explain 0000000000000001","self_ms":20.0,"service":"api","span_id":"0000000000000001","status":"ok"},{"critical":true,"depth":1,"duration_ms":260.0,"error":"template failed: [redacted]","kind":"span","name":"render","next":"melt telemetry explain 0000000000000004","self_ms":260.0,"service":"api","span_id":"0000000000000004","status":"error"},{"critical":false,"depth":1,"duration_ms":700.0,"kind":"span","name":"load orders","next":"melt telemetry explain 0000000000000003","self_ms":272.0,"service":"api","span_id":"0000000000000003","status":"ok"},{"depth":2,"failing":0,"first_span_id":"0000000000000064","kind":"calls","max_ms":2.0,"name":"SELECT orders","next":"melt telemetry explain 0000000000000064","self_ms":428.0,"service":"db","spans_below":0,"status":"ok","total_ms":428.0,"x":214},{"body":"render crashed","kind":"log","next":"melt telemetry explain 0000000000000004","severity":"ERROR","span_id":"0000000000000004","time":"1970-01-01T00:00:01Z"}],"next_cursor":null,"omitted":0,"orphans":0,"schema":"melt.telemetry/1","services":["api","db"],"shown":5,"spans":218,"trace_id":"00000000000000000000000000000384","truncated":false,"view":"summary"}
```

## `changes`

`melt telemetry changes [--service S] [--since D]`: the `melt.runtime.deploy`, `restart` and `rollback` spans, with `version` (`service.version`), `commit` (`vcs.ref.head.revision`) and `deployment_id` (`deployment.id`). Newest first. Default window 24 hours.

```json
{"command":"changes","items":[{"commit":"abc1234","deployment_id":"dep-77","kind":"deployment","next":"melt telemetry trace 00000000000000000000000000000320","result":"ok","service":"db","span_id":"0000000000001f41","time":"2027-01-15T05:00:05Z","version":"2.4.0"}],"next_cursor":null,"omitted":0,"schema":"melt.telemetry/1","shown":1,"until":"2027-01-15T08:00:30Z","window":"1d"}
```

## Worked scenarios

`crates/melt-telemetry/tests/debug_scenarios.rs` plays this recipe against recorded faults: `findings --since 1h`, then `explain` on the `next` of the first error row, then `trace <id> --summary`, then `changes --service S`. Four commands, `--budget-bytes 4096` each, at most 16 KB in all. Each scenario names its cause from one attribute. The test strips that attribute and the scenario must fail.

| Symptom | What names the cause | Attribute it needs |
| --- | --- | --- |
| A slow request that ends in a statement timeout (N+1) | `explain` `error` item and the `calls` row of `trace`: `x 213` of one query | `db.query.summary` |
| A host out of memory | `explain` `metric` item | `system.memory.available` |
| A worker run killed | `explain` `usage` item of the worker | `container.memory.oom_kills` |
| Errors start after a release | `explain` `history` (`prior_count` 0), then `changes` `version` and `deployment_id` | `service.version` on the deploy span |
| The trace is split | `explain` is `inconclusive`. `unseen` names the orphan span, its service and the parent that was never stored | the parent span id the caller sent |
| A client error | `explain` `failing_span` is the server span, with its `error` item | `exception.type` on the server span |

For `top`, the same test fixes these answers, at 1000 and at 100000 raw spans, with the same rollup rows read: urgency puts a rare new error on twelve tenants first, and `--rank-by count` puts a loud flat one first. `top --by host`, `--by version`, `--by tenant` (operator only) and `--by user` find the bad one in the first row of the second call, inside 4 KB. These need `host.name`, `service.version`, `tenant.id` and `enduser.pseudo.id`.

## When it is not enough

- `inconclusive` with an orphan call: the caller did not pass `traceparent`. Find the parent service with `search --service <caller> --since 1h`, then fix the propagation.
- An empty `top` (exit 3): widen `--since`, lower `--min-severity`, or check the tenant with `--tenant`.
- A `truncated` trace: raise `--max-rows`, or read it in pages with `--full`.
- The rollup keeps 30 days. `--since` beyond that finds nothing.
