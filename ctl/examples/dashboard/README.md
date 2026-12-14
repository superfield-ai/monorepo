# Plan dashboard

A live web view of the forgectl plan DAG: what is done, what is ready to pick
up, and which groups are blocked behind which. It is a read-only observer — it
never mutates the plan.

```sh
bun run examples/dashboard/server.ts            # this repo
bun run examples/dashboard/server.ts ../a ../b  # several repos
bun run examples/dashboard/server.ts --help     # arguments, env vars, endpoints
# → http://0.0.0.0:8787/
```

Every repo path is checked before the server listens. A path that does not
exist, or where `forgectl tree-status` finds no plan, stops the server with
exit 1 and one `error: <path>: <reason>` line per bad path. It does not serve
a dashboard for the paths that did resolve.

## Why this example exists

The dashboard is not the point. What it costs is the point.

The Bun server reads the CLI's JSON and shares a single live snapshot per
project across browsers. It needs a forgectl build that supports
`dashboard-view` and optionally reads `workctl queue --json` for “Up next”.
When the queue is unavailable, the dashboard displays forgectl's listing
order and labels it as such.

## How it works

The initial HTML carries only the compact Overview. It includes the active
feature rows and groups, claim state, recent completions from the last 24
hours, and archive counts. Criteria, full problem statements, test plans,
handoffs, and raw CI output stay out of the live payload.

- Overview renders progress, readiness, recent completions, and dependencies.
- Features uses the live rows. Enabling Completed groups fetches the archive
  month index and one month. Picking another month fetches its rows.
- CI fetches the summary, distinct failures, and one page of recorded runs
  when selected. Paging requests ten rows. The server shares the parsed CI
  report across requests and caches it for 30 seconds.
- Selecting a feature fetches its full specification and CI totals. An open
  detail refreshes when its specification changes.

The server polls `forgectl dashboard-view overview`, `forgectl show --json`,
and the workctl queue at the configured interval. It compares stable state
before publishing SSE patches. The browser derives display-only claim
countdowns from timestamps. Forgectl still determines when a claim expires.
The server uses the browser's version to send a patch, a synced event, or
the compact overview on connection. If a proxy buffers SSE, the browser polls
conditionally and receives an empty 304 when the overview is unchanged.

Use `forgectl export` when backing up or moving the full plan.

## Recently done

The same row shape as the in-progress panel, over a 15 min / 1 hour / 24 hour
window. The window auto-selects the tightest one with anything in it, so a quiet
stretch widens the view instead of showing an empty box; clicking one pins it.
Labels refresh every second, so "3 min ago" stays true between patches.

Completion comes directly from `forgectl dashboard-view overview`: `completed_at` is the instant
work finished, `completion_outcome` says whether it merged or was closed as
wontfix, and `completion_source` distinguishes an established value from a
resolver fallback marked `guessed`. An unthawed archive slot reports an
`unknown` source until its file is read. `completion_resolution` is `exact`
when the timestamp is known to the second and `month` when only the archive
slot is known. The dashboard preserves those distinctions: guessed values are
labelled as such, and month-resolution values are never rendered as precise
relative times.

The dashboard does not inspect either git repository for completion dates.
forgectl's resolver owns that derivation and the dashboard reads the resolver's result.

## The state code

Five treatments, one meaning each, applied identically everywhere — ledger
ticks, stat tiles, both graphs, pills, row glyphs and filters. Only four carry a
colour; the fifth is the absence of one, and that is the important part.

| | State | Means | Derived from |
|---|---|---|---|
| 🟢 green | complete | done, or deliberately not doing | `Merged`, `Wontfix` |
| 🔵 blue | in progress | claimed, being worked right now | `InProgress` |
| ⬜ filled neutral | ready for an agent | unblocked and fully specced — startable today | in `show`'s ready list, and has criteria + a test plan |
| ⬚ no colour | queued | correctly waiting its turn behind the DAG | everything else that is specced |
| 🟠 orange | needs a human | an agent cannot start it, and upstream progress will never change that | no acceptance criteria and no test plan |

**Waiting on a dependency is not blocking.** That distinction is the whole
point of the code. A feature queued behind an upstream group is fine: the
upstream work is on the plan and an agent will do it. Painting those orange
says "look here" about 19 features nobody needs to look at, and buries the ones
that matter.

What an agent genuinely cannot get past is a feature with **no acceptance
criteria and no test plan**. The loop is `show-feature` → read its criteria and
test plan → implement; with neither, there is nothing to build against and
nothing to verify. Writing them is a spec act, and a person makes that call. So
orange means "your move", and nothing else does.

