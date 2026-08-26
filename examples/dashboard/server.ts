#!/usr/bin/env bun
/**
 * forgectl plan dashboard — a live view of the plan DAG.
 *
 * Polls `forgectl export` and `forgectl show-plan` on an interval, and pushes a new
 * snapshot to every connected browser over SSE whenever the plan actually
 * changed. `export` carries the structured plan; `show-plan` carries the
 * readiness verdict and pick order, which are the tool's own judgement rather
 * than something this server should re-derive.
 */

import { resolve, join, basename } from "node:path";
import { existsSync } from "node:fs";
import { parseTestTotals, dedupeCiFailures, getClaimState, CLAIM_LEASE_SECS } from "./ci.ts";

const REPO_ROOT = resolve(import.meta.dir, "..", "..");
const PUBLIC_DIR = join(import.meta.dir, "public");
const PORT = Number(Bun.env.PORT ?? 8787);
const HOST = Bun.env.HOST ?? "0.0.0.0";
const POLL_MS = Number(Bun.env.POLL_MS ?? 5000);
const HEARTBEAT_MS = 15_000;

/** Binary resolution order is the one AGENTS.md documents. Never target/debug. */
function resolveBinary(): string {
  const explicit = Bun.env.FORGECTL_BIN;
  if (explicit) return explicit;
  const release = join(REPO_ROOT, "target", "release", "forgectl");
  if (existsSync(release)) return release;
  return Bun.which("forgectl") ?? "forgectl";
}
const FCTL = resolveBinary();

/* AGENTS.md: the plan is a sibling repo, <repo>.plan. Nothing in forgectl prints
   its location, so follow the documented convention and let it be overridden. */
const PLAN_REPO = Bun.env.PLAN_REPO ?? join(REPO_ROOT, "..", `${basename(REPO_ROOT)}.plan`);

async function git(cwd: string, ...args: string[]): Promise<string | null> {
  try {
    const p = Bun.spawn(["git", "-C", cwd, ...args], { stdout: "pipe", stderr: "ignore" });
    const [out, code] = await Promise.all([new Response(p.stdout).text(), p.exited]);
    return code === 0 ? out : null;
  } catch {
    return null;
  }
}

/* forgectl records no completion timestamp — `claimed_at` is the only time
   field on a feature. Two places do record one:

   - the plan repo, where every mutating command is exactly one commit, so
     `forgectl merge-feature <id>` carries the moment the tool recorded the merge;
   - the code repo, where a feature's merge_commit has a commit date.

   The plan repo is authoritative but only reaches back to the file-store
   migration; merge_commit covers some merges made before it. A feature
   completed before the file store and without a merge commit has no
   recoverable time anywhere, and is reported as unknown rather than guessed
   at — a made-up "done 3 minutes ago" is worse than an honest gap. */
const completedAt = new Map<string, number>();
const noTimeFor = new Set<string>();
let planScanKey = "";

async function refreshCompletionTimes(features: Record<string, any>) {
  const done = Object.entries(features).filter(([, f]) => DONE.has(f.status));
  const key = done.map(([id]) => id).sort().join(",");

  if (key !== planScanKey) {
    planScanKey = key;
    const log = await git(PLAN_REPO, "log", "--format=%ct%x00%s");
    if (log) {
      // Newest first, so the last write wins and that is the earliest commit
      // recording the feature as done.
      for (const line of log.split("\n")) {
        const [ct, subject = ""] = line.split("\u0000");
        // The commit subject is built from argv[0] verbatim (see
        // `subject_of` in crates/core/src/plan/mod.rs), so it records
        // whatever binary name was actually typed at the time — `fctl` for
        // every commit made before the rename, `forgectl` for every one
        // made after. Both prefixes have to match or the older history
        // silently loses its completion timestamp.
        let m = /^(?:fctl|forgectl) merge-feature (\S+)/.exec(subject);
        if (!m) {
          const w = /^(?:fctl|forgectl) set-status (\S+) wontfix/.exec(subject);
          if (w) m = w;
        }
        if (m) completedAt.set(m[1], Number(ct));
      }
    }
  }

  for (const [id, f] of done) {
    if (completedAt.has(id)) continue;
    const exportedTime = f.archivedAt ?? f.archived_at ?? f.completed_at;
    if (exportedTime) {
      completedAt.set(id, Number(exportedTime));
      continue;
    }
    if (noTimeFor.has(id)) continue;
    const sha = f.mergeCommit;
    const out = sha ? await git(REPO_ROOT, "log", "-1", "--format=%ct", sha) : null;
    const t = out && Number(out.trim());
    if (t) completedAt.set(id, t);
    else noTimeFor.add(id);
  }
}