On this plan that gives 21 complete, 1 in progress, 14 ready, 19 queued, and 9
needing a human — every feature in exactly one state, and 3 of 14 groups orange
rather than 7. The nine are all `Proposed` with zero criteria.

One of them is worth calling out because it contradicts the tool: `capture-work`
appears in `show`'s **ready** list, but has no criteria and no test plan.
It is also the head of a chain — `trunk-guard` and `plugin-trunk-hygiene` depend
on it, and the whole `fctl-defects` group sits behind its group. So the single
highest-leverage human action on this plan is to spec it, and a dashboard that
called it "ready" because the tool did would have hidden that.

Groups take the most advanced state inside them, except that unspecced work
outranks "queued": those specs need writing whether or not the group's turn has
come.

The features listing opens filtered to whatever is **in progress**; with nothing in
progress it opens on what an agent could **start right now**, and only shows
everything when the plan has neither. Picking a filter by hand overrides that
for the session. There is no separate "ready" table — the one thing it carried that the listing
did not was `forgectl`'s pick order, which is now a `#n` badge on the row.

**What is in flight, not what is "next".** `forgectl next` names a single NEXT,
which reads as "one thing is up next" on a plan where five workers are already
running — and on this plan its pick is itself already claimed. So the panel above the dependency graph lists everything actually in progress —
one full-width row each, labelled with its claimant — and falls back to a single
next pick only when nothing is running at all. The rows are neutral: six tinted
cards read as six alerts, and the state pill already says what they are. When
`next` returns a task somebody already holds, it says so rather than
presenting it as available.

**One detail view, for any task.** What used to be a fixed "Next up" card is a
modal that opens for whatever you click: a feature row, a CI job row, or a card
in the activity panel. The next task is the first one you tend to
want, not a different kind of thing, so it gets a `next pick` pill inside the
same view rather than a section of its own — and never while it is being worked. The modal carries the problem
statement, group and pick position, branch, dependencies, CI verdict,
touchpoints, acceptance criteria, test plan and the agent handoff note — and
for an unspecced task, it says why no agent can start it. It is a native
`<dialog>`, so Escape, focus trapping and the backdrop come from the platform,
and it repaints in place when a patch arrives while it is open.

Risk is drawn in plain grey on purpose. It is a different axis, and giving it a
colour would make the code ambiguous.

## CI

forgectl records one CI result per feature branch — verdict, head sha, and the
raw command output — and keeps **no run history**. So this section is a snapshot of
the last recorded run per branch, not a timeline, and it says so on the page
rather than implying a history it does not have.

The server parses stored logs on demand and sends totals and distinct problems.

**Deduplicated failures.** One row per distinct problem, not one per
occurrence. The same compile error on six branches is one row listing six
features, ordered by blast radius. Signatures are normalised first — absolute
paths, `line:col`, durations, hex addresses, shas and "due to N previous
errors" are all stripped — so the same failure on two machines collapses
instead of appearing twice. Failing test names are *not* stripped: those are
the identity of the problem, not noise. Kinds are ranked `test`, `panic`,
`compile`, `error`, `warning`.

The live plan has no red run right now, so that path would ship unexercised.
`ci.test.ts` covers it with fixtures from two machines carrying the same two
problems at different paths and line numbers:

```sh
bun test examples/dashboard
```

The same command also runs `browser.test.ts`, a Playwright test that drives
the served page in a real browser: it loads the page and asserts no console
errors, injects a mutated plan snapshot into `window.render` to prove
ungrouped in-progress features get visible blue ticks (with the stuck marker)
in the ledger, guards the `renderDag`/`downstream` helpers, and injects
synthetic multi-layer group and feature fixtures — well past the old
14-group hand-tuned table's ceiling, with edges that deliberately skip
several layers — to assert geometrically, from the rendered SVG, that
`dag-layout.js`'s layout never overlaps a node with another node or routes
an edge through one. It needs a
dashboard server running (it talks to `DASHBOARD_URL`, default
`http://localhost:8787`), Playwright resolvable at `PLAYWRIGHT_PATH` (falling
back to the hermes agent install), and browsers already in
`~/.cache/ms-playwright`. With the server up in one shell:

```sh
bun test examples/dashboard/browser.test.ts
```

**One thing the section surfaces that the tool does not.** A CI verdict bound to
a commit that is no longer the branch head is shown as `stale`, not `passed` —
it is not evidence about the branch as it stands, which is the
`gate-sha-binding` concern.

Test totals are parsed from the stored logs rather than read from
`ci_tests_collected` / `ci_tests_executed`, which forgectl leaves at zero on
every branch.

CI takes the same state code as everything else: green passing, orange needs a
human (failed, or stale), no colour for a branch never run.

## Endpoints

| Path | |
|---|---|
| `/` | the dashboard |
| `/events` | SSE stream. Accepts `?since=<version>`, honours `Last-Event-ID`. Emits `plan` (full), `patch` (delta), `synced` (already current), `planerror`, `planok`, and `: ping` every 15s |
| `/api/plan` | compact overview JSON, with conditional requests via ETag |
| `/api/section?view=ci&page=0` | CI summary, distinct errors, and one page of recorded runs |
| `/api/section?view=history` | available archive months, or rows for `&month=YYYY-MM` |
| `/api/feature?id=<feature>` | one feature's full details |
| `/healthz` | poll health and connected client count |

## Configuration

| Env | Default | |
|---|---|---|
| `PORT` | `8787` | listen port |
| `HOST` | `0.0.0.0` | listen address; use `127.0.0.1` to keep it local |
| `POLL_MS` | `5000` | how often to re-read the plan |
| `FORGECTL_BIN` | — | override the binary |
| `WORKCTL_BIN` | — | override the `workctl` binary that answers `queue --json` |

Binary resolution follows `AGENTS.md`: `$FORGECTL_BIN`, then `forgectl` on
`PATH`; `$WORKCTL_BIN`, then `workctl` on `PATH`, else no queue. Never a build under `target/` — a half-built binary would take the
dashboard down with the workflow.

## Notes

There is no authentication. Bound to `0.0.0.0` it serves the full roadmap —
problem statements, touchpoints and all — to anyone who can reach the port.

This is deliberately not a cargo example. The repo root is a package, so
`examples/dashboard/main.rs` would become an auto-discovered example target
swept into `cargo build --all-targets` — the command the clippy merge gate runs
— and an HTTP/SSE server would drag a dependency tree into that gate for
something no other target needs. A Bun script stays out of the Rust build
entirely, which is the same argument as the rest of this file: the observer
should cost the observed nothing.

The dependency graph draws incomplete features only, one node per feature with a
status pill (done, in progress, ready, specced, needs spec). It is laid out by the algorithm in `public/dag-layout.js`: a layered
(Sugiyama-style) DAG layout, computed from the plan's actual dependency edges
rather than a hand-maintained coordinate table. Nodes are assigned to layers
by longest-path depth, ordered within each layer by iterated barycentre
passes to cut down edge crossings, and edges that skip more than one layer
get a chain of dummy waypoints so they route through the gap between nodes
instead of over them. That last part is a structural guarantee, not a side
effect of the crossing-minimisation heuristic: every row in every layer
belongs to exactly one occupant, so an edge segment only ever travels at the
y of a row it owns, and it can never cut through an unrelated node's box.

A **Highlight group** dropdown above the graph is the only control. Picking a
group draws its features in the highlight colour and dims every other node, so
the group's place in the dependency graph is visible. There is no group view and
no show-completed switch. Static assets are served with
`Cache-Control: no-store`, so a reload always gets the current code after a
deploy — the browser can never keep serving a stale `app.js` or
`dag-layout.js`.

This replaced an earlier version where group positions and edge routes were a
hand-maintained table (`LAYOUT`/`EDGES` in `public/app.js`) tuned for the
~14 groups the plan had at the time. It stopped scaling well before the plan
reached today's 20+ groups and 100+ features: every new group needed someone
to re-tune the table by hand to keep the picture legible, and features were
never in the table at all. A new group or feature now just works — it is
placed and routed from the dependency graph with no layout edits.

Every incomplete feature is drawn, whether or not it carries a dependency
edge, so the graph always holds the same work as the In progress and Up next
panels. A feature with no open dependency sits in the first column. Edges to
features that are already done are not drawn. The caption says how many of the
drawn features are linked and how many are independent. With no open work at
all, the graph is hidden and the caption says so.

### Unblocked but claimed

`forgectl show --json` marks each feature `ready`, `claimed` (unblocked, but
another caller holds it), `spinning`, `blocked` or `done`. "Up next" lists the
ready picks first and the unblocked-but-claimed features after them, labelled
`claimed`, so the list is never empty while unblocked work exists. A forgectl
older than `show` (owner decision, 31 October 2026) is read through
`show-plan` text, which cannot name claimed work, so that list stays empty.