async function forgectl(...args: string[]): Promise<{ out: string; err: string }> {
  const proc = Bun.spawn([FCTL, ...args], {
    cwd: REPO_ROOT,
    stdout: "pipe",
    stderr: "pipe",
  });
  const [out, err, code] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  if (code !== 0) throw new Error(`${FCTL} ${args.join(" ")} exited ${code}: ${err.trim()}`);
  return { out, err };
}

// ---------------------------------------------------------------- show-plan

type Ready = { id: string; risk: number; bumped: boolean };

/** show-plan is the authority on what is ready and in which order. */
function parseShowPlan(text: string) {
  const version = /^forgectl (\S+) \(([0-9a-f]+)\)/m.exec(text);
  const trunk = /^\s*trunk: (\S+)(?:\s+\((.+?)\)|\s+—\s+(.+?))?\s*$/m.exec(text);
  const trunkState = trunk ? (trunk[2] ?? trunk[3] ?? null) : null;

  // Walk lines rather than regex-slicing blocks: with the `m` flag a `$`
  // alternative would end the capture at the first line break, not the block.
  const lines = text.split("\n");
  const ready: Ready[] = [];
  const readyAt = lines.findIndex((l) => /^READY NOW \(\d+\)/.test(l));
  if (readyAt >= 0) {
    for (const line of lines.slice(readyAt + 1)) {
      if (!line.trim()) break;
      const m = /^\s+(\S+)\s+\[([^\]]+)\]\s+risk=(\d+)(\s+\(bumped\))?/.exec(line);
      if (!m) break;
      ready.push({ id: m[1], risk: Number(m[3]), bumped: Boolean(m[4]) });
    }
  }

  let next = null;
  const nextAt = lines.findIndex((l) => l.trim() === "NEXT");
  if (nextAt >= 0) {
    const head = /^\s+(\S+) \(risk (\d+)\)/.exec(lines[nextAt + 1] ?? "");
    const groupLine = lines
      .slice(nextAt + 1, nextAt + 8)
      .find((l) => /^\s+group \S+ '/.test(l)) ?? "";
    const g = /^\s+group (\S+) '(.*)' \(#(\d+)\/(\d+)\), pos (\d+)\/(\d+), deps_closed=(\w+), blocked=\[([^\]]*)\]/.exec(groupLine);
    if (head) {
      next = {
        id: head[1],
        risk: Number(head[2]),
        groupId: g?.[1] ?? null,
        groupIndex: g ? Number(g[3]) : null,
        groupCount: g ? Number(g[4]) : null,
        pos: g ? Number(g[5]) : null,
        posOf: g ? Number(g[6]) : null,
        depsClosed: g ? g[7] === "true" : null,
        blocked: g && g[8].trim() ? g[8].split(",").map((x) => x.trim()) : [],
      };
    }
  }

  return {
    version: version?.[1] ?? null,
    commit: version?.[2] ?? null,
    trunk: trunk?.[1] ?? null,
    trunkState,
    trunkClean: trunkState === "clean",
    ready,
    next,
  };
}

// ------------------------------------------------------------------ payload

const DONE = new Set(["Merged", "Wontfix"]);

async function snapshot() {
  const [exported, shown] = await Promise.all([forgectl("export"), forgectl("show-plan")]);
  const parsed = JSON.parse(exported.out);
  // Envelope is {schema_version, db}; older exports were just {db:…}.
  const db = parsed.db ?? parsed;
  // The version banner goes to stderr; the plan body to stdout.
  const plan = parseShowPlan(`${shown.err}\n${shown.out}`);

  const readyRank = new Map(plan.ready.map((r, i) => [r.id, i]));
  const bumped = new Set(plan.ready.filter((r) => r.bumped).map((r) => r.id));

  const groupOf: Record<string, string> = {};
  // Archived means filed under archive/YYYY/MM with an outcome. Export maps
  // file `completed_at` → `archived_at` on the model, so check both keys and
  // also `outcome` for forward-compat with a shape that emits it directly.
  const isArchivedFeature = (f: any) =>
    Boolean((f.archived_at ?? f.completed_at ?? f.outcome) && DONE.has(f.status));
  const groups = Object.entries(db.groups).map(([id, g]: [string, any]) => {
    // Export today: [{Feature: "id"}]. File shape: [{kind:"feature",id:"…"}].
    // Accept both so a future export switch doesn't silently empty every group.
    const kids: string[] = g.children
      .map((c: any) => {
        if (c && typeof c === "object") {
          if ("Feature" in c) return c.Feature;
          if ("Group" in c) return null; // groups don't belong in feature kids
          if (c.kind === "feature" && typeof c.id === "string") return c.id;
          if (typeof c.id === "string" && !c.kind) return c.id;
        }
        return null;
      })
      .filter((x: any): x is string => Boolean(x));
    kids.forEach((k) => (groupOf[k] = id));
    const done = kids.filter((k) => DONE.has(db.features[k]?.status)).length;
    return {
      id,
      name: g.name,
      goal: g.goal,
      deps: g.depends_on ?? g.dependsOn ?? [],
      kids,
      done,
      n: kids.length,
      archived: Boolean(g.archived_at ?? g.completed_at ?? g.outcome),
      archivedAt: g.archived_at ?? g.completed_at ?? null,
    };
  });

  const byId = new Map(groups.map((g) => [g.id, g]));
  for (const g of groups as any[]) {
    g.blockedBy = g.deps.filter((d: string) => {
      const dep = byId.get(d);
      return dep && dep.done < dep.n;
    });
    g.state = g.done === g.n ? "done" : g.blockedBy.length ? "blocked" : "open";
  }

  const ciRuns: Array<{ id: string; output: string }> = [];
  const features: Record<string, any> = {};
  for (const [id, f] of Object.entries(db.features) as [string, any][]) {
    const out: string = f.ci_output ?? f.ciOutput ?? "";
    if (out) ciRuns.push({ id, output: out });
    const totals = out ? parseTestTotals(out) : { suites: 0, passed: 0, failed: 0, ignored: 0 };
    const ciHead = f.ci_head_sha ?? f.ciHeadSha ?? null;
    const branchSha = f.branch_sha ?? f.branchSha ?? null;
    const ci = {
      ran: Boolean(ciHead),
      green: f.ci_checks_green ?? f.ciChecksGreen ?? false,
      headSha: ciHead,
      branchSha,
      // A verdict recorded against a commit that is no longer the branch head
      // is not evidence about the branch — see the gate-sha-binding feature.
      stale: Boolean(ciHead && branchSha && ciHead !== branchSha),
      behind: f.branch_behind ?? f.branchBehind ?? false,
      review: f.review_verdict ?? f.reviewVerdict ?? "None",
      mergeable: f.mergeable ?? false,
      // What forgectl recorded, versus what the stored log actually shows.
      collected: f.ci_tests_collected ?? f.ciTestsCollected ?? 0,
      executed: f.ci_tests_executed ?? f.ciTestsExecuted ?? 0,
      ...totals,
    };
    const isArchived = isArchivedFeature(f);
    const claim = getClaimState({
      claimed_by: f.claimed_by ?? f.claimedBy ?? null,
      claimed_at: f.claimed_at ?? f.claimedAt ?? null,
      status: f.status,
      archived_at: f.archived_at ?? f.completed_at ?? null,
    });
    features[id] = {
      ci,
      id,
      group: groupOf[id] ?? null,
      status: f.status,
      risk: f.risk,
      kind: f.kind,
      deps: f.dependencies ?? f.depends_on ?? [],
      problem: f.problem,
      branch: f.branch_name ?? f.branchName ?? id,
      claimed: f.claimed_by ?? f.claimedBy ?? null,
      claimedAt: f.claimed_at ?? f.claimedAt ?? null,
      claim,
      archived: isArchived,
      archivedAt: f.archived_at ?? f.completed_at ?? null,
      mergeCommit: f.merge_commit ?? f.mergeCommit ?? null,
      criteria: f.acceptance_criteria ?? f.criteria ?? [],
      testPlan: f.test_plan ?? f.testPlan ?? [],
      handoff: f.agent_handoff ?? f.handoff ?? null,
      spec: f.spec_quality ?? f.specQuality ?? null,
      parallelSafe: f.parallel_safe ?? f.parallelSafe ?? false,
      touch: f.expected_touchpoints ?? f.touchpoints ?? f.touch ?? [],
      ready: readyRank.has(id),
      rank: readyRank.get(id) ?? null,
      // `bumped` is reported via show-plan's "(bumped)" suffix, but the
      // feature's own `bumped_now` is the direct source — honour either.
      bumped: bumped.has(id) || Boolean(f.bumped_now ?? f.bumpedNow),
    };
  }

  await refreshCompletionTimes(features);
  let unknownDone = 0;
  for (const [id, f] of Object.entries(features) as [string, any][]) {
    if (!DONE.has(f.status)) continue;
    f.doneAt = completedAt.get(id) ?? f.archivedAt ?? null;
    if (f.doneAt === null) unknownDone++;
  }

  const all = Object.values(features);
  const activeFeatures = all.filter((f: any) => !f.archived);
  const archivedFeatures = all.filter((f: any) => f.archived);
  const activeDoneCount = activeFeatures.filter((f: any) => DONE.has(f.status)).length;
  const totalDone = all.filter((f: any) => DONE.has(f.status)).length;
  const totalMerged = all.filter((f: any) => f.status === "Merged").length;
  const totalWontfix = all.filter((f: any) => f.status === "Wontfix").length;
  const activeGroups = groups.filter((g: any) => !g.archived);
  const totalGroups = groups.length;

  const ran = all.filter((f: any) => f.ci.ran);
  const ciFailures = dedupeCiFailures(ciRuns);
  const ciSummary = {
    command: db.ci_command,
    branches: all.length,
    runs: ran.length,
    green: ran.filter((f: any) => f.ci.green).length,
    red: ran.filter((f: any) => !f.ci.green).length,
    neverRun: all.length - ran.length,
    stale: ran.filter((f: any) => f.ci.stale).length,
    suites: ran.reduce((a: number, f: any) => a + f.ci.suites, 0),
    passed: ran.reduce((a: number, f: any) => a + f.ci.passed, 0),
    failed: ran.reduce((a: number, f: any) => a + f.ci.failed, 0),
    ignored: ran.reduce((a: number, f: any) => a + f.ci.ignored, 0),
    distinctFailures: ciFailures.length,
  };

  return {
    generatedAt: Date.now(),
    meta: {
      version: plan.version,
      commit: plan.commit,
      trunk: plan.trunk,
      trunkState: plan.trunkState,
      trunkClean: plan.trunkClean,
      ci: db.ci_command,
      pollMs: POLL_MS,
      featuresTotal: activeFeatures.length,
      featuresDone: activeDoneCount,
      featuresArchived: archivedFeatures.length,
      allFeaturesTotal: all.length,
      totalDone,
      totalMerged,
      totalWontfix,
      totalGroups,
      groupsArchived: groups.filter((g: any) => g.archived).length,
      merged: activeFeatures.filter((f: any) => f.status === "Merged").length,
      wontfix: activeFeatures.filter((f: any) => f.status === "Wontfix").length,
      groupsTotal: activeGroups.length,
      groupsComplete: activeGroups.filter((g: any) => g.state === "done").length,
      groupsOpen: activeGroups.filter((g: any) => g.state === "open").length,
      groupsBlocked: activeGroups.filter((g: any) => g.state === "blocked").length,
    },
    groups,
    features,
    readyOrder: plan.ready.map((r) => r.id),
    next: plan.next,
    ciSummary,
    ciFailures,
    doneUnknownTime: unknownDone,
  };
}

// ---------------------------------------------------------------- broadcast

const clients = new Set<ReadableStreamDefaultController>();
const encoder = new TextEncoder();
let current: any = null;
let currentJson = "{}";
let currentHash = "";
let lastError: string | null = null;

/* Recent snapshots, newest last. A client that names a version still in here
   can be brought up to date with a patch instead of another full payload. */
const HISTORY_MAX = 20;
const history: any[] = [];

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/** Only what changed between two snapshots. Features are diffed per entry:
 *  one edited feature is a couple of KB, where the whole plan is ~117 KB. */
function makePatch(from: any, to: any) {
  const features: Record<string, any> = {};
  for (const [id, f] of Object.entries(to.features)) {
    if (!same(from.features[id], f)) features[id] = f;
  }
  const removed = Object.keys(from.features).filter((id) => !(id in to.features));
  const patch: any = {
    from: from.generatedAt,
    generatedAt: to.generatedAt,
    meta: to.meta,          // ~15 scalars
    readyOrder: to.readyOrder,
    next: to.next,
    ciSummary: to.ciSummary,
    doneUnknownTime: to.doneUnknownTime,
    features,
  };
  if (!same(from.ciFailures, to.ciFailures)) patch.ciFailures = to.ciFailures;
  if (!same(from.groups, to.groups)) patch.groups = to.groups;
  if (removed.length) patch.removedFeatures = removed;
  return patch;
}

function push(event: string, data: string, id?: number) {
  const head = id === undefined ? "" : `id: ${id}\n`;
  const frame = encoder.encode(`${head}event: ${event}\ndata: ${data}\n\n`);
  for (const c of clients) {
    try {
      c.enqueue(frame);
    } catch {
      clients.delete(c);
    }
  }
}

/** Hash the plan without the timestamp, so an unchanged plan pushes nothing. */
function planHash(snap: any): string {
  const { generatedAt, ...rest } = snap;
  return Bun.hash(JSON.stringify(rest)).toString(16);
}

async function poll() {
  try {
    const snap = await snapshot();
    const hash = planHash(snap);
    if (lastError) {
      lastError = null;
      push("planok", "{}");
    }
    if (hash === currentHash) return;
    const previous = current;
    current = snap;
    currentJson = JSON.stringify(snap);
    currentHash = hash;
    history.push(snap);
    if (history.length > HISTORY_MAX) history.shift();

    // Every connected client was brought to `previous` on connect and has had
    // every patch since, so one patch off `previous` is correct for all of them.
    let wire = currentJson;
    if (previous) {
      const patch = makePatch(previous, snap);
      wire = JSON.stringify(patch);
      push("patch", wire, snap.generatedAt);
    } else {
      push("plan", currentJson, snap.generatedAt);
    }
    console.log(
      `[${new Date().toISOString()}] plan changed → ${snap.meta.featuresDone}/${snap.meta.featuresTotal} done, ` +
        `${snap.readyOrder.length} ready · sent ${(wire.length / 1024).toFixed(1)} KB ` +
        `(full is ${(currentJson.length / 1024).toFixed(1)} KB) to ${clients.size} client(s)`,
    );
  } catch (err: any) {
    const msg = String(err?.message ?? err);
    if (msg !== lastError) {
      lastError = msg;
      console.error(`[${new Date().toISOString()}] poll failed: ${msg}`);
      push("planerror", JSON.stringify({ message: msg }));
    }
  }
}

await poll();
if (!current) {
  console.error(`Could not read the plan via ${FCTL}. Is the release binary built?`);
  process.exit(1);
}
setInterval(poll, POLL_MS);
setInterval(() => {
  const ping = encoder.encode(`: ping\n\n`);
  for (const c of clients) {
    try {
      c.enqueue(ping);
    } catch {
      clients.delete(c);
    }
  }
}, HEARTBEAT_MS);

// ------------------------------------------------------------------- server

const server = Bun.serve({
  port: PORT,
  hostname: HOST,
  idleTimeout: 0,
  async fetch(req) {
    const { pathname } = new URL(req.url);

    if (pathname === "/events") {
      // A page served hydrated already holds a version; a reconnecting
      // EventSource names its last one in Last-Event-ID. Either way, send the
      // smallest thing that makes the client current.
      const url = new URL(req.url);
      const since = Number(url.searchParams.get("since") ?? req.headers.get("last-event-id") ?? 0);
      const base = since ? history.find((h) => h.generatedAt === since) : null;

      let opening: string;
      if (base && current && base.generatedAt === current.generatedAt) {
        opening = `event: synced\ndata: ${JSON.stringify({ generatedAt: current.generatedAt })}\n\n`;
      } else if (base && current) {
        opening = `id: ${current.generatedAt}\nevent: patch\ndata: ${JSON.stringify(makePatch(base, current))}\n\n`;
      } else {
        opening = `id: ${current?.generatedAt ?? 0}\nevent: plan\ndata: ${currentJson}\n\n`;
      }

      let self: ReadableStreamDefaultController;
      const stream = new ReadableStream({
        start(controller) {
          self = controller;
          clients.add(controller);
          controller.enqueue(encoder.encode(`retry: 3000\n\n`));
          controller.enqueue(encoder.encode(opening));
        },
        cancel() {
          clients.delete(self);
        },
      });
      return new Response(stream, {
        headers: {
          "content-type": "text/event-stream; charset=utf-8",
          "cache-control": "no-cache, no-transform",
          connection: "keep-alive",
          // Tell any reverse proxy in front of us not to buffer the stream.
          "x-accel-buffering": "no",
        },
      });
    }

    if (pathname === "/api/plan") {
      return new Response(currentJson, {
        headers: { "content-type": "application/json", "cache-control": "no-store" },
      });
    }

    if (pathname === "/healthz") {
      return Response.json({ ok: !lastError, clients: clients.size, error: lastError });
    }

    // The shell goes out already hydrated: the first paint renders the real
    // plan, with no loading state and no fetch waterfall behind it.
    if (pathname === "/" || pathname === "/index.html") {
      const shell = await Bun.file(join(PUBLIC_DIR, "index.html")).text();
      // `</script>` inside a JSON island would close the tag early.
      const island = currentJson.replace(/</g, "\\u003c");
      return new Response(shell.replace("__PLAN_BOOTSTRAP__", island), {
        headers: { "content-type": "text/html; charset=utf-8", "cache-control": "no-store" },
      });
    }

    // Other static files out of public/, with a traversal guard.
    const target = resolve(PUBLIC_DIR, pathname.slice(1));
    if (target.startsWith(PUBLIC_DIR)) {
      const file = Bun.file(target);
      if (await file.exists()) {
        return new Response(file, { headers: { "cache-control": "no-cache" } });
      }
    }

    return new Response("Not found", { status: 404 });
  },
});

console.log(`forgectl dashboard`);
console.log(`  binary   ${FCTL}`);
console.log(`  repo     ${REPO_ROOT}`);
console.log(`  polling  every ${POLL_MS}ms`);
console.log(`  serving  http://${HOST}:${server.port}/`);
